//! An ACP client that offers a terminal does not take the shell out of the
//! workspace sandbox, in either agent loop. Own test binary: it sets the
//! process environment.
#![recursion_limit = "256"]

kaji_test_support::isolated_home!();
#[allow(dead_code)]
#[path = "acp_common_tests/mod.rs"]
mod common_tests;

use common_tests::fixtures::server::AcpServerConnection;
use common_tests::fixtures::{
    run_test, send_custom, Connection, OpenAiFixture, Session, SessionData, TestConnectionConfig,
};
use common_tests::{
    run_shell_terminal_workspace_sandbox, run_write_outside_the_workspace_is_refused,
};
use std::sync::Arc;

fn run_with_engine(state_machine: Option<&'static str>) {
    let _env = env_lock::lock_env([
        ("KAJI_SHELL_SANDBOX", Some("workspace")),
        ("KAJI_STATE_MACHINE", state_machine),
    ]);
    run_test(async { run_shell_terminal_workspace_sandbox::<AcpServerConnection>().await });
}

#[test]
fn the_shell_stays_out_of_the_client_terminal_with_the_legacy_loop() {
    run_with_engine(None);
}

#[test]
fn the_shell_stays_out_of_the_client_terminal_with_the_state_machine() {
    run_with_engine(Some("1"));
}

fn run_write_refusal_with_engine(state_machine: Option<&'static str>) {
    let _env = env_lock::lock_env([
        ("KAJI_SHELL_SANDBOX", Some("workspace")),
        ("KAJI_STATE_MACHINE", state_machine),
    ]);
    run_test(async { run_write_outside_the_workspace_is_refused::<AcpServerConnection>().await });
}

#[test]
fn a_write_outside_the_workspace_is_a_failed_tool_call_with_the_legacy_loop() {
    run_write_refusal_with_engine(None);
}

#[test]
fn a_write_outside_the_workspace_is_a_failed_tool_call_with_the_state_machine() {
    run_write_refusal_with_engine(Some("1"));
}

/// An app's direct tool call is refused by the sandbox the way a
/// `never_allow` rule refuses it: invalid params, the refusal as the data.
#[test]
fn an_app_tool_call_outside_the_workspace_is_refused_as_invalid_params() {
    let _env = env_lock::lock_env([
        ("KAJI_SHELL_SANDBOX", Some("workspace")),
        ("KAJI_STATE_MACHINE", None),
    ]);
    run_test(async {
        let openai = OpenAiFixture::new(vec![], Arc::new(kaji_test_support::IgnoreSessionId)).await;
        let mut conn = AcpServerConnection::new(
            TestConnectionConfig {
                builtins: vec!["developer".to_string()],
                cwd: Some(tempfile::tempdir().unwrap()),
                ..Default::default()
            },
            openai,
        )
        .await;
        let SessionData { session, .. } = conn.new_session().await.unwrap();
        let outside = tempfile::tempdir().unwrap();
        let file = outside.path().join("w.txt");

        let error = send_custom(
            conn.cx(),
            "_kaji/unstable/tools/call",
            serde_json::json!({
                "sessionId": session.session_id().0,
                "name": "write",
                "arguments": { "path": file, "content": "x" },
            }),
        )
        .await
        .unwrap_err();

        assert_eq!(error.code, agent_client_protocol::ErrorCode::InvalidParams);
        let data = error
            .data
            .as_ref()
            .and_then(|data| data.as_str())
            .unwrap_or("");
        assert!(
            data.starts_with("Refused by the shell sandbox (workspace): ")
                && data.contains("is outside the workspace"),
            "{error:?}"
        );
        assert!(!file.exists());
    });
}
