//! The developer watches and stops background processes from outside the
//! model's tool calls: reading their output leaves the model's cursor alone,
//! a stop is journaled as nothing of the model's, and the model is told —
//! in its next turn context and in the process state — that the user stopped
//! the process or that it exited on its own.

#![cfg(unix)]

kaji_test_support::isolated_home!();

mod background_process_support;

use std::time::Duration;

use background_process_support::{done, engine_env, group_gone_within, pid_in, step, Harness};
use kaji::agents::platform_extensions::developer::process::{
    Exit, ProcessSnapshot, ProcessStatus, StopOrigin,
};
use kaji::config::KajiMode;
use rmcp::object;
use tempfile::TempDir;

const TICKER: &str = "echo ready; i=0; while :; do i=$((i+1)); echo tick $i; sleep 0.1; done";

async fn snapshot_until(
    harness: &Harness,
    accept: impl Fn(&ProcessSnapshot) -> bool,
) -> ProcessSnapshot {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let rows = harness.agent.process_snapshot(&harness.session_id).await;
        if let Some(row) = rows.iter().find(|row| accept(row)) {
            return row.clone();
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "no process reached the expected state: {rows:#?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn next_in(text: &str) -> u64 {
    let start = text.find(" · next ").expect("a next cursor") + " · next ".len();
    text.get(start..)
        .unwrap()
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>()
        .parse()
        .unwrap()
}

async fn event_count(harness: &Harness) -> usize {
    harness
        .sessions
        .session_events(&harness.session_id)
        .await
        .unwrap()
        .len()
}

async fn assert_the_user_stop_reaches_the_model_as_the_users(engine: Option<&str>) {
    let memory = TempDir::new().unwrap();
    let _env = engine_env(engine, &memory);
    let label = format!("engine {engine:?}");
    let harness = Harness::new(
        KajiMode::Auto,
        vec![
            step(
                "shell",
                object!({ "command": TICKER, "background": true, "wait_for": "^ready$" }),
            ),
            done(),
            step("process", object!({ "action": "read", "id": "p1" })),
            done(),
            done(),
        ],
    )
    .await;

    harness.turn("start the ticker", None).await;
    let start = harness.tool_texts().await.remove(0);
    let unread_from = next_in(&start);

    let running = snapshot_until(&harness, |row| {
        row.status == ProcessStatus::Running
            && row
                .last_line
                .as_deref()
                .and_then(|line| line.strip_prefix("tick "))
                .and_then(|number| number.parse::<u64>().ok())
                .is_some_and(|number| number >= 3)
    })
    .await;
    assert_eq!(running.id, "p1", "{label}");
    assert_eq!(running.command, TICKER, "{label}");
    assert_eq!(running.pid, pid_in(&start), "{label}");

    let output = harness
        .agent
        .process_output(&harness.session_id, "p1", 0, 1_000)
        .await
        .expect("p1 is known");
    assert_eq!(output.first, 0, "{label}");
    assert_eq!(
        output.lines.first().map(String::as_str),
        Some("ready"),
        "{label}"
    );
    assert!(output.lines.iter().any(|line| line == "tick 1"), "{label}");
    let newest = harness
        .agent
        .process_output(&harness.session_id, "p1", 0, 2)
        .await
        .unwrap();
    assert!(newest.lines.len() <= 2, "{label}: {newest:?}");
    assert_eq!(
        newest.end - newest.first,
        newest.lines.len() as u64,
        "{label}"
    );

    let events_before = event_count(&harness).await;
    assert!(
        harness.agent.stop_process(&harness.session_id, "p1").await,
        "{label}: a running process can be stopped"
    );
    let stopped = snapshot_until(&harness, |row| {
        matches!(row.status, ProcessStatus::Exited { .. })
    })
    .await;
    assert_eq!(
        stopped.status,
        ProcessStatus::Exited {
            exit: Exit::Signal(libc::SIGTERM),
            stopped_by: Some(StopOrigin::User),
        },
        "{label}"
    );
    assert!(!stopped.exit_reported, "{label}");
    assert!(
        group_gone_within(running.pid, Duration::from_secs(5)).await,
        "{label}: the whole group is gone"
    );
    assert_eq!(
        event_count(&harness).await,
        events_before,
        "{label}: the user's stop journals nothing, so nothing of it is the model's"
    );
    assert!(
        !harness.agent.stop_process(&harness.session_id, "p1").await,
        "{label}: nothing left to stop"
    );
    assert!(
        !harness.agent.stop_process("another-session", "p1").await,
        "{label}: processes are scoped to their session"
    );

    harness.turn("what happened to it?", None).await;
    harness.turn("and now?", None).await;
    let texts = harness.tool_texts().await;
    assert_eq!(texts.len(), 2, "{label}: {texts:#?}");
    let read = &texts[1];
    assert!(
        read.starts_with("[p1 killed by SIGTERM · stopped by the user · pid "),
        "{label}: {read}"
    );
    assert!(
        read.contains(&format!("lines {unread_from}-")),
        "{label}: the developer's reads left the model's cursor at {unread_from}: {read}"
    );
    assert!(!read.lines().any(|line| line == "ready"), "{label}: {read}");

    let seen = harness.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 5, "{label}: {seen:#?}");
    let preview: String = TICKER.chars().take(39).collect();
    let reported = format!("• p1: {preview}… — stopped by the user");
    assert!(
        seen[2].contains(&reported),
        "{label}: the next turn says who stopped it: {}",
        seen[2]
    );
    assert!(
        !seen[4].contains("Background processes:"),
        "{label}: once read, the stop is not repeated: {}",
        seen[4]
    );
    assert!(
        snapshot_until(&harness, |row| row.exit_reported).await.id == "p1",
        "{label}"
    );
}

#[tokio::test]
async fn legacy_engine_reports_a_user_stop_to_the_model() {
    assert_the_user_stop_reaches_the_model_as_the_users(None).await;
}

#[tokio::test]
async fn state_machine_reports_a_user_stop_to_the_model() {
    assert_the_user_stop_reaches_the_model_as_the_users(Some("1")).await;
}

const CRASHER: &str = "echo ready; sleep 1; echo bye; exit 3";

async fn assert_an_exit_is_told_once(engine: Option<&str>) {
    let memory = TempDir::new().unwrap();
    let _env = engine_env(engine, &memory);
    let label = format!("engine {engine:?}");
    let harness = Harness::new(
        KajiMode::Auto,
        vec![
            step(
                "shell",
                object!({ "command": CRASHER, "background": true, "wait_for": "^ready$" }),
            ),
            done(),
            step("process", object!({ "action": "read", "id": "p1" })),
            done(),
            done(),
        ],
    )
    .await;

    harness.turn("start it", None).await;
    let exited = snapshot_until(&harness, |row| {
        matches!(row.status, ProcessStatus::Exited { .. })
    })
    .await;
    assert_eq!(
        exited.status,
        ProcessStatus::Exited {
            exit: Exit::Code(3),
            stopped_by: None,
        },
        "{label}"
    );
    assert_eq!(exited.last_line.as_deref(), Some("bye"), "{label}");
    assert!(!exited.exit_reported, "{label}");

    harness.turn("is it still up?", None).await;
    harness.turn("and now?", None).await;
    let read = harness.tool_texts().await.remove(1);
    assert!(read.starts_with("[p1 exited 3 · pid "), "{label}: {read}");
    assert!(read.ends_with("\nbye"), "{label}: {read}");

    let seen = harness.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 5, "{label}: {seen:#?}");
    assert!(
        seen[2].contains(&format!("• p1: {CRASHER} — exited 3")),
        "{label}: {}",
        seen[2]
    );
    assert!(
        !seen[4].contains("Background processes:"),
        "{label}: {}",
        seen[4]
    );
}

#[tokio::test]
async fn legacy_engine_tells_the_model_a_process_exited() {
    assert_an_exit_is_told_once(None).await;
}

#[tokio::test]
async fn state_machine_tells_the_model_a_process_exited() {
    assert_an_exit_is_told_once(Some("1")).await;
}
