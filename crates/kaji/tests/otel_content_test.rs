//! OTLP export carries no conversation content unless
//! `OTEL_INSTRUMENTATION_GENAI_CAPTURE_MESSAGE_CONTENT=true`: a turn whose
//! prompt, tool argument, tool result and reply each hold a sentinel must leave
//! no sentinel in any exported span attribute, span event or log record, in
//! both agent loops. With the switch on, the sentinels reach the `gen_ai.*`
//! content fields, and the tool span carries the same attributes in both loops.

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
use rmcp::model::{CallToolRequestParams, Tool};
use rmcp::object;
use std::sync::Arc;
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

struct ScriptedProvider;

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
        let tool_answered = messages.iter().any(|message| {
            message
                .content
                .iter()
                .any(|content| matches!(content, MessageContent::ToolResponse(_)))
        });
        let message = if tool_answered {
            Message::assistant().with_text(format!("Done: {REPLY_SENTINEL}"))
        } else {
            Message::assistant().with_tool_request(
                "call-1",
                Ok(CallToolRequestParams::new(TOOL)
                    .with_arguments(object!({ "note": ARGUMENT_SENTINEL }))),
            )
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
    ]);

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
    let agent = Agent::with_config(AgentConfig::new(
        session_manager.clone(),
        Arc::new(PermissionManager::new(data_dir)),
        None,
        KajiMode::Auto,
        true,
        KajiPlatform::KajiCli,
    ));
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
            Arc::new(ScriptedProvider),
            ModelConfig::new("mock-model"),
            &session.id,
        )
        .await
        .unwrap();
    agent
        .add_extension(
            ExtensionConfig::streamable_http("mcp-fixture", &mcp.url, "MCP fixture", 30_u64),
            &session.id,
        )
        .await
        .unwrap();

    let stream = agent
        .reply(
            Message::user().with_text(format!("Fetch the code. {PROMPT_SENTINEL}")),
            SessionConfig {
                id: session.id.clone(),
                schedule_id: None,
                max_turns: Some(3),
                retry_config: None,
            },
            None,
        )
        .await
        .unwrap();
    let events: Vec<_> = stream.collect().await;
    assert!(events.iter().all(Result::is_ok), "turn failed: {events:?}");
    tracing::warn!(target: "kaji::otel_content_test", "free text {}", PROMPT_SENTINEL);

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
