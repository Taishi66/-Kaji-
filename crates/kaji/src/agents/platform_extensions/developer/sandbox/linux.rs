use std::fs::{DirBuilder, File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};

const PROTECTED: [&str; 4] = [".git", ".kaji", ".agents", ".codex"];

pub(super) struct LinuxSandbox {
    guards: WorkspaceGuards,
    filter: File,
}

impl LinuxSandbox {
    pub(super) fn child_started(&self) {
        self.guards.cleanup_allowed.store(false, Ordering::Release);
    }

    pub(super) fn child_reaped(&self) {
        self.guards.cleanup_allowed.store(true, Ordering::Release);
    }

    pub(super) fn prepare(workspace: &Path, scratch: &Path) -> Result<Self> {
        let filter_bytes = seccomp_filter()?;
        let guards = WorkspaceGuards::prepare(workspace)?;
        let mut filter = tempfile::tempfile_in(scratch)?;
        filter.write_all(&filter_bytes)?;
        use std::io::{Seek, SeekFrom};
        filter.seek(SeekFrom::Start(0))?;
        let sandbox = Self { guards, filter };
        sandbox.ensure_it_starts(workspace, scratch)?;
        Ok(sandbox)
    }

    /// bubblewrap reports a sandbox it cannot build (missing user namespaces,
    /// a refused capability) with its own exit code 1, which the shell tool
    /// would otherwise present as the command's. A no-op run through the exact
    /// same sandbox tells the two apart before the real command is started;
    /// one success per process proves the host supports it.
    fn ensure_it_starts(&self, workspace: &Path, scratch: &Path) -> Result<()> {
        static STARTED: AtomicBool = AtomicBool::new(false);
        if STARTED.load(Ordering::Acquire) {
            return Ok(());
        }
        let mut probe = self.command(workspace, scratch)?.into_std();
        probe
            .args(["/bin/bash", "--noprofile", "--norc", "-c", ":"])
            .current_dir(workspace)
            .env_clear()
            .env("PATH", super::SANDBOX_PATH)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped());
        let output = probe.output();
        // bwrap read the seccomp program through the shared file offset; the
        // real command must find it from the start again.
        use std::io::{Seek, SeekFrom};
        (&self.filter).seek(SeekFrom::Start(0))?;
        let cause = match output {
            Ok(output) if output.status.success() => {
                STARTED.store(true, Ordering::Release);
                return Ok(());
            }
            Ok(output) => {
                let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
                if stderr.is_empty() {
                    format!("/usr/bin/bwrap exited with {}", output.status)
                } else {
                    stderr
                }
            }
            Err(error) => format!("cannot run /usr/bin/bwrap: {error}"),
        };
        bail!(
            "{}",
            startup_failure(&cause, user_namespaces_restricted_by_apparmor())
        )
    }

    pub(super) fn command(
        &self,
        workspace: &Path,
        scratch: &Path,
    ) -> Result<tokio::process::Command> {
        let mut command = tokio::process::Command::new("/usr/bin/bwrap");
        command.args([
            "--unshare-user",
            "--unshare-pid",
            "--unshare-ipc",
            "--unshare-uts",
            "--unshare-net",
            "--disable-userns",
            "--die-with-parent",
            "--new-session",
            "--cap-drop",
            "ALL",
        ]);
        for directory in [
            "/bin",
            "/sbin",
            "/lib",
            "/lib64",
            "/usr/bin",
            "/usr/sbin",
            "/usr/lib",
            "/usr/lib64",
            "/usr/share",
        ] {
            if Path::new(directory).is_dir() {
                command.args(["--ro-bind", directory, directory]);
            }
        }
        for file in [
            "/etc/ld.so.cache",
            "/etc/nsswitch.conf",
            "/etc/passwd",
            "/etc/group",
            "/etc/localtime",
        ] {
            if Path::new(file).is_file() {
                command.args(["--ro-bind", file, file]);
            }
        }
        command.args(["--proc", "/proc", "--dev", "/dev"]);
        for writable in [workspace, scratch] {
            command.arg("--bind").arg(writable).arg(writable);
        }
        for protected in &self.guards.protected {
            command.arg("--ro-bind").arg(protected).arg(protected);
        }
        command
            .args(["--remount-ro", "/", "--chdir"])
            .arg(workspace);
        let filter_fd = self.filter.as_raw_fd();
        command
            .arg("--seccomp")
            .arg(filter_fd.to_string())
            .arg("--");
        // Only the forked child may inherit this FD; parent flags stay unchanged
        // so concurrent jobs cannot inherit another job's security descriptor.
        unsafe {
            command.pre_exec(move || {
                let flags = libc::fcntl(filter_fd, libc::F_GETFD);
                if flags < 0 || libc::fcntl(filter_fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0
                {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        Ok(command)
    }
}

/// Takes the workspace lock, refusing a workspace another job is using.
///
/// A thread of this process that forks a subprocess while the lock is held
/// hands the child a copy of the lock's descriptor, and the copy keeps the
/// lock until the child execs. Right after its owner releases it, the lock can
/// therefore look busy for the few milliseconds a fork-then-exec lasts. A job
/// that really uses the workspace holds it for its whole command and is still
/// refused once the short retry window has passed.
fn acquire_released_lock(lock: &File) -> Result<()> {
    const ATTEMPTS: u32 = 50;
    for _ in 1..ATTEMPTS {
        match lock.try_lock() {
            Ok(()) => return Ok(()),
            Err(std::fs::TryLockError::WouldBlock) => {
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            Err(std::fs::TryLockError::Error(error)) => {
                return Err(error).context(LOCK_REFUSED);
            }
        }
    }
    lock.try_lock().context(LOCK_REFUSED)
}

const LOCK_REFUSED: &str =
    "workspace shell sandbox is busy or its lock is unavailable; no host fallback is allowed";

fn startup_failure(cause: &str, apparmor_restricts_user_namespaces: bool) -> String {
    let mut message = format!(
        "The workspace shell sandbox (KAJI_SHELL_SANDBOX=workspace) could not start on this host, so the command was NOT run. kaji never runs it outside the sandbox instead. Cause: {cause}"
    );
    if apparmor_restricts_user_namespaces {
        message.push_str(
            "\nThis host restricts unprivileged user namespaces through AppArmor (kernel.apparmor_restrict_unprivileged_userns = 1), which keeps bubblewrap from building the sandbox.",
        );
    }
    message
}

fn user_namespaces_restricted_by_apparmor() -> bool {
    std::fs::read_to_string("/proc/sys/kernel/apparmor_restrict_unprivileged_userns")
        .is_ok_and(|value| value.trim() == "1")
}

struct OwnedGuard {
    path: PathBuf,
    device: u64,
    inode: u64,
}

struct WorkspaceGuards {
    _lock: File,
    protected: Vec<PathBuf>,
    created: Vec<OwnedGuard>,
    cleanup_allowed: AtomicBool,
}

impl WorkspaceGuards {
    fn prepare(workspace: &Path) -> Result<Self> {
        let uid = unsafe { libc::geteuid() };
        let directory = PathBuf::from(format!("/tmp/kaji-shell-locks-{uid}"));
        if directory.starts_with(workspace) {
            bail!("shell sandbox workspace must not contain private lock storage");
        }
        match DirBuilder::new().mode(0o700).create(&directory) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
        let metadata = directory.symlink_metadata()?;
        if !metadata.is_dir() || metadata.uid() != uid || metadata.mode() & 0o077 != 0 {
            bail!("shell sandbox lock directory must be private and owned by the current user");
        }
        let mut name = String::with_capacity(64);
        for byte in Sha256::digest(workspace.as_os_str().as_bytes()) {
            use std::fmt::Write as _;
            write!(name, "{byte:02x}")?;
        }
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(directory.join(name))?;
        let metadata = lock.metadata()?;
        if !metadata.is_file()
            || metadata.uid() != uid
            || metadata.mode() & 0o077 != 0
            || metadata.nlink() != 1
        {
            bail!("shell sandbox lock file must be private and owned by the current user");
        }
        acquire_released_lock(&lock)?;
        let mut guards = Self {
            _lock: lock,
            protected: Vec::new(),
            created: Vec::new(),
            cleanup_allowed: AtomicBool::new(true),
        };
        for name in PROTECTED {
            let path = workspace.join(name);
            match std::fs::create_dir(&path) {
                Ok(()) => {
                    let metadata = path.symlink_metadata()?;
                    guards.created.push(OwnedGuard {
                        path: path.clone(),
                        device: metadata.dev(),
                        inode: metadata.ino(),
                    });
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error.into()),
            }
            if path.symlink_metadata()?.file_type().is_symlink() {
                bail!(
                    "shell sandbox metadata must not be a symbolic link: {}",
                    path.display()
                );
            }
            let target = path.canonicalize()?;
            if target == workspace || !target.starts_with(workspace) {
                bail!(
                    "shell sandbox metadata must resolve inside the project: {}",
                    path.display()
                );
            }
            guards.protected.push(target);
        }
        guards.protected.sort();
        guards.protected.dedup();
        Ok(guards)
    }
}

impl Drop for WorkspaceGuards {
    fn drop(&mut self) {
        // An aborted future cannot await process reaping. Retain empty guards
        // rather than unmask reserved paths while a child may still be alive.
        if !self.cleanup_allowed.load(Ordering::Acquire) {
            return;
        }
        for guard in &self.created {
            if let Ok(metadata) = guard.path.symlink_metadata() {
                if metadata.is_dir()
                    && metadata.dev() == guard.device
                    && metadata.ino() == guard.inode
                {
                    let _ = std::fs::remove_dir(&guard.path);
                }
            }
        }
    }
}

fn seccomp_filter() -> Result<Vec<u8>> {
    #[cfg(target_arch = "x86_64")]
    let architecture = 0xc000003e;
    #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
    let architecture = 0xc00000b7;
    #[cfg(not(any(
        target_arch = "x86_64",
        all(target_arch = "aarch64", target_endian = "little")
    )))]
    bail!("workspace shell sandbox requires Linux x86_64 or aarch64");

    #[cfg(any(
        target_arch = "x86_64",
        all(target_arch = "aarch64", target_endian = "little")
    ))]
    {
        let load = (libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16;
        let equal = (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16;
        let ret = (libc::BPF_RET | libc::BPF_K) as u16;
        let denied = libc::SECCOMP_RET_ERRNO | libc::EPERM as u32;
        let mut program = vec![
            (load, 0, 0, 4),
            (equal, 1, 0, architecture),
            (ret, 0, 0, libc::SECCOMP_RET_KILL_PROCESS),
            (load, 0, 0, 0),
        ];
        #[cfg(target_arch = "x86_64")]
        program.extend([
            (
                (libc::BPF_JMP | libc::BPF_JSET | libc::BPF_K) as u16,
                0,
                1,
                0x40000000,
            ),
            (ret, 0, 0, denied),
        ]);
        for syscall in [
            libc::SYS_socket,
            libc::SYS_socketpair,
            libc::SYS_connect,
            libc::SYS_bind,
            libc::SYS_listen,
            libc::SYS_accept,
            libc::SYS_accept4,
            libc::SYS_sendto,
            libc::SYS_sendmsg,
            libc::SYS_sendmmsg,
            libc::SYS_io_uring_setup,
            libc::SYS_ptrace,
            libc::SYS_process_vm_readv,
            libc::SYS_process_vm_writev,
            libc::SYS_keyctl,
            libc::SYS_add_key,
            libc::SYS_request_key,
            libc::SYS_mount,
            libc::SYS_umount2,
            libc::SYS_pivot_root,
            libc::SYS_unshare,
            libc::SYS_setns,
            libc::SYS_bpf,
            libc::SYS_perf_event_open,
            libc::SYS_pidfd_getfd,
            libc::SYS_open_by_handle_at,
            libc::SYS_fsopen,
            libc::SYS_fsmount,
            libc::SYS_fspick,
            libc::SYS_move_mount,
            libc::SYS_open_tree,
            libc::SYS_mount_setattr,
        ] {
            program.extend([(equal, 0, 1, syscall as u32), (ret, 0, 0, denied)]);
        }
        program.push((ret, 0, 0, libc::SECCOMP_RET_ALLOW));
        Ok(program
            .into_iter()
            .flat_map(|(code, yes, no, operand)| {
                let code = code.to_ne_bytes();
                let operand = operand.to_ne_bytes();
                [
                    code[0], code[1], yes, no, operand[0], operand[1], operand[2], operand[3],
                ]
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guards_lock_the_workspace_and_only_remove_owned_empty_paths() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join(".git")).unwrap();
        let guards = WorkspaceGuards::prepare(root.path()).unwrap();
        assert!(WorkspaceGuards::prepare(root.path()).is_err());
        std::fs::write(root.path().join(".kaji/keep"), "trusted concurrent write").unwrap();
        drop(guards);
        assert!(root.path().join(".git").exists());
        assert!(root.path().join(".kaji/keep").exists());
        assert!(!root.path().join(".agents").exists());
        assert!(!root.path().join(".codex").exists());
        if let Err(error) = WorkspaceGuards::prepare(root.path()) {
            panic!("a released workspace must be lockable again: {error:#}");
        }
    }

    /// A thread forking while the lock is held hands the child a copy of the
    /// lock's descriptor, which keeps the lock until the child execs. The
    /// child here holds that copy for a few milliseconds without exec'ing, as
    /// a slow fork-then-exec of an unrelated subprocess does.
    #[test]
    fn a_lock_still_held_by_a_forked_child_for_a_moment_is_not_busy() {
        let root = tempfile::tempdir().unwrap();
        let guards = WorkspaceGuards::prepare(root.path()).unwrap();
        let lock = guards._lock.as_raw_fd();
        let child = unsafe { libc::fork() };
        assert!(child >= 0, "fork failed");
        if child == 0 {
            // Keep only the lock: the locks of concurrent tests stay theirs.
            unsafe {
                for descriptor in 3..4096 {
                    if descriptor != lock {
                        libc::close(descriptor);
                    }
                }
                libc::usleep(30_000);
                libc::_exit(0);
            }
        }
        drop(guards);
        let reacquired = WorkspaceGuards::prepare(root.path());
        let mut status = 0;
        unsafe { libc::waitpid(child, &mut status, 0) };
        if let Err(error) = reacquired {
            panic!("a workspace released by its owner must be lockable again: {error:#}");
        }
    }

    #[test]
    fn a_sandbox_that_cannot_start_says_the_command_did_not_run() {
        let cause = "bwrap: loopback: Failed RTM_NEWADDR: Operation not permitted";
        let message = startup_failure(cause, false);
        assert!(message.contains("could not start"), "{message}");
        assert!(message.contains("the command was NOT run"), "{message}");
        assert!(message.ends_with(&format!("Cause: {cause}")), "{message}");
        assert!(!message.contains("AppArmor"), "{message}");
        assert!(startup_failure(cause, true)
            .contains("kernel.apparmor_restrict_unprivileged_userns = 1"));
    }

    #[test]
    fn outside_metadata_is_refused_and_partial_guards_are_cleaned() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join(".agents")).unwrap();
        assert!(WorkspaceGuards::prepare(root.path()).is_err());
        assert!(!root.path().join(".git").exists());
        assert!(!root.path().join(".kaji").exists());
        assert!(outside.path().is_dir());
    }
}
