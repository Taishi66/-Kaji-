//! The settings hub `kaji configure` opens once kaji is set up, and the
//! screens it shares with the first-run wizard: permission mode, telemetry and
//! network. Builders are pure; the few readers take the config and an
//! environment lookup so tests can give both.

use std::path::Path;

use kaji::config::{Config, KajiMode};

use super::rows::{label_width, layout, row, screen, Screen, Suggestion, WIDE_LAYOUT_MIN_COLUMNS};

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

pub const OTLP_ENDPOINT_KEY: &str = "otel_exporter_otlp_endpoint";
/// Added for the hub: read like every config key, so the environment
/// variable of the same name in upper case wins over the file.
pub const CAPTURE_CONTENT_KEY: &str = "otel_instrumentation_genai_capture_message_content";
pub use kaji::telemetry_policy::CAPTURE_MESSAGE_CONTENT_ENV as CAPTURE_CONTENT_ENV;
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
}

fn env_upper(key: &str) -> String {
    key.to_uppercase()
}

pub fn telemetry_status(config: &Config, env: &dyn Fn(&str) -> Option<String>) -> TelemetryStatus {
    let set = |name: &str| env(name).filter(|value| !value.trim().is_empty());
    let endpoint_env = set(&env_upper(OTLP_ENDPOINT_KEY));
    let capture_env = env(CAPTURE_CONTENT_ENV);
    TelemetryStatus {
        endpoint_from_env: endpoint_env.is_some(),
        endpoint: endpoint_env.or_else(|| {
            config
                .get_param_from_files::<String>(OTLP_ENDPOINT_KEY)
                .ok()
                .filter(|value| !value.trim().is_empty())
        }),
        capture_from_env: capture_env.is_some(),
        capture: match capture_env {
            Some(value) => kaji::telemetry_policy::capture_enabled_by(&value),
            None => config
                .get_param_from_files::<bool>(CAPTURE_CONTENT_KEY)
                .unwrap_or(false),
        },
        disabled_by_env: set("OTEL_SDK_DISABLED")
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("true")),
    }
}

/// Makes the saved content-capture choice visible to the telemetry code,
/// which reads the environment variable; a value already in the environment wins.
pub fn promote_capture_content(config: &Config) {
    if std::env::var_os(CAPTURE_CONTENT_ENV).is_some() {
        return;
    }
    if config
        .get_param_from_files::<bool>(CAPTURE_CONTENT_KEY)
        .unwrap_or(false)
    {
        std::env::set_var(CAPTURE_CONTENT_ENV, "true");
    }
}

fn from_env(text: String, env: bool) -> String {
    if env {
        format!("{text} (environment)")
    } else {
        text
    }
}

pub fn export_state(status: &TelemetryStatus) -> String {
    match &status.endpoint {
        _ if status.disabled_by_env => "off (OTEL_SDK_DISABLED)".to_string(),
        Some(endpoint) => from_env(format!("on, {endpoint}"), status.endpoint_from_env),
        None => "off".to_string(),
    }
}

pub fn capture_state(status: &TelemetryStatus) -> String {
    let state = if status.capture {
        "on: prompts and replies are exported"
    } else {
        "off (default)"
    };
    from_env(state.to_string(), status.capture_from_env)
}

pub fn telemetry_summary(status: &TelemetryStatus) -> String {
    let export = if status.endpoint.is_some() && !status.disabled_by_env {
        "OTLP on"
    } else {
        "OTLP off"
    };
    let capture = if status.capture {
        "content captured"
    } else {
        "no content"
    };
    format!("{export} · {capture}")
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
    if status.endpoint.is_some() && !status.endpoint_from_env {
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

pub fn is_endpoint(value: &str) -> bool {
    url::Url::parse(value.trim())
        .is_ok_and(|url| matches!(url.scheme(), "http" | "https") && url.host_str().is_some())
}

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

pub fn hub_screen(status: &HubStatus, columns: usize) -> Screen<HubChoice> {
    let total = label_width(columns);
    let cell = |name: &str, value: &str| layout(&[(name, 20), (value, 0)], total);
    let provider = match (&status.provider, &status.model) {
        (Some(provider), Some(model)) => format!("{provider} · {model}"),
        (Some(provider), None) => format!("{provider} · no model"),
        _ => "not set".to_string(),
    };
    let mode = if status.mode_saved {
        mode_name(status.mode).to_string()
    } else {
        format!("{} (default)", mode_name(status.mode))
    };
    let mut rows = vec![
        row(HubChoice::Provider, cell("Provider & model", &provider)),
        row(HubChoice::Permission, cell("Permission mode", &mode)),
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
            cell("Telemetry", &telemetry_summary(&status.telemetry)),
        ),
        row(
            HubChoice::Network,
            cell("Network (custom CA)", &network_summary(&status.network)),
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
