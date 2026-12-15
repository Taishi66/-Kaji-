//! OTLP export carries no conversation content unless
//! `OTEL_INSTRUMENTATION_GENAI_CAPTURE_MESSAGE_CONTENT=true`: a turn whose
//! prompt, tool argument, tool result and reply each hold a sentinel must leave
//! no sentinel in any exported span attribute, span event or log record, in
//! both agent loops. With the switch on, the sentinels reach the `gen_ai.*`
//! content fields, and the tool span carries the same attributes in both loops.
//! The same holds for a background `shell` start and the `process` calls that
//! read and stop it: the command line and the output stay out by default.
//! Likewise the text written by `process input` and the output `process wait`
//! returns.

#![cfg(feature = "otel")]

kaji_test_support::isolated_home!();

use async_trait::async_trait;
use futures::StreamExt;
use kaji::agents::{Agent, AgentConfig, ExtensionConfig, KajiPlatform, SessionConfig};
use kaji::config::permission::PermissionManager;
use kaji::config::KajiMode;
use kaji::conversation::message::{Message, MessageContent};
use kaji::otel::content_gate::ContentGatedSpanExporter;
use kaji::otel::otlp::{logs_layer, traces_layer};
use kaji::providers::base::{stream_from_single_message, MessageStream, Provider};
use kaji::session::session_manager::SessionType;
use kaji::session::SessionManager;
use kaji_providers::conversation::token_usage::{ProviderUsage, Usage};
use kaji_providers::errors::ProviderError;
use kaji_providers::model::ModelConfig;
use kaji_test_support::{McpFixture, FAKE_CODE};
use opentelemetry::trace::Status;
use opentelemetry_sdk::logs::{InMemoryLogExporter, SdkLoggerProvider};
use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider, SpanData};
use rmcp::model::{CallToolRequestParams, JsonObject, Tool};
use rmcp::object;
use std::sync::Arc;
use std::time::Duration;
use tracing_subscriber::layer::SubscriberExt;

const PROMPT_SENTINEL: &str = "prompt-sentinel-5d1e";
const ARGUMENT_SENTINEL: &str = "argument-sentinel-8c47";
const RESULT_SENTINEL: &str = FAKE_CODE;
const REPLY_SENTINEL: &str = "reply-sentinel-b09f";
const SENTINELS: [&str; 4] = [
    PROMPT_SENTINEL,
    ARGUMENT_SENTINEL,
    RESULT_SENTINEL,
    REPLY_SENTINEL,
];
const TOOL: &str = "mcp-fixture__get_code";
const CAPTURE_ENV: &str = "OTEL_INSTRUMENTATION_GENAI_CAPTURE_MESSAGE_CONTENT";
const LOOPS: [Option<&str>; 2] = [None, Some("1")];

const BACKGROUND_COMMAND_SENTINEL: &str = "background-command-sentinel-3f9a";
/// Printed by the background process; the command line only holds the
/// arithmetic that produces them, so each can only reach the export as output.
const BACKGROUND_START_SENTINEL: &str = "bgstart-41234";
const BACKGROUND_READ_SENTINEL: &str = "bgread-54321";
const BACKGROUND_SENTINELS: [&str; 5] = [
    PROMPT_SENTINEL,
    BACKGROUND_COMMAND_SENTINEL,
    BACKGROUND_START_SENTINEL,
    BACKGROUND_READ_SENTINEL,
    REPLY_SENTINEL,
];

const INPUT_COMMAND_SENTINEL: &str = "input-command-sentinel-6b02";
const INPUT_TEXT_SENTINEL: &str = "input-text-sentinel-c75e";
/// Printed after the input arrives; only `process wait` can return it.
const WAIT_OUTPUT_SENTINEL: &str = "waitout-61111";
const INPUT_SENTINELS: [&str; 5] = [
    PROMPT_SENTINEL,
    INPUT_COMMAND_SENTINEL,
    INPUT_TEXT_SENTINEL,
    WAIT_OUTPUT_SENTINEL,
    REPLY_SENTINEL,
];

#[derive(Clone, Copy)]
enum Scenario {
    McpTool,
    BackgroundProcess,
    BackgroundInput,
    /// `BackgroundInput` on a pseudo-terminal (`tty: true`).
    TerminalInput,
}

impl Scenario {
    fn steps(self) -> Vec<(&'static str, JsonObject, Duration)> {
        match self {
            Scenario::McpTool => {
                vec![(TOOL, object!({ "note": ARGUMENT_SENTINEL }), Duration::ZERO)]
            }
            Scenario::BackgroundProcess => vec![
                (
                    "shell",
                    object!({
                        "command": format!(
                            ": {BACKGROUND_COMMAND_SENTINEL}; echo bgstart-$((40000+1234)); \
                             echo ready; sleep 0.2; echo bgread-$((50000+4321)); sleep 30"
                        ),
                        "background": true,
                        "wait_for": "^ready$",
                    }),
                    Duration::ZERO,
                ),
                (
                    "process",
                    object!({ "action": "read", "id": "p1" }),
                    Duration::from_millis(600),
                ),
                (
                    "process",
                    object!({ "action": "stop", "id": "p1" }),
                    Duration::ZERO,
                ),
            ],
            Scenario::BackgroundInput | Scenario::TerminalInput => vec![
                (
                    "shell",
                    object!({
                        "command": format!(
                            ": {INPUT_COMMAND_SENTINEL}; echo ready; read -r line; sleep 1; \
                             echo waitout-$((60000+1111)); sleep 30"
                        ),
                        "background": true,
                        "stdin": matches!(self, Scenario::BackgroundInput),
                        "tty": matches!(self, Scenario::TerminalInput),
                        "wait_for": "^ready$",
                    }),
                    Duration::ZERO,
                ),
                (
                    "process",
                    object!({ "action": "input", "id": "p1", "text": format!("{INPUT_TEXT_SENTINEL}\n") }),
                    Duration::ZERO,
                ),
                (
                    "process",
                    object!({ "action": "wait", "id": "p1", "until": "^waitout-", "timeout_secs": 10 }),
                    Duration::ZERO,
                ),
                (
                    "process",
                    object!({ "action": "stop", "id": "p1" }),
                    Duration::ZERO,
                ),
            ],
        }
    }
}

/// Plays the scenario's tool calls one per inference, then replies.
struct ScriptedProvider(Scenario);

#[async_trait]
impl Provider for ScriptedProvider {
    fn get_name(&self) -> &str {
        "scripted"
    }

    async fn stream(
        &self,
        _model_config: &ModelConfig,
        _system: &str,
        messages: &[Message],
        _tools: &[Tool],
    ) -> Result<MessageStream, ProviderError> {
        let answered = messages
            .iter()
            .flat_map(|message| message.content.iter())
            .filter(|content| matches!(content, MessageContent::ToolResponse(_)))
            .count();
        let message = match self.0.steps().into_iter().nth(answered) {
            Some((tool, arguments, delay)) => {
                tokio::time::sleep(delay).await;
                Message::assistant().with_tool_request(
                    format!("call-{answered}"),
                    Ok(CallToolRequestParams::new(tool).with_arguments(arguments)),
                )
            }
            None => Message::assistant().with_text(format!("Done: {REPLY_SENTINEL}")),
        };
        let usage = ProviderUsage::new(
            "mock-model".to_string(),
            Usage::new(Some(10), Some(5), None),
        );
        Ok(stream_from_single_message(message, usage))
    }
}

struct Exported {
    spans: Vec<SpanData>,
    /// Every string an OTLP backend would receive from the log records.
    log_texts: Vec<String>,
    log_records: usize,
    /// What `/ps` shows of the session's background processes, read through
    /// the developer's view while the export is recording.
    ps_view: Vec<String>,
}

impl Exported {
    /// Every string an OTLP backend would receive from the spans, labelled
    /// with where it sits.
    fn span_texts(&self) -> Vec<(String, String)> {
        let mut texts = Vec::new();
        for span in &self.spans {
            texts.push((format!("{} name", span.name), span.name.to_string()));
            for attribute in &span.attributes {
                texts.push((
                    format!("{} attribute {}", span.name, attribute.key),
                    attribute.value.to_string(),
                ));
            }
            for event in span.events.iter() {
                texts.push((format!("{} event", span.name), event.name.to_string()));
                for attribute in &event.attributes {
                    texts.push((
                        format!("{} event attribute {}", span.name, attribute.key),
                        attribute.value.to_string(),
                    ));
                }
            }
            if let Status::Error { description } = &span.status {
                texts.push((format!("{} status", span.name), description.to_string()));
            }
        }
        texts
    }

    fn tool_spans(&self) -> Vec<&SpanData> {
        self.spans
            .iter()
            .filter(|span| span.name == "execute_tool")
            .collect()
    }

    fn tool_span(&self) -> &SpanData {
        let tool_spans: Vec<_> = self
            .spans
            .iter()
            .filter(|span| span.name == "execute_tool")
            .collect();
        assert_eq!(tool_spans.len(), 1, "one execute_tool span per tool call");
        tool_spans[0]
    }
}

fn attribute(span: &SpanData, key: &str) -> Option<String> {
    span.attributes
        .iter()
        .find(|attribute| attribute.key.as_str() == key)
        .map(|attribute| attribute.value.to_string())
}

async fn export_one_turn(state_machine: Option<&str>, capture: Option<&str>) -> Exported {
    export_turn(state_machine, capture, Scenario::McpTool).await
}

async fn export_turn(
    state_machine: Option<&str>,
    capture: Option<&str>,
    scenario: Scenario,
) -> Exported {
    export_turn_with_team(state_machine, capture, scenario, None).await
}

/// The turn as kaji runs it when `team_file` is the team file: the entry
/// point applies the telemetry settings before the agent starts.
async fn export_turn_with_team(
    state_machine: Option<&str>,
    capture: Option<&str>,
    scenario: Scenario,
    team_file: Option<&str>,
) -> Exported {
    let tmp = tempfile::tempdir().unwrap();
    let memory_dir = tmp.path().join("memory");
    std::fs::create_dir_all(&memory_dir).unwrap();
    let _env = env_lock::lock_env([
        ("KAJI_PATH_ROOT", Some(tmp.path().to_str().unwrap())),
        ("KAJI_MEMORY_DIR", Some(memory_dir.to_str().unwrap())),
        ("KAJI_STATE_MACHINE", state_machine),
        (CAPTURE_ENV, capture),
        ("RUST_LOG", None),
        ("OTEL_LOG_LEVEL", None),
        ("KAJI_SHELL_SANDBOX", None),
        ("KAJI_MAX_BACKGROUND_PROCESSES", None),
    ]);
    if let Some(team_file) = team_file {
        let team = kaji::config::team::TeamConfig::parse(&tmp.path().join("team.yaml"), team_file)
            .unwrap();
        let config = kaji::config::Config::new_with_file_secrets(
            tmp.path().join("config.yaml"),
            tmp.path().join("secrets.yaml"),
        )
        .unwrap()
        .with_team(team);
        kaji::telemetry_policy::apply_config(&config);
    }

    let span_exporter = InMemorySpanExporter::default();
    let tracer_provider = SdkTracerProvider::builder()
        .with_simple_exporter(ContentGatedSpanExporter::new(span_exporter.clone()))
        .build();
    let log_exporter = InMemoryLogExporter::default();
    let logger_provider = SdkLoggerProvider::builder()
        .with_simple_exporter(log_exporter.clone())
        .build();
    let subscriber = tracing_subscriber::registry().with(vec![
        traces_layer(&tracer_provider),
        logs_layer(&logger_provider),
    ]);
    let subscriber_guard = tracing::subscriber::set_default(subscriber);

    let mcp = McpFixture::new().await;
    let working_dir = tmp.path().join("workspace");
    std::fs::create_dir_all(&working_dir).unwrap();
    let data_dir = tmp.path().join("agent");
    let session_manager = Arc::new(SessionManager::new(data_dir.clone()));
    let mut config = AgentConfig::new(
        session_manager.clone(),
        Arc::new(PermissionManager::new(data_dir)),
        None,
        KajiMode::Auto,
        true,
        KajiPlatform::KajiCli,
    );
    config.use_login_shell_path = Some(false);
    let agent = Agent::with_config(config);
    let session = session_manager
        .create_session(
            working_dir,
            "otel-content".to_string(),
            SessionType::Hidden,
            KajiMode::Auto,
        )
        .await
        .unwrap();
    agent
        .update_provider(
            Arc::new(ScriptedProvider(scenario)),
            ModelConfig::new("mock-model"),
            &session.id,
        )
        .await
        .unwrap();
    let extension = match scenario {
        Scenario::McpTool => {
            ExtensionConfig::streamable_http("mcp-fixture", &mcp.url, "MCP fixture", 30_u64)
        }
        Scenario::BackgroundProcess | Scenario::BackgroundInput | Scenario::TerminalInput => {
            ExtensionConfig::Platform {
                name: "developer".into(),
                description: String::new(),
                display_name: None,
                bundled: None,
                available_tools: Vec::new(),
            }
        }
    };
    agent.add_extension(extension, &session.id).await.unwrap();

    let stream = agent
        .reply(
            Message::user().with_text(format!("Fetch the code. {PROMPT_SENTINEL}")),
            SessionConfig {
                id: session.id.clone(),
                schedule_id: None,
                max_turns: Some(6),
                retry_config: None,
            },
            None,
        )
        .await
        .unwrap();
    let events: Vec<_> = stream.collect().await;
    assert!(events.iter().all(Result::is_ok), "turn failed: {events:?}");
    tracing::warn!(target: "kaji::otel_content_test", "free text {}", PROMPT_SENTINEL);

    let mut ps_view = Vec::new();
    for process in agent.process_snapshot(&session.id).await {
        ps_view.push(process.command.clone());
        ps_view.extend(process.last_line.clone());
        if let Some(output) = agent
            .process_output(&session.id, &process.id, 0, 2000)
            .await
        {
            ps_view.extend(output.lines);
        }
    }

    drop(agent);
    drop(subscriber_guard);
    tracer_provider.force_flush().unwrap();
    logger_provider.force_flush().unwrap();

    let logs = log_exporter.get_emitted_logs().unwrap();
    let log_texts = logs
        .iter()
        .flat_map(|log| {
            let record = &log.record;
            let mut texts = vec![
                format!("{:?}", record.body()),
                format!("{:?}", record.event_name()),
            ];
            texts.extend(
                record
                    .attributes_iter()
                    .map(|(key, value)| format!("{key} = {value:?}")),
            );
            texts
        })
        .collect();
    Exported {
        spans: span_exporter.get_finished_spans().unwrap(),
        log_texts,
        log_records: logs.len(),
        ps_view,
    }
}

#[tokio::test]
async fn no_content_reaches_otlp_export_by_default() {
    for state_machine in LOOPS {
        let exported = export_one_turn(state_machine, None).await;
        assert!(
            exported.spans.len() > 2,
            "{state_machine:?}: the turn exported {} spans",
            exported.spans.len()
        );
        assert!(
            exported.log_records > 0,
            "{state_machine:?}: the WARN record must still be exported, reduced"
        );

        for sentinel in SENTINELS {
            let leaks: Vec<_> = exported
                .span_texts()
                .into_iter()
                .filter(|(_, text)| text.contains(sentinel))
                .map(|(location, _)| location)
                .collect();
            assert!(
                leaks.is_empty(),
                "{state_machine:?}: {sentinel} exported in {leaks:?}"
            );
            let log_leaks: Vec<_> = exported
                .log_texts
                .iter()
                .filter(|text| text.contains(sentinel))
                .collect();
            assert!(
                log_leaks.is_empty(),
                "{state_machine:?}: {sentinel} exported in logs {log_leaks:?}"
            );
        }

        let tool_span = exported.tool_span();
        assert_eq!(
            attribute(tool_span, "gen_ai.tool.name").as_deref(),
            Some(TOOL),
            "{state_machine:?}"
        );
        assert_eq!(
            attribute(tool_span, "gen_ai.operation.name").as_deref(),
            Some("execute_tool"),
            "{state_machine:?}"
        );
        assert!(
            attribute(tool_span, "gen_ai.tool.call.id").is_some(),
            "{state_machine:?}"
        );
        assert_eq!(
            attribute(tool_span, "error.type"),
            None,
            "{state_machine:?}"
        );
    }
}

#[tokio::test]
async fn content_switch_exports_content_in_gen_ai_fields() {
    for state_machine in LOOPS {
        let exported = export_one_turn(state_machine, Some("true")).await;

        for sentinel in SENTINELS {
            assert!(
                exported
                    .span_texts()
                    .iter()
                    .any(|(location, text)| location.contains(" attribute gen_ai.")
                        && text.contains(sentinel)),
                "{state_machine:?}: {sentinel} missing from gen_ai content fields"
            );
        }
        assert!(
            exported
                .log_texts
                .iter()
                .any(|text| text.contains(PROMPT_SENTINEL)),
            "{state_machine:?}: log bodies are exported with the switch on"
        );

        let tool_span = exported.tool_span();
        assert!(
            attribute(tool_span, "gen_ai.tool.call.arguments")
                .is_some_and(|arguments| arguments.contains(ARGUMENT_SENTINEL)),
            "{state_machine:?}"
        );
        assert!(
            attribute(tool_span, "gen_ai.tool.call.result")
                .is_some_and(|result| result.contains(RESULT_SENTINEL)),
            "{state_machine:?}"
        );
    }
}

#[tokio::test]
async fn a_team_file_locking_the_switch_off_wins_over_the_variable() {
    let team_file = "locked:\n  otel_instrumentation_genai_capture_message_content: false\n";
    for state_machine in LOOPS {
        let exported = export_turn_with_team(
            state_machine,
            Some("true"),
            Scenario::McpTool,
            Some(team_file),
        )
        .await;
        assert!(
            exported.spans.len() > 2,
            "{state_machine:?}: the turn exported {} spans",
            exported.spans.len()
        );
        for sentinel in SENTINELS {
            assert!(
                leaks(&exported, sentinel).is_empty(),
                "{state_machine:?}: {sentinel} exported in {:?}",
                leaks(&exported, sentinel)
            );
        }
    }
}

fn leaks(exported: &Exported, sentinel: &str) -> Vec<String> {
    exported
        .span_texts()
        .into_iter()
        .filter(|(_, text)| text.contains(sentinel))
        .map(|(location, _)| location)
        .chain(
            exported
                .log_texts
                .iter()
                .filter(|text| text.contains(sentinel))
                .map(|text| format!("log {text}")),
        )
        .collect()
}

fn tool_names(exported: &Exported) -> Vec<Option<String>> {
    exported
        .tool_spans()
        .into_iter()
        .map(|span| attribute(span, "gen_ai.tool.name"))
        .collect()
}

#[cfg(unix)]
#[tokio::test]
async fn background_process_command_and_output_stay_out_of_otlp_export_by_default() {
    for state_machine in LOOPS {
        let exported = export_turn(state_machine, None, Scenario::BackgroundProcess).await;
        assert_eq!(
            tool_names(&exported),
            [Some("shell"), Some("process"), Some("process")].map(|name| name.map(String::from)),
            "{state_machine:?}"
        );
        for sentinel in BACKGROUND_SENTINELS {
            let leaks = leaks(&exported, sentinel);
            assert!(
                leaks.is_empty(),
                "{state_machine:?}: {sentinel} exported in {leaks:?}"
            );
        }
    }
}

/// Proves the scenario above is not vacuous: with the switch on, the command
/// line and both outputs do reach the tool spans.
#[cfg(unix)]
#[tokio::test]
async fn content_switch_exports_background_command_and_output() {
    for state_machine in LOOPS {
        let exported = export_turn(state_machine, Some("true"), Scenario::BackgroundProcess).await;
        let tool_spans = exported.tool_spans();
        let field = |key: &str| -> Vec<String> {
            tool_spans
                .iter()
                .filter_map(|span| attribute(span, key))
                .collect()
        };
        assert!(
            field("gen_ai.tool.call.arguments")
                .iter()
                .any(|arguments| arguments.contains(BACKGROUND_COMMAND_SENTINEL)),
            "{state_machine:?}"
        );
        let results = field("gen_ai.tool.call.result");
        for sentinel in [BACKGROUND_START_SENTINEL, BACKGROUND_READ_SENTINEL] {
            assert!(
                results.iter().any(|result| result.contains(sentinel)),
                "{state_machine:?}: {sentinel} missing from {results:?}"
            );
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn process_input_and_wait_stay_out_of_otlp_export_by_default() {
    for state_machine in LOOPS {
        let exported = export_turn(state_machine, None, Scenario::BackgroundInput).await;
        assert_eq!(
            tool_names(&exported),
            [
                Some("shell"),
                Some("process"),
                Some("process"),
                Some("process")
            ]
            .map(|name| name.map(String::from)),
            "{state_machine:?}"
        );
        for sentinel in INPUT_SENTINELS {
            let leaks = leaks(&exported, sentinel);
            assert!(
                leaks.is_empty(),
                "{state_machine:?}: {sentinel} exported in {leaks:?}"
            );
        }
    }
}

/// On a pseudo-terminal too, the command, the text typed through `process
/// input`, the output and what `/ps` shows of them stay out of the export.
/// The `/ps` view and, with the switch on, the tool spans hold them, so the
/// check is not vacuous.
#[cfg(unix)]
#[tokio::test]
async fn terminal_input_output_and_the_ps_view_stay_out_of_otlp_export_by_default() {
    for state_machine in LOOPS {
        let exported = export_turn(state_machine, None, Scenario::TerminalInput).await;
        assert_eq!(
            tool_names(&exported),
            [
                Some("shell"),
                Some("process"),
                Some("process"),
                Some("process")
            ]
            .map(|name| name.map(String::from)),
            "{state_machine:?}"
        );
        for sentinel in [INPUT_COMMAND_SENTINEL, WAIT_OUTPUT_SENTINEL] {
            assert!(
                exported.ps_view.iter().any(|line| line.contains(sentinel)),
                "{state_machine:?}: {sentinel} missing from the /ps view {:?}",
                exported.ps_view
            );
        }
        for sentinel in INPUT_SENTINELS {
            let leaks = leaks(&exported, sentinel);
            assert!(
                leaks.is_empty(),
                "{state_machine:?}: {sentinel} exported in {leaks:?}"
            );
        }

        let exported = export_turn(state_machine, Some("true"), Scenario::TerminalInput).await;
        let arguments: Vec<String> = exported
            .tool_spans()
            .iter()
            .filter_map(|span| attribute(span, "gen_ai.tool.call.arguments"))
            .collect();
        assert!(
            arguments
                .iter()
                .any(|argument| argument.contains(INPUT_TEXT_SENTINEL)),
            "{state_machine:?}: {arguments:?}"
        );
    }
}

/// Proves the scenario above is not vacuous: with the switch on, the input
/// text and the output the wait returned do reach the tool spans.
#[cfg(unix)]
#[tokio::test]
async fn content_switch_exports_process_input_and_wait_output() {
    for state_machine in LOOPS {
        let exported = export_turn(state_machine, Some("true"), Scenario::BackgroundInput).await;
        let tool_spans = exported.tool_spans();
        let field = |key: &str| -> Vec<String> {
            tool_spans
                .iter()
                .filter_map(|span| attribute(span, key))
                .collect()
        };
        let arguments = field("gen_ai.tool.call.arguments");
        for sentinel in [INPUT_COMMAND_SENTINEL, INPUT_TEXT_SENTINEL] {
            assert!(
                arguments.iter().any(|argument| argument.contains(sentinel)),
                "{state_machine:?}: {sentinel} missing from {arguments:?}"
            );
        }
        let results = field("gen_ai.tool.call.result");
        assert!(
            results
                .iter()
                .any(|result| result.contains(WAIT_OUTPUT_SENTINEL) && result.contains("matched")),
            "{state_machine:?}: {WAIT_OUTPUT_SENTINEL} missing from {results:?}"
        );
    }
}
