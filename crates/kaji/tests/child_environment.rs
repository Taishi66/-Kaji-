//! Connector tokens held in kaji's own environment never reach a child
//! process: not through `configure_subprocess` (MCP extensions, InlinePython,
//! CLI providers, ACP agents, shell, background shell), nor through recipe
//! retry commands. A value an extension sets explicitly is kept. Own test
//! binary: it sets the process environment.

#![cfg(unix)]

kaji_test_support::isolated_home!();

use kaji::agents::platform_extensions::developer::shell::{ShellParams, ShellTool};
use kaji::subprocess::{configure_subprocess, SubprocessExt};
use std::process::Stdio;
use tokio::process::Command;

const PROBE: &str = "echo ${KAJI_GITLAB_TOKEN:-unset}:${KAJI_OKD_TOKEN:-unset}";

fn inherit_tokens() {
    std::env::set_var("KAJI_GITLAB_TOKEN", "fake-gitlab-token");
    std::env::set_var("KAJI_OKD_TOKEN", "fake-okd-token");
}

async fn run(mut command: Command) -> String {
    let output = command
        .stdout(Stdio::piped())
        .output()
        .await
        .expect("sh runs");
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

#[tokio::test]
async fn no_child_inherits_a_connector_token() {
    inherit_tokens();

    let mut configured = Command::new("sh");
    configured.arg("-c").arg(PROBE);
    configure_subprocess(&mut configured);
    assert_eq!(run(configured).await, "unset:unset");

    let mut explicit = Command::new("sh");
    explicit
        .arg("-c")
        .arg(PROBE)
        .env("KAJI_OKD_TOKEN", "set-by-the-extension");
    configure_subprocess(&mut explicit);
    assert_eq!(run(explicit).await, "unset:set-by-the-extension");

    let mut by_hand = Command::new("sh");
    by_hand.arg("-c").arg(PROBE).without_connector_secrets();
    assert_eq!(run(by_hand).await, "unset:unset");

    let output = kaji::agents::retry::execute_shell_command(
        PROBE,
        std::time::Duration::from_secs(10),
        std::path::Path::new("."),
    )
    .await
    .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "unset:unset"
    );

    let shell = ShellTool::new(false).unwrap();
    let background = shell
        .shell(ShellParams {
            command: PROBE.to_owned(),
            background: true,
            ..Default::default()
        })
        .await;
    assert_eq!(
        background.structured_content.unwrap()["stdout"],
        "unset:unset"
    );

    let terminal = shell
        .shell(ShellParams {
            command: PROBE.to_owned(),
            background: true,
            tty: true,
            wait_for: Some(":".to_owned()),
            ..Default::default()
        })
        .await;
    let terminal_text = terminal
        .content
        .iter()
        .filter_map(|content| content.as_text().map(|text| text.text.clone()))
        .collect::<String>();
    assert_ne!(terminal.is_error, Some(true), "{terminal_text}");
    assert!(
        terminal_text.contains("unset:unset") && !terminal_text.contains("fake-"),
        "a terminal start goes through configure_terminal_subprocess: {terminal_text}"
    );

    #[cfg(target_os = "linux")]
    {
        let running = shell
            .shell(ShellParams {
                command: "sleep 300".to_owned(),
                background: true,
                timeout_secs: Some(0),
                ..Default::default()
            })
            .await;
        let structured = running.structured_content.unwrap();
        let id = structured["process_id"].as_str().unwrap().to_owned();
        let header = running
            .content
            .iter()
            .filter_map(|content| content.as_text().map(|text| text.text.clone()))
            .collect::<String>();
        let pgid = header
            .split("pid ")
            .nth(1)
            .and_then(|rest| rest.split(' ').next())
            .expect("a pid in the header");
        let guards = std::process::Command::new("pgrep")
            .args(["-f", &format!("kaji-process-guard {pgid}$")])
            .output()
            .expect("pgrep runs");
        let guard = String::from_utf8_lossy(&guards.stdout).trim().to_owned();
        assert!(!guard.is_empty(), "{id} has a lifeline guard");
        let environment = std::fs::read(format!("/proc/{guard}/environ")).unwrap();
        let environment = String::from_utf8_lossy(&environment);
        assert!(
            !environment.contains("fake-gitlab-token") && !environment.contains("fake-okd-token"),
            "the guard holds no connector token"
        );
        shell.shutdown_processes().await;
    }
}
