//! Team-level metrics: both agent loops emit the same instruments with the
//! same label keys for the same scripted turn, every label key is on the
//! allowlist, and no prompt, tool argument, tool output or background command
//! reaches a metric, whatever the content switch says. The meter provider is
//! the one kaji installs, so the allowlist holds for every metric, including
//! counters recorded through `tracing` events.

#![cfg(feature = "otel")]

kaji_test_support::isolated_home!();

use async_trait::async_trait;
use futures::StreamExt;
use kaji::agents::{Agent, AgentConfig, ExtensionConfig, KajiPlatform, SessionConfig};
use kaji::config::permission::PermissionManager;
use kaji::config::KajiMode;
use kaji::conversation::message::{Message, MessageContent};
use kaji::otel::otlp::meter_provider_builder;
use kaji::providers::base::{stream_from_single_message, MessageStream, Provider};
use kaji::session::session_manager::SessionType;
use kaji::session::SessionManager;
use kaji::telemetry_metrics::{self, LABEL_ALLOWLIST};
use kaji_providers::conversation::token_usage::{ProviderUsage, Usage};
use kaji_providers::errors::ProviderError;
use kaji_providers::model::ModelConfig;
use kaji_test_support::{McpFixture, FAKE_CODE};
use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData};
use opentelemetry_sdk::metrics::{InMemoryMetricExporter, PeriodicReader, SdkMeterProvider};
use rmcp::model::{CallToolRequestParams, JsonObject, Tool};
use rmcp::object;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use tracing_opentelemetry::MetricsLayer;
use tracing_subscriber::layer::SubscriberExt;

const PROMPT_SENTINEL: &str = "prompt-sentinel-7a31";
const ARGUMENT_SENTINEL: &str = "argument-sentinel-e2c9";
const COMMAND_SENTINEL: &str = "command-sentinel-90bd";
const REPLY_SENTINEL: &str = "reply-sentinel-44f0";
const SENTINELS: [&str; 5] = [
    PROMPT_SENTINEL,
    ARGUMENT_SENTINEL,
    FAKE_CODE,
    COMMAND_SENTINEL,
    REPLY_SENTINEL,
];
const TOOL: &str = "mcp-fixture__get_code";
const CAPTURE_ENV: &str = "OTEL_INSTRUMENTATION_GENAI_CAPTURE_MESSAGE_CONTENT";
const TEAM: &str = "platform-team";

#[derive(Clone, Copy, Debug)]
enum Loop {
    Legacy,
    StateMachine,
}

impl Loop {
    fn env(self) -> &'static str {
        match self {
            Loop::Legacy => "0",
            Loop::StateMachine => "1",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Loop::Legacy => "legacy",
            Loop::StateMachine => "state_machine",
        }
    }
}

const LOOPS: [Loop; 2] = [Loop::Legacy, Loop::StateMachine];

#[derive(Clone, Copy)]
enum Scenario {
    McpTool,
    BackgroundProcess,
    /// A `tty: true` start that reads a line typed through `process input`.
    Terminal,
}

impl Scenario {
    fn steps(self) -> Vec<(&'static str, JsonObject)> {
        match self {
            Scenario::McpTool => vec![(TOOL, object!({ "note": ARGUMENT_SENTINEL }))],
            Scenario::Terminal => vec![
                (
                    "shell",
                    object!({
                        "command": format!(
                            ": {COMMAND_SENTINEL}; echo ready; read -r line; echo \"got $line\"; sleep 30"
                        ),
                        "background": true,
                        "tty": true,
                        "wait_for": "^ready$",
                    }),
                ),
                (
                    "process",
                    object!({ "action": "input", "id": "p1", "text": format!("{ARGUMENT_SENTINEL}\n") }),
                ),
                (
                    "process",
                    object!({ "action": "wait", "id": "p1", "until": "^got ", "timeout_secs": 10 }),
                ),
                ("process", object!({ "action": "stop", "id": "p1" })),
            ],
            Scenario::BackgroundProcess => vec![
                (
                    "shell",
                    object!({
                        "command": format!(": {COMMAND_SENTINEL}; echo ready; sleep 30"),
                        "background": true,
                        "wait_for": "^ready$",
                    }),
                ),
                ("process", object!({ "action": "stop", "id": "p1" })),
            ],
        }
    }
}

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
            Some((tool, arguments)) => Message::assistant().with_tool_request(
                format!("call-{answered}"),
                Ok(CallToolRequestParams::new(tool).with_arguments(arguments)),
            ),
            None => Message::assistant().with_text(format!("Done: {REPLY_SENTINEL}")),
        };
        let usage = ProviderUsage::new(
            "mock-model".to_string(),
            Usage::new(Some(10), Some(5), Some(15)).with_cache_tokens(Some(4), Some(2)),
        );
        Ok(stream_from_single_message(message, usage))
    }
}

#[derive(Debug, Clone)]
struct Point {
    metric: String,
    unit: String,
    description: String,
    attributes: BTreeMap<String, String>,
}

impl Point {
    fn keys(&self) -> BTreeSet<String> {
        self.attributes.keys().cloned().collect()
    }

    fn texts(&self) -> Vec<String> {
        let mut texts = vec![
            self.metric.clone(),
            self.unit.clone(),
            self.description.clone(),
        ];
        for (key, value) in &self.attributes {
            texts.push(key.clone());
            texts.push(value.clone());
        }
        texts
    }
}

fn attribute_maps<T>(data: &MetricData<T>) -> Vec<BTreeMap<String, String>> {
    fn collect<'a>(
        attributes: impl Iterator<Item = &'a opentelemetry::KeyValue>,
    ) -> BTreeMap<String, String> {
        attributes
            .map(|kv| (kv.key.to_string(), kv.value.to_string()))
            .collect()
    }
    match data {
        MetricData::Gauge(gauge) => gauge
            .data_points()
            .map(|point| collect(point.attributes()))
            .collect(),
        MetricData::Sum(sum) => sum
            .data_points()
            .map(|point| collect(point.attributes()))
            .collect(),
        MetricData::Histogram(histogram) => histogram
            .data_points()
            .map(|point| collect(point.attributes()))
            .collect(),
        MetricData::ExponentialHistogram(histogram) => histogram
            .data_points()
            .map(|point| collect(point.attributes()))
            .collect(),
    }
}

fn leak(value: String) -> &'static str {
    Box::leak(value.into_boxed_str())
}

async fn collect_turn(agent_loop: Loop, capture: bool, scenario: Scenario) -> Vec<Point> {
    let tmp = tempfile::tempdir().unwrap();
    let memory_dir = tmp.path().join("memory");
    std::fs::create_dir_all(&memory_dir).unwrap();
    let mut overrides = vec![
        ("KAJI_PATH_ROOT", leak(tmp.path().display().to_string())),
        ("KAJI_MEMORY_DIR", leak(memory_dir.display().to_string())),
        ("KAJI_STATE_MACHINE", agent_loop.env()),
        ("KAJI_SHELL_SANDBOX", "off"),
        ("KAJI_MAX_BACKGROUND_PROCESSES", "8"),
        ("KAJI_TELEMETRY_TEAM", TEAM),
    ];
    if capture {
        overrides.push((CAPTURE_ENV, "true"));
    }
    let _otel = kaji_test_support::otel::clear_otel_env(&overrides);

    let (exporter, meter_provider) = in_memory_meter_provider();
    opentelemetry::global::set_meter_provider(meter_provider.clone());
    let subscriber = tracing_subscriber::registry().with(MetricsLayer::new(meter_provider.clone()));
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
            "otel-metrics".to_string(),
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
        Scenario::BackgroundProcess | Scenario::Terminal => ExtensionConfig::Platform {
            name: "developer".into(),
            description: String::new(),
            display_name: None,
            bundled: None,
            available_tools: Vec::new(),
        },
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

    drop(agent);
    drop(subscriber_guard);
    exported_points(&exporter, meter_provider)
}

fn in_memory_meter_provider() -> (InMemoryMetricExporter, SdkMeterProvider) {
    let exporter = InMemoryMetricExporter::default();
    let meter_provider = meter_provider_builder()
        .with_reader(PeriodicReader::builder(exporter.clone()).build())
        .build();
    (exporter, meter_provider)
}

fn exported_points(
    exporter: &InMemoryMetricExporter,
    meter_provider: SdkMeterProvider,
) -> Vec<Point> {
    meter_provider.force_flush().unwrap();
    let mut points = Vec::new();
    for resource_metrics in exporter.get_finished_metrics().unwrap() {
        for scope in resource_metrics.scope_metrics() {
            for metric in scope.metrics() {
                let maps = match metric.data() {
                    AggregatedMetrics::F64(data) => attribute_maps(data),
                    AggregatedMetrics::U64(data) => attribute_maps(data),
                    AggregatedMetrics::I64(data) => attribute_maps(data),
                };
                points.extend(maps.into_iter().map(|attributes| Point {
                    metric: metric.name().to_string(),
                    unit: metric.unit().to_string(),
                    description: metric.description().to_string(),
                    attributes,
                }));
            }
        }
    }
    meter_provider.shutdown().unwrap();
    points
}

/// Each instrument with the set of label-key sets its points carry.
fn shape(points: &[Point]) -> BTreeMap<String, BTreeSet<BTreeSet<String>>> {
    let mut shape: BTreeMap<String, BTreeSet<BTreeSet<String>>> = BTreeMap::new();
    for point in points {
        shape
            .entry(point.metric.clone())
            .or_default()
            .insert(point.keys());
    }
    shape
}

fn points_of<'a>(points: &'a [Point], metric: &str) -> Vec<&'a Point> {
    points
        .iter()
        .filter(|point| point.metric == metric)
        .collect()
}

#[tokio::test]
async fn both_loops_emit_the_same_instruments_and_label_keys() {
    let mut shapes = Vec::new();
    for agent_loop in LOOPS {
        let points = collect_turn(agent_loop, false, Scenario::McpTool).await;

        let names: BTreeSet<&str> = points.iter().map(|point| point.metric.as_str()).collect();
        for instrument in [
            &telemetry_metrics::INPUT_TOKENS,
            &telemetry_metrics::OUTPUT_TOKENS,
            &telemetry_metrics::CACHE_READ_TOKENS,
            &telemetry_metrics::CACHE_WRITE_TOKENS,
            &telemetry_metrics::INFERENCE_DURATION,
            &telemetry_metrics::TIME_TO_FIRST_CHUNK,
            &telemetry_metrics::TOOL_DURATION,
            &telemetry_metrics::COST,
            &telemetry_metrics::PERMISSION_DECISIONS,
            &telemetry_metrics::SESSIONS_OPENED,
            &telemetry_metrics::SESSIONS_CLOSED,
        ] {
            assert!(
                names.contains(instrument.name),
                "{agent_loop:?}: {} missing from {names:?}",
                instrument.name
            );
        }

        for metric in [
            telemetry_metrics::INPUT_TOKENS.name,
            telemetry_metrics::INFERENCE_DURATION.name,
            telemetry_metrics::TOOL_DURATION.name,
            telemetry_metrics::COST.name,
            telemetry_metrics::PERMISSION_DECISIONS.name,
        ] {
            for point in points_of(&points, metric) {
                assert_eq!(
                    point
                        .attributes
                        .get(telemetry_metrics::AGENT_LOOP)
                        .map(String::as_str),
                    Some(agent_loop.label()),
                    "{agent_loop:?}: {metric}"
                );
                assert_eq!(
                    point
                        .attributes
                        .get(telemetry_metrics::TEAM)
                        .map(String::as_str),
                    Some(TEAM),
                    "{agent_loop:?}: {metric}"
                );
            }
        }

        let tool_points = points_of(&points, telemetry_metrics::TOOL_DURATION.name);
        assert_eq!(tool_points.len(), 1, "{agent_loop:?}: {tool_points:?}");
        assert_eq!(
            tool_points[0]
                .attributes
                .get(telemetry_metrics::TOOL_NAME)
                .map(String::as_str),
            Some(TOOL)
        );
        assert_eq!(
            tool_points[0]
                .attributes
                .get(telemetry_metrics::OUTCOME)
                .map(String::as_str),
            Some("ok")
        );
        let decisions = points_of(&points, telemetry_metrics::PERMISSION_DECISIONS.name);
        assert!(
            decisions.iter().all(|point| {
                point
                    .attributes
                    .get(telemetry_metrics::PERMISSION_MODE)
                    .map(String::as_str)
                    == Some("auto")
            }),
            "{agent_loop:?}: {decisions:?}"
        );
        assert!(
            points_of(&points, telemetry_metrics::COST.name)
                .iter()
                .all(|point| point
                    .attributes
                    .contains_key(telemetry_metrics::COST_SOURCE)),
            "{agent_loop:?}"
        );

        shapes.push(shape(&points));
    }
    assert_eq!(shapes[0], shapes[1], "legacy vs state machine");
}

#[tokio::test]
async fn metric_labels_stay_on_the_allowlist() {
    let allowed: BTreeSet<&str> = LABEL_ALLOWLIST.iter().copied().collect();
    for agent_loop in LOOPS {
        for scenario in [Scenario::McpTool, Scenario::BackgroundProcess] {
            let points = collect_turn(agent_loop, false, scenario).await;
            assert!(!points.is_empty(), "{agent_loop:?}: no metric exported");
            for point in &points {
                for key in point.attributes.keys() {
                    assert!(
                        allowed.contains(key.as_str()),
                        "{agent_loop:?}: {} carries label {key} outside the allowlist",
                        point.metric
                    );
                }
            }
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_terminal_start_is_counted_and_its_text_reaches_no_metric() {
    let allowed: BTreeSet<&str> = LABEL_ALLOWLIST.iter().copied().collect();
    for capture in [false, true] {
        for agent_loop in LOOPS {
            let points = collect_turn(agent_loop, capture, Scenario::Terminal).await;
            let label = format!("{agent_loop:?} capture={capture}");
            assert_eq!(
                points_of(
                    &points,
                    telemetry_metrics::BACKGROUND_PROCESSES_STARTED.name
                )
                .len(),
                1,
                "{label}: {points:?}"
            );
            let tools: BTreeSet<&str> = points_of(&points, telemetry_metrics::TOOL_DURATION.name)
                .iter()
                .filter_map(|point| {
                    point
                        .attributes
                        .get(telemetry_metrics::OUTCOME)
                        .map(String::as_str)
                })
                .collect();
            assert_eq!(tools, BTreeSet::from(["ok"]), "{label}: {points:?}");
            for point in &points {
                assert!(
                    point
                        .keys()
                        .iter()
                        .all(|key| allowed.contains(key.as_str())),
                    "{label}: {point:?}"
                );
                for text in point.texts() {
                    for sentinel in SENTINELS {
                        assert!(
                            !text.contains(sentinel),
                            "{label}: {sentinel} reached {} in {text}",
                            point.metric
                        );
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn no_content_reaches_a_metric_whatever_the_switch() {
    for capture in [false, true] {
        for agent_loop in LOOPS {
            for scenario in [Scenario::McpTool, Scenario::BackgroundProcess] {
                let points = collect_turn(agent_loop, capture, scenario).await;
                let names: BTreeSet<&str> =
                    points.iter().map(|point| point.metric.as_str()).collect();
                let expected = match scenario {
                    Scenario::McpTool => telemetry_metrics::TOOL_DURATION.name,
                    Scenario::BackgroundProcess | Scenario::Terminal => {
                        telemetry_metrics::BACKGROUND_PROCESSES_STARTED.name
                    }
                };
                assert!(
                    names.contains(expected),
                    "{agent_loop:?} capture={capture}: {expected} missing from {names:?}"
                );
                for point in &points {
                    for text in point.texts() {
                        for sentinel in SENTINELS {
                            assert!(
                                !text.contains(sentinel),
                                "{agent_loop:?} capture={capture}: {sentinel} reached {} in {text}",
                                point.metric
                            );
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn a_careless_tracing_metric_keeps_only_allowlisted_labels() {
    let (exporter, meter_provider) = in_memory_meter_provider();
    let subscriber = tracing_subscriber::registry().with(MetricsLayer::new(meter_provider.clone()));
    tracing::subscriber::with_default(subscriber, || {
        tracing::info!(
            monotonic_counter.kaji.careless_counter = 1,
            recipe_name = COMMAND_SENTINEL,
            user.name = PROMPT_SENTINEL,
            session.id = "session-7",
            gen_ai.tool.name = "shell",
            "careless counter {ARGUMENT_SENTINEL}"
        );
        tracing::info!(
            histogram.kaji.careless_histogram = 2.5,
            path = REPLY_SENTINEL,
            "careless histogram"
        );
        tracing::info!(
            counter.kaji.careless_up_down = 1_i64,
            command = COMMAND_SENTINEL,
            "careless up-down counter"
        );
    });
    let points = exported_points(&exporter, meter_provider);

    let names: BTreeSet<&str> = points.iter().map(|point| point.metric.as_str()).collect();
    assert_eq!(
        names,
        BTreeSet::from([
            "kaji.careless_counter",
            "kaji.careless_histogram",
            "kaji.careless_up_down"
        ])
    );
    let allowed: BTreeSet<&str> = LABEL_ALLOWLIST.iter().copied().collect();
    for point in &points {
        for key in point.attributes.keys() {
            assert!(
                allowed.contains(key.as_str()),
                "{} carries label {key} outside the allowlist: {:?}",
                point.metric,
                point.attributes
            );
        }
        for text in point.texts() {
            for sentinel in SENTINELS {
                assert!(
                    !text.contains(sentinel),
                    "{sentinel} reached {}",
                    point.metric
                );
            }
        }
    }
    let counter = points_of(&points, "kaji.careless_counter");
    assert_eq!(
        counter[0].attributes,
        BTreeMap::from([("gen_ai.tool.name".to_string(), "shell".to_string())]),
        "an allowlisted label is kept"
    );
}
