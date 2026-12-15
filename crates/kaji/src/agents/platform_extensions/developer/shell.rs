#[cfg(windows)]
use std::path::Path;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
#[cfg(not(windows))]
use std::sync::Arc;
#[cfg(not(windows))]
use std::sync::Mutex;
use std::time::Duration;

use rmcp::model::{Annotations, CallToolResult, ContentBlock, TextContent};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, BufReader};
#[cfg(not(windows))]
use tokio::sync::OnceCell;
#[cfg(not(windows))]
use tokio::task::JoinHandle;
use tokio_stream::{wrappers::SplitStream, StreamExt};
use tokio_util::sync::CancellationToken;

use crate::agents::tool_execution::{ToolCallNotificationEmitter, INTERRUPTED_RESPONSE};
use crate::subprocess::configure_subprocess;

use super::process::{Attach, ProcessOutput, ProcessParams, ProcessRegistry, ProcessSnapshot};
#[cfg(not(windows))]
use super::process::{WaitOutcome, START_DEFAULT_WAIT_SECS};
use super::sandbox::{ShellSandbox, WorkspaceSandbox};
pub use super::shell_output_streaming::{
    parse_shell_output_notification, ShellOutputNotificationChunk, ShellOutputNotificationParams,
    ShellOutputStream, DEVELOPER_SHELL_OUTPUT_NOTIFICATION_METHOD,
};
use super::shell_output_streaming::{ShellOutputBatcher, SHELL_LIVE_OUTPUT_FLUSH_INTERVAL};

/// Check if the current process is running inside a Flatpak sandbox.
///
/// When inside Flatpak, shell commands must be wrapped with `flatpak-spawn --host`
/// to execute on the host system rather than inside the sandbox.
#[cfg(not(windows))]
pub(crate) fn is_flatpak() -> bool {
    std::path::Path::new("/.flatpak-info").exists()
}

#[cfg(not(windows))]
const FLATPAK_HOST_ARGS: [&str; 2] = ["--host", "--watch-bus"];

#[cfg(not(windows))]
pub(crate) fn flatpak_spawn_command() -> tokio::process::Command {
    let mut command = tokio::process::Command::new("flatpak-spawn");
    command.args(FLATPAK_HOST_ARGS);
    command
}

#[cfg(not(windows))]
fn flatpak_spawn_process() -> std::process::Command {
    let mut command = std::process::Command::new("flatpak-spawn");
    command.args(FLATPAK_HOST_ARGS);
    command
}

#[cfg(not(windows))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UnixShellFlavor {
    Posix,
    Nushell,
}

#[cfg(not(windows))]
fn unix_shell_flavor(shell: &str) -> UnixShellFlavor {
    let name = std::path::Path::new(shell)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or(shell)
        .to_ascii_lowercase();

    match name.as_str() {
        "nu" | "nushell" => UnixShellFlavor::Nushell,
        _ => UnixShellFlavor::Posix,
    }
}

#[cfg(not(windows))]
fn unix_login_shell_command_args(shell: &str) -> [&'static str; 4] {
    let probe = match unix_shell_flavor(shell) {
        UnixShellFlavor::Nushell => "print ($env.PATH | str join (char esep))",
        UnixShellFlavor::Posix => "echo $PATH",
    };

    ["-l", "-i", "-c", probe]
}

#[cfg(not(windows))]
fn unix_shell_command_args(command_line: &str) -> [&str; 2] {
    ["-c", command_line]
}

/// Resolve the shell used to run Developer extension commands on Windows,
/// respecting `KAJI_SHELL`.
///
/// Defaults to `cmd` when `KAJI_SHELL` is unset. The invocation flags are
/// chosen automatically from the executable name in `build_shell_command`,
/// so callers only ever provide a bare executable path or name — see that
/// function for the flag mapping.
#[cfg(windows)]
fn windows_shell() -> String {
    std::env::var("KAJI_SHELL").unwrap_or_else(|_| "cmd".to_string())
}

/// Short, human-readable name of a shell path (the file stem), used both to
/// pick the right argument style on Windows and to tell the LLM which
/// dialect to write in the tool description.
#[cfg(windows)]
fn shell_basename(shell: &str) -> String {
    Path::new(shell)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("cmd")
        .to_lowercase()
}

#[cfg(not(windows))]
fn shell_basename(shell: &str) -> String {
    std::path::Path::new(shell)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(shell)
        .to_string()
}

/// Basename of the shell the `shell` tool will invoke, for use in the tool
/// description so the LLM knows which dialect to write.
#[cfg(windows)]
pub fn shell_display_name() -> String {
    shell_basename(&windows_shell())
}

#[cfg(not(windows))]
pub fn shell_display_name() -> String {
    if std::env::var_os(super::sandbox::SANDBOX_ENV).as_deref()
        == Some(std::ffi::OsStr::new("workspace"))
    {
        return "bash (workspace sandbox; network blocked)".to_string();
    }
    shell_basename(&unix_shell())
}

/// The shell tool runs commands with `-c "..."`, and LLMs routinely emit
/// POSIX-style patterns such as heredocs (`cat <<EOF > file`), `$VAR`
/// expansion, and `2>&1` redirection. Non-POSIX shells (fish, csh, tcsh,
/// nu, ...) reject or mis-interpret these, so we don't auto-select based
/// on `$SHELL`: we check whether `bash` is on PATH and otherwise fall back
/// to `sh`. Users who really want their login shell can opt in via
/// `KAJI_SHELL`.
#[cfg(not(windows))]
fn unix_shell() -> String {
    if let Ok(shell) = std::env::var("KAJI_SHELL") {
        return shell;
    }
    if which::which("bash").is_ok() {
        "bash".to_string()
    } else {
        "sh".to_string()
    }
}

const OUTPUT_LIMIT_LINES: usize = 2000;
pub const OUTPUT_LIMIT_BYTES: usize = 50_000;
const OUTPUT_PREVIEW_LINES: usize = 50;
const OUTPUT_PREVIEW_BYTES: usize = 10_000;

const OUTPUT_SLOTS: usize = 8;

/// Result of truncating command output.
struct TruncateResult {
    /// The (possibly truncated) text to display.
    text: String,
    /// When output was truncated, the path where the full output was saved
    /// and a human-readable reason for the truncation.
    truncation: Option<TruncationInfo>,
}

struct TruncationInfo {
    path: PathBuf,
    reason: String,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct ShellParams {
    pub command: String,
    /// Maximum time in seconds to allow the command to run before it is killed.
    /// If omitted, defaults to DEFAULT_EXTENSION_TIMEOUT.
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    /// Run in the background: returns id pN and the first output; timeout_secs is the wait before returning (default 15). See the process tool. Use unbuffered output (python3 -u).
    #[serde(default)]
    pub background: bool,
    /// background: return when an output line matches this regex.
    #[serde(default)]
    pub wait_for: Option<String>,
    /// background: keep stdin open for input.
    #[serde(default)]
    pub stdin: bool,
    /// background: run on a 120x40 terminal, for programs that need one; output merged, prompts without newline shown.
    #[serde(default)]
    pub tty: bool,
}

#[derive(Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct ShellOutput {
    pub stdout: String,
    pub stderr: String,
    /// Process exit code. 0 indicates success, non-zero indicates failure.
    /// Absent if the process was killed (e.g. timeout).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// True if the command was killed because it exceeded the timeout.
    #[serde(default)]
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub timed_out: bool,
    /// True if output collection was cut short after the shell exited.
    #[serde(default)]
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub output_truncated: bool,
    /// Error reported by output collection after process exit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_collection_error: Option<String>,
    /// Id of the background process this call started.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub process_id: Option<String>,
    /// True if the background process was still running when the call returned.
    #[serde(default)]
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub running: bool,
    /// Line cursor to pass as `since` to the next process read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next: Option<u64>,
}

/// Resolve the user's full PATH by running a login shell.
///
/// When kajid is launched from a desktop app (e.g. Electron), it may inherit
/// a minimal PATH like `/usr/bin:/bin`. This function spawns a login shell to
/// source the user's profile and recover the full PATH.
#[cfg(not(windows))]
pub(crate) fn resolve_login_shell_path(filtered_environment: &[String]) -> Option<String> {
    use process_wrap::std::{CommandWrap, ProcessSession};

    let shell = unix_shell();
    let mut cmd = CommandWrap::from(login_shell_probe(
        &shell,
        filtered_environment,
        is_flatpak(),
    ));

    cmd.command_mut()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    // Spawn in a new session so that bash's interactive job-control setup
    // (TIOCSPGRP) cannot steal the terminal foreground from kaji, which
    // would cause kaji to receive SIGTTIN and be suspended on startup.
    cmd.wrap(ProcessSession);

    let mut child = cmd.spawn().ok()?;

    let mut stdout = child.stdout().take()?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        use std::io::Read;
        if stdout.read_to_end(&mut buf).is_ok() {
            let _ = tx.send(buf);
        }
    });

    match rx.recv_timeout(Duration::from_secs(5)) {
        Ok(buf)
            if child
                .wait()
                .is_ok_and(|s: std::process::ExitStatus| s.success()) =>
        {
            // Take the last non-empty line — interactive shells may emit
            // extra output from profile scripts before our echo.
            String::from_utf8_lossy(&buf)
                .lines()
                .rev()
                .find(|line| !line.trim().is_empty())
                .map(|line| line.trim().to_string())
                .filter(|path| !path.is_empty())
        }
        _ => {
            let _ = child.kill();
            None
        }
    }
}

#[cfg(not(windows))]
fn login_shell_probe(shell: &str, keys: &[String], flatpak: bool) -> std::process::Command {
    let mut command = if flatpak {
        let mut command = flatpak_spawn_process();
        for key in keys {
            command.arg(format!("--unset-env={key}"));
        }
        command.arg(shell);
        command
    } else {
        std::process::Command::new(shell)
    };
    command.args(unix_login_shell_command_args(shell));
    for key in keys {
        command.env_remove(key);
    }
    command
}

/// Resolves the user's login-shell PATH in the background.
///
/// Spawned at `ShellTool` construction so the ~hundreds-of-ms cost of sourcing
/// the user's shell profile overlaps with the rest of agent setup and the
/// first LLM turn. The first `shell` invocation awaits the result; subsequent
/// invocations read from the cached cell.
#[cfg(not(windows))]
struct LoginPath {
    cell: OnceCell<Option<Arc<str>>>,
    handle: Mutex<Option<JoinHandle<Option<String>>>>,
}

#[cfg(not(windows))]
impl LoginPath {
    fn spawn() -> Self {
        let handle = tokio::spawn(async {
            let environment = filtered_shell_environment().await;
            tokio::task::spawn_blocking(move || resolve_login_shell_path(&environment))
                .await
                .ok()
                .flatten()
        });
        Self {
            cell: OnceCell::new(),
            handle: Mutex::new(Some(handle)),
        }
    }

    fn resolved(value: Option<String>) -> Self {
        let cell = OnceCell::new();
        let _ = cell.set(value.map(Arc::from));
        Self {
            cell,
            handle: Mutex::new(None),
        }
    }

    async fn get(&self) -> Option<Arc<str>> {
        self.cell
            .get_or_init(|| async {
                let handle = self
                    .handle
                    .lock()
                    .expect("login_path mutex poisoned")
                    .take();
                match handle {
                    Some(h) => h.await.ok().flatten().map(Arc::from),
                    None => None,
                }
            })
            .await
            .clone()
    }
}

const SANDBOX_BACKGROUND_REFUSAL: &str = "Background processes are refused under KAJI_SHELL_SANDBOX=workspace: the sandbox blocks network access, so a background server would be unreachable, and on Linux it holds an exclusive workspace lock for the whole command, which would block every later shell call. Run the command in the foreground or turn the sandbox off.";

const SANDBOX_FAILURE_NOTICE: &str = "\n\nThis command ran in the kaji workspace shell sandbox (KAJI_SHELL_SANDBOX=workspace): network access, writes outside the workspace and reads outside the allowed system and tool directories are blocked. Errors such as \"Operation not permitted\" or an unresolvable host come from the sandbox.";

pub struct ShellTool {
    output_dir: tempfile::TempDir,
    call_index: AtomicUsize,
    sandbox: ShellSandbox,
    processes: ProcessRegistry,
    #[cfg(not(windows))]
    login_path: LoginPath,
}

impl ShellTool {
    pub fn new(use_login_shell_path: bool) -> std::io::Result<Self> {
        let sandbox = ShellSandbox::from_env().map_err(std::io::Error::other)?;
        #[cfg(windows)]
        let _unused = use_login_shell_path;
        let output_dir = tempfile::tempdir()?;
        let processes = ProcessRegistry::new(output_dir.path().to_path_buf());
        Ok(Self {
            output_dir,
            call_index: AtomicUsize::new(0),
            sandbox,
            processes,
            #[cfg(not(windows))]
            login_path: if use_login_shell_path && sandbox == ShellSandbox::Off {
                LoginPath::spawn()
            } else {
                LoginPath::resolved(None)
            },
        })
    }

    #[cfg(test)]
    pub fn new_for_test() -> std::io::Result<Self> {
        let output_dir = tempfile::tempdir()?;
        let processes = ProcessRegistry::new(output_dir.path().to_path_buf());
        Ok(Self {
            output_dir,
            call_index: AtomicUsize::new(0),
            sandbox: ShellSandbox::Off,
            processes,
            #[cfg(not(windows))]
            login_path: LoginPath::resolved(None),
        })
    }

    fn visible_text(text: impl Into<String>) -> ContentBlock {
        ContentBlock::Text(
            TextContent::new(text).with_annotations(Annotations::default().with_priority(0.0)),
        )
    }

    pub async fn shell(&self, params: ShellParams) -> CallToolResult {
        self.shell_with_cwd(params, None, None, CancellationToken::new())
            .await
    }

    pub async fn shell_with_cwd(
        &self,
        params: ShellParams,
        working_dir: Option<&std::path::Path>,
        session_id: Option<&str>,
        cancellation_token: CancellationToken,
    ) -> CallToolResult {
        self.shell_with_cwd_and_emitter(params, working_dir, session_id, None, cancellation_token)
            .await
    }

    pub(crate) async fn shell_with_cwd_and_emitter(
        &self,
        params: ShellParams,
        working_dir: Option<&std::path::Path>,
        session_id: Option<&str>,
        notification_emitter: Option<ToolCallNotificationEmitter>,
        cancellation_token: CancellationToken,
    ) -> CallToolResult {
        if params.command.trim().is_empty() {
            return Self::error_result("Command cannot be empty.", None);
        }
        if params.background {
            return self
                .start_background(
                    params,
                    working_dir,
                    session_id,
                    notification_emitter,
                    cancellation_token,
                )
                .await;
        }
        if params.wait_for.is_some() {
            return Self::error_result("wait_for requires background: true.", None);
        }
        if params.stdin {
            return Self::error_result("stdin requires background: true.", None);
        }
        if params.tty {
            return Self::error_result("tty requires background: true.", None);
        }

        #[cfg(not(windows))]
        let login_path = self.login_path.get().await;
        #[cfg(not(windows))]
        let login_path_ref = login_path.as_deref();
        #[cfg(windows)]
        let login_path_ref: Option<&str> = None;

        let execution = match run_command(
            &params.command,
            params.timeout_secs,
            ShellCommandContext {
                working_dir,
                login_path: login_path_ref,
                session_id,
                sandbox: self.sandbox,
            },
            notification_emitter,
            cancellation_token,
        )
        .await
        {
            Ok(execution) => execution,
            Err(error) => return Self::error_result(&error, None),
        };

        // Derive stdout, stderr, and interleaved display from the single tagged-line buffer
        let (raw_stdout, raw_stderr, interleaved) = split_lines(&execution.lines);

        let output_dir = self.output_dir.path();
        let slot = self.call_index.fetch_add(1, Ordering::Relaxed) % OUTPUT_SLOTS;
        let stdout_result = if raw_stdout.is_empty() {
            TruncateResult {
                text: String::new(),
                truncation: None,
            }
        } else {
            match truncate_output(&raw_stdout, &format!("stdout-{slot}"), output_dir) {
                Ok(r) => r,
                Err(error) => return Self::error_result(&error, None),
            }
        };
        let stderr_result = if raw_stderr.is_empty() {
            TruncateResult {
                text: String::new(),
                truncation: None,
            }
        } else {
            match truncate_output(&raw_stderr, &format!("stderr-{slot}"), output_dir) {
                Ok(r) => r,
                Err(error) => return Self::error_result(&error, None),
            }
        };

        let shell_output = ShellOutput {
            stdout: stdout_result.text,
            stderr: stderr_result.text,
            exit_code: execution.exit_code,
            timed_out: execution.timed_out,
            output_truncated: execution.output_truncated,
            output_collection_error: execution.output_collection_error.clone(),
            ..Default::default()
        };
        let structured_content = serde_json::to_value(&shell_output).ok();
        let render_result = match render_output(&interleaved, &format!("output-{slot}"), output_dir)
        {
            Ok(r) => r,
            Err(error) => return Self::error_result(&error, None),
        };
        let mut rendered = render_result.text;

        // Collect truncation notices from stdout, stderr, and interleaved output.
        // These are delivered as a separate Content block so the model sees them as
        // instructions rather than part of the command's data output.
        let truncation_notices: Vec<String> = [
            &stdout_result.truncation,
            &stderr_result.truncation,
            &render_result.truncation,
        ]
        .iter()
        .filter_map(|t| t.as_ref().map(truncation_notice))
        .collect();

        let is_error = if execution.cancelled {
            rendered = if interleaved.is_empty() {
                INTERRUPTED_RESPONSE.to_string()
            } else {
                format!("{rendered}\n\n{INTERRUPTED_RESPONSE}")
            };
            true
        } else if execution.timed_out {
            rendered.push_str(&format!(
                "\n\nCommand timed out after {} seconds",
                resolve_shell_timeout(params.timeout_secs)
            ));
            true
        } else {
            execution.exit_code.unwrap_or(1) != 0
        };

        if execution.output_truncated {
            rendered.push_str(
                "\n\nOutput may be incomplete because stream draining timed out after process exit.",
            );
        }
        if let Some(error) = &execution.output_collection_error {
            rendered.push_str(&format!(
                "\n\nOutput collection error occurred; output may be incomplete: {error}"
            ));
        }

        let is_error = is_error || execution.output_collection_error.is_some();

        if is_error {
            if let Some(code) = execution.exit_code.filter(|c| *c != 0) {
                rendered.push_str(&format!("\n\nCommand exited with code {code}"));
            }
            if self.sandbox == ShellSandbox::Workspace && !execution.cancelled {
                rendered.push_str(SANDBOX_FAILURE_NOTICE);
            }
            let mut error_blocks = vec![Self::visible_text(rendered)];
            if !truncation_notices.is_empty() {
                error_blocks.push(Self::visible_text(truncation_notices.join("\n")));
            }
            let mut result = CallToolResult::error(error_blocks);
            result.structured_content = structured_content;
            return result;
        }

        let mut content_blocks = vec![Self::visible_text(rendered)];
        if !truncation_notices.is_empty() {
            content_blocks.push(Self::visible_text(truncation_notices.join("\n")));
        }
        let mut result = CallToolResult::success(content_blocks);
        result.structured_content = structured_content;
        result
    }

    #[cfg(windows)]
    async fn start_background(
        &self,
        _params: ShellParams,
        _working_dir: Option<&std::path::Path>,
        _session_id: Option<&str>,
        _notification_emitter: Option<ToolCallNotificationEmitter>,
        _cancellation_token: CancellationToken,
    ) -> CallToolResult {
        Self::error_result(
            "Background processes are not supported on Windows yet.",
            None,
        )
    }

    #[cfg(not(windows))]
    async fn start_background(
        &self,
        params: ShellParams,
        working_dir: Option<&std::path::Path>,
        session_id: Option<&str>,
        notification_emitter: Option<ToolCallNotificationEmitter>,
        cancellation_token: CancellationToken,
    ) -> CallToolResult {
        if self.sandbox == ShellSandbox::Workspace {
            return Self::error_result(SANDBOX_BACKGROUND_REFUSAL, None);
        }
        let pattern = match params.wait_for.as_deref().map(regex::Regex::new) {
            None => None,
            Some(Ok(pattern)) => Some(pattern),
            Some(Err(error)) => {
                return Self::error_result(&format!("Invalid wait_for regex: {error}"), None)
            }
        };
        let login_path = self.login_path.get().await;
        let environment = filtered_shell_environment().await;
        let command = build_shell_command(
            &params.command,
            working_dir,
            login_path.as_deref(),
            session_id,
            &environment,
            params.tty,
        );
        let process = match self.processes.start(
            command,
            &params.command,
            session_id.unwrap_or_default(),
            if params.tty {
                Attach::Terminal
            } else if params.stdin {
                Attach::Input
            } else {
                Attach::Output
            },
        ) {
            Ok(process) => process,
            Err(error) => return Self::error_result(&error, None),
        };
        let wait = Duration::from_secs(params.timeout_secs.unwrap_or(START_DEFAULT_WAIT_SECS));
        let outcome = process
            .wait_until(
                pattern.as_ref(),
                0,
                wait,
                notification_emitter,
                cancellation_token,
            )
            .await;
        let extra = match (&outcome, &params.wait_for) {
            (WaitOutcome::Matched, Some(pattern)) => format!(" · matched {pattern:?}"),
            (WaitOutcome::TimedOut, Some(pattern)) => {
                format!(" · no match for {pattern:?} after {}s", wait.as_secs())
            }
            _ => String::new(),
        };
        let report = process.start_report(&extra);
        let running = report.exit.is_none();
        let id = process.id();
        let mut text = report.text.clone();
        let interrupted = matches!(outcome, WaitOutcome::Interrupted);
        if interrupted {
            text.push_str(&format!(
                "\n\n{INTERRUPTED_RESPONSE}; {id} keeps running in the background."
            ));
        } else if running {
            text.push_str(&format!(
                "\n\n{id} keeps running. Use the process tool to read its output or stop it."
            ));
        }
        let shell_output = ShellOutput {
            stdout: report.stdout.clone(),
            stderr: report.stderr.clone(),
            exit_code: report.exit_code(),
            process_id: Some(id),
            running,
            next: Some(report.next),
            ..Default::default()
        };
        let content = vec![Self::visible_text(text)];
        let mut result = if interrupted || report.failed() {
            CallToolResult::error(content)
        } else {
            CallToolResult::success(content)
        };
        result.structured_content = serde_json::to_value(&shell_output).ok();
        result
    }

    pub async fn process(&self, params: ProcessParams, session_id: Option<&str>) -> CallToolResult {
        self.process_with_cancel(params, session_id, CancellationToken::new())
            .await
    }

    /// `cancellation_token` interrupts a wait, never the process.
    pub async fn process_with_cancel(
        &self,
        params: ProcessParams,
        session_id: Option<&str>,
        cancellation_token: CancellationToken,
    ) -> CallToolResult {
        self.processes
            .handle(params, session_id.unwrap_or_default(), cancellation_token)
            .await
    }

    pub(crate) fn process_moim(&self, session_id: &str) -> Option<String> {
        self.processes.moim(session_id)
    }

    pub fn process_snapshot(&self, session_id: &str) -> Vec<ProcessSnapshot> {
        self.processes.snapshot(session_id)
    }

    /// Output for the developer's view; the model's read cursor stays put.
    pub fn process_output(
        &self,
        session_id: &str,
        id: &str,
        since: u64,
        max_lines: usize,
    ) -> Option<ProcessOutput> {
        self.processes.output(session_id, id, since, max_lines)
    }

    /// A stop asked by the developer, outside any tool call: the model learns
    /// of it from the process state, never as a call of its own.
    pub fn stop_process_for_user(&self, session_id: &str, id: &str) -> bool {
        self.processes.stop_by_user(session_id, id)
    }

    /// Stops every background process this tool started; returns their ids.
    pub async fn shutdown_processes(&self) -> Vec<String> {
        self.processes.shutdown().await
    }

    pub fn error_result(message: &str, exit_code: Option<i32>) -> CallToolResult {
        let shell_output = ShellOutput {
            stdout: String::new(),
            stderr: message.to_string(),
            exit_code,
            ..Default::default()
        };
        let mut result = CallToolResult::error(vec![Self::visible_text(message)]);
        result.structured_content = serde_json::to_value(&shell_output).ok();
        result
    }
}

struct ExecutionOutput {
    /// Lines in arrival order, tagged by source: (is_stderr, text)
    lines: Vec<(bool, String)>,
    exit_code: Option<i32>,
    timed_out: bool,
    cancelled: bool,
    output_truncated: bool,
    output_collection_error: Option<String>,
}

/// Kill the shell and everything in its process group.
///
/// `start_kill()` alone only signals the direct child; backgrounded
/// grandchildren (e.g. `some_server &`) would survive as orphans. Because the
/// shell is spawned in its own process group (`configure_subprocess`), SIGKILL
/// to `-pid` reaches the whole tree.
async fn kill_child(child: &mut tokio::process::Child) {
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        crate::subprocess::kill_process_group(pid);
    }
    let _ = child.start_kill();
    let _ = child.wait().await;
}

fn resolve_shell_timeout(timeout_secs: Option<u64>) -> u64 {
    timeout_secs.unwrap_or_else(|| {
        crate::config::Config::global()
            .get_kaji_default_extension_timeout()
            .unwrap_or(crate::config::DEFAULT_EXTENSION_TIMEOUT)
    })
}

struct ShellCommandContext<'a> {
    working_dir: Option<&'a std::path::Path>,
    login_path: Option<&'a str>,
    session_id: Option<&'a str>,
    sandbox: ShellSandbox,
}

async fn run_command(
    command_line: &str,
    timeout_secs: Option<u64>,
    context: ShellCommandContext<'_>,
    notification_emitter: Option<ToolCallNotificationEmitter>,
    cancellation_token: CancellationToken,
) -> Result<ExecutionOutput, String> {
    let timeout_secs = Some(resolve_shell_timeout(timeout_secs));

    let sandbox = if context.sandbox == ShellSandbox::Workspace {
        let directory = context.working_dir.map(std::path::Path::to_path_buf);
        Some(
            tokio::task::spawn_blocking(move || WorkspaceSandbox::prepare(directory.as_deref()))
                .await
                .map_err(|error| error.to_string())?
                .map_err(|error| error.to_string())?,
        )
    } else {
        None
    };
    let mut command = if let Some(sandbox) = &sandbox {
        sandbox
            .command(command_line, context.session_id)
            .map_err(|error| error.to_string())?
    } else {
        let environment = filtered_shell_environment().await;
        build_shell_command(
            command_line,
            context.working_dir,
            context.login_path,
            context.session_id,
            &environment,
            false,
        )
    };

    command.stdout(Stdio::piped());
    command.stderr(Stdio::piped());
    command.stdin(Stdio::null());

    let mut child = command
        .spawn()
        .map_err(|error| format!("Failed to spawn shell command: {}", error))?;
    if let Some(sandbox) = &sandbox {
        sandbox.child_started();
    }
    #[cfg(unix)]
    let sandbox_process_group = sandbox.as_ref().and_then(|_| child.id());

    let child_stdout = child
        .stdout
        .take()
        .ok_or_else(|| "Failed to capture stdout".to_string())?;
    let child_stderr = child
        .stderr
        .take()
        .ok_or_else(|| "Failed to capture stderr".to_string())?;

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let output_task = tokio::spawn(collect_tagged_lines(
        child_stdout,
        child_stderr,
        tx,
        notification_emitter,
    ));
    let abort_handle = output_task.abort_handle();

    let mut timed_out = false;
    let mut cancelled = false;
    let exit_code = if let Some(timeout_secs) = timeout_secs.filter(|value| *value > 0) {
        tokio::select! {
            result = tokio::time::timeout(Duration::from_secs(timeout_secs), child.wait()) => match result {
                Ok(wait_result) => wait_result
                    .map_err(|error| format!("Failed waiting on shell command: {}", error))?
                    .code(),
                Err(_) => {
                    timed_out = true;
                    kill_child(&mut child).await;
                    None
                }
            },
            _ = cancellation_token.cancelled() => {
                cancelled = true;
                kill_child(&mut child).await;
                None
            }
        }
    } else {
        tokio::select! {
            result = child.wait() => result
                .map_err(|error| format!("Failed waiting on shell command: {}", error))?
                .code(),
            _ = cancellation_token.cancelled() => {
                cancelled = true;
                kill_child(&mut child).await;
                None
            }
        }
    };

    #[cfg(unix)]
    if let Some(pid) = sandbox_process_group {
        crate::subprocess::kill_process_group(pid);
    }
    if let Some(sandbox) = &sandbox {
        sandbox.child_reaped();
    }

    const OUTPUT_DRAIN_TIMEOUT_MILLIS: u64 = 500;
    let mut output_collection_error = None;
    let output_truncated = match tokio::time::timeout(
        Duration::from_millis(OUTPUT_DRAIN_TIMEOUT_MILLIS),
        output_task,
    )
    .await
    {
        Ok(Ok(Ok(()))) => false,
        Ok(Ok(Err(e))) => {
            output_collection_error = Some(format!("Failed to collect shell output: {}", e));
            false
        }
        Ok(Err(e)) => {
            output_collection_error = Some(format!("Failed to collect shell output: {}", e));
            false
        }
        Err(_) => {
            tracing::debug!(
                "output drain timed out after {OUTPUT_DRAIN_TIMEOUT_MILLIS}ms (backgrounded process?)"
            );
            abort_handle.abort();
            true
        }
    };

    rx.close();
    let mut lines = Vec::new();
    while let Some(item) = rx.recv().await {
        lines.push(item);
    }

    Ok(ExecutionOutput {
        lines,
        exit_code,
        timed_out,
        cancelled,
        output_truncated,
        output_collection_error,
    })
}

/// Build the `Command` that executes a single command line via the configured shell.
///
/// The invocation flags are selected automatically from the shell executable
/// name, so setting `KAJI_SHELL` to a bare executable is enough — users never
/// need to supply command-style flags themselves:
///
/// - PowerShell (`pwsh`, `powershell`) → `-NoProfile -NonInteractive -Command`
/// - cmd (`cmd`) → `/C`
/// - POSIX shells (bash, zsh, … via Cygwin/MSYS2) → `-c`
///
/// On Unix the default shell (`bash`, falling back to `sh`) is likewise invoked
/// as `<shell> -c <line>`.
fn build_shell_command(
    command_line: &str,
    working_dir: Option<&std::path::Path>,
    login_path: Option<&str>,
    session_id: Option<&str>,
    filtered_environment: &[String],
    terminal: bool,
) -> tokio::process::Command {
    #[cfg(windows)]
    let mut command = {
        let shell = windows_shell();
        let shell_stem = shell_basename(&shell);
        let mut command = tokio::process::Command::new(&shell);
        match shell_stem.as_str() {
            "pwsh" | "powershell" => {
                command.args(["-NoProfile", "-NonInteractive", "-Command", command_line]);
            }
            "cmd" => {
                command.arg("/C").raw_arg(command_line);
            }
            // POSIX-like shells (bash, zsh, etc.) on Windows (e.g. Cygwin/MSYS2)
            _ => {
                command.args(["-c", command_line]);
            }
        }
        if let Some(path) = working_dir {
            command.current_dir(path);
        }
        if let Some(path) = login_path {
            command.env("PATH", path);
        }
        command
    };

    #[cfg(not(windows))]
    let mut command = {
        let shell = unix_shell();

        if is_flatpak() {
            let mut command = flatpak_spawn_command();
            if let Some(dir) = working_dir {
                command.arg(format!("--directory={}", dir.display()));
            }
            if let Some(path) = login_path {
                command.arg(format!("--env=PATH={}", path));
            }
            apply_flatpak_session_environment(&mut command, session_id);
            apply_flatpak_filtered_environment(&mut command, filtered_environment);
            command
                .arg(&shell)
                .args(unix_shell_command_args(command_line));
            command
        } else {
            let mut command = tokio::process::Command::new(shell);
            command.args(unix_shell_command_args(command_line));
            if let Some(path) = working_dir {
                command.current_dir(path);
            }
            if let Some(path) = login_path {
                command.env("PATH", path);
            }
            apply_session_environment(&mut command, session_id);
            command
        }
    };

    #[cfg(windows)]
    apply_session_environment(&mut command, session_id);
    remove_shell_environment(&mut command, filtered_environment);
    #[cfg(unix)]
    if terminal {
        crate::subprocess::configure_terminal_subprocess(&mut command);
        return command;
    }
    #[cfg(windows)]
    let _ = terminal;
    configure_subprocess(&mut command);
    command
}

fn shell_environment_keys(provider_keys: &[String]) -> Vec<String> {
    let mut keys = std::collections::BTreeSet::from(["BASH_ENV".to_owned(), "ENV".to_owned()]);
    for key in provider_keys {
        keys.insert(key.clone());
        keys.insert(key.to_uppercase());
    }
    keys.into_iter().collect()
}

pub(crate) async fn filtered_shell_environment() -> Vec<String> {
    let mut keys = crate::providers::secret_environment_keys().await;
    keys.extend(
        crate::config::connectors::SECRET_ENV_KEYS
            .iter()
            .map(|key| (*key).to_owned()),
    );
    shell_environment_keys(&keys)
}

#[cfg(not(windows))]
fn apply_flatpak_filtered_environment(command: &mut tokio::process::Command, keys: &[String]) {
    for key in keys {
        command.arg(format!("--unset-env={key}"));
    }
}

fn remove_shell_environment(command: &mut tokio::process::Command, keys: &[String]) {
    for key in keys {
        command.env_remove(key);
    }
}

fn apply_session_environment(command: &mut tokio::process::Command, session_id: Option<&str>) {
    if let Some(session_id) = session_id.filter(|id| !id.is_empty()) {
        command.env("AGENT_SESSION_ID", session_id);
    } else {
        command.env_remove("AGENT_SESSION_ID");
    }
}

#[cfg(not(windows))]
fn apply_flatpak_session_environment(
    command: &mut tokio::process::Command,
    session_id: Option<&str>,
) {
    if let Some(session_id) = session_id.filter(|id| !id.is_empty()) {
        command.arg(format!("--env=AGENT_SESSION_ID={session_id}"));
    } else {
        command.arg("--unset-env=AGENT_SESSION_ID");
    }
}

/// Split tagged lines into (stdout, stderr, interleaved) strings.
fn split_lines(lines: &[(bool, String)]) -> (String, String, String) {
    let mut stdout = String::new();
    let mut stderr = String::new();
    let mut interleaved = String::new();
    let mut stdout_started = false;
    let mut stderr_started = false;
    for (i, (is_stderr, text)) in lines.iter().enumerate() {
        if i > 0 {
            interleaved.push('\n');
        }
        interleaved.push_str(text);
        let (target, started) = if *is_stderr {
            (&mut stderr, &mut stderr_started)
        } else {
            (&mut stdout, &mut stdout_started)
        };
        if *started {
            target.push('\n');
        }
        *started = true;
        target.push_str(text);
    }
    (stdout, stderr, interleaved)
}

/// Collect lines from stdout and stderr and send `(is_stderr, line)` tuples to `tx`.
async fn collect_tagged_lines(
    stdout: tokio::process::ChildStdout,
    stderr: tokio::process::ChildStderr,
    tx: tokio::sync::mpsc::UnboundedSender<(bool, String)>,
    notification_emitter: Option<ToolCallNotificationEmitter>,
) -> Result<(), std::io::Error> {
    let stdout_lines = SplitStream::new(BufReader::new(stdout).split(b'\n')).map(|l| (false, l));
    let stderr_lines = SplitStream::new(BufReader::new(stderr).split(b'\n')).map(|l| (true, l));
    let mut merged = stdout_lines.merge(stderr_lines);
    let mut output_batcher = notification_emitter.map(ShellOutputBatcher::new);
    let mut flush_interval = tokio::time::interval_at(
        tokio::time::Instant::now() + SHELL_LIVE_OUTPUT_FLUSH_INTERVAL,
        SHELL_LIVE_OUTPUT_FLUSH_INTERVAL,
    );
    flush_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            tagged_line = merged.next() => {
                let Some((is_stderr, line)) = tagged_line else {
                    break;
                };
                let line = match line {
                    Ok(line) => String::from_utf8_lossy(&line).into_owned(),
                    Err(error) => {
                        if let Some(output_batcher) = output_batcher.as_mut() {
                            output_batcher.flush();
                        }
                        return Err(error);
                    }
                };

                if let Some(output_batcher) = output_batcher.as_mut() {
                    if output_batcher.push_line(is_stderr, &line) {
                        flush_interval.reset();
                    }
                }
                let _ = tx.send((is_stderr, line));
            }
            _ = flush_interval.tick(), if output_batcher.is_some() => {
                if let Some(output_batcher) = output_batcher.as_mut() {
                    output_batcher.flush();
                }
            }
        }
    }

    if let Some(output_batcher) = output_batcher.as_mut() {
        output_batcher.flush();
    }
    Ok(())
}

/// Build a human-readable truncation notice with platform-appropriate commands.
fn truncation_notice(info: &TruncationInfo) -> String {
    let path = info.path.display();
    let commands = if cfg!(windows) {
        "PowerShell commands like `Get-Content -TotalCount 200`, `Select-String`, or \
         `Get-Content | Select-Object -Skip 100 -First 100`"
    } else {
        "shell commands like `head`, `tail`, or `sed -n '100,200p'`"
    };
    format!(
        "[{reason} Full output saved to {path}. \
         Read it with {commands} up to {limit} lines at a time.]",
        reason = info.reason,
        limit = OUTPUT_LIMIT_LINES,
    )
}

fn render_output(
    full_output: &str,
    label: &str,
    output_dir: &std::path::Path,
) -> Result<TruncateResult, String> {
    if full_output.is_empty() {
        return Ok(TruncateResult {
            text: "(no output)".to_string(),
            truncation: None,
        });
    }
    truncate_output(full_output, label, output_dir)
}

fn truncate_output(
    full_output: &str,
    label: &str,
    output_dir: &std::path::Path,
) -> Result<TruncateResult, String> {
    let lines: Vec<&str> = full_output.split('\n').collect();
    let total_lines = lines.len();
    let total_bytes = full_output.len();

    let exceeded_lines = total_lines > OUTPUT_LIMIT_LINES;
    let exceeded_bytes = total_bytes > OUTPUT_LIMIT_BYTES;

    if !exceeded_lines && !exceeded_bytes {
        return Ok(TruncateResult {
            text: full_output.to_string(),
            truncation: None,
        });
    }

    let output_path = save_full_output(full_output, label, output_dir)?;

    let preview_start = total_lines.saturating_sub(OUTPUT_PREVIEW_LINES);
    let preview = truncate_preview_bytes(lines[preview_start..].join("\n"));

    let reason = if exceeded_lines {
        format!("Output exceeded {OUTPUT_LIMIT_LINES} line limit ({total_lines} lines total).")
    } else {
        format!(
            "Output exceeded {} byte limit ({total_bytes} bytes total).",
            OUTPUT_LIMIT_BYTES
        )
    };

    Ok(TruncateResult {
        text: preview,
        truncation: Some(TruncationInfo {
            path: output_path,
            reason,
        }),
    })
}

/// Keep the preview's tail within OUTPUT_PREVIEW_BYTES so lines without
/// newlines (progress bars using `\r`, minified or base64 content) cannot
/// smuggle an unbounded preview past the line-based truncation.
#[allow(clippy::string_slice)] // The start index is snapped to a char boundary.
fn truncate_preview_bytes(preview: String) -> String {
    if preview.len() <= OUTPUT_PREVIEW_BYTES {
        return preview;
    }
    let mut start = preview.len() - OUTPUT_PREVIEW_BYTES;
    while !preview.is_char_boundary(start) {
        start += 1;
    }
    preview[start..].to_string()
}

fn save_full_output(
    output: &str,
    label: &str,
    output_dir: &std::path::Path,
) -> Result<PathBuf, String> {
    let path = output_dir.join(label);
    std::fs::write(&path, output).map_err(|e| format!("Failed to write output buffer: {e}"))?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::model::ContentBlock;

    fn extract_text(result: &CallToolResult) -> &str {
        match &result.content[0] {
            ContentBlock::Text(text) => &text.text,
            _ => panic!("expected text"),
        }
    }

    fn extract_shell_output(result: &CallToolResult) -> ShellOutput {
        let value = result
            .structured_content
            .clone()
            .expect("expected structured content");
        serde_json::from_value(value).expect("expected shell output structured content")
    }

    #[tokio::test]
    async fn shell_executes_command() {
        let tool = ShellTool::new_for_test().unwrap();
        let result = tool
            .shell(ShellParams {
                command: "echo hello".to_string(),
                timeout_secs: None,
                ..Default::default()
            })
            .await;

        assert_eq!(result.is_error, Some(false));
        assert!(extract_text(&result).contains("hello"));
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn full_live_notification_channel_does_not_change_final_output() {
        let tool = ShellTool::new_for_test().unwrap();
        let (sender, _receiver) = tokio::sync::mpsc::channel(1);
        let result = tool
            .shell_with_cwd_and_emitter(
                ShellParams {
                    command: "printf 'out-1\\nout-2\\n'; printf 'err-1\\nerr-2\\n' >&2".to_string(),
                    timeout_secs: None,
                    ..Default::default()
                },
                None,
                None,
                Some(ToolCallNotificationEmitter::new(sender)),
                CancellationToken::new(),
            )
            .await;

        let shell_output = extract_shell_output(&result);
        assert_eq!(result.is_error, Some(false));
        assert_eq!(shell_output.stdout, "out-1\nout-2");
        assert_eq!(shell_output.stderr, "err-1\nerr-2");
        assert_eq!(shell_output.exit_code, Some(0));
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn shell_returns_error_for_non_zero_exit() {
        let tool = ShellTool::new_for_test().unwrap();
        let result = tool
            .shell(ShellParams {
                command: "echo fail && exit 7".to_string(),
                timeout_secs: None,
                ..Default::default()
            })
            .await;

        assert_eq!(result.is_error, Some(true));
        assert!(extract_text(&result).contains("Command exited with code 7"));
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn shell_uses_working_dir_for_relative_execution() {
        let dir = tempfile::tempdir().unwrap();
        let tool = ShellTool::new_for_test().unwrap();
        let result = tool
            .shell_with_cwd(
                ShellParams {
                    command: "pwd".to_string(),
                    timeout_secs: None,
                    ..Default::default()
                },
                Some(dir.path()),
                None,
                CancellationToken::new(),
            )
            .await;

        assert_eq!(result.is_error, Some(false));
        let observed = std::fs::canonicalize(extract_text(&result)).unwrap();
        let expected = std::fs::canonicalize(dir.path()).unwrap();
        assert_eq!(observed, expected);
    }

    #[test]
    fn provider_environment_keys_include_custom_keys_and_config_uppercase() {
        use crate::providers::base::{ConfigKey, ProviderMetadata, ProviderType};
        let metadata = ProviderMetadata::new(
            "fixture",
            "Fixture",
            "",
            "model",
            vec![],
            "",
            vec![
                ConfigKey::new("custom_key", true, true, None, true),
                ConfigKey::new("BUILD_FLAG", false, false, None, false),
            ],
        );
        let providers = [(metadata, ProviderType::Custom)];
        let provider_keys = providers
            .iter()
            .flat_map(|(metadata, _)| &metadata.config_keys)
            .filter(|key| key.secret)
            .map(|key| key.name.clone())
            .collect::<Vec<_>>();
        let keys = shell_environment_keys(&provider_keys);
        assert_eq!(keys, ["BASH_ENV", "CUSTOM_KEY", "ENV", "custom_key"]);
        assert_eq!(shell_environment_keys(&[]), ["BASH_ENV", "ENV"]);
    }

    #[cfg(not(windows))]
    #[test]
    fn flatpak_and_login_probe_remove_host_and_launcher_environment() {
        let keys = vec!["OPENAI_API_KEY".to_owned(), "BASH_ENV".to_owned()];
        let mut launcher = flatpak_spawn_command();
        apply_flatpak_filtered_environment(&mut launcher, &keys);
        remove_shell_environment(&mut launcher, &keys);
        assert_eq!(
            launcher
                .as_std()
                .get_args()
                .map(|s| s.to_str().unwrap())
                .collect::<Vec<_>>(),
            [
                "--host",
                "--watch-bus",
                "--unset-env=OPENAI_API_KEY",
                "--unset-env=BASH_ENV"
            ]
        );
        for flatpak in [false, true] {
            let probe = login_shell_probe("/bin/bash", &keys, flatpak);
            for key in &keys {
                assert!(probe
                    .get_envs()
                    .any(|(name, value)| name == key.as_str() && value.is_none()));
            }
            if flatpak {
                let args = probe
                    .get_args()
                    .map(|arg| arg.to_str().unwrap())
                    .collect::<Vec<_>>();
                assert_eq!(
                    &args[..5],
                    [
                        "--host",
                        "--watch-bus",
                        "--unset-env=OPENAI_API_KEY",
                        "--unset-env=BASH_ENV",
                        "/bin/bash"
                    ]
                );
            }
        }
    }

    #[test]
    fn secret_environment_removals_take_precedence_over_session_overrides() {
        let keys = vec!["AGENT_SESSION_ID".to_owned(), "PATH".to_owned()];
        let mut command = tokio::process::Command::new("ignored");
        command.env("PATH", "override");
        apply_session_environment(&mut command, Some("session"));
        remove_shell_environment(&mut command, &keys);
        for key in &keys {
            assert!(command
                .as_std()
                .get_envs()
                .any(|(name, value)| name == key.as_str() && value.is_none()));
        }
        #[cfg(not(windows))]
        {
            let mut host = flatpak_spawn_command();
            host.arg("--env=PATH=override");
            apply_flatpak_session_environment(&mut host, Some("session"));
            apply_flatpak_filtered_environment(&mut host, &keys);
            let args = host
                .as_std()
                .get_args()
                .map(|arg| arg.to_str().unwrap())
                .collect::<Vec<_>>();
            assert_eq!(
                &args[args.len() - 2..],
                ["--unset-env=AGENT_SESSION_ID", "--unset-env=PATH"]
            );
        }
    }

    #[test]
    fn session_environment_is_set_or_removed() {
        for (session_id, expected) in [
            (
                Some("session-123"),
                Some(Some(std::ffi::OsStr::new("session-123"))),
            ),
            (None, Some(None)),
        ] {
            let mut command = tokio::process::Command::new("ignored");
            command.env("AGENT_SESSION_ID", "stale-session");

            apply_session_environment(&mut command, session_id);

            assert_eq!(
                command
                    .as_std()
                    .get_envs()
                    .find_map(|(key, value)| (key == "AGENT_SESSION_ID").then_some(value)),
                expected
            );
        }
    }

    #[cfg(not(windows))]
    #[test]
    fn flatpak_session_environment_is_set_or_unset() {
        for (session_id, expected) in [
            (Some("session-123"), "--env=AGENT_SESSION_ID=session-123"),
            (None, "--unset-env=AGENT_SESSION_ID"),
        ] {
            let mut command = tokio::process::Command::new("flatpak-spawn");

            apply_flatpak_session_environment(&mut command, session_id);

            assert_eq!(
                command
                    .as_std()
                    .get_args()
                    .map(|arg| arg.to_string_lossy().into_owned())
                    .collect::<Vec<_>>(),
                vec![expected]
            );
        }
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn shell_kills_entire_process_group_on_cancellation() {
        use std::path::PathBuf;
        use std::process::Command as StdCommand;

        fn pid_is_alive(pid: i32) -> bool {
            std::process::Command::new("kill")
                .args(["-0", &pid.to_string()])
                .status()
                .map(|status| status.success())
                .unwrap_or(false)
        }

        let tool = ShellTool::new_for_test().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let marker: PathBuf = dir.path().join("bgpid");
        let marker_for_cancel = marker.clone();

        let token = CancellationToken::new();
        let token_clone = token.clone();
        tokio::spawn(async move {
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            while !marker_for_cancel.exists() && std::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            token_clone.cancel();
        });

        let start = std::time::Instant::now();
        let _result = tool
            .shell_with_cwd(
                ShellParams {
                    command: format!("sleep 30 & echo $! > {} ; wait", marker.display()),
                    timeout_secs: None,
                    ..Default::default()
                },
                None,
                None,
                token,
            )
            .await;

        let bg_pid: i32 = std::fs::read_to_string(&marker)
            .expect("background pid should have been written")
            .trim()
            .parse()
            .expect("background pid should parse");
        let _cleanup = {
            struct KillOnDrop(i32);
            impl Drop for KillOnDrop {
                fn drop(&mut self) {
                    let _ = StdCommand::new("kill")
                        .args(["-9", &self.0.to_string()])
                        .status();
                }
            }
            KillOnDrop(bg_pid)
        };

        assert!(
            start.elapsed() < Duration::from_secs(10),
            "shell should return quickly after cancellation"
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while pid_is_alive(bg_pid) && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            !pid_is_alive(bg_pid),
            "backgrounded grandchild should be killed with the process group"
        );
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn shell_kills_child_on_cancellation() {
        let tool = ShellTool::new_for_test().unwrap();
        let token = CancellationToken::new();
        let token_clone = token.clone();

        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            token_clone.cancel();
        });

        let start = std::time::Instant::now();
        let result = tool
            .shell_with_cwd(
                ShellParams {
                    command: "sleep 30".to_string(),
                    timeout_secs: None,
                    ..Default::default()
                },
                None,
                None,
                token,
            )
            .await;

        assert!(
            start.elapsed().as_secs() < 5,
            "shell should return quickly after cancellation, not wait for the command"
        );
        let shell_output = extract_shell_output(&result);
        assert!(
            shell_output.exit_code.is_none(),
            "cancelled process should have no exit code"
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn unix_shell_flavor_detects_nushell_names() {
        assert_eq!(unix_shell_flavor("nu"), UnixShellFlavor::Nushell);
        assert_eq!(unix_shell_flavor("nushell"), UnixShellFlavor::Nushell);
        assert_eq!(
            unix_shell_flavor("/etc/profiles/per-user/can/bin/nu"),
            UnixShellFlavor::Nushell
        );
        assert_eq!(unix_shell_flavor("/bin/bash"), UnixShellFlavor::Posix);
    }

    #[cfg(not(windows))]
    #[test]
    fn unix_login_shell_command_args_use_nushell_probe() {
        assert_eq!(
            unix_login_shell_command_args("nu"),
            ["-l", "-i", "-c", "print ($env.PATH | str join (char esep))"]
        );
        assert_eq!(
            unix_login_shell_command_args("/bin/bash"),
            ["-l", "-i", "-c", "echo $PATH"]
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn unix_shell_command_args_wrap_commands_for_execution() {
        assert_eq!(unix_shell_command_args("ls -la"), ["-c", "ls -la"]);
    }

    #[test]
    fn render_output_returns_full_output_when_under_limit() {
        let dir = tempfile::tempdir().unwrap();
        let input = (0..100)
            .map(|i| format!("line {}", i))
            .collect::<Vec<_>>()
            .join("\n");

        let result = render_output(&input, "test", dir.path()).unwrap();
        assert_eq!(result.text, input);
        assert!(result.truncation.is_none());
    }

    #[test]
    fn render_output_shows_empty_message() {
        let dir = tempfile::tempdir().unwrap();
        let result = render_output("", "test", dir.path()).unwrap();
        assert_eq!(result.text, "(no output)");
        assert!(result.truncation.is_none());
    }

    #[test]
    fn render_output_truncates_when_lines_exceeded() {
        let dir = tempfile::tempdir().unwrap();
        let input = (0..2500)
            .map(|i| format!("line {}", i))
            .collect::<Vec<_>>()
            .join("\n");

        let result = render_output(&input, "test_lines", dir.path()).unwrap();
        let preview = &result.text;

        assert_eq!(preview.lines().count(), OUTPUT_PREVIEW_LINES);
        assert!(preview.starts_with("line 2450"));
        assert!(preview.contains("line 2499"));

        let info = result
            .truncation
            .as_ref()
            .expect("expected truncation info");
        assert!(info.reason.contains("2000 line limit"));
        assert!(info.reason.contains("2500 lines total"));

        let notice = truncation_notice(info);
        assert!(notice.contains("Full output saved to"));
    }

    #[test]
    fn render_output_truncates_when_bytes_exceeded() {
        let dir = tempfile::tempdir().unwrap();
        let long_line = "x".repeat(1000);
        let input = (0..100)
            .map(|_| long_line.clone())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(input.len() > OUTPUT_LIMIT_BYTES);
        assert!(input.lines().count() <= OUTPUT_LIMIT_LINES);

        let result = render_output(&input, "test_bytes", dir.path()).unwrap();
        let info = result
            .truncation
            .as_ref()
            .expect("expected truncation info");
        assert!(info.reason.contains("byte limit"));
        assert!(info.reason.contains("bytes total"));

        let notice = truncation_notice(info);
        assert!(notice.contains("Full output saved to"));
    }

    #[test]
    fn render_output_preview_is_byte_bounded_for_giant_lines() {
        let dir = tempfile::tempdir().unwrap();
        let input = "x".repeat(200_000);

        let result = render_output(&input, "test_giant_line", dir.path()).unwrap();

        assert!(result.text.len() <= OUTPUT_PREVIEW_BYTES);
        let info = result
            .truncation
            .as_ref()
            .expect("expected truncation info");
        assert!(info.reason.contains("byte limit"));
        assert_eq!(std::fs::read_to_string(&info.path).unwrap().len(), 200_000);
    }

    #[test]
    fn truncate_preview_bytes_respects_char_boundaries() {
        let preview = "é".repeat(OUTPUT_PREVIEW_BYTES);
        let truncated = truncate_preview_bytes(preview);
        assert!(truncated.len() <= OUTPUT_PREVIEW_BYTES);
        assert!(truncated.chars().all(|c| c == 'é'));
    }

    #[test]
    fn save_full_output_reuses_same_path() {
        let dir = tempfile::tempdir().unwrap();
        let path1 = save_full_output("first", "test_reuse", dir.path()).unwrap();
        let path2 = save_full_output("second", "test_reuse", dir.path()).unwrap();
        assert_eq!(path1, path2);
        // Note: we intentionally don't assert file content here because
        // parallel tests (render_output_truncates_*) share the same static
        // temp file and can overwrite the content between our write and read.
    }

    #[test]
    fn save_full_output_uses_separate_files_per_label() {
        let dir = tempfile::tempdir().unwrap();
        let path_a = save_full_output("aaa", "label_a", dir.path()).unwrap();
        let path_b = save_full_output("bbb", "label_b", dir.path()).unwrap();
        assert_ne!(path_a, path_b);
        assert_eq!(std::fs::read_to_string(&path_a).unwrap(), "aaa");
        assert_eq!(std::fs::read_to_string(&path_b).unwrap(), "bbb");
    }

    #[test]
    fn call_index_cycles_through_slots() {
        let tool = ShellTool::new_for_test().unwrap();
        for _cycle in 0..3 {
            for expected in 0..OUTPUT_SLOTS {
                let slot = tool.call_index.fetch_add(1, Ordering::Relaxed) % OUTPUT_SLOTS;
                assert_eq!(slot, expected);
            }
        }
    }

    #[test]
    fn concurrent_calls_get_distinct_slots() {
        let tool = ShellTool::new_for_test().unwrap();
        let mut slots: Vec<usize> = (0..OUTPUT_SLOTS)
            .map(|_| tool.call_index.fetch_add(1, Ordering::Relaxed) % OUTPUT_SLOTS)
            .collect();
        slots.sort();
        let expected: Vec<usize> = (0..OUTPUT_SLOTS).collect();
        assert_eq!(slots, expected);
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn shell_does_not_hang_on_backgrounded_process() {
        struct KillOnDrop(String);
        impl Drop for KillOnDrop {
            fn drop(&mut self) {
                let _ = std::process::Command::new("kill")
                    .args(["-9", &self.0])
                    .status();
            }
        }

        let tool = ShellTool::new_for_test().unwrap();
        let start = std::time::Instant::now();
        let result = tool
            .shell(ShellParams {
                command: "echo before && sleep 300 & echo bgpid:$! && echo after".to_string(),
                timeout_secs: None,
                ..Default::default()
            })
            .await;

        assert!(
            start.elapsed().as_secs() < 10,
            "shell tool should return quickly, not wait for backgrounded sleep"
        );
        assert_eq!(result.is_error, Some(false));
        let text = extract_text(&result);
        let shell_output = extract_shell_output(&result);
        let background_pid = text
            .lines()
            .find_map(|line| line.strip_prefix("bgpid:"))
            .map(str::trim)
            .expect("expected bgpid in output");
        let _cleanup = KillOnDrop(background_pid.to_string());
        assert!(
            shell_output.output_truncated,
            "backgrounded process should set output_truncated"
        );
        assert!(
            shell_output.output_collection_error.is_none(),
            "timeout-based truncation should not set output collection error"
        );
        assert!(
            text.contains("before"),
            "should capture output before background cmd"
        );
        assert!(
            text.contains("after"),
            "should capture output after background cmd"
        );
    }

    #[test]
    fn resolve_shell_timeout_prefers_explicit_value() {
        assert_eq!(resolve_shell_timeout(Some(42)), 42);
    }

    #[test]
    fn resolve_shell_timeout_falls_back_to_a_bound_when_absent() {
        // The key behavioral guarantee: an omitted timeout no longer means
        // "run forever" — it resolves to the default extension timeout.
        assert!(resolve_shell_timeout(None) > 0);
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn shell_kills_hanging_command_after_explicit_timeout() {
        let tool = ShellTool::new_for_test().unwrap();
        let start = std::time::Instant::now();
        let result = tool
            .shell(ShellParams {
                command: "sleep 30".to_string(),
                timeout_secs: Some(1),
                ..Default::default()
            })
            .await;

        assert!(
            start.elapsed().as_secs() < 10,
            "shell should return shortly after the timeout, not wait for the command"
        );
        assert_eq!(result.is_error, Some(true));
        let shell_output = extract_shell_output(&result);
        assert!(shell_output.timed_out, "command should be marked timed_out");
        assert!(
            shell_output.exit_code.is_none(),
            "killed process should have no exit code"
        );
        assert!(extract_text(&result).contains("Command timed out after 1 seconds"));
    }
}
