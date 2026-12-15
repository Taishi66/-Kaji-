//! What is already usable on this machine, found before the first screen:
//! provider keys in the environment or in secret storage, local model servers,
//! coding CLIs and their ACP adapters, cached sign-ins. Every probe is bounded
//! and nothing here ever returns or prints a secret value.

use std::collections::{BTreeMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::time::Duration;

use kaji::config::search_path::SearchPaths;
use kaji::config::Config;
use kaji::providers::base::{ConfigKey, ProviderMetadata, ProviderType};

use super::rows::{Detection, ProviderInfo, ProviderKind, Readiness};

pub const LOCAL_PROBE_TIMEOUT: Duration = Duration::from_millis(400);
pub const REMOTE_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
pub const DETECTION_BUDGET: Duration = Duration::from_millis(2500);

/// The probe timeout for a server at `base_url`: short at the default local
/// address, longer at an address the user or the team configured, which may
/// be a tunnel or another host.
pub fn probe_timeout(base_url: &str, default_url: &str) -> Duration {
    if base_url == default_url {
        LOCAL_PROBE_TIMEOUT
    } else {
        REMOTE_PROBE_TIMEOUT
    }
}
pub const OLLAMA_DEFAULT_URL: &str = "http://localhost:11434";
pub const LMSTUDIO_DEFAULT_URL: &str = "http://localhost:1234";
const ENDPOINT_TIMEOUT: Duration = Duration::from_secs(5);

/// Coding CLIs whose ACP adapter kaji drives: (provider, adapter, vendor CLI).
const CLI_ADAPTERS: &[(&str, &str, &str)] = &[
    ("claude-acp", "claude-agent-acp", "claude"),
    ("codex-acp", "codex-acp", "codex"),
    ("copilot-acp", "copilot", "copilot"),
    ("amp-acp", "amp-acp", "amp"),
    ("pi-acp", "pi-acp", "pi"),
    ("cursor-agent", "cursor-agent", "cursor-agent"),
];

/// Base URL of an Ollama server from an `OLLAMA_HOST` value, following the
/// provider's own rules: a bare local host gets the default port.
pub fn ollama_base_url(host: &str) -> String {
    let host = host.trim().trim_end_matches('/');
    if host.starts_with("http://") || host.starts_with("https://") {
        return host.to_string();
    }
    let local = matches!(host, "localhost" | "127.0.0.1" | "::1");
    if local && !host.contains(':') {
        format!("http://{host}:11434")
    } else {
        format!("http://{host}")
    }
}

pub fn display_address(url: &str) -> String {
    url.trim_start_matches("http://")
        .trim_start_matches("https://")
        .trim_end_matches('/')
        .to_string()
}

fn probe_client(timeout: Duration) -> Option<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(timeout)
        .timeout(timeout * 2)
        .no_proxy()
        .build()
        .ok()
}

async fn get_json(url: &str, timeout: Duration) -> Option<serde_json::Value> {
    let response = probe_client(timeout)?.get(url).send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    let body = response.bytes().await.ok()?;
    serde_json::from_slice(&body).ok()
}

/// Installed model tags of the Ollama server at `base_url`, or `None` when
/// nothing answers within the timeout.
pub async fn probe_ollama(base_url: &str, timeout: Duration) -> Option<Vec<String>> {
    let body = get_json(&format!("{base_url}/api/tags"), timeout).await?;
    let models = body.get("models")?.as_array()?;
    Some(
        models
            .iter()
            .filter_map(|model| model.get("name").and_then(|name| name.as_str()))
            .map(str::to_string)
            .collect(),
    )
}

/// Model ids served by an OpenAI-compatible server (`GET {base}/v1/models`).
pub async fn probe_openai_compatible(base_url: &str, timeout: Duration) -> Option<Vec<String>> {
    let body = get_json(&format!("{base_url}/v1/models"), timeout).await?;
    let models = body.get("data")?.as_array()?;
    Some(
        models
            .iter()
            .filter_map(|model| model.get("id").and_then(|id| id.as_str()))
            .map(str::to_string)
            .collect(),
    )
}

/// Where an endpoint of `engine` type lists its models, relative to the API
/// URL the user gave. `None` when kaji has no listing call for that API.
pub fn models_url(engine: &str, api_url: &str) -> Option<String> {
    let api_url = api_url.trim().trim_end_matches('/');
    match engine {
        "openai_compatible" => Some(format!("{api_url}/models")),
        "ollama_compatible" => Some(format!(
            "{}/api/tags",
            api_url.trim_end_matches("/v1").trim_end_matches("/api")
        )),
        _ => None,
    }
}

/// Model ids a new custom endpoint serves, if it answers within a few seconds.
/// What an endpoint answered when asked for its models.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EndpointModels {
    Listed(Vec<String>),
    /// No list: no answer, an error other than a refused key, or an empty list.
    Unlisted,
    /// The endpoint refused the key (HTTP 401 or 403).
    Rejected(u16),
}

pub async fn fetch_endpoint_models(
    engine: &str,
    api_url: &str,
    api_key: Option<&str>,
) -> EndpointModels {
    let Some(url) = models_url(engine, api_url) else {
        return EndpointModels::Unlisted;
    };
    let Ok(client) = reqwest::Client::builder()
        .connect_timeout(ENDPOINT_TIMEOUT)
        .timeout(ENDPOINT_TIMEOUT)
        .build()
    else {
        return EndpointModels::Unlisted;
    };
    let mut request = client.get(&url);
    if let Some(key) = api_key.filter(|key| !key.is_empty()) {
        request = request.bearer_auth(key);
    }
    let Ok(response) = request.send().await else {
        return EndpointModels::Unlisted;
    };
    let status = response.status();
    if matches!(status.as_u16(), 401 | 403) {
        return EndpointModels::Rejected(status.as_u16());
    }
    if !status.is_success() {
        return EndpointModels::Unlisted;
    }
    let Ok(bytes) = response.bytes().await else {
        return EndpointModels::Unlisted;
    };
    match model_ids(engine, &bytes) {
        Some(models) if !models.is_empty() => EndpointModels::Listed(models),
        _ => EndpointModels::Unlisted,
    }
}

fn model_ids(engine: &str, body: &[u8]) -> Option<Vec<String>> {
    let body: serde_json::Value = serde_json::from_slice(body).ok()?;
    let (list, field) = match engine {
        "ollama_compatible" => (body.get("models")?, "name"),
        _ => (body.get("data")?, "id"),
    };
    Some(
        list.as_array()?
            .iter()
            .filter_map(|model| model.get(field).and_then(|id| id.as_str()))
            .map(str::to_string)
            .collect(),
    )
}

/// The required secrets of a provider, all of them found: in the environment
/// (named after the first one) or in secret storage.
pub fn key_readiness(
    config_keys: &[ConfigKey],
    env: &dyn Fn(&str) -> Option<String>,
    stored: &HashSet<String>,
) -> Option<Readiness> {
    let required: Vec<&ConfigKey> = config_keys
        .iter()
        .filter(|key| key.secret && key.required && key.default.is_none() && !key.oauth_flow)
        .collect();
    let first = required.first()?;
    let in_env = |key: &&ConfigKey| env(&key.name).is_some_and(|value| !value.trim().is_empty());
    if required.iter().all(in_env) {
        return Some(Readiness::KeyInEnvironment {
            variable: first.name.clone(),
        });
    }
    required
        .iter()
        .all(|key| in_env(key) || stored.contains(&key.name))
        .then_some(Readiness::KeySaved)
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.metadata()
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

/// The first executable named `binary` in the directories of `search_path`.
pub fn find_binary(binary: &str, search_path: &OsStr) -> Option<PathBuf> {
    if binary.contains(std::path::MAIN_SEPARATOR) {
        let path = PathBuf::from(binary);
        return is_executable(&path).then_some(path);
    }
    std::env::split_paths(search_path).find_map(|dir| {
        let candidate = dir.join(binary);
        if is_executable(&candidate) {
            return Some(candidate);
        }
        if cfg!(windows) {
            let exe = dir.join(format!("{binary}.exe"));
            if exe.is_file() {
                return Some(exe);
            }
        }
        None
    })
}

/// A coding CLI provider: ready when its ACP adapter is installed; flagged
/// when only the vendor CLI is there.
pub fn cli_readiness(
    adapter: &str,
    vendor_cli: &str,
    installed: &dyn Fn(&str) -> bool,
) -> Option<Readiness> {
    if installed(adapter) {
        return Some(Readiness::Installed {
            binary: adapter.to_string(),
        });
    }
    installed(vendor_cli).then(|| Readiness::AdapterMissing {
        binary: vendor_cli.to_string(),
    })
}

/// A provider that shells out to a CLI named by a `*_COMMAND` key.
fn command_key_readiness(
    config_keys: &[ConfigKey],
    configured: &dyn Fn(&str) -> Option<String>,
    installed: &dyn Fn(&str) -> bool,
) -> Option<Readiness> {
    let key = config_keys
        .iter()
        .find(|key| key.name.ends_with("_COMMAND"))?;
    let command = configured(&key.name).or_else(|| key.default.clone())?;
    installed(&command).then_some(Readiness::Installed { binary: command })
}

pub fn adapter_for(provider_id: &str) -> Option<(&'static str, &'static str)> {
    CLI_ADAPTERS
        .iter()
        .find(|(id, _, _)| *id == provider_id)
        .map(|(_, adapter, vendor)| (*adapter, *vendor))
}

pub fn cli_search_path() -> OsString {
    SearchPaths::builder()
        .with_npm()
        .path()
        .unwrap_or_else(|_| std::env::var_os("PATH").unwrap_or_default())
}

fn env_value(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// Runs every probe once. Local servers are probed concurrently and the whole
/// pass is capped by [`DETECTION_BUDGET`].
pub async fn detect(
    config: &Config,
    providers: &[(ProviderMetadata, ProviderType)],
    infos: &[ProviderInfo],
) -> Detection {
    let ollama_url = ollama_base_url(
        &config
            .get_param::<String>("OLLAMA_HOST")
            .unwrap_or_else(|_| "localhost".to_string()),
    );
    let lmstudio_url = config
        .get_param::<String>("LMSTUDIO_HOST")
        .unwrap_or_else(|_| LMSTUDIO_DEFAULT_URL.to_string())
        .trim_end_matches('/')
        .to_string();
    let probes = async {
        tokio::join!(
            probe_ollama(&ollama_url, probe_timeout(&ollama_url, OLLAMA_DEFAULT_URL)),
            probe_openai_compatible(
                &lmstudio_url,
                probe_timeout(&lmstudio_url, LMSTUDIO_DEFAULT_URL)
            )
        )
    };
    let (ollama, lmstudio) = tokio::time::timeout(DETECTION_BUDGET, probes)
        .await
        .unwrap_or((None, None));

    let stored: HashSet<String> = config
        .all_secrets()
        .map(|secrets| secrets.into_keys().collect())
        .unwrap_or_default();
    let search_path = cli_search_path();
    let installed = |binary: &str| find_binary(binary, &search_path).is_some();
    let configured_param = |name: &str| config.get_param::<String>(name).ok();

    let mut found = BTreeMap::new();
    if let Some(models) = ollama {
        found.insert(
            "ollama".to_string(),
            Readiness::Running {
                address: display_address(&ollama_url),
                models: models.len(),
            },
        );
    }
    if let Some(models) = lmstudio {
        found.insert(
            "lmstudio".to_string(),
            Readiness::Running {
                address: display_address(&lmstudio_url),
                models: models.len(),
            },
        );
    }

    for (metadata, _) in providers {
        let id = metadata.name.as_str();
        if found.contains_key(id) {
            continue;
        }
        let kind = infos
            .iter()
            .find(|info| info.id == id)
            .map_or(ProviderKind::ApiKey, |info| info.kind);
        let readiness = match kind {
            ProviderKind::Local => None,
            ProviderKind::Cli => match adapter_for(id) {
                Some((adapter, vendor)) => cli_readiness(adapter, vendor, &installed),
                None => command_key_readiness(&metadata.config_keys, &configured_param, &installed),
            },
            ProviderKind::SignIn => signed_in(id).await,
            _ => key_readiness(&metadata.config_keys, &env_value, &stored),
        };
        if let Some(readiness) = readiness {
            found.insert(id.to_string(), readiness);
        }
    }

    Detection {
        providers: found,
        current_provider: config.get_kaji_provider().ok(),
    }
}

async fn signed_in(provider_id: &str) -> Option<Readiness> {
    let entry = kaji::providers::get_from_registry(provider_id).await.ok()?;
    entry.inventory_configured().then_some(Readiness::SignedIn)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_local_hosts_get_the_default_port() {
        assert_eq!(ollama_base_url("localhost"), "http://localhost:11434");
        assert_eq!(ollama_base_url("127.0.0.1:9000"), "http://127.0.0.1:9000");
        assert_eq!(
            ollama_base_url("https://ollama.example.com/"),
            "https://ollama.example.com"
        );
        assert_eq!(ollama_base_url("gpu-box"), "http://gpu-box");
    }
}
