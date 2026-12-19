//! `kaji configure set | get | unset | secret …` and `--print-effective`:
//! the settings without a terminal, for scripts and IT rollouts. Values go
//! through the validators the settings hub and the team file use. Each
//! command returns what to print and a stable exit code instead of printing.

use std::collections::BTreeSet;

use kaji::config::team::{
    looks_secret, team_setting, validate_setting, SettingKind, TEAM_SETTINGS,
};
use kaji::config::{Config, ConfigError, ValueOrigin};
use serde_json::{json, Value};

use super::connectors::{self, ConnectorKind};

pub const EXIT_OK: i32 = 0;
/// `get` of a key with no value; `--check` with a failed item.
pub const EXIT_FAILED: i32 = 1;
/// Unknown key, invalid value, missing input.
pub const EXIT_INVALID: i32 = 2;
/// The team file locks the key.
pub const EXIT_LOCKED: i32 = 3;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum Format {
    #[default]
    Text,
    Json,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Outcome {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Outcome {
    fn ok(stdout: impl Into<String>) -> Outcome {
        Outcome {
            code: EXIT_OK,
            stdout: stdout.into(),
            stderr: String::new(),
        }
    }

    fn error(code: i32, message: impl Into<String>) -> Outcome {
        Outcome {
            code,
            stdout: String::new(),
            stderr: format!("error: {}", message.into()),
        }
    }

    fn with_note(mut self, note: impl Into<String>) -> Outcome {
        self.stderr = note.into();
        self
    }

    fn emit(format: Format, text: impl Into<String>, json: Value) -> Outcome {
        match format {
            Format::Text => Outcome::ok(text),
            Format::Json => Outcome::ok(json.to_string()),
        }
    }
}

/// Team keys `set`, `get` and `unset` refuse, each with its reason.
const NOT_SETTABLE_HERE: [(&str, &str); 2] = [
    (
        kaji::config::team::NEVER_ALLOW_KEY,
        "never_allow rules are edited in `kaji configure` (Permissions) or locked in the team file",
    ),
    (
        kaji::config::team::WEB_PROXY_KEY,
        "KAJI_WEB_PROXY is read from the environment or the team file only",
    ),
];

fn not_settable_reason(key: &str) -> Option<&'static str> {
    NOT_SETTABLE_HERE
        .iter()
        .find(|(name, _)| *name == key)
        .map(|(_, reason)| *reason)
}

/// A key `set`, `get` and `unset` accept.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Key {
    Setting(&'static str, SettingKind),
    Connector(ConnectorKind, String),
    Extension(String),
}

fn settable_keys() -> String {
    let mut keys: Vec<&str> = TEAM_SETTINGS
        .iter()
        .filter(|setting| {
            not_settable_reason(setting.key).is_none()
                && !matches!(
                    setting.kind,
                    SettingKind::Connectors | SettingKind::Extensions
                )
        })
        .map(|setting| setting.key)
        .collect();
    keys.push("connectors.<gitlab|redmine|sonarqube|okd>.<url|ca_cert_path|namespaces>");
    keys.push("extensions.<name>.enabled");
    keys.join(", ")
}

fn parse_key(key: &str) -> Result<Key, Outcome> {
    if looks_secret(key) {
        return Err(Outcome::error(
            EXIT_INVALID,
            format!(
                "{key} is a secret: use `kaji configure secret set {key}`, which reads the value from stdin"
            ),
        ));
    }
    let parts: Vec<&str> = key.split('.').collect();
    let unknown = || {
        Outcome::error(
            EXIT_INVALID,
            format!(
                "unknown setting `{key}`; settable keys: {}",
                settable_keys()
            ),
        )
    };
    match parts.as_slice() {
        ["connectors", name, field] => {
            let kind = ConnectorKind::from_config_name(name).ok_or_else(unknown)?;
            if !connectors::CONNECTOR_FIELDS.contains(field) {
                return Err(unknown());
            }
            Ok(Key::Connector(kind, field.to_string()))
        }
        ["extensions", name, "enabled"] => Ok(Key::Extension(name.to_string())),
        [name] if not_settable_reason(name).is_some() => Err(Outcome::error(
            EXIT_INVALID,
            not_settable_reason(name).unwrap_or_default(),
        )),
        [name] => match team_setting(name) {
            Some(setting)
                if !matches!(
                    setting.kind,
                    SettingKind::Connectors | SettingKind::Extensions
                ) =>
            {
                Ok(Key::Setting(setting.key, setting.kind))
            }
            _ => Err(unknown()),
        },
        _ => Err(unknown()),
    }
}

fn locked(config: &Config, path: &[&str]) -> Option<Outcome> {
    let team = config.team()?;
    team.is_locked(path).then(|| {
        Outcome::error(
            EXIT_LOCKED,
            format!(
                "{} is locked by the team file {}",
                path.join("."),
                team.path.display()
            ),
        )
    })
}

fn config_error(error: ConfigError) -> Outcome {
    match error {
        ConfigError::Locked { .. } => Outcome::error(EXIT_LOCKED, error.to_string()),
        error => Outcome::error(EXIT_FAILED, error.to_string()),
    }
}

/// The text of a value as typed, read as its kind expects.
fn typed_value(kind: SettingKind, raw: &str) -> serde_yaml::Value {
    match kind {
        SettingKind::Models | SettingKind::Rules => serde_yaml::Value::Sequence(
            raw.split(',')
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(|item| serde_yaml::Value::String(item.to_string()))
                .collect(),
        ),
        _ => serde_yaml::Value::String(raw.trim().to_string()),
    }
}

pub fn origin_word(origin: Option<&ValueOrigin>) -> String {
    match origin {
        Some(ValueOrigin::TeamLocked) => "team (locked)".to_string(),
        Some(ValueOrigin::TeamDefault) => "team (default)".to_string(),
        Some(ValueOrigin::User) => "user".to_string(),
        Some(ValueOrigin::Environment) => "environment".to_string(),
        Some(ValueOrigin::System) => "system".to_string(),
        Some(ValueOrigin::File(path)) => format!("file {}", path.display()),
        None => "default".to_string(),
    }
}

fn provider_origin(config: &Config) -> Option<ValueOrigin> {
    if config.is_locked(&["KAJI_PROVIDER"]) {
        return Some(ValueOrigin::TeamLocked);
    }
    if std::env::var_os("KAJI_PROVIDER").is_some() {
        return Some(ValueOrigin::Environment);
    }
    config
        .value_origin(&["active_provider"])
        .or_else(|| config.value_origin(&["KAJI_PROVIDER"]))
}

fn model_origin(config: &Config) -> Option<ValueOrigin> {
    if config.is_locked(&["KAJI_MODEL"]) {
        return Some(ValueOrigin::TeamLocked);
    }
    if std::env::var_os("KAJI_MODEL").is_some() {
        return Some(ValueOrigin::Environment);
    }
    let from_entry = config.get_kaji_provider().ok().and_then(|provider| {
        let entry = kaji::config::get_provider_entry(config, &provider)?;
        (!entry.model.is_empty())
            .then(|| config.value_origin(&["providers", provider.as_str(), "model"]))
            .flatten()
    });
    from_entry.or_else(|| config.value_origin(&["KAJI_MODEL"]))
}

fn plain(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(items) => items.iter().map(plain).collect::<Vec<_>>().join(","),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// The effective value of a key and where it comes from.
fn effective(config: &Config, key: &Key) -> Option<(Value, Option<ValueOrigin>)> {
    match key {
        Key::Setting("KAJI_PROVIDER", _) => config
            .get_kaji_provider()
            .ok()
            .map(|provider| (Value::String(provider), provider_origin(config))),
        Key::Setting("KAJI_MODEL", _) => config
            .get_kaji_model()
            .ok()
            .map(|model| (Value::String(model), model_origin(config))),
        Key::Setting(name, _) => config
            .get_param::<Value>(name)
            .ok()
            .map(|value| (value, config.value_origin(&[*name]))),
        Key::Connector(kind, field) => {
            let section = connectors::read_section(config);
            let value = section
                .get(kind.config_name())?
                .get(field.as_str())?
                .clone();
            Some((
                value,
                config.value_origin(&["connectors", kind.config_name(), field.as_str()]),
            ))
        }
        Key::Extension(name) => kaji::config::get_all_extensions()
            .into_iter()
            .find(|entry| kaji::config::extensions::name_to_key(&entry.config.name()) == *name)
            .map(|entry| {
                (
                    Value::Bool(entry.enabled),
                    config.value_origin(&["extensions", name.as_str(), "enabled"]),
                )
            }),
    }
}

pub fn get(config: &Config, key: &str, format: Format) -> Outcome {
    let parsed = match parse_key(key) {
        Ok(parsed) => parsed,
        Err(outcome) => return outcome,
    };
    match effective(config, &parsed) {
        Some((value, origin)) => Outcome::emit(
            format,
            plain(&value),
            json!({"key": key, "value": value, "source": origin_word(origin.as_ref())}),
        ),
        None => {
            let mut outcome = Outcome::emit(
                format,
                "",
                json!({"key": key, "value": Value::Null, "source": Value::Null}),
            );
            outcome.code = EXIT_FAILED;
            outcome.with_note(format!("{key} is not set"))
        }
    }
}

/// `known_providers` lists the provider ids `KAJI_PROVIDER` may take.
pub fn set(
    config: &Config,
    key: &str,
    raw: &str,
    known_providers: &[String],
    format: Format,
) -> Outcome {
    let parsed = match parse_key(key) {
        Ok(parsed) => parsed,
        Err(outcome) => return outcome,
    };
    let written = match &parsed {
        Key::Setting(name, kind) => {
            if let Some(outcome) = locked(config, &[*name]) {
                return outcome;
            }
            let value = match validate_setting(name, &typed_value(*kind, raw)) {
                Ok(value) => value,
                Err(reason) => return Outcome::error(EXIT_INVALID, format!("{name}: {reason}")),
            };
            if let Some(reason) = hub_rule(name, &value, known_providers) {
                return Outcome::error(EXIT_INVALID, format!("{name}: {reason}"));
            }
            let result = match *name {
                "KAJI_PROVIDER" => config.set_kaji_provider(raw.trim()),
                "KAJI_MODEL" => set_model(config, raw.trim()),
                name => config.set_param(name, &value),
            };
            if let Err(error) = result {
                return config_error(error);
            }
            serde_json::to_value(&value).unwrap_or(Value::Null)
        }
        Key::Connector(kind, field) => {
            if let Some(outcome) =
                locked(config, &["connectors", kind.config_name(), field.as_str()])
            {
                return outcome;
            }
            let section = match connectors::section_with_field(
                connectors::user_section(config),
                *kind,
                field,
                Some(raw.trim()),
            ) {
                Ok(section) => section,
                Err(error) => return Outcome::error(EXIT_INVALID, keyed_error(key, &error)),
            };
            let value = section
                .get(kind.config_name())
                .and_then(|entry| entry.get(field.as_str()))
                .cloned()
                .unwrap_or(Value::Null);
            if let Err(error) = config.set_param(
                kaji::config::connectors::CONNECTORS_CONFIG_KEY,
                Value::Object(section),
            ) {
                return config_error(error);
            }
            value
        }
        Key::Extension(name) => {
            if let Some(outcome) = locked(config, &["extensions", name.as_str()]) {
                return outcome;
            }
            let enabled = match raw.trim() {
                "true" => true,
                "false" => false,
                _ => return Outcome::error(EXIT_INVALID, format!("{key}: must be true or false")),
            };
            if !kaji::config::set_extension_enabled(name, enabled) {
                return Outcome::error(
                    EXIT_INVALID,
                    format!("no extension `{name}` is configured; `kaji configure` lists them"),
                );
            }
            Value::Bool(enabled)
        }
    };
    let path = config.path();
    Outcome::emit(
        format,
        format!("{key} = {} (saved to {path})", plain(&written)),
        json!({"key": key, "value": written, "saved_to": path}),
    )
}

/// Checks the hub makes beyond the value's shape.
fn hub_rule(name: &str, value: &serde_yaml::Value, known_providers: &[String]) -> Option<String> {
    let text = value.as_str().unwrap_or_default();
    match name {
        "KAJI_PROVIDER" if !known_providers.iter().any(|known| known == text) => Some(format!(
            "unknown provider `{text}`; `kaji configure` lists them"
        )),
        "KAJI_CA_CERT_PATH" if !std::path::Path::new(text).is_file() => {
            Some(format!("{text} is not a readable file"))
        }
        _ => None,
    }
}

/// The model of the active provider, without pinning a provider the user's
/// file does not name.
fn set_model(config: &Config, model: &str) -> Result<(), ConfigError> {
    let Ok(provider) = config.get_kaji_provider() else {
        return config.set_param("KAJI_MODEL", model);
    };
    if let Some(team) = config.team() {
        if config
            .locked_string("KAJI_MODEL")
            .is_some_and(|locked| locked != model)
        {
            return Err(ConfigError::Locked {
                key: "KAJI_MODEL".to_string(),
                path: team.path.display().to_string(),
            });
        }
    }
    let mut entry = kaji::config::get_provider_entry(config, &provider).unwrap_or(
        kaji::config::ProviderEntry {
            enabled: true,
            model: String::new(),
            configured: true,
        },
    );
    entry.model = model.to_string();
    kaji::config::set_provider_entry(config, &provider, &entry)
}

pub fn unset(config: &Config, key: &str, format: Format) -> Outcome {
    let parsed = match parse_key(key) {
        Ok(parsed) => parsed,
        Err(outcome) => return outcome,
    };
    let was_set = |name: &str| config.get_user_param::<Value>(name).is_ok();
    let removed = match &parsed {
        Key::Setting(name, _) => {
            if let Some(outcome) = locked(config, &[*name]) {
                return outcome;
            }
            let names: Vec<&str> = match *name {
                "KAJI_PROVIDER" => vec!["active_provider", "KAJI_PROVIDER"],
                other => vec![other],
            };
            let present = names.iter().copied().any(was_set)
                || (*name == "KAJI_MODEL" && clear_entry_model(config));
            for name in names {
                if let Err(error) = config.delete(name) {
                    return config_error(error);
                }
            }
            present
        }
        Key::Connector(kind, field) => {
            if let Some(outcome) =
                locked(config, &["connectors", kind.config_name(), field.as_str()])
            {
                return outcome;
            }
            let section = connectors::user_section(config);
            let present = section
                .get(kind.config_name())
                .and_then(|entry| entry.get(field.as_str()))
                .is_some();
            let result = match connectors::section_with_field(section, *kind, field, None) {
                Ok(section) if section.is_empty() => {
                    config.delete(kaji::config::connectors::CONNECTORS_CONFIG_KEY)
                }
                Ok(section) => config.set_param(
                    kaji::config::connectors::CONNECTORS_CONFIG_KEY,
                    Value::Object(section),
                ),
                Err(error) => return Outcome::error(EXIT_INVALID, keyed_error(key, &error)),
            };
            if let Err(error) = result {
                return config_error(error);
            }
            present
        }
        Key::Extension(_) => {
            return Outcome::error(
                EXIT_INVALID,
                format!("{key} cannot be unset; use `kaji configure set {key} false`"),
            )
        }
    };
    let path = config.path();
    let now = effective(config, &parsed)
        .map(|(value, origin)| {
            format!("; now {} ({})", plain(&value), origin_word(origin.as_ref()))
        })
        .unwrap_or_default();
    let text = if removed {
        format!("{key} removed from {path}{now}")
    } else {
        format!("{key} was not set in {path}{now}")
    };
    Outcome::emit(
        format,
        text,
        json!({"key": key, "removed": removed, "file": path}),
    )
}

fn clear_entry_model(config: &Config) -> bool {
    let Ok(provider) = config.get_kaji_provider() else {
        return false;
    };
    let entries = config
        .get_user_param::<serde_yaml::Mapping>("providers")
        .unwrap_or_default();
    let Some(mut entry) = entries
        .get(provider.as_str())
        .and_then(|entry| serde_yaml::from_value::<kaji::config::ProviderEntry>(entry.clone()).ok())
        .filter(|entry| !entry.model.is_empty())
    else {
        return false;
    };
    entry.model.clear();
    kaji::config::set_provider_entry(config, &provider, &entry).is_ok()
}

/// A name a secret can be stored under.
fn valid_secret_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

fn check_secret_name(name: &str) -> Option<Outcome> {
    if !valid_secret_name(name) {
        return Some(Outcome::error(
            EXIT_INVALID,
            format!("`{name}` is not a secret name (letters, digits and _)"),
        ));
    }
    team_setting(name).map(|_| {
        Outcome::error(
            EXIT_INVALID,
            format!("{name} is not a secret: use `kaji configure set {name} <value>`"),
        )
    })
}

/// Stores `input` (what was read from stdin, final line break removed)
/// under `name`. The value is never printed.
pub fn secret_set(config: &Config, name: &str, input: &str, format: Format) -> Outcome {
    if let Some(outcome) = check_secret_name(name) {
        return outcome;
    }
    let value = input.trim_end_matches(['\n', '\r']);
    if value.trim().is_empty() {
        return Outcome::error(
            EXIT_INVALID,
            format!("no value on stdin; for example: kaji configure secret set {name} < file"),
        );
    }
    if let Some(dir) = std::path::Path::new(&config.path()).parent() {
        if let Err(error) = std::fs::create_dir_all(dir) {
            return Outcome::error(EXIT_FAILED, format!("{}: {error}", dir.display()));
        }
    }
    let note = match config.set_secret(name, &value) {
        Ok(()) => String::new(),
        Err(ConfigError::FallbackToFileStorage) => format!(
            "note: the system keyring is not available, {name} was saved in the plain text file {}",
            kaji::config::paths::Paths::config_dir()
                .join("secrets.yaml")
                .display()
        ),
        Err(error) => return Outcome::error(EXIT_FAILED, format!("{name} was not saved: {error}")),
    };
    Outcome::emit(
        format,
        format!("{name} saved"),
        json!({"name": name, "saved": true}),
    )
    .with_note(note)
}

pub fn secret_unset(config: &Config, name: &str, format: Format) -> Outcome {
    if let Some(outcome) = check_secret_name(name) {
        return outcome;
    }
    let stored = config
        .all_secrets()
        .map(|secrets| secrets.contains_key(name))
        .unwrap_or(false);
    if stored {
        match config.delete_secret(name) {
            Ok(()) | Err(ConfigError::FallbackToFileStorage) => {}
            Err(error) => {
                return Outcome::error(EXIT_FAILED, format!("{name} was not removed: {error}"))
            }
        }
    }
    let text = if stored {
        format!("{name} removed")
    } else {
        format!("{name} was not stored")
    };
    let note = if std::env::var_os(name).is_some() {
        format!("note: {name} is still set in your environment")
    } else {
        String::new()
    };
    Outcome::emit(format, text, json!({"name": name, "removed": stored})).with_note(note)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretState {
    pub name: String,
    /// `environment` or `secret store`, when set.
    pub source: Option<&'static str>,
}

/// `known` (the names kaji reads) first, then any other stored name.
pub fn secret_states(config: &Config, known: &[String]) -> Vec<SecretState> {
    let stored: BTreeSet<String> = config
        .all_secrets()
        .map(|secrets| secrets.into_keys().collect())
        .unwrap_or_default();
    let mut names: Vec<String> = Vec::new();
    for name in known.iter().chain(stored.iter()) {
        if !names.contains(name) {
            names.push(name.clone());
        }
    }
    names
        .into_iter()
        .map(|name| {
            let source = if std::env::var(&name).is_ok_and(|value| !value.is_empty()) {
                Some("environment")
            } else if stored.contains(&name) {
                Some("secret store")
            } else {
                None
            };
            SecretState { name, source }
        })
        .collect()
}

fn aligned(rows: &[[String; 3]]) -> String {
    let width = |column: usize| {
        rows.iter()
            .map(|row| row[column].chars().count())
            .max()
            .unwrap_or(0)
    };
    let (first, second) = (width(0), width(1));
    rows.iter()
        .map(|row| {
            format!("{:<first$}  {:<second$}  {}", row[0], row[1], row[2])
                .trim_end()
                .to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn secret_list(config: &Config, known: &[String], format: Format) -> Outcome {
    let states = secret_states(config, known);
    let text = states
        .iter()
        .map(|state| {
            let set = match state.source {
                Some(source) => format!("set ({source})"),
                None => "not set".to_string(),
            };
            [state.name.clone(), set, String::new()]
        })
        .collect::<Vec<_>>();
    let json = json!({"secrets": states.iter().map(|state| json!({
        "name": state.name,
        "set": state.source.is_some(),
        "source": state.source,
    })).collect::<Vec<_>>()});
    Outcome::emit(format, aligned(&text), json)
}

/// Settings shown even when nothing sets them.
const ALWAYS_SHOWN: [&str; 6] = [
    "KAJI_PROVIDER",
    "KAJI_MODEL",
    "KAJI_MODE",
    "KAJI_SHELL_SANDBOX",
    "KAJI_CA_CERT_PATH",
    "otel_exporter_otlp_endpoint",
];

/// Extra model calls kaji makes only when a setting turns them on.
const OFF_BY_DEFAULT: [&str; 3] = [
    kaji::context_mgmt::TOOL_PAIR_SUMMARIZATION_KEY,
    kaji::kaji::MEMORY_CURATION_KEY,
    kaji::session::MODEL_SESSION_NAMING_KEY,
];

/// Every setting with its value and where it comes from; secrets show as
/// set or not set only.
pub fn print_effective(config: &Config, secret_names: &[String], format: Format) -> Outcome {
    let mut rows: Vec<(String, Value, String)> = Vec::new();
    for setting in TEAM_SETTINGS {
        match setting.kind {
            SettingKind::Connectors => {
                for kind in ConnectorKind::ALL {
                    for field in connectors::CONNECTOR_FIELDS {
                        let key = Key::Connector(kind, field.to_string());
                        if let Some((value, origin)) = effective(config, &key) {
                            rows.push((
                                format!("connectors.{}.{field}", kind.config_name()),
                                value,
                                origin_word(origin.as_ref()),
                            ));
                        }
                    }
                }
            }
            SettingKind::Extensions => {
                for entry in kaji::config::get_all_extensions() {
                    let name = kaji::config::extensions::name_to_key(&entry.config.name());
                    let origin = config.value_origin(&["extensions", name.as_str(), "enabled"]);
                    rows.push((
                        format!("extensions.{name}.enabled"),
                        Value::Bool(entry.enabled),
                        origin_word(origin.as_ref()),
                    ));
                }
            }
            SettingKind::Rules => {
                let rules = config
                    .team()
                    .map(|team| team.never_allow())
                    .unwrap_or_default();
                if !rules.is_empty() {
                    rows.push((
                        "never_allow (team)".to_string(),
                        json!(rules),
                        "team (locked)".to_string(),
                    ));
                }
            }
            _ => {
                let key = Key::Setting(setting.key, setting.kind);
                match effective(config, &key) {
                    Some((value, origin)) => {
                        rows.push((setting.key.to_string(), value, origin_word(origin.as_ref())))
                    }
                    None if ALWAYS_SHOWN.contains(&setting.key) => {
                        rows.push((setting.key.to_string(), Value::Null, "not set".to_string()))
                    }
                    None if OFF_BY_DEFAULT.contains(&setting.key) => rows.push((
                        setting.key.to_string(),
                        Value::Bool(false),
                        "default".to_string(),
                    )),
                    None => {}
                }
            }
        }
    }
    let secrets = secret_states(config, secret_names);
    match format {
        Format::Json => {
            let mut settings: Vec<Value> = rows
                .iter()
                .map(|(key, value, source)| {
                    json!({"key": key, "value": value, "source": source, "secret": false})
                })
                .collect();
            settings.extend(secrets.iter().map(|state| {
                json!({
                    "key": state.name,
                    "value": if state.source.is_some() { "set" } else { "not set" },
                    "source": state.source,
                    "secret": true,
                })
            }));
            Outcome::ok(json!({"settings": settings}).to_string())
        }
        Format::Text => {
            let mut table: Vec<[String; 3]> =
                vec![["KEY".to_string(), "VALUE".to_string(), "SOURCE".to_string()]];
            table.extend(rows.iter().map(|(key, value, source)| {
                let shown = if value.is_null() {
                    "-".to_string()
                } else {
                    plain(value)
                };
                [key.clone(), shown, source.clone()]
            }));
            table.extend(secrets.iter().map(|state| {
                [
                    state.name.clone(),
                    if state.source.is_some() {
                        "set"
                    } else {
                        "not set"
                    }
                    .to_string(),
                    state.source.unwrap_or("-").to_string(),
                ]
            }));
            Outcome::ok(aligned(&table))
        }
    }
}

/// An error names its key once: a message that already starts with it is
/// not prefixed again.
fn keyed_error(key: &str, error: &anyhow::Error) -> String {
    let message = format!("{error:#}");
    if message.starts_with(key) {
        message
    } else {
        format!("{key}: {message}")
    }
}

#[cfg(test)]
mod keyed_error_tests {
    use super::*;

    #[test]
    fn an_error_names_its_key_once() {
        let error = anyhow::anyhow!("connectors.gitlab.url must use https (got http)");
        assert_eq!(
            keyed_error("connectors.gitlab.url", &error),
            "connectors.gitlab.url must use https (got http)"
        );
        let error = anyhow::anyhow!("not a number");
        assert_eq!(keyed_error("KAJI_X", &error), "KAJI_X: not a number");
    }
}
