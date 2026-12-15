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

    let output =
        kaji::agents::retry::execute_shell_command(PROBE, std::time::Duration::from_secs(10))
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
}
