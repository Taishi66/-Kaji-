//! Tool calls other than the shell that could run code or write files on the
//! host. Under `KAJI_SHELL_SANDBOX=workspace` each one either stays inside the
//! workspace write rules of the shell sandbox or is refused before it runs.

use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

use anyhow::{bail, Context, Result};
use rmcp::model::JsonObject;

use super::{how_to_turn_off_for, resolve_workspace, ShellSandbox, PROTECTED, SANDBOX_ENV};
use crate::agents::platform_extensions::developer::edit::resolve_path;

/// How every refusal of the workspace rules starts, so a client can tell a
/// refused call from a tool that failed.
pub const REFUSAL_PREFIX: &str = "Refused by the shell sandbox";

/// What a shell call refused because the sandbox cannot be built reads as,
/// in the refusal and in a front end's transcript line.
pub const CANNOT_START: &str = "the shell sandbox cannot start on this machine";

enum Guard<'a> {
    Refuse(&'static str),
    /// A path the call writes; relative paths resolve against the session
    /// working directory when `session_relative`, else the process directory.
    Write {
        path: &'a str,
        session_relative: bool,
    },
    /// A file the developer read tool would show; it runs in kaji's own
    /// process, so the workspace bounds what it reads.
    Read {
        path: &'a str,
    },
}

fn argument<'a>(arguments: Option<&'a JsonObject>, key: &str) -> Option<&'a str> {
    arguments?.get(key)?.as_str()
}

fn guard<'a>(extension: &str, tool: &str, arguments: Option<&'a JsonObject>) -> Option<Guard<'a>> {
    let write = |key: &str, session_relative: bool| {
        argument(arguments, key).map(|path| Guard::Write {
            path,
            session_relative,
        })
    };
    let operation = |key: &str, writing: &[&str]| {
        argument(arguments, key).is_some_and(|value| writing.contains(&value))
    };
    match (extension, tool) {
        ("developer", "write" | "edit") => write("path", true),
        ("developer", "read") => argument(arguments, "path").map(|path| Guard::Read { path }),
        ("summon", "delegate") => write("working_dir", true),
        ("computercontroller", "automation_script") => Some(Guard::Refuse(
            "computercontroller automation_script runs scripts on the host, outside the workspace sandbox; use the shell tool, which runs inside it",
        )),
        ("computercontroller", "computer_control") => Some(Guard::Refuse(
            "computercontroller computer_control drives the desktop and runs host scripts outside the workspace sandbox",
        )),
        ("computercontroller", "docx_tool") if operation("operation", &["update_doc"]) => {
            write("path", false)
        }
        ("computercontroller", "xlsx_tool") if operation("operation", &["update_cell", "save"]) => {
            write("path", false)
        }
        ("computercontroller", "cache") if operation("command", &["delete"]) => write("path", false),
        ("scheduler", "manage_schedule") if operation("action", &["create", "run_now"]) => {
            Some(Guard::Refuse(
                "scheduling or starting a recipe run is refused: a scheduled run starts the recipe's own extensions and commands outside the workspace sandbox",
            ))
        }
        _ => None,
    }
}

/// Why this tool call may not run under the configured sandbox mode, or `None`
/// when it may. An unreadable sandbox setting refuses every guarded call.
pub(crate) fn tool_call_refusal(
    extension: &str,
    tool: &str,
    arguments: Option<&JsonObject>,
    working_dir: Option<&Path>,
) -> Option<String> {
    if (extension, tool) == ("developer", "shell") {
        return match ShellSandbox::from_env() {
            Ok(ShellSandbox::Workspace) => shell_refusal(
                super::workspace_sandbox_unavailable(),
                how_to_turn_off_for(crate::config::Config::global()),
            ),
            _ => None,
        };
    }
    let guard = guard(extension, tool, arguments)?;
    match ShellSandbox::from_env() {
        Ok(ShellSandbox::Off) => None,
        Ok(ShellSandbox::Workspace) => refusal(
            guard,
            working_dir,
            how_to_turn_off_for(crate::config::Config::global()),
        ),
        Err(error) => Some(format!(
            "{REFUSAL_PREFIX}: {extension} {tool} was not run because {error}, so its rules cannot be checked. Set it with: kaji configure set {SANDBOX_ENV} workspace (or off)."
        )),
    }
}

/// A shell call under the workspace sandbox runs inside it; when the sandbox
/// cannot start here, the call is refused up front rather than approved and
/// then failed.
fn shell_refusal(unavailable: Option<&str>, how_to_turn_off: &str) -> Option<String> {
    let cause = unavailable?;
    Some(format!(
        "{REFUSAL_PREFIX} (workspace): {CANNOT_START}, so no shell command runs here, and none runs outside it. Cause: {cause}. `kaji doctor` says what an administrator can do; to turn the shell sandbox off, {how_to_turn_off}."
    ))
}

fn refusal(guard: Guard<'_>, working_dir: Option<&Path>, how_to_turn_off: &str) -> Option<String> {
    let reason = match guard {
        Guard::Refuse(reason) => reason.to_string(),
        Guard::Write {
            path,
            session_relative,
        } => {
            let target = resolve_path(path, session_relative.then_some(working_dir).flatten());
            check_workspace_write(&target, working_dir)
                .err()?
                .to_string()
        }
        Guard::Read { path } => {
            let target = resolve_path(path, working_dir);
            check_workspace_read(&target, working_dir)
                .err()?
                .to_string()
        }
    };
    Some(format!(
        "{REFUSAL_PREFIX} (workspace): {reason}. To turn the shell sandbox off, {how_to_turn_off}."
    ))
}

/// Allows `target` only where the sandboxed shell could write it: inside the
/// session workspace, outside its protected metadata directories, with
/// symbolic links resolved.
pub(crate) fn check_workspace_write(target: &Path, working_dir: Option<&Path>) -> Result<()> {
    let workspace = resolve_workspace(working_dir)?;
    let resolved = resolve_existing_prefix(target)?;
    let Ok(relative) = resolved.strip_prefix(&workspace) else {
        bail!(
            "{} is outside the workspace {}",
            target.display(),
            workspace.display()
        );
    };
    if let Some(Component::Normal(first)) = relative.components().next() {
        if let Some(name) = PROTECTED
            .iter()
            .find(|name| first.to_string_lossy().eq_ignore_ascii_case(name))
        {
            bail!(
                "{} is inside the protected {name} directory of the workspace",
                target.display()
            );
        }
    }
    Ok(())
}

/// Allows `target` only inside the session workspace once symbolic links are
/// resolved. The shell sandbox reads a few system directories besides; the
/// read tool has no need for them.
pub(crate) fn check_workspace_read(target: &Path, working_dir: Option<&Path>) -> Result<()> {
    let workspace = resolve_workspace(working_dir)?;
    let resolved = resolve_existing_prefix(target)?;
    if resolved.starts_with(&workspace) {
        Ok(())
    } else {
        bail!(
            "{} is outside the workspace {}",
            target.display(),
            workspace.display()
        )
    }
}

/// Canonicalizes the longest prefix of `target` that exists and appends the
/// rest, which must be plain names: a write would create them as directories.
fn resolve_existing_prefix(target: &Path) -> Result<PathBuf> {
    let mut missing: Vec<OsString> = Vec::new();
    let mut existing = target;
    while existing.symlink_metadata().is_err() {
        let name = existing
            .file_name()
            .with_context(|| format!("{} cannot be resolved", target.display()))?;
        missing.push(name.to_os_string());
        existing = existing
            .parent()
            .with_context(|| format!("{} cannot be resolved", target.display()))?;
    }
    let mut resolved = existing
        .canonicalize()
        .with_context(|| format!("{} cannot be resolved", target.display()))?;
    resolved.extend(missing.iter().rev());
    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shell_call_is_refused_up_front_when_the_sandbox_cannot_start() {
        let cause = "bwrap: setting up uid map: Permission denied";
        let refusal = shell_refusal(Some(cause), "start kaji with KAJI_SHELL_SANDBOX=off").unwrap();
        assert!(refusal.starts_with(REFUSAL_PREFIX), "{refusal}");
        assert!(refusal.contains(CANNOT_START), "{refusal}");
        assert!(refusal.contains(cause), "{refusal}");
        assert!(refusal.contains("KAJI_SHELL_SANDBOX=off"), "{refusal}");
        assert_eq!(shell_refusal(None, "unused"), None);
    }

    struct Project {
        _root: tempfile::TempDir,
        workspace: PathBuf,
        outside: PathBuf,
    }

    fn project() -> Project {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        let outside = root.path().join("outside");
        std::fs::create_dir_all(workspace.join("src")).unwrap();
        std::fs::create_dir_all(workspace.join(".git")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        Project {
            workspace: workspace.canonicalize().unwrap(),
            outside: outside.canonicalize().unwrap(),
            _root: root,
        }
    }

    fn check(project: &Project, target: impl AsRef<Path>) -> Result<()> {
        check_workspace_write(target.as_ref(), Some(&project.workspace))
    }

    #[test]
    fn writes_inside_the_workspace_are_allowed() {
        let project = project();
        check(&project, project.workspace.join("src/main.rs")).unwrap();
        check(&project, project.workspace.join("new/dir/file.txt")).unwrap();
        check(&project, &project.workspace).unwrap();
    }

    #[test]
    fn writes_outside_the_workspace_are_refused() {
        let project = project();
        let error = check(&project, project.outside.join("file.txt")).unwrap_err();
        assert!(
            error.to_string().contains("outside the workspace"),
            "{error}"
        );
        check(&project, project.workspace.join("../outside/file.txt")).unwrap_err();
        check(&project, project.workspace.join("missing/../../outside/x")).unwrap_err();
    }

    #[test]
    fn protected_metadata_is_refused_in_any_case() {
        let project = project();
        for target in [
            ".git/hooks/pre-commit",
            ".GIT/config",
            ".kaji/hooks.yaml",
            ".agents/x",
        ] {
            let error = check(&project, project.workspace.join(target)).unwrap_err();
            assert!(error.to_string().contains("protected"), "{target}: {error}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn symbolic_links_are_followed_before_the_check() {
        let project = project();
        std::os::unix::fs::symlink(&project.outside, project.workspace.join("escape")).unwrap();
        check(&project, project.workspace.join("escape/file.txt")).unwrap_err();
        std::os::unix::fs::symlink(
            project.outside.join("dangling"),
            project.workspace.join("dangling"),
        )
        .unwrap();
        check(&project, project.workspace.join("dangling")).unwrap_err();
    }

    #[cfg(unix)]
    #[test]
    fn the_read_tool_reads_only_inside_the_workspace() {
        let project = project();
        std::fs::write(project.outside.join("secret"), "x").unwrap();
        std::os::unix::fs::symlink(
            project.outside.join("secret"),
            project.workspace.join("link"),
        )
        .unwrap();
        let read = |target: PathBuf| check_workspace_read(&target, Some(&project.workspace));
        read(project.workspace.join("src/main.rs")).unwrap();
        read(project.workspace.join(".git/config")).unwrap();
        read(project.outside.join("secret")).unwrap_err();
        read(project.workspace.join("../outside/secret")).unwrap_err();
        read(project.workspace.join("link")).unwrap_err();
        assert!(guard(
            "developer",
            "read",
            Some(&arguments(serde_json::json!({ "path": "x" })))
        )
        .is_some());
    }

    #[test]
    fn without_a_workspace_every_write_is_refused() {
        let project = project();
        check_workspace_write(&project.workspace.join("file.txt"), None).unwrap_err();
    }

    fn arguments(value: serde_json::Value) -> JsonObject {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn only_calls_that_run_code_or_write_are_guarded() {
        let write = arguments(serde_json::json!({"path": "x", "operation": "update_doc"}));
        let read = arguments(serde_json::json!({"path": "x", "operation": "extract_text"}));
        let create = arguments(serde_json::json!({"action": "create"}));
        let list = arguments(serde_json::json!({"action": "list"}));
        assert!(guard("developer", "write", Some(&write)).is_some());
        assert!(guard("developer", "shell", Some(&write)).is_none());
        assert!(guard("computercontroller", "automation_script", None).is_some());
        assert!(guard("computercontroller", "computer_control", None).is_some());
        assert!(guard("computercontroller", "docx_tool", Some(&write)).is_some());
        assert!(guard("computercontroller", "docx_tool", Some(&read)).is_none());
        assert!(guard("computercontroller", "web_scrape", None).is_none());
        assert!(guard("scheduler", "manage_schedule", Some(&create)).is_some());
        assert!(guard("scheduler", "manage_schedule", Some(&list)).is_none());
    }

    #[test]
    fn a_refusal_names_the_mode_and_how_to_change_it() {
        let project = project();
        let how = super::super::how_to_turn_off(false, false);
        let text = refusal(
            Guard::Write {
                path: project.outside.join("x").to_str().unwrap(),
                session_relative: true,
            },
            Some(&project.workspace),
            how,
        )
        .unwrap();
        assert!(
            text.starts_with("Refused by the shell sandbox (workspace): "),
            "{text}"
        );
        assert!(
            text.ends_with(
                "To turn the shell sandbox off, run kaji configure set KAJI_SHELL_SANDBOX off and start kaji again."
            ),
            "{text}"
        );
        let inside = project.workspace.join("x");
        assert!(refusal(
            Guard::Write {
                path: inside.to_str().unwrap(),
                session_relative: true,
            },
            Some(&project.workspace),
            how,
        )
        .is_none());
    }

    #[test]
    fn the_way_to_turn_the_sandbox_off_follows_where_the_mode_is_set() {
        use super::super::how_to_turn_off;
        assert!(how_to_turn_off(true, true).contains("KAJI_SHELL_SANDBOX: off in the team file"));
        assert_eq!(
            how_to_turn_off(false, true),
            "start kaji with KAJI_SHELL_SANDBOX=off"
        );
        assert!(how_to_turn_off(false, false).contains("kaji configure set KAJI_SHELL_SANDBOX off"));
    }
}
