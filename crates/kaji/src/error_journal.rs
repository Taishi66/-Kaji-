//! A local, append-only journal of the failures kaji observes itself, read
//! back by `kaji report`.
//!
//! One JSON object per line under the state directory. Writing is synchronous
//! and never fails the caller: the journal is fed from a panic hook, from
//! `Drop`, and from code that runs before the session database or the
//! configuration could be opened, which is exactly when a report is needed.
//!
//! An entry never carries user content: the agent-loop categories are built
//! from structured fields (tool name, error class, status, duration), and the
//! few free-text messages (panic, configuration and command errors) go
//! through [`redact::sanitize`] before they reach the disk.

pub mod redact;
pub mod report;

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use chrono::{DateTime, Utc};
use futures::Stream;
use kaji_providers::errors::ProviderError;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::config::paths::Paths;
use crate::telemetry_metrics::AgentLoop;

const JOURNAL_DIR: &str = "journal";
const JOURNAL_FILE: &str = "errors.jsonl";
const ROTATED_FILE: &str = "errors.1.jsonl";
const MAX_JOURNAL_BYTES: u64 = 2 * 1024 * 1024;
const MESSAGE_MAX_CHARS: usize = 240;
const BACKTRACE_MAX_FRAMES: usize = 40;
const TOOL_NAME_MAX_CHARS: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Category {
    ProviderError,
    ToolFailure,
    PermissionRefusal,
    UserDenial,
    SandboxRefusal,
    ConnectorError,
    ConfigError,
    CommandError,
    Panic,
    StreamStall,
    CancelledTurn,
}

impl Category {
    pub const ALL: [Category; 11] = [
        Category::ProviderError,
        Category::ToolFailure,
        Category::PermissionRefusal,
        Category::UserDenial,
        Category::SandboxRefusal,
        Category::ConnectorError,
        Category::ConfigError,
        Category::CommandError,
        Category::Panic,
        Category::StreamStall,
        Category::CancelledTurn,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Category::ProviderError => "provider_error",
            Category::ToolFailure => "tool_failure",
            Category::PermissionRefusal => "permission_refusal",
            Category::UserDenial => "user_denial",
            Category::SandboxRefusal => "sandbox_refusal",
            Category::ConnectorError => "connector_error",
            Category::ConfigError => "config_error",
            Category::CommandError => "command_error",
            Category::Panic => "panic",
            Category::StreamStall => "stream_stall",
            Category::CancelledTurn => "cancelled_turn",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub ts: DateTime<Utc>,
    pub version: String,
    pub commit: String,
    pub os: String,
    pub arch: String,
    pub session_id: Option<String>,
    pub agent_loop: Option<String>,
    pub category: Category,
    pub message: String,
    #[serde(default)]
    pub context: Map<String, Value>,
}

/// The build's commit, when the build was given one (`KAJI_GIT_SHA`).
pub fn commit() -> &'static str {
    option_env!("KAJI_GIT_SHA").unwrap_or("unknown")
}

pub fn journal_path() -> PathBuf {
    #[cfg(test)]
    if let Some(path) = TEST_JOURNAL.with(|path| path.borrow().clone()) {
        return path;
    }
    Paths::in_state_dir(JOURNAL_DIR).join(JOURNAL_FILE)
}

#[cfg(test)]
thread_local! {
    static TEST_JOURNAL: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

/// Sends this thread's entries to a journal of their own until the guard
/// drops: session ids repeat across the test databases of one process.
#[cfg(test)]
pub fn redirect_for_test(journal: PathBuf) -> TestJournal {
    TEST_JOURNAL.with(|path| *path.borrow_mut() = Some(journal));
    TestJournal
}

#[cfg(test)]
pub struct TestJournal;

#[cfg(test)]
impl Drop for TestJournal {
    fn drop(&mut self) {
        TEST_JOURNAL.with(|path| *path.borrow_mut() = None);
    }
}

fn rotated_path(journal: &Path) -> PathBuf {
    journal.with_file_name(ROTATED_FILE)
}

/// The session and loop a turn's failures belong to, carried by the turn's
/// stream (see [`scoped`]). A replayed turn journals nothing: its failures
/// happened when it was recorded.
#[derive(Debug, Clone)]
pub struct Scope {
    pub session_id: Arc<str>,
    pub agent_loop: AgentLoop,
    pub replay: bool,
}

tokio::task_local! {
    static SCOPE: Scope;
}

fn current_scope() -> Option<Scope> {
    SCOPE.try_with(Scope::clone).ok()
}

/// Polls `stream` with `scope` installed, so that whatever the turn runs
/// while it is polled (provider call, tool dispatch, permission check)
/// journals its failures under the turn's session.
pub fn scoped<S: Stream>(scope: Scope, stream: S) -> Scoped<S> {
    Scoped {
        scope,
        inner: Box::pin(stream),
    }
}

pub struct Scoped<S> {
    scope: Scope,
    inner: std::pin::Pin<Box<S>>,
}

impl<S: Stream> Stream for Scoped<S> {
    type Item = S::Item;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Self::Item>> {
        let this = &mut *self;
        let inner = &mut this.inner;
        SCOPE.sync_scope(this.scope.clone(), || inner.as_mut().poll_next(cx))
    }
}

static PROVIDER_RETRIES: AtomicU64 = AtomicU64::new(0);
static PROVIDER_FAILED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Counts one provider retry, process-wide. A model call reads the counter
/// at its start and at its failure: the difference is its retry count
/// (approximate when several calls retry at once).
pub fn note_provider_retry() {
    PROVIDER_RETRIES.fetch_add(1, Ordering::Relaxed);
}

pub fn provider_retries() -> u64 {
    PROVIDER_RETRIES.load(Ordering::Relaxed)
}

/// A tool name as the model wrote it may be anything: only a plain
/// identifier is kept.
fn tool_label(tool: &str) -> String {
    let plain = !tool.is_empty()
        && tool.chars().count() <= TOOL_NAME_MAX_CHARS
        && tool
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':'));
    if plain {
        tool.to_string()
    } else {
        "<invalid tool name>".to_string()
    }
}

fn http_status_of(error: &ProviderError) -> Option<u16> {
    match error {
        ProviderError::RateLimitExceeded { .. } => Some(429),
        ProviderError::EndpointNotFound(_) => Some(404),
        ProviderError::CreditsExhausted { .. } => Some(402),
        ProviderError::Authentication(message)
        | ProviderError::ServerError(message)
        | ProviderError::RequestFailed(message)
        | ProviderError::ContextLengthExceeded(message) => status_in(message),
        _ => None,
    }
}

fn status_in(message: &str) -> Option<u16> {
    static STATUS: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let pattern = STATUS.get_or_init(|| {
        regex::Regex::new(
            r"(?i)\b(?:status(?: code)?:?|http)\s*\(?([1-5]\d\d)\b|\(([45]\d\d)(?:\)|\s+[a-z])",
        )
        .expect("static status pattern")
    });
    pattern
        .captures(message)
        .and_then(|captures| captures.get(1).or_else(|| captures.get(2)))
        .and_then(|status| status.as_str().parse().ok())
}

fn error_kind_of(error: &ProviderError) -> &'static str {
    if kaji_providers::http_status::is_model_not_found(error) {
        "model_not_found"
    } else {
        error.telemetry_type()
    }
}

fn is_stall(error: &ProviderError) -> bool {
    match error {
        ProviderError::NetworkError(message) => {
            kaji_providers::retry::as_stall(error).is_some()
                || message.contains("sent no reply")
                || message.contains("timed out")
        }
        _ => false,
    }
}

fn context(pairs: impl IntoIterator<Item = (&'static str, Value)>) -> Map<String, Value> {
    pairs
        .into_iter()
        .filter(|(_, value)| !value.is_null())
        .map(|(key, value)| (key.to_string(), value))
        .collect()
}

pub fn provider_error(
    agent_loop: AgentLoop,
    provider: &str,
    model: &str,
    error: &ProviderError,
    retries: u64,
) {
    PROVIDER_FAILED.store(true, Ordering::Relaxed);
    let kind = error_kind_of(error);
    let status = http_status_of(error);
    let category = if is_stall(error) {
        Category::StreamStall
    } else {
        Category::ProviderError
    };
    let message = match status {
        Some(status) => format!("{provider} answered {status} ({kind}) after {retries} retries"),
        None => format!("{provider} call failed ({kind}) after {retries} retries"),
    };
    record(
        category,
        Some(agent_loop),
        message,
        context([
            ("provider", Value::from(provider)),
            ("model", Value::from(model)),
            ("error_kind", Value::from(kind)),
            (
                "http_status",
                status.map(Value::from).unwrap_or(Value::Null),
            ),
            ("retries", Value::from(retries)),
        ]),
    );
}

pub fn tool_failure(agent_loop: AgentLoop, tool: &str, error_class: &str, duration: Duration) {
    let tool = tool_label(tool);
    let duration_ms = u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
    record(
        Category::ToolFailure,
        Some(agent_loop),
        format!("{tool} failed ({error_class}) after {duration_ms} ms"),
        context([
            ("tool", Value::from(tool.as_str())),
            ("error_class", Value::from(error_class)),
            ("duration_ms", Value::from(duration_ms)),
        ]),
    );
}

/// `rule_kind` names what refused the call (`hook`, `never_allow`,
/// `team_lock`, the inspector), never its arguments; `rule` is the matching
/// permission rule as the user or the team wrote it.
pub fn permission_refusal(
    agent_loop: Option<AgentLoop>,
    tool: &str,
    rule_kind: &str,
    rule: Option<&str>,
) {
    let tool = tool_label(tool);
    let message = match rule {
        Some(rule) => format!("{tool} refused by {rule_kind} rule {rule}"),
        None => format!("{tool} refused by {rule_kind}"),
    };
    record(
        Category::PermissionRefusal,
        agent_loop,
        message,
        context([
            ("tool", Value::from(tool.as_str())),
            ("rule_kind", Value::from(rule_kind)),
            ("rule", rule.map(Value::from).unwrap_or(Value::Null)),
        ]),
    );
}

/// Journals the user's answer to an approval prompt when it refused the
/// call; no rule was involved.
pub fn user_answer(agent_loop: AgentLoop, tool: &str, answer: &crate::permission::Permission) {
    use crate::permission::Permission;
    let decision = match answer {
        Permission::DenyOnce => "deny_once",
        Permission::AlwaysDeny => "always_deny",
        Permission::Cancel => "cancel",
        Permission::AllowOnce | Permission::AllowSession | Permission::AlwaysAllow => return,
    };
    let tool = tool_label(tool);
    record(
        Category::UserDenial,
        Some(agent_loop),
        format!("{tool} declined by the user ({decision})"),
        context([
            ("tool", Value::from(tool.as_str())),
            ("decision", Value::from(decision)),
        ]),
    );
}

pub fn sandbox_refusal(agent_loop: Option<AgentLoop>, tool: &str) {
    let tool = tool_label(tool);
    record(
        Category::SandboxRefusal,
        agent_loop,
        format!("{tool} refused by the sandbox"),
        context([("tool", Value::from(tool.as_str()))]),
    );
}

/// `failure` is `http` when the server answered `status`, otherwise the
/// transport failure (`timeout`, `connect`, `transport`).
pub fn connector_error(connector: &str, method: &str, status: Option<u16>, failure: &str) {
    let connector = redact::connector_placeholder(connector);
    let message = match status {
        Some(status) => format!("{connector} answered {status} to {method}"),
        None => format!("{connector} {method} failed ({failure})"),
    };
    record(
        Category::ConnectorError,
        None,
        message,
        context([
            ("connector", Value::from(connector.as_str())),
            ("method", Value::from(method)),
            (
                "http_status",
                status.map(Value::from).unwrap_or(Value::Null),
            ),
            ("failure", Value::from(failure)),
        ]),
    );
}

pub fn config_error(message: &str) {
    record(Category::ConfigError, None, message.to_string(), Map::new());
}

/// A command that failed after a provider error is explained by that entry;
/// its own message would repeat the provider's answer, which may quote the
/// request.
pub fn command_error(command: &str, message: &str) {
    if PROVIDER_FAILED.load(Ordering::Relaxed) {
        return;
    }
    record(
        Category::CommandError,
        None,
        message.to_string(),
        context([("command", Value::from(command))]),
    );
}

pub fn stream_stall(provider: &str, waited: Duration, retry: usize, retries: usize) {
    record(
        Category::StreamStall,
        None,
        format!(
            "{provider} sent nothing for {}s, retry {retry} of {retries}",
            waited.as_secs()
        ),
        context([
            ("provider", Value::from(provider)),
            ("waited_s", Value::from(waited.as_secs())),
            ("retry", Value::from(retry)),
            ("retries", Value::from(retries)),
        ]),
    );
}

/// `reason`: `cancelled` when the turn's cancellation token fired,
/// `dropped` when its stream was dropped before it ended.
pub fn cancelled_turn(agent_loop: AgentLoop, session_id: &str, reason: &str) {
    let scope = Scope {
        session_id: Arc::from(session_id),
        agent_loop,
        replay: false,
    };
    SCOPE.sync_scope(scope, || {
        record(
            Category::CancelledTurn,
            Some(agent_loop),
            format!("turn {reason}"),
            context([("reason", Value::from(reason))]),
        )
    });
}

pub fn panic(info: &std::panic::PanicHookInfo<'_>) {
    let payload = info.payload();
    let text = payload
        .downcast_ref::<&str>()
        .map(|text| text.to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "non-text panic payload".to_string());
    let location = info
        .location()
        .map(|location| format!("{}:{}", location.file(), location.line()));
    let backtrace = std::backtrace::Backtrace::force_capture().to_string();
    let frames: Vec<&str> = backtrace.lines().take(BACKTRACE_MAX_FRAMES * 2).collect();
    record(
        Category::Panic,
        None,
        redact::elide_quoted(&text),
        context([
            ("location", location.map(Value::from).unwrap_or(Value::Null)),
            (
                "thread",
                Value::from(std::thread::current().name().unwrap_or("unnamed")),
            ),
            ("backtrace", Value::from(frames.join("\n"))),
        ]),
    );
}

#[allow(clippy::disallowed_methods)] // journal timestamps, outside the prompt
fn record(
    category: Category,
    agent_loop: Option<AgentLoop>,
    message: String,
    context: Map<String, Value>,
) {
    let scope = current_scope();
    if scope.as_ref().is_some_and(|scope| scope.replay) {
        return;
    }
    let agent_loop = agent_loop.or_else(|| scope.as_ref().map(|scope| scope.agent_loop));
    let entry = Entry {
        ts: Utc::now(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        commit: commit().to_string(),
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        session_id: scope.map(|scope| scope.session_id.to_string()),
        agent_loop: agent_loop.map(|agent_loop| agent_loop.as_str().to_string()),
        category,
        message: redact::bounded(&redact::sanitize(&message), MESSAGE_MAX_CHARS),
        context: context
            .into_iter()
            .map(|(key, value)| (key, sanitize_value(value)))
            .collect(),
    };
    let _ = append(&journal_path(), &entry);
}

fn sanitize_value(value: Value) -> Value {
    match value {
        Value::String(text) => Value::String(redact::sanitize(&text)),
        other => other,
    }
}

pub fn append(journal: &Path, entry: &Entry) -> std::io::Result<()> {
    if let Some(dir) = journal.parent() {
        std::fs::create_dir_all(dir)?;
    }
    if std::fs::metadata(journal).is_ok_and(|meta| meta.len() > MAX_JOURNAL_BYTES) {
        std::fs::rename(journal, rotated_path(journal))?;
    }
    let mut line = serde_json::to_string(entry).map_err(std::io::Error::other)?;
    line.push('\n');
    let mut file = OpenOptions::new().create(true).append(true).open(journal)?;
    file.write_all(line.as_bytes())
}

/// Every readable entry of `journal` and of its rotated predecessor, oldest
/// first. A line that does not parse is skipped.
pub fn read_entries(journal: &Path) -> Vec<Entry> {
    let mut entries: Vec<Entry> = [rotated_path(journal), journal.to_path_buf()]
        .iter()
        .filter_map(|path| std::fs::read_to_string(path).ok())
        .flat_map(|content| {
            content
                .lines()
                .filter_map(|line| serde_json::from_str::<Entry>(line).ok())
                .collect::<Vec<_>>()
        })
        .collect();
    entries.sort_by_key(|entry| entry.ts);
    entries
}

#[cfg(test)]
mod tests;
