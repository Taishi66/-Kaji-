//! A process started with `stdin: true` takes input: the model waits for a
//! prompt, answers it, and waits for the result.

#![cfg(unix)]

kaji_test_support::isolated_home!();

mod background_process_support;

use std::time::Duration;

use background_process_support::{
    engine_env, group_gone_within, pid_in, process_call, result_text, shell_call, step, Harness,
};
use kaji::agents::platform_extensions::developer::shell::ShellTool;
use kaji::config::KajiMode;
use rmcp::object;
use serde_json::json;
use tempfile::TempDir;

const PROMPT_SCRIPT: &str =
    "echo starting; sleep 1; echo 'name?'; read -r name; sleep 1; echo \"hi $name\"";

async fn assert_prompt_answered_through_input(engine: Option<&str>) {
    let memory = TempDir::new().unwrap();
    let _env = engine_env(engine, &memory);
    let harness = Harness::new(
        KajiMode::Auto,
        vec![
            step(
                "shell",
                object!({
                    "command": PROMPT_SCRIPT,
                    "background": true,
                    "stdin": true,
                    "wait_for": "^starting$"
                }),
            ),
            step(
                "process",
                object!({ "action": "wait", "id": "p1", "until": "name\\?" }),
            ),
            step(
                "process",
                object!({ "action": "input", "id": "p1", "text": "kaji\n" }),
            ),
            step(
                "process",
                object!({ "action": "wait", "id": "p1", "until": "^hi kaji$" }),
            ),
        ],
    )
    .await;
    let label = format!("engine {engine:?}");
    harness.turn("answer the prompt", None).await;

    let texts = harness.tool_texts().await;
    assert_eq!(texts.len(), 4, "{label}: {texts:#?}");
    assert!(texts[0].starts_with("[p1 running"), "{label}: {}", texts[0]);
    assert!(
        texts[1].contains(r#"matched "name\\?""#) && texts[1].ends_with("\nname?"),
        "{label}: {}",
        texts[1]
    );
    assert!(texts[2].contains("sent 5 bytes"), "{label}: {}", texts[2]);
    assert!(
        texts[3].contains("matched \"^hi kaji$\"") && texts[3].contains("\nhi kaji"),
        "{label}: {}",
        texts[3]
    );
    let pgid = pid_in(&texts[0]);
    harness.agent.shutdown_processes().await;
    assert!(group_gone_within(pgid, Duration::from_secs(3)).await);
}

#[tokio::test]
async fn legacy_engine_answers_a_prompt_through_input() {
    assert_prompt_answered_through_input(None).await;
}

#[tokio::test]
async fn state_machine_answers_a_prompt_through_input() {
    assert_prompt_answered_through_input(Some("1")).await;
}

#[tokio::test]
async fn close_stdin_sends_end_of_file() {
    let tool = ShellTool::new(false).unwrap();
    let start = shell_call(
        &tool,
        json!({
            "command": "cat; echo eof reached",
            "background": true,
            "stdin": true,
            "timeout_secs": 1
        }),
        None,
    )
    .await;
    assert!(result_text(&start).starts_with("[p1 running"), "{start:?}");

    let sent = process_call(
        &tool,
        json!({ "action": "input", "id": "p1", "text": "one\n", "close_stdin": true }),
    )
    .await;
    assert!(!sent.is_error.unwrap_or(false), "{sent:?}");
    let sent = result_text(&sent);
    assert!(sent.contains("stdin closed"), "{sent}");

    let done = result_text(
        &process_call(
            &tool,
            json!({ "action": "wait", "id": "p1", "until": "eof reached", "timeout_secs": 5 }),
        )
        .await,
    );
    assert!(done.starts_with("[p1 exited 0"), "{done}");
    let output = format!("{sent}\n{done}");
    assert!(
        output.contains("\none\n") && output.contains("\neof reached"),
        "cat echoed the line, then saw end of file: {output}"
    );

    let again = process_call(
        &tool,
        json!({ "action": "input", "id": "p1", "text": "x\n" }),
    )
    .await;
    assert!(again.is_error.unwrap_or(false), "{again:?}");
}

#[tokio::test]
async fn input_needs_a_running_process_started_with_stdin() {
    let tool = ShellTool::new(false).unwrap();
    shell_call(
        &tool,
        json!({ "command": "sleep 300", "background": true, "timeout_secs": 1 }),
        None,
    )
    .await;
    let refused = process_call(
        &tool,
        json!({ "action": "input", "id": "p1", "text": "x\n" }),
    )
    .await;
    assert!(refused.is_error.unwrap_or(false), "{refused:?}");
    assert!(
        result_text(&refused).contains("stdin: true"),
        "{}",
        result_text(&refused)
    );

    shell_call(
        &tool,
        json!({ "command": "exit 3", "background": true, "stdin": true }),
        None,
    )
    .await;
    let exited = process_call(
        &tool,
        json!({ "action": "input", "id": "p2", "text": "x\n" }),
    )
    .await;
    assert!(exited.is_error.unwrap_or(false), "{exited:?}");
    assert!(
        result_text(&exited).contains("exited 3"),
        "{}",
        result_text(&exited)
    );

    let missing = process_call(&tool, json!({ "action": "input", "id": "p1" })).await;
    assert!(missing.is_error.unwrap_or(false), "{missing:?}");
    tool.shutdown_processes().await;
}
