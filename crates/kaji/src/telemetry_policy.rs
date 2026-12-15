//! What kaji may put in exported OpenTelemetry data: the single switch for
//! conversation content, and the pseudonymous identifiers that stand in for
//! the raw OS user name and project path.

use crate::utils::bytes_to_hex;
use sha2::{Digest, Sha256};
use std::path::Path;

/// The one switch for prompts, responses, tool arguments and tool results in
/// OTLP export (span attributes, span events and log records). Off unless set
/// to `true`.
pub const CAPTURE_MESSAGE_CONTENT_ENV: &str = "OTEL_INSTRUMENTATION_GENAI_CAPTURE_MESSAGE_CONTENT";

pub fn capture_message_content() -> bool {
    std::env::var(CAPTURE_MESSAGE_CONTENT_ENV).is_ok_and(|value| capture_enabled_by(&value))
}

/// The config key holding the content switch when the variable is absent.
pub const CAPTURE_MESSAGE_CONTENT_KEY: &str = "otel_instrumentation_genai_capture_message_content";
pub const OTLP_ENDPOINT_KEY: &str = "otel_exporter_otlp_endpoint";
pub const OTLP_TIMEOUT_KEY: &str = "otel_exporter_otlp_timeout";
const RESOURCE_ATTRIBUTES_ENV: &str = "OTEL_RESOURCE_ATTRIBUTES";
pub const TEAM_RESOURCE_ATTRIBUTE: &str = "kaji.team";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingSource {
    Locked,
    Environment,
    Config,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sourced<T> {
    pub value: T,
    pub source: SettingSource,
}

/// The telemetry settings as the exporter applies them. Each one is the
/// value the team file locks, else its environment variable (the key in upper
/// case), else the config files. The settings hub, `kaji configure --check`,
/// the metric labels and [`apply_config`] all read them here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TelemetrySettings {
    pub endpoint: Option<Sourced<String>>,
    pub timeout: Option<Sourced<String>>,
    pub capture: Sourced<bool>,
    pub team: Option<Sourced<String>>,
    /// A team label that is set but breaks [`crate::config::team::TEAM_LABEL_RULE`],
    /// so it is not exported.
    pub rejected_team: Option<String>,
}

fn scalar_text(value: serde_yaml::Value) -> Option<String> {
    match value {
        serde_yaml::Value::String(text) => Some(text),
        serde_yaml::Value::Bool(flag) => Some(flag.to_string()),
        serde_yaml::Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn non_empty(value: String) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_string())
}

fn text_setting(
    config: &crate::config::Config,
    env: &dyn Fn(&str) -> Option<String>,
    key: &str,
) -> Option<Sourced<String>> {
    let sourced = |value, source| Sourced { value, source };
    if let Some(locked) = config.locked_string(key).and_then(non_empty) {
        return Some(sourced(locked, SettingSource::Locked));
    }
    if let Some(value) = env(&key.to_uppercase()).and_then(non_empty) {
        return Some(sourced(value, SettingSource::Environment));
    }
    config
        .get_param_from_files::<serde_yaml::Value>(key)
        .ok()
        .and_then(scalar_text)
        .and_then(non_empty)
        .map(|value| sourced(value, SettingSource::Config))
}

impl TelemetrySettings {
    pub fn resolve(
        config: &crate::config::Config,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> TelemetrySettings {
        let capture = match config.locked_string(CAPTURE_MESSAGE_CONTENT_KEY) {
            Some(locked) => Sourced {
                value: capture_enabled_by(locked.trim()),
                source: SettingSource::Locked,
            },
            None => match env(CAPTURE_MESSAGE_CONTENT_ENV) {
                Some(value) => Sourced {
                    value: capture_enabled_by(&value),
                    source: SettingSource::Environment,
                },
                None => Sourced {
                    value: config
                        .get_param_from_files::<bool>(CAPTURE_MESSAGE_CONTENT_KEY)
                        .unwrap_or(false),
                    source: SettingSource::Config,
                },
            },
        };
        let (team, rejected_team) =
            match text_setting(config, env, crate::config::team::TEAM_LABEL_KEY) {
                Some(team) if crate::config::team::is_team_label(&team.value) => (Some(team), None),
                Some(team) => (None, Some(team.value)),
                None => (None, None),
            };
        TelemetrySettings {
            endpoint: text_setting(config, env, OTLP_ENDPOINT_KEY),
            timeout: text_setting(config, env, OTLP_TIMEOUT_KEY),
            capture,
            team,
            rejected_team,
        }
    }

    /// The settings for the environment this process started with.
    pub fn current(config: &crate::config::Config) -> TelemetrySettings {
        Self::resolve(config, &startup_env)
    }
}

/// Variables [`apply_config`] wrote: the value each had before, and the
/// value written.
static WRITTEN: std::sync::Mutex<std::collections::BTreeMap<String, (Option<String>, String)>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

fn value_before_kaji(
    written: &std::collections::BTreeMap<String, (Option<String>, String)>,
    name: &str,
) -> Option<String> {
    let current = std::env::var(name).ok();
    match written.get(name) {
        Some((before, wrote)) if current.as_deref() == Some(wrote) => before.clone(),
        _ => current,
    }
}

/// The value of `name` as the user set it: what [`apply_config`] wrote into
/// the environment for the exporter does not count as the environment.
pub fn startup_env(name: &str) -> Option<String> {
    value_before_kaji(&WRITTEN.lock().unwrap(), name)
}

fn write_env(name: &str, value: &str) {
    let mut written = WRITTEN.lock().unwrap();
    let before = value_before_kaji(&written, name);
    std::env::set_var(name, value);
    written.insert(name.to_string(), (before, value.to_string()));
}

/// Hands the effective telemetry settings to the exporter, which reads the
/// environment: collector endpoint and timeout, content switch and team label.
/// Every entry point (CLI, ACP server, OTLP setup) calls it before telemetry
/// starts; calling it again changes nothing.
pub fn apply_config(config: &crate::config::Config) {
    let settings = TelemetrySettings::current(config);
    for (setting, key) in [
        (&settings.endpoint, OTLP_ENDPOINT_KEY),
        (&settings.timeout, OTLP_TIMEOUT_KEY),
    ] {
        if let Some(setting) = setting.as_ref() {
            if setting.source != SettingSource::Environment {
                write_env(&key.to_uppercase(), &setting.value);
            }
        }
    }
    match settings.capture {
        Sourced {
            value,
            source: SettingSource::Locked,
        } => write_env(CAPTURE_MESSAGE_CONTENT_ENV, &value.to_string()),
        Sourced {
            value: true,
            source: SettingSource::Config,
        } => write_env(CAPTURE_MESSAGE_CONTENT_ENV, "true"),
        _ => {}
    }
    if let Some(team) = &settings.team {
        let existing = startup_env(RESOURCE_ATTRIBUTES_ENV).unwrap_or_default();
        write_env(
            RESOURCE_ATTRIBUTES_ENV,
            &with_team_attribute(&existing, &team.value),
        );
    }
}

/// `attributes` (the `OTEL_RESOURCE_ATTRIBUTES` syntax) with `kaji.team`
/// set to `label`, replacing any earlier value.
pub fn with_team_attribute(attributes: &str, label: &str) -> String {
    let mut parts: Vec<String> = attributes
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .filter(|part| {
            part.split_once('=')
                .is_none_or(|(name, _)| name.trim() != TEAM_RESOURCE_ATTRIBUTE)
        })
        .map(str::to_string)
        .collect();
    parts.push(format!("{TEAM_RESOURCE_ATTRIBUTE}={label}"));
    parts.join(",")
}

/// How a value of the switch reads. A set variable decides even when it is
/// empty or not `true`: a value saved in the configuration only applies when
/// the variable is absent.
pub fn capture_enabled_by(value: &str) -> bool {
    value.eq_ignore_ascii_case("true")
}

fn short_hash(domain: &str, value: &str) -> String {
    let digest = Sha256::digest(format!("{domain}\0{value}").as_bytes());
    bytes_to_hex(digest).chars().take(16).collect()
}

/// Stable pseudonym of the local OS user: the same login always yields the
/// same value, and the value does not reveal the login.
pub fn user_hash() -> String {
    short_hash("kaji.user", &crate::session_context::session_user())
}

/// Stable pseudonym of the project: the git root containing `working_dir`,
/// or `working_dir` itself outside a repository.
pub fn project_hash(working_dir: &Path) -> String {
    let root = crate::config::paths::find_git_root(working_dir).unwrap_or(working_dir);
    short_hash("kaji.project", &root.to_string_lossy())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_team_label_joins_the_resource_attributes_once() {
        assert_eq!(with_team_attribute("", "platform"), "kaji.team=platform");
        assert_eq!(
            with_team_attribute("deployment.environment=prod, kaji.team=old", "platform"),
            "deployment.environment=prod,kaji.team=platform"
        );
    }

    #[test]
    fn identifiers_are_stable_and_do_not_reveal_their_input() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("a/b");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();

        let from_root = project_hash(dir.path());
        assert_eq!(project_hash(&nested), from_root);
        assert_eq!(from_root.len(), 16);
        assert!(!from_root.contains(&*dir.path().to_string_lossy()));

        assert_eq!(user_hash(), user_hash());
        assert_ne!(user_hash(), crate::session_context::session_user());
        assert_ne!(
            short_hash("kaji.user", "x"),
            short_hash("kaji.project", "x")
        );
    }
}
