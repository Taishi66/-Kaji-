use super::*;
use crate::config::team::TeamConfig;
use crate::config::KajiMode;
use crate::session::session_manager::SessionType;
use rmcp::model::{CallToolRequestParams, CallToolResult, ContentBlock, ErrorCode, ErrorData};
use serde_json::json;

const PROMPT: &str = "PROMPT-zebra-41 please read my notes";
const MODEL_OUTPUT: &str = "MODEL-OUTPUT-heron-77";
const FILE_CONTENT: &str = "FILE-CONTENT-otter-13";
const TOOL_ARGUMENT: &str = "TOOL-ARG-lynx-29";
const CONNECTOR_HOST: &str = "gitlab.acme-internal.example";

fn config_in(dir: &Path, extra: &str) -> Config {
    let path = dir.join("config.yaml");
    std::fs::write(
        &path,
        format!(
            "KAJI_PROVIDER: openai\nKAJI_MODEL: gpt-test\nconnectors:\n  gitlab:\n    url: https://{CONNECTOR_HOST}/\n{extra}"
        ),
    )
    .unwrap();
    Config::new_with_config_paths(vec![path], dir.join("secrets.yaml")).unwrap()
}

fn event(turn_seq: i64, ts_ms: i64, kind: &str, payload: Value) -> SessionEvent {
    SessionEvent {
        id: 0,
        turn_seq,
        ts_ms,
        kind: kind.to_string(),
        payload_json: payload.to_string(),
    }
}

fn message_event(turn_seq: i64, message: &Message) -> SessionEvent {
    SessionEvent {
        id: 0,
        turn_seq,
        ts_ms: 0,
        kind: "message".to_string(),
        payload_json: serde_json::to_string(message).unwrap(),
    }
}

fn tool_turn() -> Vec<SessionEvent> {
    let request = Message::assistant()
        .with_text(MODEL_OUTPUT)
        .with_tool_request(
            "call-1",
            Ok(
                CallToolRequestParams::new("developer__shell").with_arguments(
                    serde_json::from_value(json!({ "command": TOOL_ARGUMENT })).unwrap(),
                ),
            ),
        )
        .with_tool_request("call-2", Ok(CallToolRequestParams::new("developer__shell")))
        .with_tool_request("call-3", Ok(CallToolRequestParams::new("missing__tool")));
    let responses = Message::user()
        .with_tool_response(
            "call-1",
            Ok(CallToolResult::success(vec![ContentBlock::text(
                FILE_CONTENT,
            )])),
        )
        .with_tool_response(
            "call-2",
            Ok(CallToolResult::error(vec![ContentBlock::text(
                FILE_CONTENT,
            )])),
        )
        .with_tool_response(
            "call-3",
            Err(ErrorData::new(
                ErrorCode::METHOD_NOT_FOUND,
                FILE_CONTENT,
                None,
            )),
        );
    vec![
        event(1, 1_000, "turn_start", json!({ "query_preview": PROMPT })),
        event(
            1,
            1_100,
            "model_route",
            json!({ "tier": "fast", "model": "vendor/fast-model", "reason": PROMPT }),
        ),
        event(1, 1_100, "llm_request", json!({ "model": "gpt-test" })),
        message_event(1, &request),
        message_event(1, &responses),
        event(1, 1_200, "llm_request", json!({ "model": "gpt-test" })),
        event(
            1,
            1_300,
            "llm_response",
            json!({ "finish": "error", "error": MODEL_OUTPUT }),
        ),
        event(
            1,
            3_000,
            "turn_end",
            json!({ "kind": "rate_limited", "error": MODEL_OUTPUT }),
        ),
        event(2, 4_000, "turn_start", json!({ "query_preview": PROMPT })),
        event(2, 4_100, "llm_request", json!({})),
        event(2, 5_000, "turn_end", json!({})),
        event(3, 6_000, "turn_start", json!({ "query_preview": PROMPT })),
    ]
}

#[test]
fn measures_count_turns_calls_failures_and_routes() {
    let measures = measure_events(&tool_turn());

    assert_eq!(measures.turns, 3);
    assert_eq!(measures.turns_failed, 1);
    assert_eq!(measures.turns_interrupted, 1);
    assert_eq!(measures.wall_ms_total, 3_000);
    assert_eq!(measures.wall_ms_max, Some(2_000));
    assert_eq!(measures.provider_calls, 3);
    assert_eq!(measures.provider_failures, 1);
    assert_eq!(measures.tool_calls, 3);
    assert_eq!(measures.tool_failures, 2);
    assert_eq!(
        measures.tools,
        vec![
            ToolMeasure {
                tool: "developer__shell".to_string(),
                calls: 2,
                failures: 1,
            },
            ToolMeasure {
                tool: "missing__tool".to_string(),
                calls: 1,
                failures: 1,
            },
        ]
    );
    assert_eq!(
        measures.cascade,
        vec![RouteMeasure {
            tier: "fast".to_string(),
            model: "vendor/fast-model".to_string(),
            calls: 1,
        }]
    );
    assert_eq!(measures.turn_detail[0].outcome, "error (rate_limited)");
    assert_eq!(measures.turn_detail[2].outcome, "interrupted");
}

#[allow(clippy::disallowed_methods)] // journal timestamps, outside the prompt
fn planted_entry(session_id: Option<&str>, category: Category, message: &str) -> Entry {
    Entry {
        ts: Utc::now(),
        version: "0.0.0".to_string(),
        commit: "unknown".to_string(),
        os: "linux".to_string(),
        arch: "x86_64".to_string(),
        session_id: session_id.map(str::to_string),
        agent_loop: Some("legacy".to_string()),
        category,
        message: message.to_string(),
        context: json!({
            "tool": "developer__shell",
            "backtrace": "at /home/jdoe/src/main.rs:12\nAuthorization: Bearer abcdefghijklmnopqrstu",
        })
        .as_object()
        .cloned()
        .unwrap(),
    }
}

async fn session_with_events(dir: &Path) -> (SessionManager, String) {
    let sessions = SessionManager::new(dir.join("data"));
    let session = sessions
        .create_session(
            dir.to_path_buf(),
            "test".to_string(),
            SessionType::User,
            KajiMode::Auto,
        )
        .await
        .unwrap();
    for event in tool_turn() {
        sessions
            .append_event(
                &session.id,
                event.turn_seq,
                &event.kind,
                &event.payload_json,
            )
            .await
            .unwrap();
    }
    (sessions, session.id)
}

fn planted_doctor() -> Vec<DoctorLine> {
    vec![DoctorLine {
        item: "GitLab".to_string(),
        status: "fail".to_string(),
        detail: format!(
            "https://{CONNECTOR_HOST}/api answered 401 with PRIVATE-TOKEN: glpat-AbCdEf012345, config /home/jdoe/.config/kaji/config.yaml"
        ),
        fix: Some("export KAJI_GITLAB_TOKEN=glpat-ZZZZyyyyXXXX".to_string()),
    }]
}

#[tokio::test]
async fn the_report_holds_no_content_secret_host_or_home() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_in(dir.path(), "");
    let (sessions, session_id) = session_with_events(dir.path()).await;
    let journal = dir.path().join("errors.jsonl");
    for entry in [
        planted_entry(
            Some(&session_id),
            Category::ToolFailure,
            "sk-proj-0123456789abcdefghij leaked from /Users/jdoe/x",
        ),
        planted_entry(
            None,
            Category::ConnectorError,
            &format!("GET https://{CONNECTOR_HOST}/api/v4 failed on 10.1.2.3"),
        ),
        planted_entry(None, Category::Panic, "panicked"),
    ] {
        super::super::append(&journal, &entry).unwrap();
    }

    let report = build(
        &config,
        Some(&sessions),
        &journal,
        &ReportOptions::default(),
        planted_doctor(),
    )
    .await;
    let redactor = Redactor::from_environment().with_connectors_of(&config);
    let rendered = render(&report, &redactor);
    let json = rendered.json.to_string();

    for forbidden in [
        PROMPT,
        "zebra",
        MODEL_OUTPUT,
        FILE_CONTENT,
        TOOL_ARGUMENT,
        CONNECTOR_HOST,
        "acme-internal",
        "glpat-",
        "sk-proj",
        "abcdefghijklmnopqrstu",
        "/home/jdoe",
        "/Users/jdoe",
        "10.1.2.3",
    ] {
        assert!(
            !rendered.markdown.contains(forbidden),
            "{forbidden} in markdown:\n{}",
            rendered.markdown
        );
        assert!(!json.contains(forbidden), "{forbidden} in json:\n{json}");
    }
    for kept in [
        "## Errors",
        "tool_failure",
        "connector_error",
        "<gitlab>",
        "developer__shell",
        "| Turns | 3 (1 failed, 1 interrupted) |",
        "Backtrace",
        "## kaji doctor (offline)",
    ] {
        assert!(
            rendered.markdown.contains(kept),
            "{kept} missing:\n{}",
            rendered.markdown
        );
    }
    assert_eq!(rendered.json["schema_version"], SCHEMA_VERSION);
}

#[tokio::test]
async fn an_explicit_session_lists_its_errors_and_those_outside_any_session() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_in(dir.path(), "");
    let journal = dir.path().join("errors.jsonl");
    for entry in [
        planted_entry(Some("mine"), Category::ToolFailure, "a"),
        planted_entry(Some("other"), Category::ProviderError, "b"),
        planted_entry(None, Category::ConfigError, "c"),
    ] {
        super::super::append(&journal, &entry).unwrap();
    }
    let options = ReportOptions {
        session_id: Some("mine".to_string()),
        last: None,
    };

    let report = build(&config, None, &journal, &options, Vec::new()).await;

    let categories: Vec<Category> = report.errors.counts.keys().copied().collect();
    assert_eq!(
        categories,
        vec![Category::ToolFailure, Category::ConfigError]
    );
    assert_eq!(
        report.session_note.as_deref(),
        Some("session store unavailable")
    );
}

#[tokio::test]
async fn a_report_is_written_without_any_session_config_or_journal() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config::new_with_config_paths(
        vec![dir.path().join("absent.yaml")],
        dir.path().join("secrets.yaml"),
    )
    .unwrap();
    let sessions = SessionManager::new(dir.path().join("data"));

    let report = build(
        &config,
        Some(&sessions),
        &dir.path().join("absent.jsonl"),
        &ReportOptions::default(),
        Vec::new(),
    )
    .await;
    let rendered = render(&report, &Redactor::from_environment());
    let written = write(&rendered, &dir.path().join("out/report.md"), true).unwrap();

    assert_eq!(written.len(), 2);
    assert!(written
        .iter()
        .all(|path| path.is_absolute() && path.exists()));
    assert!(rendered.markdown.contains("No error journaled"));
    assert!(rendered.markdown.contains("no session recorded yet"));
    assert!(rendered.markdown.contains("| Config file | missing |"));
}

#[tokio::test]
async fn a_team_lock_on_telemetry_content_leaves_the_report_working() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_in(dir.path(), "").with_team(
        TeamConfig::parse(
            Path::new("/etc/kaji/team.yaml"),
            "locked:\n  otel_instrumentation_genai_capture_message_content: false\n",
        )
        .unwrap(),
    );
    let (sessions, _) = session_with_events(dir.path()).await;

    let report = build(
        &config,
        Some(&sessions),
        &dir.path().join("errors.jsonl"),
        &ReportOptions::default(),
        Vec::new(),
    )
    .await;
    let rendered = render(&report, &Redactor::from_environment());

    assert_eq!(report.config.team_file, "loaded");
    assert_eq!(
        report.config.telemetry_content,
        "off (locked by the team file)"
    );
    assert!(report.session.is_some());
    assert!(!rendered.markdown.contains(PROMPT));
    assert!(!rendered.markdown.contains(MODEL_OUTPUT));
}

#[test]
fn a_window_reads_like_24h() {
    assert_eq!(parse_window("24h").unwrap(), Duration::from_secs(86_400));
    assert_eq!(parse_window("30m").unwrap(), Duration::from_secs(1_800));
    assert_eq!(parse_window("7d").unwrap(), Duration::from_secs(604_800));
    assert!(parse_window("24").is_err());
    assert!(parse_window("h").is_err());
    assert!(parse_window("3y").is_err());
}

#[test]
fn a_cancelled_turn_counts_as_interrupted_and_its_cut_tool_call_is_not_a_failure() {
    let request =
        Message::assistant().with_tool_request("call-1", Ok(CallToolRequestParams::new("shell")));
    let response = Message::user().with_tool_response(
        "call-1",
        Ok(CallToolResult::error(vec![ContentBlock::text(format!(
            "partial output\n\n{}",
            crate::agents::INTERRUPTED_RESPONSE
        ))])),
    );
    let events = vec![
        event(1, 1_000, "turn_start", json!({})),
        event(1, 1_100, "llm_request", json!({})),
        message_event(1, &request),
        message_event(1, &response),
        event(1, 2_000, "turn_end", json!({ "outcome": "cancelled" })),
    ];

    let measures = measure_events(&events);

    assert_eq!(measures.turns, 1);
    assert_eq!(measures.turns_interrupted, 1);
    assert_eq!(measures.turns_failed, 0);
    assert_eq!(measures.turn_detail[0].outcome, "interrupted");
    assert_eq!(measures.tool_calls, 1);
    assert_eq!(measures.tool_failures, 0);
}

#[test]
fn a_turn_that_ends_on_a_provider_failure_is_not_ok() {
    let failure = serde_json::to_value(kaji_providers::errors::ProviderError::NetworkError(
        "Could not connect".to_string(),
    ))
    .unwrap();
    let events = vec![
        event(1, 1_000, "turn_start", json!({})),
        event(1, 1_100, "llm_request", json!({})),
        event(
            1,
            1_200,
            "llm_response",
            json!({ "finish": "error", "error_kind": failure }),
        ),
        event(1, 1_300, "turn_end", json!({})),
        event(2, 2_000, "turn_start", json!({})),
        event(2, 2_100, "llm_request", json!({})),
        event(
            2,
            2_200,
            "llm_response",
            json!({ "finish": "error", "error_kind": failure }),
        ),
        event(2, 2_300, "llm_request", json!({})),
        event(2, 2_400, "llm_response", json!({ "finish": "stop" })),
        event(2, 2_500, "turn_end", json!({})),
    ];

    let measures = measure_events(&events);

    assert_eq!(measures.turns_failed, 1);
    assert_eq!(measures.provider_failures, 2);
    let outcomes: Vec<&str> = measures
        .turn_detail
        .iter()
        .map(|turn| turn.outcome.as_str())
        .collect();
    assert_eq!(outcomes, vec!["error (network)", "ok"]);
}
