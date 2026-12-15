use tokio::process::Command;

#[cfg(windows)]
const CREATE_NO_WINDOW_FLAG: u32 = 0x08000000;

#[cfg(target_os = "linux")]
fn configure_parent_death_signal(command: &mut Command) {
    let parent_pid = unsafe { libc::getpid() };

    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                return Err(std::io::Error::last_os_error());
            }

            if libc::getppid() != parent_pid {
                return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
            }

            Ok(())
        });
    }
}

/// SIGKILL the entire process group led by `pid`.
///
/// The subprocess must have been spawned in its own process group (via
/// [`configure_subprocess`]); on cancel/timeout we kill the whole group rather
/// than just the leader so backgrounded grandchildren are not orphaned.
#[cfg(unix)]
pub fn kill_process_group(pid: u32) {
    unsafe {
        libc::kill(-(pid as i32), libc::SIGKILL);
    }
}

pub trait SubprocessExt {
    fn set_no_window(&mut self) -> &mut Self;

    /// Keeps the connector tokens kaji may hold in its own environment out of
    /// a child process. A value set explicitly on this command (an extension's
    /// configured `envs`) is kept. [`configure_subprocess`] applies it; a
    /// launch that does not go through it must call this itself.
    fn without_connector_secrets(&mut self) -> &mut Self;
}

fn secrets_to_remove(command: &std::process::Command) -> Vec<&'static str> {
    crate::config::connectors::SECRET_ENV_KEYS
        .into_iter()
        .filter(|key| {
            !command
                .get_envs()
                .any(|(name, _)| name == std::ffi::OsStr::new(*key))
        })
        .collect()
}

/// Creates a Git command that rejects implicit bare repositories and cannot run a
/// repository-configured fsmonitor hook.
pub fn git_command() -> std::process::Command {
    let mut command = std::process::Command::new("git");
    command.args([
        "-c",
        "safe.bareRepository=explicit",
        "-c",
        "core.fsmonitor=false",
    ]);
    command.without_connector_secrets();
    command
}

impl SubprocessExt for Command {
    fn set_no_window(&mut self) -> &mut Self {
        #[cfg(windows)]
        {
            self.creation_flags(CREATE_NO_WINDOW_FLAG);
        }
        self
    }

    fn without_connector_secrets(&mut self) -> &mut Self {
        for key in secrets_to_remove(self.as_std()) {
            self.env_remove(key);
        }
        self
    }
}

impl SubprocessExt for std::process::Command {
    fn set_no_window(&mut self) -> &mut Self {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            self.creation_flags(CREATE_NO_WINDOW_FLAG);
        }
        self
    }

    fn without_connector_secrets(&mut self) -> &mut Self {
        for key in secrets_to_remove(self) {
            self.env_remove(key);
        }
        self
    }
}

/// [`configure_subprocess`] for a child whose stdin is a pseudo-terminal: the
/// child leads a new session, so its process group id is its pid as with
/// `process_group(0)`, and that terminal becomes its controlling terminal.
#[cfg(unix)]
pub fn configure_terminal_subprocess(command: &mut Command) {
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    #[cfg(target_os = "linux")]
    configure_parent_death_signal(command);
    command.without_connector_secrets();
}

#[allow(unused_variables)]
pub fn configure_subprocess(command: &mut Command) {
    // Isolate subprocess into its own process group so it does not receive
    // SIGINT when the user presses Ctrl+C in the terminal.
    #[cfg(unix)]
    command.process_group(0);
    #[cfg(target_os = "linux")]
    configure_parent_death_signal(command);
    command.set_no_window();
    command.without_connector_secrets();
}
