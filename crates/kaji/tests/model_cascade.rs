//! The model cascade in both agent loops, through a scripted provider: the
//! fast tier for routine calls, the session's model once a turn starts
//! failing, back to the fast tier at the next user message, and a replay
//! that serves the recorded routes.

kaji_test_support::isolated_home!();

mod cascade_support;

use std::sync::Arc;

use cascade_support::{cascade_env, cascade_env_with, Harness, HarnessOptions, Step, FAST, STRONG};
use futures::StreamExt;
use kaji::agents::cascade::notice_route;
use kaji::agents::{Agent, AgentConfig, KajiPlatform, SessionConfig};
use kaji::config::permission::{PermissionLevel, PermissionManager};
use kaji::config::{KajiMode, ModelLock, ModelRole};
use kaji::conversation::message::{Message, MessageContent};
use kaji::replay::cursor::EventCursor;
use kaji::replay::idgen::SessionIdGen;
use kaji::replay::mode::ReplayMode;
use kaji::replay::provider::ReplayProvider;
use kaji::replay::source::ReplaySource;
use kaji::session::session_manager::SessionType;
use kaji_providers::errors::ProviderError;
use kaji_providers::model::ModelConfig;
use tempfile::TempDir;

const TEAM_FILE: &str = "/etc/kaji/team.yaml";

const ESCALATING: [Step; 5] = [
    Step::Shell("exit 3"),
    Step::Shell("exit 4"),
    Step::Shell("echo ok"),
    Step::Done,
    Step::Done,
];

fn notices(messages: &[Message]) -> Vec<String> {
    messages
        .iter()
        .filter(|message| notice_route(message).is_some())
        .flat_map(|message| message.content.iter())
        .filter_map(|content| match content {
            MessageContent::SystemNotification(notification) => Some(notification.msg.clone()),
            _ => None,
        })
        .collect()
}

async fn run_escalating(harness: &Harness) -> Vec<String> {
    let mut seen = notices(&harness.turn("fix the build").await);
    seen.extend(notices(&harness.turn("now the tests").await));
    seen
}

async fn routine_turn_stays_on_fast_tier(engine: Option<&str>) {
    let memory = TempDir::new().unwrap();
    let _env = cascade_env(engine, Some("auto"), &memory);
    let harness = Harness::new(vec![
        Step::Shell("echo one"),
        Step::Shell("echo two"),
        Step::Shell("echo three"),
        Step::Done,
    ])
    .await;
    let shown = notices(&harness.turn("list things").await);
    assert_eq!(harness.models(), vec![FAST; 4], "{engine:?}");
    assert!(shown.is_empty(), "{engine:?}: no notice without a move up");
    assert!(
        !harness
            .event_kinds()
            .await
            .contains(&"model_route".to_string())
            || harness
                .llm_requests()
                .await
                .iter()
                .all(|(model, _)| model == FAST),
        "{engine:?}"
    );
}

async fn two_failures_escalate_for_the_rest_of_the_reply(engine: Option<&str>) {
    let memory = TempDir::new().unwrap();
    let _env = cascade_env(engine, Some("auto"), &memory);
    let harness = Harness::new(ESCALATING.to_vec()).await;
    let shown = run_escalating(&harness).await;
    assert_eq!(
        harness.models(),
        vec![FAST, FAST, STRONG, STRONG, FAST],
        "{engine:?}: up after two failures, down at the next user message"
    );
    assert_eq!(
        shown,
        vec![format!(
            "Switched to {STRONG} for this turn: 2 tool calls failed in a row."
        )],
        "{engine:?}: one notice, at the move up"
    );
    assert_eq!(
        harness.requested_models(&harness.session_id).await,
        vec![
            Some(FAST.to_string()),
            Some(FAST.to_string()),
            Some(STRONG.to_string()),
            Some(STRONG.to_string()),
            Some(FAST.to_string()),
        ],
        "{engine:?}: every assistant message names the model asked"
    );
    let routes = harness
        .event_kinds()
        .await
        .into_iter()
        .filter(|kind| kind == "model_route")
        .count();
    assert_eq!(routes, 5, "{engine:?}: one model_route per call");
    let recorded: Vec<_> = harness
        .llm_requests()
        .await
        .into_iter()
        .map(|(model, _)| model)
        .collect();
    assert_eq!(recorded, harness.models(), "{engine:?}");

    assert_eq!(
        ledger_by_model(&harness).await,
        vec![(FAST.to_string(), 3), (STRONG.to_string(), 2)],
        "{engine:?}: usage is booked to the model called, as /cost models reads it"
    );
}

/// `/cost models` rows: model and number of ledger entries.
async fn ledger_by_model(harness: &Harness) -> Vec<(String, i64)> {
    let report = kaji::metrics::report(
        &harness.sessions,
        kaji::metrics::MetricsWindow::Last5h,
        kaji::metrics::MetricsDimension::Model,
        chrono::Local::now() + chrono::Duration::minutes(1),
    )
    .await
    .unwrap();
    let mut rows: Vec<_> = report
        .rows
        .into_iter()
        .filter(|row| row.key != "naming")
        .map(|row| (row.key, row.entries))
        .collect();
    rows.sort();
    rows
}

async fn repeated_identical_call_escalates(engine: Option<&str>) {
    let memory = TempDir::new().unwrap();
    let _env = cascade_env(engine, Some("auto"), &memory);
    let harness = Harness::new(vec![
        Step::Shell("echo same"),
        Step::Shell("echo same"),
        Step::Shell("echo same"),
        Step::Done,
    ])
    .await;
    let shown = notices(&harness.turn("look").await);
    assert_eq!(
        harness.models(),
        vec![FAST, FAST, FAST, STRONG],
        "{engine:?}"
    );
    assert_eq!(
        shown,
        vec![format!(
            "Switched to {STRONG} for this turn: `shell` was called 3 times with the same arguments."
        )],
        "{engine:?}"
    );
}

async fn both_tiers_send_identical_requests(engine: Option<&str>) {
    let run = |cascade: Option<&'static str>| async move {
        let memory = TempDir::new().unwrap();
        let _env = cascade_env(engine, cascade, &memory);
        let harness = Harness::new(ESCALATING.to_vec()).await;
        run_escalating(&harness).await;
        (harness.models(), harness.requests())
    };
    let (on_models, on) = run(Some("auto")).await;
    let (off_models, off) = run(None).await;
    assert_ne!(on_models, off_models, "{engine:?}: the models differ");
    assert_eq!(on.len(), 5, "{engine:?}");
    for (index, (on, off)) in on.iter().zip(&off).enumerate() {
        assert_eq!(
            on, off,
            "{engine:?}: call {index} is the same request whichever tier sends it"
        );
    }
}

async fn locked_model_disables_cascade_without_locked_fast_model(engine: Option<&str>) {
    let memory = TempDir::new().unwrap();
    let _env = cascade_env(engine, Some("auto"), &memory);
    let lock = ModelLock::new(None, Some(STRONG), TEAM_FILE);
    let harness = Harness::with(
        ESCALATING.to_vec(),
        HarnessOptions {
            agent_config: Box::new(move |config| config.with_model_lock(Some(lock))),
            ..HarnessOptions::default()
        },
    )
    .await;
    let status = command_text(&harness.turn("/cascade").await);
    assert_eq!(
        status,
        format!(
            "Model cascade: off (your team settings lock the model ({TEAM_FILE}) and lock no KAJI_CASCADE_FAST_MODEL)."
        ),
        "{engine:?}"
    );
    run_escalating(&harness).await;
    assert_eq!(harness.models(), vec![STRONG; 5], "{engine:?}");

    for script in failure_scripts() {
        let lock = ModelLock::new(None, Some(STRONG), TEAM_FILE)
            .with_locked_role(ModelRole::CascadeFast, FAST);
        let harness = Harness::with(
            script.clone(),
            HarnessOptions {
                agent_config: Box::new(move |config| config.with_model_lock(Some(lock))),
                ..HarnessOptions::default()
            },
        )
        .await;
        harness.turn("work").await;
        harness.turn("more").await;
        let models = harness.models();
        assert!(
            models.iter().any(|model| model == FAST),
            "{engine:?}: the locked fast model runs: {script:?}"
        );
        assert!(
            models.iter().all(|model| model == FAST || model == STRONG),
            "{engine:?}: no third model: {models:?} for {script:?}"
        );
    }
}

/// Failure scripts drawn from a fixed seed: the same draws on every run.
fn failure_scripts() -> Vec<Vec<Step>> {
    let mut seed: u64 = 0x5eed_cafe;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    (0..6)
        .map(|_| {
            let mut script: Vec<Step> = (0..6)
                .map(|_| match next() % 4 {
                    0 => Step::Shell("exit 1"),
                    1 => Step::Shell("echo same"),
                    2 => Step::Shell("echo ok"),
                    _ => Step::Done,
                })
                .collect();
            script.push(Step::Done);
            script
        })
        .collect()
}

fn command_text(messages: &[Message]) -> String {
    messages
        .iter()
        .map(Message::as_concat_text)
        .filter(|text| text.starts_with("Model cascade") || text.contains("cascade is locked"))
        .collect::<Vec<_>>()
        .join("\n")
}

async fn cascade_command_switches_the_session(engine: Option<&str>) {
    let memory = TempDir::new().unwrap();
    let _env = cascade_env(engine, None, &memory);
    let harness = Harness::new(vec![Step::Shell("echo one"), Step::Done, Step::Done]).await;
    assert_eq!(
        command_text(&harness.turn("/cascade").await),
        "Model cascade: off (KAJI_CASCADE is off).",
        "{engine:?}"
    );
    let on = command_text(&harness.turn("/cascade on").await);
    assert!(
        on.starts_with(&format!(
            "Model cascade: on. Routine calls go to {FAST} (fast tier)"
        )),
        "{engine:?}: {on}"
    );
    harness.turn("go").await;
    assert_eq!(harness.models(), vec![FAST, FAST], "{engine:?}");
    assert_eq!(
        command_text(&harness.turn("/cascade off").await),
        "Model cascade: off (turned off for this session with /cascade off).",
        "{engine:?}"
    );
    harness.turn("again").await;
    assert_eq!(harness.models(), vec![FAST, FAST, STRONG], "{engine:?}");
}

fn thinking(messages: &[Message]) -> Vec<String> {
    messages
        .iter()
        .flat_map(|message| message.content.iter())
        .filter_map(|content| match content {
            MessageContent::Thinking(thinking) => Some(thinking.thinking.clone()),
            _ => None,
        })
        .collect()
}

async fn a_reasoning_turn_never_switches_model(engine: Option<&str>) {
    let memory = TempDir::new().unwrap();
    let _env = cascade_env(engine, Some("auto"), &memory);
    let harness = Harness::new(vec![
        Step::ThinkShell("exit 3"),
        Step::ThinkShell("exit 4"),
        Step::ThinkShell("echo ok"),
        Step::Done,
        Step::Done,
    ])
    .await;
    let shown = notices(&harness.turn("fix the build").await);
    assert_eq!(
        harness.models(),
        vec![FAST; 4],
        "{engine:?}: a turn that holds reasoning blocks stays on its model"
    );
    assert!(
        shown.is_empty(),
        "{engine:?}: no move up, no notice: {shown:?}"
    );
    let calls = harness.seen.lock().unwrap().clone();
    let signatures = |messages: &[Message]| -> Vec<String> {
        messages
            .iter()
            .flat_map(|message| message.content.iter())
            .filter_map(|content| match content {
                MessageContent::Thinking(thinking) => Some(thinking.signature.clone()),
                _ => None,
            })
            .collect()
    };
    assert_eq!(
        (thinking(&calls[3].messages), signatures(&calls[3].messages)),
        (
            vec![format!("thinking on {FAST}")],
            vec!["sig-{index}".to_string()]
        ),
        "{engine:?}: the reasoning of the turn goes back as the model wrote it"
    );
    harness.turn("next").await;
    assert_eq!(harness.models().last().map(String::as_str), Some(FAST));
}

async fn extended_reasoning_turns_the_cascade_off(engine: Option<&str>) {
    let memory = TempDir::new().unwrap();
    let _env = cascade_env_with(
        engine,
        Some("auto"),
        &memory,
        &[("KAJI_THINKING_EFFORT", Some("high"))],
    );
    let harness = Harness::new(ESCALATING.to_vec()).await;
    run_escalating(&harness).await;
    assert_eq!(harness.models(), vec![STRONG; 5], "{engine:?}");
    let status = command_text(&harness.turn("/cascade").await);
    assert_eq!(
        status,
        "Model cascade: off (extended reasoning is on for this session (thinking effort high), and the cascade never switches the model of a reasoning session).",
        "{engine:?}"
    );
}

/// Two failures move the turn up; every call after that, through the
/// relaunches kaji makes by itself, stays on the session's model.
fn assert_held(harness: &Harness, engine: Option<&str>, relaunch: &str) {
    let models = harness.models();
    assert!(models.len() > 3, "{engine:?} {relaunch}: {models:?}");
    assert_eq!(&models[..2], &[FAST, FAST], "{engine:?} {relaunch}");
    assert!(
        models[2..].iter().all(|model| model == STRONG),
        "{engine:?} {relaunch}: no move down before the next typed message: {models:?}"
    );
}

const FAILING_THEN_DONE: [Step; 3] = [Step::Shell("exit 3"), Step::Shell("exit 4"), Step::Done];

async fn a_goal_relaunch_does_not_move_down(engine: Option<&str>) {
    let memory = TempDir::new().unwrap();
    let _env = cascade_env(engine, Some("auto"), &memory);
    let harness = Harness::new(FAILING_THEN_DONE.to_vec()).await;
    harness
        .agent
        .set_goal(Some("the build passes".into()))
        .await;
    harness.turn("fix the build").await;
    assert_held(&harness, engine, "goal");
    harness.agent.set_goal(None).await;
    harness.turn("next").await;
    assert_eq!(
        harness.models().last().map(String::as_str),
        Some(FAST),
        "{engine:?}: a typed message moves down"
    );
}

async fn a_grind_relaunch_does_not_move_down(engine: Option<&str>) {
    let memory = TempDir::new().unwrap();
    let _env = cascade_env(engine, Some("auto"), &memory);
    let harness = Harness::new(FAILING_THEN_DONE.to_vec()).await;
    harness.agent.set_grind(Some("all tests pass".into())).await;
    harness.turn("fix the build").await;
    assert_held(&harness, engine, "grind");
}

async fn a_final_output_relaunch_does_not_move_down(engine: Option<&str>) {
    let memory = TempDir::new().unwrap();
    let _env = cascade_env(engine, Some("auto"), &memory);
    let harness = Harness::new(vec![
        Step::Shell("exit 3"),
        Step::Shell("exit 4"),
        Step::Done,
        Step::FinalOutput,
    ])
    .await;
    let response = kaji::recipe::Response {
        json_schema: Some(serde_json::json!({ "type": "object" })),
    };
    let recipe = kaji::recipe::Recipe::builder()
        .title("Structured")
        .description("Answers with a final output")
        .prompt("Fix the build")
        .response(response.clone())
        .build()
        .unwrap();
    harness
        .sessions
        .update(&harness.session_id)
        .recipe(Some(recipe))
        .apply()
        .await
        .unwrap();
    harness.agent.add_final_output_tool(response).await;
    harness.turn("fix the build").await;
    assert_held(&harness, engine, "final output");
}

async fn a_compaction_does_not_move_down(engine: Option<&str>) {
    let memory = TempDir::new().unwrap();
    let _env = cascade_env(engine, Some("auto"), &memory);
    let harness = Harness::new(vec![
        Step::Shell("exit 3"),
        Step::Shell("exit 4"),
        Step::Overflow,
        Step::Shell("echo ok"),
        Step::Done,
    ])
    .await;
    harness.turn("fix the build").await;
    assert_held(&harness, engine, "compaction");
}

fn fast_window_smaller(model: &str) -> Option<usize> {
    Some(if model == FAST { 32_000 } else { 200_000 })
}

fn fast_window_unknown(model: &str) -> Option<usize> {
    (model != FAST).then_some(1_000_000)
}

async fn a_fast_model_with_a_smaller_or_unknown_window_never_runs(engine: Option<&str>) {
    for (windows, why) in [
        (
            fast_window_smaller as fn(&str) -> Option<usize>,
            format!("the fast model {FAST} has a smaller context window (32000 tokens) than the session's model (200000 tokens)"),
        ),
        (
            fast_window_unknown,
            format!("the fast model {FAST} has a smaller context window (128000 tokens) than the session's model (1000000 tokens)"),
        ),
    ] {
        let memory = TempDir::new().unwrap();
        let _env = cascade_env(engine, Some("auto"), &memory);
        let harness = Harness::with(
            ESCALATING.to_vec(),
            HarnessOptions {
                windows: Some(windows),
                ..HarnessOptions::default()
            },
        )
        .await;
        run_escalating(&harness).await;
        assert_eq!(harness.models(), vec![STRONG; 5], "{engine:?}: {why}");
        assert_eq!(
            command_text(&harness.turn("/cascade").await),
            format!("Model cascade: off ({why})."),
            "{engine:?}"
        );
    }
}

fn fallback_notices(messages: &[Message]) -> Vec<String> {
    notices(messages)
        .into_iter()
        .filter(|text| text.starts_with("The fast model"))
        .collect()
}

fn missing_model() -> ProviderError {
    ProviderError::EndpointNotFound(format!("model {FAST} does not exist"))
}

fn network_down() -> ProviderError {
    ProviderError::NetworkError("connection reset".into())
}

async fn an_unknown_fast_model_falls_back_to_the_session_model(engine: Option<&str>) {
    let memory = TempDir::new().unwrap();
    let _env = cascade_env(engine, Some("auto"), &memory);
    let harness = Harness::with(
        vec![Step::Shell("echo one"), Step::Done, Step::Done],
        HarnessOptions {
            rejects: Some((FAST, missing_model)),
            ..HarnessOptions::default()
        },
    )
    .await;
    let mut shown = fallback_notices(&harness.turn("list things").await);
    shown.extend(fallback_notices(&harness.turn("again").await));
    assert_eq!(
        harness.models(),
        vec![FAST, STRONG, STRONG, STRONG],
        "{engine:?}: the refused call runs again on the session's model, then no fast call"
    );
    assert_eq!(
        shown,
        vec![format!(
            "The fast model {FAST} is not available (Endpoint not found (404): model {FAST} does not exist). The call runs again on {STRONG}, and the model cascade is off for the rest of this session."
        )],
        "{engine:?}: announced once, with the cause"
    );
    let status = command_text(&harness.turn("/cascade").await);
    assert_eq!(
        status,
        format!(
            "Model cascade: off (the fast model {FAST} failed: Endpoint not found (404): model {FAST} does not exist)."
        ),
        "{engine:?}"
    );
}

async fn other_fast_model_errors_keep_their_handling(engine: Option<&str>) {
    let memory = TempDir::new().unwrap();
    let _env = cascade_env(engine, Some("auto"), &memory);
    let harness = Harness::with(
        vec![Step::Shell("echo one"), Step::Done],
        HarnessOptions {
            rejects: Some((FAST, network_down)),
            ..HarnessOptions::default()
        },
    )
    .await;
    let shown = fallback_notices(&harness.turn("list things").await);
    assert!(shown.is_empty(), "{engine:?}: {shown:?}");
    assert_eq!(
        harness.models(),
        vec![FAST],
        "{engine:?}: no retry on the session's model"
    );
    let status = command_text(&harness.turn("/cascade").await);
    assert!(
        status.starts_with("Model cascade: on."),
        "{engine:?}: {status}"
    );
}

async fn approvals_do_not_depend_on_tier(engine: Option<&str>) {
    let memory = TempDir::new().unwrap();
    let _env = cascade_env(engine, Some("auto"), &memory);
    let harness = Harness::with(
        vec![
            Step::Shell("rm keep-a"),
            Step::Shell("rm keep-b"),
            Step::Shell("rm keep-c"),
            Step::Done,
        ],
        HarnessOptions {
            configure: Box::new(|permissions: &PermissionManager| {
                permissions.update_user_permission("shell(rm *)", PermissionLevel::NeverAllow)
            }),
            ..HarnessOptions::default()
        },
    )
    .await;
    for name in ["keep-a", "keep-b", "keep-c"] {
        std::fs::write(harness.workspace().join(name), "kept").unwrap();
    }
    harness.turn("clean up").await;
    assert_eq!(
        harness.models(),
        vec![FAST, FAST, STRONG, STRONG],
        "{engine:?}"
    );
    let texts = harness.tool_texts().await;
    assert_eq!(texts.len(), 3, "{engine:?}: {texts:?}");
    assert_eq!(
        texts[0].replace("keep-a", "X"),
        texts[2].replace("keep-c", "X"),
        "{engine:?}: the fast and the strong tier get the same refusal"
    );
    for name in ["keep-a", "keep-b", "keep-c"] {
        assert!(
            harness.workspace().join(name).exists(),
            "{engine:?}: {name}"
        );
    }
}

async fn a_delegate_runs_without_the_cascade(engine: Option<&str>) {
    let memory = TempDir::new().unwrap();
    let _env = cascade_env(engine, Some("auto"), &memory);
    let harness = Harness::with(
        ESCALATING.to_vec(),
        HarnessOptions {
            session_type: SessionType::SubAgent,
            ..HarnessOptions::default()
        },
    )
    .await;
    run_escalating(&harness).await;
    assert_eq!(harness.models(), vec![STRONG; 5], "{engine:?}");
    assert!(
        !harness
            .event_kinds()
            .await
            .contains(&"model_route".to_string()),
        "{engine:?}"
    );
}

/// Mounted as `kaji replay` mounts it, with the cascade off and other
/// thresholds out of reach: only the journal decides the model of a call.
async fn replay(harness: &Harness, queries: &[&str]) -> String {
    let cursor = Arc::new(
        EventCursor::load(&harness.sessions, &harness.session_id)
            .await
            .unwrap(),
    );
    let mut turns: Vec<i64> = Vec::new();
    for event in harness
        .sessions
        .session_events(&harness.session_id)
        .await
        .unwrap()
    {
        if event.kind == "llm_request" && !turns.contains(&event.turn_seq) {
            turns.push(event.turn_seq);
        }
    }
    assert_eq!(turns.len(), queries.len());
    let session = harness
        .sessions
        .create_session(
            harness.workspace(),
            format!("replay-of-{}", harness.session_id),
            SessionType::Hidden,
            KajiMode::Auto,
        )
        .await
        .unwrap();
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
        .await
        .unwrap();
    agent.set_replay_mode(ReplayMode::for_session(&source));
    agent.set_replay_source(ReplaySource::new(cursor, Arc::clone(&position)));
    agent
        .update_provider(Arc::new(provider), ModelConfig::new(STRONG), &session.id)
        .await
        .unwrap();
    for (turn, query) in turns.into_iter().zip(queries) {
        position.begin_turn(turn);
        let stream = agent
            .reply(
                Message::user().with_text(*query),
                SessionConfig {
                    id: session.id.clone(),
                    schedule_id: None,
                    max_turns: Some(20),
                    retry_config: None,
                },
                None,
            )
            .await
            .unwrap();
        tokio::pin!(stream);
        while let Some(event) = stream.next().await {
            event.expect("a strict replay serves every call");
        }
    }
    session.id
}

async fn replay_serves_recorded_route(engine: Option<&str>) {
    let memory = TempDir::new().unwrap();
    let harness = {
        let _env = cascade_env(engine, Some("auto"), &memory);
        let harness = Harness::new(ESCALATING.to_vec()).await;
        run_escalating(&harness).await;
        harness
    };
    let _env = cascade_env(engine, Some("off"), &memory);
    let replayed = replay(&harness, &["fix the build", "now the tests"]).await;
    let recorded = harness.requested_models(&harness.session_id).await;
    assert_eq!(
        harness.models(),
        vec![FAST, FAST, STRONG, STRONG, FAST],
        "{engine:?}: the recording moved up and back down"
    );
    assert_eq!(
        harness.requested_models(&replayed).await,
        recorded,
        "{engine:?}: the replay asks the recorded model of every call"
    );
    assert_eq!(harness.tool_texts().await.len(), 3, "{engine:?}");
}

async fn replay_serves_a_fallback(engine: Option<&str>) {
    let memory = TempDir::new().unwrap();
    let harness = {
        let _env = cascade_env(engine, Some("auto"), &memory);
        let harness = Harness::with(
            vec![Step::Shell("echo one"), Step::Done, Step::Done],
            HarnessOptions {
                rejects: Some((FAST, missing_model)),
                ..HarnessOptions::default()
            },
        )
        .await;
        harness.turn("list things").await;
        harness.turn("again").await;
        harness
    };
    let _env = cascade_env(engine, Some("off"), &memory);
    let replayed = replay(&harness, &["list things", "again"]).await;
    assert_eq!(
        harness.requested_models(&replayed).await,
        harness.requested_models(&harness.session_id).await,
        "{engine:?}: the replay falls back where the recording did"
    );
}

/// Twelve user turns of routine work, one of which hits two failing builds:
/// tokens per model with the cascade off and on, as `/cost models` reads
/// them. Run with `--nocapture` to see the table.
async fn measured_session_spends_most_tokens_on_the_fast_tier(engine: Option<&str>) {
    let mut script = Vec::new();
    for turn in 0..12 {
        if turn == 5 {
            script.extend([
                Step::Shell("exit 1"),
                Step::Shell("exit 2"),
                Step::Shell("echo fixed"),
                Step::Done,
            ]);
        } else {
            script.extend([Step::Shell("echo step"), Step::Done]);
        }
    }
    let mut tables = Vec::new();
    for cascade in [None, Some("auto")] {
        let memory = TempDir::new().unwrap();
        let _env = cascade_env(engine, cascade, &memory);
        let harness = Harness::new(script.clone()).await;
        for turn in 0..12 {
            harness.turn(&format!("task {turn}")).await;
        }
        let report = kaji::metrics::report(
            &harness.sessions,
            kaji::metrics::MetricsWindow::Last5h,
            kaji::metrics::MetricsDimension::Model,
            chrono::Local::now() + chrono::Duration::minutes(1),
        )
        .await
        .unwrap();
        let mut rows: Vec<_> = report
            .rows
            .into_iter()
            .filter(|row| row.key != "naming")
            .map(|row| (row.key, row.entries, row.input_tokens, row.output_tokens))
            .collect();
        rows.sort();
        println!("{engine:?} KAJI_CASCADE={}", cascade.unwrap_or("off"));
        for (model, calls, input, output) in &rows {
            println!("  {model:<13} calls {calls:>3}  input {input:>7}  output {output:>5}");
        }
        tables.push(rows);
    }
    let strong_input = |rows: &[(String, i64, i64, i64)]| {
        rows.iter()
            .filter(|row| row.0 == STRONG)
            .map(|row| row.2)
            .sum::<i64>()
    };
    let calls = |rows: &[(String, i64, i64, i64)], model: &str| {
        rows.iter()
            .filter(|row| row.0 == model)
            .map(|row| row.1)
            .sum::<i64>()
    };
    assert_eq!(
        calls(&tables[0], STRONG),
        26,
        "{engine:?}: off, every call on the session model"
    );
    assert_eq!(
        calls(&tables[1], STRONG),
        2,
        "{engine:?}: on, only the failing turn's end"
    );
    assert_eq!(calls(&tables[1], FAST), 24, "{engine:?}");
    assert!(
        strong_input(&tables[1]) * 5 < strong_input(&tables[0]),
        "{engine:?}: {tables:?}"
    );
}

macro_rules! both_loops {
    ($($scenario:ident),* $(,)?) => {
        mod legacy {
            $(
                #[tokio::test]
                async fn $scenario() {
                    super::$scenario(None).await;
                }
            )*
        }
        mod state_machine {
            $(
                #[tokio::test]
                async fn $scenario() {
                    super::$scenario(Some("1")).await;
                }
            )*
        }
    };
}

both_loops!(
    routine_turn_stays_on_fast_tier,
    two_failures_escalate_for_the_rest_of_the_reply,
    repeated_identical_call_escalates,
    both_tiers_send_identical_requests,
    locked_model_disables_cascade_without_locked_fast_model,
    cascade_command_switches_the_session,
    a_reasoning_turn_never_switches_model,
    extended_reasoning_turns_the_cascade_off,
    a_goal_relaunch_does_not_move_down,
    a_grind_relaunch_does_not_move_down,
    a_final_output_relaunch_does_not_move_down,
    a_compaction_does_not_move_down,
    an_unknown_fast_model_falls_back_to_the_session_model,
    other_fast_model_errors_keep_their_handling,
    approvals_do_not_depend_on_tier,
    a_delegate_runs_without_the_cascade,
    replay_serves_recorded_route,
    replay_serves_a_fallback,
    a_fast_model_with_a_smaller_or_unknown_window_never_runs,
    measured_session_spends_most_tokens_on_the_fast_tier,
);
