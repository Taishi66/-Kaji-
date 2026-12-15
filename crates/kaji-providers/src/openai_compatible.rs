use crate::conversation::token_usage::{CostSource, ProviderUsage};
use crate::images::ImageFormat;
use anyhow::Error;
use async_stream::try_stream;
use bytes::Bytes;
use futures::{Stream, TryStreamExt};
use reqwest::Response;
#[cfg(test)]
use reqwest::StatusCode;
use serde_json::Value;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;
use tokio::pin;
use tokio_stream::StreamExt;
use tokio_util::codec::{FramedRead, LinesCodec};
use tokio_util::io::StreamReader;

use super::api_client::ApiClient;
use super::base::{stream_from_single_message, MessageStream, Provider};
use super::retry::ProviderRetry;
use crate::conversation::message::Message;
use crate::errors::ProviderError;
use crate::formats::openai::{
    create_request, create_request_for_model_with_options, get_cost, get_usage,
    response_to_message, response_to_streaming_message, OpenAiFormatOptions,
};
use crate::formats::openai_responses::responses_api_to_streaming_message;
use crate::model::ModelConfig;
use crate::request_log::{start_log, LoggerHandleExt, RequestLogHandle};
use rmcp::model::Tool;

pub struct OpenAiCompatibleProvider {
    name: String,
    /// Client targeted at the base URL (e.g. `https://api.x.ai/v1`)
    api_client: ApiClient,
    /// Path prefix prepended to `chat/completions` (e.g. `"deployments/{name}/"` for Azure).
    completions_prefix: String,
    supports_streaming: bool,
}

impl OpenAiCompatibleProvider {
    pub fn new(name: String, api_client: ApiClient, completions_prefix: String) -> Self {
        Self {
            name,
            api_client,
            completions_prefix,
            supports_streaming: true,
        }
    }

    pub fn with_supports_streaming(mut self, supports_streaming: bool) -> Self {
        self.supports_streaming = supports_streaming;
        self
    }

    #[allow(clippy::too_many_arguments)]
    fn build_request_for_model(
        &self,
        model_config: &ModelConfig,
        wire_model: &str,
        capability_model: &str,
        system: &str,
        messages: &[Message],
        tools: &[Tool],
        for_streaming: bool,
    ) -> Result<Value, ProviderError> {
        create_request_for_model_with_options(
            model_config,
            wire_model,
            capability_model,
            system,
            messages,
            tools,
            &ImageFormat::OpenAi,
            for_streaming,
            OpenAiFormatOptions {
                preserve_thinking_context: true,
                ..Default::default()
            },
        )
        .map_err(|e| ProviderError::RequestFailed(format!("Failed to create request: {}", e)))
    }

    pub async fn stream_for_model(
        &self,
        model_config: &ModelConfig,
        wire_model: &str,
        capability_model: &str,
        system: &str,
        messages: &[Message],
        tools: &[Tool],
    ) -> Result<MessageStream, ProviderError> {
        let payload = self.build_request_for_model(
            model_config,
            wire_model,
            capability_model,
            system,
            messages,
            tools,
            self.supports_streaming,
        )?;
        self.stream_payload(model_config, payload).await
    }

    async fn stream_payload(
        &self,
        model_config: &ModelConfig,
        payload: Value,
    ) -> Result<MessageStream, ProviderError> {
        let mut log = start_log(model_config, &payload)?;
        let path = format!("{}chat/completions", self.completions_prefix);
        let response = self
            .with_retry(|| async {
                handle_status(
                    self.api_client
                        .request(&path)
                        .model_headers(model_config)?
                        .streaming(self.supports_streaming)
                        .response_post(&payload)
                        .await?,
                )
                .await
            })
            .await
            .inspect_err(|e| {
                let _ = log.error(e);
            })?;
        if self.supports_streaming {
            stream_openai_compat(response, log)
        } else {
            let json = response.json().await.map_err(|e| {
                ProviderError::RequestFailed(format!("Failed to parse JSON: {}", e))
            })?;
            let message = response_to_message(&json).map_err(|e| {
                ProviderError::RequestFailed(format!("Failed to parse message: {}", e))
            })?;
            let usage_json = json.get("usage").unwrap_or(&Value::Null);
            let usage_data = get_usage(usage_json);
            let mut usage = ProviderUsage::new(model_config.model_name.clone(), usage_data);
            if let Some(cost) = get_cost(usage_json) {
                usage = usage.with_cost(cost, CostSource::ProviderReported);
            }
            log.write(
                &serde_json::to_value(&message).unwrap_or_default(),
                Some(&usage.usage),
            )?;
            Ok(stream_from_single_message(message, usage))
        }
    }

    fn build_request(
        &self,
        model_config: &ModelConfig,
        system: &str,
        messages: &[Message],
        tools: &[Tool],
        for_streaming: bool,
    ) -> Result<Value, ProviderError> {
        create_request(
            model_config,
            system,
            messages,
            tools,
            &ImageFormat::OpenAi,
            for_streaming,
        )
        .map_err(|e| ProviderError::RequestFailed(format!("Failed to create request: {}", e)))
    }
}

#[async_trait::async_trait]
impl Provider for OpenAiCompatibleProvider {
    fn get_name(&self) -> &str {
        &self.name
    }

    async fn refresh_credentials(&self) -> Result<(), ProviderError> {
        self.api_client
            .refresh_credentials()
            .await
            .map_err(|error| ProviderError::Authentication(error.to_string()))
    }

    async fn fetch_supported_models(&self) -> Result<Vec<String>, ProviderError> {
        let response = self
            .api_client
            .response_get("models")
            .await
            .map_err(|e| ProviderError::RequestFailed(e.to_string()))?;
        let json = handle_response_openai_compat(response).await?;

        if let Some(err_obj) = json.get("error") {
            let msg = err_obj
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown error");
            return Err(ProviderError::Authentication(msg.to_string()));
        }

        let arr = json.get("data").and_then(|v| v.as_array()).ok_or_else(|| {
            ProviderError::RequestFailed("Missing 'data' array in models response".to_string())
        })?;
        let mut models: Vec<String> = arr
            .iter()
            .filter_map(|m| m.get("id").and_then(|v| v.as_str()).map(str::to_string))
            .collect();
        models.sort();
        Ok(models)
    }

    async fn stream(
        &self,
        model_config: &ModelConfig,
        system: &str,
        messages: &[Message],
        tools: &[Tool],
    ) -> Result<MessageStream, ProviderError> {
        let payload = self.build_request(
            model_config,
            system,
            messages,
            tools,
            self.supports_streaming,
        )?;
        self.stream_payload(model_config, payload).await
    }
}

// Re-exported from the dedicated `http_status` module — these helpers are
// format-agnostic and used across all provider families.
pub use super::http_status::{
    handle_response, handle_status, map_http_error_to_provider_error, sanitize_url,
};

// Legacy alias kept for callers that haven't migrated their import path yet.
pub use super::http_status::handle_response as handle_response_openai_compat;

/// Default wait for the first bytes of a streaming response, headers included.
/// Bounds a provider that accepts the connection and then stays silent, so the
/// retry machinery replays the request instead of waiting out the whole client
/// timeout. Once data flows, the response is no longer bound by it.
pub const DEFAULT_FIRST_BYTE_TIMEOUT_SECS: u64 = 60;

/// How long a streaming request may stay silent, and what to tell the user
/// when it does.
#[derive(Clone, Copy, Debug)]
pub struct FirstByteTimeout {
    pub duration: Duration,
    /// The variable that sets `duration`, named when the provider stays silent.
    pub setting: &'static str,
}

/// `KAJI_FIRST_BYTE_TIMEOUT` (seconds), shared by every streaming provider
/// without a setting of its own.
pub fn first_byte_timeout() -> FirstByteTimeout {
    let secs = std::env::var("KAJI_FIRST_BYTE_TIMEOUT")
        .ok()
        .and_then(|value| value.parse().ok())
        .filter(|secs| *secs > 0)
        .unwrap_or(DEFAULT_FIRST_BYTE_TIMEOUT_SECS);
    FirstByteTimeout {
        duration: Duration::from_secs(secs),
        setting: "KAJI_FIRST_BYTE_TIMEOUT",
    }
}

/// A streaming response whose first body chunk has already been read.
pub struct PrefetchedResponse {
    first_chunk: Option<Bytes>,
    response: Response,
}

/// Sends a streaming request and waits for its first body chunk within
/// `timeout`. A silent provider surfaces as a retryable network error.
pub async fn send_streaming(
    timeout: FirstByteTimeout,
    request: impl Future<Output = Result<Response, ProviderError>>,
) -> Result<PrefetchedResponse, ProviderError> {
    let first_chunk = async {
        let mut response = request.await?;
        let first_chunk = response.chunk().await.map_err(|e| {
            ProviderError::NetworkError(format!(
                "Connection closed before the provider sent any data: {e}"
            ))
        })?;
        Ok(PrefetchedResponse {
            first_chunk,
            response,
        })
    };
    tokio::time::timeout(timeout.duration, first_chunk)
        .await
        .unwrap_or_else(|_| {
            Err(crate::retry::stall_error(crate::retry::Stall {
                waited: timeout.duration,
                setting: timeout.setting,
            }))
        })
}

/// The retried send of a streaming request, each attempt bounded by
/// `KAJI_FIRST_BYTE_TIMEOUT`.
pub async fn retry_streaming<P, F, Fut>(
    provider: &P,
    send: F,
) -> Result<PrefetchedResponse, ProviderError>
where
    P: ProviderRetry + Sync,
    F: Fn() -> Fut + Send + Sync,
    Fut: Future<Output = Result<Response, ProviderError>> + Send,
{
    let timeout = first_byte_timeout();
    provider
        .with_retry(|| send_streaming(timeout, send()))
        .await
}

pub type ByteStream = Pin<Box<dyn Stream<Item = Result<Bytes, std::io::Error>> + Send>>;

pub struct StreamBody(ByteStream);

impl StreamBody {
    pub fn into_bytes_stream(self) -> ByteStream {
        self.0
    }
}

impl From<Response> for StreamBody {
    fn from(response: Response) -> Self {
        StreamBody(Box::pin(
            response.bytes_stream().map_err(std::io::Error::other),
        ))
    }
}

impl From<PrefetchedResponse> for StreamBody {
    fn from(prefetched: PrefetchedResponse) -> Self {
        let rest = prefetched
            .response
            .bytes_stream()
            .map_err(std::io::Error::other);
        StreamBody(Box::pin(
            futures::stream::iter(prefetched.first_chunk.map(Ok)).chain(rest),
        ))
    }
}

pub fn stream_openai_compat(
    response: impl Into<StreamBody>,
    mut log: Option<Box<dyn RequestLogHandle>>,
) -> Result<MessageStream, ProviderError> {
    let stream = response.into().0;

    Ok(Box::pin(try_stream! {
        let stream_reader = StreamReader::new(stream);
        let framed = FramedRead::new(stream_reader, LinesCodec::new())
            .map_err(Error::from);

        let message_stream = response_to_streaming_message(framed);
        pin!(message_stream);
        while let Some(message) = message_stream.next().await {
            let (message, usage) = message.map_err(|e|
                e.downcast::<ProviderError>()
                    .unwrap_or_else(ProviderError::stream_decode_error)
            )?;
            log.write(&message, usage.as_ref().map(|f| f.usage).as_ref())?;
            yield (message, usage);
        }
    }))
}

pub fn stream_responses_compat(
    response: impl Into<StreamBody>,
    mut log: Option<Box<dyn RequestLogHandle>>,
) -> Result<MessageStream, ProviderError> {
    let stream = response.into().0;

    Ok(Box::pin(try_stream! {
        let stream_reader = StreamReader::new(stream);
        let framed = FramedRead::new(stream_reader, LinesCodec::new())
            .map_err(Error::from);

        let message_stream = responses_api_to_streaming_message(framed);
        pin!(message_stream);
        while let Some(message) = message_stream.next().await {
            let (message, usage) = message.map_err(|e|
                e.downcast::<ProviderError>()
                    .unwrap_or_else(ProviderError::stream_decode_error)
            )?;
            log.write(&message, usage.as_ref().map(|f| f.usage).as_ref())?;
            yield (message, usage);
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ModelConfig;
    use serde_json::json;
    use test_case::test_case;

    fn timeout_of(secs: u64) -> FirstByteTimeout {
        FirstByteTimeout {
            duration: Duration::from_secs(secs),
            ..first_byte_timeout()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_provider_that_never_answers_fails_after_the_first_byte_timeout() {
        let silent = std::future::pending::<Result<Response, ProviderError>>();

        match send_streaming(timeout_of(5), silent).await {
            Err(ProviderError::NetworkError(message)) => {
                assert!(message.contains("sent nothing for 5s"), "{message}");
                assert!(message.contains("KAJI_FIRST_BYTE_TIMEOUT"), "{message}");
            }
            Err(other) => panic!("expected a retryable network error, got {other:?}"),
            Ok(_) => panic!("a silent provider must time out"),
        }
    }

    #[tokio::test]
    async fn the_prefetched_chunk_leads_the_streamed_body() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::any())
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_string("data: first\n"))
            .mount(&server)
            .await;
        let request = async {
            reqwest::get(server.uri())
                .await
                .map_err(|e| ProviderError::NetworkError(e.to_string()))
        };

        let prefetched = send_streaming(timeout_of(5), request).await.unwrap();
        let body: Vec<Bytes> = StreamBody::from(prefetched).0.try_collect().await.unwrap();

        assert_eq!(body.concat(), b"data: first\n");
    }

    #[test_case(
        StatusCode::PAYMENT_REQUIRED,
        Some(json!({"error": {"message": "Insufficient credits to complete this request"}})),
        "CreditsExhausted"
        ; "402 with payload"
    )]
    #[test_case(
        StatusCode::PAYMENT_REQUIRED,
        None,
        "CreditsExhausted"
        ; "402 without payload"
    )]
    #[test_case(
        StatusCode::TOO_MANY_REQUESTS,
        Some(json!({"error": {"message": "Rate limit exceeded"}})),
        "RateLimitExceeded"
        ; "429 rate limit"
    )]
    #[test_case(
        StatusCode::UNAUTHORIZED,
        None,
        "Authentication"
        ; "401 unauthorized"
    )]
    #[test_case(
        StatusCode::BAD_REQUEST,
        Some(json!({"error": {"message": "This request exceeds the maximum context length"}})),
        "ContextLengthExceeded"
        ; "400 context length"
    )]
    #[test_case(
        StatusCode::INTERNAL_SERVER_ERROR,
        None,
        "ServerError"
        ; "500 server error"
    )]
    #[test_case(
        StatusCode::NOT_FOUND,
        None,
        "RequestFailed"
        ; "404 not found"
    )]
    #[test_case(
        StatusCode::NOT_FOUND,
        Some(json!({"error": {"message": "model not available"}})),
        "RequestFailed"
        ; "404 with error payload"
    )]
    fn http_status_maps_to_expected_error(
        status: StatusCode,
        payload: Option<Value>,
        expected_variant: &str,
    ) {
        let err = map_http_error_to_provider_error(status, payload, "http://test/endpoint");
        let actual = err.telemetry_type();
        let expected_telemetry = match expected_variant {
            "CreditsExhausted" => "credits_exhausted",
            "RateLimitExceeded" => "rate_limited",
            "Authentication" => "authentication",
            "ContextLengthExceeded" => "context_length_exceeded",
            "ServerError" => "server_error",
            "RequestFailed" => "invalid_request",
            other => panic!("Unknown variant: {other}"),
        };
        assert_eq!(
            actual, expected_telemetry,
            "Expected {expected_variant}, got error: {err:?}"
        );
    }

    #[test]
    fn build_request_respects_non_streaming_mode() {
        let provider = OpenAiCompatibleProvider::new(
            "test".to_string(),
            ApiClient::new_with_tls(
                "http://localhost".to_string(),
                super::super::api_client::AuthMethod::NoAuth,
                None,
            )
            .unwrap(),
            String::new(),
        )
        .with_supports_streaming(false);

        let model = ModelConfig::new("test-model");
        let payload = provider
            .build_request(&model, "", &[], &[], provider.supports_streaming)
            .unwrap();

        assert_eq!(payload.get("stream"), None);
        assert_eq!(payload.get("stream_options"), None);
    }
}
