//! Team-level OpenTelemetry metric instruments.
//!
//! Names follow the OpenTelemetry GenAI semantic conventions v0.1.0
//! (`open-telemetry/semantic-conventions-genai`, status Development) where one
//! exists; the `kaji.*` instruments cover what the conventions do not define.
//!
//! Metrics carry numbers and the bounded labels of [`LABEL_ALLOWLIST`] only:
//! never prompt, reply, tool argument, tool output, command or path text, never
//! a raw user name, never a session or request id. Nothing leaves the process
//! unless an OTLP metrics exporter is configured: without one the global meter
//! is a no-op, and without the `otel` feature every function here is a no-op.

use std::time::{Duration, Instant};

use kaji_providers::conversation::token_usage::{CostSource, ProviderUsage};
use rmcp::model::{CallToolResult, ErrorData};
use tokio_util::sync::CancellationToken;

use crate::config::KajiMode;

pub const METER_NAME: &str = "kaji";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstrumentKind {
    Counter,
    Histogram,
}

#[derive(Debug)]
pub struct Instrument {
    pub name: &'static str,
    pub kind: InstrumentKind,
    pub unit: &'static str,
    pub description: &'static str,
}

/// Explicit bucket boundaries the GenAI conventions advise for durations.
pub const DURATION_BOUNDARIES: [f64; 14] = [
    0.01, 0.02, 0.04, 0.08, 0.16, 0.32, 0.64, 1.28, 2.56, 5.12, 10.24, 20.48, 40.96, 81.92,
];

pub const INPUT_TOKENS: Instrument = Instrument {
    name: "gen_ai.client.inference.usage.input_tokens",
    kind: InstrumentKind::Counter,
    unit: "{token}",
    description: "Input tokens billed by the provider.",
};
pub const OUTPUT_TOKENS: Instrument = Instrument {
    name: "gen_ai.client.inference.usage.output_tokens",
    kind: InstrumentKind::Counter,
    unit: "{token}",
    description: "Output tokens billed by the provider.",
};
pub const CACHE_READ_TOKENS: Instrument = Instrument {
    name: "gen_ai.client.inference.usage.cache_read.input_tokens",
    kind: InstrumentKind::Counter,
    unit: "{token}",
    description: "Input tokens served from the provider's prompt cache.",
};
pub const CACHE_WRITE_TOKENS: Instrument = Instrument {
    name: "gen_ai.client.inference.usage.cache_write.input_tokens",
    kind: InstrumentKind::Counter,
    unit: "{token}",
    description: "Input tokens written to the provider's prompt cache.",
};
pub const INFERENCE_DURATION: Instrument = Instrument {
    name: "gen_ai.client.inference.duration",
    kind: InstrumentKind::Histogram,
    unit: "s",
    description: "Duration of a model call, from request to the end of the stream.",
};
pub const TIME_TO_FIRST_CHUNK: Instrument = Instrument {
    name: "gen_ai.client.inference.time_to_first_chunk",
    kind: InstrumentKind::Histogram,
    unit: "s",
    description: "Time from the request to the first streamed chunk.",
};
pub const TOOL_DURATION: Instrument = Instrument {
    name: "gen_ai.execute_tool.duration",
    kind: InstrumentKind::Histogram,
    unit: "s",
    description: "Duration of one tool call; its count is the number of tool calls.",
};
pub const COST: Instrument = Instrument {
    name: "kaji.cost.usd",
    kind: InstrumentKind::Counter,
    unit: "{USD}",
    description: "Model cost in US dollars; kaji.cost.source=unknown marks unpriced usage.",
};
pub const PROVIDER_RETRIES: Instrument = Instrument {
    name: "kaji.provider.retries",
    kind: InstrumentKind::Counter,
    unit: "{retry}",
    description: "Provider requests retried after a transient failure.",
};
pub const COMPACTIONS: Instrument = Instrument {
    name: "kaji.compactions",
    kind: InstrumentKind::Counter,
    unit: "{compaction}",
    description: "Conversation compactions, automatic or requested.",
};
pub const PERMISSION_DECISIONS: Instrument = Instrument {
    name: "kaji.permission.decisions",
    kind: InstrumentKind::Counter,
    unit: "{decision}",
    description: "Permission decisions on tool requests: allowed, denied or asked.",
};
pub const SESSIONS_OPENED: Instrument = Instrument {
    name: "kaji.sessions.opened",
    kind: InstrumentKind::Counter,
    unit: "{session}",
    description: "Agent sessions opened, subagents included.",
};
pub const SESSIONS_CLOSED: Instrument = Instrument {
    name: "kaji.sessions.closed",
    kind: InstrumentKind::Counter,
    unit: "{session}",
    description: "Agent sessions closed; opened minus closed is the number active.",
};
pub const BACKGROUND_PROCESSES_STARTED: Instrument = Instrument {
    name: "kaji.background_processes.started",
    kind: InstrumentKind::Counter,
    unit: "{process}",
    description: "Background processes started by the shell tool.",
};

pub const INSTRUMENTS: &[&Instrument] = &[
    &INPUT_TOKENS,
    &OUTPUT_TOKENS,
    &CACHE_READ_TOKENS,
    &CACHE_WRITE_TOKENS,
    &INFERENCE_DURATION,
    &TIME_TO_FIRST_CHUNK,
    &TOOL_DURATION,
    &COST,
    &PROVIDER_RETRIES,
    &COMPACTIONS,
    &PERMISSION_DECISIONS,
    &SESSIONS_OPENED,
    &SESSIONS_CLOSED,
    &BACKGROUND_PROCESSES_STARTED,
];

pub const VERSION: &str = "kaji.version";
pub const USER_HASH: &str = "user.hash";
pub const PROJECT_HASH: &str = "kaji.project.hash";
pub const TEAM: &str = "kaji.team";
pub const AGENT_LOOP: &str = "kaji.agent.loop";
pub const OPERATION: &str = "gen_ai.operation.name";
pub const PROVIDER: &str = "gen_ai.provider.name";
pub const REQUEST_MODEL: &str = "gen_ai.request.model";
pub const RESPONSE_MODEL: &str = "gen_ai.response.model";
pub const TOKEN_MODALITY: &str = "gen_ai.token.modality";
pub const TOOL_NAME: &str = "gen_ai.tool.name";
pub const ERROR_TYPE: &str = "error.type";
pub const OUTCOME: &str = "kaji.outcome";
pub const PERMISSION_MODE: &str = "kaji.permission.mode";
pub const PERMISSION_DECISION: &str = "kaji.permission.decision";
pub const COST_SOURCE: &str = "kaji.cost.source";

/// Every label key a kaji metric may carry. Each value is bounded: an enum, a
/// provider, model or tool name, a 16-hex pseudonym, the kaji version or the
/// team name an administrator configured.
pub const LABEL_ALLOWLIST: &[&str] = &[
    VERSION,
    USER_HASH,
    PROJECT_HASH,
    TEAM,
    AGENT_LOOP,
    OPERATION,
    PROVIDER,
    REQUEST_MODEL,
    RESPONSE_MODEL,
    TOKEN_MODALITY,
    TOOL_NAME,
    ERROR_TYPE,
    OUTCOME,
    PERMISSION_MODE,
    PERMISSION_DECISION,
    COST_SOURCE,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentLoop {
    Legacy,
    StateMachine,
}

impl AgentLoop {
    pub fn as_str(self) -> &'static str {
        match self {
            AgentLoop::Legacy => "legacy",
            AgentLoop::StateMachine => "state_machine",
        }
    }
}

struct Identity {
    user_hash: String,
    project_hash: Option<String>,
    team: Option<String>,
}

fn identity() -> &'static Identity {
    static IDENTITY: std::sync::OnceLock<Identity> = std::sync::OnceLock::new();
    IDENTITY.get_or_init(|| Identity {
        user_hash: crate::telemetry_policy::user_hash(),
        project_hash: std::env::current_dir()
            .ok()
            .map(|dir| crate::telemetry_policy::project_hash(&dir)),
        team: configured_team(),
    })
}

fn configured_team() -> Option<String> {
    crate::telemetry_policy::TelemetrySettings::current(crate::config::Config::global())
        .team
        .map(|team| team.value)
}

struct Labels(Vec<(&'static str, String)>);

impl Labels {
    fn common() -> Self {
        let identity = identity();
        let mut labels = vec![
            (VERSION, env!("CARGO_PKG_VERSION").to_string()),
            (USER_HASH, identity.user_hash.clone()),
        ];
        if let Some(project) = &identity.project_hash {
            labels.push((PROJECT_HASH, project.clone()));
        }
        if let Some(team) = &identity.team {
            labels.push((TEAM, team.clone()));
        }
        Self(labels)
    }

    fn with(mut self, key: &'static str, value: impl Into<String>) -> Self {
        self.0.push((key, value.into()));
        self
    }

    fn agent_loop(self, agent_loop: AgentLoop) -> Self {
        self.with(AGENT_LOOP, agent_loop.as_str())
    }
}

enum Value {
    Count(u64),
    Amount(f64),
}

impl Value {
    fn as_f64(&self) -> f64 {
        match *self {
            Value::Count(count) => count as f64,
            Value::Amount(amount) => amount,
        }
    }
}

#[cfg(feature = "otel")]
fn emit(instrument: &Instrument, value: Value, labels: Labels) {
    use opentelemetry::KeyValue;

    let meter = opentelemetry::global::meter(METER_NAME);
    let attributes: Vec<KeyValue> = labels
        .0
        .into_iter()
        .map(|(key, value)| KeyValue::new(key, value))
        .collect();
    match (instrument.kind, value) {
        (InstrumentKind::Counter, Value::Count(count)) => meter
            .u64_counter(instrument.name)
            .with_unit(instrument.unit)
            .with_description(instrument.description)
            .build()
            .add(count, &attributes),
        (InstrumentKind::Counter, Value::Amount(amount)) => meter
            .f64_counter(instrument.name)
            .with_unit(instrument.unit)
            .with_description(instrument.description)
            .build()
            .add(amount, &attributes),
        (InstrumentKind::Histogram, value) => meter
            .f64_histogram(instrument.name)
            .with_unit(instrument.unit)
            .with_description(instrument.description)
            .with_boundaries(DURATION_BOUNDARIES.to_vec())
            .build()
            .record(value.as_f64(), &attributes),
    }
}

#[cfg(not(feature = "otel"))]
fn emit(_instrument: &Instrument, value: Value, labels: Labels) {
    let _ = (value.as_f64(), labels.0);
}

fn chat_labels(agent_loop: AgentLoop, provider: &str) -> Labels {
    Labels::common()
        .agent_loop(agent_loop)
        .with(OPERATION, "chat")
        .with(PROVIDER, provider)
}

fn cost_source(source: CostSource) -> &'static str {
    match source {
        CostSource::ProviderReported => "provider_reported",
        CostSource::Estimated => "estimated",
    }
}

/// Tokens and cost of one model call, once the agent loop has priced it.
pub fn record_usage(agent_loop: AgentLoop, provider: Option<&str>, usage: &ProviderUsage) {
    let labels = || {
        chat_labels(agent_loop, provider.unwrap_or("unknown"))
            .with(RESPONSE_MODEL, usage.model.as_str())
    };
    let tokens = [
        (&INPUT_TOKENS, usage.usage.input_tokens),
        (&OUTPUT_TOKENS, usage.usage.output_tokens),
        (&CACHE_READ_TOKENS, usage.usage.cache_read_input_tokens),
        (&CACHE_WRITE_TOKENS, usage.usage.cache_write_input_tokens),
    ];
    for (instrument, count) in tokens {
        if let Some(count) = count.and_then(|count| u64::try_from(count).ok()) {
            emit(
                instrument,
                Value::Count(count),
                labels().with(TOKEN_MODALITY, "unknown"),
            );
        }
    }
    let (amount, source) = match (usage.cost, usage.cost_source) {
        (Some(cost), Some(source)) => (cost, cost_source(source)),
        (Some(cost), None) => (cost, "estimated"),
        (None, _) => (0.0, "unknown"),
    };
    emit(
        &COST,
        Value::Amount(amount),
        labels().with(COST_SOURCE, source),
    );
}

/// Times one model call. Dropping it before [`ModelCall::succeed`] or
/// [`ModelCall::fail`] records the call as interrupted.
pub struct ModelCall {
    agent_loop: AgentLoop,
    provider: String,
    request_model: String,
    started: Instant,
    retries_at_start: u64,
    finished: bool,
}

impl ModelCall {
    pub fn start(agent_loop: AgentLoop, provider: &str, request_model: &str) -> Self {
        Self {
            agent_loop,
            provider: provider.to_string(),
            request_model: request_model.to_string(),
            started: Instant::now(),
            retries_at_start: crate::error_journal::provider_retries(),
            finished: false,
        }
    }

    fn labels(&self) -> Labels {
        chat_labels(self.agent_loop, &self.provider)
            .with(REQUEST_MODEL, self.request_model.as_str())
    }

    pub fn succeed(mut self, usage: Option<&ProviderUsage>) {
        self.finished = true;
        let labels = || match usage {
            Some(usage) => self.labels().with(RESPONSE_MODEL, usage.model.as_str()),
            None => self.labels(),
        };
        if let Some(first_chunk) = usage
            .and_then(|usage| usage.stats.as_ref())
            .and_then(|stats| stats.time_to_first_token_ms)
        {
            emit(
                &TIME_TO_FIRST_CHUNK,
                Value::Amount(Duration::from_millis(first_chunk).as_secs_f64()),
                labels(),
            );
        }
        emit(
            &INFERENCE_DURATION,
            Value::Amount(self.started.elapsed().as_secs_f64()),
            labels(),
        );
    }

    pub fn fail(mut self, error: &kaji_providers::errors::ProviderError) {
        self.finished = true;
        crate::error_journal::provider_error(
            self.agent_loop,
            &self.provider,
            &self.request_model,
            error,
            crate::error_journal::provider_retries().saturating_sub(self.retries_at_start),
        );
        self.record_error(error.telemetry_type());
    }

    fn record_error(&self, error_type: &'static str) {
        emit(
            &INFERENCE_DURATION,
            Value::Amount(self.started.elapsed().as_secs_f64()),
            self.labels().with(ERROR_TYPE, error_type),
        );
    }
}

impl Drop for ModelCall {
    fn drop(&mut self) {
        if !self.finished {
            self.record_error("interrupted");
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolOutcome {
    Ok,
    Error,
    Interrupted,
    Denied,
}

impl ToolOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            ToolOutcome::Ok => "ok",
            ToolOutcome::Error => "error",
            ToolOutcome::Interrupted => "interrupted",
            ToolOutcome::Denied => "denied",
        }
    }
}

/// Times one tool call. Dropping it before [`ToolCall::finish`] or
/// [`ToolCall::deny`] records the call as interrupted.
pub struct ToolCall {
    agent_loop: AgentLoop,
    tool: String,
    cancel: Option<CancellationToken>,
    started: Instant,
    finished: bool,
}

impl ToolCall {
    pub fn start(agent_loop: AgentLoop, tool: &str, cancel: Option<CancellationToken>) -> Self {
        Self {
            agent_loop,
            tool: tool.to_string(),
            cancel,
            started: Instant::now(),
            finished: false,
        }
    }

    /// Restarts the clock when the call's result is first awaited: a call
    /// dispatched while the turn still waits for the user to approve another
    /// one does not run, and that wait is not its duration.
    pub fn runs_now(&mut self) {
        self.started = Instant::now();
    }

    /// A call a policy hook refused before it ran.
    pub fn deny(mut self) {
        crate::error_journal::permission_refusal(Some(self.agent_loop), &self.tool, "hook", None);
        self.record(ToolOutcome::Denied);
    }

    /// `error_class` names the failure for the error journal.
    pub fn fail(mut self, error_class: &str) {
        self.journal_failure(error_class);
        self.record(ToolOutcome::Error);
    }

    pub fn finish(self, result: &Result<CallToolResult, ErrorData>) {
        let error_class = match result {
            Err(error) => Some(mcp_error_class(error)),
            Ok(_) => None,
        };
        self.finish_classified(result.as_ref().ok(), error_class);
    }

    /// Records the call as ok when `result` is a result that is not an error.
    pub fn finish_with(self, result: Option<&CallToolResult>) {
        self.finish_classified(result, None);
    }

    fn finish_classified(mut self, result: Option<&CallToolResult>, error_class: Option<String>) {
        let outcome = if self
            .cancel
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            ToolOutcome::Interrupted
        } else {
            match result {
                Some(result) if result.is_error != Some(true) => ToolOutcome::Ok,
                _ => ToolOutcome::Error,
            }
        };
        if outcome == ToolOutcome::Error {
            self.journal_failure(error_class.as_deref().unwrap_or("tool_error"));
        }
        self.record(outcome);
    }

    fn journal_failure(&self, error_class: &str) {
        crate::error_journal::tool_failure(
            self.agent_loop,
            &self.tool,
            error_class,
            self.started.elapsed(),
        );
    }

    fn record(&mut self, outcome: ToolOutcome) {
        self.finished = true;
        let mut labels = Labels::common()
            .agent_loop(self.agent_loop)
            .with(OPERATION, "execute_tool")
            .with(TOOL_NAME, self.tool.as_str())
            .with(OUTCOME, outcome.as_str());
        if outcome != ToolOutcome::Ok {
            labels = labels.with(ERROR_TYPE, outcome.as_str());
        }
        emit(
            &TOOL_DURATION,
            Value::Amount(self.started.elapsed().as_secs_f64()),
            labels,
        );
    }
}

impl Drop for ToolCall {
    fn drop(&mut self) {
        if !self.finished {
            self.record(ToolOutcome::Interrupted);
        }
    }
}

fn mcp_error_class(error: &ErrorData) -> String {
    use rmcp::model::ErrorCode;
    match error.code {
        ErrorCode::METHOD_NOT_FOUND => "method_not_found".to_string(),
        ErrorCode::INVALID_PARAMS => "invalid_params".to_string(),
        ErrorCode::INVALID_REQUEST => "invalid_request".to_string(),
        ErrorCode::INTERNAL_ERROR => "internal_error".to_string(),
        ErrorCode::PARSE_ERROR => "parse_error".to_string(),
        ErrorCode::RESOURCE_NOT_FOUND => "resource_not_found".to_string(),
        ErrorCode(code) => format!("mcp_error_{code}"),
    }
}

fn permission_mode(mode: KajiMode) -> &'static str {
    match mode {
        KajiMode::Auto => "auto",
        KajiMode::Approve => "approve",
        KajiMode::SmartApprove => "smart_approve",
        KajiMode::Chat => "chat",
    }
}

/// Counts the permission verdicts on one batch of tool requests.
pub fn record_permission_decisions(
    agent_loop: AgentLoop,
    mode: KajiMode,
    allowed: usize,
    denied: usize,
    asked: usize,
) {
    for (decision, count) in [("allowed", allowed), ("denied", denied), ("asked", asked)] {
        if count > 0 {
            emit(
                &PERMISSION_DECISIONS,
                Value::Count(count as u64),
                Labels::common()
                    .agent_loop(agent_loop)
                    .with(PERMISSION_MODE, permission_mode(mode))
                    .with(PERMISSION_DECISION, decision),
            );
        }
    }
}

pub fn record_compaction(agent_loop: AgentLoop, succeeded: bool) {
    emit(
        &COMPACTIONS,
        Value::Count(1),
        Labels::common()
            .agent_loop(agent_loop)
            .with(OUTCOME, if succeeded { "ok" } else { "error" }),
    );
}

fn record_provider_retry(provider: &str, error_type: &'static str) {
    crate::error_journal::note_provider_retry();
    emit(
        &PROVIDER_RETRIES,
        Value::Count(1),
        Labels::common()
            .with(PROVIDER, provider)
            .with(ERROR_TYPE, error_type),
    );
}

pub fn record_background_process_started() {
    emit(
        &BACKGROUND_PROCESSES_STARTED,
        Value::Count(1),
        Labels::common(),
    );
}

/// Counts an agent session as opened while it lives and as closed when it is
/// dropped. Also connects provider retries to [`PROVIDER_RETRIES`].
#[derive(Debug)]
pub struct SessionLifetime(());

impl SessionLifetime {
    pub fn open() -> Self {
        kaji_providers::retry::set_retry_observer(record_provider_retry);
        crate::agents::provider_stall::install();
        emit(&SESSIONS_OPENED, Value::Count(1), Labels::common());
        Self(())
    }
}

impl Drop for SessionLifetime {
    fn drop(&mut self) {
        emit(&SESSIONS_CLOSED, Value::Count(1), Labels::common());
    }
}
