use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;

use anyhow::{bail, Context, Result};

pub mod inspector;
#[cfg(target_os = "linux")]
mod linux;
mod policy;

pub(crate) use policy::tool_call_refusal;
pub use policy::{CANNOT_START, REFUSAL_PREFIX};

pub(crate) const SANDBOX_ENV: &str = "KAJI_SHELL_SANDBOX";

/// How a person turns the shell sandbox off, worded the same in a refused
/// tool call and in `kaji configure --check`: the team file outranks the
/// environment, which outranks the config file.
pub fn how_to_turn_off(locked_by_team: bool, set_in_environment: bool) -> &'static str {
    if locked_by_team {
        "ask whoever manages the team file to set KAJI_SHELL_SANDBOX: off in the team file, then start kaji again"
    } else if set_in_environment {
        "start kaji with KAJI_SHELL_SANDBOX=off"
    } else {
        "run kaji configure set KAJI_SHELL_SANDBOX off and start kaji again"
    }
}

/// [`how_to_turn_off`] for `config` and this process's environment.
pub fn how_to_turn_off_for(config: &crate::config::Config) -> &'static str {
    how_to_turn_off(
        config.is_locked(&[SANDBOX_ENV]),
        std::env::var_os(SANDBOX_ENV).is_some(),
    )
}

/// Project metadata the sandboxed shell can read but never write.
pub(crate) const PROTECTED: [&str; 4] = [".git", ".kaji", ".agents", ".codex"];

#[cfg(target_os = "macos")]
const SANDBOX_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin";
#[cfg(target_os = "linux")]
const SANDBOX_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ShellSandbox {
    #[default]
    Off,
    Workspace,
}

impl ShellSandbox {
    /// The mode in force: a value the team file locks, else the environment
    /// variable, else the config files, else off.
    pub(crate) fn from_env() -> Result<Self> {
        let config = crate::config::Config::global();
        Self::resolve(
            config.locked_string(SANDBOX_ENV).map(OsString::from),
            std::env::var_os(SANDBOX_ENV),
            config
                .get_param_from_files::<String>(SANDBOX_ENV)
                .ok()
                .map(OsString::from),
        )
    }

    fn resolve(
        locked: Option<OsString>,
        env: Option<OsString>,
        file: Option<OsString>,
    ) -> Result<Self> {
        Self::parse(locked.or(env).or(file).as_deref())
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Workspace => "workspace",
        }
    }

    fn parse(value: Option<&OsStr>) -> Result<Self> {
        match value.map(OsStr::to_str) {
            None | Some(Some("off")) => Ok(Self::Off),
            Some(Some("workspace")) => Ok(Self::Workspace),
            _ => bail!("{SANDBOX_ENV} must be off or workspace"),
        }
    }
}

/// The workspace sandbox cannot be built on this host. Shell commands are
/// refused, never run outside it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxUnavailable {
    /// What bubblewrap reported.
    pub cause: String,
    /// `kernel.apparmor_restrict_unprivileged_userns` reads 1.
    pub apparmor_restricts_user_namespaces: bool,
}

impl std::fmt::Display for SandboxUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{REFUSAL_PREFIX}: {CANNOT_START} (KAJI_SHELL_SANDBOX=workspace), so the command was NOT run. kaji never runs it outside the sandbox instead. Cause: {}",
            self.cause
        )?;
        if self.apparmor_restricts_user_namespaces {
            f.write_str(
                "\nThis host restricts unprivileged user namespaces through AppArmor (kernel.apparmor_restrict_unprivileged_userns = 1), which keeps bubblewrap from building the sandbox. `kaji configure --check` says what an administrator can do.",
            )?;
        }
        Ok(())
    }
}

impl std::error::Error for SandboxUnavailable {}

/// The shell sandbox mode configured for this process.
pub fn configured_mode() -> Result<ShellSandbox> {
    ShellSandbox::from_env()
}

/// Why the workspace sandbox cannot start on this machine, checked once per
/// process: a shell call is then refused before anyone is asked to approve it.
pub(crate) fn workspace_sandbox_unavailable() -> Option<&'static str> {
    static UNAVAILABLE: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    UNAVAILABLE
        .get_or_init(|| {
            check_workspace_sandbox().err().map(|error| {
                match error.downcast_ref::<SandboxUnavailable>() {
                    Some(unavailable) if unavailable.apparmor_restricts_user_namespaces => format!(
                        "{}; this host restricts unprivileged user namespaces through AppArmor",
                        unavailable.cause
                    ),
                    Some(unavailable) => unavailable.cause.clone(),
                    None => format!("{error:#}"),
                }
            })
        })
        .as_deref()
}

/// Builds a workspace sandbox around a throwaway project directory, so a
/// check can tell whether this machine can run sandboxed commands at all.
pub fn check_workspace_sandbox() -> Result<()> {
    #[cfg(target_os = "macos")]
    if !Path::new("/usr/bin/sandbox-exec").exists() {
        bail!("/usr/bin/sandbox-exec is missing");
    }
    let project = tempfile::Builder::new()
        .prefix("kaji-sandbox-check-")
        .tempdir()?;
    WorkspaceSandbox::prepare(Some(project.path())).map(|_| ())
}

pub(crate) struct WorkspaceSandbox {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    workspace: PathBuf,
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    scratch: tempfile::TempDir,
    #[cfg(target_os = "linux")]
    linux: linux::LinuxSandbox,
}

impl WorkspaceSandbox {
    pub(crate) fn child_started(&self) {
        #[cfg(target_os = "linux")]
        self.linux.child_started();
    }

    pub(crate) fn child_reaped(&self) {
        #[cfg(target_os = "linux")]
        self.linux.child_reaped();
    }

    pub(crate) fn prepare(working_dir: Option<&Path>) -> Result<Self> {
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = working_dir;
            bail!("workspace shell sandbox requires native Linux or macOS; no host fallback is allowed");
        }
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            let workspace = resolve_workspace(working_dir)?;
            let scratch = tempfile::Builder::new().prefix("kaji-shell-").tempdir()?;
            std::fs::create_dir(scratch.path().join("home"))?;
            std::fs::create_dir(scratch.path().join("tmp"))?;
            #[cfg(target_os = "linux")]
            let linux = linux::LinuxSandbox::prepare(&workspace, scratch.path())?;
            Ok(Self {
                workspace,
                scratch,
                #[cfg(target_os = "linux")]
                linux,
            })
        }
    }

    pub(crate) fn command(
        &self,
        command_line: &str,
        session_id: Option<&str>,
    ) -> Result<tokio::process::Command> {
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = (command_line, session_id);
            bail!("workspace shell sandbox requires native Linux or macOS; no host fallback is allowed");
        }
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            let scratch = self.scratch.path().canonicalize()?;
            #[cfg(target_os = "linux")]
            let mut command = self.linux.command(&self.workspace, &scratch)?;
            #[cfg(target_os = "macos")]
            let mut command = self.macos_command(&scratch)?;
            command.args(["/bin/bash", "--noprofile", "--norc", "-c", command_line]);
            command
                .current_dir(&self.workspace)
                .env_clear()
                .env("PATH", SANDBOX_PATH)
                .env("HOME", scratch.join("home"))
                .env("TMPDIR", scratch.join("tmp"))
                .env("LC_ALL", "C")
                .kill_on_drop(true);
            if let Some(session_id) = session_id.filter(|id| !id.is_empty()) {
                command.env("AGENT_SESSION_ID", session_id);
            }
            crate::subprocess::configure_subprocess(&mut command);
            Ok(command)
        }
    }

    #[cfg(target_os = "macos")]
    fn macos_command(&self, scratch: &Path) -> Result<tokio::process::Command> {
        let mut command = tokio::process::Command::new("/usr/bin/sandbox-exec");
        for (name, path) in [
            ("WORKSPACE", self.workspace.clone()),
            ("SCRATCH", scratch.to_path_buf()),
            ("PROJECT_GIT", self.workspace.join(".git")),
            ("PROJECT_KAJI", self.workspace.join(".kaji")),
            ("PROJECT_AGENTS", self.workspace.join(".agents")),
            ("PROJECT_CODEX", self.workspace.join(".codex")),
        ] {
            let path = path
                .to_str()
                .ok_or_else(|| anyhow::anyhow!("shell sandbox paths must be UTF-8"))?;
            command.arg("-D").arg(format!("{name}={path}"));
        }
        command.args(["-p", include_str!("shell_workspace.sbpl")]);
        Ok(command)
    }
}

/// The canonical project directory a sandboxed command may write to.
pub(crate) fn resolve_workspace(working_dir: Option<&Path>) -> Result<PathBuf> {
    let working_dir = working_dir
        .filter(|path| path.is_absolute())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "workspace shell sandbox requires an absolute session working directory"
            )
        })?;
    let workspace = working_dir
        .canonicalize()
        .context("cannot resolve shell sandbox workspace")?;
    let home = std::env::var_os("HOME")
        .ok_or_else(|| anyhow::anyhow!("workspace shell sandbox requires a home directory"))?;
    let home = PathBuf::from(home)
        .canonicalize()
        .context("cannot resolve home directory for shell sandbox")?;
    validate_workspace(&workspace, &home)?;
    Ok(workspace)
}

/// Runs `command_line` to completion inside a fresh workspace sandbox, for
/// commands kaji starts on the model's behalf outside the shell tool.
pub(crate) async fn sandboxed_output(
    working_dir: &Path,
    command_line: &str,
    timeout: Duration,
) -> Result<Output> {
    let directory = working_dir.to_path_buf();
    let sandbox =
        tokio::task::spawn_blocking(move || WorkspaceSandbox::prepare(Some(&directory))).await??;
    let mut command = sandbox.command(command_line, None)?;
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let child = command.spawn()?;
    sandbox.child_started();
    #[cfg(unix)]
    let process_group = child.id();
    let output = tokio::time::timeout(timeout, child.wait_with_output()).await;
    #[cfg(unix)]
    if let Some(pid) = process_group {
        crate::subprocess::kill_process_group(pid);
    }
    sandbox.child_reaped();
    match output {
        Ok(output) => Ok(output?),
        Err(_) => bail!("sandboxed command timed out after {timeout:?}: {command_line}"),
    }
}

fn validate_workspace(workspace: &Path, home: &Path) -> Result<()> {
    if !workspace.is_dir() || workspace.parent().is_none() || home.starts_with(workspace) {
        bail!(
            "shell sandbox workspace must be a project directory, not home or an ancestor of home"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activation_requires_an_explicit_known_value() {
        assert_eq!(ShellSandbox::parse(None).unwrap(), ShellSandbox::Off);
        assert_eq!(
            ShellSandbox::parse(Some(OsStr::new("off"))).unwrap(),
            ShellSandbox::Off
        );
        assert_eq!(
            ShellSandbox::parse(Some(OsStr::new("workspace"))).unwrap(),
            ShellSandbox::Workspace
        );
        for invalid in ["", "on", "false", "workspace "] {
            assert!(ShellSandbox::parse(Some(OsStr::new(invalid))).is_err());
        }
    }

    #[test]
    fn a_locked_mode_wins_over_the_environment_which_wins_over_the_file() {
        let value = |text: &str| Some(OsString::from(text));
        assert_eq!(
            ShellSandbox::resolve(value("workspace"), value("off"), value("off")).unwrap(),
            ShellSandbox::Workspace
        );
        assert_eq!(
            ShellSandbox::resolve(None, value("off"), value("workspace")).unwrap(),
            ShellSandbox::Off
        );
        assert_eq!(
            ShellSandbox::resolve(None, None, value("workspace")).unwrap(),
            ShellSandbox::Workspace
        );
        assert_eq!(
            ShellSandbox::resolve(None, None, None).unwrap(),
            ShellSandbox::Off
        );
        assert!(ShellSandbox::resolve(None, None, value("on")).is_err());
    }

    #[test]
    fn broad_workspace_roots_are_refused() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().join("home");
        let project = home.join("project");
        std::fs::create_dir_all(&project).unwrap();
        assert!(validate_workspace(directory.path(), &home).is_err());
        assert!(validate_workspace(&home, &home).is_err());
        assert!(validate_workspace(&project, &home).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_activation_is_refused() {
        use std::os::unix::ffi::OsStrExt;
        assert!(ShellSandbox::parse(Some(OsStr::from_bytes(b"workspace\xff"))).is_err());
    }
}
