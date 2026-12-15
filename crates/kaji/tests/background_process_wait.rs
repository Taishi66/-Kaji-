//! `process wait` returns on a match, on exit or on its timeout and says
//! which. Esc while a background start or a wait is waiting interrupts the
//! call, never the process: it is still running on the next turn.

#![cfg(unix)]

kaji_test_support::isolated_home!();

mod background_process_support;

use std::time::Duration;

use background_process_support::{
    engine_env, group_alive, group_gone_within, pid_in, process_call, result_text, shell_call,
    step, Harness,
};
use kaji::agents::platform_extensions::developer::shell::ShellTool;
use kaji::config::KajiMode;
use rmcp::object;
use serde_json::json;
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

async fn assert_cancel_leaves_the_process_running(engine: Option<&str>) {
    let memory = TempDir::new().unwrap();
    let _env = engine_env(engine, &memory);
    let harness = Harness::new(
        KajiMode::Auto,
        vec![
            step(
                "shell",
                object!({
                    "command": "echo starting; sleep 300",
                    "background": true,
                    "wait_for": "never printed",
                    "timeout_secs": 60
                }),
            ),
            step("process", object!({ "action": "list" })),
        ],
    )
    .await;
    let label = format!("engine {engine:?}");

    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(1_500)).await;
        trigger.cancel();
    });
    let started = std::time::Instant::now();
    harness.turn("start it", Some(cancel)).await;
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "{label}: the cancelled wait returned early"
    );
    harness.turn("is it still there?", None).await;

    let texts = harness.tool_texts().await;
    assert_eq!(texts.len(), 2, "{label}: {texts:#?}");
    assert!(
        texts[0].contains("interrupted before completing; p1 keeps running in the background."),
        "{label}: {}",
        texts[0]
    );
    let list = &texts[1];
    assert!(list.starts_with("p1 running · pid "), "{label}: {list}");
    let pgid = pid_in(list);
    assert!(group_alive(pgid), "{label}: Esc did not kill the process");

    assert_eq!(harness.agent.shutdown_processes().await, ["p1"]);
    assert!(group_gone_within(pgid, Duration::from_secs(3)).await);
}

#[tokio::test]
async fn legacy_engine_cancel_leaves_the_process_running() {
    assert_cancel_leaves_the_process_running(None).await;
}

#[tokio::test]
async fn state_machine_cancel_leaves_the_process_running() {
    assert_cancel_leaves_the_process_running(Some("1")).await;
}

async fn assert_cancel_interrupts_a_wait_not_the_process(engine: Option<&str>) {
    let memory = TempDir::new().unwrap();
    let _env = engine_env(engine, &memory);
    let harness = Harness::new(
        KajiMode::Auto,
        vec![
            step(
                "shell",
                object!({
                    "command": "echo ready; sleep 300",
                    "background": true,
                    "wait_for": "^ready$"
                }),
            ),
            step(
                "process",
                object!({ "action": "wait", "id": "p1", "until": "never printed", "timeout_secs": 60 }),
            ),
            step("process", object!({ "action": "list" })),
        ],
    )
    .await;
    let label = format!("engine {engine:?}");

    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(1_500)).await;
        trigger.cancel();
    });
    let started = std::time::Instant::now();
    harness.turn("wait for it", Some(cancel)).await;
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "{label}: the cancelled wait returned early"
    );
    harness.turn("is it still there?", None).await;

    let texts = harness.tool_texts().await;
    assert_eq!(texts.len(), 3, "{label}: {texts:#?}");
    // The wait's own report, not the bare answer the loop substitutes once
    // it stops driving a cancelled tool: the cut reached the model in time.
    assert!(
        texts[1].contains(" · wait interrupted")
            && texts[1]
                .contains("interrupted before completing; p1 keeps running in the background."),
        "{label}: {}",
        texts[1]
    );
    let list = &texts[2];
    assert!(list.starts_with("p1 running · pid "), "{label}: {list}");
    let pgid = pid_in(list);
    assert!(
        group_alive(pgid),
        "{label}: Esc during a wait killed the process"
    );

    harness.agent.shutdown_processes().await;
    assert!(group_gone_within(pgid, Duration::from_secs(3)).await);
}

#[tokio::test]
async fn legacy_engine_cancel_interrupts_a_wait_not_the_process() {
    assert_cancel_interrupts_a_wait_not_the_process(None).await;
}

#[tokio::test]
async fn state_machine_cancel_interrupts_a_wait_not_the_process() {
    assert_cancel_interrupts_a_wait_not_the_process(Some("1")).await;
}

#[tokio::test]
async fn wait_returns_on_match_exit_or_timeout_and_says_which() {
    let tool = ShellTool::new(false).unwrap();
    shell_call(
        &tool,
        json!({
            "command": "echo booting; sleep 1; echo listening; sleep 300",
            "background": true,
            "wait_for": "booting"
        }),
        None,
    )
    .await;
    let matched = result_text(
        &process_call(
            &tool,
            json!({ "action": "wait", "id": "p1", "until": "^listening$" }),
        )
        .await,
    );
    assert!(
        matched.starts_with("[p1 running") && matched.contains(" · matched \"^listening$\"]"),
        "{matched}"
    );
    assert!(matched.ends_with("\nlistening"), "{matched}");

    let started = std::time::Instant::now();
    let timed_out = result_text(
        &process_call(
            &tool,
            json!({ "action": "wait", "id": "p1", "until": "never", "timeout_secs": 1 }),
        )
        .await,
    );
    assert!(
        timed_out.contains(" · no match for \"never\" after 1s, still running]"),
        "{timed_out}"
    );
    assert!(started.elapsed() < Duration::from_secs(5));

    shell_call(
        &tool,
        json!({ "command": "sleep 1; echo bye; exit 4", "background": true, "timeout_secs": 0 }),
        None,
    )
    .await;
    let exited = result_text(&process_call(&tool, json!({ "action": "wait", "id": "p2" })).await);
    assert!(exited.starts_with("[p2 exited 4"), "{exited}");
    assert!(exited.ends_with("\nbye"), "{exited}");

    let invalid = process_call(&tool, json!({ "action": "wait", "id": "p1", "until": "(" })).await;
    assert!(invalid.is_error.unwrap_or(false), "{invalid:?}");
    tool.shutdown_processes().await;
}
