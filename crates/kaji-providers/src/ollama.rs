use super::api_client::ApiClient;
use super::base::{ConfigKey, MessageStream, Provider, ProviderMetadata};
use super::openai_compatible::{
    first_byte_timeout_for, handle_status, send_streaming, FirstByteTimeout, StreamBody,
    FIRST_BYTE_TIMEOUT_SETTING,
};
use super::retry::{ProviderRetry, RetryConfig};
use crate::api_client::{AuthMethod, TlsConfig};
use crate::base::ProviderDescriptor;
use crate::conversation::message::Message;
use crate::conversation::token_usage::{ProviderUsage, Usage};
use crate::declarative::{DeclarativeProviderConfig, KeyResolver};
use crate::errors::ProviderError;
use crate::formats::ollama::{create_request, response_to_streaming_message_ollama};
use crate::images::ImageFormat;
use crate::model::ModelConfig;
use crate::request_log::{start_log, LoggerHandleExt, RequestLogHandle};
use anyhow::{Error, Result};
use async_stream::try_stream;
use async_trait::async_trait;
use futures::{Stream, TryStreamExt};
use reqwest::StatusCode;
use rmcp::model::Tool;
use serde_json::{json, Value};
use std::pin::Pin;
use std::time::Duration;
use tokio::pin;
use tokio_stream::StreamExt;
use tokio_util::codec::{FramedRead, LinesCodec};
use tokio_util::io::StreamReader;
use url::Url;

pub const OLLAMA_PROVIDER_NAME: &str = "ollama";
pub const OLLAMA_HOST: &str = "localhost";
pub const OLLAMA_TIMEOUT: u64 = 600;
pub const OLLAMA_DEFAULT_PORT: u16 = 11434;
pub const OLLAMA_DEFAULT_MODEL: &str = "qwen3";
pub const OLLAMA_KNOWN_MODELS: &[&str] = &[
    OLLAMA_DEFAULT_MODEL,
    "qwen3-vl",
    "qwen3-coder:30b",
    "qwen3-coder:480b-cloud",
];
pub const OLLAMA_DOC_URL: &str = "https://ollama.com/library";

// Ollama-specific retry config: large models can take 30-120s to load into memory,
// during which Ollama returns 500 errors. Use more retries with gradual backoff
// to wait for the model to become ready.
const OLLAMA_MAX_RETRIES: usize = 10;
const OLLAMA_INITIAL_RETRY_INTERVAL_MS: u64 = 2000;
const OLLAMA_BACKOFF_MULTIPLIER: f64 = 1.5;
const OLLAMA_MAX_RETRY_INTERVAL_MS: u64 = 15_000;

/// Provider settings resolved from `config::Config` at construction time.
///
/// All values that the Ollama provider reads out of the global config are
/// resolved once, up front, and carried here. This keeps the streaming hot
/// path free of config lookups and makes the provider's config dependencies
/// explicit at the construction boundary.
#[derive(Debug, Clone, serde::Serialize)]
pub struct OllamaOptions {
    /// Explicit context window override from `KAJI_INPUT_LIMIT`.
    /// `None` when unset, zero, or invalid; the model's context limit is then
    /// used as the fallback.
    pub input_limit: Option<usize>,
    /// Whether to keep `stream_options` in the request (`OLLAMA_STREAM_USAGE`,
    /// default `true`).
    pub stream_usage: bool,
    /// Per-chunk stream timeout in seconds, resolved from
    /// `OLLAMA_STREAM_TIMEOUT` > `KAJI_STREAM_TIMEOUT` > `OLLAMA_TIMEOUT` >
    /// default (120s).
    pub chunk_timeout_secs: u64,
    /// First-byte stream timeout in seconds, resolved from
    /// `OLLAMA_FIRST_BYTE_TIMEOUT` > `KAJI_FIRST_BYTE_TIMEOUT`. `None`: 300s for
    /// a server on this machine or a private network, 45s for any other.
    pub first_byte_timeout_secs: Option<u64>,
}

impl Default for OllamaOptions {
    fn default() -> Self {
        Self {
            input_limit: None,
            stream_usage: true,
            chunk_timeout_secs: OLLAMA_DEFAULT_CHUNK_TIMEOUT_SECS,
            first_byte_timeout_secs: None,
        }
    }
}

#[derive(serde::Serialize)]
pub struct OllamaProvider {
    #[serde(skip)]
    api_client: ApiClient,
    name: String,
    custom_models: Option<Vec<String>>,
    dynamic_models: Option<bool>,
    skip_canonical_filtering: bool,
    options: OllamaOptions,
    /// Context window the server applies to each model, as last read from
    /// `/api/ps` or `/api/show`.
    #[serde(skip)]
    context_windows: std::sync::Mutex<std::collections::HashMap<String, usize>>,
    /// Models whose window could not be learned: their limit is a guess.
    #[serde(skip)]
    provisional_windows: std::sync::Mutex<std::collections::HashSet<String>>,
}

/// Window assumed for a model whose window the server does not tell: the
/// smallest default `ollama serve` applies (4k, 32k or 256k depending on the
/// memory at hand). Underestimating only compacts early; overestimating lets
/// the server silently cut the prompt.
pub const OLLAMA_ASSUMED_CONTEXT_WINDOW: usize = 4_096;

pub struct OllamaProviderBuilder {
    api_client: ApiClient,
    name: String,
    custom_models: Option<Vec<String>>,
    dynamic_models: Option<bool>,
    skip_canonical_filtering: bool,
    options: OllamaOptions,
}

impl OllamaProviderBuilder {
    pub fn new(api_client: ApiClient) -> Self {
        Self {
            api_client,
            name: OLLAMA_PROVIDER_NAME.to_string(),
            custom_models: None,
            dynamic_models: None,
            skip_canonical_filtering: false,
            options: OllamaOptions::default(),
        }
    }

    pub fn api_client(mut self, api_client: ApiClient) -> Self {
        self.api_client = api_client;
        self
    }

    pub fn map_api_client(mut self, f: impl FnOnce(ApiClient) -> ApiClient) -> Self {
        self.api_client = f(self.api_client);
        self
    }

    pub fn try_map_api_client(
        mut self,
        f: impl FnOnce(ApiClient) -> Result<ApiClient>,
    ) -> Result<Self> {
        self.api_client = f(self.api_client)?;
        Ok(self)
    }

    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }

    pub fn custom_models(mut self, custom_models: Option<Vec<String>>) -> Self {
        self.custom_models = custom_models;
        self
    }

    pub fn dynamic_models(mut self, dynamic_models: Option<bool>) -> Self {
        self.dynamic_models = dynamic_models;
        self
    }

    pub fn skip_canonical_filtering(mut self, skip_canonical_filtering: bool) -> Self {
        self.skip_canonical_filtering = skip_canonical_filtering;
        self
    }

    pub fn options(mut self, options: OllamaOptions) -> Self {
        self.options = options;
        self
    }

    pub fn build(self) -> OllamaProvider {
        OllamaProvider {
            api_client: self.api_client,
            name: self.name,
            custom_models: self.custom_models,
            dynamic_models: self.dynamic_models,
            skip_canonical_filtering: self.skip_canonical_filtering,
            options: self.options,
            context_windows: Default::default(),
            provisional_windows: Default::default(),
        }
    }
}

impl OllamaProvider {
    pub fn new(
        api_client: ApiClient,
        name: String,
        skip_canonical_filtering: bool,
        options: OllamaOptions,
    ) -> Self {
        OllamaProviderBuilder::new(api_client)
            .name(name)
            .skip_canonical_filtering(skip_canonical_filtering)
            .options(options)
            .build()
    }

    pub fn with_options(mut self, options: OllamaOptions) -> Self {
        self.options = options;
        self
    }

    async fn fetch_models_from_api(&self) -> Result<Vec<String>, ProviderError> {
        fetch_ollama_model_names(&self.api_client)
            .await?
            .ok_or_else(|| ProviderError::RequestFailed("No models array in response".to_string()))
    }

    /// The window the server applies to `model`: read again from `/api/ps`
    /// each time, since a reload can change it; while the model is unloaded,
    /// the window `/api/show` says the server would load it with; failing
    /// both, the last value read.
    async fn applied_context_window(&self, model: &str) -> Option<usize> {
        const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
        let probed = tokio::time::timeout(PROBE_TIMEOUT, async {
            match fetch_loaded_context_length(&self.api_client, model).await {
                Some(window) => Some(window),
                None => fetch_serving_context_length(&self.api_client, model).await,
            }
        })
        .await
        .ok()
        .flatten();
        let mut windows = self.context_windows.lock().ok()?;
        match probed {
            Some(window) => {
                windows.insert(model.to_string(), window);
                Some(window)
            }
            None => windows.get(model).copied(),
        }
    }

    fn known_context_window(&self, model: &str) -> Option<usize> {
        self.context_windows.lock().ok()?.get(model).copied()
    }
}

/// The context window Ollama applies to `model`, from `/api/ps`. Known only
/// while the model is loaded: Ollama sizes it at load time, from the
/// server's settings and the memory at hand, whatever the model could take.
pub async fn fetch_loaded_context_length(client: &ApiClient, model: &str) -> Option<usize> {
    let response = client.request("api/ps").response_get().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    let json: Value = response.json().await.ok()?;
    parse_loaded_context_length(&json, model)
}

/// The window Ollama would apply to `model` once loaded, from `/api/show`,
/// which answers without loading it. `None` when the server does not say.
pub async fn fetch_serving_context_length(client: &ApiClient, model: &str) -> Option<usize> {
    let response = client
        .request("api/show")
        .response_post(&json!({ "model": model }))
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let json: Value = response.json().await.ok()?;
    parse_serving_context_length(&json)
}

/// In order: the `serving_context_length` recent servers compute; a `num_ctx`
/// the model's Modelfile sets, capped by the model's native length; the
/// native length of a model the server does not run itself (a cloud model,
/// whose `details.format` is empty). The server's own default depends on the
/// memory it finds, so a local model with none of these stays unknown.
fn parse_serving_context_length(json: &Value) -> Option<usize> {
    let as_usize = |value: &Value| value.as_u64().and_then(|n| usize::try_from(n).ok());
    if let Some(serving) = json.get("serving_context_length").and_then(as_usize) {
        return Some(serving);
    }
    let native = json
        .get("model_info")
        .and_then(Value::as_object)
        .and_then(|info| {
            info.iter()
                .find(|(key, _)| key.ends_with(".context_length"))
                .and_then(|(_, value)| as_usize(value))
        });
    let num_ctx = json
        .get("parameters")
        .and_then(Value::as_str)
        .and_then(|parameters| {
            parameters.lines().find_map(|line| {
                let mut words = line.split_whitespace();
                (words.next() == Some("num_ctx"))
                    .then(|| words.next()?.parse::<usize>().ok())
                    .flatten()
            })
        });
    if let Some(num_ctx) = num_ctx {
        return Some(native.map_or(num_ctx, |native| native.min(num_ctx)));
    }
    let runs_elsewhere = json
        .get("details")
        .and_then(|details| details.get("format"))
        .and_then(Value::as_str)
        == Some("");
    native.filter(|_| runs_elsewhere)
}

fn parse_loaded_context_length(json: &Value, model: &str) -> Option<usize> {
    let tagged = format!("{model}:latest");
    json.get("models")?
        .as_array()?
        .iter()
        .find(|entry| {
            ["name", "model"].iter().any(|key| {
                entry
                    .get(key)
                    .and_then(Value::as_str)
                    .is_some_and(|name| name == model || name == tagged)
            })
        })?
        .get("context_length")?
        .as_u64()
        .and_then(|length| usize::try_from(length).ok())
}

pub async fn fetch_ollama_model_names(
    client: &ApiClient,
) -> Result<Option<Vec<String>>, ProviderError> {
    let response = client
        .request("api/tags")
        .response_get()
        .await
        .map_err(|e| ProviderError::RequestFailed(format!("Failed to fetch models: {}", e)))?;

    if response.status() == StatusCode::NOT_FOUND {
        return Err(ProviderError::EndpointNotFound(
            "Ollama models endpoint not found".to_string(),
        ));
    }

    if !response.status().is_success() {
        return Err(ProviderError::RequestFailed(format!(
            "Failed to fetch models: HTTP {}",
            response.status()
        )));
    }

    let json: Value = response
        .json()
        .await
        .map_err(|e| ProviderError::RequestFailed(format!("Failed to parse response: {}", e)))?;

    let Some(models) = json.get("models").and_then(|m| m.as_array()) else {
        return Ok(None);
    };

    let mut names: Vec<String> = models
        .iter()
        .filter_map(|m| m.get("name").and_then(|n| n.as_str()).map(String::from))
        .collect();

    names.sort();
    Ok(Some(names))
}

fn resolve_ollama_num_ctx(options: &OllamaOptions, model_config: &ModelConfig) -> Option<usize> {
    options.input_limit.or(model_config.context_limit)
}

fn apply_ollama_options(payload: &mut Value, options: &OllamaOptions, model_config: &ModelConfig) {
    if let Some(obj) = payload.as_object_mut() {
        // Gate stream_options behind OLLAMA_STREAM_USAGE (default: true).
        // Older Ollama builds that don't support stream_options may stall before
        // emitting any SSE data. The first-byte bound in stream() caps that stall at
        // KAJI_FIRST_BYTE_TIMEOUT (retried) instead of the 600s client
        // timeout, but users on older builds should still set
        // OLLAMA_STREAM_USAGE=false to avoid burning through retries.
        if !options.stream_usage {
            obj.remove("stream_options");
        }

        // Convert max_completion_tokens / max_tokens to Ollama's options.num_predict.
        // Reasoning models emit max_completion_tokens; non-reasoning models emit max_tokens.
        let max_tokens = obj
            .remove("max_completion_tokens")
            .or_else(|| obj.remove("max_tokens"));
        if let Some(max_tokens) = max_tokens {
            let options_value = obj.entry("options").or_insert_with(|| json!({}));
            if let Some(options_obj) = options_value.as_object_mut() {
                options_obj.entry("num_predict").or_insert(max_tokens);
            }
        }

        // Apply num_ctx from context limit settings.
        if let Some(limit) = resolve_ollama_num_ctx(options, model_config) {
            let options_value = obj.entry("options").or_insert_with(|| json!({}));
            if let Some(options_obj) = options_value.as_object_mut() {
                options_obj.insert("num_ctx".to_string(), json!(limit));
            }
        }
    }
}

pub fn from_declarative_config(
    config: DeclarativeProviderConfig,
    tls_config: Option<TlsConfig>,
    key_resolver: impl KeyResolver,
) -> Result<OllamaProviderBuilder> {
    let custom_models = if !config.models.is_empty() {
        Some(
            config
                .models
                .iter()
                .map(|m| m.name.clone())
                .collect::<Vec<String>>(),
        )
    } else {
        None
    };

    if config.dynamic_models == Some(false) && custom_models.is_none() {
        return Err(anyhow::anyhow!(
            "Provider '{}' has dynamic_models: false but no static models listed; \
             at least one entry in `models` is required.",
            config.name
        ));
    }

    let timeout = Duration::from_secs(config.timeout_seconds.unwrap_or(OLLAMA_TIMEOUT));

    let base_has_scheme =
        config.base_url.starts_with("http://") || config.base_url.starts_with("https://");
    let base = if base_has_scheme {
        config.base_url.clone()
    } else {
        format!("http://{}", config.base_url)
    };

    let mut base_url = Url::parse(&base)
        .map_err(|e| anyhow::anyhow!("Invalid base URL '{}': {}", config.base_url, e))?;

    let is_localhost = matches!(base_url.host_str(), Some("localhost" | "127.0.0.1" | "::1"));

    if base_url.port().is_none() && !base_has_scheme && is_localhost {
        base_url
            .set_port(Some(OLLAMA_DEFAULT_PORT))
            .map_err(|_| anyhow::anyhow!("Failed to set default port"))?;
    }

    let api_key = if config.api_key_env.is_empty() {
        None
    } else {
        match key_resolver.resolve_key(config.api_key_env.as_str()) {
            Ok(key) => Some(key),
            Err(err) => {
                if config.requires_auth {
                    anyhow::bail!("missing required key {}: {}", config.api_key_env, err);
                }
                None
            }
        }
    };

    let auth = match api_key {
        Some(key) if !key.is_empty() => AuthMethod::BearerToken(key),
        _ => AuthMethod::NoAuth,
    };

    let mut api_client =
        ApiClient::with_timeout_and_tls(base_url.to_string(), auth, timeout, tls_config)?;

    if let Some(headers) = &config.headers {
        let mut header_map = reqwest::header::HeaderMap::new();
        for (key, value) in headers {
            let header_name = reqwest::header::HeaderName::from_bytes(key.as_bytes())?;
            let header_value = reqwest::header::HeaderValue::from_str(value)?;
            header_map.insert(header_name, header_value);
        }
        api_client = api_client.with_headers(header_map)?;
    }

    let supports_streaming = config.supports_streaming.unwrap_or(true);

    if !supports_streaming {
        return Err(anyhow::anyhow!(
            "Ollama provider does not support non-streaming mode. All Ollama models support streaming. \
            Please remove 'supports_streaming: false' from your provider configuration."
        ));
    }

    Ok(OllamaProviderBuilder::new(api_client)
        .name(config.name.clone())
        .custom_models(custom_models)
        .dynamic_models(config.dynamic_models)
        .skip_canonical_filtering(config.skip_canonical_filtering))
}

impl ProviderDescriptor for OllamaProvider {
    fn metadata() -> ProviderMetadata {
        ProviderMetadata::new(
            OLLAMA_PROVIDER_NAME,
            "Ollama",
            "Local open source models",
            OLLAMA_DEFAULT_MODEL,
            OLLAMA_KNOWN_MODELS.to_vec(),
            OLLAMA_DOC_URL,
            vec![
                ConfigKey::new("OLLAMA_HOST", true, false, Some(OLLAMA_HOST), true),
                ConfigKey::new(
                    "OLLAMA_TIMEOUT",
                    false,
                    false,
                    Some(&(OLLAMA_TIMEOUT.to_string())),
                    false,
                ),
            ],
        )
    }
}

#[async_trait]
impl Provider for OllamaProvider {
    fn get_name(&self) -> &str {
        &self.name
    }

    fn skip_canonical_filtering(&self) -> bool {
        self.skip_canonical_filtering
    }

    fn retry_config(&self) -> RetryConfig {
        RetryConfig::new(
            OLLAMA_MAX_RETRIES,
            OLLAMA_INITIAL_RETRY_INTERVAL_MS,
            OLLAMA_BACKOFF_MULTIPLIER,
            OLLAMA_MAX_RETRY_INTERVAL_MS,
        )
        .transient_only()
    }

    async fn stream(
        &self,
        model_config: &ModelConfig,
        system: &str,
        messages: &[Message],
        tools: &[Tool],
    ) -> Result<MessageStream, ProviderError> {
        let mut payload = create_request(
            model_config,
            system,
            messages,
            tools,
            &ImageFormat::OpenAi,
            true,
        )?;
        apply_ollama_options(&mut payload, &self.options, model_config);
        let known_window = self.known_context_window(&model_config.model_name);
        let mut log = start_log(logged_model_config(model_config, known_window), &payload)?;

        let first_byte_timeout = match self.options.first_byte_timeout_secs {
            Some(secs) => FirstByteTimeout {
                duration: Duration::from_secs(secs),
                setting: FIRST_BYTE_TIMEOUT_SETTING,
            },
            None => first_byte_timeout_for(
                self.api_client.host(),
                OLLAMA_DEFAULT_FIRST_BYTE_TIMEOUT_SECS,
            ),
        };
        let response = self
            .with_retry(|| {
                send_streaming(&self.name, first_byte_timeout, async {
                    let resp = self
                        .api_client
                        .request("v1/chat/completions")
                        .model_headers(model_config)?
                        .streaming(true)
                        .response_post(&payload)
                        .await?;
                    handle_status(resp).await
                })
            })
            .await
            .inspect_err(|e| {
                let _ = log.error(e);
            })?;

        let stream_reader = StreamReader::new(StreamBody::from(response).into_bytes_stream());
        let lines: LineStream =
            Box::pin(FramedRead::new(stream_reader, LinesCodec::new()).map_err(Error::from));
        stream_ollama(lines, self.options.chunk_timeout_secs, log, known_window)
    }

    /// The configured limit, capped by the window the server really applies:
    /// Ollama truncates anything beyond it, whatever kaji believes.
    async fn get_context_limit(&self, model_config: &ModelConfig) -> Result<usize, ProviderError> {
        let model = &model_config.model_name;
        let applied = self.applied_context_window(model).await;
        let limit = match (model_config.context_limit, applied) {
            (Some(configured), Some(applied)) => Some(configured.min(applied)),
            (None, Some(applied)) => Some(applied),
            (Some(configured), None) => Some(configured),
            (None, None) => None,
        };
        if let Ok(mut provisional) = self.provisional_windows.lock() {
            if limit.is_some() {
                provisional.remove(model);
            } else {
                provisional.insert(model.clone());
            }
        }
        Ok(limit.unwrap_or(OLLAMA_ASSUMED_CONTEXT_WINDOW))
    }

    fn context_limit_is_provisional(&self, model_name: &str) -> bool {
        self.provisional_windows
            .lock()
            .is_ok_and(|provisional| provisional.contains(model_name))
    }

    async fn fetch_supported_models(&self) -> Result<Vec<String>, ProviderError> {
        if let Some(custom_models) = &self.custom_models {
            if self.dynamic_models == Some(false) {
                return Ok(custom_models.clone());
            }

            match self.fetch_models_from_api().await {
                Ok(models) => return Ok(models),
                Err(e) if e.is_endpoint_not_found() => {
                    tracing::debug!(
                        "Models endpoint not implemented for provider '{}' ({}), using predefined list",
                        self.name,
                        e
                    );
                    return Ok(custom_models.clone());
                }
                Err(e) => return Err(e),
            }
        }

        self.fetch_models_from_api().await
    }
}

/// Default per-chunk timeout for Ollama streaming responses (seconds).
/// Configurable via OLLAMA_STREAM_TIMEOUT, KAJI_STREAM_TIMEOUT, or falls back
/// to OLLAMA_TIMEOUT. Set high to accommodate slower models (CPU inference,
/// large parameter counts, complex reasoning).
pub const OLLAMA_DEFAULT_CHUNK_TIMEOUT_SECS: u64 = 120;

/// Default timeout for the first SSE line of a streaming response from an
/// Ollama server that is neither on this machine nor on a private network
/// (seconds). Bounds the residual hang left after a POST is accepted by a
/// zombie pooled connection or a load balancer that never forwards data, so
/// the retry machinery can replay the request on a fresh connection instead
/// of waiting out the 600s client timeout. A local server gets
/// `LOCAL_FIRST_BYTE_TIMEOUT_SECS`. Configurable via KAJI_FIRST_BYTE_TIMEOUT.
pub const OLLAMA_DEFAULT_FIRST_BYTE_TIMEOUT_SECS: u64 = 45;

type LineStream = Pin<Box<dyn Stream<Item = anyhow::Result<String>> + Send>>;

/// Wraps a line stream with a per-item timeout at the raw SSE level.
/// This detects dead connections without false-positive stalls during long
/// tool-call generations where response_to_streaming_message_ollama buffers.
fn with_line_timeout(
    stream: impl futures::Stream<Item = anyhow::Result<String>> + Unpin + Send + 'static,
    timeout_secs: u64,
) -> std::pin::Pin<Box<dyn futures::Stream<Item = anyhow::Result<String>> + Send>> {
    let timeout = Duration::from_secs(timeout_secs);
    Box::pin(try_stream! {
        let mut stream = stream;
        loop {
            match tokio::time::timeout(timeout, stream.next()).await {
                Ok(Some(item)) => yield item?,
                Ok(None) => break,
                Err(_) => {
                    Err::<(), anyhow::Error>(anyhow::anyhow!(
                        "Ollama stream stalled: no data received for {}s. \
                         This may indicate the model is overwhelmed by the request payload. \
                         Try a smaller model, reduce the number of tools, or increase the \
                         timeout via OLLAMA_STREAM_TIMEOUT, KAJI_STREAM_TIMEOUT, or \
                         OLLAMA_TIMEOUT in your config.",
                        timeout_secs
                    ))?;
                }
            }
        }
    })
}

/// Ollama-specific streaming handler with XML tool call fallback.
/// Uses the Ollama format module which buffers text when XML tool calls are detected,
/// preventing duplicate content from being emitted to the UI.
/// Timeout is applied at the raw SSE line level via with_line_timeout so that
/// buffering inside response_to_streaming_message_ollama does not cause false stalls.
///
/// A reply cut short before a single word, on a request that filled
/// `context_window`, is the server truncating the prompt to fit: it is told
/// as the context overflow it is, so the agent compacts and tries again,
/// rather than as an empty reply that hit the output limit.
fn stream_ollama(
    lines: LineStream,
    chunk_timeout: u64,
    mut log: Option<Box<dyn RequestLogHandle>>,
    context_window: Option<usize>,
) -> Result<MessageStream, ProviderError> {
    Ok(Box::pin(try_stream! {
        let timed_lines = with_line_timeout(lines, chunk_timeout);
        let message_stream = response_to_streaming_message_ollama(timed_lines);
        pin!(message_stream);

        let mut replied = false;
        let mut held = Vec::new();
        let mut last_usage = None;
        while let Some(message) = message_stream.next().await {
            let (message, usage) = message.map_err(ProviderError::from_stream_error)?;
            if let Some(usage) = &usage {
                last_usage = Some(usage.usage);
            }
            let replies = message.as_ref().is_some_and(is_reply);
            let cut_short = message
                .as_ref()
                .is_some_and(|message| message.metadata.output_token_limit_reached);
            if !replied && !replies && (cut_short || !held.is_empty()) {
                held.push((message, usage));
                continue;
            }
            replied |= replies;
            for (message, usage) in held.drain(..) {
                log.write(&message, usage.as_ref().map(|f: &ProviderUsage| f.usage).as_ref())?;
                yield (message, usage);
            }
            log.write(&message, usage.as_ref().map(|f| f.usage).as_ref())?;
            yield (message, usage);
        }
        if let Some((window, used)) = context_window
            .zip(last_usage.map(|usage| tokens_used(&usage)))
            .filter(|(window, used)| !held.is_empty() && fills_window(*used, *window))
        {
            let error = ProviderError::ContextLengthExceeded(format!(
                "context window exceeded: the request used {used} of the {window} tokens the server allows and the reply came back empty"
            ));
            let _ = log.error(&error);
            Err::<(), ProviderError>(error)?;
        }
        for (message, usage) in held {
            log.write(&message, usage.as_ref().map(|f: &ProviderUsage| f.usage).as_ref())?;
            yield (message, usage);
        }
    }))
}

/// The model config as the request log records it: with the window the
/// server applies when the config itself names none, so a log reader sees the
/// limit the request ran under rather than `null`.
fn logged_model_config(model_config: &ModelConfig, applied_window: Option<usize>) -> ModelConfig {
    let mut logged = model_config.clone();
    logged.context_limit = logged.context_limit.or(applied_window);
    logged
}

fn is_reply(message: &Message) -> bool {
    message.is_tool_call() || !message.as_concat_text().trim().is_empty()
}

fn tokens_used(usage: &Usage) -> usize {
    [usage.input_tokens, usage.output_tokens]
        .into_iter()
        .flatten()
        .map(|tokens| usize::try_from(tokens).unwrap_or(0))
        .sum()
}

/// Within 5% of the window: the server truncated the prompt to make room.
fn fills_window(used: usize, window: usize) -> bool {
    used * 100 >= window * 95
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::base::ModelInfo;

    fn ollama_config(
        dynamic_models: Option<bool>,
        models: Vec<ModelInfo>,
    ) -> DeclarativeProviderConfig {
        ollama_config_with_base_url(dynamic_models, models, "http://localhost:11434")
    }

    fn ollama_config_with_base_url(
        dynamic_models: Option<bool>,
        models: Vec<ModelInfo>,
        base_url: &str,
    ) -> DeclarativeProviderConfig {
        DeclarativeProviderConfig {
            name: "test-ollama".to_string(),
            engine: crate::declarative::ProviderEngine::Ollama,
            display_name: "Test Ollama".to_string(),
            description: None,
            api_key_env: String::new(),
            base_url: base_url.to_string(),
            models,
            headers: None,
            timeout_seconds: None,
            supports_streaming: None,
            requires_auth: false,
            catalog_provider_id: None,
            base_path: None,
            env_vars: None,
            dynamic_models,
            skip_canonical_filtering: false,
            model_doc_link: None,
            setup_steps: vec![],
            fast_model: None,
            preserves_thinking: false,
        }
    }

    #[tokio::test]
    async fn fetch_supported_models_uses_static_models_when_dynamic_models_false() {
        let provider = from_declarative_config(
            ollama_config(Some(false), vec![ModelInfo::new("static-model", 4096)]),
            None,
            crate::declarative::EnvKeyResolver,
        )
        .unwrap()
        .build();

        assert_eq!(
            provider.fetch_supported_models().await.unwrap(),
            vec!["static-model".to_string()]
        );
    }

    #[test]
    fn from_custom_config_requires_static_models_when_dynamic_models_false() {
        let err = from_declarative_config(
            ollama_config(Some(false), vec![]),
            None,
            crate::declarative::EnvKeyResolver,
        )
        .err()
        .expect("expected static models validation error");

        assert!(err
            .to_string()
            .contains("dynamic_models: false but no static models listed"));
    }

    #[tokio::test]
    async fn fetch_supported_models_falls_back_to_static_models_on_404() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/tags"))
            .respond_with(ResponseTemplate::new(404))
            .expect(1)
            .mount(&server)
            .await;

        let provider = from_declarative_config(
            ollama_config_with_base_url(
                None,
                vec![ModelInfo::new("static-model", 4096)],
                &server.uri(),
            ),
            None,
            crate::declarative::EnvKeyResolver,
        )
        .unwrap()
        .build();

        assert_eq!(
            provider.fetch_supported_models().await.unwrap(),
            vec!["static-model".to_string()]
        );
    }

    #[test]
    fn test_apply_ollama_options_uses_input_limit() {
        let options = OllamaOptions {
            input_limit: Some(8192),
            ..Default::default()
        };
        let model_config = ModelConfig::new("qwen3").with_context_limit(Some(16_000));
        let mut payload = json!({});
        apply_ollama_options(&mut payload, &options, &model_config);
        assert_eq!(payload["options"]["num_ctx"], 8192);
    }

    #[test]
    fn test_apply_ollama_options_falls_back_to_context_limit() {
        let options = OllamaOptions::default();
        let model_config = ModelConfig::new("qwen3").with_context_limit(Some(12_000));
        let mut payload = json!({});
        apply_ollama_options(&mut payload, &options, &model_config);
        assert_eq!(payload["options"]["num_ctx"], 12_000);
    }

    #[test]
    fn test_apply_ollama_options_skips_when_no_limit() {
        let options = OllamaOptions::default();
        let mut model_config = ModelConfig::new("qwen3");
        model_config.context_limit = None;
        let mut payload = json!({});
        apply_ollama_options(&mut payload, &options, &model_config);
        assert!(payload.get("options").is_none());
    }

    #[test]
    fn test_raw_create_request_contains_unsupported_ollama_fields() {
        use crate::formats::ollama::create_request;

        let model_config = ModelConfig::new("llama3.1").with_max_tokens(Some(4096));
        let messages = vec![crate::conversation::message::Message::user().with_text("hi")];

        let payload = create_request(
            &model_config,
            "You are a helpful assistant.",
            &messages,
            &[],
            &ImageFormat::OpenAi,
            true,
        )
        .unwrap();

        assert!(
            payload.get("stream_options").is_some(),
            "create_request should produce stream_options for usage tracking"
        );
        assert!(
            payload.get("max_tokens").is_some(),
            "create_request should produce max_tokens (unsupported by Ollama)"
        );
    }

    #[test]
    fn test_apply_ollama_options_preserves_stream_options_by_default() {
        use crate::formats::ollama::create_request;

        let options = OllamaOptions::default();
        let model_config = ModelConfig::new("llama3.1").with_max_tokens(Some(4096));
        let messages = vec![crate::conversation::message::Message::user().with_text("hi")];

        let mut payload = create_request(
            &model_config,
            "You are a helpful assistant.",
            &messages,
            &[],
            &ImageFormat::OpenAi,
            true,
        )
        .unwrap();

        apply_ollama_options(&mut payload, &options, &model_config);

        assert!(
            payload.get("stream_options").is_some(),
            "stream_options should be preserved by default for usage tracking"
        );
        assert!(
            payload.get("max_tokens").is_none(),
            "max_tokens should be removed for Ollama"
        );
        assert!(
            payload.get("max_completion_tokens").is_none(),
            "max_completion_tokens should be removed for Ollama"
        );
        assert_eq!(
            payload["options"]["num_predict"], 4096,
            "max_tokens should be moved to options.num_predict"
        );
        assert_eq!(payload["stream"], true, "stream field should be preserved");
    }

    #[test]
    fn test_apply_ollama_options_strips_stream_options_when_disabled() {
        use crate::formats::ollama::create_request;

        let options = OllamaOptions {
            input_limit: None,
            stream_usage: false,
            chunk_timeout_secs: 120,
            first_byte_timeout_secs: None,
        };
        let model_config = ModelConfig::new("llama3.1").with_max_tokens(Some(4096));
        let messages = vec![crate::conversation::message::Message::user().with_text("hi")];

        let mut payload = create_request(
            &model_config,
            "You are a helpful assistant.",
            &messages,
            &[],
            &ImageFormat::OpenAi,
            true,
        )
        .unwrap();

        apply_ollama_options(&mut payload, &options, &model_config);

        assert!(
            payload.get("stream_options").is_none(),
            "stream_options should be removed when OLLAMA_STREAM_USAGE=false"
        );
    }

    /// A provider that accepts the connection and never answers is retried
    /// twice, then given up with a message that says what happened: reachable
    /// but silent, for how long, how many attempts, and the two ways out.
    /// It used to be retried ten times, about ten minutes at the defaults.
    #[tokio::test]
    async fn a_silent_server_is_given_up_after_three_attempts() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(3600)))
            .mount(&server)
            .await;
        let api_client = ApiClient::new_with_tls(server.uri(), AuthMethod::NoAuth, None).unwrap();
        let provider = OllamaProviderBuilder::new(api_client)
            .options(OllamaOptions {
                first_byte_timeout_secs: Some(1),
                ..OllamaOptions::default()
            })
            .build();

        let outcome = tokio::time::timeout(
            Duration::from_secs(40),
            provider.stream(
                &ModelConfig::new("m"),
                "system",
                &[Message::user().with_text("hi")],
                &[],
            ),
        )
        .await;
        let attempts = server.received_requests().await.unwrap().len();
        assert_eq!(attempts, 3, "two retries after the first silent attempt");
        let Ok(Err(ProviderError::NetworkError(message))) = outcome else {
            panic!("expected a final network error within the bound");
        };
        for expected in [
            "no reply",
            "3 attempts",
            "1s each",
            "KAJI_FIRST_BYTE_TIMEOUT",
        ] {
            assert!(
                message.contains(expected),
                "{expected:?} missing: {message}"
            );
        }
        assert!(
            message.find("Check").unwrap_or(usize::MAX) < message.find("raise").unwrap_or(0),
            "checking the provider comes before raising the timeout: {message}"
        );
    }

    /// A server that never sends its headers is abandoned after the first-byte
    /// timeout and retried. The bound used to start only once headers arrived,
    /// so the first attempt waited out the whole client timeout.
    #[tokio::test]
    async fn a_server_that_never_sends_headers_is_retried_after_the_first_byte_timeout() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(3600)))
            .mount(&server)
            .await;
        let api_client = ApiClient::new_with_tls(server.uri(), AuthMethod::NoAuth, None).unwrap();
        let provider = OllamaProviderBuilder::new(api_client)
            .options(OllamaOptions {
                first_byte_timeout_secs: Some(1),
                ..OllamaOptions::default()
            })
            .build();

        let still_waiting = tokio::time::timeout(
            Duration::from_secs(6),
            provider.stream(
                &ModelConfig::new("m"),
                "system",
                &[Message::user().with_text("hi")],
                &[],
            ),
        )
        .await
        .is_err();

        let attempts = server.received_requests().await.unwrap().len();
        assert!(
            still_waiting && attempts >= 2,
            "expected the silent attempt to be retried, got {attempts} request(s)"
        );
    }

    /// `/api/ps` as Ollama 0.40 answers it with one model loaded.
    fn loaded_models(model: &str, context_length: usize) -> Value {
        json!({"models": [{
            "name": model,
            "model": model,
            "size": 1295148644,
            "digest": "001e5dafc3c7",
            "details": {"format": "gguf", "family": "gemma4", "parameter_size": "25.2B", "quantization_level": "Q4_K_M"},
            "expires_at": "2026-12-18T20:55:00.772330588Z",
            "size_vram": 1295148644,
            "context_length": context_length,
            "runner": "llamacpp"
        }]})
    }

    async fn ollama_server(ps: Value, chat: Option<String>) -> wiremock::MockServer {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/ps"))
            .respond_with(ResponseTemplate::new(200).set_body_json(ps))
            .mount(&server)
            .await;
        if let Some(chat) = chat {
            Mock::given(method("POST"))
                .and(path("/v1/chat/completions"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .insert_header("content-type", "text/event-stream")
                        .set_body_string(chat),
                )
                .mount(&server)
                .await;
        }
        server
    }

    fn local_provider(server: &wiremock::MockServer) -> OllamaProvider {
        let api_client = ApiClient::new_with_tls(server.uri(), AuthMethod::NoAuth, None).unwrap();
        OllamaProviderBuilder::new(api_client).build()
    }

    const GEMMA: &str = "gemma4:26b-a4b-it-mtp-q4_K_M";

    #[tokio::test]
    async fn the_context_limit_is_the_window_the_server_applies() {
        let server = ollama_server(loaded_models(GEMMA, 16384), None).await;
        let provider = local_provider(&server);

        assert_eq!(
            provider
                .get_context_limit(&ModelConfig::new(GEMMA))
                .await
                .unwrap(),
            16384,
            "not the 128k default"
        );
        assert_eq!(
            provider
                .get_context_limit(&ModelConfig::new(GEMMA).with_context_limit(Some(131_072)))
                .await
                .unwrap(),
            16384,
            "a larger configured limit is capped by the server's window"
        );
        assert_eq!(
            provider
                .get_context_limit(&ModelConfig::new(GEMMA).with_context_limit(Some(4096)))
                .await
                .unwrap(),
            4096,
            "a smaller configured limit stays"
        );
        assert_eq!(
            provider
                .get_context_limit(&ModelConfig::new("other-model"))
                .await
                .unwrap(),
            OLLAMA_ASSUMED_CONTEXT_WINDOW,
            "a model the server says nothing about gets the cautious window, not 128k"
        );
        assert!(provider.context_limit_is_provisional("other-model"));
        assert!(!provider.context_limit_is_provisional(GEMMA));
        assert_eq!(
            provider
                .get_context_limit(
                    &ModelConfig::new("other-model").with_context_limit(Some(65_536))
                )
                .await
                .unwrap(),
            65_536,
            "a configured limit is kept while the server says nothing"
        );
        assert!(!provider.context_limit_is_provisional("other-model"));
    }

    /// `/api/show` for a local model, as Ollama 0.40 answers it.
    fn shown_model(serving: Option<usize>, parameters: Option<&str>, format: &str) -> Value {
        let mut shown = json!({
            "details": {"format": format, "family": "testarch"},
            "model_info": {"general.architecture": "testarch", "testarch.context_length": 262_144},
            "capabilities": ["completion", "tools"],
        });
        if let Some(serving) = serving {
            shown["serving_context_length"] = json!(serving);
        }
        if let Some(parameters) = parameters {
            shown["parameters"] = json!(parameters);
        }
        shown
    }

    async fn ollama_server_with_show(show: Value) -> wiremock::MockServer {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};

        let server = ollama_server(json!({"models": []}), None).await;
        Mock::given(method("POST"))
            .and(path("/api/show"))
            .respond_with(ResponseTemplate::new(200).set_body_json(show))
            .mount(&server)
            .await;
        server
    }

    #[tokio::test]
    async fn an_unloaded_model_gets_the_window_the_server_would_load_it_with() {
        for (show, expected) in [
            (
                shown_model(Some(16_384), Some("temperature 1"), "gguf"),
                16_384,
            ),
            (
                shown_model(
                    None,
                    Some("num_ctx                        32768\ntop_p 0.8"),
                    "gguf",
                ),
                32_768,
            ),
            (shown_model(None, None, ""), 262_144),
        ] {
            let server = ollama_server_with_show(show.clone()).await;
            let provider = local_provider(&server);
            assert_eq!(
                provider
                    .get_context_limit(&ModelConfig::new("unloaded-model"))
                    .await
                    .unwrap(),
                expected,
                "{show}"
            );
            assert!(!provider.context_limit_is_provisional("unloaded-model"));
        }

        let server =
            ollama_server_with_show(shown_model(None, Some("temperature 1"), "gguf")).await;
        let provider = local_provider(&server);
        assert_eq!(
            provider
                .get_context_limit(&ModelConfig::new("unloaded-model"))
                .await
                .unwrap(),
            OLLAMA_ASSUMED_CONTEXT_WINDOW,
            "the server's default depends on its memory: unknown, so cautious"
        );
        assert!(provider.context_limit_is_provisional("unloaded-model"));
    }

    #[test]
    fn the_request_log_records_the_applied_window_when_the_config_has_none() {
        assert_eq!(
            logged_model_config(&ModelConfig::new("unloaded-model"), Some(16_384)).context_limit,
            Some(16_384)
        );
        assert_eq!(
            logged_model_config(
                &ModelConfig::new("unloaded-model").with_context_limit(Some(8_192)),
                Some(16_384)
            )
            .context_limit,
            Some(8_192)
        );
    }

    #[test]
    fn a_model_named_without_its_tag_is_found_under_latest() {
        assert_eq!(
            parse_loaded_context_length(&loaded_models("llama3:latest", 8192), "llama3"),
            Some(8192)
        );
        assert_eq!(
            parse_loaded_context_length(&json!({"models": []}), "llama3"),
            None
        );
    }

    fn cut_short_reply(prompt_tokens: usize) -> String {
        format!(
            "data: {{\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"{GEMMA}\",\"choices\":[{{\"index\":0,\"delta\":{{\"role\":\"assistant\",\"content\":\"\"}},\"finish_reason\":\"length\"}}]}}\n\n\
             data: {{\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"{GEMMA}\",\"choices\":[],\"usage\":{{\"prompt_tokens\":{prompt_tokens},\"completion_tokens\":1,\"total_tokens\":{}}}}}\n\n\
             data: [DONE]\n\n",
            prompt_tokens + 1
        )
    }

    async fn stream_outcome(
        provider: &OllamaProvider,
    ) -> Vec<
        Result<
            (
                Option<Message>,
                Option<crate::conversation::token_usage::ProviderUsage>,
            ),
            ProviderError,
        >,
    > {
        let stream = provider
            .stream(
                &ModelConfig::new(GEMMA),
                "system",
                &[Message::user().with_text("hi")],
                &[],
            )
            .await
            .unwrap();
        stream.collect().await
    }

    /// The prompt filled the window, the server truncated it, and the reply
    /// came back empty: a context overflow the agent compacts for, not an
    /// output limit.
    #[tokio::test]
    async fn an_empty_reply_on_a_full_window_is_a_context_overflow() {
        let server =
            ollama_server(loaded_models(GEMMA, 16384), Some(cut_short_reply(16_380))).await;
        let provider = local_provider(&server);
        provider
            .get_context_limit(&ModelConfig::new(GEMMA))
            .await
            .unwrap();

        let items = stream_outcome(&provider).await;
        let Some(Err(ProviderError::ContextLengthExceeded(message))) = items.last() else {
            panic!("expected a context overflow, got {items:?}");
        };
        assert!(message.contains("context window exceeded"), "{message}");
        assert!(
            !items.iter().any(|item| matches!(
                item,
                Ok((Some(message), _)) if message.metadata.output_token_limit_reached
            )),
            "the output-limit marker is not shown: {items:?}"
        );
    }

    #[tokio::test]
    async fn an_empty_reply_on_a_roomy_window_stays_an_output_limit() {
        let server = ollama_server(loaded_models(GEMMA, 16384), Some(cut_short_reply(200))).await;
        let provider = local_provider(&server);
        provider
            .get_context_limit(&ModelConfig::new(GEMMA))
            .await
            .unwrap();

        let items = stream_outcome(&provider).await;
        assert!(items.iter().all(Result::is_ok), "{items:?}");
        assert!(items.iter().any(|item| matches!(
            item,
            Ok((Some(message), _)) if message.metadata.output_token_limit_reached
        )));
    }
}
