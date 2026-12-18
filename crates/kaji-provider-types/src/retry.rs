use crate::base::Provider;
use crate::errors::ProviderError;
use async_trait::async_trait;
use std::future::Future;
use std::time::Duration;
use tokio::time::sleep;

pub const DEFAULT_MAX_RETRIES: usize = 3;
pub const DEFAULT_INITIAL_RETRY_INTERVAL_MS: u64 = 1000;
pub const DEFAULT_BACKOFF_MULTIPLIER: f64 = 2.0;
pub const DEFAULT_MAX_RETRY_INTERVAL_MS: u64 = 30_000;

#[derive(Debug, Clone)]
pub struct RetryConfig {
    /// Maximum number of retry attempts
    pub max_retries: usize,
    /// Initial interval between retries in milliseconds
    pub initial_interval_ms: u64,
    /// Multiplier for backoff (exponential)
    pub backoff_multiplier: f64,
    /// Maximum interval between retries in milliseconds
    pub max_interval_ms: u64,
    /// When true, only retry on transient errors (ServerError, NetworkError,
    /// RateLimitExceeded). RequestFailed (4xx client errors) will not be retried.
    pub transient_only: bool,
}

impl Default for RetryConfig {
    fn default() -> Self {
        Self {
            max_retries: DEFAULT_MAX_RETRIES,
            initial_interval_ms: DEFAULT_INITIAL_RETRY_INTERVAL_MS,
            backoff_multiplier: DEFAULT_BACKOFF_MULTIPLIER,
            max_interval_ms: DEFAULT_MAX_RETRY_INTERVAL_MS,
            transient_only: false,
        }
    }
}

impl RetryConfig {
    pub fn new(
        max_retries: usize,
        initial_interval_ms: u64,
        backoff_multiplier: f64,
        max_interval_ms: u64,
    ) -> Self {
        Self {
            max_retries,
            initial_interval_ms,
            backoff_multiplier,
            max_interval_ms,
            transient_only: false,
        }
    }

    pub fn transient_only(mut self) -> Self {
        self.transient_only = true;
        self
    }

    pub fn max_retries(&self) -> usize {
        self.max_retries
    }

    pub fn delay_for_attempt(&self, attempt: usize) -> Duration {
        if attempt == 0 {
            return Duration::from_millis(0);
        }

        let exponent = (attempt - 1) as u32;
        let base_delay_ms = (self.initial_interval_ms as f64
            * self.backoff_multiplier.powi(exponent as i32)) as u64;

        let capped_delay_ms = std::cmp::min(base_delay_ms, self.max_interval_ms);

        let jitter_factor_to_avoid_thundering_herd = 0.8 + (rand::random::<f64>() * 0.4);
        let jitter_delay_ms =
            (capped_delay_ms as f64 * jitter_factor_to_avoid_thundering_herd) as u64;

        Duration::from_millis(jitter_delay_ms)
    }
}

/// How many times an attempt the provider accepted but never answered is
/// retried: with the default first-byte bounds of a remote provider (45 s for
/// Ollama, 60 s for the others) the user gets a final answer within about 2 to
/// 3 minutes. A server on this machine or a private network waits 300 s.
pub const STALL_RETRIES: usize = 2;

const STALL_MARKER: &str = "The provider accepted the connection but sent nothing for ";

/// An attempt the provider accepted and then left silent for `waited`.
/// `setting` names the variable that sets the bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stall {
    pub waited: Duration,
    pub setting: &'static str,
}

/// The error of one silent attempt, retried like any network error.
pub fn stall_error(stall: Stall) -> ProviderError {
    ProviderError::NetworkError(format!(
        "{STALL_MARKER}{}s (bound: {}).",
        stall.waited.as_secs(),
        stall.setting
    ))
}

/// The bound and its setting, when `error` is a silent attempt.
pub fn as_stall(error: &ProviderError) -> Option<(u64, String)> {
    let ProviderError::NetworkError(message) = error else {
        return None;
    };
    let rest = message.strip_prefix(STALL_MARKER)?;
    let (secs, rest) = rest.split_once("s (bound: ")?;
    let setting = rest.strip_suffix(").")?;
    Some((secs.parse().ok()?, setting.to_string()))
}

/// What the user reads once the silent attempts are given up: what happened,
/// how long it took, and the two real ways out, the provider first.
pub fn stall_given_up(
    provider: &str,
    attempts: usize,
    waited_secs: u64,
    setting: &str,
) -> ProviderError {
    let total = attempts as u64 * waited_secs;
    let total = if total >= 120 {
        format!("about {} min", (total + 30) / 60)
    } else {
        format!("{total}s")
    };
    ProviderError::NetworkError(format!(
        "{provider} accepted the connection but sent no reply: {attempts} attempts, {waited_secs}s each, {total} without a byte. \
         Check that {provider} is running and can serve this model (a model that is not pulled or a provider that is stuck answers like this). \
         If the model only needs longer to start, raise {setting} (now {waited_secs}s)."
    ))
}

/// What the user is told about a model call that has not answered yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StallKind {
    /// The attempt stayed silent past its bound and is about to be retried.
    Silent,
    /// The attempt is still within its bound; nothing is retried.
    StillWaiting,
    /// The connection was refused or failed; the attempt is about to be retried.
    Unreachable,
}

/// One model call that has not answered, as the user is told of it.
#[derive(Debug, Clone, Copy)]
pub struct StallNotice<'a> {
    pub provider: &'a str,
    pub waited: Duration,
    /// 1 for the first retry; 0 while still waiting.
    pub retry: usize,
    pub retries: usize,
    pub kind: StallKind,
}

pub type StallObserver = fn(&StallNotice<'_>);

static STALL_OBSERVER: std::sync::OnceLock<StallObserver> = std::sync::OnceLock::new();

/// Installs the process-wide stall observer. The first one installed stays.
pub fn set_stall_observer(observer: StallObserver) {
    let _ = STALL_OBSERVER.set(observer);
}

fn notify_stall(notice: &StallNotice<'_>) {
    if let Some(observer) = STALL_OBSERVER.get() {
        observer(notice);
    }
}

/// An attempt still inside its first-byte bound, `waited` in.
pub fn notify_still_waiting(provider: &str, waited: Duration) {
    notify_stall(&StallNotice {
        provider,
        waited,
        retry: 0,
        retries: 0,
        kind: StallKind::StillWaiting,
    });
}

/// Retries of a connection refused by a server on this machine or a private
/// network: a server that is not running does not start between two retries,
/// so the user hears of it within seconds.
pub const LOCAL_UNREACHABLE_RETRIES: usize = 2;
const LOCAL_UNREACHABLE_DELAY: Duration = Duration::from_millis(500);

const UNREACHABLE_MARKER: &str = "Could not connect to ";

/// The address a connection failed to reach, when `error` is one.
pub fn unreachable_address(error: &ProviderError) -> Option<&str> {
    let ProviderError::NetworkError(message) = error else {
        return None;
    };
    let rest = message.strip_prefix(UNREACHABLE_MARKER)?;
    Some(rest.split_once(" — ").map_or(rest, |(address, _)| address))
}

/// The error of a connection that failed, naming the address.
pub fn unreachable_error(address: &str) -> ProviderError {
    ProviderError::NetworkError(format!(
        "{UNREACHABLE_MARKER}{address} — check your network connection and try again."
    ))
}

/// The same failed connection, told as a server to start or a setting to
/// fix: `setting` holds the address the provider connects to.
pub fn unreachable_with_setting(error: &ProviderError, setting: &str) -> Option<ProviderError> {
    let address = unreachable_address(error)?;
    let advice = if is_local_address(address) {
        "nothing answers there: start the server"
    } else {
        "check the network and that the server is up"
    };
    Some(ProviderError::NetworkError(format!(
        "{UNREACHABLE_MARKER}{address} — {advice}, or set {setting} to the address it listens on."
    )))
}

/// Whether `address` (a URL, `host:port` or a host) is this machine or a
/// private network, where a local model server runs.
pub fn is_local_address(address: &str) -> bool {
    let with_scheme = if address.contains("://") {
        address.to_string()
    } else {
        format!("http://{address}")
    };
    let Some(host) = reqwest::Url::parse(&with_scheme)
        .ok()
        .and_then(|url| url.host_str().map(str::to_ascii_lowercase))
    else {
        return false;
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(ip)) => {
            let shared = ip.octets()[0] == 100 && (ip.octets()[1] & 0xc0) == 64;
            ip.is_loopback() || ip.is_private() || ip.is_link_local() || shared
        }
        Ok(std::net::IpAddr::V6(ip)) => {
            let first = ip.segments()[0];
            ip.is_loopback() || (first & 0xfe00) == 0xfc00 || (first & 0xffc0) == 0xfe80
        }
        Err(_) => host == "localhost" || host.ends_with(".localhost") || host.ends_with(".local"),
    }
}

/// Told of each provider retry: the provider name and the error kind
/// (`ProviderError::telemetry_type`). Never given the error message.
pub type RetryObserver = fn(&str, &'static str);

static RETRY_OBSERVER: std::sync::OnceLock<RetryObserver> = std::sync::OnceLock::new();

/// Installs the process-wide retry observer. The first one installed stays.
pub fn set_retry_observer(observer: RetryObserver) {
    let _ = RETRY_OBSERVER.set(observer);
}

fn notify_retry(provider: &str, error: &ProviderError) {
    if let Some(observer) = RETRY_OBSERVER.get() {
        observer(provider, error.telemetry_type());
    }
}

/// Substrings marking a `RequestFailed` (4xx) as deterministically permanent:
/// Anthropic rejects signed `thinking`/`redacted_thinking` blocks as immutable
/// once a thinking model's config changes mid-conversation, and the identical
/// payload is rebuilt on every retry — so retrying can never succeed.
const PERMANENT_REQUEST_FAILURE_MARKERS: &[&str] = &[
    "blocks in the latest assistant message cannot be modified",
    "must remain as they were in the original response",
    "Reasoning is mandatory for this endpoint",
];

fn is_permanent_request_failure(message: &str) -> bool {
    PERMANENT_REQUEST_FAILURE_MARKERS
        .iter()
        .any(|marker| message.contains(marker))
}

pub fn should_retry(error: &ProviderError, config: &RetryConfig) -> bool {
    match error {
        ProviderError::RateLimitExceeded { .. }
        | ProviderError::ServerError(_)
        | ProviderError::NetworkError(_) => true,
        ProviderError::RequestFailed(message) if is_permanent_request_failure(message) => false,
        ProviderError::RequestFailed(_) => !config.transient_only,
        _ => false,
    }
}

pub async fn retry_operation<F, Fut, T>(
    config: &RetryConfig,
    operation: F,
) -> Result<T, ProviderError>
where
    F: Fn() -> Fut + Send,
    Fut: Future<Output = Result<T, ProviderError>> + Send,
    T: Send,
{
    let mut attempts = 0;

    loop {
        match operation().await {
            Ok(result) => return Ok(result),
            Err(error) => {
                if should_retry(&error, config) && attempts < config.max_retries {
                    attempts += 1;
                    tracing::warn!(
                        "Request failed, retrying ({}/{}): {:?}",
                        attempts,
                        config.max_retries,
                        error
                    );

                    let delay = match &error {
                        ProviderError::RateLimitExceeded {
                            retry_delay: Some(d),
                            ..
                        } => *d,
                        _ => config.delay_for_attempt(attempts),
                    };

                    sleep(delay).await;
                    continue;
                }
                return Err(error);
            }
        }
    }
}

/// Trait for retry functionality to keep Provider dyn-compatible.
///
/// All `Provider` implementors get this via the blanket impl below.
#[async_trait]
pub trait ProviderRetry {
    fn retry_config(&self) -> RetryConfig {
        RetryConfig::default()
    }

    async fn with_retry<F, Fut, T>(&self, operation: F) -> Result<T, ProviderError>
    where
        F: Fn() -> Fut + Send,
        Fut: Future<Output = Result<T, ProviderError>> + Send,
        T: Send,
    {
        self.with_retry_config(operation, self.retry_config()).await
    }

    async fn with_retry_config<F, Fut, T>(
        &self,
        operation: F,
        config: RetryConfig,
    ) -> Result<T, ProviderError>
    where
        F: Fn() -> Fut + Send,
        Fut: Future<Output = Result<T, ProviderError>> + Send,
        T: Send;
}

#[async_trait]
impl<P: Provider> ProviderRetry for P {
    fn retry_config(&self) -> RetryConfig {
        Provider::retry_config(self)
    }

    async fn with_retry_config<F, Fut, T>(
        &self,
        operation: F,
        config: RetryConfig,
    ) -> Result<T, ProviderError>
    where
        F: Fn() -> Fut + Send,
        Fut: Future<Output = Result<T, ProviderError>> + Send,
        T: Send,
    {
        let mut attempts = 0;
        let mut stall_retries = 0;
        let mut auth_retried = false;

        loop {
            return match operation().await {
                Ok(result) => Ok(result),
                Err(error) => {
                    if let Some((waited_secs, setting)) = as_stall(&error) {
                        if stall_retries >= STALL_RETRIES.min(config.max_retries) {
                            return Err(stall_given_up(
                                self.get_name(),
                                stall_retries + 1,
                                waited_secs,
                                &setting,
                            ));
                        }
                        stall_retries += 1;
                        notify_stall(&StallNotice {
                            provider: self.get_name(),
                            waited: Duration::from_secs(waited_secs),
                            retry: stall_retries,
                            retries: STALL_RETRIES.min(config.max_retries),
                            kind: StallKind::Silent,
                        });
                    }
                    if let Some(address) = unreachable_address(&error) {
                        let local = is_local_address(address);
                        let retries = if local {
                            LOCAL_UNREACHABLE_RETRIES.min(config.max_retries)
                        } else {
                            config.max_retries
                        };
                        if attempts < retries {
                            notify_stall(&StallNotice {
                                provider: self.get_name(),
                                waited: Duration::ZERO,
                                retry: attempts + 1,
                                retries,
                                kind: StallKind::Unreachable,
                            });
                        }
                        if local {
                            if attempts >= retries {
                                return Err(error);
                            }
                            attempts += 1;
                            notify_retry(self.get_name(), &error);
                            tracing::warn!(
                                "Connection refused, retrying ({}/{}): {:?}",
                                attempts,
                                retries,
                                error
                            );
                            sleep(LOCAL_UNREACHABLE_DELAY * attempts as u32).await;
                            continue;
                        }
                    }
                    // Auth retry is separate from transient-error retries: we get
                    // at most 1 credential refresh, independent of max_retries.
                    if matches!(error, ProviderError::Authentication(_)) && !auth_retried {
                        auth_retried = true;
                        match self.refresh_credentials().await {
                            Ok(()) => {
                                tracing::warn!(
                                    "Credentials refreshed after auth error, retrying: {:?}",
                                    error
                                );
                                continue;
                            }
                            Err(refresh_err) => {
                                tracing::warn!(
                                    "Credential refresh failed, returning original auth error: {:?}",
                                    refresh_err
                                );
                            }
                        }
                    }

                    if should_retry(&error, &config) && attempts < config.max_retries {
                        attempts += 1;
                        notify_retry(self.get_name(), &error);
                        tracing::warn!(
                            "Request failed, retrying ({}/{}): {:?}",
                            attempts,
                            config.max_retries,
                            error
                        );

                        let delay = match &error {
                            ProviderError::RateLimitExceeded {
                                retry_delay: Some(provider_delay),
                                ..
                            } => *provider_delay,
                            _ => config.delay_for_attempt(attempts),
                        };

                        let skip_backoff = std::env::var("KAJI_PROVIDER_SKIP_BACKOFF")
                            .unwrap_or_default()
                            .parse::<bool>()
                            .unwrap_or(false);

                        if skip_backoff {
                            tracing::info!("Skipping backoff due to KAJI_PROVIDER_SKIP_BACKOFF");
                        } else {
                            tracing::info!("Backing off for {:?} before retry", delay);
                            sleep(delay).await;
                        }
                        continue;
                    }

                    Err(error)
                }
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_retries_request_failed() {
        let config = RetryConfig::default();
        let error = ProviderError::RequestFailed("Bad request (400): model not found".into());
        assert!(should_retry(&error, &config));
    }

    #[test]
    fn never_retries_permanent_thinking_block_400() {
        let config = RetryConfig::default();
        let error = ProviderError::RequestFailed(
            "Bad request (400): {\"message\":\"messages.3.content.1: `thinking` or \
             `redacted_thinking` blocks in the latest assistant message cannot be \
             modified. These blocks must remain as they were in the original \
             response.\"}"
                .into(),
        );
        assert!(!should_retry(&error, &config));
    }

    #[test]
    fn permanent_request_failure_marker_detection() {
        assert!(is_permanent_request_failure(
            "messages.3.content.1: `thinking` blocks in the latest assistant message \
             cannot be modified"
        ));
        assert!(is_permanent_request_failure(
            "These blocks must remain as they were in the original response."
        ));
        assert!(!is_permanent_request_failure(
            "Bad request (400): model not found"
        ));
    }

    #[test]
    fn transient_only_skips_request_failed() {
        let config = RetryConfig::default().transient_only();
        let error = ProviderError::RequestFailed("Bad request (400): model not found".into());
        assert!(!should_retry(&error, &config));
    }

    #[test]
    fn transient_only_still_retries_server_error() {
        let config = RetryConfig::default().transient_only();
        assert!(should_retry(
            &ProviderError::ServerError("500 internal".into()),
            &config
        ));
    }

    #[test]
    fn transient_only_still_retries_network_error() {
        let config = RetryConfig::default().transient_only();
        assert!(should_retry(
            &ProviderError::NetworkError("connection refused".into()),
            &config
        ));
    }

    #[test]
    fn transient_only_still_retries_rate_limit() {
        let config = RetryConfig::default().transient_only();
        assert!(should_retry(
            &ProviderError::RateLimitExceeded {
                details: "too many requests".into(),
                retry_delay: None,
            },
            &config
        ));
    }

    #[test]
    fn never_retries_auth_errors() {
        let config = RetryConfig::default();
        assert!(!should_retry(
            &ProviderError::Authentication("invalid key".into()),
            &config
        ));
    }

    struct RetryProbe;

    #[async_trait]
    impl Provider for RetryProbe {
        fn get_name(&self) -> &str {
            "retry-probe"
        }

        async fn stream(
            &self,
            _model_config: &crate::model::ModelConfig,
            _system: &str,
            _messages: &[crate::conversation::message::Message],
            _tools: &[rmcp::model::Tool],
        ) -> Result<crate::base::MessageStream, ProviderError> {
            unimplemented!()
        }
    }

    static OBSERVED_RETRIES: std::sync::Mutex<Vec<(String, &'static str)>> =
        std::sync::Mutex::new(Vec::new());

    fn observe_retry(provider: &str, error_type: &'static str) {
        OBSERVED_RETRIES
            .lock()
            .unwrap()
            .push((provider.to_string(), error_type));
    }

    #[tokio::test]
    async fn each_provider_retry_reaches_the_observer() {
        set_retry_observer(observe_retry);
        let failures = std::sync::atomic::AtomicUsize::new(0);
        let result = RetryProbe
            .with_retry_config(
                || async {
                    if failures.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 2 {
                        Err(ProviderError::ServerError("503".into()))
                    } else {
                        Ok(())
                    }
                },
                RetryConfig::new(3, 0, 1.0, 0),
            )
            .await;
        assert!(result.is_ok());
        let server_error = ProviderError::ServerError(String::new()).telemetry_type();
        let observed: Vec<_> = OBSERVED_RETRIES
            .lock()
            .unwrap()
            .iter()
            .filter(|(provider, _)| provider == "retry-probe")
            .cloned()
            .collect();
        assert_eq!(
            observed,
            vec![
                ("retry-probe".to_string(), server_error),
                ("retry-probe".to_string(), server_error),
            ]
        );
    }

    struct NamedProbe(&'static str);

    #[async_trait]
    impl Provider for NamedProbe {
        fn get_name(&self) -> &str {
            self.0
        }

        async fn stream(
            &self,
            _model_config: &crate::model::ModelConfig,
            _system: &str,
            _messages: &[crate::conversation::message::Message],
            _tools: &[rmcp::model::Tool],
        ) -> Result<crate::base::MessageStream, ProviderError> {
            unimplemented!()
        }
    }

    static OBSERVED_STALLS: std::sync::Mutex<Vec<(String, StallKind, usize, usize)>> =
        std::sync::Mutex::new(Vec::new());

    fn observe_stall(notice: &StallNotice<'_>) {
        OBSERVED_STALLS.lock().unwrap().push((
            notice.provider.to_string(),
            notice.kind,
            notice.retry,
            notice.retries,
        ));
    }

    fn stalls_of(provider: &str) -> Vec<(StallKind, usize, usize)> {
        OBSERVED_STALLS
            .lock()
            .unwrap()
            .iter()
            .filter(|(name, ..)| name == provider)
            .map(|(_, kind, retry, retries)| (*kind, *retry, *retries))
            .collect()
    }

    async fn refused_attempts(
        provider: &NamedProbe,
        address: &str,
        config: RetryConfig,
    ) -> (usize, Duration) {
        set_stall_observer(observe_stall);
        let attempts = std::sync::atomic::AtomicUsize::new(0);
        let started = std::time::Instant::now();
        let result: Result<(), ProviderError> = provider
            .with_retry_config(
                || async {
                    attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Err(unreachable_error(address))
                },
                config,
            )
            .await;
        assert_eq!(unreachable_address(&result.unwrap_err()), Some(address));
        (attempts.into_inner(), started.elapsed())
    }

    /// Ollama's own policy: ten retries, backing off up to 15 s.
    fn ollama_retry_config() -> RetryConfig {
        RetryConfig::new(10, 2000, 1.5, 15_000).transient_only()
    }

    #[tokio::test]
    async fn a_refused_local_connection_is_retried_twice_within_seconds() {
        let probe = NamedProbe("refused-local");
        let (attempts, elapsed) =
            refused_attempts(&probe, "127.0.0.1:9", ollama_retry_config()).await;
        assert_eq!(attempts, 1 + LOCAL_UNREACHABLE_RETRIES);
        assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
        assert_eq!(
            stalls_of("refused-local"),
            vec![
                (StallKind::Unreachable, 1, LOCAL_UNREACHABLE_RETRIES),
                (StallKind::Unreachable, 2, LOCAL_UNREACHABLE_RETRIES),
            ],
            "each retry is told as it happens"
        );
    }

    #[tokio::test]
    async fn a_failed_connection_to_a_remote_provider_keeps_its_retry_policy() {
        let probe = NamedProbe("refused-remote");
        let (attempts, _) =
            refused_attempts(&probe, "api.example.com", RetryConfig::new(10, 0, 1.0, 0)).await;
        assert_eq!(attempts, 11);
        assert_eq!(stalls_of("refused-remote").len(), 10);
    }

    #[test]
    fn local_addresses_are_this_machine_and_private_networks() {
        for local in [
            "127.0.0.1:11434",
            "http://localhost:1234",
            "http://[::1]:11434",
            "http://192.168.1.20:11434",
            "10.0.0.5",
            "https://172.20.3.4/v1",
            "http://100.101.102.103:11434",
            "http://nas.local:11434",
            "http://[fd12::1]:8080",
        ] {
            assert!(is_local_address(local), "{local}");
        }
        for remote in [
            "https://api.openai.com",
            "api.example.com:443",
            "http://8.8.8.8",
            "http://172.32.0.1",
            "the provider",
        ] {
            assert!(!is_local_address(remote), "{remote}");
        }
    }

    #[test]
    fn a_refused_connection_names_the_setting_to_fix() {
        let refused = unreachable_error("127.0.0.1:9");
        let named = unreachable_with_setting(&refused, "OLLAMA_HOST").unwrap();
        assert_eq!(unreachable_address(&named), Some("127.0.0.1:9"));
        let ProviderError::NetworkError(message) = named else {
            panic!("still a network error");
        };
        assert!(message.contains("start the server"), "{message}");
        assert!(message.contains("OLLAMA_HOST"), "{message}");
        assert!(unreachable_with_setting(&ProviderError::ServerError("500".into()), "X").is_none());
    }
}
