//! The team file: settings an administrator pre-seeds for every developer of
//! a machine or an image.
//!
//! It holds two sections with the same keys as `config.yaml`: `defaults`,
//! which the user's own file and the environment override, and `locked`,
//! which nothing overrides. Only the keys of [`TEAM_SETTINGS`] are accepted:
//! an unknown key is an error naming it, so a typo never disables a section
//! silently, and a secret is refused, because secrets stay per user.

use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};

use serde_yaml::{Mapping, Value};

pub const TEAM_CONFIG_ENV: &str = "KAJI_TEAM_CONFIG";
pub const TEAM_FILE_NAME: &str = "team.yaml";
pub const NEVER_ALLOW_KEY: &str = "never_allow";
pub const TEAM_LABEL_KEY: &str = "KAJI_TELEMETRY_TEAM";
pub const TEAM_LABEL_RULE: &str = "use 1 to 64 letters, digits, '-', '_' or '.'";
const TEAM_LABEL_MAX_CHARS: usize = 64;
pub const RECOMMENDED_MODELS_KEY: &str = "KAJI_RECOMMENDED_MODELS";
pub const SHELL_SANDBOX_KEY: &str = "KAJI_SHELL_SANDBOX";
pub const CASCADE_KEY: &str = "KAJI_CASCADE";
pub const CASCADE_FAST_MODEL_KEY: &str = "KAJI_CASCADE_FAST_MODEL";
pub const WEB_PROXY_KEY: &str = "KAJI_WEB_PROXY";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostOs {
    Linux,
    MacOs,
    Windows,
}

impl HostOs {
    pub fn current() -> HostOs {
        if cfg!(target_os = "macos") {
            HostOs::MacOs
        } else if cfg!(windows) {
            HostOs::Windows
        } else {
            HostOs::Linux
        }
    }
}

/// Where an administrator puts the team file on `os`.
pub fn system_team_config_path(os: HostOs, program_data: Option<&Path>) -> PathBuf {
    match os {
        HostOs::Linux => PathBuf::from("/etc/kaji").join(TEAM_FILE_NAME),
        HostOs::MacOs => PathBuf::from("/Library/Application Support/kaji").join(TEAM_FILE_NAME),
        HostOs::Windows => program_data
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"))
            .join("kaji")
            .join(TEAM_FILE_NAME),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TeamLocation {
    /// Named by `KAJI_TEAM_CONFIG`: it must exist.
    Explicit(PathBuf),
    /// The system location: read when it exists.
    System(PathBuf),
}

impl TeamLocation {
    pub fn path(&self) -> &Path {
        match self {
            TeamLocation::Explicit(path) | TeamLocation::System(path) => path,
        }
    }
}

/// `KAJI_TEAM_CONFIG` names the file when set (containers, CI); otherwise the
/// system location of `os` is used.
pub fn team_config_location(
    env_value: Option<OsString>,
    os: HostOs,
    program_data: Option<&Path>,
) -> TeamLocation {
    match env_value.filter(|value| !value.is_empty()) {
        Some(value) => TeamLocation::Explicit(PathBuf::from(value)),
        None => TeamLocation::System(system_team_config_path(os, program_data)),
    }
}

/// The team file this process uses, if any.
pub fn load_team_config() -> Result<Option<TeamConfig>, TeamConfigError> {
    let program_data = std::env::var_os("PROGRAMDATA").map(PathBuf::from);
    let location = team_config_location(
        std::env::var_os(TEAM_CONFIG_ENV),
        HostOs::current(),
        program_data.as_deref(),
    );
    load_from(&location)
}

pub fn load_from(location: &TeamLocation) -> Result<Option<TeamConfig>, TeamConfigError> {
    match location {
        TeamLocation::System(path) if !path.exists() => Ok(None),
        location => TeamConfig::load(location.path()).map(Some),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Section {
    Defaults,
    Locked,
}

impl Section {
    pub fn name(self) -> &'static str {
        match self {
            Section::Defaults => "defaults",
            Section::Locked => "locked",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TeamProblem {
    Unreadable(String),
    Syntax(String),
    NotAMapping,
    UnknownSection(String),
    UnknownKey {
        section: Section,
        key: String,
    },
    SecretKey {
        section: Section,
        key: String,
    },
    InvalidValue {
        section: Section,
        key: String,
        reason: String,
    },
    InBothSections(String),
    NeverAllowNotLocked,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TeamConfigError {
    pub path: PathBuf,
    pub problem: TeamProblem,
}

impl fmt::Display for TeamConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "team file {}: ", self.path.display())?;
        match &self.problem {
            TeamProblem::Unreadable(error) => write!(f, "cannot be read ({error})"),
            TeamProblem::Syntax(error) => write!(f, "is not valid YAML ({error})"),
            TeamProblem::NotAMapping => {
                f.write_str("must be a mapping with `defaults:` and/or `locked:`")
            }
            TeamProblem::UnknownSection(name) => write!(
                f,
                "unknown section `{name}`; a team file has only `defaults:` and `locked:`"
            ),
            TeamProblem::UnknownKey { section, key } => write!(
                f,
                "unknown key `{key}` under `{}`; the accepted keys are listed in docs/team-setup.md",
                section.name()
            ),
            TeamProblem::SecretKey { section, key } => write!(
                f,
                "`{key}` under `{}` is a secret; secrets never go in the team file, each developer runs `kaji configure secret set {key}`",
                section.name()
            ),
            TeamProblem::InvalidValue {
                section,
                key,
                reason,
            } => write!(f, "`{key}` under `{}`: {reason}", section.name()),
            TeamProblem::InBothSections(key) => write!(
                f,
                "`{key}` is under both `defaults` and `locked`; keep it in one section"
            ),
            TeamProblem::NeverAllowNotLocked => f.write_str(
                "`never_allow` rules always apply: put them under `locked`, not `defaults`",
            ),
        }
    }
}

impl std::error::Error for TeamConfigError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingKind {
    Text,
    /// An `http://` or `https://` address with a host.
    Url,
    /// An address, or `host:port` (as `OLLAMA_HOST` accepts).
    Address,
    Models,
    Mode,
    Sandbox,
    /// `off` or `auto` (`KAJI_CASCADE`).
    Cascade,
    /// `off` or `env` (`KAJI_WEB_PROXY`).
    WebProxy,
    Bool,
    Seconds,
    /// An absolute path to a file.
    FilePath,
    Label,
    Connectors,
    Extensions,
    Rules,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Setting {
    pub key: &'static str,
    pub kind: SettingKind,
    pub summary: &'static str,
}

const fn setting(key: &'static str, kind: SettingKind, summary: &'static str) -> Setting {
    Setting { key, kind, summary }
}

/// Every key a team file accepts, in the order the documentation lists them.
pub const TEAM_SETTINGS: &[Setting] = &[
    setting("KAJI_PROVIDER", SettingKind::Text, "provider id"),
    setting("KAJI_MODEL", SettingKind::Text, "model id"),
    setting(
        RECOMMENDED_MODELS_KEY,
        SettingKind::Models,
        "models listed first on the model screen",
    ),
    setting(
        "KAJI_FAST_MODEL",
        SettingKind::Text,
        "model for side tasks (compaction, summaries, names)",
    ),
    setting(
        "KAJI_SUBAGENT_MODEL",
        SettingKind::Text,
        "delegated agents' model",
    ),
    setting(
        "KAJI_MEMORY_CURATOR_MODEL",
        SettingKind::Text,
        "memory curation model",
    ),
    setting("KAJI_PLANNER_MODEL", SettingKind::Text, "/plan model"),
    setting(CASCADE_KEY, SettingKind::Cascade, "model cascade"),
    setting(
        CASCADE_FAST_MODEL_KEY,
        SettingKind::Text,
        "fast tier of the model cascade",
    ),
    setting(
        crate::context_mgmt::TOOL_PAIR_SUMMARIZATION_KEY,
        SettingKind::Bool,
        "summarize old tool calls with extra model calls",
    ),
    setting(
        crate::kaji::MEMORY_CURATION_KEY,
        SettingKind::Bool,
        "background memory curation with extra model calls",
    ),
    setting(
        crate::session::MODEL_SESSION_NAMING_KEY,
        SettingKind::Bool,
        "session titles written by the model with an extra model call",
    ),
    setting(
        "ANTHROPIC_HOST",
        SettingKind::Url,
        "Anthropic-compatible gateway",
    ),
    setting("OPENAI_HOST", SettingKind::Url, "OpenAI-compatible gateway"),
    setting("OPENAI_BASE_URL", SettingKind::Url, "OpenAI base URL"),
    setting("OPENAI_BASE_PATH", SettingKind::Text, "OpenAI API path"),
    setting(
        "OPENAI_ORGANIZATION",
        SettingKind::Text,
        "OpenAI organization",
    ),
    setting("OPENAI_PROJECT", SettingKind::Text, "OpenAI project"),
    setting("OPENAI_TIMEOUT", SettingKind::Seconds, "OpenAI timeout"),
    setting("LITELLM_HOST", SettingKind::Url, "LiteLLM gateway"),
    setting("LITELLM_BASE_PATH", SettingKind::Text, "LiteLLM API path"),
    setting("LITELLM_TIMEOUT", SettingKind::Seconds, "LiteLLM timeout"),
    setting(
        "AZURE_OPENAI_ENDPOINT",
        SettingKind::Url,
        "Azure OpenAI endpoint",
    ),
    setting(
        "AZURE_OPENAI_DEPLOYMENT_NAME",
        SettingKind::Text,
        "Azure OpenAI deployment",
    ),
    setting(
        "AZURE_OPENAI_API_VERSION",
        SettingKind::Text,
        "Azure OpenAI API version",
    ),
    setting(
        "AZURE_FOUNDRY_ENDPOINT",
        SettingKind::Url,
        "Azure AI Foundry endpoint",
    ),
    setting(
        "AZURE_FOUNDRY_API_VERSION",
        SettingKind::Text,
        "Azure AI Foundry API version",
    ),
    setting(
        "AZURE_FOUNDRY_MODEL",
        SettingKind::Text,
        "Azure AI Foundry model",
    ),
    setting("OLLAMA_HOST", SettingKind::Address, "Ollama server"),
    setting("OLLAMA_TIMEOUT", SettingKind::Seconds, "Ollama timeout"),
    setting("OPENROUTER_HOST", SettingKind::Url, "OpenRouter address"),
    setting("GOOGLE_HOST", SettingKind::Url, "Google AI address"),
    setting("DATABRICKS_HOST", SettingKind::Url, "Databricks workspace"),
    setting("SNOWFLAKE_HOST", SettingKind::Url, "Snowflake account"),
    setting("XAI_HOST", SettingKind::Url, "xAI address"),
    setting(
        "GITHUB_COPILOT_HOST",
        SettingKind::Url,
        "GitHub Copilot address",
    ),
    setting("GCP_PROJECT_ID", SettingKind::Text, "Vertex AI project"),
    setting("GCP_LOCATION", SettingKind::Text, "Vertex AI location"),
    setting("AWS_REGION", SettingKind::Text, "Bedrock region"),
    setting("AWS_PROFILE", SettingKind::Text, "Bedrock profile"),
    setting("KAJI_MODE", SettingKind::Mode, "default permission mode"),
    setting(
        NEVER_ALLOW_KEY,
        SettingKind::Rules,
        "tool calls refused in every mode",
    ),
    setting(SHELL_SANDBOX_KEY, SettingKind::Sandbox, "shell sandbox"),
    setting(
        WEB_PROXY_KEY,
        SettingKind::WebProxy,
        "web tools through the system proxy",
    ),
    setting(
        "connectors",
        SettingKind::Connectors,
        "GitLab, Redmine, SonarQube, OKD",
    ),
    setting(
        "KAJI_CA_CERT_PATH",
        SettingKind::FilePath,
        "company CA (PEM)",
    ),
    setting(
        "otel_exporter_otlp_endpoint",
        SettingKind::Url,
        "OTLP collector",
    ),
    setting(
        "otel_exporter_otlp_timeout",
        SettingKind::Seconds,
        "OTLP export timeout (ms)",
    ),
    setting(
        "otel_instrumentation_genai_capture_message_content",
        SettingKind::Bool,
        "export conversation content",
    ),
    setting(
        TEAM_LABEL_KEY,
        SettingKind::Label,
        "team label on telemetry",
    ),
    setting(
        "extensions",
        SettingKind::Extensions,
        "extensions on or off",
    ),
];

pub fn team_setting(key: &str) -> Option<&'static Setting> {
    TEAM_SETTINGS.iter().find(|setting| setting.key == key)
}

/// Whether a key name designates a secret: a token, key, password or
/// secret, or custom headers (which carry credentials).
pub fn looks_secret(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    if upper.ends_with("CUSTOM_HEADERS")
        || crate::config::connectors::SECRET_ENV_KEYS.contains(&upper.as_str())
    {
        return true;
    }
    let last = upper.rsplit(['_', '-', '.']).next().unwrap_or_default();
    matches!(
        last,
        "TOKEN" | "KEY" | "SECRET" | "PASSWORD" | "PASSPHRASE" | "CREDENTIALS"
    )
}

fn is_http_address(value: &str) -> bool {
    url::Url::parse(value.trim())
        .is_ok_and(|url| matches!(url.scheme(), "http" | "https") && url.host_str().is_some())
}

/// An `http(s)://` address with a host, as the OTLP endpoint and the
/// provider gateways need.
pub fn is_endpoint(value: &str) -> bool {
    is_http_address(value)
}

fn text(value: &Value) -> Result<String, String> {
    match value {
        Value::String(text) if !text.trim().is_empty() => Ok(text.trim().to_string()),
        Value::String(_) => Err("must not be empty".to_string()),
        Value::Number(number) => Ok(number.to_string()),
        _ => Err("must be text".to_string()),
    }
}

/// A team label is a metric label value: short, and free of the separators
/// of `OTEL_RESOURCE_ATTRIBUTES`.
pub fn is_team_label(label: &str) -> bool {
    (1..=TEAM_LABEL_MAX_CHARS).contains(&label.chars().count())
        && label
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
}

/// Checks one value against its key's rules and returns it as written to
/// the config. Shared by the team file and `kaji configure set`.
pub fn validate_setting(key: &str, value: &Value) -> Result<Value, String> {
    let setting = team_setting(key).ok_or_else(|| format!("unknown key `{key}`"))?;
    match setting.kind {
        SettingKind::Text => text(value).map(Value::String),
        SettingKind::Url => {
            let address = text(value)?;
            if is_http_address(&address) {
                Ok(Value::String(address))
            } else {
                Err("must be an http:// or https:// address".to_string())
            }
        }
        SettingKind::Address => {
            let address = text(value)?;
            if address.contains("://") && !is_http_address(&address) {
                Err("must be an http:// or https:// address, or host:port".to_string())
            } else {
                Ok(Value::String(address))
            }
        }
        SettingKind::Models | SettingKind::Rules => {
            let Value::Sequence(items) = value else {
                return Err("must be a list".to_string());
            };
            let items = items.iter().map(text).collect::<Result<Vec<_>, _>>()?;
            Ok(Value::Sequence(
                items.into_iter().map(Value::String).collect(),
            ))
        }
        SettingKind::Mode => {
            let mode = text(value)?;
            serde_yaml::from_value::<crate::config::KajiMode>(Value::String(mode.clone()))
                .map_err(|_| "must be one of auto, approve, smart_approve, chat".to_string())?;
            Ok(Value::String(mode))
        }
        SettingKind::Sandbox => match text(value)?.as_str() {
            mode @ ("off" | "workspace") => Ok(Value::String(mode.to_string())),
            _ => Err("must be off or workspace".to_string()),
        },
        SettingKind::Cascade => match text(value)?.as_str() {
            setting @ ("off" | "auto") => Ok(Value::String(setting.to_string())),
            _ => Err("must be off or auto".to_string()),
        },
        SettingKind::WebProxy => match text(value)?.as_str() {
            setting @ ("off" | "env") => Ok(Value::String(setting.to_string())),
            _ => Err("must be off or env".to_string()),
        },
        SettingKind::Bool => match value {
            Value::Bool(flag) => Ok(Value::Bool(*flag)),
            Value::String(text) if matches!(text.as_str(), "true" | "false") => {
                Ok(Value::Bool(text == "true"))
            }
            _ => Err("must be true or false".to_string()),
        },
        SettingKind::Seconds => match value {
            Value::Number(number) if number.as_u64().is_some() => Ok(value.clone()),
            Value::String(text) => text
                .trim()
                .parse::<u64>()
                .map(|number| Value::Number(number.into()))
                .map_err(|_| "must be a whole number".to_string()),
            _ => Err("must be a whole number".to_string()),
        },
        SettingKind::FilePath => {
            let path = text(value)?;
            if Path::new(&path).is_absolute() {
                Ok(Value::String(path))
            } else {
                Err("must be an absolute path".to_string())
            }
        }
        SettingKind::Label => {
            let label = text(value)?;
            if is_team_label(&label) {
                Ok(Value::String(label))
            } else {
                Err(TEAM_LABEL_RULE.to_string())
            }
        }
        SettingKind::Connectors => validate_connectors(value),
        SettingKind::Extensions => validate_extensions(value),
    }
}

#[cfg(feature = "connectors")]
fn validate_connectors(value: &Value) -> Result<Value, String> {
    use crate::agents::platform_extensions::connectors::{
        http::parse_base_url, ConnectorsSettings,
    };
    let settings: ConnectorsSettings =
        serde_yaml::from_value(value.clone()).map_err(|error| error.to_string())?;
    let urls = [
        ("gitlab", settings.gitlab.and_then(|entry| entry.url)),
        ("redmine", settings.redmine.and_then(|entry| entry.url)),
        ("sonarqube", settings.sonarqube.and_then(|entry| entry.url)),
        ("okd", settings.okd.and_then(|entry| entry.url)),
    ];
    for (kind, url) in urls {
        if let Some(url) = url.filter(|url| !url.trim().is_empty()) {
            parse_base_url(kind, &url).map_err(|error| error.to_string())?;
        }
    }
    Ok(value.clone())
}

#[cfg(not(feature = "connectors"))]
fn validate_connectors(value: &Value) -> Result<Value, String> {
    match value {
        Value::Mapping(_) => Ok(value.clone()),
        _ => Err("must be a mapping".to_string()),
    }
}

fn validate_extensions(value: &Value) -> Result<Value, String> {
    let Value::Mapping(entries) = value else {
        return Err("must be a mapping of extension names".to_string());
    };
    for (name, entry) in entries {
        let name = name.as_str().ok_or("extension names must be text")?;
        let Value::Mapping(fields) = entry else {
            return Err(format!("`{name}` must be a mapping"));
        };
        let only_enabled = fields.len() == 1 && fields.contains_key("enabled");
        if only_enabled {
            if !fields.get("enabled").is_some_and(Value::is_bool) {
                return Err(format!("`{name}.enabled` must be true or false"));
            }
            continue;
        }
        let mut named = fields.clone();
        if !named.contains_key("name") {
            named.insert(Value::from("name"), Value::from(name));
        }
        serde_yaml::from_value::<crate::config::ExtensionEntry>(Value::Mapping(named))
            .map_err(|error| format!("`{name}` is not a valid extension ({error})"))?;
    }
    Ok(value.clone())
}

/// The first key, at any depth, that names a secret or carries credentials.
fn secret_path(key: &str, value: &Value) -> Option<String> {
    if looks_secret(key) {
        return Some(key.to_string());
    }
    let Value::Mapping(fields) = value else {
        return None;
    };
    for (name, nested) in fields {
        let Some(name) = name.as_str() else { continue };
        let carries_values = matches!(name, "envs" | "headers")
            && nested.as_mapping().is_some_and(|map| !map.is_empty());
        if carries_values {
            return Some(format!("{key}.{name}"));
        }
        if let Some(path) = secret_path(name, nested) {
            return Some(format!("{key}.{path}"));
        }
    }
    None
}

/// Where a value set by the team file comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TeamSource {
    Default,
    Locked,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TeamConfig {
    pub path: PathBuf,
    defaults: Mapping,
    locked: Mapping,
}

impl TeamConfig {
    pub fn load(path: &Path) -> Result<TeamConfig, TeamConfigError> {
        let content = std::fs::read_to_string(path).map_err(|error| TeamConfigError {
            path: path.to_path_buf(),
            problem: TeamProblem::Unreadable(error.to_string()),
        })?;
        TeamConfig::parse(path, &content)
    }

    pub fn parse(path: &Path, content: &str) -> Result<TeamConfig, TeamConfigError> {
        let fail = |problem| TeamConfigError {
            path: path.to_path_buf(),
            problem,
        };
        let document: Value = serde_yaml::from_str(content)
            .map_err(|error| fail(TeamProblem::Syntax(error.to_string())))?;
        let root = match document {
            Value::Mapping(root) => root,
            Value::Null => Mapping::new(),
            _ => return Err(fail(TeamProblem::NotAMapping)),
        };
        let mut defaults = Mapping::new();
        let mut locked = Mapping::new();
        for (name, body) in root {
            let section = match name.as_str() {
                Some("defaults") => Section::Defaults,
                Some("locked") => Section::Locked,
                other => {
                    return Err(fail(TeamProblem::UnknownSection(
                        other.map_or_else(|| format!("{name:?}"), str::to_string),
                    )))
                }
            };
            let entries = match body {
                Value::Mapping(entries) => entries,
                Value::Null => Mapping::new(),
                _ => return Err(fail(TeamProblem::NotAMapping)),
            };
            let target = match section {
                Section::Defaults => &mut defaults,
                Section::Locked => &mut locked,
            };
            for (key, value) in entries {
                let key = key
                    .as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("{key:?}"));
                if let Some(secret) = secret_path(&key, &value) {
                    return Err(fail(TeamProblem::SecretKey {
                        section,
                        key: secret,
                    }));
                }
                if team_setting(&key).is_none() {
                    return Err(fail(TeamProblem::UnknownKey { section, key }));
                }
                if key == NEVER_ALLOW_KEY && section == Section::Defaults {
                    return Err(fail(TeamProblem::NeverAllowNotLocked));
                }
                let value = validate_setting(&key, &value).map_err(|reason| {
                    fail(TeamProblem::InvalidValue {
                        section,
                        key: key.clone(),
                        reason,
                    })
                })?;
                target.insert(Value::String(key), value);
            }
        }
        if let Some(key) = shared_setting(&defaults, &locked) {
            return Err(fail(TeamProblem::InBothSections(key)));
        }
        Ok(TeamConfig {
            path: path.to_path_buf(),
            defaults,
            locked,
        })
    }

    /// The defaults, merged below the user's own file.
    pub fn defaults_layer(&self) -> Mapping {
        self.defaults.clone()
    }

    /// The locked values, laid over everything else.
    pub fn locked_layer(&self) -> Mapping {
        let mut layer = self.locked.clone();
        layer.shift_remove(NEVER_ALLOW_KEY);
        layer
    }

    pub fn locked_value(&self, key: &str) -> Option<&Value> {
        self.locked.get(key)
    }

    pub fn default_value(&self, key: &str) -> Option<&Value> {
        self.defaults.get(key)
    }

    /// The value the team gives `key` and whether it is locked.
    pub fn value(&self, key: &str) -> Option<(&Value, TeamSource)> {
        self.locked_value(key)
            .map(|value| (value, TeamSource::Locked))
            .or_else(|| {
                self.default_value(key)
                    .map(|value| (value, TeamSource::Default))
            })
    }

    pub fn string(&self, key: &str) -> Option<(String, TeamSource)> {
        let (value, source) = self.value(key)?;
        match value {
            Value::String(text) => Some((text.clone(), source)),
            Value::Bool(flag) => Some((flag.to_string(), source)),
            Value::Number(number) => Some((number.to_string(), source)),
            _ => None,
        }
    }

    /// Whether anything at `path` (dotted, e.g. `connectors.gitlab.url`), or
    /// under it, or above it, is locked.
    pub fn is_locked(&self, path: &[&str]) -> bool {
        touches(&self.locked, path)
    }

    /// Where the team sets `path`, if it does.
    pub fn source_of(&self, path: &[&str]) -> Option<TeamSource> {
        if touches(&self.locked, path) {
            Some(TeamSource::Locked)
        } else if touches(&self.defaults, path) {
            Some(TeamSource::Default)
        } else {
            None
        }
    }

    pub fn never_allow(&self) -> Vec<String> {
        match self.locked.get(NEVER_ALLOW_KEY) {
            Some(Value::Sequence(rules)) => rules
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect(),
            _ => Vec::new(),
        }
    }

    pub fn label(&self) -> Option<String> {
        self.string(TEAM_LABEL_KEY).map(|(label, _)| label)
    }

    /// Every top-level key the team sets, with its section, in file order:
    /// locked keys first.
    pub fn keys(&self) -> Vec<(String, TeamSource)> {
        let named = |map: &Mapping, source| {
            map.keys()
                .filter_map(Value::as_str)
                .map(move |key| (key.to_string(), source))
                .collect::<Vec<_>>()
        };
        let mut keys = named(&self.locked, TeamSource::Locked);
        keys.extend(named(&self.defaults, TeamSource::Default));
        keys
    }
}

/// True when the tree holds a value at `path`, above it or below it.
fn touches(tree: &Mapping, path: &[&str]) -> bool {
    let Some((first, rest)) = path.split_first() else {
        return !tree.is_empty();
    };
    match tree.get(*first) {
        None => false,
        Some(Value::Mapping(nested)) => touches(nested, rest),
        Some(_) => true,
    }
}

/// The first setting both trees give, as a dotted path. Sections such as
/// `connectors` may appear in both as long as each field is set once.
fn shared_setting(first: &Mapping, second: &Mapping) -> Option<String> {
    first.iter().find_map(|(key, value)| {
        let other = second.get(key)?;
        let name = key.as_str().unwrap_or_default();
        match (value, other) {
            (Value::Mapping(nested), Value::Mapping(other_nested)) => {
                shared_setting(nested, other_nested).map(|inner| format!("{name}.{inner}"))
            }
            _ => Some(name.to_string()),
        }
    })
}

/// Lays `overlay` over `base`, mapping by mapping; any other value replaces.
pub fn deep_merge(base: &mut Mapping, overlay: Mapping) {
    for (key, value) in overlay {
        match (base.get_mut(&key), value) {
            (Some(Value::Mapping(existing)), Value::Mapping(nested)) => {
                deep_merge(existing, nested)
            }
            (_, value) => {
                base.insert(key, value);
            }
        }
    }
}

/// Reads `path` (dotted) in a mapping.
pub fn lookup<'a>(tree: &'a Mapping, path: &[&str]) -> Option<&'a Value> {
    let (first, rest) = path.split_first()?;
    let value = tree.get(*first)?;
    if rest.is_empty() {
        return Some(value);
    }
    lookup(value.as_mapping()?, rest)
}
