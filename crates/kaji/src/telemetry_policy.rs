//! What kaji may put in exported OpenTelemetry data: the single switch for
//! conversation content.

/// The one switch for prompts, responses, tool arguments and tool results in
/// OTLP export (span attributes, span events and log records). Off unless set
/// to `true`.
pub const CAPTURE_MESSAGE_CONTENT_ENV: &str = "OTEL_INSTRUMENTATION_GENAI_CAPTURE_MESSAGE_CONTENT";

pub fn capture_message_content() -> bool {
    std::env::var(CAPTURE_MESSAGE_CONTENT_ENV).is_ok_and(|value| value.eq_ignore_ascii_case("true"))
}
