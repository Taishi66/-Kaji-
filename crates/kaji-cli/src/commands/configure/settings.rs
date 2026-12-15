//! The settings hub `kaji configure` opens once kaji is set up, and the
//! screens it shares with the first-run wizard: permission mode, telemetry and
//! network. Builders are pure; the few readers take the config and an
//! environment lookup so tests can give both.

use std::path::Path;

use kaji::config::{Config, KajiMode};

use super::rows::{label_width, layout, row, screen, Screen, Suggestion, WIDE_LAYOUT_MIN_COLUMNS};
use super::team::HubLocks;

pub const PERMISSION_MODES: [KajiMode; 4] = [
    KajiMode::SmartApprove,
    KajiMode::Approve,
    KajiMode::Auto,
    KajiMode::Chat,
];

/// The mode the wizard pre-selects. The default used when no wizard ran
/// stays [`KajiMode::default`].
pub const RECOMMENDED_MODE: KajiMode = KajiMode::SmartApprove;

pub fn mode_name(mode: KajiMode) -> &'static str {
    match mode {
        KajiMode::SmartApprove => "Smart approve",
        KajiMode::Approve => "Approve",
        KajiMode::Auto => "Auto",
        KajiMode::Chat => "Chat",
    }
}

/// What the mode means for the user, in one line; `wide` picks the long form.
pub fn mode_consequence(mode: KajiMode, wide: bool) -> &'static str {
    match (mode, wide) {
        (KajiMode::SmartApprove, true) => "asks before every write and command",
        (KajiMode::SmartApprove, false) => "asks before any change",
        (KajiMode::Approve, true) => "asks before every tool call, reads too",
        (KajiMode::Approve, false) => "asks before any tool",
        (KajiMode::Auto, true) => "writes and runs commands without asking",
        (KajiMode::Auto, false) => "never asks",
        (KajiMode::Chat, true) => "answers only, uses no tools",
        (KajiMode::Chat, false) => "no tools",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ModeChoice {
    Mode(KajiMode),
    Back,
}

/// The four modes with their consequence. `current` is the saved mode, if
/// any; the default row is the current mode, else the recommended one.
pub fn permission_screen(current: Option<KajiMode>, columns: usize) -> Screen<ModeChoice> {
    let total = label_width(columns);
    let wide = columns >= WIDE_LAYOUT_MIN_COLUMNS;
    let rows = PERMISSION_MODES
        .into_iter()
        .map(|mode| {
            let badge = if current == Some(mode) {
                "in use"
            } else if mode == RECOMMENDED_MODE {
                "recommended"
            } else {
                ""
            };
            row(
                ModeChoice::Mode(mode),
                layout(
                    &[
                        (mode_name(mode), 14),
                        (badge, 12),
                        (mode_consequence(mode, wide), 0),
                    ],
                    total,
                ),
            )
        })
        .collect();
    let default = ModeChoice::Mode(current.unwrap_or(RECOMMENDED_MODE));
    screen(
        "How much should kaji ask before acting?",
        rows,
        default,
        usize::MAX,
    )
}

pub use kaji::telemetry_policy::{
    CAPTURE_MESSAGE_CONTENT_ENV as CAPTURE_CONTENT_ENV,
    CAPTURE_MESSAGE_CONTENT_KEY as CAPTURE_CONTENT_KEY, OTLP_ENDPOINT_KEY,
};
pub const LOCAL_COLLECTOR_ENDPOINT: &str = "http://localhost:4318";
pub const CA_CERT_KEY: &str = "KAJI_CA_CERT_PATH";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TelemetryStatus {
    pub endpoint: Option<String>,
    pub endpoint_from_env: bool,
    pub capture: bool,
    pub capture_from_env: bool,
    /// `OTEL_SDK_DISABLED=true` turns every export off.
    pub disabled_by_env: bool,
    pub team: Option<String>,
    /// The team file locks the content switch.
    pub capture_locked: bool,
    /// The team file locks the OTLP endpoint.
    pub endpoint_locked: bool,
}

/// What the exporter will do, read the way it reads it. `env` is the
/// environment the user set: [`kaji::telemetry_policy::startup_env`] in kaji.
pub fn telemetry_status(config: &Config, env: &dyn Fn(&str) -> Option<String>) -> TelemetryStatus {
    let settings = kaji::telemetry_policy::TelemetrySettings::resolve(config, env);
    let from_env = |source| source == kaji::telemetry_policy::SettingSource::Environment;
    let locked = |source| source == kaji::telemetry_policy::SettingSource::Locked;
    TelemetryStatus {
        capture_locked: locked(settings.capture.source),
        endpoint_locked: settings
            .endpoint
            .as_ref()
            .is_some_and(|endpoint| locked(endpoint.source)),
        endpoint_from_env: settings
            .endpoint
            .as_ref()
            .is_some_and(|endpoint| from_env(endpoint.source)),
        endpoint: settings.endpoint.map(|endpoint| endpoint.value),
        capture_from_env: from_env(settings.capture.source),
        capture: settings.capture.value,
        team: settings.team.map(|team| team.value),
        disabled_by_env: env("OTEL_SDK_DISABLED")
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("true")),
    }
}

fn from_env(text: String, env: bool) -> String {
    if env {
        format!("{text} (environment)")
    } else {
        text
    }
}

fn locked_by_team(text: String, locked: bool) -> String {
    if locked {
        format!("{text} · locked by the team file")
    } else {
        text
    }
}

pub fn export_state(status: &TelemetryStatus) -> String {
    let state = match &status.endpoint {
        _ if status.disabled_by_env => "off (OTEL_SDK_DISABLED)".to_string(),
        Some(endpoint) => from_env(format!("on, {endpoint}"), status.endpoint_from_env),
        None => "off".to_string(),
    };
    locked_by_team(state, status.endpoint_locked)
}

pub fn capture_state(status: &TelemetryStatus) -> String {
    let state = match (status.capture, status.capture_locked) {
        (true, _) => "on: prompts and replies are exported",
        (false, true) => "off",
        (false, false) => "off (default)",
    };
    locked_by_team(
        from_env(state.to_string(), status.capture_from_env),
        status.capture_locked,
    )
}

pub fn telemetry_summary(status: &TelemetryStatus) -> String {
    let exporting = status.endpoint.is_some() && !status.disabled_by_env;
    let export = if exporting { "OTLP on" } else { "OTLP off" };
    let capture = if status.capture {
        "content captured"
    } else {
        "no content"
    };
    let summary = match &status.team {
        Some(team) if exporting => format!("{export} · {capture} · team {team}"),
        _ => format!("{export} · {capture}"),
    };
    match (status.endpoint_locked, status.capture_locked) {
        (true, true) => summary,
        (true, false) => format!("{summary} · export locked"),
        (false, true) => format!("{summary} · content locked"),
        (false, false) => summary,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TelemetryChoice {
    Endpoint,
    ExportOff,
    Capture,
    Back,
}

pub fn telemetry_screen(status: &TelemetryStatus, columns: usize) -> Screen<TelemetryChoice> {
    let total = label_width(columns);
    let cell = |name: &str, value: &str| layout(&[(name, 16), (value, 0)], total);
    let mut rows = vec![row(
        TelemetryChoice::Endpoint,
        cell("OTLP export", &export_state(status)),
    )];
    if status.endpoint.is_some() && !status.endpoint_from_env && !status.endpoint_locked {
        rows.push(row(
            TelemetryChoice::ExportOff,
            "Turn OTLP export off".to_string(),
        ));
    }
    rows.push(row(
        TelemetryChoice::Capture,
        cell("Message content", &capture_state(status)),
    ));
    screen(
        "Telemetry: what kaji exports, and where",
        rows,
        TelemetryChoice::Endpoint,
        usize::MAX,
    )
    .with_back(TelemetryChoice::Back, usize::MAX)
}

pub fn endpoint_suggestions(status: &TelemetryStatus) -> Vec<Suggestion> {
    let mut suggestions = Vec::new();
    if let Some(endpoint) = &status.endpoint {
        suggestions.push(Suggestion::new(endpoint.clone(), "current setting"));
    }
    suggestions.push(Suggestion::new(
        LOCAL_COLLECTOR_ENDPOINT,
        "collector on this machine, default port",
    ));
    suggestions
}

pub use kaji::config::team::is_endpoint;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkStatus {
    pub ca_cert: Option<String>,
    pub from_env: bool,
}

pub fn network_status(config: &Config, env: &dyn Fn(&str) -> Option<String>) -> NetworkStatus {
    match env(CA_CERT_KEY).filter(|value| !value.trim().is_empty()) {
        Some(path) => NetworkStatus {
            ca_cert: Some(path),
            from_env: true,
        },
        None => NetworkStatus {
            ca_cert: config
                .get_param_from_files::<String>(CA_CERT_KEY)
                .ok()
                .filter(|value| !value.trim().is_empty()),
            from_env: false,
        },
    }
}

pub fn network_summary(status: &NetworkStatus) -> String {
    match &status.ca_cert {
        Some(path) => from_env(format!("extra CA {path}"), status.from_env),
        None => "system certificates only".to_string(),
    }
}

/// Where Linux and macOS keep the system CA bundle; a company CA is often
/// added there.
pub const SYSTEM_CA_BUNDLES: [&str; 4] = [
    "/etc/ssl/certs/ca-certificates.crt",
    "/etc/pki/tls/certs/ca-bundle.crt",
    "/etc/ssl/cert.pem",
    "/usr/local/share/ca-certificates",
];

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum NetworkChoice {
    Use(String),
    SystemOnly,
    Manual,
    Back,
}

/// The custom CA choice: the current file, CA bundles found on this machine,
/// no custom CA, or another path.
pub fn network_screen(
    status: &NetworkStatus,
    exists: &dyn Fn(&Path) -> bool,
    columns: usize,
) -> Screen<NetworkChoice> {
    let total = label_width(columns);
    let mut rows = Vec::new();
    if let Some(path) = &status.ca_cert {
        let source = if status.from_env {
            "current, from the environment"
        } else {
            "current setting"
        };
        rows.push(row(
            NetworkChoice::Use(path.clone()),
            layout(&[(path.as_str(), 36), (source, 0)], total),
        ));
    }
    rows.push(row(
        NetworkChoice::SystemOnly,
        "No custom CA: trust the system certificates only".to_string(),
    ));
    for bundle in SYSTEM_CA_BUNDLES {
        if status.ca_cert.as_deref() == Some(bundle) || !exists(Path::new(bundle)) {
            continue;
        }
        rows.push(row(
            NetworkChoice::Use(bundle.to_string()),
            layout(&[(bundle, 36), ("found on this machine", 0)], total),
        ));
    }
    rows.push(row(
        NetworkChoice::Manual,
        "Enter the path of a PEM file".to_string(),
    ));
    let default = rows[0].value.clone();
    screen(
        "Custom CA certificate for HTTPS (KAJI_CA_CERT_PATH)",
        rows,
        default,
        usize::MAX,
    )
    .with_back(NetworkChoice::Back, usize::MAX)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HubStatus {
    pub provider: Option<String>,
    /// The provider's display name, shown instead of its id.
    pub provider_name: Option<String>,
    pub model: Option<String>,
    pub mode: KajiMode,
    pub mode_saved: bool,
    /// `None` when this build has no connectors.
    pub connectors: Option<(usize, usize)>,
    pub telemetry: TelemetryStatus,
    pub network: NetworkStatus,
    pub extensions_enabled: usize,
    pub extensions_total: usize,
    pub custom_providers: usize,
    pub locks: HubLocks,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HubChoice {
    Provider,
    Permission,
    Connectors,
    Telemetry,
    Network,
    Extensions,
    CustomProviders,
    More,
    Done,
}

/// The reason a hub row cannot be opened, when the team file locks it.
pub fn hub_lock_reason(status: &HubStatus, choice: HubChoice) -> Option<String> {
    let locks = &status.locks;
    let what = match choice {
        HubChoice::Provider if locks.provider => "The provider and model",
        HubChoice::Permission if locks.mode => "The permission mode",
        HubChoice::Network if locks.network => "The company CA",
        HubChoice::Telemetry if locks.telemetry => "Telemetry",
        _ => return None,
    };
    Some(locks.reason(what))
}

pub fn hub_screen(status: &HubStatus, columns: usize) -> Screen<HubChoice> {
    let total = label_width(columns);
    let cell = |name: &str, value: &str| layout(&[(name, 20), (value, 0)], total);
    let locked = |value: String, locked: bool| {
        if locked {
            format!("{value} · locked")
        } else {
            value
        }
    };
    let provider = match (
        status.provider_name.as_ref().or(status.provider.as_ref()),
        &status.model,
    ) {
        (Some(provider), Some(model)) => format!("{provider} · {model}"),
        (Some(provider), None) => format!("{provider} · no model"),
        _ => "not set".to_string(),
    };
    let mode = if status.mode_saved || status.locks.mode {
        mode_name(status.mode).to_string()
    } else {
        format!("{} (default)", mode_name(status.mode))
    };
    let mut rows = vec![
        row(
            HubChoice::Provider,
            cell("Provider & model", &locked(provider, status.locks.provider)),
        ),
        row(
            HubChoice::Permission,
            cell("Permission mode", &locked(mode, status.locks.mode)),
        ),
    ];
    if let Some((set, total_connectors)) = status.connectors {
        let text = match set {
            0 => "none set".to_string(),
            set => format!("{set} of {total_connectors} set"),
        };
        rows.push(row(HubChoice::Connectors, cell("Connectors", &text)));
    }
    rows.extend([
        row(
            HubChoice::Telemetry,
            cell(
                "Telemetry",
                &locked(telemetry_summary(&status.telemetry), status.locks.telemetry),
            ),
        ),
        row(
            HubChoice::Network,
            cell(
                "Network (custom CA)",
                &locked(network_summary(&status.network), status.locks.network),
            ),
        ),
        row(
            HubChoice::Extensions,
            cell(
                "Extensions",
                &format!(
                    "{} of {} enabled",
                    status.extensions_enabled, status.extensions_total
                ),
            ),
        ),
        row(
            HubChoice::CustomProviders,
            cell(
                "Custom providers",
                &match status.custom_providers {
                    0 => "none".to_string(),
                    count => format!("{count} added"),
                },
            ),
        ),
        row(
            HubChoice::More,
            cell("More settings", "tool output, max turns, secrets"),
        ),
        row(HubChoice::Done, "Done".to_string()),
    ]);
    screen("kaji settings", rows, HubChoice::Provider, usize::MAX)
}

/// Programs that start most stdio MCP servers, with the start of their command.
pub const COMMAND_RUNNERS: [(&str, &str); 3] = [
    ("npx", "npx -y"),
    ("uvx", "uvx"),
    ("docker", "docker run -i --rm"),
];

/// A runner alone: the package or image still has to be typed.
pub fn is_command_start(command: &str) -> bool {
    let command = command.trim();
    COMMAND_RUNNERS.iter().any(|(_, start)| *start == command)
}

/// Commands for a new stdio extension: those other extensions already run,
/// then the runners found on this machine.
pub fn command_suggestions(
    configured: &[(String, String)],
    on_path: &dyn Fn(&str) -> bool,
) -> Vec<Suggestion> {
    let mut suggestions: Vec<Suggestion> = configured
        .iter()
        .map(|(command, name)| Suggestion::new(command.clone(), format!("used by {name}")))
        .collect();
    suggestions.extend(
        COMMAND_RUNNERS
            .iter()
            .filter(|(program, _)| on_path(program))
            .map(|(_, start)| Suggestion::new(*start, "then type the package to run")),
    );
    suggestions
}

pub const LOCAL_MCP_URI: &str = "http://localhost:8000/mcp";

pub fn uri_suggestions(configured: &[(String, String)]) -> Vec<Suggestion> {
    let mut suggestions: Vec<Suggestion> = configured
        .iter()
        .map(|(uri, name)| Suggestion::new(uri.clone(), format!("used by {name}")))
        .collect();
    suggestions.push(Suggestion::new(LOCAL_MCP_URI, "server on this machine"));
    suggestions
}

/// Variable names for an extension: those other extensions use, then the
/// variables of this environment that look like keys or tokens.
pub fn env_name_suggestions(used: &[(String, String)], environment: &[String]) -> Vec<Suggestion> {
    let mut suggestions: Vec<Suggestion> = used
        .iter()
        .map(|(key, name)| Suggestion::new(key.clone(), format!("used by {name}")))
        .collect();
    let mut found: Vec<&String> = environment
        .iter()
        .filter(|name| kaji::config::team::looks_secret(name))
        .collect();
    found.sort();
    suggestions.extend(
        found
            .into_iter()
            .map(|name| Suggestion::new(name.clone(), "set in your environment")),
    );
    suggestions
}
