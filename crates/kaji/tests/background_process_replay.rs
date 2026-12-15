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
use background_process_support::{
    conversation_tool_texts, delayed, done, engine_env, step, Harness,
};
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

/// Mounted as `kaji replay` mounts it: no extension is reloaded, the tool list,
/// every tool result and every turn-context block come from the journal.
async fn replay(harness: &Harness, queries: &[&str]) -> Result<(String, Duration)> {
    let cursor = Arc::new(EventCursor::load(&harness.sessions, &harness.session_id).await?);
    let mut turns: Vec<i64> = Vec::new();
    for event in harness.sessions.session_events(&harness.session_id).await? {
        if event.kind == "llm_request" && !turns.contains(&event.turn_seq) {
            turns.push(event.turn_seq);
        }
    }
    assert_eq!(turns.len(), queries.len(), "one recorded turn per query");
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

    let started = Instant::now();
    for (turn, query) in turns.into_iter().zip(queries) {
        position.begin_turn(turn);
        let stream = agent
            .reply(
                Message::user().with_text(*query),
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
    let (replayed_session, elapsed) = replay(&harness, &[QUERY]).await?;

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

async fn turn_contexts(harness: &Harness, session_id: &str) -> Vec<String> {
    let session = harness
        .sessions
        .get_session(session_id, true)
        .await
        .unwrap();
    session
        .conversation
        .expect("the session has a conversation")
        .messages()
        .iter()
        .filter(|message| message.is_turn_context())
        .map(Message::as_concat_text)
        .collect()
}

const PROMPT_SCRIPT: &str = "touch spawned; echo 'name?'; read -r name; sleep 1; \
                             echo \"hi $name\"; read -r more; sleep 1; echo \"got $more\"; sleep 300";

/// An interactive session over two turns, then its replay: the waits, the
/// input and the turn-context block that listed the process are all served
/// from the journal, and nothing is spawned or written.
async fn assert_replay_serves_an_interactive_session(engine: Option<&str>) -> Result<()> {
    let memory = TempDir::new()?;
    let _env = engine_env(engine, &memory);
    let label = format!("engine {engine:?}");
    let queries = ["start the prompt and answer it", "finish it"];
    let harness = Harness::new(
        KajiMode::Auto,
        vec![
            step(
                "shell",
                object!({
                    "command": PROMPT_SCRIPT,
                    "background": true,
                    "stdin": true,
                    "wait_for": "name\\?"
                }),
            ),
            step(
                "process",
                object!({ "action": "input", "id": "p1", "text": "kaji\n" }),
            ),
            step(
                "process",
                object!({ "action": "wait", "id": "p1", "until": "^hi kaji$" }),
            ),
            done(),
            step(
                "process",
                object!({ "action": "input", "id": "p1", "text": "more\n" }),
            ),
            step(
                "process",
                object!({ "action": "wait", "id": "p1", "until": "^got more$" }),
            ),
            step("process", object!({ "action": "stop", "id": "p1" })),
            done(),
        ],
    )
    .await;
    for query in queries {
        harness.turn(query, None).await;
    }
    let recorded = harness.tool_texts().await;
    assert_eq!(recorded.len(), 6, "{label}: {recorded:#?}");
    assert!(
        recorded[2].contains("matched") && recorded[2].ends_with("\nhi kaji"),
        "{label}: {}",
        recorded[2]
    );
    assert!(
        recorded[4].contains("matched") && recorded[4].ends_with("\ngot more"),
        "{label}: {}",
        recorded[4]
    );
    let recorded_contexts = turn_contexts(&harness, &harness.session_id).await;
    assert!(
        recorded_contexts
            .iter()
            .any(|block| block.contains("Background processes:")),
        "{label}: the recording listed the process: {recorded_contexts:#?}"
    );

    let marker_path = harness.workspace.join("spawned");
    std::fs::remove_file(&marker_path)?;
    let (replayed_session, elapsed) = replay(&harness, &queries).await?;

    assert!(!marker_path.exists(), "{label}: the replay spawned nothing");
    assert!(
        elapsed < Duration::from_secs(5),
        "{label}: nothing was waited for: {elapsed:?}"
    );
    let replayed = conversation_tool_texts(&harness.sessions, &replayed_session).await;
    assert_eq!(replayed, recorded, "{label}: tool results byte for byte");
    let replayed_contexts = turn_contexts(&harness, &replayed_session).await;
    assert_eq!(
        replayed_contexts, recorded_contexts,
        "{label}: turn_context serves the process list verbatim"
    );
    Ok(())
}

#[tokio::test]
async fn legacy_engine_replays_an_interactive_session() -> Result<()> {
    assert_replay_serves_an_interactive_session(None).await
}

#[tokio::test]
async fn state_machine_replays_an_interactive_session() -> Result<()> {
    assert_replay_serves_an_interactive_session(Some("1")).await
}

const CRASHER: &str = "touch spawned; echo ready; sleep 1; echo bye; exit 3";

/// A process that exits between two turns is announced in the next turn
/// context. The block reaches the prompt only through the journaled
/// `turn_context`, so the replay serves it verbatim without a process.
async fn assert_replay_serves_an_exit_notice(engine: Option<&str>) -> Result<()> {
    let memory = TempDir::new()?;
    let _env = engine_env(engine, &memory);
    let label = format!("engine {engine:?}");
    let queries = ["start it", "is it still up?", "and now?"];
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
    harness.turn(queries[0], None).await;
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    harness.turn(queries[1], None).await;
    harness.turn(queries[2], None).await;
    let recorded = harness.tool_texts().await;
    assert!(
        recorded[1].starts_with("[p1 exited 3"),
        "{label}: {}",
        recorded[1]
    );
    let recorded_contexts = turn_contexts(&harness, &harness.session_id).await;
    assert!(
        recorded_contexts
            .iter()
            .any(|block| block.contains("— exited 3")),
        "{label}: the exit was announced: {recorded_contexts:#?}"
    );

    let marker_path = harness.workspace.join("spawned");
    std::fs::remove_file(&marker_path)?;
    let (replayed_session, elapsed) = replay(&harness, &queries).await?;

    assert!(!marker_path.exists(), "{label}: the replay spawned nothing");
    assert!(elapsed < Duration::from_secs(5), "{label}: {elapsed:?}");
    let replayed = conversation_tool_texts(&harness.sessions, &replayed_session).await;
    assert_eq!(replayed, recorded, "{label}: tool results byte for byte");
    let replayed_contexts = turn_contexts(&harness, &replayed_session).await;
    assert_eq!(
        replayed_contexts, recorded_contexts,
        "{label}: the exit notice is served from the journal"
    );
    Ok(())
}

#[tokio::test]
async fn legacy_engine_replays_an_exit_notice() -> Result<()> {
    assert_replay_serves_an_exit_notice(None).await
}

#[tokio::test]
async fn state_machine_replays_an_exit_notice() -> Result<()> {
    assert_replay_serves_an_exit_notice(Some("1")).await
}

const TERMINAL_PROMPT: &str =
    "touch spawned; python3 -c \"name = input('name? '); print('hi ' + name)\"";

/// A session on a terminal replays like any other: the prompt seen without
/// its newline and the answer come from journaled tool results.
async fn assert_replay_serves_a_terminal_session(engine: Option<&str>) -> Result<()> {
    let memory = TempDir::new()?;
    let _env = engine_env(engine, &memory);
    let label = format!("engine {engine:?}");
    let queries = ["answer the prompt"];
    let harness = Harness::new(
        KajiMode::Auto,
        vec![
            step(
                "shell",
                object!({
                    "command": TERMINAL_PROMPT,
                    "background": true,
                    "tty": true,
                    "wait_for": "name\\? $"
                }),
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
    harness.turn(queries[0], None).await;
    let recorded = harness.tool_texts().await;
    assert!(
        recorded[0].contains("\nname? \n\np1 keeps running."),
        "{label}: {}",
        recorded[0]
    );
    let answered = format!("{}\n{}", recorded[1], recorded[2]);
    assert!(
        answered.lines().any(|line| line == "hi kaji"),
        "{label}: the answer reached the input result or the wait: {answered}"
    );
    harness.agent.shutdown_processes().await;

    let marker_path = harness.workspace.join("spawned");
    std::fs::remove_file(&marker_path)?;
    let (replayed_session, _) = replay(&harness, &queries).await?;

    assert!(!marker_path.exists(), "{label}: the replay spawned nothing");
    let replayed = conversation_tool_texts(&harness.sessions, &replayed_session).await;
    assert_eq!(replayed, recorded, "{label}: tool results byte for byte");
    Ok(())
}

#[tokio::test]
async fn legacy_engine_replays_a_terminal_session() -> Result<()> {
    assert_replay_serves_a_terminal_session(None).await
}

#[tokio::test]
async fn state_machine_replays_a_terminal_session() -> Result<()> {
    assert_replay_serves_a_terminal_session(Some("1")).await
}
