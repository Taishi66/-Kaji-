use std::collections::{BTreeMap, VecDeque};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use regex::Regex;
use rmcp::model::{Annotations, CallToolResult, ContentBlock, TextContent};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::ChildStdin;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::shell_output_streaming::{ShellOutputBatcher, SHELL_LIVE_OUTPUT_FLUSH_INTERVAL};
use crate::agents::tool_execution::{ToolCallNotificationEmitter, INTERRUPTED_RESPONSE};

const RING_MAX_LINES: usize = 4_000;
const RING_MAX_BYTES: usize = 512 * 1024;
const LINE_MAX_BYTES: usize = 2 * 1024;
/// Raw bytes kept for a line still being received; past it the rest of the
/// line is dropped, so a stream without newlines cannot grow memory.
const PENDING_MAX_BYTES: usize = 8 * 1024;
const LOG_MAX_BYTES: u64 = 32 * 1024 * 1024;
const READ_DEFAULT_LINES: usize = 100;
const READ_MAX_LINES: usize = 2_000;
const VIEW_MAX_BYTES: usize = 6 * 1024;
const STOP_TAIL_LINES: usize = 20;
const COMMAND_PREVIEW_CHARS: usize = 80;
pub(crate) const START_DEFAULT_WAIT_SECS: u64 = 15;
/// A process that exited may still have descendants writing to its pipes.
const EXIT_DRAIN: Duration = Duration::from_millis(500);
const STOP_GRACE: Duration = Duration::from_secs(5);
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);
const KILL_WAIT: Duration = Duration::from_secs(2);
const DROP_GRACE: Duration = Duration::from_millis(500);
const POLL_INTERVAL: Duration = Duration::from_millis(25);
const WAIT_DEFAULT_SECS: u64 = 30;
const WAIT_MAX_SECS: u64 = 600;
/// How long `input` collects the output its write produced.
const INPUT_SETTLE: Duration = Duration::from_millis(500);
const INPUT_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// Silence after which a line still being received on a terminal is shown
/// as a line, so a prompt that waits for input without a newline is seen.
const PARTIAL_LINE_QUIET: Duration = Duration::from_millis(250);
const MOIM_COMMAND_CHARS: usize = 40;
const GUARD_NAME: &str = "kaji-process-guard";
/// Blocks on fd 3 until kaji writes `disarm` or its end of the pipe closes;
/// a close without `disarm` means kaji died, so the job's group is killed.
const GUARD_SCRIPT: &str = "IFS= read -r word <&3; [ \"$word\" = disarm ] || \
                            { kill -s TERM -- -\"$1\"; sleep 2; kill -s KILL -- -\"$1\"; } 2>/dev/null";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum ProcessAction {
    Read,
    Wait,
    Input,
    Stop,
    #[default]
    List,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "UPPERCASE")]
pub enum StopSignal {
    #[default]
    Term,
    Int,
    Hup,
    Kill,
}

impl StopSignal {
    fn name(self) -> &'static str {
        match self {
            Self::Term => "TERM",
            Self::Int => "INT",
            Self::Hup => "HUP",
            Self::Kill => "KILL",
        }
    }

    #[cfg(unix)]
    fn number(self) -> i32 {
        match self {
            Self::Term => libc::SIGTERM,
            Self::Int => libc::SIGINT,
            Self::Hup => libc::SIGHUP,
            Self::Kill => libc::SIGKILL,
        }
    }
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct ProcessParams {
    pub action: ProcessAction,
    /// e.g. p1; every action but list.
    #[serde(default)]
    pub id: Option<String>,
    /// read: start line (a next value); default: unread lines.
    #[serde(default)]
    pub since: Option<u64>,
    /// Max lines returned, default 100.
    #[serde(default)]
    pub lines: Option<usize>,
    /// wait: regex for a new output line.
    #[serde(default)]
    pub until: Option<String>,
    /// wait: seconds, default 30, max 600.
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    /// input: written to stdin as is (end lines with \n); judged like a shell command.
    #[serde(default)]
    pub text: Option<String>,
    /// input: then close stdin.
    #[serde(default)]
    pub close_stdin: bool,
    /// stop: first signal.
    #[serde(default)]
    pub signal: StopSignal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stream {
    Stdout,
    Stderr,
}

#[derive(Debug, Clone)]
struct Line {
    stream: Stream,
    text: String,
}

/// The last lines of a process, numbered from its first line so a cursor
/// stays valid after older lines are evicted.
struct OutputRing {
    lines: VecDeque<Line>,
    first: u64,
    bytes: usize,
}

impl OutputRing {
    fn new() -> Self {
        Self {
            lines: VecDeque::new(),
            first: 0,
            bytes: 0,
        }
    }

    fn end(&self) -> u64 {
        self.first + self.lines.len() as u64
    }

    fn push(&mut self, line: Line) {
        self.bytes += line.text.len();
        self.lines.push_back(line);
        while self.lines.len() > RING_MAX_LINES || self.bytes > RING_MAX_BYTES {
            let Some(evicted) = self.lines.pop_front() else {
                break;
            };
            self.bytes -= evicted.text.len();
            self.first += 1;
        }
    }

    fn line(&self, number: u64) -> Option<&Line> {
        let index = usize::try_from(number.checked_sub(self.first)?).ok()?;
        self.lines.get(index)
    }
}

/// Splits a byte stream into lines. A carriage return not followed by a
/// newline rewrites the line, as a terminal would show it, so only the last
/// segment of a progress bar is kept.
#[derive(Default)]
struct LineSplitter {
    pending: Vec<u8>,
    after_carriage_return: bool,
    /// The line being received was already handed out by `take_partial`.
    continued: bool,
}

impl LineSplitter {
    fn push(&mut self, bytes: &[u8]) -> Vec<Vec<u8>> {
        let mut lines = Vec::new();
        for &byte in bytes {
            match byte {
                b'\n' => {
                    if !(self.continued && self.pending.is_empty()) {
                        lines.push(std::mem::take(&mut self.pending));
                    }
                    self.after_carriage_return = false;
                    self.continued = false;
                }
                b'\r' => self.after_carriage_return = true,
                _ => {
                    if self.after_carriage_return {
                        self.pending.clear();
                        self.after_carriage_return = false;
                    }
                    self.continued = false;
                    if self.pending.len() < PENDING_MAX_BYTES {
                        self.pending.push(byte);
                    }
                }
            }
        }
        lines
    }

    #[cfg(unix)]
    fn has_partial(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Hands out the line still being received, a prompt waiting for input;
    /// the newline that may end it later adds no empty line.
    #[cfg(unix)]
    fn take_partial(&mut self) -> Vec<Vec<u8>> {
        self.continued = true;
        vec![std::mem::take(&mut self.pending)]
    }

    fn finish(&mut self) -> Vec<Vec<u8>> {
        if self.pending.is_empty() {
            Vec::new()
        } else {
            vec![std::mem::take(&mut self.pending)]
        }
    }
}

/// Removes CSI (`ESC [ … final`), OSC (`ESC ] … BEL` or `ESC ] … ESC \`) and
/// two-byte escape sequences.
fn strip_ansi(bytes: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while let Some(&byte) = bytes.get(index) {
        if byte != 0x1b {
            output.push(byte);
            index += 1;
            continue;
        }
        match bytes.get(index + 1) {
            Some(b'[') => {
                index += 2;
                while bytes
                    .get(index)
                    .is_some_and(|byte| !(0x40..=0x7e).contains(byte))
                {
                    index += 1;
                }
                index += 1;
            }
            Some(b']') => {
                index += 2;
                loop {
                    match bytes.get(index) {
                        None => break,
                        Some(0x07) => {
                            index += 1;
                            break;
                        }
                        Some(0x1b) if bytes.get(index + 1) == Some(&b'\\') => {
                            index += 2;
                            break;
                        }
                        Some(_) => index += 1,
                    }
                }
            }
            Some(_) => index += 2,
            None => index += 1,
        }
    }
    output
}

fn truncate_to(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut end = max_bytes;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", text.get(..end).unwrap_or_default())
}

fn clean_line(raw: &[u8]) -> String {
    let stripped = strip_ansi(raw);
    truncate_to(&String::from_utf8_lossy(&stripped), LINE_MAX_BYTES)
}

/// Raw output, escape sequences kept, appended to a file until the cap.
struct DiskLog {
    file: Option<std::fs::File>,
    written: u64,
    capped: bool,
}

impl DiskLog {
    fn create(path: &Path) -> Self {
        Self {
            file: std::fs::File::create(path).ok(),
            written: 0,
            capped: false,
        }
    }

    fn append(&mut self, bytes: &[u8]) {
        let Some(file) = self.file.as_mut() else {
            return;
        };
        if bytes.is_empty() || self.capped {
            return;
        }
        let room = usize::try_from(LOG_MAX_BYTES - self.written).unwrap_or(usize::MAX);
        let kept = bytes.get(..room.min(bytes.len())).unwrap_or_default();
        if file.write_all(kept).is_err() {
            self.file = None;
            return;
        }
        self.written += kept.len() as u64;
        if kept.len() < bytes.len() {
            self.capped = true;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    Code(i32),
    Signal(i32),
    Unknown,
}

impl Exit {
    fn from_status(status: std::process::ExitStatus) -> Self {
        if let Some(code) = status.code() {
            return Self::Code(code);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            if let Some(signal) = status.signal() {
                return Self::Signal(signal);
            }
        }
        Self::Unknown
    }

    pub fn describe(self) -> String {
        match self {
            Self::Code(code) => format!("exited {code}"),
            Self::Signal(signal) => format!("killed by {}", signal_name(signal)),
            Self::Unknown => "exited".to_string(),
        }
    }
}

/// Who asked a process to stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopOrigin {
    Model,
    User,
    Shutdown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessStatus {
    Running,
    /// A stop was asked for and the group has not exited yet.
    Stopping,
    Exited {
        exit: Exit,
        stopped_by: Option<StopOrigin>,
    },
}

/// What the developer's process list shows of one background process.
#[derive(Debug, Clone, PartialEq)]
pub struct ProcessSnapshot {
    pub id: String,
    pub command: String,
    pub pid: u32,
    pub status: ProcessStatus,
    pub age: Duration,
    pub last_line: Option<String>,
    /// The model has been shown how the process ended.
    pub exit_reported: bool,
}

/// Output lines read for the developer; reading them leaves the model's
/// read cursor where it was.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProcessOutput {
    pub first: u64,
    pub end: u64,
    /// Lines asked for that the ring no longer holds.
    pub dropped: u64,
    pub lines: Vec<String>,
}

#[cfg(unix)]
fn signal_name(signal: i32) -> String {
    let name = match signal {
        libc::SIGHUP => "SIGHUP",
        libc::SIGINT => "SIGINT",
        libc::SIGQUIT => "SIGQUIT",
        libc::SIGABRT => "SIGABRT",
        libc::SIGBUS => "SIGBUS",
        libc::SIGKILL => "SIGKILL",
        libc::SIGSEGV => "SIGSEGV",
        libc::SIGPIPE => "SIGPIPE",
        libc::SIGTERM => "SIGTERM",
        other => return format!("signal {other}"),
    };
    name.to_string()
}

#[cfg(not(unix))]
fn signal_name(signal: i32) -> String {
    format!("signal {signal}")
}

#[cfg(unix)]
fn signal_group(pgid: u32, signal: i32) {
    if let Ok(pgid) = i32::try_from(pgid) {
        if pgid > 0 {
            unsafe {
                libc::kill(-pgid, signal);
            }
        }
    }
}

#[cfg(unix)]
fn group_alive(pgid: u32) -> bool {
    let Ok(pgid) = i32::try_from(pgid) else {
        return false;
    };
    if pgid <= 0 {
        return false;
    }
    if unsafe { libc::kill(-pgid, 0) } == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

#[cfg(not(unix))]
fn group_alive(_pgid: u32) -> bool {
    false
}

fn format_elapsed(elapsed: Duration) -> String {
    let seconds = elapsed.as_secs();
    if seconds < 60 {
        format!("{:.1}s", elapsed.as_secs_f64())
    } else if seconds < 3600 {
        format!("{}m{:02}s", seconds / 60, seconds % 60)
    } else {
        format!("{}h{:02}m", seconds / 3600, (seconds % 3600) / 60)
    }
}

fn command_preview(command: &str, max_chars: usize) -> String {
    let flat = command.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max_chars {
        return flat;
    }
    let mut preview: String = flat.chars().take(max_chars - 1).collect();
    preview.push('…');
    preview
}

/// How a background process is attached: output pipes only, plus a stdin
/// pipe, or a pseudo-terminal for all three.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Attach {
    Output,
    Input,
    Terminal,
}

#[cfg(unix)]
mod terminal {
    use std::ffi::{CStr, CString};
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use tokio::io::unix::AsyncFd;

    pub(super) const COLUMNS: u16 = 120;
    pub(super) const ROWS: u16 = 40;
    /// VEOF: at the start of a line the reader gets end of file; after a
    /// partial line it only hands that line over, so a second one is needed.
    pub(super) const END_OF_FILE: u8 = 0x04;

    /// Test hook: how long `open` keeps the new terminal in kaji before it
    /// returns, so a concurrent spawn has room to inherit what it should not.
    #[cfg(test)]
    pub(super) static HOLD_OPEN_MS: std::sync::atomic::AtomicU64 =
        std::sync::atomic::AtomicU64::new(0);

    #[cfg(test)]
    fn hold_open() {
        let millis = HOLD_OPEN_MS.load(std::sync::atomic::Ordering::Relaxed);
        std::thread::sleep(std::time::Duration::from_millis(millis));
    }

    fn check(result: libc::c_int) -> io::Result<libc::c_int> {
        if result < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(result)
        }
    }

    /// A pseudo-terminal sized `COLUMNS`x`ROWS`: the non-blocking master stays
    /// with kaji, the slave becomes the child's stdio. Echo is off: what
    /// `input` writes is not read back as output.
    ///
    /// Both ends are opened close-on-exec in the same call that creates them,
    /// so a child spawned meanwhile from another thread, which can be any
    /// spawn in the process, never inherits either. `openpty` sets the flag
    /// only afterwards, and `posix_openpt` refuses `O_CLOEXEC` on macOS: both
    /// open `/dev/ptmx`, which takes it on Linux and macOS alike.
    pub(super) fn open() -> io::Result<(OwnedFd, OwnedFd)> {
        let flags = libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC;
        let master = check(unsafe { libc::open(c"/dev/ptmx".as_ptr(), flags) })?;
        let master = unsafe { OwnedFd::from_raw_fd(master) };
        check(unsafe { libc::grantpt(master.as_raw_fd()) })?;
        check(unsafe { libc::unlockpt(master.as_raw_fd()) })?;
        let name = slave_name(&master)?;
        let slave = check(unsafe { libc::open(name.as_ptr(), flags) })?;
        let slave = unsafe { OwnedFd::from_raw_fd(slave) };
        #[cfg(test)]
        hold_open();
        let size = libc::winsize {
            ws_row: ROWS,
            ws_col: COLUMNS,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        check(unsafe {
            libc::ioctl(
                slave.as_raw_fd(),
                libc::TIOCSWINSZ as _,
                std::ptr::addr_of!(size),
            )
        })?;
        let flags = check(unsafe { libc::fcntl(master.as_raw_fd(), libc::F_GETFL) })?;
        check(unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) })?;
        let mut settings = unsafe { std::mem::zeroed::<libc::termios>() };
        check(unsafe { libc::tcgetattr(slave.as_raw_fd(), &mut settings) })?;
        settings.c_lflag &= !libc::ECHO;
        check(unsafe { libc::tcsetattr(slave.as_raw_fd(), libc::TCSANOW, &settings) })?;
        Ok((master, slave))
    }

    #[cfg(not(target_vendor = "apple"))]
    fn slave_name(master: &OwnedFd) -> io::Result<CString> {
        let mut name = [0 as libc::c_char; 128];
        let error = unsafe { libc::ptsname_r(master.as_raw_fd(), name.as_mut_ptr(), name.len()) };
        if error != 0 {
            return Err(io::Error::from_raw_os_error(error));
        }
        Ok(unsafe { CStr::from_ptr(name.as_ptr()) }.to_owned())
    }

    /// macOS has no `ptsname_r` in libc; this ioctl is what it is built on.
    #[cfg(target_vendor = "apple")]
    fn slave_name(master: &OwnedFd) -> io::Result<CString> {
        let mut name = [0 as libc::c_char; 128];
        check(unsafe {
            libc::ioctl(
                master.as_raw_fd(),
                libc::TIOCPTYGNAME as _,
                name.as_mut_ptr(),
            )
        })?;
        Ok(unsafe { CStr::from_ptr(name.as_ptr()) }.to_owned())
    }

    /// Reads what the child wrote. Once every holder of the slave is gone,
    /// Linux answers EIO and macOS end of file: both end the stream.
    pub(super) async fn read(master: &AsyncFd<OwnedFd>, buffer: &mut [u8]) -> io::Result<usize> {
        loop {
            let mut guard = master.readable().await?;
            let attempt = guard.try_io(|fd| {
                let read =
                    unsafe { libc::read(fd.as_raw_fd(), buffer.as_mut_ptr().cast(), buffer.len()) };
                usize::try_from(read).map_err(|_| io::Error::last_os_error())
            });
            if let Ok(result) = attempt {
                return result;
            }
        }
    }

    pub(super) async fn write_all(master: &AsyncFd<OwnedFd>, mut bytes: &[u8]) -> io::Result<()> {
        while !bytes.is_empty() {
            let mut guard = master.writable().await?;
            let attempt = guard.try_io(|fd| {
                let written =
                    unsafe { libc::write(fd.as_raw_fd(), bytes.as_ptr().cast(), bytes.len()) };
                usize::try_from(written).map_err(|_| io::Error::last_os_error())
            });
            match attempt {
                Ok(Ok(written)) => bytes = bytes.get(written..).unwrap_or_default(),
                Ok(Err(error)) if error.kind() == io::ErrorKind::Interrupted => {}
                Ok(Err(error)) => return Err(error),
                Err(_would_block) => {}
            }
        }
        Ok(())
    }
}

/// Where `input` writes.
enum InputSink {
    Pipe(ChildStdin),
    #[cfg(unix)]
    Terminal(Arc<tokio::io::unix::AsyncFd<std::os::fd::OwnedFd>>),
}

impl InputSink {
    async fn write(&mut self, text: &str) -> std::io::Result<()> {
        match self {
            Self::Pipe(pipe) => {
                pipe.write_all(text.as_bytes()).await?;
                pipe.flush().await
            }
            #[cfg(unix)]
            Self::Terminal(master) => terminal::write_all(master, text.as_bytes()).await,
        }
    }

    /// A pipe closes when dropped; a terminal stays open and its reader is
    /// sent end of file instead.
    async fn end(&mut self, after: &str) -> std::io::Result<()> {
        match self {
            Self::Pipe(_) => Ok(()),
            #[cfg(unix)]
            Self::Terminal(master) => {
                let mid_line = !after.is_empty() && !after.ends_with('\n');
                let end = [terminal::END_OF_FILE; 2];
                terminal::write_all(
                    master,
                    end.get(..1 + usize::from(mid_line)).unwrap_or_default(),
                )
                .await
            }
        }
    }
}

/// A `sh` in its own process group that kills a job's group if kaji dies
/// without stopping it (SIGKILL, crash, closed terminal): it waits on a pipe
/// whose write end only kaji holds. macOS has no parent-death signal, and the
/// Linux one reaches the group leader only, not its children.
struct Lifeline {
    #[cfg(unix)]
    writer: std::io::PipeWriter,
}

impl Lifeline {
    #[cfg(unix)]
    fn spawn(pgid: u32) -> Option<Self> {
        use std::os::fd::AsRawFd;

        let (reader, writer) = std::io::pipe().ok()?;
        let fd = reader.as_raw_fd();
        let mut command = tokio::process::Command::new("/bin/sh");
        command
            .arg("-c")
            .arg(GUARD_SCRIPT)
            .arg(GUARD_NAME)
            .arg(pgid.to_string())
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .current_dir("/")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        unsafe {
            command.pre_exec(move || {
                let mapped = if fd == 3 {
                    let flags = libc::fcntl(3, libc::F_GETFD);
                    flags >= 0 && libc::fcntl(3, libc::F_SETFD, flags & !libc::FD_CLOEXEC) == 0
                } else {
                    libc::dup2(fd, 3) == 3
                };
                if mapped {
                    Ok(())
                } else {
                    Err(std::io::Error::last_os_error())
                }
            });
        }
        let mut guard = command.spawn().ok()?;
        drop(reader);
        tokio::spawn(async move {
            let _ = guard.wait().await;
        });
        Some(Self { writer })
    }

    #[cfg(not(unix))]
    fn spawn(_pgid: u32) -> Option<Self> {
        None
    }

    /// The group is gone: the guard exits without signalling a group id that
    /// may be reused.
    fn disarm(self) {
        #[cfg(unix)]
        {
            let mut writer = self.writer;
            let _ = writer.write_all(b"disarm\n");
        }
    }
}

struct ProcessState {
    ring: OutputRing,
    log: DiskLog,
    exit: Option<(Exit, Instant)>,
    open_streams: u8,
    read_cursor: u64,
    group_gone: bool,
    lifeline: Option<Lifeline>,
    stop_origin: Option<StopOrigin>,
    exit_reported: bool,
}

impl ProcessState {
    fn group_ended(&mut self) {
        self.group_gone = true;
        if let Some(lifeline) = self.lifeline.take() {
            lifeline.disarm();
        }
    }
}

/// A slice of the ring chosen for the model.
struct View {
    lines: Vec<Line>,
    first: u64,
    next: u64,
    dropped: u64,
    skipped: u64,
    remaining: u64,
}

/// `tail`: the newest lines win and earlier ones are reported as skipped.
/// Otherwise the lines are read forward from `from` and the rest is reported
/// as remaining.
fn view(ring: &OutputRing, from: u64, max_lines: usize, tail: bool) -> View {
    let end = ring.end();
    let requested = from.min(end);
    let dropped = ring.first.saturating_sub(requested);
    let start = requested.max(ring.first);
    let mut taken: Vec<Line> = Vec::new();
    let mut bytes = 0;
    let mut accept = |line: &Line, taken: &mut Vec<Line>| {
        let cost = line.text.len() + 1;
        if taken.len() >= max_lines || (!taken.is_empty() && bytes + cost > VIEW_MAX_BYTES) {
            return false;
        }
        bytes += cost;
        taken.push(line.clone());
        true
    };
    if tail {
        for number in (start..end).rev() {
            let Some(line) = ring.line(number) else {
                break;
            };
            if !accept(line, &mut taken) {
                break;
            }
        }
        taken.reverse();
        let first = end - taken.len() as u64;
        View {
            lines: taken,
            first,
            next: end,
            dropped,
            skipped: first - start,
            remaining: 0,
        }
    } else {
        for number in start..end {
            let Some(line) = ring.line(number) else {
                break;
            };
            if !accept(line, &mut taken) {
                break;
            }
        }
        let next = start + taken.len() as u64;
        View {
            lines: taken,
            first: start,
            next,
            dropped,
            skipped: 0,
            remaining: end - next,
        }
    }
}

/// Why a wait on a background process returned.
pub(crate) enum WaitOutcome {
    Matched,
    Exited,
    TimedOut,
    Interrupted,
}

pub(crate) struct BackgroundProcess {
    number: u64,
    session_id: String,
    command: String,
    pid: u32,
    started: Instant,
    log_path: PathBuf,
    state: Mutex<ProcessState>,
    changed: watch::Sender<u64>,
    takes_input: bool,
    stdin: tokio::sync::Mutex<Option<InputSink>>,
}

impl BackgroundProcess {
    pub(crate) fn id(&self) -> String {
        format!("p{}", self.number)
    }

    fn lock(&self) -> MutexGuard<'_, ProcessState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn notify(&self) {
        self.changed
            .send_modify(|version| *version = version.wrapping_add(1));
    }

    fn record(&self, raw: &[u8], stream: Stream, lines: Vec<Vec<u8>>) {
        {
            let mut state = self.lock();
            state.log.append(raw);
            for line in lines {
                state.ring.push(Line {
                    stream,
                    text: clean_line(&line),
                });
            }
        }
        self.notify();
    }

    fn stream_closed(&self) {
        {
            let mut state = self.lock();
            state.open_streams = state.open_streams.saturating_sub(1);
        }
        self.notify();
    }

    fn mark_exited(&self, exit: Exit) {
        {
            let mut state = self.lock();
            state.exit = Some((exit, Instant::now()));
            if !group_alive(self.pid) {
                state.group_ended();
            }
        }
        self.notify();
    }

    pub(crate) fn is_running(&self) -> bool {
        self.lock().exit.is_none()
    }

    /// False once the leader exited and its process group was seen empty;
    /// from then on the group id is never signalled again, so a reused id
    /// cannot reach an unrelated process.
    fn group_may_be_alive(&self) -> bool {
        let mut state = self.lock();
        if state.group_gone {
            return false;
        }
        if state.exit.is_some() && !group_alive(self.pid) {
            state.group_ended();
            return false;
        }
        true
    }

    fn state_label(&self, state: &ProcessState) -> String {
        match (state.exit, state.stop_origin) {
            (Some((exit, _)), Some(StopOrigin::User)) => {
                format!("{} · stopped by the user", exit.describe())
            }
            (Some((exit, _)), _) => exit.describe(),
            (None, Some(StopOrigin::User)) => "running · the user asked it to stop".to_string(),
            (None, _) => "running".to_string(),
        }
    }

    fn ask_stop(&self, origin: StopOrigin) {
        self.lock().stop_origin.get_or_insert(origin);
    }

    fn status(state: &ProcessState) -> ProcessStatus {
        match (state.exit, state.stop_origin) {
            (Some((exit, _)), stopped_by) => ProcessStatus::Exited { exit, stopped_by },
            (None, Some(_)) => ProcessStatus::Stopping,
            (None, None) => ProcessStatus::Running,
        }
    }

    fn snapshot(&self) -> ProcessSnapshot {
        let state = self.lock();
        let last_line = state
            .ring
            .end()
            .checked_sub(1)
            .and_then(|last| state.ring.line(last))
            .map(|line| line.text.clone());
        ProcessSnapshot {
            id: self.id(),
            command: self.command.clone(),
            pid: self.pid,
            status: Self::status(&state),
            age: self.elapsed(&state),
            last_line,
            exit_reported: state.exit_reported,
        }
    }

    /// The newest `max_lines` lines from `since` on.
    fn output(&self, since: u64, max_lines: usize) -> ProcessOutput {
        let state = self.lock();
        let end = state.ring.end();
        let requested = since.min(end);
        let first = requested
            .max(state.ring.first)
            .max(end.saturating_sub(max_lines as u64));
        ProcessOutput {
            first,
            end,
            dropped: state.ring.first.saturating_sub(requested),
            lines: (first..end)
                .filter_map(|number| state.ring.line(number).map(|line| line.text.clone()))
                .collect(),
        }
    }

    /// The developer's stop: TERM now, KILL after the grace period, without
    /// holding the caller. False when there is nothing left to stop.
    fn stop_by_user(self: &Arc<Self>) -> bool {
        if !self.group_may_be_alive() {
            return false;
        }
        self.ask_stop(StopOrigin::User);
        let process = Arc::clone(self);
        tokio::spawn(async move {
            process.terminate(StopSignal::Term, STOP_GRACE).await;
        });
        true
    }

    /// One line of the turn context, until the model has seen how the
    /// process ended. A session-end shutdown is not reported.
    fn moim_line(&self) -> Option<String> {
        let state = self.lock();
        let label = match (state.exit, state.stop_origin) {
            (None, _) => "running".to_string(),
            (Some(_), _) if state.exit_reported => return None,
            (Some(_), Some(StopOrigin::Shutdown)) => return None,
            (Some(_), Some(StopOrigin::User)) => "stopped by the user".to_string(),
            (Some((exit, _)), _) => exit.describe(),
        };
        Some(format!(
            "• {}: {} — {label}",
            self.id(),
            command_preview(&self.command, MOIM_COMMAND_CHARS)
        ))
    }

    fn elapsed(&self, state: &ProcessState) -> Duration {
        match state.exit {
            Some((_, at)) => at.duration_since(self.started),
            None => self.started.elapsed(),
        }
    }

    fn header(&self, state: &ProcessState, extra: &str) -> String {
        format!(
            "[{} {} · pid {} · {}{extra}]",
            self.id(),
            self.state_label(state),
            self.pid,
            format_elapsed(self.elapsed(state)),
        )
    }

    /// The model-facing text of a view; it tells the model how the process
    /// ended, if it did.
    fn render(&self, state: &mut ProcessState, extra: &str, view: &View) -> String {
        state.exit_reported |= state.exit.is_some();
        let range = if view.lines.is_empty() {
            "no new output".to_string()
        } else {
            format!("lines {}-{}", view.first, view.next - 1)
        };
        let mut text = format!("{} {range} · next {}", self.header(state, extra), view.next);
        if view.dropped > 0 {
            text.push_str(&format!(
                "\n[{} lines dropped from memory; full log: {}]",
                view.dropped,
                self.log_path.display()
            ));
        }
        if view.skipped > 0 {
            text.push_str(&format!(
                "\n… {} earlier new lines skipped, read with since={}",
                view.skipped,
                view.first - view.skipped
            ));
        }
        if state.log.capped {
            text.push_str(&format!(
                "\n[disk log capped at {} MiB: {}]",
                LOG_MAX_BYTES / (1024 * 1024),
                self.log_path.display()
            ));
        }
        for line in &view.lines {
            text.push('\n');
            text.push_str(&line.text);
        }
        if view.remaining > 0 {
            text.push_str(&format!(
                "\n… {} more lines, read with since={}",
                view.remaining, view.next
            ));
        }
        text
    }

    /// Waits until a line from `from` on matches `pattern`, the process exits,
    /// `wait` elapses or the call is cancelled. The process keeps running in
    /// every case.
    pub(crate) async fn wait_until(
        &self,
        pattern: Option<&Regex>,
        from: u64,
        wait: Duration,
        notification_emitter: Option<ToolCallNotificationEmitter>,
        cancellation_token: CancellationToken,
    ) -> WaitOutcome {
        let mut changes = self.changed.subscribe();
        let deadline = tokio::time::Instant::now() + wait;
        let mut drain_deadline: Option<tokio::time::Instant> = None;
        let mut cursor = from;
        let mut batcher = notification_emitter.map(ShellOutputBatcher::new);
        let mut flush_interval = tokio::time::interval_at(
            tokio::time::Instant::now() + SHELL_LIVE_OUTPUT_FLUSH_INTERVAL,
            SHELL_LIVE_OUTPUT_FLUSH_INTERVAL,
        );
        flush_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        let outcome = loop {
            let (lines, exited, drained) = {
                let state = self.lock();
                let from = cursor.max(state.ring.first);
                let end = state.ring.end();
                let lines: Vec<Line> = (from..end)
                    .filter_map(|number| state.ring.line(number).cloned())
                    .collect();
                cursor = end;
                (lines, state.exit.is_some(), state.open_streams == 0)
            };
            let mut matched = false;
            for line in &lines {
                if let Some(batcher) = batcher.as_mut() {
                    if batcher.push_line(line.stream == Stream::Stderr, &line.text) {
                        flush_interval.reset();
                    }
                }
                if pattern.is_some_and(|pattern| pattern.is_match(&line.text)) {
                    matched = true;
                    break;
                }
            }
            if matched {
                break WaitOutcome::Matched;
            }
            let now = tokio::time::Instant::now();
            if exited {
                let drain = *drain_deadline.get_or_insert(now + EXIT_DRAIN);
                if drained || now >= drain {
                    break WaitOutcome::Exited;
                }
            }
            if now >= deadline {
                break WaitOutcome::TimedOut;
            }
            let wake = drain_deadline.map_or(deadline, |drain| drain.min(deadline));
            tokio::select! {
                _ = changes.changed() => {}
                _ = tokio::time::sleep_until(wake) => {}
                _ = cancellation_token.cancelled() => break WaitOutcome::Interrupted,
                _ = flush_interval.tick(), if batcher.is_some() => {
                    if let Some(batcher) = batcher.as_mut() {
                        batcher.flush();
                    }
                }
            }
        };
        if let Some(batcher) = batcher.as_mut() {
            batcher.flush();
        }
        outcome
    }

    /// The start result: the output so far, newest lines first when there is
    /// too much. Marks it read.
    pub(crate) fn start_report(&self, extra: &str) -> StartReport {
        let mut state = self.lock();
        let shown = view(&state.ring, 0, READ_DEFAULT_LINES, true);
        state.read_cursor = state.read_cursor.max(shown.next);
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        for line in &shown.lines {
            match line.stream {
                Stream::Stdout => stdout.push(line.text.as_str()),
                Stream::Stderr => stderr.push(line.text.as_str()),
            }
        }
        StartReport {
            text: self.render(&mut state, extra, &shown),
            stdout: stdout.join("\n"),
            stderr: stderr.join("\n"),
            exit: state.exit.map(|(exit, _)| exit),
            next: shown.next,
        }
    }

    fn read(&self, since: Option<u64>, lines: Option<usize>, extra: &str) -> String {
        let max_lines = lines.unwrap_or(READ_DEFAULT_LINES).clamp(1, READ_MAX_LINES);
        let mut state = self.lock();
        let shown = match since {
            Some(from) => view(&state.ring, from, max_lines, false),
            None => view(&state.ring, state.read_cursor, max_lines, true),
        };
        state.read_cursor = state.read_cursor.max(shown.next);
        self.render(&mut state, extra, &shown)
    }

    /// Waits on the lines not read yet, then reads them. Returns the text and
    /// whether the wait was interrupted.
    async fn wait(
        &self,
        until: Option<(&Regex, &str)>,
        timeout: Duration,
        lines: Option<usize>,
        cancellation_token: CancellationToken,
    ) -> (String, bool) {
        let from = self.lock().read_cursor;
        let outcome = self
            .wait_until(
                until.map(|(pattern, _)| pattern),
                from,
                timeout,
                None,
                cancellation_token,
            )
            .await;
        let seconds = timeout.as_secs();
        let extra = match (&outcome, until) {
            (WaitOutcome::Matched, Some((_, text))) => format!(" · matched {text:?}"),
            (WaitOutcome::TimedOut, Some((_, text))) => {
                format!(" · no match for {text:?} after {seconds}s, still running")
            }
            (WaitOutcome::TimedOut, None) => format!(" · still running after {seconds}s"),
            (WaitOutcome::Interrupted, _) => " · wait interrupted".to_string(),
            _ => String::new(),
        };
        let mut text = self.read(None, lines, &extra);
        let interrupted = matches!(outcome, WaitOutcome::Interrupted);
        if interrupted {
            text.push_str(&format!(
                "\n\n{INTERRUPTED_RESPONSE}; {} keeps running in the background.",
                self.id()
            ));
        }
        (text, interrupted)
    }

    /// Writes `text` to stdin, then returns the output of the next 500 ms.
    async fn input(
        &self,
        text: &str,
        close: bool,
        cancellation_token: CancellationToken,
    ) -> Result<String, String> {
        let id = self.id();
        {
            let mut state = self.lock();
            if state.exit.is_some() {
                state.exit_reported = true;
                return Err(format!(
                    "{id} is not running ({}); input not sent.",
                    self.state_label(&state)
                ));
            }
        }
        if !self.takes_input {
            return Err(format!(
                "{id} was started without stdin: true; input not sent."
            ));
        }
        if text.is_empty() && !close {
            return Err("text is required for input; end a line with \\n.".to_string());
        }
        let mut stdin = self.stdin.lock().await;
        let Some(sink) = stdin.as_mut() else {
            return Err(format!("{id} has its stdin closed; input not sent."));
        };
        let written = tokio::time::timeout(INPUT_WRITE_TIMEOUT, async {
            sink.write(text).await?;
            if close {
                sink.end(text).await?;
            }
            Ok::<(), std::io::Error>(())
        })
        .await;
        match written {
            Err(_) => {
                return Err(format!(
                    "{id} did not read its stdin within {} s; input not fully sent.",
                    INPUT_WRITE_TIMEOUT.as_secs()
                ))
            }
            Ok(Err(error)) => {
                *stdin = None;
                return Err(format!("{id} closed its stdin ({error}); input not sent."));
            }
            Ok(Ok(())) => {}
        }
        if close {
            *stdin = None;
        }
        drop(stdin);
        let from = self.lock().read_cursor;
        self.wait_until(None, from, INPUT_SETTLE, None, cancellation_token)
            .await;
        let mut extra = format!(" · sent {} bytes", text.len());
        if close {
            extra.push_str(" · stdin closed");
        }
        Ok(self.read(None, None, &extra))
    }

    async fn wait_gone(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if !self.is_running() && !self.group_may_be_alive() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    /// Signals the whole process group, then kills it if it outlives `grace`.
    /// Returns whether the kill was needed.
    #[cfg(unix)]
    async fn terminate(&self, signal: StopSignal, grace: Duration) -> bool {
        signal_group(self.pid, signal.number());
        if signal == StopSignal::Kill || self.wait_gone(grace).await {
            self.wait_gone(KILL_WAIT).await;
            return false;
        }
        signal_group(self.pid, libc::SIGKILL);
        self.wait_gone(KILL_WAIT).await;
        true
    }

    #[cfg(not(unix))]
    async fn terminate(&self, _signal: StopSignal, _grace: Duration) -> bool {
        false
    }

    async fn stop(&self, signal: StopSignal) -> String {
        if !self.group_may_be_alive() {
            let mut state = self.lock();
            let tail = view(
                &state.ring,
                state.ring.end().saturating_sub(STOP_TAIL_LINES as u64),
                STOP_TAIL_LINES,
                true,
            );
            return self.render(&mut state, " · had already exited", &tail);
        }
        self.ask_stop(StopOrigin::Model);
        let escalated = self.terminate(signal, STOP_GRACE).await;
        let extra = if escalated {
            format!(
                " · sent {}, then KILL after {} s",
                signal.name(),
                STOP_GRACE.as_secs()
            )
        } else {
            format!(" · stopped with {}", signal.name())
        };
        let mut state = self.lock();
        let tail = view(
            &state.ring,
            state.ring.end().saturating_sub(STOP_TAIL_LINES as u64),
            STOP_TAIL_LINES,
            true,
        );
        state.read_cursor = state.read_cursor.max(tail.next);
        self.render(&mut state, &extra, &tail)
    }

    fn list_line(&self) -> String {
        let mut state = self.lock();
        state.exit_reported |= state.exit.is_some();
        format!(
            "{} {} · pid {} · {} · {}",
            self.id(),
            self.state_label(&state),
            self.pid,
            format_elapsed(self.elapsed(&state)),
            command_preview(&self.command, COMMAND_PREVIEW_CHARS)
        )
    }

    fn expired(&self, ttl: Duration) -> bool {
        let expired = self.lock().exit.is_some_and(|(_, at)| at.elapsed() >= ttl);
        expired && !self.group_may_be_alive()
    }
}

pub(crate) struct StartReport {
    pub(crate) text: String,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
    pub(crate) exit: Option<Exit>,
    pub(crate) next: u64,
}

impl StartReport {
    pub(crate) fn exit_code(&self) -> Option<i32> {
        match self.exit {
            Some(Exit::Code(code)) => Some(code),
            _ => None,
        }
    }

    pub(crate) fn failed(&self) -> bool {
        self.exit.is_some_and(|exit| exit != Exit::Code(0))
    }
}

async fn pump<R: AsyncRead + Unpin>(
    process: Arc<BackgroundProcess>,
    mut reader: R,
    stream: Stream,
) {
    let mut buffer = vec![0u8; 8 * 1024];
    let mut splitter = LineSplitter::default();
    loop {
        let read = match reader.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(read) => read,
        };
        let chunk = buffer.get(..read).unwrap_or_default();
        let lines = splitter.push(chunk);
        process.record(chunk, stream, lines);
    }
    process.record(&[], stream, splitter.finish());
    process.stream_closed();
}

/// The terminal's reader. A line still being received is handed out after
/// a short silence, since a prompt waits for input without ending its line.
#[cfg(unix)]
async fn pump_terminal(
    process: Arc<BackgroundProcess>,
    master: Arc<tokio::io::unix::AsyncFd<std::os::fd::OwnedFd>>,
) {
    let mut buffer = vec![0u8; 8 * 1024];
    let mut splitter = LineSplitter::default();
    loop {
        let read = tokio::select! {
            read = terminal::read(&master, &mut buffer) => read,
            _ = tokio::time::sleep(PARTIAL_LINE_QUIET), if splitter.has_partial() => {
                process.record(&[], Stream::Stdout, splitter.take_partial());
                continue;
            }
        };
        match read {
            Ok(0) => break,
            Ok(read) => {
                let chunk = buffer.get(..read).unwrap_or_default();
                let lines = splitter.push(chunk);
                process.record(chunk, Stream::Stdout, lines);
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    process.record(&[], Stream::Stdout, splitter.finish());
    process.stream_closed();
}

async fn supervise(process: Arc<BackgroundProcess>, mut child: tokio::process::Child) {
    let exit = match child.wait().await {
        Ok(status) => Exit::from_status(status),
        Err(_) => Exit::Unknown,
    };
    process.mark_exited(exit);
}

fn max_background_processes() -> usize {
    crate::config::Config::global()
        .get_param::<usize>("KAJI_MAX_BACKGROUND_PROCESSES")
        .unwrap_or(8)
}

fn completed_process_ttl() -> Duration {
    Duration::from_secs(
        crate::config::Config::global()
            .get_param::<u64>("KAJI_COMPLETED_PROCESS_TTL_SECS")
            .unwrap_or(600),
    )
}

fn text_result(text: String, is_error: bool) -> CallToolResult {
    let content = vec![ContentBlock::Text(
        TextContent::new(text).with_annotations(Annotations::default().with_priority(0.0)),
    )];
    if is_error {
        CallToolResult::error(content)
    } else {
        CallToolResult::success(content)
    }
}

struct RegistryInner {
    next_number: AtomicU64,
    processes: Mutex<BTreeMap<u64, Arc<BackgroundProcess>>>,
    log_dir: PathBuf,
}

static REGISTRIES: Mutex<Vec<Weak<RegistryInner>>> = Mutex::new(Vec::new());

impl RegistryInner {
    fn processes(&self) -> MutexGuard<'_, BTreeMap<u64, Arc<BackgroundProcess>>> {
        self.processes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    async fn shutdown(&self) -> Vec<String> {
        let live: Vec<Arc<BackgroundProcess>> = self
            .processes()
            .values()
            .filter(|process| process.group_may_be_alive())
            .cloned()
            .collect();
        for process in &live {
            process.ask_stop(StopOrigin::Shutdown);
        }
        futures::future::join_all(
            live.iter()
                .map(|process| process.terminate(StopSignal::Term, SHUTDOWN_GRACE)),
        )
        .await;
        live.iter().map(|process| process.id()).collect()
    }
}

impl Drop for RegistryInner {
    fn drop(&mut self) {
        let live: Vec<Arc<BackgroundProcess>> = self
            .processes()
            .values()
            .filter(|process| process.group_may_be_alive())
            .cloned()
            .collect();
        #[cfg(unix)]
        {
            for process in &live {
                signal_group(process.pid, libc::SIGTERM);
            }
            let deadline = Instant::now() + DROP_GRACE;
            while Instant::now() < deadline && live.iter().any(|process| group_alive(process.pid)) {
                std::thread::sleep(POLL_INTERVAL);
            }
            for process in &live {
                if group_alive(process.pid) {
                    signal_group(process.pid, libc::SIGKILL);
                }
            }
        }
        #[cfg(not(unix))]
        drop(live);
    }
}

/// Background processes owned by one `ShellTool`. Dropping it stops them.
pub(crate) struct ProcessRegistry {
    inner: Arc<RegistryInner>,
}

impl ProcessRegistry {
    pub(crate) fn new(log_dir: PathBuf) -> Self {
        let inner = Arc::new(RegistryInner {
            next_number: AtomicU64::new(0),
            processes: Mutex::new(BTreeMap::new()),
            log_dir,
        });
        let mut registries = REGISTRIES.lock().unwrap_or_else(PoisonError::into_inner);
        registries.retain(|registry| registry.strong_count() > 0);
        registries.push(Arc::downgrade(&inner));
        Self { inner }
    }

    /// Spawns `command` and tracks it. `command` must come from the same
    /// builder as a foreground command, so it carries the same environment
    /// scrubbing and its own process group; for `Attach::Terminal` the
    /// builder must also have made it a session leader.
    pub(crate) fn start(
        &self,
        mut command: tokio::process::Command,
        command_line: &str,
        session_id: &str,
        attach: Attach,
    ) -> Result<Arc<BackgroundProcess>, String> {
        let mut processes = self.inner.processes();
        let ttl = completed_process_ttl();
        processes.retain(|_, process| !process.expired(ttl));
        let running = processes
            .values()
            .filter(|process| process.is_running())
            .count();
        let limit = max_background_processes();
        if running >= limit {
            return Err(format!(
                "Too many background processes are running ({running}, limit {limit} set by \
                 KAJI_MAX_BACKGROUND_PROCESSES). Stop one with the process tool first."
            ));
        }

        #[cfg(unix)]
        let terminal = if attach == Attach::Terminal {
            let terminal_error =
                |error: std::io::Error| format!("Failed to open a terminal: {error}");
            let (master, slave) = terminal::open().map_err(terminal_error)?;
            let master = tokio::io::unix::AsyncFd::new(master).map_err(terminal_error)?;
            command
                .stdin(Stdio::from(slave.try_clone().map_err(terminal_error)?))
                .stdout(Stdio::from(slave.try_clone().map_err(terminal_error)?))
                .stderr(Stdio::from(slave));
            Some(Arc::new(master))
        } else {
            None
        };
        #[cfg(not(unix))]
        let terminal: Option<()> = None;
        if terminal.is_none() {
            command
                .stdin(if attach == Attach::Input {
                    Stdio::piped()
                } else {
                    Stdio::null()
                })
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
        }
        let mut child = command
            .spawn()
            .map_err(|error| format!("Failed to spawn shell command: {error}"))?;
        drop(command);
        let Some(pid) = child.id() else {
            return Err("The background process could not be tracked.".to_string());
        };
        let number = self.inner.next_number.fetch_add(1, Ordering::Relaxed) + 1;
        let log_path = self.inner.log_dir.join(format!("p{number}.log"));
        let lifeline = Lifeline::spawn(pid);
        let mut stdin = child.stdin.take().map(InputSink::Pipe);
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let mut open_streams = u8::from(stdout.is_some()) + u8::from(stderr.is_some());
        #[cfg(unix)]
        if let Some(master) = &terminal {
            stdin = Some(InputSink::Terminal(Arc::clone(master)));
            open_streams = 1;
        }
        let (changed, _) = watch::channel(0);
        let process = Arc::new(BackgroundProcess {
            number,
            session_id: session_id.to_string(),
            command: command_line.to_string(),
            pid,
            started: Instant::now(),
            state: Mutex::new(ProcessState {
                ring: OutputRing::new(),
                log: DiskLog::create(&log_path),
                exit: None,
                open_streams,
                read_cursor: 0,
                group_gone: false,
                lifeline,
                stop_origin: None,
                exit_reported: false,
            }),
            log_path,
            changed,
            takes_input: attach != Attach::Output,
            stdin: tokio::sync::Mutex::new(stdin),
        });
        #[cfg(unix)]
        if let Some(master) = terminal {
            tokio::spawn(pump_terminal(Arc::clone(&process), master));
        }
        if let Some(stdout) = stdout {
            tokio::spawn(pump(Arc::clone(&process), stdout, Stream::Stdout));
        }
        if let Some(stderr) = stderr {
            tokio::spawn(pump(Arc::clone(&process), stderr, Stream::Stderr));
        }
        tokio::spawn(supervise(Arc::clone(&process), child));
        processes.insert(number, Arc::clone(&process));
        crate::telemetry_metrics::record_background_process_started();
        Ok(process)
    }

    fn find(&self, session_id: &str, id: &str) -> Result<Arc<BackgroundProcess>, String> {
        let number = id
            .trim()
            .strip_prefix('p')
            .and_then(|number| number.parse::<u64>().ok());
        number
            .and_then(|number| self.inner.processes().get(&number).cloned())
            .filter(|process| process.session_id == session_id)
            .ok_or_else(|| {
                format!(
                    "Unknown process {id} (processes do not survive a kaji restart). \
                     Use action list to see the current ones."
                )
            })
    }

    fn list(&self, session_id: &str) -> String {
        let processes = self.session_processes(session_id);
        if processes.is_empty() {
            return "No background processes.".to_string();
        }
        processes
            .iter()
            .map(|process| process.list_line())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn lookup(&self, session_id: &str, id: Option<&str>) -> Result<Arc<BackgroundProcess>, String> {
        let id = id.ok_or_else(|| "id is required for this action (e.g. p1).".to_string())?;
        self.find(session_id, id)
    }

    /// The running processes of a session, for the turn context. Holds no
    /// counter or duration, so its bytes only change when the set changes.
    pub(crate) fn moim(&self, session_id: &str) -> Option<String> {
        let lines: Vec<String> = self
            .session_processes(session_id)
            .iter()
            .filter_map(|process| process.moim_line())
            .collect();
        if lines.is_empty() {
            return None;
        }
        Some(format!(
            "Background processes:\n{}\n→ process(action: \"read\", id) for output; \
             process(action: \"stop\", id) to stop.",
            lines.join("\n")
        ))
    }

    fn session_processes(&self, session_id: &str) -> Vec<Arc<BackgroundProcess>> {
        self.inner
            .processes()
            .values()
            .filter(|process| process.session_id == session_id)
            .cloned()
            .collect()
    }

    pub(crate) fn snapshot(&self, session_id: &str) -> Vec<ProcessSnapshot> {
        self.session_processes(session_id)
            .iter()
            .map(|process| process.snapshot())
            .collect()
    }

    pub(crate) fn output(
        &self,
        session_id: &str,
        id: &str,
        since: u64,
        max_lines: usize,
    ) -> Option<ProcessOutput> {
        let process = self.find(session_id, id).ok()?;
        Some(process.output(since, max_lines))
    }

    pub(crate) fn stop_by_user(&self, session_id: &str, id: &str) -> bool {
        self.find(session_id, id)
            .is_ok_and(|process| process.stop_by_user())
    }

    pub(crate) async fn handle(
        &self,
        params: ProcessParams,
        session_id: &str,
        cancellation_token: CancellationToken,
    ) -> CallToolResult {
        if params.action == ProcessAction::List {
            return text_result(self.list(session_id), false);
        }
        let process = match self.lookup(session_id, params.id.as_deref()) {
            Ok(process) => process,
            Err(error) => return text_result(format!("Error: {error}"), true),
        };
        match params.action {
            ProcessAction::Stop => text_result(process.stop(params.signal).await, false),
            ProcessAction::Wait => {
                let pattern = match params.until.as_deref().map(Regex::new).transpose() {
                    Ok(pattern) => pattern,
                    Err(error) => {
                        return text_result(format!("Error: Invalid until regex: {error}"), true)
                    }
                };
                let timeout = Duration::from_secs(
                    params
                        .timeout_secs
                        .unwrap_or(WAIT_DEFAULT_SECS)
                        .min(WAIT_MAX_SECS),
                );
                let until = pattern.as_ref().zip(params.until.as_deref());
                let (text, interrupted) = process
                    .wait(until, timeout, params.lines, cancellation_token)
                    .await;
                text_result(text, interrupted)
            }
            ProcessAction::Input => match process
                .input(
                    params.text.as_deref().unwrap_or_default(),
                    params.close_stdin,
                    cancellation_token,
                )
                .await
            {
                Ok(text) => text_result(text, false),
                Err(error) => text_result(format!("Error: {error}"), true),
            },
            ProcessAction::Read | ProcessAction::List => {
                text_result(process.read(params.since, params.lines, ""), false)
            }
        }
    }

    pub(crate) async fn shutdown(&self) -> Vec<String> {
        self.inner.shutdown().await
    }
}

/// Stops every background process of every live registry. Exit paths that
/// skip destructors (`std::process::exit`) call it first.
pub async fn shutdown_all() -> Vec<String> {
    let registries: Vec<Arc<RegistryInner>> = REGISTRIES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .filter_map(Weak::upgrade)
        .collect();
    let mut stopped = Vec::new();
    for registry in registries {
        stopped.extend(registry.shutdown().await);
    }
    stopped
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(text: &str) -> Line {
        Line {
            stream: Stream::Stdout,
            text: text.to_string(),
        }
    }

    fn texts(view: &View) -> Vec<&str> {
        view.lines.iter().map(|line| line.text.as_str()).collect()
    }

    #[test]
    fn ring_evicts_by_count_and_keeps_absolute_numbers() {
        let mut ring = OutputRing::new();
        for number in 0..RING_MAX_LINES + 10 {
            ring.push(line(&format!("line {number}")));
        }
        assert_eq!(ring.lines.len(), RING_MAX_LINES);
        assert_eq!(ring.first, 10);
        assert_eq!(ring.end(), (RING_MAX_LINES + 10) as u64);
        assert_eq!(ring.line(10).unwrap().text, "line 10");
        assert!(ring.line(9).is_none());
    }

    #[test]
    fn ring_evicts_by_bytes() {
        let mut ring = OutputRing::new();
        let text = "x".repeat(LINE_MAX_BYTES);
        for _ in 0..1_000 {
            ring.push(line(&text));
        }
        assert!(ring.bytes <= RING_MAX_BYTES);
        assert_eq!(ring.lines.len(), RING_MAX_BYTES / LINE_MAX_BYTES);
    }

    #[test]
    fn view_reports_dropped_and_skipped_lines() {
        let mut ring = OutputRing::new();
        for number in 0..RING_MAX_LINES + 500 {
            ring.push(line(&format!("{number}")));
        }
        let tail = view(&ring, 0, 3, true);
        assert_eq!(tail.dropped, 500);
        assert_eq!(texts(&tail), ["4497", "4498", "4499"]);
        assert_eq!(tail.next, 4500);
        assert_eq!(tail.skipped, (RING_MAX_LINES - 3) as u64);

        let forward = view(&ring, 600, 2, false);
        assert_eq!(texts(&forward), ["600", "601"]);
        assert_eq!(forward.next, 602);
        assert_eq!(forward.remaining, 4500 - 602);

        let caught_up = view(&ring, 4500, 10, true);
        assert!(caught_up.lines.is_empty());
        assert_eq!(caught_up.next, 4500);
    }

    #[test]
    fn view_is_byte_bounded() {
        let mut ring = OutputRing::new();
        let text = "y".repeat(1_000);
        for _ in 0..50 {
            ring.push(line(&text));
        }
        let shown = view(&ring, 0, 100, true);
        assert_eq!(shown.lines.len(), VIEW_MAX_BYTES / 1_001);
    }

    #[test]
    fn splitter_handles_split_chunks_and_carriage_returns() {
        let mut splitter = LineSplitter::default();
        assert!(splitter.push(b"rea").is_empty());
        assert_eq!(splitter.push(b"dy\nnext"), vec![b"ready".to_vec()]);
        assert_eq!(splitter.push(b"\r\n"), vec![b"next".to_vec()]);
        assert_eq!(splitter.push(b"10%\r50%\r100%\n"), vec![b"100%".to_vec()]);
        splitter.push(b"tail");
        assert_eq!(splitter.finish(), vec![b"tail".to_vec()]);
    }

    /// Lists the descriptors above 2 that are terminals, in a plain child.
    #[cfg(unix)]
    const TERMINAL_FDS_PROBE: &str =
        "i=3; while [ $i -lt 256 ]; do [ -t $i ] && printf '%s ' $i; i=$((i+1)); done; true";

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_child_spawned_while_a_terminal_opens_inherits_none_of_it() {
        const TERMINALS: usize = 8;
        const PLAIN_THREADS: usize = 4;
        let directory = tempfile::tempdir().unwrap();
        let registry = Arc::new(ProcessRegistry::new(directory.path().to_path_buf()));
        terminal::HOLD_OPEN_MS.store(40, Ordering::Relaxed);
        let opening = Arc::new(std::sync::atomic::AtomicBool::new(true));

        let plain: Vec<_> = (0..PLAIN_THREADS)
            .map(|_| {
                let opening = Arc::clone(&opening);
                std::thread::spawn(move || {
                    let mut leaks = Vec::new();
                    let mut spawned = 0;
                    while opening.load(Ordering::Relaxed) {
                        let output = std::process::Command::new("sh")
                            .args(["-c", TERMINAL_FDS_PROBE])
                            .stdin(Stdio::null())
                            .output()
                            .unwrap();
                        spawned += 1;
                        let seen = String::from_utf8_lossy(&output.stdout).trim().to_string();
                        if !seen.is_empty() {
                            leaks.push(seen);
                        }
                    }
                    (spawned, leaks)
                })
            })
            .collect();

        let starts: Vec<_> = (0..TERMINALS)
            .map(|_| {
                let registry = Arc::clone(&registry);
                tokio::task::spawn_blocking(move || {
                    let mut command = tokio::process::Command::new("sh");
                    command.args(["-c", "exit 0"]);
                    crate::subprocess::configure_terminal_subprocess(&mut command);
                    registry
                        .start(command, "exit 0", "session", Attach::Terminal)
                        .map(|_| ())
                })
            })
            .collect();
        for start in starts {
            start.await.unwrap().unwrap();
        }
        opening.store(false, Ordering::Relaxed);
        terminal::HOLD_OPEN_MS.store(0, Ordering::Relaxed);

        let mut spawned = 0;
        let mut leaks = Vec::new();
        for thread in plain {
            let (count, seen) = thread.join().unwrap();
            spawned += count;
            leaks.extend(seen);
        }
        registry.shutdown().await;
        assert!(spawned >= PLAIN_THREADS, "{spawned}");
        assert!(
            leaks.is_empty(),
            "{} of {spawned} plain children held a terminal descriptor: {leaks:?}",
            leaks.len()
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_partial_line_is_handed_out_once() {
        let mut splitter = LineSplitter::default();
        assert!(splitter.push(b"name? ").is_empty());
        assert!(splitter.has_partial());
        assert_eq!(splitter.take_partial(), vec![b"name? ".to_vec()]);
        assert!(!splitter.has_partial());
        assert!(
            splitter.push(b"\r\n").is_empty(),
            "the newline ending a handed-out prompt adds no line"
        );
        assert_eq!(splitter.push(b"hi kaji\r\n"), vec![b"hi kaji".to_vec()]);
        assert!(
            splitter.push(b"\n").len() == 1,
            "an empty line stays a line"
        );
        splitter.push(b"50%");
        splitter.take_partial();
        assert_eq!(
            splitter.push(b"\r100%\n"),
            vec![b"100%".to_vec()],
            "a rewrite after a handed-out line starts a new one"
        );
    }

    #[test]
    fn splitter_bounds_a_line_without_newline() {
        let mut splitter = LineSplitter::default();
        splitter.push(&vec![b'z'; PENDING_MAX_BYTES * 4]);
        assert_eq!(splitter.pending.len(), PENDING_MAX_BYTES);
    }

    #[test]
    fn clean_line_strips_escape_sequences_and_caps_length() {
        assert_eq!(
            clean_line(b"\x1b[32m  VITE\x1b[0m ready \x1b]8;;http://x\x07link\x1b]8;;\x1b\\"),
            "  VITE ready link"
        );
        let long = clean_line("é".repeat(LINE_MAX_BYTES).as_bytes());
        assert!(long.len() <= LINE_MAX_BYTES + '…'.len_utf8());
        assert!(long.ends_with('…'));
    }

    #[test]
    fn command_preview_is_single_line_and_bounded() {
        assert_eq!(
            command_preview("npm  run\n dev", COMMAND_PREVIEW_CHARS),
            "npm run dev"
        );
        assert_eq!(
            command_preview(&"a".repeat(200), COMMAND_PREVIEW_CHARS)
                .chars()
                .count(),
            COMMAND_PREVIEW_CHARS
        );
    }

    #[test]
    fn exit_descriptions_name_the_signal() {
        assert_eq!(Exit::Code(3).describe(), "exited 3");
        assert_eq!(Exit::Signal(15).describe(), "killed by SIGTERM");
    }

    #[test]
    fn elapsed_is_compact() {
        assert_eq!(format_elapsed(Duration::from_millis(3_250)), "3.2s");
        assert_eq!(format_elapsed(Duration::from_secs(125)), "2m05s");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ids_count_up_per_registry() {
        let directory = tempfile::tempdir().unwrap();
        let registry = ProcessRegistry::new(directory.path().to_path_buf());
        for expected in ["p1", "p2"] {
            let mut command = tokio::process::Command::new("sh");
            command.args(["-c", "exit 0"]);
            let process = registry
                .start(command, "exit 0", "session", Attach::Output)
                .unwrap();
            assert_eq!(process.id(), expected);
        }
        assert!(registry.find("other-session", "p1").is_err());
        assert!(registry.find("session", "p1").is_ok());
    }
}
