//! The connectors' HTTP layer. Reads go through `get`; writes through `send`,
//! whose method is `POST` or `PUT` only, and which read-only connectors never
//! reach (they hold a [`ReadOnly`] view). URLs are built from fixed path
//! templates whose variable parts are validated, then percent-encoded one
//! segment at a time.

use anyhow::{anyhow, bail, Context, Result};
use base64::Engine;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, AUTHORIZATION, CONTENT_TYPE, LOCATION};
use std::path::PathBuf;
use std::time::Duration;
use url::Url;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const TOTAL_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;
const MAX_ERROR_BODY_CHARS: usize = 2_000;
const USER_AGENT: &str = concat!("kaji-connectors/", env!("CARGO_PKG_VERSION"));

pub enum Auth {
    /// `name` is lower-case: `HeaderName::from_static` refuses anything else.
    Header {
        name: &'static str,
        token: String,
    },
    Bearer(String),
    /// SonarQube: the token is the user name, the password is empty.
    BasicUser(String),
}

impl Auth {
    /// Every form in which the token could come back in a response, for redaction.
    pub fn secret_forms(&self) -> Vec<String> {
        match self {
            Auth::Header { token, .. } | Auth::Bearer(token) => vec![token.clone()],
            Auth::BasicUser(token) => vec![
                token.clone(),
                base64::engine::general_purpose::STANDARD.encode(format!("{token}:")),
            ],
        }
    }

    fn header(&self) -> Result<(HeaderName, HeaderValue)> {
        let (name, raw) = match self {
            Auth::Header { name, token } => (HeaderName::from_static(name), token.clone()),
            Auth::Bearer(token) => (AUTHORIZATION, format!("Bearer {token}")),
            Auth::BasicUser(token) => (
                AUTHORIZATION,
                format!(
                    "Basic {}",
                    base64::engine::general_purpose::STANDARD.encode(format!("{token}:"))
                ),
            ),
        };
        let mut value = HeaderValue::from_str(&raw)
            .map_err(|_| anyhow!("the token contains characters that cannot go in a header"))?;
        value.set_sensitive(true);
        Ok((name, value))
    }
}

pub struct Reply {
    pub status: u16,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

impl Reply {
    pub fn json(&self, label: &str) -> Result<serde_json::Value> {
        serde_json::from_slice(&self.body)
            .map_err(|error| anyhow!("{label} answered with unreadable JSON: {error}"))
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .filter(|value| !value.is_empty())
    }
}

#[derive(Debug, Clone, Copy)]
pub enum WriteMethod {
    Post,
    Put,
}

impl WriteMethod {
    fn verb(self) -> reqwest::Method {
        match self {
            WriteMethod::Post => reqwest::Method::POST,
            WriteMethod::Put => reqwest::Method::PUT,
        }
    }

    fn label(self) -> &'static str {
        match self {
            WriteMethod::Post => "POST",
            WriteMethod::Put => "PUT",
        }
    }
}

/// What became of a write that left the machine.
pub enum Sent {
    /// 2xx.
    Accepted(Reply),
    /// 4xx: the server refused it; the text quotes its answer.
    Rejected(String),
    /// Transport error, redirect or 5xx after sending: only a re-read can tell.
    Unknown(String),
}

/// A connector that can only read: no function reachable from it sends
/// anything but `GET`. The OKD connector only ever receives this view.
#[derive(Clone, Copy)]
pub struct ReadOnly<'a> {
    http: &'a ConnectorHttp,
}

impl<'a> ReadOnly<'a> {
    pub fn new(http: &'a ConnectorHttp) -> Self {
        Self { http }
    }

    pub fn label(&self) -> &'static str {
        self.http.label()
    }

    pub fn host(&self) -> &'a str {
        self.http.host()
    }

    pub fn url(&self, segments: &[&str], query: &[(&str, String)]) -> Result<Url> {
        self.http.url(segments, query)
    }

    pub async fn get(&self, url: Url, auth: &Auth) -> Result<Reply> {
        self.http.get(url, auth).await
    }

    pub async fn get_any(&self, url: Url, auth: &Auth) -> Result<Reply> {
        self.http.get_any(url, auth).await
    }
}

pub struct ConnectorHttp {
    label: &'static str,
    secret_key: &'static str,
    base: Url,
    ca_cert_path: Option<PathBuf>,
    client: tokio::sync::OnceCell<reqwest::Client>,
}

impl std::fmt::Debug for ConnectorHttp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnectorHttp")
            .field("label", &self.label)
            .field("base", &self.base.as_str())
            .field("ca_cert_path", &self.ca_cert_path)
            .finish()
    }
}

impl ConnectorHttp {
    pub fn new(
        label: &'static str,
        secret_key: &'static str,
        base: Url,
        ca_cert_path: Option<PathBuf>,
    ) -> Self {
        Self {
            label,
            secret_key,
            base,
            ca_cert_path,
            client: tokio::sync::OnceCell::new(),
        }
    }

    pub fn label(&self) -> &'static str {
        self.label
    }

    pub fn host(&self) -> &str {
        self.base.host_str().unwrap_or("")
    }

    /// Builds the HTTP client once, on a blocking thread: on macOS the
    /// system proxy lookup inside `ClientBuilder::build` can block for as
    /// long as listing the executable's directory takes.
    async fn client(&self) -> Result<&reqwest::Client> {
        self.client
            .get_or_try_init(|| {
                let label = self.label;
                let ca_cert_path = self.ca_cert_path.clone();
                async move {
                    tokio::task::spawn_blocking(move || build_client(label, ca_cert_path))
                        .await
                        .with_context(|| {
                            format!("{label} connector: the HTTP client build stopped")
                        })?
                }
            })
            .await
    }

    /// Builds the HTTP client now, so that a caller timing its requests does
    /// not count the build.
    pub async fn ready(&self) -> Result<()> {
        self.client().await.map(|_| ())
    }

    /// The base URL followed by `segments`, each percent-encoded as one path
    /// segment (a `/` inside a segment becomes `%2F`).
    pub fn url(&self, segments: &[&str], query: &[(&str, String)]) -> Result<Url> {
        let mut url = self.base.clone();
        url.set_query(None);
        url.set_fragment(None);
        url.path_segments_mut()
            .map_err(|_| anyhow!("{} connector: the configured url has no path", self.label))?
            .pop_if_empty()
            .extend(segments);
        if !query.is_empty() {
            let mut pairs = url.query_pairs_mut();
            for (key, value) in query {
                pairs.append_pair(key, value);
            }
        }
        Ok(url)
    }

    async fn prepare(
        &self,
        method: reqwest::Method,
        url: &Url,
        auth: &Auth,
    ) -> Result<reqwest::RequestBuilder> {
        let client = self.client().await?;
        let (auth_name, auth_value) = auth
            .header()
            .with_context(|| format!("{} connector: secret {}", self.label, self.secret_key))?;
        Ok(client
            .request(method, url.clone())
            .header(auth_name, auth_value))
    }

    /// Sends a prepared request and reads the answer, bounded. A redirect is
    /// an error: the auth header must never follow it.
    async fn exchange(
        &self,
        method: &str,
        url: &Url,
        request: reqwest::RequestBuilder,
    ) -> Result<Reply> {
        let mut response = request
            .send()
            .await
            .map_err(|error| self.transport_error(method, url, &error))?;
        let status = response.status();
        let headers = response.headers().clone();
        if status.is_client_error() || status.is_server_error() || status.is_redirection() {
            crate::error_journal::connector_error(
                self.label,
                method,
                Some(status.as_u16()),
                "http",
            );
        }

        if status.is_redirection() {
            let target = headers
                .get(LOCATION)
                .and_then(|value| value.to_str().ok())
                .unwrap_or("no location");
            bail!(
                "{} answered {status} for {method} {} with a redirect to {target}; redirects \
                 are not followed, check the connector url",
                self.label,
                url.path()
            );
        }

        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| self.transport_error(method, url, &error))?
        {
            if body.len() + chunk.len() > MAX_BODY_BYTES {
                bail!(
                    "{} answered more than {} MB for {method} {}; narrow the request",
                    self.label,
                    MAX_BODY_BYTES / (1024 * 1024),
                    url.path()
                );
            }
            body.extend_from_slice(&chunk);
        }

        Ok(Reply {
            status: status.as_u16(),
            headers,
            body,
        })
    }

    /// `GET` and return any non-redirect answer, success or not.
    pub async fn get_any(&self, url: Url, auth: &Auth) -> Result<Reply> {
        let request = self.prepare(reqwest::Method::GET, &url, auth).await?;
        self.exchange("GET", &url, request).await
    }

    /// One write, never retried. `Err` means nothing left the machine; the
    /// [`Sent`] variants say what the server did with it.
    pub async fn send(
        &self,
        method: WriteMethod,
        url: Url,
        auth: &Auth,
        body: &serde_json::Value,
    ) -> Result<Sent> {
        let request = self
            .prepare(method.verb(), &url, auth)
            .await?
            .header(CONTENT_TYPE, HeaderValue::from_static("application/json"))
            .body(body.to_string());
        let label = method.label();
        Ok(match self.exchange(label, &url, request).await {
            Ok(reply) if (200..300).contains(&reply.status) => Sent::Accepted(reply),
            Ok(reply) if reply.status >= 500 => Sent::Unknown(format!(
                "{} answered {} for {label} {}",
                self.label,
                reply.status,
                url.path()
            )),
            Ok(reply) => Sent::Rejected(format!(
                "{} answered {} for {label} {}: {}",
                self.label,
                reply.status,
                url.path(),
                super::output::one_line(&reply.text(), MAX_ERROR_BODY_CHARS)
            )),
            Err(error) => Sent::Unknown(format!("{error:#}")),
        })
    }

    /// `GET` and fail on anything but a 2xx, quoting the server's answer.
    pub async fn get(&self, url: Url, auth: &Auth) -> Result<Reply> {
        let path = url.path().to_owned();
        let reply = self.get_any(url, auth).await?;
        if (200..300).contains(&reply.status) {
            return Ok(reply);
        }
        Err(self.status_error(&path, &reply))
    }

    pub fn status_error(&self, path: &str, reply: &Reply) -> anyhow::Error {
        let hint = match reply.status {
            401 | 403 => format!(
                " — check that {} is valid and allowed to read this",
                self.secret_key
            ),
            404 => " — not found, or not visible to this token".to_owned(),
            _ => String::new(),
        };
        let body = super::output::one_line(&reply.text(), MAX_ERROR_BODY_CHARS);
        anyhow!(
            "{} answered {} for GET {path}{hint}: {body}",
            self.label,
            reply.status
        )
    }

    fn transport_error(&self, method: &str, url: &Url, error: &reqwest::Error) -> anyhow::Error {
        let failure = if error.is_timeout() {
            "timeout"
        } else if error.is_connect() {
            "connect"
        } else {
            "transport"
        };
        crate::error_journal::connector_error(self.label, method, None, failure);
        let host = url.host_str().unwrap_or("");
        if error.is_timeout() {
            anyhow!(
                "{}: no answer from {host} within {} s",
                self.label,
                TOTAL_TIMEOUT.as_secs()
            )
        } else if error.is_connect() {
            anyhow!(
                "{}: cannot connect to {host} (network, DNS, VPN or certificate): {error}",
                self.label
            )
        } else {
            anyhow!("{}: request to {host} failed: {error}", self.label)
        }
    }
}

fn build_client(label: &'static str, ca_cert_path: Option<PathBuf>) -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(TOTAL_TIMEOUT);
    if let Some(path) = ca_cert_path {
        builder = crate::providers::api_client::TlsConfig::new()
            .with_ca_cert(path.clone())
            .apply_to(builder)
            .with_context(|| {
                format!(
                    "{label} connector: cannot use the CA certificate at {}",
                    path.display()
                )
            })?;
    }
    builder
        .build()
        .with_context(|| format!("{label} connector: cannot build the HTTP client"))
}

/// `connectors.<kind>.url`: https, or http on a loopback host only, so a
/// token never crosses the network in clear.
pub fn parse_base_url(kind: &str, raw: &str) -> Result<Url> {
    let url = Url::parse(raw.trim())
        .map_err(|error| anyhow!("connectors.{kind}.url is not a valid URL ({error})"))?;
    let loopback = match url.host() {
        Some(url::Host::Domain(domain)) => domain == "localhost",
        Some(url::Host::Ipv4(address)) => address.is_loopback(),
        Some(url::Host::Ipv6(address)) => address.is_loopback(),
        None => false,
    };
    match url.scheme() {
        "https" => {}
        "http" if loopback => {}
        other => bail!(
            "connectors.{kind}.url must use https (got {other}); http is accepted only for \
             this machine: localhost, 127.0.0.1 or ::1"
        ),
    }
    if !url.username().is_empty() || url.password().is_some() {
        bail!("connectors.{kind}.url must not carry credentials; use the secret store");
    }
    if url.host_str().is_none() {
        bail!("connectors.{kind}.url has no host");
    }
    Ok(url)
}

/// A GitLab project: a numeric id, or a `group/sub/name` path.
pub fn project_path(value: &str) -> Result<String> {
    let value = value.trim();
    let valid = !value.is_empty()
        && value.len() <= 255
        && value.split('/').all(|part| {
            !part.is_empty()
                && part != "."
                && part != ".."
                && part
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
        });
    if !valid {
        bail!("`project` must be a numeric id or a group/name path, got {value:?}");
    }
    Ok(value.to_owned())
}

/// A git ref, tag or branch name, as git allows it (no control characters,
/// no `..`, no leading `-`).
pub fn git_ref(argument: &str, value: &str) -> Result<String> {
    let value = value.trim();
    let valid = !value.is_empty()
        && value != "."
        && value.len() <= 255
        && !value.starts_with('-')
        && !value.contains("..")
        && !value.chars().any(|ch| {
            ch.is_control() || matches!(ch, ' ' | '~' | '^' | ':' | '?' | '*' | '[' | '\\')
        });
    if !valid {
        bail!("`{argument}` is not a valid git ref: {value:?}");
    }
    Ok(value.to_owned())
}

/// A Kubernetes namespace or container: a DNS-1123 label.
pub fn dns_label(argument: &str, value: &str) -> Result<String> {
    let value = value.trim();
    let valid = !value.is_empty()
        && value.len() <= 63
        && value
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
        && !value.starts_with('-')
        && !value.ends_with('-');
    if !valid {
        bail!("`{argument}` must be a DNS-1123 label (lower-case letters, digits, '-'), got {value:?}");
    }
    Ok(value.to_owned())
}

/// A Kubernetes object name: a DNS-1123 subdomain.
pub fn dns_subdomain(argument: &str, value: &str) -> Result<String> {
    let value = value.trim();
    let valid = !value.is_empty()
        && value.len() <= 253
        && value.split('.').all(|label| {
            !label.is_empty()
                && label
                    .chars()
                    .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
                && !label.starts_with('-')
                && !label.ends_with('-')
        });
    if !valid {
        bail!("`{argument}` must be a DNS-1123 name (lower-case letters, digits, '-', '.'), got {value:?}");
    }
    Ok(value.to_owned())
}

/// A key made of letters, digits and a few separators (Redmine project
/// identifiers, SonarQube project keys).
pub fn plain_key(argument: &str, value: &str, extra: &[char]) -> Result<String> {
    let value = value.trim();
    let valid = !value.is_empty()
        && value.len() <= 400
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || extra.contains(&ch));
    if !valid {
        bail!("`{argument}` contains characters that are not allowed: {value:?}");
    }
    Ok(value.to_owned())
}

/// Free text sent as a query parameter (search terms, selectors): bounded and
/// without control characters. Query encoding keeps it out of the path.
pub fn query_text(argument: &str, value: &str) -> Result<String> {
    let value = value.trim();
    if value.len() > 512 || value.chars().any(char::is_control) {
        bail!("`{argument}` is too long or contains control characters");
    }
    Ok(value.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn http(base: &str) -> ConnectorHttp {
        ConnectorHttp::new(
            "GitLab",
            "KAJI_GITLAB_TOKEN",
            Url::parse(base).unwrap(),
            None,
        )
    }

    #[test]
    fn a_project_path_is_one_encoded_segment() {
        let url = http("https://git.test/prefix/")
            .url(
                &[
                    "api",
                    "v4",
                    "projects",
                    "group/sub/front",
                    "repository",
                    "tags",
                ],
                &[("search", "^rc-".to_owned())],
            )
            .unwrap();
        assert_eq!(
            url.as_str(),
            "https://git.test/prefix/api/v4/projects/group%2Fsub%2Ffront/repository/tags?search=%5Erc-"
        );
    }

    #[test]
    fn unsafe_values_are_refused_before_any_request() {
        assert!(project_path("../../admin").is_err());
        assert!(project_path("group/./x").is_err());
        assert!(project_path("a?b").is_err());
        assert!(project_path("371").is_ok());
        assert!(git_ref("ref", "feat/x..y").is_err());
        assert!(git_ref("ref", "-rf").is_err());
        assert!(git_ref("tag", ".").is_err());
        assert!(git_ref("ref", "release/2026.12").is_ok());
        assert!(dns_label("namespace", "eos-dev").is_ok());
        assert!(dns_label("namespace", "Eos").is_err());
        assert!(dns_subdomain("name", "front-7d9f/exec").is_err());
        assert!(dns_subdomain("name", "front-7d9f.x").is_ok());
    }

    #[test]
    fn only_https_or_loopback_http_is_accepted() {
        assert!(parse_base_url("gitlab", "https://git.test").is_ok());
        assert!(parse_base_url("gitlab", "http://127.0.0.1:8080").is_ok());
        assert!(parse_base_url("gitlab", "http://git.test").is_err());
        assert!(parse_base_url("gitlab", "https://user:pw@git.test").is_err());
    }

    #[tokio::test]
    async fn a_failed_answer_is_journaled_as_its_kind_never_its_host() {
        let dir = tempfile::tempdir().unwrap();
        let journal = dir.path().join("errors.jsonl");
        let _journal = crate::error_journal::redirect_for_test(journal.clone());
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::any())
            .respond_with(wiremock::ResponseTemplate::new(503))
            .mount(&server)
            .await;
        let http = http(&server.uri());
        let url = http.url(&["api", "v4", "projects"], &[]).unwrap();

        let reply = http
            .get_any(url, &Auth::Bearer("glpat-0123456789ab".to_owned()))
            .await
            .unwrap();

        assert_eq!(reply.status, 503);
        let entries = crate::error_journal::read_entries(&journal);
        assert_eq!(entries.len(), 1, "{entries:?}");
        let entry = &entries[0];
        assert_eq!(
            entry.category,
            crate::error_journal::Category::ConnectorError
        );
        assert_eq!(entry.context["connector"], "<gitlab>");
        assert_eq!(entry.context["http_status"], 503);
        let line = std::fs::read_to_string(&journal).unwrap();
        assert!(!line.contains("127.0.0.1"), "{line}");
        assert!(!line.contains("glpat-"), "{line}");
        assert!(!line.contains("api/v4"), "{line}");
    }

    #[test]
    fn the_auth_header_is_sensitive() {
        let (_, value) = Auth::Bearer("t0k".to_owned()).header().unwrap();
        assert!(value.is_sensitive());
        let forms = Auth::BasicUser("squ_x".to_owned()).secret_forms();
        assert_eq!(forms.len(), 2);
    }
}
