//! Esc while a background start waits for its ready line interrupts the
//! call, never the process: it is still running on the next turn.

#![cfg(unix)]

kaji_test_support::isolated_home!();

mod background_process_support;

use std::time::Duration;

use background_process_support::{
    engine_env, group_alive, group_gone_within, pid_in, step, Harness,
};
use kaji::config::KajiMode;
use rmcp::object;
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
        texts[0].contains("interrupted before completing"),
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
