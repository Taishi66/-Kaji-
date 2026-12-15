//! The turn context lists the running background processes: one short line
//! each, no counters, so the block keeps its bytes while nothing changes and
//! changes once when a process exits.

#![cfg(unix)]

kaji_test_support::isolated_home!();

mod background_process_support;

use background_process_support::{done, engine_env, step, Harness};
use kaji::config::KajiMode;
use rmcp::object;
use tempfile::TempDir;

const BLOCK: &str = "Background processes:\n\
                     • p1: echo ready; sleep 300 — running\n\
                     → process(action: \"read\", id) for output; process(action: \"stop\", id) to stop.";

async fn turn_context_messages(harness: &Harness) -> Vec<String> {
    let session = harness
        .sessions
        .get_session(&harness.session_id, true)
        .await
        .unwrap();
    session
        .conversation
        .expect("the session has a conversation")
        .messages()
        .iter()
        .filter(|message| message.is_turn_context())
        .map(|message| message.as_concat_text())
        .collect()
}

async fn assert_block_tracks_running_processes(engine: Option<&str>) {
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
                    "wait_for": "ready"
                }),
            ),
            done(),
            step("process", object!({ "action": "list" })),
            step("process", object!({ "action": "list" })),
            done(),
            step("process", object!({ "action": "list" })),
            done(),
        ],
    )
    .await;
    let label = format!("engine {engine:?}");

    harness.turn("start a server", None).await;
    harness.turn("check on it", None).await;
    let stopped = harness.agent.shutdown_processes().await;
    assert_eq!(stopped, ["p1"], "{label}");
    harness.turn("check again", None).await;

    // The state machine recomposes the block before every call, so it lists
    // the process from the call right after the start; the legacy loop
    // composes it once per turn.
    let state_machine = engine.is_some();
    let first_listed = if state_machine { 1 } else { 2 };
    let seen = harness.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 7, "{label}: {seen:#?}");
    for (call, block) in seen.iter().enumerate() {
        let listed = block.contains("Background processes:");
        assert_eq!(
            listed,
            (first_listed..=4).contains(&call),
            "{label}: call {call} got {block}"
        );
        if listed {
            assert!(block.contains(BLOCK), "{label}: call {call} got {block}");
        }
    }

    let listing: Vec<String> = turn_context_messages(&harness)
        .await
        .into_iter()
        .filter(|block| block.contains("Background processes:"))
        .collect();
    let turns_listing = if state_machine { 2 } else { 1 };
    assert_eq!(
        listing.len(),
        turns_listing,
        "{label}: an unchanged block is sent once per turn: {listing:#?}"
    );
}

#[tokio::test]
async fn legacy_engine_turn_context_lists_running_processes() {
    assert_block_tracks_running_processes(None).await;
}

#[tokio::test]
async fn state_machine_turn_context_lists_running_processes() {
    assert_block_tracks_running_processes(Some("1")).await;
}
