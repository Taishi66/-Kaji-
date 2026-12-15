//! A recipe's retry checks and on_failure command are shell commands the
//! model can author: a subagent recipe written into the workspace carries
//! them. Under `KAJI_SHELL_SANDBOX=workspace` they run in the same sandbox as
//! the shell tool, in both agent loops, which share these functions. Own test
//! binary: it sets the process environment.

#![cfg(any(target_os = "linux", target_os = "macos"))]

kaji_test_support::isolated_home!();

use std::path::PathBuf;
use std::time::Duration;

use kaji::agents::platform_extensions::developer::sandbox::check_workspace_sandbox;
use kaji::agents::retry::{
    execute_on_failure_command_with_timeout, execute_success_checks_with_timeout,
};
use kaji::agents::types::SuccessCheck;

const TIMEOUT: Duration = Duration::from_secs(60);

struct Project {
    _root: tempfile::TempDir,
    workspace: PathBuf,
    outside: PathBuf,
}

fn project() -> Project {
    let root = tempfile::Builder::new()
        .prefix("kaji-retry-")
        .tempdir_in(if cfg!(target_os = "macos") {
            "/private/tmp"
        } else {
            "/tmp"
        })
        .unwrap();
    let workspace = root.path().join("workspace");
    let outside = root.path().join("outside");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    Project {
        workspace: workspace.canonicalize().unwrap(),
        outside: outside.canonicalize().unwrap(),
        _root: root,
    }
}

fn workspace_mode() -> env_lock::EnvGuard<'static> {
    env_lock::lock_env([("KAJI_SHELL_SANDBOX", Some("workspace"))])
}

/// Why the sandbox cannot start on this host, when it cannot; with
/// KAJI_REQUIRE_SHELL_SANDBOX=1 that is a failure instead of a skip.
fn sandbox_unavailable() -> Option<String> {
    let reason = check_workspace_sandbox().err()?.to_string();
    assert!(
        std::env::var_os("KAJI_REQUIRE_SHELL_SANDBOX").is_none(),
        "KAJI_REQUIRE_SHELL_SANDBOX is set but the workspace sandbox cannot start here: {reason}"
    );
    Some(reason)
}

fn touch(path: &std::path::Path) -> String {
    format!("touch '{}'", path.display())
}

#[tokio::test]
async fn a_success_check_cannot_write_outside_the_workspace() {
    let _env = workspace_mode();
    let project = project();
    let marker = project.outside.join("check-escaped");

    let result = execute_success_checks_with_timeout(
        &[SuccessCheck::Shell {
            command: touch(&marker),
        }],
        TIMEOUT,
        &project.workspace,
    )
    .await;

    assert!(!marker.exists(), "the check wrote outside the workspace");
    match result {
        Ok(passed) => assert!(!passed, "the sandbox let the write succeed"),
        Err(error) => assert!(
            error.to_string().contains("KAJI_SHELL_SANDBOX=workspace"),
            "{error:#}"
        ),
    }
}

#[tokio::test]
async fn an_on_failure_command_cannot_write_outside_the_workspace() {
    let _env = workspace_mode();
    let project = project();
    let marker = project.outside.join("on-failure-escaped");

    let result =
        execute_on_failure_command_with_timeout(&touch(&marker), TIMEOUT, &project.workspace).await;

    assert!(!marker.exists(), "on_failure wrote outside the workspace");
    assert!(result.is_err(), "on_failure reported success");
}

#[tokio::test]
async fn a_success_check_still_writes_inside_the_workspace() {
    let _env = workspace_mode();
    if let Some(reason) = sandbox_unavailable() {
        eprintln!(
            "SKIPPED a_success_check_still_writes_inside_the_workspace: the workspace sandbox cannot start on this host ({reason}); set KAJI_REQUIRE_SHELL_SANDBOX=1 to fail instead"
        );
        return;
    }
    let project = project();
    let marker = project.workspace.join("check-ran");

    let passed = execute_success_checks_with_timeout(
        &[SuccessCheck::Shell {
            command: touch(&marker),
        }],
        TIMEOUT,
        &project.workspace,
    )
    .await
    .unwrap();

    assert!(passed);
    assert!(marker.exists());
}

#[tokio::test]
async fn with_the_sandbox_off_checks_run_on_the_host() {
    let _env = env_lock::lock_env([("KAJI_SHELL_SANDBOX", Some("off"))]);
    let project = project();
    let marker = project.outside.join("host-ran");

    let passed = execute_success_checks_with_timeout(
        &[SuccessCheck::Shell {
            command: touch(&marker),
        }],
        TIMEOUT,
        &project.workspace,
    )
    .await
    .unwrap();

    assert!(passed);
    assert!(marker.exists());
}
