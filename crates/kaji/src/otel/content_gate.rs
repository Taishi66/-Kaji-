//! Keeps conversation content out of OTLP export unless
//! `OTEL_INSTRUMENTATION_GENAI_CAPTURE_MESSAGE_CONTENT=true`.
//!
//! The gate sits on the export side rather than at the instrumentation points:
//! the same spans also feed the Langfuse observer, which is a content-tracing
//! tool by design and keeps receiving the full fields.
//!
//! Spans keep only an allowlist of attributes (identifiers, model and tool
//! names, token counts, error types); their events and error descriptions,
//! which carry free text, are dropped. Log records keep severity, target,
//! callsite name and the session identifiers, never the message body or event
//! fields.

use crate::telemetry_policy::capture_message_content;
use opentelemetry::logs::{AnyValue, LogRecord, Logger, LoggerProvider, Severity};
use opentelemetry::trace::{SpanId, Status, TraceFlags, TraceId};
use opentelemetry::{InstrumentationScope, Key};
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::logs::{SdkLogRecord, SdkLogger, SdkLoggerProvider};
use opentelemetry_sdk::trace::{SpanData, SpanEvents, SpanExporter};
use opentelemetry_sdk::Resource;
use std::borrow::Cow;
use std::time::{Duration, SystemTime};

const EXPORTED_SPAN_ATTRIBUTES: &[&str] = &[
    "session.id",
    "session.agent_type",
    "session.user",
    "gen_ai.operation.name",
    "gen_ai.conversation.id",
    "gen_ai.provider.name",
    "gen_ai.request.model",
    "gen_ai.request.stream",
    "gen_ai.response.model",
    "gen_ai.tool.name",
    "gen_ai.tool.call.id",
    "error.type",
    "kaji.chat.purpose",
    "kaji.hook.event",
    "kaji.hook.plugin",
    "code.file.path",
    "code.module.name",
    "code.line.number",
    "thread.id",
    "thread.name",
    "level",
    "target",
    "busy_ns",
    "idle_ns",
];

const EXPORTED_SPAN_ATTRIBUTE_PREFIXES: &[&str] = &["gen_ai.usage."];

pub(super) const EXPORTED_LOG_ATTRIBUTES: &[&str] =
    &["session.id", "session.agent_type", "session.user"];

fn is_exported_span_attribute(key: &str) -> bool {
    EXPORTED_SPAN_ATTRIBUTES.contains(&key)
        || EXPORTED_SPAN_ATTRIBUTE_PREFIXES
            .iter()
            .any(|prefix| key.starts_with(prefix))
}

fn strip_content(span: &mut SpanData) {
    span.attributes
        .retain(|attribute| is_exported_span_attribute(attribute.key.as_str()));
    span.events = SpanEvents::default();
    if let Status::Error { description } = &mut span.status {
        *description = Cow::Borrowed("");
    }
}

#[derive(Debug)]
pub struct ContentGatedSpanExporter<E> {
    inner: E,
    capture_content: bool,
}

impl<E: SpanExporter> ContentGatedSpanExporter<E> {
    pub fn new(inner: E) -> Self {
        Self {
            inner,
            capture_content: capture_message_content(),
        }
    }
}

impl<E: SpanExporter> SpanExporter for ContentGatedSpanExporter<E> {
    async fn export(&self, mut batch: Vec<SpanData>) -> OTelSdkResult {
        if !self.capture_content {
            batch.iter_mut().for_each(strip_content);
        }
        self.inner.export(batch).await
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        self.inner.shutdown_with_timeout(timeout)
    }

    fn force_flush(&self) -> OTelSdkResult {
        self.inner.force_flush()
    }

    fn set_resource(&mut self, resource: &Resource) {
        self.inner.set_resource(resource);
    }
}

#[derive(Clone)]
pub struct ContentFreeLoggerProvider(pub SdkLoggerProvider);

impl LoggerProvider for ContentFreeLoggerProvider {
    type Logger = ContentFreeLogger;

    fn logger_with_scope(&self, scope: InstrumentationScope) -> ContentFreeLogger {
        ContentFreeLogger(self.0.logger_with_scope(scope))
    }
}

pub struct ContentFreeLogger(SdkLogger);

impl Logger for ContentFreeLogger {
    type LogRecord = ContentFreeLogRecord;

    fn create_log_record(&self) -> ContentFreeLogRecord {
        ContentFreeLogRecord(self.0.create_log_record())
    }

    fn emit(&self, record: ContentFreeLogRecord) {
        self.0.emit(record.0);
    }

    /// Repeats the level and target rule of the layer filter: the per-layer
    /// filter alone lets INFO through once the traces and metrics layers sit
    /// beside it under the global dispatcher.
    fn event_enabled(&self, level: Severity, target: &str, name: Option<&str>) -> bool {
        level >= Severity::Warn
            && target.starts_with("kaji")
            && self.0.event_enabled(level, target, name)
    }
}

pub struct ContentFreeLogRecord(SdkLogRecord);

impl LogRecord for ContentFreeLogRecord {
    fn set_event_name(&mut self, name: &'static str) {
        self.0.set_event_name(name);
    }

    fn set_target<T>(&mut self, target: T)
    where
        T: Into<Cow<'static, str>>,
    {
        self.0.set_target(target);
    }

    fn set_timestamp(&mut self, timestamp: SystemTime) {
        self.0.set_timestamp(timestamp);
    }

    fn set_observed_timestamp(&mut self, timestamp: SystemTime) {
        self.0.set_observed_timestamp(timestamp);
    }

    fn set_severity_text(&mut self, text: &'static str) {
        self.0.set_severity_text(text);
    }

    fn set_severity_number(&mut self, number: Severity) {
        self.0.set_severity_number(number);
    }

    fn set_body(&mut self, _body: AnyValue) {}

    fn add_attributes<I, K, V>(&mut self, attributes: I)
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<Key>,
        V: Into<AnyValue>,
    {
        for (key, value) in attributes {
            self.add_attribute(key, value);
        }
    }

    fn add_attribute<K, V>(&mut self, key: K, value: V)
    where
        K: Into<Key>,
        V: Into<AnyValue>,
    {
        let key = key.into();
        if EXPORTED_LOG_ATTRIBUTES.contains(&key.as_str()) {
            self.0.add_attribute(key, value);
        }
    }

    fn set_trace_context(
        &mut self,
        trace_id: TraceId,
        span_id: SpanId,
        trace_flags: Option<TraceFlags>,
    ) {
        self.0.set_trace_context(trace_id, span_id, trace_flags);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowlist_keeps_identifiers_and_counts_only() {
        for key in [
            "session.id",
            "gen_ai.tool.name",
            "gen_ai.usage.input_tokens",
            "gen_ai.usage.cache_read.input_tokens",
            "error.type",
        ] {
            assert!(is_exported_span_attribute(key), "{key}");
        }
        for key in [
            "user_message",
            "trace_input",
            "trace_output",
            "input",
            "output",
            "gen_ai.input.messages",
            "gen_ai.output.messages",
            "gen_ai.tool.call.arguments",
            "gen_ai.tool.call.result",
            "session.host",
            "error",
        ] {
            assert!(!is_exported_span_attribute(key), "{key}");
        }
    }
}
