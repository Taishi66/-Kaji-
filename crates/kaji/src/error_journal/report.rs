//! `kaji report`: one self-contained, redacted Markdown file (and its JSON
//! twin) a tester can hand over — environment, configuration summary, the
//! journaled errors, the measures of one session and the offline doctor.
//!
//! Nothing here reads message text: the measures come from the kinds and
//! counts of `session_events`, the session's usage totals and the journal.
//! The rendered text and every JSON string still go through [`Redactor`]
//! before they are written, so a value that slipped into the journal or the
//! doctor output does not leave the machine.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;

use super::redact::Redactor;
use super::{read_entries, tool_label, Category, Entry};
use crate::config::Config;
use crate::conversation::message::{Message, MessageContent};
use crate::session::session_manager::SessionEvent;
use crate::session::SessionManager;

pub const SCHEMA_VERSION: u32 = 1;
const ERRORS_PER_CATEGORY: usize = 10;
const TURNS_SHOWN: usize = 50;
const DEFAULT_WINDOW: Duration = Duration::from_secs(24 * 3600);

#[derive(Debug, Clone, Default)]
pub struct ReportOptions {
    /// The session measured; the most recently updated one when absent.
    pub session_id: Option<String>,
    /// How far back errors are listed: 24 h by default, unbounded for an
    /// explicitly chosen session.
    pub last: Option<Duration>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorLine {
    pub item: String,
    pub status: String,
    pub detail: String,
    pub fix: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Environment {
    pub kaji_version: String,
    pub commit: String,
    pub os: String,
    pub os_version: String,
    pub arch: String,
    pub default_loop: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ConfigSummary {
    pub config_file: String,
    pub team_file: String,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub mode: Option<String>,
    pub extensions: Vec<String>,
    pub connectors: Vec<String>,
    pub telemetry_content: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReportedError {
    pub ts: DateTime<Utc>,
    pub category: Category,
    pub session_id: Option<String>,
    pub agent_loop: Option<String>,
    pub message: String,
    pub context: serde_json::Map<String, Value>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ErrorSummary {
    pub scope: String,
    pub counts: BTreeMap<Category, usize>,
    pub recent: Vec<ReportedError>,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct ToolMeasure {
    pub tool: String,
    pub calls: usize,
    pub failures: usize,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct TurnMeasure {
    pub turn: i64,
    pub wall_ms: Option<i64>,
    pub provider_calls: usize,
    pub tool_calls: usize,
    pub outcome: String,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct RouteMeasure {
    pub tier: String,
    pub model: String,
    pub calls: usize,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct Tokens {
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    pub cache_write: i64,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct SessionMeasures {
    pub session_id: String,
    pub created_at: Option<DateTime<Utc>>,
    pub updated_at: Option<DateTime<Utc>>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub turns: usize,
    pub turns_failed: usize,
    pub turns_interrupted: usize,
    pub wall_ms_total: i64,
    pub wall_ms_median: Option<i64>,
    pub wall_ms_max: Option<i64>,
    pub provider_calls: usize,
    pub provider_failures: usize,
    pub tool_calls: usize,
    pub tool_failures: usize,
    pub tokens: Tokens,
    pub cost_usd: Option<f64>,
    /// Not persisted per call: the telemetry histogram holds it.
    pub time_to_first_token: String,
    pub tools: Vec<ToolMeasure>,
    pub cascade: Vec<RouteMeasure>,
    pub turn_detail: Vec<TurnMeasure>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub schema_version: u32,
    pub generated_at: DateTime<Utc>,
    pub environment: Environment,
    pub config: ConfigSummary,
    pub errors: ErrorSummary,
    pub session: Option<SessionMeasures>,
    pub session_note: Option<String>,
    pub doctor: Vec<DoctorLine>,
}

fn default_loop() -> String {
    if crate::agents::state_machine::enabled() {
        "state_machine (KAJI_STATE_MACHINE)".to_string()
    } else {
        "legacy".to_string()
    }
}

fn config_summary(config: &Config) -> ConfigSummary {
    let team_file = match (config.team(), config.team_error()) {
        (_, Some(_)) => "refused (see doctor)",
        (Some(_), None) => "loaded",
        (None, None) => "none",
    };
    let telemetry = crate::telemetry_policy::TelemetrySettings::current(config).capture;
    let telemetry_content = format!(
        "{}{}",
        if telemetry.value { "on" } else { "off" },
        if matches!(
            telemetry.source,
            crate::telemetry_policy::SettingSource::Locked
        ) {
            " (locked by the team file)"
        } else {
            ""
        }
    );
    let mut extensions: Vec<String> =
        crate::config::extensions::get_enabled_extensions_with_config(config)
            .into_iter()
            .map(|extension| extension.name().to_string())
            .collect();
    extensions.sort();
    let mut connectors: Vec<String> = config
        .get_param_from_files::<Value>(crate::config::connectors::CONNECTORS_CONFIG_KEY)
        .ok()
        .and_then(|value| {
            value
                .as_object()
                .map(|kinds| kinds.keys().cloned().collect::<Vec<_>>())
        })
        .unwrap_or_default()
        .iter()
        .map(|kind| super::redact::connector_placeholder(kind))
        .collect();
    connectors.sort();
    ConfigSummary {
        config_file: if config.exists() {
            "present".to_string()
        } else {
            "missing".to_string()
        },
        team_file: team_file.to_string(),
        provider: config.get_kaji_provider().ok(),
        model: config.get_kaji_model().ok(),
        mode: config
            .get_kaji_mode()
            .ok()
            .and_then(|mode| serde_json::to_value(mode).ok())
            .and_then(|mode| mode.as_str().map(str::to_string)),
        extensions,
        connectors,
        telemetry_content,
    }
}

fn select_errors(
    entries: Vec<Entry>,
    session_id: Option<&str>,
    explicit_session: bool,
    cutoff: Option<DateTime<Utc>>,
) -> Vec<Entry> {
    entries
        .into_iter()
        .filter(|entry| cutoff.is_none_or(|cutoff| entry.ts >= cutoff))
        .filter(|entry| {
            !explicit_session
                || entry.session_id.is_none()
                || entry.session_id.as_deref() == session_id
        })
        .collect()
}

fn error_summary(entries: &[Entry], scope: String) -> ErrorSummary {
    let mut counts = BTreeMap::new();
    for entry in entries {
        *counts.entry(entry.category).or_insert(0) += 1;
    }
    let mut recent = Vec::new();
    for category in Category::ALL {
        let mut of_category: Vec<&Entry> = entries
            .iter()
            .filter(|entry| entry.category == category)
            .collect();
        of_category.reverse();
        recent.extend(
            of_category
                .into_iter()
                .take(ERRORS_PER_CATEGORY)
                .map(|entry| ReportedError {
                    ts: entry.ts,
                    category: entry.category,
                    session_id: entry.session_id.clone(),
                    agent_loop: entry.agent_loop.clone(),
                    message: entry.message.clone(),
                    context: entry.context.clone(),
                }),
        );
    }
    ErrorSummary {
        scope,
        counts,
        recent,
    }
}

/// A call cut short by a cancelled turn did not fail.
fn was_interrupted(result: &rmcp::model::CallToolResult) -> bool {
    result.content.iter().any(|content| {
        content
            .as_text()
            .is_some_and(|text| text.text.ends_with(crate::agents::INTERRUPTED_RESPONSE))
    })
}

fn payload(event: &SessionEvent) -> Value {
    serde_json::from_str(&event.payload_json).unwrap_or(Value::Null)
}

/// Counts and timings from the kinds of `events`. Message payloads are
/// parsed only for the name of a requested tool and whether its result
/// failed.
pub fn measure_events(events: &[SessionEvent]) -> SessionMeasures {
    let mut measures = SessionMeasures::default();
    let mut turns: BTreeMap<i64, TurnMeasure> = BTreeMap::new();
    let mut starts: HashMap<i64, i64> = HashMap::new();
    let mut tool_of_call: HashMap<String, String> = HashMap::new();
    let mut tools: BTreeMap<String, ToolMeasure> = BTreeMap::new();
    let mut routes: BTreeMap<(String, String), usize> = BTreeMap::new();
    let mut unanswered_failure: HashMap<i64, String> = HashMap::new();

    for event in events {
        let turn = turns.entry(event.turn_seq).or_insert_with(|| TurnMeasure {
            turn: event.turn_seq,
            outcome: "interrupted".to_string(),
            ..TurnMeasure::default()
        });
        match event.kind.as_str() {
            "turn_start" => {
                starts.insert(event.turn_seq, event.ts_ms);
            }
            "turn_end" => {
                turn.wall_ms = starts
                    .get(&event.turn_seq)
                    .map(|start| event.ts_ms.saturating_sub(*start));
                let payload = payload(event);
                // A loop that turns a provider failure into an error message
                // ends the turn cleanly: the failure is then the last answer.
                let kind = payload
                    .get("kind")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| unanswered_failure.remove(&event.turn_seq));
                turn.outcome = match kind {
                    Some(kind) => format!("error ({})", tool_label(&kind)),
                    None if payload.get("outcome").and_then(Value::as_str) == Some("cancelled") => {
                        "interrupted".to_string()
                    }
                    None => "ok".to_string(),
                };
            }
            "llm_request" => turn.provider_calls += 1,
            "llm_response" => {
                let response = payload(event);
                if response.get("finish").and_then(Value::as_str) == Some("error") {
                    measures.provider_failures += 1;
                    let kind = response
                        .get("error_kind")
                        .and_then(|kind| {
                            serde_json::from_value::<kaji_providers::errors::ProviderError>(
                                kind.clone(),
                            )
                            .ok()
                        })
                        .map_or_else(
                            || "provider".to_string(),
                            |error| error.kind().as_str().to_string(),
                        );
                    unanswered_failure.insert(event.turn_seq, kind);
                } else {
                    unanswered_failure.remove(&event.turn_seq);
                }
            }
            "model_route" => {
                let route = payload(event);
                let field = |name: &str| {
                    route
                        .get(name)
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string()
                };
                *routes.entry((field("tier"), field("model"))).or_insert(0) += 1;
            }
            "message" => {
                let Ok(message) = serde_json::from_str::<Message>(&event.payload_json) else {
                    continue;
                };
                for content in &message.content {
                    match content {
                        MessageContent::ToolRequest(request) => {
                            let name = request
                                .tool_call
                                .as_ref()
                                .map(|call| tool_label(&call.name))
                                .unwrap_or_else(|_| "<unparsed tool call>".to_string());
                            tool_of_call.insert(request.id.clone(), name.clone());
                            let tool = tools.entry(name.clone()).or_insert_with(|| ToolMeasure {
                                tool: name,
                                ..ToolMeasure::default()
                            });
                            tool.calls += 1;
                            turn.tool_calls += 1;
                        }
                        MessageContent::ToolResponse(response) => {
                            let failed = match &response.tool_result {
                                Err(_) => true,
                                Ok(result) => {
                                    result.is_error == Some(true) && !was_interrupted(result)
                                }
                            };
                            if failed {
                                let name = tool_of_call
                                    .get(&response.id)
                                    .cloned()
                                    .unwrap_or_else(|| "<unknown tool>".to_string());
                                tools
                                    .entry(name.clone())
                                    .or_insert_with(|| ToolMeasure {
                                        tool: name,
                                        ..ToolMeasure::default()
                                    })
                                    .failures += 1;
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    let turns: Vec<TurnMeasure> = turns
        .into_values()
        .filter(|turn| starts.contains_key(&turn.turn))
        .collect();
    let mut walls: Vec<i64> = turns.iter().filter_map(|turn| turn.wall_ms).collect();
    walls.sort_unstable();
    measures.turns = turns.len();
    measures.turns_failed = turns
        .iter()
        .filter(|turn| turn.outcome.starts_with("error"))
        .count();
    measures.turns_interrupted = turns
        .iter()
        .filter(|turn| turn.outcome == "interrupted")
        .count();
    measures.wall_ms_total = walls.iter().sum();
    measures.wall_ms_median = walls.get(walls.len() / 2).copied();
    measures.wall_ms_max = walls.last().copied();
    measures.provider_calls = turns.iter().map(|turn| turn.provider_calls).sum();
    measures.tools = tools.into_values().collect();
    measures.tool_calls = measures.tools.iter().map(|tool| tool.calls).sum();
    measures.tool_failures = measures.tools.iter().map(|tool| tool.failures).sum();
    measures.cascade = routes
        .into_iter()
        .map(|((tier, model), calls)| RouteMeasure { tier, model, calls })
        .collect();
    measures.time_to_first_token = "not recorded per session".to_string();
    measures.turn_detail = turns.into_iter().rev().take(TURNS_SHOWN).rev().collect();
    measures
}

async fn latest_session_id(sessions: &SessionManager) -> Result<Option<String>> {
    let mut all = sessions.list_sessions().await?;
    all.sort_by_key(|session| std::cmp::Reverse(session.updated_at));
    Ok(all.into_iter().next().map(|session| session.id))
}

async fn session_measures(sessions: &SessionManager, session_id: &str) -> Result<SessionMeasures> {
    let session = sessions.get_session(session_id, false).await?;
    let events = sessions.events_for_session(session_id).await?;
    let mut measures = measure_events(&events);
    let usage = &session.accumulated_usage;
    measures.session_id = session.id.clone();
    measures.created_at = Some(session.created_at);
    measures.updated_at = Some(session.updated_at);
    measures.provider = session.provider_name.clone();
    measures.model = session
        .model_config
        .as_ref()
        .map(|config| config.model_name.clone());
    measures.tokens = Tokens {
        input: i64::from(usage.input_tokens.unwrap_or(0)),
        output: i64::from(usage.output_tokens.unwrap_or(0)),
        cache_read: i64::from(usage.cache_read_input_tokens.unwrap_or(0)),
        cache_write: i64::from(usage.cache_write_input_tokens.unwrap_or(0)),
    };
    measures.cost_usd = session.accumulated_cost;
    Ok(measures)
}

/// Builds the report. `sessions` is `None` when the session store could not
/// be opened; the report still holds everything else.
#[allow(clippy::disallowed_methods)] // journal timestamps, outside the prompt
pub async fn build(
    config: &Config,
    sessions: Option<&SessionManager>,
    journal: &Path,
    options: &ReportOptions,
    doctor: Vec<DoctorLine>,
) -> Report {
    let explicit_session = options.session_id.is_some();
    let (session, session_note) = match sessions {
        None => (None, Some("session store unavailable".to_string())),
        Some(sessions) => {
            let id = match &options.session_id {
                Some(id) => Ok(Some(id.clone())),
                None => latest_session_id(sessions).await,
            };
            match id {
                Ok(Some(id)) => match session_measures(sessions, &id).await {
                    Ok(measures) => (Some(measures), None),
                    Err(error) => (None, Some(format!("session {id} unreadable: {error}"))),
                },
                Ok(None) => (None, Some("no session recorded yet".to_string())),
                Err(error) => (None, Some(format!("session store unreadable: {error}"))),
            }
        }
    };

    let window = options
        .last
        .or((!explicit_session).then_some(DEFAULT_WINDOW));
    let cutoff = window.and_then(|window| {
        chrono::Duration::from_std(window)
            .ok()
            .map(|window| Utc::now() - window)
    });
    let session_id = options
        .session_id
        .clone()
        .or_else(|| session.as_ref().map(|measures| measures.session_id.clone()));
    let entries = select_errors(
        read_entries(journal),
        session_id.as_deref(),
        explicit_session,
        cutoff,
    );
    let scope = match (explicit_session, window) {
        (true, Some(window)) => format!(
            "session {} and errors outside any session, last {}",
            session_id.as_deref().unwrap_or("?"),
            describe(window)
        ),
        (true, None) => format!(
            "session {} and errors outside any session",
            session_id.as_deref().unwrap_or("?")
        ),
        (false, Some(window)) => format!("every session, last {}", describe(window)),
        (false, None) => "every session".to_string(),
    };

    Report {
        schema_version: SCHEMA_VERSION,
        generated_at: Utc::now(),
        environment: Environment {
            kaji_version: env!("CARGO_PKG_VERSION").to_string(),
            commit: super::commit().to_string(),
            os: std::env::consts::OS.to_string(),
            os_version: sys_info::os_release().unwrap_or_else(|_| "unknown".to_string()),
            arch: std::env::consts::ARCH.to_string(),
            default_loop: default_loop(),
        },
        config: config_summary(config),
        errors: error_summary(&entries, scope),
        session,
        session_note,
        doctor,
    }
}

fn describe(window: Duration) -> String {
    let secs = window.as_secs();
    match secs {
        s if s % 86_400 == 0 && s > 0 => format!("{} d", s / 86_400),
        s if s % 3600 == 0 && s > 0 => format!("{} h", s / 3600),
        s if s % 60 == 0 && s > 0 => format!("{} min", s / 60),
        s => format!("{s} s"),
    }
}

/// `24h`, `30m`, `7d`, `90s`, `2w`.
pub fn parse_window(text: &str) -> Result<Duration> {
    let text = text.trim();
    let split = text
        .find(|c: char| !c.is_ascii_digit())
        .ok_or_else(|| anyhow::anyhow!("`{text}` needs a unit: s, m, h, d or w (e.g. 24h)"))?;
    let (number, unit) = text.split_at(split);
    let number: u64 = number
        .parse()
        .map_err(|_| anyhow::anyhow!("`{text}` does not start with a number (e.g. 24h)"))?;
    let seconds = match unit {
        "s" => 1,
        "m" | "min" => 60,
        "h" => 3600,
        "d" => 86_400,
        "w" => 7 * 86_400,
        _ => anyhow::bail!("`{unit}` is not a unit: use s, m, h, d or w (e.g. 24h)"),
    };
    Ok(Duration::from_secs(number.saturating_mul(seconds)))
}

fn cell(text: &str) -> String {
    text.replace('|', "\\|").replace(['\n', '\r'], " ")
}

fn thousands(n: i64) -> String {
    let digits = n.unsigned_abs().to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    if n < 0 {
        format!("-{out}")
    } else {
        out
    }
}

fn seconds(ms: i64) -> String {
    format!("{:.1} s", ms as f64 / 1000.0)
}

fn context_line(context: &serde_json::Map<String, Value>) -> String {
    context
        .iter()
        .filter(|(key, _)| key.as_str() != "backtrace")
        .map(|(key, value)| match value {
            Value::String(text) => format!("{key}={text}"),
            other => format!("{key}={other}"),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

impl Report {
    pub fn to_markdown(&self) -> String {
        let mut out = Vec::new();
        let env = &self.environment;
        out.push("# kaji diagnostic report".to_string());
        out.push(String::new());
        out.push(format!(
            "Generated {} · kaji {} (commit {}) · {} {} {}",
            self.generated_at.format("%Y-%m-%d %H:%M:%S UTC"),
            env.kaji_version,
            env.commit,
            env.os,
            env.os_version,
            env.arch
        ));
        out.push(String::new());

        out.push("## Environment".to_string());
        out.push(String::new());
        out.push("| Item | Value |".to_string());
        out.push("|---|---|".to_string());
        for (item, value) in [
            ("kaji", env.kaji_version.as_str()),
            ("Commit", env.commit.as_str()),
            ("OS", &format!("{} {}", env.os, env.os_version)),
            ("Architecture", env.arch.as_str()),
            ("Default agent loop", env.default_loop.as_str()),
        ] {
            out.push(format!("| {item} | {} |", cell(value)));
        }
        out.push(String::new());

        let config = &self.config;
        let none = |value: &Option<String>| value.clone().unwrap_or_else(|| "not set".to_string());
        let list = |values: &[String]| {
            if values.is_empty() {
                "none".to_string()
            } else {
                values.join(", ")
            }
        };
        out.push("## Configuration".to_string());
        out.push(String::new());
        out.push("| Setting | Value |".to_string());
        out.push("|---|---|".to_string());
        for (item, value) in [
            ("Config file", config.config_file.clone()),
            ("Team file", config.team_file.clone()),
            ("Provider", none(&config.provider)),
            ("Model", none(&config.model)),
            ("Mode", none(&config.mode)),
            ("Extensions", list(&config.extensions)),
            ("Connectors", list(&config.connectors)),
            ("Telemetry content", config.telemetry_content.clone()),
        ] {
            out.push(format!("| {item} | {} |", cell(&value)));
        }
        out.push(String::new());

        let errors = &self.errors;
        out.push(format!("## Errors ({})", errors.scope));
        out.push(String::new());
        if errors.counts.is_empty() {
            out.push("No error journaled in this scope.".to_string());
            out.push(String::new());
        } else {
            out.push("| Category | Count |".to_string());
            out.push("|---|---|".to_string());
            for (category, count) in &errors.counts {
                out.push(format!("| {} | {count} |", category.as_str()));
            }
            out.push(String::new());
            for category in Category::ALL {
                let of_category: Vec<&ReportedError> = errors
                    .recent
                    .iter()
                    .filter(|error| error.category == category)
                    .collect();
                if of_category.is_empty() {
                    continue;
                }
                out.push(format!(
                    "### {} (latest {})",
                    category.as_str(),
                    of_category.len()
                ));
                out.push(String::new());
                out.push("| Time (UTC) | Session | Loop | What | Details |".to_string());
                out.push("|---|---|---|---|---|".to_string());
                for error in &of_category {
                    out.push(format!(
                        "| {} | {} | {} | {} | {} |",
                        error.ts.format("%Y-%m-%d %H:%M:%S"),
                        cell(error.session_id.as_deref().unwrap_or("-")),
                        cell(error.agent_loop.as_deref().unwrap_or("-")),
                        cell(&error.message),
                        cell(&context_line(&error.context))
                    ));
                }
                out.push(String::new());
                for error in &of_category {
                    if let Some(Value::String(backtrace)) = error.context.get("backtrace") {
                        out.push(format!(
                            "<details><summary>Backtrace, {}</summary>",
                            error.ts.format("%Y-%m-%d %H:%M:%S")
                        ));
                        out.push(String::new());
                        out.push("```".to_string());
                        out.push(backtrace.replace("```", "'''"));
                        out.push("```".to_string());
                        out.push(String::new());
                        out.push("</details>".to_string());
                        out.push(String::new());
                    }
                }
            }
        }

        match &self.session {
            None => {
                out.push("## Measures".to_string());
                out.push(String::new());
                out.push(
                    self.session_note
                        .clone()
                        .unwrap_or_else(|| "no session".to_string()),
                );
                out.push(String::new());
            }
            Some(session) => out.extend(session_markdown(session)),
        }

        out.push("## kaji doctor (offline)".to_string());
        out.push(String::new());
        if self.doctor.is_empty() {
            out.push("Not run.".to_string());
        } else {
            out.push("| Status | Check | Detail |".to_string());
            out.push("|---|---|---|".to_string());
            for line in &self.doctor {
                let detail = match &line.fix {
                    Some(fix) => format!("{} · fix: {fix}", line.detail),
                    None => line.detail.clone(),
                };
                out.push(format!(
                    "| {} | {} | {} |",
                    cell(&line.status),
                    cell(&line.item),
                    cell(&detail)
                ));
            }
        }
        out.push(String::new());
        out.push("---".to_string());
        out.push(
            "This report holds no prompt, model reply, file content or tool argument. \
             Secrets, URLs, host names, the home directory and the user name are replaced \
             before it is written."
                .to_string(),
        );
        out.push(String::new());
        out.join("\n")
    }

    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}

fn session_markdown(session: &SessionMeasures) -> Vec<String> {
    let mut out = vec![format!("## Measures, session {}", session.session_id)];
    out.push(String::new());
    out.push("| Measure | Value |".to_string());
    out.push("|---|---|".to_string());
    let wall = match (session.wall_ms_median, session.wall_ms_max) {
        (Some(median), Some(max)) => format!(
            "median {}, max {}, total {}",
            seconds(median),
            seconds(max),
            seconds(session.wall_ms_total)
        ),
        _ => "no finished turn".to_string(),
    };
    let rows = [
        (
            "Provider / model",
            format!(
                "{} / {}",
                session.provider.as_deref().unwrap_or("?"),
                session.model.as_deref().unwrap_or("?")
            ),
        ),
        (
            "Turns",
            format!(
                "{} ({} failed, {} interrupted)",
                session.turns, session.turns_failed, session.turns_interrupted
            ),
        ),
        ("Wall time per turn", wall),
        (
            "Provider calls",
            format!(
                "{} ({} failed)",
                session.provider_calls, session.provider_failures
            ),
        ),
        (
            "Tool calls",
            format!("{} ({} failed)", session.tool_calls, session.tool_failures),
        ),
        (
            "Tokens in / out",
            format!(
                "{} / {}",
                thousands(session.tokens.input),
                thousands(session.tokens.output)
            ),
        ),
        (
            "Cache read / write",
            format!(
                "{} / {}",
                thousands(session.tokens.cache_read),
                thousands(session.tokens.cache_write)
            ),
        ),
        (
            "Cost",
            session
                .cost_usd
                .map(|cost| format!("${cost:.4}"))
                .unwrap_or_else(|| "n/a".to_string()),
        ),
        ("Time to first token", session.time_to_first_token.clone()),
    ];
    for (item, value) in rows {
        out.push(format!("| {item} | {} |", cell(&value)));
    }
    out.push(String::new());

    if !session.tools.is_empty() {
        out.push("### Tools".to_string());
        out.push(String::new());
        out.push("| Tool | Calls | Failures |".to_string());
        out.push("|---|---|---|".to_string());
        for tool in &session.tools {
            out.push(format!(
                "| {} | {} | {} |",
                cell(&tool.tool),
                tool.calls,
                tool.failures
            ));
        }
        out.push(String::new());
    }
    if !session.cascade.is_empty() {
        out.push("### Cascade routing".to_string());
        out.push(String::new());
        out.push("| Tier | Model | Calls |".to_string());
        out.push("|---|---|---|".to_string());
        for route in &session.cascade {
            out.push(format!(
                "| {} | {} | {} |",
                cell(&route.tier),
                cell(&route.model),
                route.calls
            ));
        }
        out.push(String::new());
    }
    if !session.turn_detail.is_empty() {
        out.push("### Turns".to_string());
        out.push(String::new());
        out.push("| Turn | Wall time | Provider calls | Tool calls | Outcome |".to_string());
        out.push("|---|---|---|---|---|".to_string());
        for turn in &session.turn_detail {
            out.push(format!(
                "| {} | {} | {} | {} | {} |",
                turn.turn,
                turn.wall_ms.map(seconds).unwrap_or_else(|| "-".to_string()),
                turn.provider_calls,
                turn.tool_calls,
                cell(&turn.outcome)
            ));
        }
        out.push(String::new());
    }
    out
}

fn scrub_json(value: Value, redactor: &Redactor) -> Value {
    match value {
        Value::String(text) => Value::String(redactor.apply(&text)),
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(|item| scrub_json(item, redactor))
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, value)| (key, scrub_json(value, redactor)))
                .collect(),
        ),
        other => other,
    }
}

/// The rendered report, scrubbed for the machine it was written on and the
/// connectors `config` declares.
pub struct Rendered {
    pub markdown: String,
    pub json: Value,
}

pub fn render(report: &Report, redactor: &Redactor) -> Rendered {
    Rendered {
        markdown: redactor.apply(&report.to_markdown()),
        json: scrub_json(report.to_json(), redactor),
    }
}

/// Where the report goes when `--output` is not given.
#[allow(clippy::disallowed_methods)] // journal timestamps, outside the prompt
pub fn default_output() -> PathBuf {
    crate::config::paths::Paths::in_state_dir("reports").join(format!(
        "kaji-report-{}.md",
        Utc::now().format("%Y%m%d-%H%M%S")
    ))
}

/// Writes the Markdown to `output` (and the JSON twin next to it, same
/// name with `.json`), returning the absolute paths written.
pub fn write(rendered: &Rendered, output: &Path, json: bool) -> Result<Vec<PathBuf>> {
    if let Some(dir) = output.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(output, &rendered.markdown)?;
    let mut written = vec![std::path::absolute(output)?];
    if json {
        let twin = output.with_extension("json");
        std::fs::write(&twin, serde_json::to_string_pretty(&rendered.json)?)?;
        written.push(std::path::absolute(twin)?);
    }
    Ok(written)
}

#[cfg(test)]
mod tests;
