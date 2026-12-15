//! What the team file means for the first-run wizard and the settings hub:
//! the answers it already gives, the one-screen summary shown before asking
//! for the developer's own keys, and which hub rows it locks.

use kaji::config::team::{TeamConfig, TeamSource, TEAM_SETTINGS};
use kaji::config::{Config, KajiMode};
use serde_yaml::Value;

use super::connectors::ConnectorKind;
use super::rows::{label_width, layout, row, screen, Screen};
use super::settings::mode_name;

/// The wizard answers the team file gives. A step whose answer is here is
/// not asked.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TeamPreset {
    pub provider: Option<String>,
    pub model: Option<String>,
    pub mode: Option<KajiMode>,
    /// Connectors whose address the team file sets: only their token is asked.
    pub connectors: Vec<ConnectorKind>,
}

impl TeamPreset {
    pub fn from_team(team: &TeamConfig) -> TeamPreset {
        let text = |key: &str| team.string(key).map(|(value, _)| value);
        let connectors = ConnectorKind::ALL
            .into_iter()
            .filter(|kind| {
                team.value("connectors").is_some_and(|(section, _)| {
                    section
                        .get(kind.config_name())
                        .and_then(|entry| entry.get("url"))
                        .and_then(Value::as_str)
                        .is_some_and(|url| !url.trim().is_empty())
                })
            })
            .collect();
        TeamPreset {
            provider: text("KAJI_PROVIDER"),
            model: text("KAJI_MODEL"),
            mode: text("KAJI_MODE")
                .and_then(|mode| serde_yaml::from_value(Value::String(mode)).ok()),
            connectors,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SummaryRow {
    pub label: String,
    pub value: String,
    pub source: TeamSource,
}

fn source_word(source: TeamSource) -> &'static str {
    match source {
        TeamSource::Locked => "locked",
        TeamSource::Default => "default",
    }
}

fn join(value: &Value) -> String {
    match value {
        Value::Sequence(items) => items
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(", "),
        Value::String(text) => text.clone(),
        Value::Bool(flag) => if *flag { "on" } else { "off" }.to_string(),
        Value::Number(number) => number.to_string(),
        _ => String::new(),
    }
}

fn connector_names(section: &Value) -> String {
    ConnectorKind::ALL
        .into_iter()
        .filter(|kind| {
            section
                .get(kind.config_name())
                .and_then(|entry| entry.get("url"))
                .is_some()
        })
        .map(ConnectorKind::label)
        .collect::<Vec<_>>()
        .join(", ")
}

fn extension_states(section: &Value) -> String {
    section
        .as_mapping()
        .map(|entries| {
            entries
                .iter()
                .filter_map(|(name, entry)| {
                    let state = match entry.get("enabled").and_then(Value::as_bool) {
                        Some(false) => "off",
                        _ => "on",
                    };
                    Some(format!("{} {state}", name.as_str()?))
                })
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default()
}

/// One row per setting the team file gives, in the order of
/// [`TEAM_SETTINGS`]. `provider_name` turns a provider id into its name.
pub fn summary_rows(team: &TeamConfig, provider_name: &dyn Fn(&str) -> String) -> Vec<SummaryRow> {
    TEAM_SETTINGS
        .iter()
        .filter_map(|setting| {
            let (value, source) = team.value(setting.key)?;
            let (label, shown) = match setting.key {
                "KAJI_PROVIDER" => ("Provider".to_string(), provider_name(&join(value))),
                "KAJI_MODEL" => ("Model".to_string(), join(value)),
                kaji::config::team::RECOMMENDED_MODELS_KEY => {
                    ("Model list".to_string(), join(value))
                }
                "KAJI_MODE" => {
                    let mode = serde_yaml::from_value::<KajiMode>(value.clone())
                        .map(mode_name)
                        .unwrap_or_default();
                    ("Permission".to_string(), mode.to_string())
                }
                kaji::config::team::NEVER_ALLOW_KEY => {
                    let count = value.as_sequence().map_or(0, Vec::len);
                    let rules = if count == 1 { "rule" } else { "rules" };
                    ("Never allow".to_string(), format!("{count} {rules}"))
                }
                kaji::config::team::SHELL_SANDBOX_KEY => ("Shell sandbox".to_string(), join(value)),
                "connectors" => ("Connectors".to_string(), connector_names(value)),
                "KAJI_CA_CERT_PATH" => ("Company CA".to_string(), join(value)),
                "otel_exporter_otlp_endpoint" => ("Telemetry".to_string(), join(value)),
                "otel_exporter_otlp_timeout" => ("OTLP timeout".to_string(), join(value)),
                "otel_instrumentation_genai_capture_message_content" => {
                    ("Content export".to_string(), join(value))
                }
                kaji::config::team::TEAM_LABEL_KEY => ("Team label".to_string(), join(value)),
                "extensions" => ("Extensions".to_string(), extension_states(value)),
                key => (key.to_string(), join(value)),
            };
            Some(SummaryRow {
                label,
                value: shown,
                source,
            })
        })
        .collect()
}

/// The body of the team summary: one line per setting with `locked` or
/// `default`, then what is still needed from the developer.
pub fn summary_body(rows: &[SummaryRow], missing: &[String], columns: usize) -> String {
    let total = label_width(columns);
    let mut lines: Vec<String> = rows
        .iter()
        .map(|row| {
            let value_width = total.saturating_sub(16 + 8);
            layout(
                &[
                    (row.label.as_str(), 15),
                    (row.value.as_str(), value_width),
                    (source_word(row.source), 0),
                ],
                total,
            )
        })
        .collect();
    lines.push(String::new());
    if missing.is_empty() {
        lines.push("Nothing else is needed from you.".to_string());
    } else {
        lines.push("Still needed from you:".to_string());
        lines.extend(missing.iter().map(|item| format!("  {item}")));
    }
    lines.join("\n")
}

/// The lines of "Still needed from you": the provider's missing keys (with
/// its name), each step the file leaves open, and connector tokens.
pub fn missing_items(
    preset: &TeamPreset,
    provider: Option<&(String, Vec<String>)>,
    tokens: &[ConnectorKind],
    required: &[ConnectorKind],
) -> Vec<String> {
    let mut items = Vec::new();
    match provider {
        Some((name, keys)) => items.extend(keys.iter().map(|key| format!("{name} key ({key})"))),
        None => items.push("Provider: choose one".to_string()),
    }
    if preset.model.is_none() {
        items.push("Model: choose one".to_string());
    }
    if preset.mode.is_none() {
        items.push("Permission mode: choose one".to_string());
    }
    items.extend(tokens.iter().map(|kind| {
        let item = format!(
            "{} {} ({})",
            kind.label(),
            kind.token_name(),
            kind.secret_key()
        );
        if required.contains(kind) {
            item
        } else {
            format!("{item}, optional")
        }
    }));
    items
}

/// Connectors whose address the team file sets with `required: true`: no
/// session starts until the developer gives their token.
pub fn required_connectors(team: &TeamConfig) -> Vec<ConnectorKind> {
    let Some((section, _)) = team.value("connectors") else {
        return Vec::new();
    };
    TeamPreset::from_team(team)
        .connectors
        .into_iter()
        .filter(|kind| {
            section
                .get(kind.config_name())
                .and_then(|entry| entry.get("required"))
                .and_then(Value::as_bool)
                .unwrap_or(false)
        })
        .collect()
}

pub fn summary_title(team: &TeamConfig) -> String {
    match team.label() {
        Some(label) => format!("Team settings ({label}) from {}", team.path.display()),
        None => format!("Team settings from {}", team.path.display()),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TeamChoice {
    Continue,
    Quit,
}

pub fn summary_screen(missing: usize) -> Screen<TeamChoice> {
    let go = match missing {
        0 => "Save and start kaji".to_string(),
        1 => "Continue: enter the 1 item above".to_string(),
        count => format!("Continue: enter the {count} items above"),
    };
    screen(
        "Your team already set these up",
        vec![
            row(TeamChoice::Continue, go),
            row(TeamChoice::Quit, "Quit without saving anything"),
        ],
        TeamChoice::Continue,
        usize::MAX,
    )
    .titled("Team setup")
}

/// Renders the summary the way cliclack shows a note followed by the choice.
pub fn render_summary(title: &str, body: &str, choice: &Screen<TeamChoice>) -> String {
    let mut out = format!("◇  {title}\n│\n");
    for line in body.lines() {
        if line.is_empty() {
            out.push_str("│\n");
        } else {
            out.push_str(&format!("│  {line}\n"));
        }
    }
    out.push_str("│\n");
    out.push_str(&super::rows::render_plain(choice));
    out
}

/// Settings of the hub the team file locks, with the file to name as the reason.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HubLocks {
    pub team_file: Option<String>,
    pub provider: bool,
    pub mode: bool,
    pub network: bool,
    pub telemetry: bool,
    pub connectors: Vec<ConnectorKind>,
}

impl HubLocks {
    pub fn read(config: &Config) -> HubLocks {
        let Some(team) = config.team() else {
            return HubLocks::default();
        };
        let locked = |path: &[&str]| team.is_locked(path);
        HubLocks {
            team_file: Some(team.path.display().to_string()),
            provider: locked(&["KAJI_PROVIDER"]) || locked(&["KAJI_MODEL"]),
            mode: locked(&["KAJI_MODE"]),
            network: locked(&["KAJI_CA_CERT_PATH"]),
            telemetry: locked(&["otel_exporter_otlp_endpoint"])
                && locked(&["otel_instrumentation_genai_capture_message_content"]),
            connectors: ConnectorKind::ALL
                .into_iter()
                .filter(|kind| locked(&["connectors", kind.config_name()]))
                .collect(),
        }
    }

    /// Why a setting cannot be changed here.
    pub fn reason(&self, what: &str) -> String {
        let verb = if what.contains(" and ") { "are" } else { "is" };
        format!(
            "{what} {verb} locked by the team file {}; ask your administrator to change it",
            self.team_file.as_deref().unwrap_or("")
        )
    }
}
