//! A team file that locks `KAJI_SHELL_SANDBOX: workspace` refuses every
//! background start, on a pipe or on a terminal, even when the environment
//! turns the sandbox off. Own test binary: the team file is read once per
//! process.

#![cfg(unix)]

kaji_test_support::isolated_home!();

mod background_process_support;

use background_process_support::result_text;
use kaji::agents::platform_extensions::developer::shell::{ShellParams, ShellTool};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn a_team_locked_sandbox_refuses_pipe_and_terminal_starts() {
    let root = TempDir::new().unwrap();
    let team_file = root.path().join("team.yaml");
    std::fs::write(&team_file, "locked:\n  KAJI_SHELL_SANDBOX: workspace\n").unwrap();
    let _env = env_lock::lock_env([
        ("KAJI_TEAM_CONFIG", Some(team_file.to_str().unwrap())),
        ("KAJI_PATH_ROOT", Some(root.path().to_str().unwrap())),
        ("KAJI_SHELL_SANDBOX", Some("off")),
    ]);
    assert!(kaji::config::Config::global().is_locked(&["KAJI_SHELL_SANDBOX"]));

    let tool = ShellTool::new(false).unwrap();
    for tty in [false, true] {
        let workspace = TempDir::new().unwrap();
        let marker = workspace.path().join("spawned");
        let result = tool
            .shell_with_cwd(
                ShellParams {
                    command: format!("touch '{}'; sleep 300", marker.display()),
                    background: true,
                    tty,
                    ..Default::default()
                },
                Some(workspace.path()),
                Some("session"),
                CancellationToken::new(),
            )
            .await;

        let text = result_text(&result);
        assert_eq!(result.is_error, Some(true), "tty={tty}: {text}");
        assert!(
            text.starts_with("Background processes are refused under KAJI_SHELL_SANDBOX=workspace"),
            "tty={tty}: {text}"
        );
        assert!(!marker.exists(), "tty={tty}: nothing was spawned");
    }
}
