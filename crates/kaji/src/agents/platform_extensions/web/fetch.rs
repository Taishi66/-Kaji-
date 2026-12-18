//! Récupération d'une page sous garde SSRF.
//!
//! Les redirections ne sont pas déléguées à reqwest : chaque saut est repassé
//! par la garde, sinon un 302 vers `http://169.254.169.254/` suffirait à
//! contourner la vérification faite sur l'URL initiale.
//!
//! Le plafond de temps vaut pour l'appel entier : une chaîne de redirections
//! traînantes ne le multiplie pas par le nombre de sauts.

use super::error::WebError;
use super::extract::html_to_markdown;
use super::guard::{self, ProxyMode, CONNECT_TIMEOUT};
use super::untrusted;
use reqwest::header::{ACCEPT, CONTENT_TYPE, LOCATION};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;
use url::Url;

pub use super::guard::FetchPolicy;

pub const USER_AGENT: &str = concat!("kaji/", env!("CARGO_PKG_VERSION"));

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum FetchMode {
    /// Texte lisible extrait du HTML.
    #[default]
    Markdown,
    /// Corps servi tel quel, tronqué au plafond.
    Raw,
}

#[derive(Debug)]
pub struct FetchOutcome {
    pub final_url: String,
    pub status: u16,
    pub content_type: Option<String>,
    pub body: String,
    pub truncated: bool,
}

pub async fn fetch_guarded(url: &str, policy: &FetchPolicy) -> Result<FetchOutcome, WebError> {
    let deadline = Instant::now() + policy.timeout;
    tokio::time::timeout(policy.timeout, async {
        let landing = follow_redirects(url, policy, deadline, |request| {
            request.header(
                ACCEPT,
                "text/html,text/plain,application/json;q=0.9,*/*;q=0.8",
            )
        })
        .await?;
        read_outcome(landing, policy).await
    })
    .await
    .unwrap_or(Err(WebError::DeadlineExceeded(policy.timeout)))
}

/// Le trajet gardé, sans lecture du corps : la réponse finale et l'URL qui l'a
/// servie. La recherche l'emprunte comme `web_fetch`, pour que la garde soit
/// opposable à la connexion et pas seulement à l'URL de départ.
pub(super) struct Landing {
    pub url: Url,
    pub response: reqwest::Response,
}

/// Une requête sous garde : chaque saut repasse par `check_url` et
/// `resolve_target`, et le client d'un saut ne joint que les adresses que ce
/// saut-là a fait valider. Le plafond de temps vaut pour la chaîne entière.
pub(super) async fn get_guarded(
    url: &Url,
    policy: &FetchPolicy,
    decorate: impl Fn(reqwest::RequestBuilder) -> reqwest::RequestBuilder,
) -> Result<Landing, WebError> {
    let deadline = Instant::now() + policy.timeout;
    tokio::time::timeout(
        policy.timeout,
        follow_redirects(url.as_str(), policy, deadline, decorate),
    )
    .await
    .unwrap_or(Err(WebError::DeadlineExceeded(policy.timeout)))
}

async fn follow_redirects(
    url: &str,
    policy: &FetchPolicy,
    deadline: Instant,
    decorate: impl Fn(reqwest::RequestBuilder) -> reqwest::RequestBuilder,
) -> Result<Landing, WebError> {
    let mut current =
        Url::parse(url).map_err(|error| WebError::InvalidUrl(format!("{url} — {error}")))?;
    let mut hops = 0usize;

    loop {
        if Instant::now() >= deadline {
            return Err(WebError::DeadlineExceeded(policy.timeout));
        }

        let target = guard::check_url(&current, policy)?;
        let proxy = match policy.proxy {
            ProxyMode::Off => None,
            ProxyMode::Env => guard::system_proxy_for(&current, &target),
        };
        let client = match proxy {
            None => {
                let addrs = guard::resolve_target(&target, policy).await?;
                build_client(&target, &addrs, policy)?
            }
            Some(proxy) => {
                guard::check_unresolved(&target, policy)?;
                build_proxied_client(&proxy, policy)?
            }
        };

        let response = decorate(client.get(current.clone()))
            .send()
            .await
            .map_err(|error| WebError::Transport(error.to_string()))?;

        let status = response.status();
        if status.is_redirection() {
            let location = response
                .headers()
                .get(LOCATION)
                .and_then(|value| value.to_str().ok())
                .ok_or_else(|| WebError::RedirectWithoutLocation(current.to_string()))?;
            let next = current
                .join(location)
                .map_err(|error| WebError::InvalidUrl(format!("{location} — {error}")))?;

            hops += 1;
            if hops > policy.max_redirects {
                return Err(WebError::TooManyRedirects(policy.max_redirects));
            }
            current = next;
            continue;
        }

        return Ok(Landing {
            url: current,
            response,
        });
    }
}

async fn read_outcome(landing: Landing, policy: &FetchPolicy) -> Result<FetchOutcome, WebError> {
    let Landing { url, response } = landing;
    let status = response.status();
    if !status.is_success() {
        return Err(WebError::HttpStatus {
            url: url.to_string(),
            status: status.as_u16(),
        });
    }

    let content_type = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let (bytes, capped) = read_capped(response, policy.max_bytes).await?;
    let (body, cut) = to_capped_string(bytes, policy.max_bytes);

    Ok(FetchOutcome {
        final_url: url.to_string(),
        status: status.as_u16(),
        content_type,
        body,
        truncated: capped || cut,
    })
}

/// Aucun nom ne se résout hors de l'épinglage. Les surcharges de
/// `resolve_to_addrs` sont consultées avant ce résolveur ; ce qui arrive
/// jusqu'ici n'a pas été validé par la garde et n'a donc pas à joindre quoi que
/// ce soit. Sans lui, une clé d'épinglage qui cesserait de correspondre à
/// l'hôte demandé rouvrirait la fenêtre de rebinding en silence.
#[derive(Debug)]
struct PinnedOnly;

impl reqwest::dns::Resolve for PinnedOnly {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let refusal: Box<dyn std::error::Error + Send + Sync> =
            format!("{} is not pinned by the web guard", name.as_str()).into();
        Box::pin(std::future::ready(Err(refusal)))
    }
}

/// Le client d'un saut. `no_proxy` est délibéré : un proxy résoudrait le nom
/// lui-même et rendrait l'épinglage — donc la garde — inopérant. Le proxy
/// système n'est emprunté que sur demande explicite (`ProxyMode::Env`).
fn build_client(
    target: &guard::Target,
    addrs: &[SocketAddr],
    policy: &FetchPolicy,
) -> Result<reqwest::Client, WebError> {
    let mut builder = reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(policy.timeout)
        .connect_timeout(CONNECT_TIMEOUT)
        .dns_resolver(Arc::new(PinnedOnly))
        .no_proxy();

    if let Some(domain) = target.domain() {
        builder = builder.resolve_to_addrs(domain, addrs);
    }

    builder
        .build()
        .map_err(|error| WebError::Transport(error.to_string()))
}

/// Le client d'un saut en `ProxyMode::Env` quand un proxy s'applique : ce
/// proxy-là, explicitement, pour que `NO_PROXY` ne soit lu qu'une fois, par
/// [`guard::system_proxy_for`] — un saut qui ne passe pas par le proxy prend le
/// chemin épinglé. Pas de `PinnedOnly` ici : le nom du proxy lui-même doit
/// pouvoir se résoudre.
fn build_proxied_client(proxy: &str, policy: &FetchPolicy) -> Result<reqwest::Client, WebError> {
    let proxy = reqwest::Proxy::all(proxy)
        .map_err(|error| WebError::Transport(format!("proxy {proxy} — {error}")))?;
    reqwest::Client::builder()
        .proxy(proxy)
        .user_agent(USER_AGENT)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(policy.timeout)
        .connect_timeout(CONNECT_TIMEOUT)
        .build()
        .map_err(|error| WebError::Transport(error.to_string()))
}

/// Lit un corps de réponse **en streaming**, borné. `pub(super)` parce que la
/// recherche web en a le même besoin : `Response::json` bufferise sans limite,
/// et un backend — surtout une instance SearXNG que l'opérateur configure —
/// n'est pas plus digne de confiance qu'une page.
pub(super) async fn read_capped(
    mut response: reqwest::Response,
    max: usize,
) -> Result<(Vec<u8>, bool), WebError> {
    let mut buffer = Vec::new();
    let mut truncated = false;

    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| WebError::Transport(error.to_string()))?
    {
        if buffer.len() + chunk.len() > max {
            let room = max - buffer.len();
            buffer.extend_from_slice(&chunk[..room]);
            truncated = true;
            break;
        }
        buffer.extend_from_slice(&chunk);
    }

    Ok((buffer, truncated))
}

/// Une troncature au milieu d'un caractère produirait des `U+FFFD` de trois
/// octets, qui feraient repasser la chaîne au-dessus du plafond. Le second
/// membre dit si cette seconde coupe a eu lieu : elle est invisible du
/// plafonnement en streaming, et le modèle doit savoir qu'il lit un corps
/// tronqué.
fn to_capped_string(bytes: Vec<u8>, max: usize) -> (String, bool) {
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    if text.len() <= max {
        return (text, false);
    }
    let mut cut = max;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    text.truncate(cut);
    (text, true)
}

pub async fn run_fetch(
    url: &str,
    mode: FetchMode,
    policy: &FetchPolicy,
) -> Result<String, WebError> {
    let outcome = fetch_guarded(url, policy).await?;

    let body = match mode {
        FetchMode::Raw => outcome.body,
        FetchMode::Markdown => {
            if looks_like_html(outcome.content_type.as_deref(), &outcome.body) {
                html_to_markdown(&outcome.body)
            } else {
                outcome.body
            }
        }
    };

    let mut body = body;
    if outcome.truncated {
        body.push_str(&format!(
            "\n\n[body truncated at the {} byte cap]",
            policy.max_bytes
        ));
    }
    Ok(untrusted::frame(&outcome.final_url, &body))
}

fn looks_like_html(content_type: Option<&str>, body: &str) -> bool {
    if let Some(content_type) = content_type {
        let content_type = content_type.to_ascii_lowercase();
        if content_type.contains("html") || content_type.contains("xml") {
            return true;
        }
        if content_type.contains("text/") || content_type.contains("json") {
            return false;
        }
    }
    let head = body.trim_start().to_ascii_lowercase();
    head.starts_with("<!doctype html") || head.starts_with("<html")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_mode_defaults_to_markdown() {
        assert_eq!(FetchMode::default(), FetchMode::Markdown);
        assert_eq!(
            serde_json::from_str::<FetchMode>("\"raw\"").unwrap(),
            FetchMode::Raw
        );
    }

    #[test]
    fn plain_text_is_never_run_through_the_html_extractor() {
        assert!(!looks_like_html(Some("text/plain"), "<p>x</p>"));
        assert!(looks_like_html(Some("text/html; charset=utf-8"), ""));
        assert!(looks_like_html(None, "<!DOCTYPE html><html>"));
        assert!(!looks_like_html(Some("application/json"), "{}"));
    }

    #[test]
    fn the_cap_never_lets_a_lossy_conversion_grow_past_it() {
        let bytes = vec![0xff; 64];
        let (text, cut) = to_capped_string(bytes, 64);
        assert!(text.len() <= 64);
        assert!(cut, "la seconde coupe est signalée");
        assert!(!to_capped_string(b"court".to_vec(), 64).1);
    }

    /// L'épinglage est fail-closed : un nom que la garde n'a pas validé ne se
    /// résout pas, il est refusé.
    #[tokio::test]
    async fn an_unpinned_name_is_refused_instead_of_resolved() {
        let target = guard::Target {
            host: "pinned.test".to_string(),
            literal_ip: None,
            port: 80,
        };
        let client = build_client(
            &target,
            &["127.0.0.1:80".parse().unwrap()],
            &FetchPolicy::strict(),
        )
        .expect("client construit");

        let error = client
            .get("http://localhost/")
            .send()
            .await
            .expect_err("un nom non épinglé ne se résout pas");

        let mut chain = error.to_string();
        let mut source = std::error::Error::source(&error);
        while let Some(inner) = source {
            chain.push_str(&format!(" / {inner}"));
            source = inner.source();
        }
        assert!(
            chain.contains("pinned"),
            "le refus vient du résolveur, pas d'un fallback DNS : {chain}"
        );
    }
}
