//! Replay v2 needs no new event kind for background processes: every byte the
//! model sees about one comes from a `tool_result`. A strict replay of a
//! session that started, read and stopped a process spawns nothing and serves
//! the recorded results, and the recording journals no kind a plain
//! foreground `shell` call does not.

#![cfg(unix)]

kaji_test_support::isolated_home!();

mod background_process_support;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use background_process_support::{conversation_tool_texts, delayed, engine_env, step, Harness};
use futures::StreamExt;
use kaji::agents::platform_extensions::developer::process::shutdown_all;
use kaji::agents::{Agent, AgentConfig, KajiPlatform, SessionConfig};
use kaji::config::permission::PermissionManager;
use kaji::config::KajiMode;
use kaji::conversation::message::Message;
use kaji::replay::cursor::EventCursor;
use kaji::replay::idgen::SessionIdGen;
use kaji::replay::mode::ReplayMode;
use kaji::replay::provider::ReplayProvider;
use kaji::replay::source::ReplaySource;
use kaji::session::session_manager::SessionType;
use kaji_providers::model::ModelConfig;
use rmcp::object;
use tempfile::TempDir;

const QUERY: &str = "start the server, read it, stop it";

async fn kinds(harness: &Harness, session_id: &str) -> BTreeSet<String> {
    harness
        .sessions
        .session_events(session_id)
        .await
        .unwrap()
        .into_iter()
        .map(|event| event.kind)
        .collect()
}

/// Mounted as `kaji replay` mounts it: no extension is reloaded, the tool list
/// and every tool result come from the journal.
async fn replay(harness: &Harness) -> Result<(String, Duration)> {
    let cursor = Arc::new(EventCursor::load(&harness.sessions, &harness.session_id).await?);
    let first_turn = harness
        .sessions
        .session_events(&harness.session_id)
        .await?
        .into_iter()
        .find(|event| event.kind == "llm_request")
        .expect("the recording called the model")
        .turn_seq;
    let session = harness
        .sessions
        .create_session(
            harness.workspace.clone(),
            format!("replay-of-{}", harness.session_id),
            SessionType::Hidden,
            KajiMode::Auto,
        )
        .await?;
    let provider = ReplayProvider::new(Arc::clone(&cursor), false);
    let position = provider.position();
    let mut config = AgentConfig::new(
        Arc::clone(&harness.sessions),
        Arc::new(PermissionManager::new(
            harness.root.path().join("replay-permissions"),
        )),
        None,
        KajiMode::Auto,
        true,
        KajiPlatform::KajiCli,
    );
    config.use_login_shell_path = Some(false);
    let mut agent = Agent::with_config(config);
    agent.set_idgen(Arc::new(SessionIdGen::new(&cursor.log_meta.idgen_seed)));
    let source = harness
        .sessions
        .get_session(&harness.session_id, false)
        .await?;
    agent.set_replay_mode(ReplayMode::for_session(&source));
    agent.set_replay_source(ReplaySource::new(cursor, Arc::clone(&position)));
    agent
        .update_provider(Arc::new(provider), ModelConfig::new("fixture"), &session.id)
        .await?;

    position.begin_turn(first_turn);
    let started = Instant::now();
    let stream = agent
        .reply(
            Message::user().with_text(QUERY),
            SessionConfig {
                id: session.id.clone(),
                schedule_id: None,
                max_turns: Some(10),
                retry_config: None,
            },
            None,
        )
        .await?;
    tokio::pin!(stream);
    while let Some(event) = stream.next().await {
        event?;
    }
    let elapsed = started.elapsed();
    assert!(
        shutdown_all().await.is_empty(),
        "no background process is alive after the replay"
    );
    Ok((session.id, elapsed))
}

async fn assert_replay_serves_background_processes_from_the_log(
    engine: Option<&str>,
) -> Result<()> {
    let memory = TempDir::new()?;
    let _env = engine_env(engine, &memory);
    let label = format!("engine {engine:?}");

    let baseline = Harness::new(
        KajiMode::Auto,
        vec![step("shell", object!({ "command": "echo foreground" }))],
    )
    .await;
    baseline.turn(QUERY, None).await;
    let baseline_kinds = kinds(&baseline, &baseline.session_id).await;

    let marker = "spawned";
    let harness = Harness::new(
        KajiMode::Auto,
        vec![
            step(
                "shell",
                object!({
                    "command": format!("touch {marker}; echo ready; while :; do echo tick; sleep 0.2; done"),
                    "background": true,
                    "wait_for": "^ready$"
                }),
            ),
            delayed(
                "process",
                object!({ "action": "read", "id": "p1" }),
                Duration::from_millis(500),
            ),
            step("process", object!({ "action": "stop", "id": "p1" })),
        ],
    )
    .await;
    harness.turn(QUERY, None).await;
    let recorded = harness.tool_texts().await;
    assert_eq!(recorded.len(), 3, "{label}: {recorded:#?}");
    assert!(recorded[0].contains("matched"), "{label}: {}", recorded[0]);
    assert!(recorded[1].contains("tick"), "{label}: {}", recorded[1]);
    assert!(
        recorded[2].contains("stopped with TERM"),
        "{label}: {}",
        recorded[2]
    );

    let recorded_kinds = kinds(&harness, &harness.session_id).await;
    let new_kinds: Vec<_> = recorded_kinds.difference(&baseline_kinds).collect();
    assert!(
        new_kinds.is_empty(),
        "{label}: background processes journal no kind a foreground shell call does not: {new_kinds:?}"
    );

    let marker_path = harness.workspace.join(marker);
    std::fs::remove_file(&marker_path)?;
    let (replayed_session, elapsed) = replay(&harness).await?;

    assert!(!marker_path.exists(), "{label}: the replay spawned nothing");
    assert!(
        elapsed < Duration::from_secs(5),
        "{label}: nothing was waited for: {elapsed:?}"
    );
    let replayed = conversation_tool_texts(&harness.sessions, &replayed_session).await;
    assert_eq!(
        replayed, recorded,
        "{label}: the replay serves the recorded results byte for byte"
    );
    let replayed_kinds = kinds(&harness, &replayed_session).await;
    assert!(
        replayed_kinds.is_subset(&recorded_kinds),
        "{label}: {replayed_kinds:?} vs {recorded_kinds:?}"
    );
    Ok(())
}

#[tokio::test]
async fn legacy_engine_replays_background_processes_from_the_log() -> Result<()> {
    assert_replay_serves_background_processes_from_the_log(None).await
}

#[tokio::test]
async fn state_machine_replays_background_processes_from_the_log() -> Result<()> {
    assert_replay_serves_background_processes_from_the_log(Some("1")).await
}
