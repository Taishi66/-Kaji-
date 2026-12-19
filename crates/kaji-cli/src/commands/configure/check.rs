//! `kaji configure --check` and `kaji doctor`: one line per part of the
//! effective configuration (team file, user file, environment), each `ok`,
//! `warn` or `fail` with the command that fixes it. Calls made over the
//! network only read: the provider lists its models, each connector says who
//! the token belongs to.

use std::time::Duration;

use kaji::config::Config;
use kaji::conversation::message::Message;
use kaji::providers::base::ProviderMetadata;
use serde::Serialize;
use serde_json::{json, Value};

use super::recovery::{classify_setup_error, describe_setup_error};
use super::settings;

const PROVIDER_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Ok,
    Warn,
    Fail,
}

impl Status {
    fn word(self) -> &'static str {
        match self {
            Status::Ok => "ok",
            Status::Warn => "warn",
            Status::Fail => "fail",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CheckItem {
    /// Stable identifier, for scripts.
    pub item: String,
    pub label: String,
    pub status: Status,
    pub detail: String,
    pub fix: Option<String>,
}

impl CheckItem {
    pub fn new(item: &str, label: &str, status: Status, detail: impl Into<String>) -> CheckItem {
        CheckItem {
            item: item.to_string(),
            label: label.to_string(),
            status,
            detail: detail.into(),
            fix: None,
        }
    }

    pub fn fix(mut self, fix: impl Into<String>) -> CheckItem {
        self.fix = Some(fix.into());
        self
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CheckReport {
    pub items: Vec<CheckItem>,
}

impl CheckReport {
    fn count(&self, status: Status) -> usize {
        self.items
            .iter()
            .filter(|item| item.status == status)
            .count()
    }

    pub fn passed(&self) -> bool {
        self.count(Status::Fail) == 0
    }

    pub fn exit_code(&self) -> i32 {
        if self.passed() {
            0
        } else {
            1
        }
    }

    pub fn render_text(&self) -> String {
        let mut lines: Vec<String> = self
            .items
            .iter()
            .map(|item| {
                let mut line = format!(
                    "{:<5} {:<14} {}",
                    item.status.word(),
                    item.label,
                    item.detail
                );
                if let Some(fix) = &item.fix {
                    line.push_str(&format!(" · fix: {fix}"));
                }
                line
            })
            .collect();
        lines.push(format!(
            "{} failed, {} warning{}, {} ok",
            self.count(Status::Fail),
            self.count(Status::Warn),
            if self.count(Status::Warn) == 1 {
                ""
            } else {
                "s"
            },
            self.count(Status::Ok)
        ));
        lines.join("\n")
    }

    pub fn to_json(&self) -> Value {
        json!({
            "ok": self.passed(),
            "items": self.items,
            "summary": {
                "ok": self.count(Status::Ok),
                "warn": self.count(Status::Warn),
                "fail": self.count(Status::Fail),
            },
        })
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct CheckOptions {
    /// Read the configuration only: no provider or connector is contacted.
    pub offline: bool,
}

pub async fn run_check(config: &Config, options: CheckOptions) -> CheckReport {
    let mut items = vec![team_item(config), mode_item(config)];
    items.extend(side_model_item(config));
    let (provider_items, listed) = provider_items(config, options).await;
    let provider_fast_model = match config.get_kaji_provider() {
        Ok(provider) => kaji::model_config::provider_default_fast_model(&provider).await,
        Err(_) => None,
    };
    items.extend(cascade_item(
        config,
        listed.as_deref(),
        provider_fast_model.as_deref(),
    ));
    items.extend(provider_items);
    items.extend(connector_items(config, options).await);
    items.push(ca_item(config));
    items.extend(client_certificate_item(config));
    items.push(sandbox_item(config).await);
    if matches!(
        kaji::agents::platform_extensions::developer::sandbox::configured_mode(),
        Ok(kaji::agents::platform_extensions::developer::sandbox::ShellSandbox::Workspace)
    ) {
        items.extend(sandbox_extensions_item(config));
    }
    items.push(telemetry_item(config));
    CheckReport { items }
}

pub fn team_item(config: &Config) -> CheckItem {
    if let Some(error) = config.team_error() {
        return CheckItem::new("team", "Team file", Status::Fail, error.to_string())
            .fix("correct the file, or ask your administrator");
    }
    match config.team() {
        Some(team) => {
            let keys = team.keys();
            let locked = keys
                .iter()
                .filter(|(_, source)| *source == kaji::config::team::TeamSource::Locked)
                .count();
            CheckItem::new(
                "team",
                "Team file",
                Status::Ok,
                format!(
                    "{}: {locked} locked, {} defaults",
                    team.path.display(),
                    keys.len() - locked
                ),
            )
        }
        None => CheckItem::new("team", "Team file", Status::Ok, "none"),
    }
}

/// The mode new sessions take: a KAJI_MODE that names no mode is flagged,
/// sessions then run in approve mode.
pub fn mode_item(config: &Config) -> CheckItem {
    if let Some(problem) = config.kaji_mode_problem() {
        return CheckItem::new("mode", "Mode", Status::Warn, problem)
            .fix("kaji configure set KAJI_MODE approve (or auto, smart_approve, chat)");
    }
    let mode = config.get_kaji_mode().unwrap_or_default();
    let detail = if config.is_locked(&["KAJI_MODE"]) {
        format!("{mode} (locked by the team file)")
    } else {
        mode.to_string()
    };
    CheckItem::new("mode", "Mode", Status::Ok, detail)
}

/// With the model locked and no fast model locked, the side tasks run on the
/// locked model.
pub fn side_model_item(config: &Config) -> Option<CheckItem> {
    let lock = kaji::config::ModelLock::of(config)?;
    let model = lock.model.as_deref()?;
    if lock.locked_role(kaji::config::ModelRole::Fast).is_some() {
        return None;
    }
    Some(CheckItem::new(
        "side-model",
        "Side tasks model",
        Status::Ok,
        format!(
            "compaction, session titles and tool labels run on the locked model {model}: lock KAJI_FAST_MODEL in the team file to run them on a cheaper model"
        ),
    ))
}

/// The model cascade, once KAJI_CASCADE is set: a value that is neither off
/// nor auto is flagged, the cascade then stays off. So are a configuration
/// that keeps it off (extended reasoning, a fast model that is the session's
/// model) and a fast model the provider does not list, when the provider was
/// asked for its list.
/// `provider_fast_model` is the provider's own fast model, the last fallback
/// of the cascade's fast tier.
pub fn cascade_item(
    config: &Config,
    listed: Option<&[String]>,
    provider_fast_model: Option<&str>,
) -> Option<CheckItem> {
    use kaji::agents::cascade::{configured_setting, reasoning_problem, CascadeSetting};
    config
        .get_param::<Value>("KAJI_CASCADE")
        .ok()
        .filter(|value| !value.is_null())?;
    let (setting, problem) = configured_setting(config);
    if let Some(problem) = problem {
        return Some(
            CheckItem::new("cascade", "Model cascade", Status::Warn, problem)
                .fix("kaji configure set KAJI_CASCADE off (or auto)"),
        );
    }
    if let Some(problem) = reasoning_problem(config) {
        return Some(
            CheckItem::new("cascade", "Model cascade", Status::Warn, problem)
                .fix("kaji configure set KAJI_CASCADE off, or unset KAJI_THINKING_EFFORT"),
        );
    }
    let fast = ["KAJI_CASCADE_FAST_MODEL", "KAJI_FAST_MODEL"]
        .iter()
        .find_map(|key| config.get_param::<String>(key).ok())
        .filter(|fast| !fast.trim().is_empty())
        .or_else(|| provider_fast_model.map(str::to_string));
    if setting == CascadeSetting::Auto && fast.is_none() && !config.is_locked(&["KAJI_MODEL"]) {
        return Some(
            CheckItem::new(
                "cascade",
                "Model cascade",
                Status::Warn,
                "KAJI_CASCADE is auto, but there is no fast model: the cascade stays off",
            )
            .fix("kaji configure set KAJI_CASCADE_FAST_MODEL <a smaller model of your provider>"),
        );
    }
    if let (CascadeSetting::Auto, Some(fast)) = (setting, fast) {
        if config.get_kaji_model().ok().as_deref() == Some(fast.as_str()) {
            return Some(
                CheckItem::new(
                    "cascade",
                    "Model cascade",
                    Status::Warn,
                    format!("the fast model {fast} is the session's model: the cascade stays off"),
                )
                .fix("kaji configure set KAJI_CASCADE_FAST_MODEL <a smaller model>"),
            );
        }
        if listed.is_some_and(|models| !models.contains(&fast)) {
            return Some(
                CheckItem::new(
                    "cascade",
                    "Model cascade",
                    Status::Warn,
                    format!(
                        "the fast model {fast} is not in the provider's model list: its first call falls back to the session's model and the cascade turns off"
                    ),
                )
                .fix("kaji configure set KAJI_CASCADE_FAST_MODEL <id>"),
            );
        }
    }
    let word = match setting {
        CascadeSetting::Off => "off",
        CascadeSetting::Auto => "auto",
    };
    let detail = if config.is_locked(&["KAJI_CASCADE"]) {
        format!("{word} (locked by the team file)")
    } else {
        word.to_string()
    };
    Some(CheckItem::new(
        "cascade",
        "Model cascade",
        Status::Ok,
        detail,
    ))
}

pub fn secret_fix(name: &str) -> String {
    format!("kaji configure secret set {name} (value on stdin)")
}

/// What the provider still needs before it can be called: required keys and
/// its main secret (the API key), with no value in the environment, the
/// secret store or the config.
pub fn missing_provider_keys(config: &Config, metadata: &ProviderMetadata) -> Vec<String> {
    metadata
        .config_keys
        .iter()
        .filter(|key| (key.required || (key.primary && key.secret)) && key.default.is_none())
        .filter(|key| {
            if key.secret || key.oauth_flow {
                config.get_secret::<Value>(&key.name).is_err()
            } else {
                config.get_param::<Value>(&key.name).is_err()
            }
        })
        .map(|key| key.name.clone())
        .collect()
}

/// With a team file that does not load, the provider it sets is unknown: a
/// personal provider set now would be overridden once the file is fixed.
pub fn provider_not_set_item(team_file_invalid: bool) -> CheckItem {
    if team_file_invalid {
        CheckItem::new(
            "provider",
            "Provider",
            Status::Fail,
            "unknown until the team file loads",
        )
        .fix("fix the team file first (see Team file above)")
    } else {
        CheckItem::new("provider", "Provider", Status::Fail, "not set")
            .fix("kaji configure, or kaji configure set KAJI_PROVIDER <id>")
    }
}

/// The provider's items, and its model list when it was asked for it.
async fn provider_items(
    config: &Config,
    options: CheckOptions,
) -> (Vec<CheckItem>, Option<Vec<String>>) {
    let Ok(provider) = config.get_kaji_provider() else {
        return (
            vec![provider_not_set_item(config.team_error().is_some())],
            None,
        );
    };
    let registry = kaji::providers::providers().await;
    let Some((metadata, _)) = registry
        .iter()
        .find(|(metadata, _)| metadata.name == provider)
    else {
        return (
            vec![CheckItem::new(
                "provider",
                "Provider",
                Status::Fail,
                format!("{provider} is not a known provider"),
            )
            .fix("kaji configure set KAJI_PROVIDER <id>")],
            None,
        );
    };
    let name = metadata.display_name.clone();
    let model = config.get_kaji_model().ok();
    let missing = missing_provider_keys(config, metadata);
    if let Some(first) = missing.first() {
        let key = metadata
            .config_keys
            .iter()
            .find(|key| &key.name == first)
            .expect("missing keys come from the metadata");
        let fix = if key.oauth_flow {
            "kaji configure (sign in)".to_string()
        } else if key.secret {
            secret_fix(first)
        } else {
            format!("kaji configure set {first} <value>")
        };
        return (
            vec![
                CheckItem::new(
                    "provider",
                    "Provider",
                    Status::Fail,
                    format!("{name}: {} not set", missing.join(", ")),
                )
                .fix(fix),
                model_item(&provider, model.as_deref(), None),
            ],
            None,
        );
    }
    if options.offline {
        return (
            vec![
                CheckItem::new(
                    "provider",
                    "Provider",
                    Status::Ok,
                    format!("{name}: settings complete, not contacted (--offline)"),
                ),
                model_item(&provider, model.as_deref(), None),
            ],
            None,
        );
    }
    let (item, listed) = contact_provider(&provider, &name, model.as_deref()).await;
    let answered = item.status == Status::Ok;
    let model_item = model_item(&provider, model.as_deref(), listed.as_deref());
    let mut items = vec![item, model_item];
    if let Some(model) = model.as_deref().filter(|_| answered) {
        items.extend(context_window_item(&provider, model).await);
    }
    (items, listed)
}

/// Below this window kaji's fixed part (system prompt, tool definitions,
/// memory) leaves too little room for a working conversation.
pub const RECOMMENDED_CONTEXT_WINDOW: usize = 32_000;

/// Read-only: the window the provider applies to `model`, warned about when
/// it is too small or the server will not tell it.
async fn context_window_item(provider: &str, model: &str) -> Option<CheckItem> {
    let client = kaji::providers::create(provider, Vec::new()).await.ok()?;
    let model_config = kaji::model_config::model_config_from_user_config(provider, model).ok()?;
    let window = tokio::time::timeout(PROVIDER_TIMEOUT, client.get_context_limit(&model_config))
        .await
        .ok()?
        .ok()?;
    let provisional = client.context_limit_is_provisional(&model_config.model_name);
    context_window_check(provider, model, window, provisional)
}

pub fn context_window_check(
    provider: &str,
    model: &str,
    window: usize,
    provisional: bool,
) -> Option<CheckItem> {
    let ollama_fix = format!(
        "start `ollama serve` with OLLAMA_CONTEXT_LENGTH=32768 in its environment and restart it, \
         or give {model} a Modelfile with `PARAMETER num_ctx 32768` and run `ollama create`"
    );
    let fix = if provider == "ollama" {
        ollama_fix
    } else {
        "kaji configure set KAJI_MODEL <id of a model with a window of 32,000 tokens or more>"
            .to_string()
    };
    if provisional {
        return Some(
            CheckItem::new(
                "context-window",
                "Context window",
                Status::Warn,
                format!(
                    "{model}: the server does not tell the window it will apply before the model is loaded; kaji assumes {} tokens until the first reply",
                    group_thousands(window)
                ),
            )
            .fix(fix),
        );
    }
    (window < RECOMMENDED_CONTEXT_WINDOW).then(|| {
        CheckItem::new(
            "context-window",
            "Context window",
            Status::Warn,
            format!(
                "{model}: {} tokens, under the {} kaji needs: its tools and system prompt take a large share, and the conversation is compacted often",
                group_thousands(window),
                group_thousands(RECOMMENDED_CONTEXT_WINDOW)
            ),
        )
        .fix(fix)
    })
}

fn group_thousands(n: usize) -> String {
    let digits = n.to_string();
    let mut grouped = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    grouped
}

/// One read-only call: the provider lists its models. A provider that
/// cannot list them answers a one-word completion instead.
async fn contact_provider(
    provider: &str,
    name: &str,
    model: Option<&str>,
) -> (CheckItem, Option<Vec<String>>) {
    let failed = |error: String| {
        let kind = classify_setup_error(&error);
        let first_line = error.lines().next().unwrap_or_default().to_string();
        CheckItem::new(
            "provider",
            "Provider",
            Status::Fail,
            format!("{} ({first_line})", describe_setup_error(kind, name)),
        )
        .fix(
            "kaji configure --check after fixing the key or address; kaji configure to change them",
        )
    };
    let client = match kaji::providers::create(provider, Vec::new()).await {
        Ok(client) => client,
        Err(error) => return (failed(error.to_string()), None),
    };
    match tokio::time::timeout(PROVIDER_TIMEOUT, client.fetch_supported_models()).await {
        Err(_) => (
            failed(format!("no answer within {} s", PROVIDER_TIMEOUT.as_secs())),
            None,
        ),
        Ok(Err(error)) => (failed(error.to_string()), None),
        Ok(Ok(models)) if !models.is_empty() => (
            CheckItem::new(
                "provider",
                "Provider",
                Status::Ok,
                format!("{name} answered: {} models listed", models.len()),
            ),
            Some(models),
        ),
        Ok(Ok(_)) => {
            let Some(model) = model else {
                return (
                    CheckItem::new("provider", "Provider", Status::Ok, format!("{name}: set")),
                    None,
                );
            };
            let answered = async {
                let model_config =
                    kaji::model_config::model_config_from_user_config(provider, model)?;
                kaji::session_context::with_session_id(
                    Some("check".to_string()),
                    client.complete(
                        &model_config,
                        "",
                        &[Message::user().with_text("Say ok")],
                        &[],
                    ),
                )
                .await?;
                anyhow::Ok(())
            };
            match tokio::time::timeout(PROVIDER_TIMEOUT, answered).await {
                Ok(Ok(())) => (
                    CheckItem::new(
                        "provider",
                        "Provider",
                        Status::Ok,
                        format!("{name} answered a one-word request"),
                    ),
                    None,
                ),
                Ok(Err(error)) => (failed(error.to_string()), None),
                Err(_) => (
                    failed(format!("no answer within {} s", PROVIDER_TIMEOUT.as_secs())),
                    None,
                ),
            }
        }
    }
}

pub fn model_item(provider: &str, model: Option<&str>, listed: Option<&[String]>) -> CheckItem {
    let Some(model) = model else {
        return CheckItem::new("model", "Model", Status::Fail, "not set")
            .fix("kaji configure set KAJI_MODEL <id>");
    };
    let tools = kaji::providers::canonical::maybe_get_canonical_model(provider, model)
        .map(|canonical| canonical.tool_call);
    if tools == Some(false) {
        return CheckItem::new(
            "model",
            "Model",
            Status::Fail,
            format!("{model} does not accept tool calls, which kaji needs"),
        )
        .fix("kaji configure set KAJI_MODEL <id of a model with tool support>");
    }
    if listed.is_some_and(|models| !models.iter().any(|listed| listed == model)) {
        return CheckItem::new(
            "model",
            "Model",
            Status::Warn,
            format!("{model} is not in the provider's model list"),
        )
        .fix("kaji configure set KAJI_MODEL <id>");
    }
    let tools = match tools {
        Some(true) => "tool calls supported",
        _ => "tool support not known",
    };
    CheckItem::new("model", "Model", Status::Ok, format!("{model}, {tools}"))
}

#[cfg(feature = "connectors")]
async fn connector_items(config: &Config, options: CheckOptions) -> Vec<CheckItem> {
    use super::connectors::{self, CheckOutcome};

    let statuses = connectors::current_statuses(config);
    let configured: Vec<_> = statuses
        .iter()
        .filter(|status| status.instance.is_configured())
        .collect();
    if configured.is_empty() {
        return vec![CheckItem::new(
            "connectors",
            "Connectors",
            Status::Ok,
            "none configured",
        )];
    }
    let default_ca = config
        .get_param_from_files::<String>(settings::CA_CERT_KEY)
        .ok()
        .map(std::path::PathBuf::from);
    let (from_team, required) = match config.team() {
        Some(team) => (
            super::team::TeamPreset::from_team(team).connectors,
            super::team::required_connectors(team),
        ),
        None => (Vec::new(), Vec::new()),
    };
    let mut items = Vec::new();
    for status in configured {
        let kind = status.kind;
        let id = kind.config_name();
        let url = status.instance.url.clone().unwrap_or_default();
        let item = |state, detail: String| CheckItem::new(id, kind.label(), state, detail);
        if let Err(error) = connectors::validate_address(kind, &url) {
            items.push(item(Status::Fail, format!("{error:#}")).fix(format!(
                "kaji configure set connectors.{id}.url https://<host>"
            )));
            continue;
        }
        let Ok(token) = config.get_secret::<String>(kind.secret_key()) else {
            let missing = if required.contains(&kind) {
                item(
                    Status::Fail,
                    format!(
                        "{url}: no {}, required by the team file: kaji does not start a session without it",
                        kind.token_name()
                    ),
                )
            } else if from_team.contains(&kind) {
                item(
                    Status::Warn,
                    format!(
                        "{url}: no {} yet, optional for your team; {} stays unusable until one is set",
                        kind.token_name(),
                        kind.label()
                    ),
                )
            } else {
                item(Status::Fail, format!("{url}: no {}", kind.token_name()))
            };
            items.push(missing.fix(secret_fix(kind.secret_key())));
            continue;
        };
        if options.offline {
            items.push(item(
                Status::Ok,
                format!("{url}: token set, not contacted (--offline)"),
            ));
            continue;
        }
        match connectors::check(kind, &status.instance, &token, default_ca.clone()).await {
            CheckOutcome::SignedIn(who) => items.push(item(Status::Ok, format!("{url}: {who}"))),
            CheckOutcome::Failed(reason) => items.push(
                item(Status::Fail, format!("{url}: {reason}")).fix(secret_fix(kind.secret_key())),
            ),
        }
    }
    items
}

#[cfg(not(feature = "connectors"))]
async fn connector_items(_config: &Config, _options: CheckOptions) -> Vec<CheckItem> {
    Vec::new()
}

/// The workspace sandbox is configured but cannot start here: every shell
/// command is refused. Says why, and what an administrator can do; the
/// AppArmor facts come from the sysctl the sandbox reads, the remedies are
/// not tried by kaji.
pub fn sandbox_unavailable_item(
    os: &str,
    cause: &str,
    apparmor_restricts_user_namespaces: bool,
    turn_off: &str,
) -> CheckItem {
    let mut detail = format!(
        "workspace, cannot start on {os}, so every shell command is refused (kaji never runs one outside the sandbox). Cause: {cause}"
    );
    if apparmor_restricts_user_namespaces {
        detail.push_str(
            ". This host restricts unprivileged user namespaces through AppArmor (kernel.apparmor_restrict_unprivileged_userns = 1): bubblewrap (/usr/bin/bwrap) cannot build the sandbox unless an AppArmor profile lets it create user namespaces",
        );
    }
    let fix = if apparmor_restricts_user_namespaces {
        format!(
            "an administrator can install an AppArmor profile for /usr/bin/bwrap that grants `userns` (for example `abi <abi/4.0>, include <tunables/global> profile bwrap /usr/bin/bwrap flags=(unconfined) {{ userns, }}` in /etc/apparmor.d/bwrap, loaded with `apparmor_parser -r /etc/apparmor.d/bwrap`), or set kernel.apparmor_restrict_unprivileged_userns=0 for the whole host; not verified on this host; until then {turn_off}"
        )
    } else if os == "linux" {
        format!(
            "install bubblewrap (/usr/bin/bwrap) and allow unprivileged user namespaces, or {turn_off}"
        )
    } else {
        turn_off.to_string()
    };
    CheckItem::new("sandbox", "Shell sandbox", Status::Fail, detail).fix(fix)
}

/// The line a session starts with when the configured shell sandbox cannot
/// start on this machine, worded as `kaji doctor` words it.
pub fn sandbox_startup_notice_of(item: &CheckItem) -> String {
    match &item.fix {
        Some(fix) => format!("Shell sandbox: {}. Way out: {fix}.", item.detail),
        None => format!("Shell sandbox: {}.", item.detail),
    }
}

/// [`sandbox_startup_notice_of`] for this machine, when the configured shell
/// sandbox cannot start; `None` when it can or is off.
pub async fn sandbox_startup_notice(config: &Config) -> Option<String> {
    let item = sandbox_item(config).await;
    (item.status == Status::Fail).then(|| sandbox_startup_notice_of(&item))
}

/// Under the workspace sandbox, names the enabled extension whose tools it
/// refuses, so the user learns it here rather than from a refused call.
pub fn sandbox_extensions_item(config: &Config) -> Option<CheckItem> {
    use kaji::config::extensions::{get_enabled_extensions_with_config, name_to_key};
    get_enabled_extensions_with_config(config)
        .iter()
        .any(|extension| name_to_key(&extension.name()) == "computercontroller")
        .then(|| {
            CheckItem::new(
                "sandbox-extensions",
                "Sandbox scope",
                Status::Ok,
                "computercontroller is enabled: the workspace shell sandbox refuses its automation_script and computer_control tools, and its document and cache writes outside the project",
            )
        })
}

pub fn ca_item(config: &Config) -> CheckItem {
    let Ok(path) = config.get_param::<String>(settings::CA_CERT_KEY) else {
        return CheckItem::new("ca", "Company CA", Status::Ok, "system certificates only");
    };
    let fix = "kaji configure set KAJI_CA_CERT_PATH <absolute path of a PEM file>";
    match std::fs::read_to_string(&path) {
        Ok(content) if content.contains("-----BEGIN CERTIFICATE-----") => {
            CheckItem::new("ca", "Company CA", Status::Ok, format!("{path} readable"))
        }
        Ok(_) => CheckItem::new(
            "ca",
            "Company CA",
            Status::Fail,
            format!("{path} holds no PEM certificate"),
        )
        .fix(fix),
        Err(error) => CheckItem::new(
            "ca",
            "Company CA",
            Status::Fail,
            format!("{path} cannot be read ({error})"),
        )
        .fix(fix),
    }
}

/// The client certificate for mutual TLS, shown only when one is set.
pub fn client_certificate_item(config: &Config) -> Option<CheckItem> {
    use kaji::config::tls::{client_identity_from_config, CLIENT_CERT_KEY, CLIENT_KEY_KEY};
    match client_identity_from_config(config) {
        Ok(None) => None,
        Ok(Some((cert, key))) => Some(CheckItem::new(
            "client_cert",
            "Client cert",
            Status::Ok,
            format!("{} and {} readable", cert.display(), key.display()),
        )),
        Err(error) => Some(
            CheckItem::new(
                "client_cert",
                "Client cert",
                Status::Fail,
                format!("{error:#}"),
            )
            .fix(format!(
                "kaji configure set {CLIENT_CERT_KEY} <PEM file> and {CLIENT_KEY_KEY} <PEM file>, or unset both"
            )),
        ),
    }
}

async fn sandbox_item(config: &Config) -> CheckItem {
    use kaji::agents::platform_extensions::developer::sandbox::{
        check_workspace_sandbox, configured_mode, how_to_turn_off_for, SandboxUnavailable,
        ShellSandbox,
    };
    let mode = match configured_mode() {
        Ok(mode) => mode,
        Err(error) => {
            return CheckItem::new("sandbox", "Shell sandbox", Status::Fail, error.to_string())
                .fix("kaji configure set KAJI_SHELL_SANDBOX workspace (or off)")
        }
    };
    if mode == ShellSandbox::Off {
        return CheckItem::new("sandbox", "Shell sandbox", Status::Ok, "off");
    }
    let os = std::env::consts::OS;
    match tokio::task::spawn_blocking(check_workspace_sandbox).await {
        Ok(Ok(())) => CheckItem::new(
            "sandbox",
            "Shell sandbox",
            Status::Ok,
            format!("workspace, available on {os}"),
        ),
        Ok(Err(error)) => {
            let turn_off = how_to_turn_off_for(config);
            match error.downcast_ref::<SandboxUnavailable>() {
                Some(unavailable) => sandbox_unavailable_item(
                    os,
                    &unavailable.cause,
                    unavailable.apparmor_restricts_user_namespaces,
                    turn_off,
                ),
                None => sandbox_unavailable_item(os, &format!("{error:#}"), false, turn_off),
            }
        }
        Err(error) => CheckItem::new(
            "sandbox",
            "Shell sandbox",
            Status::Fail,
            format!("the check did not finish: {error}"),
        ),
    }
}

pub fn telemetry_item(config: &Config) -> CheckItem {
    let status = settings::telemetry_status(config, &kaji::telemetry_policy::startup_env);
    let content = match (&status.team, status.capture) {
        (Some(team), true) => format!("content exported, team {team}"),
        (Some(team), false) => format!("no content, team {team}"),
        (None, true) => "content exported".to_string(),
        (None, false) => "no content".to_string(),
    };
    if let Some(rejected) = kaji::telemetry_policy::TelemetrySettings::current(config).rejected_team
    {
        return CheckItem::new(
            "telemetry",
            "Telemetry",
            Status::Warn,
            format!(
                "team label {rejected:?} is not exported: {}",
                kaji::config::team::TEAM_LABEL_RULE
            ),
        )
        .fix(format!(
            "kaji configure set {} <label>",
            kaji::config::team::TEAM_LABEL_KEY
        ));
    }
    match &status.endpoint {
        _ if status.disabled_by_env => CheckItem::new(
            "telemetry",
            "Telemetry",
            Status::Ok,
            "off (OTEL_SDK_DISABLED)",
        ),
        None => CheckItem::new("telemetry", "Telemetry", Status::Ok, "OTLP export off"),
        Some(endpoint) if settings::is_endpoint(endpoint) => CheckItem::new(
            "telemetry",
            "Telemetry",
            Status::Ok,
            format!("OTLP to {endpoint}, {content}"),
        ),
        Some(endpoint) => CheckItem::new(
            "telemetry",
            "Telemetry",
            Status::Fail,
            format!("{endpoint} is not an http:// or https:// address"),
        )
        .fix("kaji configure set otel_exporter_otlp_endpoint http://<collector>:4318"),
    }
}

#[cfg(test)]
mod context_window_tests {
    use super::*;

    #[test]
    fn a_small_window_warns_with_the_measured_size_and_the_command() {
        let item = context_window_check("ollama", "local-model", 16_384, false).unwrap();
        assert_eq!(item.status, Status::Warn);
        assert!(item.detail.contains("16,384 tokens"), "{}", item.detail);
        assert!(item.detail.contains("32,000"), "{}", item.detail);
        let fix = item.fix.unwrap();
        assert!(fix.contains("OLLAMA_CONTEXT_LENGTH=32768"), "{fix}");
        assert!(fix.contains("PARAMETER num_ctx 32768"), "{fix}");

        assert!(context_window_check("ollama", "local-model", 32_768, false).is_none());
        let other = context_window_check("openai", "small-model", 8_192, false).unwrap();
        assert!(other
            .fix
            .unwrap()
            .starts_with("kaji configure set KAJI_MODEL"));
    }

    #[test]
    fn an_unknown_window_warns_instead_of_showing_a_number() {
        let item = context_window_check("ollama", "local-model", 4_096, true).unwrap();
        assert_eq!(item.status, Status::Warn);
        assert!(
            item.detail.contains("assumes 4,096 tokens"),
            "{}",
            item.detail
        );
    }
}
