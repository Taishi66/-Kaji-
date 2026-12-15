//! Cancelling a turn while a foreground shell runs reports that shell as
//! interrupted and kills it, while a process the same turn started in the
//! background keeps running.

#![cfg(unix)]

kaji_test_support::isolated_home!();

mod background_process_support;

use std::time::Duration;

use background_process_support::{
    engine_env, group_alive, kill_group, pid_in, step, Harness, Step,
};
use futures::StreamExt;
use kaji::agents::{AgentEvent, SessionConfig};
use kaji::config::KajiMode;
use kaji::conversation::message::Message;
use rmcp::object;
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

const FOREGROUND_CALL: &str = "call-1";

fn steps() -> Vec<Step> {
    vec![
        step(
            "shell",
            object!({
                "command": "echo ready; exec sleep 60",
                "background": true,
                "wait_for": "^ready$",
            }),
        ),
        step(
            "shell",
            object!({ "command": "echo $$ > foreground.pid; echo started; exec sleep 30" }),
        ),
    ]
}

/// Drives the turn and cancels it on the first output line of the
/// foreground shell.
async fn turn_cancelled_by_foreground_output(harness: &Harness, cancel: CancellationToken) {
    let stream = harness
        .agent
        .reply(
            Message::user().with_text("start the server, then run the slow command"),
            SessionConfig {
                id: harness.session_id.clone(),
                schedule_id: None,
                max_turns: Some(10),
                retry_config: None,
            },
            Some(cancel.clone()),
        )
        .await
        .unwrap();
    tokio::pin!(stream);
    tokio::time::timeout(Duration::from_secs(30), async {
        while let Some(event) = stream.next().await {
            if let AgentEvent::McpNotification((id, _)) = event.unwrap() {
                if id == FOREGROUND_CALL {
                    cancel.cancel();
                }
            }
        }
    })
    .await
    .expect("the cancelled turn ends");
}

fn pid_alive(pid: &str) -> bool {
    let pid = pid.trim().parse::<i32>().unwrap();
    unsafe { libc::kill(pid, 0) == 0 }
}

async fn assert_cancel_spares_the_background_process(engine: Option<&str>) {
    let memory = TempDir::new().unwrap();
    let _env = engine_env(engine, &memory);
    let label = format!("engine {engine:?}");
    let harness = Harness::new(KajiMode::Auto, steps()).await;

    let cancel = CancellationToken::new();
    turn_cancelled_by_foreground_output(&harness, cancel.clone()).await;
    assert!(
        cancel.is_cancelled(),
        "{label}: the foreground shell never streamed its first line"
    );

    let foreground_pid = std::fs::read_to_string(harness.workspace.join("foreground.pid")).unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while pid_alive(&foreground_pid) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{label}: the cancelled foreground shell is still running"));

    harness.turn("what happened?", None).await;
    let texts = harness.tool_texts().await;
    assert_eq!(texts.len(), 2, "{label}: {texts:#?}");
    let (start, foreground) = (&texts[0], &texts[1]);
    assert!(start.starts_with("[p1 running · pid "), "{label}: {start}");
    assert!(
        foreground.contains("interrupted before completing"),
        "{label}: {foreground}"
    );

    let background = pid_in(start);
    let alive = group_alive(background);
    kill_group(background);
    assert!(
        alive,
        "{label}: the background process must outlive the cancelled turn"
    );
}

#[tokio::test]
async fn legacy_cancel_kills_the_foreground_shell_and_spares_the_background_process() {
    assert_cancel_spares_the_background_process(None).await;
}

#[tokio::test]
async fn state_machine_cancel_kills_the_foreground_shell_and_spares_the_background_process() {
    assert_cancel_spares_the_background_process(Some("1")).await;
}
