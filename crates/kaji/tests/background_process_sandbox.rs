//! Under `KAJI_SHELL_SANDBOX=workspace` a background start is refused before
//! anything is spawned, on every OS. Own test binary: it sets the process
//! environment.

#![cfg(unix)]

kaji_test_support::isolated_home!();

mod background_process_support;

use background_process_support::result_text;
use kaji::agents::platform_extensions::developer::process::{ProcessAction, ProcessParams};
use kaji::agents::platform_extensions::developer::shell::{ShellParams, ShellTool};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn a_background_start_is_refused_in_the_workspace_sandbox() {
    let _env = env_lock::lock_env([("KAJI_SHELL_SANDBOX", Some("workspace"))]);
    let workspace = TempDir::new().unwrap();
    let marker = workspace.path().join("spawned");
    let tool = ShellTool::new(false).unwrap();

    let result = tool
        .shell_with_cwd(
            ShellParams {
                command: format!("touch '{}'; sleep 300", marker.display()),
                background: true,
                ..Default::default()
            },
            Some(workspace.path()),
            Some("session"),
            CancellationToken::new(),
        )
        .await;

    let text = result_text(&result);
    assert_eq!(result.is_error, Some(true), "{text}");
    assert!(
        text.starts_with("Background processes are refused under KAJI_SHELL_SANDBOX=workspace"),
        "{text}"
    );
    assert!(text.contains("blocks network access"), "{text}");
    assert!(text.contains("exclusive workspace lock"), "{text}");
    assert!(!marker.exists(), "nothing was spawned");

    let list = tool
        .process(
            ProcessParams {
                action: ProcessAction::List,
                id: None,
                since: None,
                lines: None,
                signal: Default::default(),
                ..Default::default()
            },
            Some("session"),
        )
        .await;
    assert_eq!(result_text(&list), "No background processes.");
}
