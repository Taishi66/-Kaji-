pub mod check;
pub mod connectors;
pub mod detect;
pub mod recovery;
pub mod rows;
pub mod scripted;
pub mod settings;
pub mod team;
pub mod wizard;

use crate::recipes::github_recipe::KAJI_RECIPE_GITHUB_REPO_CONFIG_KEY;
use cliclack::spinner;
use connectors::ConnectorDraft;
#[cfg(feature = "connectors")]
use connectors::{
    CheckOutcome, ConnectorAction, ConnectorChoice, ConnectorKind, ConnectorStatus, TokenChoice,
    TokenStatus,
};
use console::style;
use kaji::agents::extension::{ToolInfo, PLATFORM_EXTENSIONS};
use kaji::agents::extension_manager::get_parameter_names;
use kaji::agents::Agent;
use kaji::agents::{extension::Envs, ExtensionConfig};
use kaji::config::declarative_providers::{
    create_custom_provider, remove_custom_provider, CreateCustomProviderParams,
};
use kaji::config::extensions::{
    get_all_extension_names, get_all_extensions, get_enabled_extensions, get_extension_by_name,
    name_to_key, remove_extension, set_extension, set_extension_enabled,
};
use kaji::config::paths::Paths;
use kaji::config::permission::PermissionLevel;
use kaji::config::signup_openrouter::OpenRouterAuth;
use kaji::config::signup_tetrate::TetrateAuth;
use kaji::config::{
    Config, ConfigError, ExperimentManager, ExtensionEntry, KajiMode, PermissionManager,
};
use kaji::metrics::pricing::ConfiguredPrices;
use kaji::metrics::PriceBook;
#[cfg(feature = "telemetry")]
use kaji::posthog::{get_telemetry_choice, TELEMETRY_ENABLED_KEY};
use kaji::providers::base::{ConfigKey, Provider, ProviderMetadata, ProviderType};
use kaji::providers::provider_test::test_provider_configuration;
use kaji::providers::{create, providers, retry_operation, RetryConfig};
use kaji::session::SessionType;
use kaji_providers::thinking::ThinkingEffort;
use recovery::{
    classify_setup_error, describe_setup_error, recovery_screen, FailureStage, Recovery,
    SecretLocation, SecretTransaction, SetupErrorKind,
};
use rows::{
    ModelCatalog, ModelChoice, ModelFacts, ProviderChoice, ProviderInfo, ProviderKind, Readiness,
    Screen, Suggestion, ValueChoice,
};
use serde_json::Value;
use settings::{HubChoice, ModeChoice, NetworkChoice, TelemetryChoice};
use std::collections::HashMap;
use std::future::Future;
use std::io::{IsTerminal, Write};
use std::sync::Arc;
use team::{TeamChoice, TeamPreset};
use wizard::{Applied, Input, IntegrationChoice, ReadyChoice, Step, Wizard};

// useful for light themes where there is no discernible colour contrast between
// cursor-selected and cursor-unselected items.
const MULTISELECT_VISIBILITY_HINT: &str = "<";
const SHOW_CURSOR: &[u8] = b"\x1b[?25h";

fn terminal_size() -> (usize, usize) {
    console::Term::stdout()
        .size_checked()
        .map_or((24, rows::DEFAULT_COLUMNS), |(height, width)| {
            (height as usize, width as usize)
        })
}

/// Shows a prepared screen; its default row is pre-selected.
fn pick<V: Clone + Eq>(screen: &Screen<V>) -> std::io::Result<V> {
    let items: Vec<(V, &str, &str)> = screen
        .rows
        .iter()
        .map(|row| (row.value.clone(), row.label.as_str(), row.hint.as_str()))
        .collect();
    let mut select = cliclack::select(&screen.prompt)
        .items(&items)
        .initial_value(screen.default.clone());
    if let Some(max_rows) = screen.max_rows {
        select = select.max_rows(max_rows);
    }
    select.interact()
}

fn pick_value(
    screen: &Screen<ValueChoice>,
    manual: impl FnOnce() -> anyhow::Result<String>,
) -> anyhow::Result<String> {
    match pick(screen)? {
        ValueChoice::Value(value) => Ok(value),
        ValueChoice::Manual => manual(),
        ValueChoice::Back => Err(GoBack.into()),
    }
}

fn prompt_text(prompt: &str, placeholder: &str) -> anyhow::Result<String> {
    let value: String = cliclack::input(prompt)
        .placeholder(placeholder)
        .validate(|input: &String| {
            if input.trim().is_empty() {
                Err("Please enter a value")
            } else {
                Ok(())
            }
        })
        .interact()?;
    Ok(value.trim().to_string())
}

fn prompt_number<T: std::str::FromStr>(prompt: &str, placeholder: &str) -> anyhow::Result<T> {
    let value: String = cliclack::input(prompt)
        .placeholder(placeholder)
        .validate(|input: &String| match input.trim().parse::<T>() {
            Ok(_) => Ok(()),
            Err(_) => Err("Please enter a whole number"),
        })
        .interact()?;
    value
        .trim()
        .parse::<T>()
        .map_err(|_| anyhow::anyhow!("invalid number: {value}"))
}

/// Raised by a "← Back" row; the screen that offered it goes back one step.
#[derive(Debug)]
pub struct GoBack;

impl std::fmt::Display for GoBack {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("went back")
    }
}

impl std::error::Error for GoBack {}

fn is_go_back(error: &anyhow::Error) -> bool {
    error.downcast_ref::<GoBack>().is_some()
}

/// Esc or Ctrl-C on a prompt.
fn is_interrupted(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::Interrupted)
    })
}

struct CursorRestoreGuard;

impl Drop for CursorRestoreGuard {
    fn drop(&mut self) {
        let mut stdout = std::io::stdout().lock();
        let _ = stdout.write_all(SHOW_CURSOR);
        let _ = stdout.flush();
    }
}

/// The setup `kaji` opens before a session: the first-run wizard, or with a
/// team file the summary that asks for what is still missing. Without a
/// terminal nothing can be asked, so a team setup ends at once and the gate
/// decides from what is set.
pub async fn first_run_setup() -> anyhow::Result<SetupEnd> {
    let config = Config::global();
    if !std::io::stdin().is_terminal() {
        if config.team().is_some() {
            return Ok(SetupEnd::Started);
        }
        bail_without_terminal()?;
    }
    let _cursor_restore = CursorRestoreGuard;
    handle_first_time_setup(config, true).await
}

fn bail_without_terminal() -> anyhow::Result<()> {
    anyhow::bail!(
        "kaji configure requires an interactive terminal.\n\
         If you installed via 'curl ... | bash', run 'kaji configure' separately after installation."
    )
}

/// `kaji configure`. True when its first-run setup ended on "Save and start
/// kaji": the caller starts the session in the same process.
pub async fn handle_configure() -> anyhow::Result<bool> {
    if !std::io::stdin().is_terminal() {
        bail_without_terminal()?;
    }

    let _cursor_restore = CursorRestoreGuard;
    let config = Config::global();

    if !config.exists() {
        let end = handle_first_time_setup(config, true).await?;
        Ok(end == SetupEnd::Started
            && setup_complete(config)
            && required_personal_items(config).await.is_empty())
    } else {
        handle_existing_config().await.map(|()| false)
    }
}

/// `kaji configure set | get | unset | secret …`: no terminal needed.
#[derive(clap::Subcommand, Debug, Clone, PartialEq, Eq)]
pub enum ConfigureAction {
    /// Save a setting in your config file, checked like the settings screens
    Set { key: String, value: String },
    /// Print the effective value of a setting (exit code 1 when it has none)
    Get { key: String },
    /// Remove a setting from your config file
    Unset { key: String },
    /// Store, list or remove secrets (API keys, tokens)
    #[command(subcommand)]
    Secret(SecretAction),
}

#[derive(clap::Subcommand, Debug, Clone, PartialEq, Eq)]
pub enum SecretAction {
    /// Store a secret read from stdin, never from the command line:
    /// `kaji configure secret set NAME < file` or `printf '%s' "$VALUE" | kaji configure secret set NAME`
    Set { name: String },
    /// List the secrets kaji reads, as set or not set (values are never shown)
    List,
    /// Remove a stored secret
    Unset { name: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigureRequest {
    pub check: bool,
    pub offline: bool,
    pub print_effective: bool,
    pub format: scripted::Format,
    pub action: Option<ConfigureAction>,
}

/// Secret names kaji reads: the active provider's, then the connectors'.
async fn known_secret_names(config: &Config) -> Vec<String> {
    let mut names = Vec::new();
    if let Ok(provider) = config.get_kaji_provider() {
        if let Some((metadata, _)) = providers()
            .await
            .into_iter()
            .find(|(metadata, _)| metadata.name == provider)
        {
            names.extend(
                metadata
                    .config_keys
                    .iter()
                    .filter(|key| key.secret)
                    .map(|key| key.name.clone()),
            );
        }
    }
    names.extend(
        connectors::ConnectorKind::ALL
            .into_iter()
            .map(|kind| kind.secret_key().to_string()),
    );
    names
}

fn read_secret_input(name: &str) -> anyhow::Result<String> {
    if std::io::stdin().is_terminal() {
        let value: String = cliclack::password(format!("Value of {name}"))
            .mask('▪')
            .interact()?;
        return Ok(value);
    }
    let mut value = String::new();
    std::io::Read::read_to_string(&mut std::io::stdin(), &mut value)?;
    Ok(value)
}

/// Runs a non-interactive `kaji configure` request and returns its exit code.
pub async fn handle_configure_command(request: ConfigureRequest) -> anyhow::Result<i32> {
    let config = Config::global();
    let format = request.format;
    let outcome = if request.check {
        let report = check::run_check(
            config,
            check::CheckOptions {
                offline: request.offline,
            },
        )
        .await;
        scripted::Outcome {
            code: report.exit_code(),
            stdout: match format {
                scripted::Format::Text => report.render_text(),
                scripted::Format::Json => report.to_json().to_string(),
            },
            stderr: String::new(),
        }
    } else if request.print_effective {
        scripted::print_effective(config, &known_secret_names(config).await, format)
    } else {
        match request.action {
            Some(ConfigureAction::Get { key }) => scripted::get(config, &key, format),
            Some(ConfigureAction::Set { key, value }) => {
                let known: Vec<String> = providers()
                    .await
                    .into_iter()
                    .map(|(metadata, _)| metadata.name)
                    .collect();
                scripted::set(config, &key, &value, &known, format)
            }
            Some(ConfigureAction::Unset { key }) => scripted::unset(config, &key, format),
            Some(ConfigureAction::Secret(SecretAction::Set { name })) => {
                let input = read_secret_input(&name)?;
                scripted::secret_set(config, &name, &input, format)
            }
            Some(ConfigureAction::Secret(SecretAction::List)) => {
                scripted::secret_list(config, &known_secret_names(config).await, format)
            }
            Some(ConfigureAction::Secret(SecretAction::Unset { name })) => {
                scripted::secret_unset(config, &name, format)
            }
            None => anyhow::bail!("nothing to do: give --check, --print-effective or a subcommand"),
        }
    };
    if !outcome.stdout.is_empty() {
        println!("{}", outcome.stdout);
    }
    if !outcome.stderr.is_empty() {
        eprintln!("{}", outcome.stderr);
    }
    Ok(outcome.code)
}

#[cfg(feature = "telemetry")]
pub fn configure_telemetry_consent_dialog() -> anyhow::Result<bool> {
    let config = Config::global();

    println!();
    println!("{}", style("Help improve kaji").bold());
    println!();
    println!(
        "{}",
        style("Would you like to help improve kaji by sharing anonymous usage data?").dim()
    );
    println!(
        "{}",
        style("This helps us understand how kaji is used and identify areas for improvement.")
            .dim()
    );
    println!();
    println!("{}", style("What we collect:").dim());
    println!(
        "{}",
        style("  • Operating system, version, and architecture").dim()
    );
    println!("{}", style("  • kaji version and install method").dim());
    println!("{}", style("  • Provider and model used").dim());
    println!(
        "{}",
        style("  • Extensions and tool usage counts (names only)").dim()
    );
    println!(
        "{}",
        style("  • Session metrics (duration, interaction count, token usage)").dim()
    );
    println!(
        "{}",
        style("  • Error types (e.g., \"rate_limit\", \"auth\" - no details)").dim()
    );
    println!();
    println!(
        "{}",
        style("We never collect your conversations, code, tool arguments, error messages,").dim()
    );
    println!(
        "{}",
        style("or any personal data. You can change this anytime with 'kaji configure'.").dim()
    );
    println!();

    let enabled = cliclack::confirm("Share anonymous usage data to help improve kaji?")
        .initial_value(true)
        .interact()?;

    config.set_param(TELEMETRY_ENABLED_KEY, enabled)?;

    if enabled {
        let _ = cliclack::log::success("Thank you for helping improve kaji!");
    } else {
        let _ = cliclack::log::info("Telemetry disabled. You can enable it anytime in settings.");
    }

    Ok(enabled)
}

async fn handle_first_time_setup(
    config: &Config,
    starts_session: bool,
) -> anyhow::Result<SetupEnd> {
    println!();
    let welcome = if config.team().is_some() {
        "Welcome to kaji! Your team already set most of it up."
    } else {
        "Welcome to kaji! Four short steps and you are ready."
    };
    println!("{}", style(welcome).dim());
    println!("{}", style("  arrows to move, Enter to choose").dim());
    println!("{}", style("  Esc quits without saving anything").dim());
    println!();

    match run_first_run_wizard(config, starts_session).await {
        Ok(WizardEnd::Started) => Ok(SetupEnd::Started),
        Ok(WizardEnd::Saved) => Ok(SetupEnd::Saved),
        Ok(WizardEnd::Abandoned) => {
            cliclack::outro_cancel("Nothing was saved. Run kaji again to restart the setup.")?;
            Ok(SetupEnd::Abandoned)
        }
        Err(error) => {
            print_manual_config_error(&error);
            Ok(SetupEnd::Abandoned)
        }
    }
}

/// True once a provider and a model are both resolvable.
pub fn setup_complete(config: &Config) -> bool {
    config.get_kaji_provider().is_ok() && config.get_kaji_model().is_ok()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FirstRun {
    /// A configuration already exists: start normally.
    NotNeeded,
    /// Setup just finished with a working provider: go straight on to the session.
    Continue,
    /// Setup was left unfinished: stop here.
    Stop,
    /// The team file needs these from the developer before any session.
    Blocked(Vec<PersonalItem>),
}

/// How the setup ended: `Started` lets the session start once nothing
/// required is missing; `Abandoned` (Esc, "Quit without saving") never does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupEnd {
    Started,
    /// Saved, but the model never answered its test call: no session starts.
    Saved,
    Abandoned,
}

/// A key or token only the developer can give, and the command that stores it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersonalItem {
    pub label: String,
    pub name: String,
    pub command: String,
}

/// What a session needs and the team file leaves to the developer: the
/// provider's missing keys and the token of each connector the team file
/// marks `required`. Empty without a team file.
pub async fn required_personal_items(config: &Config) -> Vec<PersonalItem> {
    let Some(team) = config.team() else {
        return Vec::new();
    };
    let mut items = Vec::new();
    if let Ok(provider) = config.get_kaji_provider() {
        let registry = providers().await;
        if let Some((metadata, _)) = registry
            .iter()
            .find(|(metadata, _)| metadata.name == provider)
        {
            for name in check::missing_provider_keys(config, metadata) {
                let key = metadata.config_keys.iter().find(|key| key.name == name);
                let command = match key {
                    Some(key) if key.oauth_flow => "kaji configure (sign in)".to_string(),
                    Some(key) if key.secret => check::secret_fix(&name),
                    _ => format!("kaji configure set {name} <value>"),
                };
                items.push(PersonalItem {
                    label: format!("{} key", metadata.display_name),
                    name,
                    command,
                });
            }
        }
    }
    items.extend(
        tokens_not_set(config, &team::required_connectors(team))
            .into_iter()
            .map(|kind| PersonalItem {
                label: format!("{} {}", kind.label(), kind.token_name()),
                name: kind.secret_key().to_string(),
                command: check::secret_fix(kind.secret_key()),
            }),
    );
    items
}

/// The connectors among `kinds` that have no token on this machine.
fn tokens_not_set(
    config: &Config,
    kinds: &[connectors::ConnectorKind],
) -> Vec<connectors::ConnectorKind> {
    if !cfg!(feature = "connectors") {
        return Vec::new();
    }
    connectors::current_statuses(config)
        .into_iter()
        .filter(|status| kinds.contains(&status.kind) && !status.token.is_set())
        .map(|status| status.kind)
        .collect()
}

/// Why no session starts, with each missing item and the command that provides it.
pub fn blocked_message(items: &[PersonalItem]) -> String {
    let mut lines =
        vec!["kaji does not start a session yet: your team file needs these from you.".to_string()];
    lines.extend(
        items
            .iter()
            .map(|item| format!("  {} ({}): {}", item.label, item.name, item.command)),
    );
    lines.push(
        "Run `kaji` in a terminal to enter them on screen, or store each one with the command shown."
            .to_string(),
    );
    lines.join("\n")
}

/// Runs `setup` before the first session, and again whenever the team file
/// requires a key or token that is missing; says whether the session can
/// start right after it, without asking the user to rerun kaji.
pub async fn first_run_gate<F, Fut>(config: &Config, setup: F) -> anyhow::Result<FirstRun>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = anyhow::Result<SetupEnd>>,
{
    let missing = required_personal_items(config).await;
    let first_run = !config.exists() && !ready_without_file(config, &missing);
    if !first_run && missing.is_empty() {
        return Ok(FirstRun::NotNeeded);
    }
    let end = setup().await?;
    let missing = required_personal_items(config).await;
    Ok(match end {
        _ if !missing.is_empty() => FirstRun::Blocked(missing),
        SetupEnd::Started if setup_complete(config) => FirstRun::Continue,
        _ => FirstRun::Stop,
    })
}

/// The environment, or the team file with the developer's secrets, already
/// gives everything, so the first start needs no screen. With a team file,
/// nothing required may be missing and no connector the team set may be
/// waiting for its token.
fn ready_without_file(config: &Config, missing: &[PersonalItem]) -> bool {
    let Some(team) = config.team() else {
        return setup_complete(config);
    };
    setup_complete(config)
        && missing.is_empty()
        && tokens_not_set(config, &TeamPreset::from_team(team).connectors).is_empty()
}

fn print_manual_config_error(e: &anyhow::Error) {
    match e.downcast_ref::<ConfigError>() {
        Some(ConfigError::NotFound(key)) => {
            println!(
                "\n  {} Required configuration key '{}' not found \n  Please provide this value and run '{}' again",
                style("Error").red().italic(),
                key,
                style("kaji configure").cyan()
            );
        }
        Some(ConfigError::KeyringError(msg)) => {
            print_keyring_error(msg);
        }
        Some(ConfigError::DeserializeError(msg)) => {
            println!(
                "\n  {} Invalid configuration value: {} \n  Please check your input and run '{}' again",
                style("Error").red().italic(),
                msg,
                style("kaji configure").cyan()
            );
        }
        Some(ConfigError::FileError(err)) => {
            println!(
                "\n  {} Failed to access config file: {} \n  Please check file permissions and run '{}' again",
                style("Error").red().italic(),
                err,
                style("kaji configure").cyan()
            );
        }
        Some(ConfigError::DirectoryError(msg)) => {
            println!(
                "\n  {} Failed to access config directory: {} \n  Please check directory permissions and run '{}' again",
                style("Error").red().italic(),
                msg,
                style("kaji configure").cyan()
            );
        }
        _ => {
            println!(
                "\n  {} {} \n  We did not save your config, inspect your credentials\n   and run '{}' again to ensure kaji can connect",
                style("Error").red().italic(),
                e,
                style("kaji configure").cyan()
            );
        }
    }
}

#[cfg(target_os = "macos")]
fn print_keyring_error(msg: &str) {
    println!(
        "\n  {} Failed to access secure storage (keyring): {} \n  Please check your system keychain and run '{}' again. \n  If your system is unable to use the keyring, please try setting secret key(s) via environment variables.",
        style("Error").red().italic(),
        msg,
        style("kaji configure").cyan()
    );
}

#[cfg(target_os = "windows")]
fn print_keyring_error(msg: &str) {
    println!(
        "\n  {} Failed to access Windows Credential Manager: {} \n  Please check Windows Credential Manager and run '{}' again. \n  If your system is unable to use the Credential Manager, please try setting secret key(s) via environment variables.",
        style("Error").red().italic(),
        msg,
        style("kaji configure").cyan()
    );
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn print_keyring_error(msg: &str) {
    println!(
        "\n  {} Failed to access secure storage: {} \n  Please check your system's secure storage and run '{}' again. \n  If your system is unable to use secure storage, please try setting secret key(s) via environment variables.",
        style("Error").red().italic(),
        msg,
        style("kaji configure").cyan()
    );
}

async fn handle_existing_config() -> anyhow::Result<()> {
    let config = Config::global();
    println!();
    println!(
        "{} {}",
        style("Settings are saved in").dim(),
        style(config.path()).dim()
    );
    println!();

    cliclack::intro(format!(
        "{} {}",
        style(" kaji configure ").on_cyan().black(),
        style("鍛冶").dim()
    ))?;
    let mut last = HubChoice::Provider;
    let mut completed = false;
    loop {
        let (_, columns) = terminal_size();
        let status = hub_status(config).await;
        let mut screen = settings::hub_screen(&status, columns);
        screen.default = last;
        let choice = match pick(&screen) {
            Ok(choice) => choice,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => break,
            Err(error) => return Err(error.into()),
        };
        last = choice;
        if let Some(reason) = settings::hub_lock_reason(&status, choice) {
            let _ = cliclack::log::warning(reason);
            continue;
        }
        let result = match choice {
            HubChoice::Provider => configure_provider_dialog().await.map(|_| ()),
            HubChoice::Permission => configure_kaji_mode_dialog(),
            HubChoice::Connectors => connectors_dialog().await,
            HubChoice::Telemetry => telemetry_settings_dialog(),
            HubChoice::Network => network_dialog(),
            HubChoice::Extensions => extensions_hub_dialog(),
            HubChoice::CustomProviders => configure_custom_provider_dialog().await,
            HubChoice::More => configure_settings_dialog().await,
            HubChoice::Done => break,
        };
        match result {
            Ok(()) => completed = true,
            Err(error) if is_go_back(&error) || is_interrupted(&error) => {}
            Err(error) => {
                let _ = cliclack::log::error(format!("{error:#}"));
            }
        }
    }
    cliclack::outro(hub_outro(completed))?;
    Ok(())
}

/// The hub's last line: it claims a save only when a dialog went through.
fn hub_outro(completed: bool) -> &'static str {
    if completed {
        "Settings saved. They apply the next time kaji starts."
    } else {
        "Nothing changed."
    }
}

async fn hub_status(config: &Config) -> settings::HubStatus {
    let env = |name: &str| std::env::var(name).ok();
    let extensions = get_all_extensions();
    let custom_providers_dir = kaji::config::declarative_providers::custom_providers_dir();
    let custom_providers = if custom_providers_dir.exists() {
        kaji::config::declarative_providers::load_custom_providers(&custom_providers_dir)
            .map_or(0, |providers| providers.len())
    } else {
        0
    };
    let saved_mode = config.get_param_from_files::<KajiMode>("KAJI_MODE").ok();
    let provider = config.get_kaji_provider().ok();
    let provider_name = match &provider {
        Some(id) => providers()
            .await
            .into_iter()
            .find(|(metadata, _)| &metadata.name == id)
            .map(|(metadata, _)| metadata.display_name),
        None => None,
    };
    settings::HubStatus {
        provider,
        provider_name,
        model: config.get_kaji_model().ok(),
        mode: config.get_kaji_mode().unwrap_or_default(),
        mode_saved: saved_mode.is_some(),
        connectors: connector_counts(config),
        telemetry: settings::telemetry_status(config, &kaji::telemetry_policy::startup_env),
        network: settings::network_status(config, &env),
        extensions_enabled: extensions.iter().filter(|entry| entry.enabled).count(),
        extensions_total: extensions.len(),
        custom_providers,
        locks: team::HubLocks::read(config),
    }
}

#[cfg(feature = "connectors")]
fn connector_counts(config: &Config) -> Option<(usize, usize)> {
    let statuses = connectors::current_statuses(config);
    let set = statuses
        .iter()
        .filter(|status| {
            status.instance.is_configured() && status.token != connectors::TokenStatus::NotSet
        })
        .count();
    Some((set, statuses.len()))
}

#[cfg(not(feature = "connectors"))]
fn connector_counts(_config: &Config) -> Option<(usize, usize)> {
    None
}

#[cfg(feature = "connectors")]
async fn connectors_dialog() -> anyhow::Result<()> {
    let config = Config::global();
    loop {
        let (_, columns) = terminal_size();
        let statuses = connectors::current_statuses(config);
        let locked = team::HubLocks::read(config).connectors;
        let ConnectorChoice::Edit(kind) =
            pick(&connectors::connectors_screen(&statuses, columns, &locked))?
        else {
            return Ok(());
        };
        let Some(status) = statuses.iter().find(|status| status.kind == kind) else {
            continue;
        };
        let action = if status.instance.is_configured() {
            pick(&connectors::connector_actions_screen(status))?
        } else {
            ConnectorAction::Edit
        };
        match action {
            ConnectorAction::Check => match config.get_secret::<String>(kind.secret_key()) {
                Ok(token) => {
                    run_connector_check(config, kind, &status.instance, &token).await;
                }
                Err(_) => {
                    let _ = cliclack::log::warning(format!(
                        "No {} is set for {}: choose \"{}\" to add one",
                        kind.token_name(),
                        kind.label(),
                        "Change the address or token"
                    ));
                }
            },
            ConnectorAction::Edit => {
                let locked = locked.contains(&kind);
                if locked {
                    let _ = cliclack::log::info(format!(
                        "The {} address is set by the team file; only your {} can be changed here",
                        kind.label(),
                        kind.token_name()
                    ));
                }
                let ask = if locked {
                    TokenAsk::TokenOnly
                } else {
                    TokenAsk::WithAddress
                };
                if let Some(draft) =
                    back_returns_none(edit_connector(config, status, None, columns, ask).await)?
                {
                    let mut txn = SecretTransaction::new(config);
                    connectors::save(&mut txn, &draft)?;
                    txn.commit();
                    let _ = cliclack::log::success(format!(
                        "{} saved; kaji uses it from the next session",
                        kind.label()
                    ));
                }
            }
            ConnectorAction::Remove => {
                let confirmed = pick(&rows::screen(
                    format!(
                        "Remove the {} address and its {}?",
                        kind.label(),
                        kind.token_name()
                    ),
                    vec![
                        rows::row(false, "Keep it"),
                        rows::row(true, format!("Remove {}", kind.label())),
                    ],
                    false,
                    usize::MAX,
                ))?;
                if confirmed {
                    connectors::remove(config, kind)?;
                    let _ = cliclack::log::success(format!("{} removed", kind.label()));
                }
            }
            ConnectorAction::Back => {}
        }
    }
}

#[cfg(not(feature = "connectors"))]
async fn connectors_dialog() -> anyhow::Result<()> {
    Ok(())
}

fn telemetry_settings_dialog() -> anyhow::Result<()> {
    let config = Config::global();
    loop {
        let (_, columns) = terminal_size();
        let status = settings::telemetry_status(config, &kaji::telemetry_policy::startup_env);
        match pick(&settings::telemetry_screen(&status, columns))? {
            TelemetryChoice::Endpoint if status.endpoint_locked => {
                let _ = cliclack::log::warning(
                    "The OTLP endpoint is locked by the team file; ask whoever maintains it to change it",
                );
            }
            TelemetryChoice::Capture if status.capture_locked => {
                let _ = cliclack::log::warning(
                    "Message content export is locked by the team file; ask whoever maintains it to change it",
                );
            }
            TelemetryChoice::Endpoint => {
                if status.endpoint_from_env {
                    let _ = cliclack::log::info(
                        "OTEL_EXPORTER_OTLP_ENDPOINT is set in your environment and wins over this setting",
                    );
                }
                let screen = rows::value_screen(
                    "Where should kaji send OTLP traces, metrics and logs?",
                    &settings::endpoint_suggestions(&status),
                    "Enter another endpoint",
                    columns,
                )
                .with_back(ValueChoice::Back, usize::MAX);
                let endpoint = match back_returns_none(
                    pick_value(&screen, || loop {
                        let value =
                            prompt_text("OTLP endpoint", settings::LOCAL_COLLECTOR_ENDPOINT)?;
                        if settings::is_endpoint(&value) {
                            return Ok(value);
                        }
                        let _ = cliclack::log::error("Enter an http:// or https:// address");
                    })
                    .map(Some),
                )? {
                    Some(endpoint) => endpoint,
                    None => continue,
                };
                config.set_param(settings::OTLP_ENDPOINT_KEY, &endpoint)?;
                let _ = cliclack::log::success(format!(
                    "OTLP export goes to {endpoint} from the next start"
                ));
            }
            TelemetryChoice::ExportOff => {
                config.delete(settings::OTLP_ENDPOINT_KEY)?;
                let _ = cliclack::log::success("OTLP export is off from the next start");
            }
            TelemetryChoice::Capture => {
                if status.capture_from_env {
                    let _ = cliclack::log::info(format!(
                        "{} is set in your environment and wins over this setting",
                        settings::CAPTURE_CONTENT_ENV
                    ));
                }
                let capture = pick(
                    &rows::screen(
                        "Export the content of conversations with the telemetry?",
                        vec![
                            rows::row(
                                "off",
                                "Off: timings, token counts and tool names only (default)",
                            ),
                            rows::row("on", "On: also prompts, replies and tool arguments"),
                        ],
                        if status.capture { "on" } else { "off" },
                        usize::MAX,
                    )
                    .with_back("back", usize::MAX),
                )?;
                let capture = match capture {
                    "on" => true,
                    "off" => false,
                    _ => continue,
                };
                config.set_param(settings::CAPTURE_CONTENT_KEY, capture)?;
            }
            TelemetryChoice::Back => return Ok(()),
        }
    }
}

fn network_dialog() -> anyhow::Result<()> {
    let config = Config::global();
    let env = |name: &str| std::env::var(name).ok();
    let (_, columns) = terminal_size();
    let status = settings::network_status(config, &env);
    if status.from_env {
        let _ = cliclack::log::info(format!(
            "{} is set in your environment and wins over this setting",
            settings::CA_CERT_KEY
        ));
    }
    let choice = pick(&settings::network_screen(
        &status,
        &|path| path.exists(),
        columns,
    ))?;
    let path = match choice {
        NetworkChoice::Back => return Ok(()),
        NetworkChoice::SystemOnly => {
            config.delete(settings::CA_CERT_KEY)?;
            let _ = cliclack::log::success("kaji trusts the system certificates only");
            return Ok(());
        }
        NetworkChoice::Use(path) => path,
        NetworkChoice::Manual => loop {
            let path = prompt_text(
                "Path of the PEM file with your company CA",
                "/etc/ssl/certs/company-ca.pem",
            )?;
            if std::path::Path::new(&path).is_file() {
                break path;
            }
            let _ = cliclack::log::error(format!("{path} is not a readable file"));
        },
    };
    config.set_param(settings::CA_CERT_KEY, &path)?;
    let _ = cliclack::log::success(format!(
        "HTTPS connections also trust {path} from the next start"
    ));
    Ok(())
}

fn extensions_hub_dialog() -> anyhow::Result<()> {
    let choice = pick(
        &rows::screen(
            "Extensions",
            vec![
                rows::row("toggle", "Turn extensions on or off"),
                rows::row("add", "Add an extension"),
                rows::row("remove", "Remove a turned-off extension"),
            ],
            "toggle",
            usize::MAX,
        )
        .with_back("back", usize::MAX),
    )?;
    match choice {
        "toggle" => toggle_extensions_dialog(),
        "add" => configure_extensions_dialog(),
        "remove" => remove_extension_dialog(),
        _ => Ok(()),
    }
}

/// Helper function to handle OAuth configuration for a provider
async fn handle_oauth_configuration(provider_name: &str, key_name: &str) -> anyhow::Result<()> {
    let _ = cliclack::log::info(format!(
        "Configuring {} using OAuth device code flow...",
        key_name
    ));

    // Create a temporary provider instance to handle OAuth
    match create(provider_name, Vec::new()).await {
        Ok(provider) => match provider.configure_oauth().await {
            Ok(_) => {
                let _ = cliclack::log::success("OAuth authentication completed successfully!");
                Ok(())
            }
            Err(e) => {
                let _ = cliclack::log::error(format!("Failed to authenticate: {}", e));
                Err(anyhow::anyhow!(
                    "OAuth authentication failed for {}: {}",
                    key_name,
                    e
                ))
            }
        },
        Err(e) => {
            let _ = cliclack::log::error(format!("Failed to create provider for OAuth: {}", e));
            Err(anyhow::anyhow!(
                "Failed to create provider for OAuth: {}",
                e
            ))
        }
    }
}

/// The provider registry with the setup data the screens need.
pub struct ProviderInventory {
    pub providers: Vec<(ProviderMetadata, ProviderType)>,
    pub infos: Vec<ProviderInfo>,
}

impl ProviderInventory {
    pub fn metadata(&self, provider_name: &str) -> Option<&ProviderMetadata> {
        self.providers
            .iter()
            .find(|(metadata, _)| metadata.name == provider_name)
            .map(|(metadata, _)| metadata)
    }

    pub fn info(&self, provider_name: &str) -> Option<&ProviderInfo> {
        self.infos.iter().find(|info| info.id == provider_name)
    }
}

pub async fn load_inventory() -> ProviderInventory {
    let providers = providers().await;
    let catalog = kaji::providers::catalog::get_setup_catalog_entries().await;
    let infos = providers
        .iter()
        .map(|(metadata, provider_type)| {
            let entry = catalog
                .iter()
                .find(|entry| entry.provider_id == metadata.name);
            ProviderInfo::from_metadata(
                metadata,
                *provider_type,
                entry.map(|entry| entry.setup_method),
                entry.is_some_and(|entry| entry.show_only_when_installed),
            )
        })
        .collect();
    ProviderInventory { providers, infos }
}

pub async fn detect_providers(config: &Config, inventory: &ProviderInventory) -> rows::Detection {
    detect::detect(config, &inventory.providers, &inventory.infos).await
}

pub fn detection_summary(
    inventory: &ProviderInventory,
    detection: &rows::Detection,
    team_provider: Option<&str>,
) -> String {
    let ready: Vec<String> = detection
        .providers
        .iter()
        .filter(|(_, readiness)| readiness.is_ready())
        .filter_map(|(id, _)| inventory.info(id).map(|info| info.display_name.clone()))
        .collect();
    if let Some(provider) = team_provider.filter(|_| ready.is_empty()) {
        let name = inventory
            .info(provider)
            .map_or(provider, |info| info.display_name.as_str());
        format!("Your team file sets the provider: {name}")
    } else if ready.is_empty() {
        "Nothing set up yet on this machine: pick a provider below".to_string()
    } else {
        format!("Ready on this machine: {}", ready.join(", "))
    }
}

async fn choose_provider(
    inventory: &mut ProviderInventory,
    detection: &rows::Detection,
    columns: usize,
    visible: usize,
    heading: &str,
    earlier: Option<&str>,
    txn: Option<&mut SecretTransaction<'_>>,
) -> anyhow::Result<String> {
    loop {
        let screen = preselect(
            rows::provider_screen(&inventory.infos, detection, columns, visible),
            earlier.map(|id| ProviderChoice::Provider(id.to_string())),
        );
        match pick(&screen.titled(heading))? {
            ProviderChoice::Provider(name) => return Ok(name),
            ProviderChoice::CustomEndpoint => {
                let name = add_custom_provider().await?;
                if let Some(txn) = txn {
                    txn.created_provider(
                        kaji::config::declarative_providers::custom_providers_dir()
                            .join(format!("{name}.json")),
                        &kaji::config::declarative_providers::generate_api_key_name(&name),
                    );
                }
                kaji::providers::refresh_custom_providers().await?;
                *inventory = load_inventory().await;
                return Ok(name);
            }
            ProviderChoice::ShowAll => {
                if let Some(name) = browse_all_providers(inventory, detection, columns, visible)? {
                    return Ok(name);
                }
            }
            ProviderChoice::Group(_) | ProviderChoice::Back => {}
        }
    }
}

fn browse_all_providers(
    inventory: &ProviderInventory,
    detection: &rows::Detection,
    columns: usize,
    visible: usize,
) -> anyhow::Result<Option<String>> {
    loop {
        let groups = rows::provider_groups_screen(&inventory.infos, detection, visible);
        let ProviderChoice::Group(group) = pick(&groups)? else {
            return Ok(None);
        };
        let members =
            rows::provider_group_screen(group, &inventory.infos, detection, columns, visible);
        if let ProviderChoice::Provider(name) = pick(&members)? {
            return Ok(Some(name));
        }
    }
}

fn key_prompt(display_name: &str, key: &ConfigKey) -> String {
    let name = key.name.as_str();
    if key.secret && name.contains("KEY") {
        format!("Paste your {display_name} API key ({name})")
    } else if key.secret {
        format!("Enter {name} for {display_name}")
    } else if is_address_key(name) {
        format!("{display_name} server address ({name})")
    } else if name.ends_with("_COMMAND") {
        format!("{display_name} command ({name})")
    } else {
        format!("{name} for {display_name}")
    }
}

fn is_address_key(name: &str) -> bool {
    name.ends_with("_HOST") || name.ends_with("_URL") || name.ends_with("_ENDPOINT")
}

/// Values kaji can offer for a non-secret setting: the saved one, what
/// detection found answering or installed, and the provider default.
pub fn key_suggestions(
    key: &ConfigKey,
    saved: Option<&str>,
    running_address: Option<&str>,
    found_command: Option<&str>,
) -> Vec<Suggestion> {
    let answers = |value: &str| {
        running_address.is_some_and(|address| {
            detect::display_address(&detect::ollama_base_url(value)) == address
        })
    };
    let source = |label: &str, value: &str| {
        if answers(value) {
            format!("{label}, answering now")
        } else {
            label.to_string()
        }
    };
    let mut suggestions = Vec::new();
    if let Some(saved) = saved {
        suggestions.push(Suggestion::new(saved, source("current setting", saved)));
    }
    if let Some(found) = found_command {
        suggestions.push(Suggestion::new(found, "found on this machine"));
    }
    if let Some(default) = key.default.as_deref() {
        suggestions.push(Suggestion::new(default, source("default", default)));
    }
    if let Some(address) = running_address {
        if !saved.into_iter().chain(key.default.as_deref()).any(answers) {
            suggestions.push(Suggestion::new(
                format!("http://{address}"),
                "answering now",
            ));
        }
    }
    suggestions
}

fn manual_value_label(name: &str) -> &'static str {
    if is_address_key(name) {
        "Enter another address"
    } else if name.ends_with("_COMMAND") {
        "Enter another command or path"
    } else {
        "Enter another value"
    }
}

fn store_secret(
    txn: &mut SecretTransaction<'_>,
    key_name: &str,
    value: &str,
) -> anyhow::Result<()> {
    if txn.store(key_name, value)? == SecretLocation::File {
        let secrets_path = Paths::config_dir().join("secrets.yaml");
        let _ = cliclack::log::warning(format!(
            "The system keyring is not available: {key_name} was saved in the plain text file {}",
            secrets_path.display()
        ));
    }
    Ok(())
}

/// Which provider settings a screen asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeysAsked {
    /// `kaji configure` on an existing setup: every setting.
    Settings,
    FirstRun,
    /// Only what the team file leaves to the developer.
    TeamFirstRun,
}

struct KeyContext<'a> {
    provider_name: &'a str,
    display_name: &'a str,
    readiness: Option<&'a Readiness>,
    columns: usize,
    first_run: bool,
}

/// In the first run, the address a local server answers on right now is
/// taken without a question: Enter on it was the only sensible answer.
pub fn takes_running_address(
    first_run: bool,
    key_name: &str,
    readiness: Option<&Readiness>,
) -> bool {
    first_run && is_address_key(key_name) && matches!(readiness, Some(Readiness::Running { .. }))
}

/// "Configure advanced settings?" is left out of the first run when a local
/// server already answers; `kaji configure` still offers them.
pub fn asks_advanced_settings(first_run: bool, readiness: Option<&Readiness>) -> bool {
    !(first_run && matches!(readiness, Some(Readiness::Running { .. })))
}

async fn configure_single_key(
    config: &Config,
    txn: &mut SecretTransaction<'_>,
    context: &KeyContext<'_>,
    key: &ConfigKey,
    reenter: bool,
) -> anyhow::Result<()> {
    if let Ok(env_value) = std::env::var(&key.name) {
        let _ = cliclack::log::info(format!("{} is set in your environment", key.name));
        if !reenter
            && cliclack::confirm("Save this value so kaji finds it without the variable?")
                .initial_value(true)
                .interact()?
        {
            if key.secret {
                store_secret(txn, &key.name, &env_value)?;
            } else {
                config.set_param(&key.name, &env_value)?;
            }
            let _ = cliclack::log::info(env_value_note(&key.name));
        }
        return Ok(());
    }

    if key.oauth_flow {
        let signed_in = config.get_secret::<Value>(&key.name).is_ok();
        let sign_in_again = signed_in
            && pick(&Screen {
                prompt: format!("{} is already signed in", context.display_name),
                rows: vec![
                    rows::Row {
                        value: false,
                        label: "Keep the current sign-in".to_string(),
                        hint: String::new(),
                    },
                    rows::Row {
                        value: true,
                        label: "Sign in again".to_string(),
                        hint: String::new(),
                    },
                ],
                default: reenter,
                max_rows: None,
            })?;
        if !signed_in || sign_in_again {
            handle_oauth_configuration(context.provider_name, &key.name).await?;
        }
        return Ok(());
    }

    if key.secret {
        let saved = config.get_secret::<Value>(&key.name).is_ok();
        if saved && !reenter && txn.created_secret(&key.name) {
            return Ok(());
        }
        if saved && !reenter {
            let keep = pick(&Screen {
                prompt: format!("{} is already saved", key.name),
                rows: vec![
                    rows::Row {
                        value: true,
                        label: "Use the saved key".to_string(),
                        hint: String::new(),
                    },
                    rows::Row {
                        value: false,
                        label: "Enter a new key".to_string(),
                        hint: String::new(),
                    },
                ],
                default: true,
                max_rows: None,
            })?;
            if keep {
                return Ok(());
            }
        }
        if !key.required
            && !saved
            && !cliclack::confirm(format!("Would you like to set {}? (optional)", key.name))
                .initial_value(false)
                .interact()?
        {
            return Ok(());
        }
        let value: String = cliclack::password(key_prompt(context.display_name, key))
            .mask('▪')
            .interact()?;
        if !value.is_empty() {
            store_secret(txn, &key.name, value.trim())?;
        }
        return Ok(());
    }

    let saved: Option<String> = config.get_param::<String>(&key.name).ok();
    let running_address = match context.readiness {
        Some(Readiness::Running { address, .. }) if is_address_key(&key.name) => {
            Some(address.as_str())
        }
        _ => None,
    };
    let found_command = key
        .name
        .ends_with("_COMMAND")
        .then(|| {
            let command = saved.clone().or_else(|| key.default.clone())?;
            detect::find_binary(&command, &detect::cli_search_path())
        })
        .flatten()
        .map(|path| path.display().to_string());
    let suggestions = key_suggestions(
        key,
        saved.as_deref(),
        running_address,
        found_command.as_deref(),
    );

    if let Some(address) = running_address.filter(|_| {
        saved.is_none()
            && !reenter
            && takes_running_address(context.first_run, &key.name, context.readiness)
    }) {
        let value = suggestions
            .iter()
            .map(|suggestion| suggestion.value.clone())
            .find(|value| detect::display_address(&detect::ollama_base_url(value)) == address)
            .unwrap_or_else(|| format!("http://{address}"));
        let _ = cliclack::log::info(format!(
            "{} answers on {address}: kaji uses it",
            context.display_name
        ));
        config.set_param(&key.name, &value)?;
        return Ok(());
    }

    let prompt = key_prompt(context.display_name, key);
    let value = if suggestions.is_empty() {
        let prompt = if key.required {
            prompt.clone()
        } else {
            format!("{prompt} (optional, press Enter to skip)")
        };
        let value: String = cliclack::input(prompt).required(key.required).interact()?;
        value.trim().to_string()
    } else {
        let screen = rows::value_screen(
            &prompt,
            &suggestions,
            manual_value_label(&key.name),
            context.columns,
        );
        pick_value(&screen, || {
            prompt_text(&prompt, key.default.as_deref().unwrap_or_default())
        })?
    };
    if !value.is_empty() && saved.as_deref() != Some(value.as_str()) {
        config.set_param(&key.name, &value)?;
    }
    Ok(())
}

fn show_setup_steps(metadata: &ProviderMetadata) {
    if metadata.setup_steps.is_empty() {
        return;
    }
    let steps = metadata
        .setup_steps
        .iter()
        .enumerate()
        .map(|(index, step)| {
            // The steps were written for a form where the key field sits above them.
            let step = step.replace("paste it above", "paste it below");
            format!("{}. {step}", index + 1)
        })
        .collect::<Vec<_>>()
        .join("\n");
    let _ = cliclack::note(format!("Setting up {}", metadata.display_name), steps);
}

pub fn env_value_note(name: &str) -> String {
    format!("{name} will be saved with the setup when you confirm it")
}

/// The provider settings the team first run asks for: exactly those its
/// "still needed from you" list names, plus the key being typed again.
pub fn team_keys_to_ask(
    config: &Config,
    metadata: &ProviderMetadata,
    reenter: bool,
) -> Vec<String> {
    let mut keys = check::missing_provider_keys(config, metadata);
    if reenter {
        for key in metadata
            .config_keys
            .iter()
            .filter(|key| key.secret && (key.required || key.primary))
        {
            if !keys.contains(&key.name) {
                keys.push(key.name.clone());
            }
        }
    }
    keys
}

/// The last line after settings were saved with a model whose test call
/// failed: no session starts, since its first call would fail the same way.
pub fn untested_outro(path: &str) -> String {
    format!(
        "Saved to {path}. The model did not answer its test call, so no session starts: \
         run 'kaji' once it answers, or 'kaji configure' to change it."
    )
}

pub fn saved_outro(path: &str, starts_session: bool) -> String {
    if starts_session {
        format!("Saved to {path}. Starting kaji; run 'kaji configure' to change anything.")
    } else {
        format!(
            "Saved to {path}. To start a session, run 'kaji'; to change anything, run 'kaji configure'."
        )
    }
}

fn key_needs_input(config: &Config, key: &ConfigKey, reenter: bool) -> bool {
    if std::env::var(&key.name).is_ok() {
        return false;
    }
    let stored = if key.secret || key.oauth_flow {
        config.get_secret::<Value>(&key.name).is_ok()
    } else {
        config.get_param::<Value>(&key.name).is_ok()
    };
    reenter || !stored
}

async fn configure_provider_keys(
    config: &Config,
    txn: &mut SecretTransaction<'_>,
    metadata: &ProviderMetadata,
    detection: &rows::Detection,
    reenter: bool,
    columns: usize,
    asked: KeysAsked,
) -> anyhow::Result<()> {
    let only_missing = asked == KeysAsked::TeamFirstRun;
    let first_run = asked != KeysAsked::Settings;
    let context = KeyContext {
        provider_name: &metadata.name,
        display_name: &metadata.display_name,
        readiness: detection.readiness(&metadata.name),
        columns,
        first_run,
    };
    let primary: Vec<&ConfigKey> = metadata
        .config_keys
        .iter()
        .filter(|key| key.primary || key.oauth_flow)
        .collect();
    let not_ready = !context.readiness.is_some_and(Readiness::is_ready);
    if primary
        .iter()
        .any(|key| key.secret && key_needs_input(config, key, reenter))
        || (not_ready && primary.is_empty())
    {
        show_setup_steps(metadata);
    }

    if matches!(metadata.name.as_str(), "openrouter" | "tetrate")
        && primary
            .iter()
            .any(|key| key.secret && key_needs_input(config, key, reenter))
        && sign_up_in_browser(&metadata.display_name)?
    {
        let secret_key = primary.iter().find(|key| key.secret);
        match (browser_sign_up_key(&metadata.name).await, secret_key) {
            (Ok(api_key), Some(key)) => {
                store_secret(txn, &key.name, &api_key)?;
                let _ =
                    cliclack::log::success("Signed in: kaji tests the new key before saving it");
                return Ok(());
            }
            (Ok(_), None) => {}
            (Err(error), _) => {
                let _ = cliclack::log::error(format!("Browser sign-in failed: {error}"));
            }
        }
    }

    if only_missing {
        let asked = team_keys_to_ask(config, metadata, reenter);
        for key in metadata
            .config_keys
            .iter()
            .filter(|key| asked.contains(&key.name))
        {
            configure_single_key(config, txn, &context, key, reenter).await?;
        }
        return Ok(());
    }

    for key in &primary {
        configure_single_key(config, txn, &context, key, reenter).await?;
    }

    let advanced: Vec<&ConfigKey> = metadata
        .config_keys
        .iter()
        .filter(|key| !key.primary && !key.oauth_flow)
        .collect();
    if !advanced.is_empty()
        && asks_advanced_settings(first_run, context.readiness)
        && cliclack::confirm("Would you like to configure advanced settings?")
            .initial_value(false)
            .interact()?
    {
        for key in advanced {
            configure_single_key(config, txn, &context, key, reenter).await?;
        }
    }
    Ok(())
}

/// Runs the browser sign-up and returns the key it created, without saving it.
async fn browser_sign_up_key(provider_name: &str) -> anyhow::Result<String> {
    if provider_name == "openrouter" {
        OpenRouterAuth::new()?.complete_flow().await
    } else {
        TetrateAuth::new()?.complete_flow().await
    }
}

fn sign_up_in_browser(display_name: &str) -> anyhow::Result<bool> {
    Ok(pick(&Screen {
        prompt: format!("How would you like to connect {display_name}?"),
        rows: vec![
            rows::Row {
                value: false,
                label: "Paste an API key".to_string(),
                hint: String::new(),
            },
            rows::Row {
                value: true,
                label: "Sign in with the browser (creates a key for kaji)".to_string(),
                hint: String::new(),
            },
        ],
        default: false,
        max_rows: None,
    })?)
}

/// Secret keys kaji stores for this provider and could ask for again: not
/// set in the environment, not obtained through a sign-in flow.
fn reenterable_secret_keys(metadata: &ProviderMetadata) -> Vec<&ConfigKey> {
    metadata
        .config_keys
        .iter()
        .filter(|key| key.secret && !key.oauth_flow && (key.primary || key.required))
        .filter(|key| std::env::var(&key.name).is_err())
        .collect()
}

fn has_editable_settings(metadata: &ProviderMetadata) -> bool {
    metadata
        .config_keys
        .iter()
        .any(|key| key.primary && !key.oauth_flow && std::env::var(&key.name).is_err())
}

fn model_facts(
    prices: &ConfiguredPrices,
    provider_name: &str,
    metadata: &ProviderMetadata,
    model: &str,
) -> ModelFacts {
    let canonical = kaji::providers::canonical::maybe_get_canonical_model(provider_name, model);
    let known_context = metadata
        .known_models
        .iter()
        .find(|known| known.name == model && known.context_limit > 0)
        .map(|known| known.context_limit);
    let price = prices
        .pricing(Some(provider_name), Some(model))
        .and_then(|pricing| Some((pricing.input?, pricing.output?)));
    ModelFacts {
        id: model.to_string(),
        context: canonical
            .as_ref()
            .map(|canonical| canonical.limit.context)
            .filter(|context| *context > 0)
            .or(known_context),
        price,
        tools: canonical.map(|canonical| canonical.tool_call),
    }
}

pub fn model_catalog(
    config: &Config,
    provider_name: &str,
    metadata: &ProviderMetadata,
    local: bool,
    models: &[String],
) -> ModelCatalog {
    let prices = ConfiguredPrices::load(config);
    let current_model = (config.get_kaji_provider().ok().as_deref() == Some(provider_name))
        .then(|| config.get_kaji_model().ok())
        .flatten();
    let known_models: Vec<String> = metadata
        .known_models
        .iter()
        .map(|known| known.name.clone())
        .collect();
    // The team's list comes before what the provider recommends.
    let team_models: Vec<String> = config
        .get_param::<Vec<String>>(kaji::config::team::RECOMMENDED_MODELS_KEY)
        .unwrap_or_default();
    let (default_model, fast_model, known_models) = match team_models.first() {
        Some(first) => (
            first.clone(),
            None,
            team_models.iter().cloned().chain(known_models).collect(),
        ),
        None => (
            metadata.default_model.clone(),
            metadata.fast_model.clone(),
            known_models,
        ),
    };
    ModelCatalog {
        default_model,
        fast_model,
        known_models,
        current_model,
        local,
        models: models
            .iter()
            .map(|model| model_facts(&prices, provider_name, metadata, model))
            .collect(),
    }
}

fn prompt_unlisted_model(metadata: &ProviderMetadata) -> anyhow::Result<String> {
    prompt_text("Enter the model id:", &metadata.default_model)
}

/// How a screen is shown: in the wizard it carries the step heading, a back
/// row, and the earlier answer pre-selected.
struct StepView {
    columns: usize,
    visible: usize,
    heading: String,
    back: bool,
    preselect: Option<String>,
}

impl StepView {
    fn plain(columns: usize, visible: usize) -> StepView {
        StepView {
            columns,
            visible,
            heading: String::new(),
            back: false,
            preselect: None,
        }
    }

    fn decorate<V: Clone + PartialEq>(&self, mut screen: Screen<V>, back: V) -> Screen<V> {
        if self.back {
            screen = screen.with_back(back, self.visible);
        }
        screen.titled(&self.heading)
    }
}

/// Pre-selects `value` when the screen lists it.
fn preselect<V: Clone + PartialEq>(mut screen: Screen<V>, value: Option<V>) -> Screen<V> {
    if let Some(value) = value.filter(|value| screen.rows.iter().any(|row| row.value == *value)) {
        screen.default = value;
    }
    screen
}

fn pick_model(
    catalog: &ModelCatalog,
    metadata: &ProviderMetadata,
    view: &StepView,
) -> anyhow::Result<String> {
    let (columns, visible) = (view.columns, view.visible);
    loop {
        let screen = preselect(
            rows::model_screen(catalog, columns, visible),
            view.preselect.clone().map(ModelChoice::Model),
        );
        match pick(&view.decorate(screen, ModelChoice::Back))? {
            ModelChoice::Model(model) => return Ok(model),
            ModelChoice::Manual => return prompt_unlisted_model(metadata),
            ModelChoice::ShowAll => {
                if let Some(model) = browse_all_models(catalog, metadata, columns, visible)? {
                    return Ok(model);
                }
            }
            ModelChoice::Back => return Err(GoBack.into()),
            ModelChoice::Vendor(_) => {}
        }
    }
}

fn browse_all_models(
    catalog: &ModelCatalog,
    metadata: &ProviderMetadata,
    columns: usize,
    visible: usize,
) -> anyhow::Result<Option<String>> {
    if !rows::group_models_by_vendor(catalog) {
        return match pick(&rows::model_list_screen(catalog, None, columns, visible))? {
            ModelChoice::Model(model) => Ok(Some(model)),
            ModelChoice::Manual => prompt_unlisted_model(metadata).map(Some),
            _ => Ok(None),
        };
    }
    loop {
        match pick(&rows::model_vendors_screen(catalog, visible))? {
            ModelChoice::Vendor(vendor) => {
                match pick(&rows::model_list_screen(
                    catalog,
                    Some(&vendor),
                    columns,
                    visible,
                ))? {
                    ModelChoice::Model(model) => return Ok(Some(model)),
                    ModelChoice::Manual => return prompt_unlisted_model(metadata).map(Some),
                    _ => {}
                }
            }
            ModelChoice::Manual => return prompt_unlisted_model(metadata).map(Some),
            _ => return Ok(None),
        }
    }
}

/// Model choice when the provider cannot list its models.
fn pick_model_without_list(
    config: &Config,
    provider_name: &str,
    metadata: &ProviderMetadata,
    view: &StepView,
) -> anyhow::Result<String> {
    let mut suggestions = Vec::new();
    if let Some(model) = &view.preselect {
        suggestions.push(Suggestion::new(model.clone(), "your earlier choice"));
    }
    if let Ok(model) = std::env::var("KAJI_MODEL") {
        suggestions.push(Suggestion::new(model, "set in your environment"));
    }
    if config.get_kaji_provider().ok().as_deref() == Some(provider_name) {
        if let Ok(model) = config.get_kaji_model() {
            suggestions.push(Suggestion::new(model, "current setting"));
        }
    }
    if !metadata.default_model.is_empty() {
        suggestions.push(Suggestion::new(
            metadata.default_model.clone(),
            "recommended",
        ));
    }
    for known in &metadata.known_models {
        suggestions.push(Suggestion::new(known.name.clone(), "known model"));
    }
    let screen = rows::value_screen(
        "Which model?",
        &suggestions,
        rows::MANUAL_MODEL_LABEL,
        view.columns,
    );
    pick_value(&view.decorate(screen, ValueChoice::Back), || {
        prompt_unlisted_model(metadata)
    })
}

async fn choose_thinking_effort(
    provider: &Arc<dyn Provider>,
    model: &str,
    view: &StepView,
) -> anyhow::Result<Option<ThinkingEffort>> {
    let supports_thinking = match provider.fetch_model_info(model).await {
        Ok(model_info) => model_info.reasoning,
        Err(_) => kaji_providers::model::ModelConfig::new(model).is_reasoning_model(),
    };
    if !supports_thinking {
        return Ok(None);
    }
    let levels = [
        ("off", "Off: no extended thinking"),
        ("low", "Low: faster answers, lighter reasoning"),
        ("medium", "Medium: moderate thinking"),
        ("high", "High: deep reasoning"),
        ("max", "Max: no limit on thinking depth"),
    ];
    let screen = rows::screen(
        format!("{model} can think before answering: how much?"),
        levels
            .iter()
            .map(|(value, label)| rows::row(*value, *label))
            .collect(),
        "off",
        usize::MAX,
    );
    let level = pick(&view.decorate(screen, "back"))?;
    if level == "back" {
        return Err(GoBack.into());
    }
    let effort: ThinkingEffort = level
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid thinking effort"))?;
    Ok(Some(effort))
}

fn report_failure(
    stage: FailureStage,
    error: &str,
    display_name: &str,
    metadata: &ProviderMetadata,
    team_provider: bool,
) -> anyhow::Result<(SetupErrorKind, Recovery)> {
    let kind = classify_setup_error(error);
    let _ = cliclack::log::error(describe_setup_error(kind, display_name));
    let _ = cliclack::log::remark(style(error).dim().to_string());
    let mut screen = recovery_screen(
        stage,
        kind,
        !reenterable_secret_keys(metadata).is_empty(),
        has_editable_settings(metadata),
    );
    if team_provider || Config::global().is_locked(&["KAJI_PROVIDER"]) {
        screen = recovery::fixed_provider(screen);
    }
    Ok((kind, pick(&screen)?))
}

fn save_provider(
    config: &Config,
    provider_name: &str,
    model: &str,
    effort: Option<ThinkingEffort>,
) -> anyhow::Result<()> {
    kaji::config::set_active_provider(config, provider_name, model)?;
    if let Some(effort) = effort {
        config.set_kaji_thinking_effort(effort)?;
    }
    print_config_file_saved()
}

enum ProviderSetup {
    Saved,
    ChooseAnother,
}

pub async fn configure_provider_dialog() -> anyhow::Result<bool> {
    let config = Config::global();
    let (terminal_rows, columns) = terminal_size();
    let visible = rows::visible_rows(terminal_rows);

    let spin = spinner();
    spin.start("Looking for providers on this machine...");
    let mut inventory = load_inventory().await;
    let detection = detect_providers(config, &inventory).await;
    spin.stop(detection_summary(&inventory, &detection, None));

    loop {
        let provider_name =
            choose_provider(&mut inventory, &detection, columns, visible, "", None, None).await?;
        match setup_provider(
            config,
            &inventory,
            &detection,
            &provider_name,
            columns,
            visible,
        )
        .await?
        {
            ProviderSetup::Saved => return Ok(true),
            ProviderSetup::ChooseAnother => {}
        }
    }
}

async fn setup_provider(
    config: &Config,
    inventory: &ProviderInventory,
    detection: &rows::Detection,
    provider_name: &str,
    columns: usize,
    visible: usize,
) -> anyhow::Result<ProviderSetup> {
    let metadata = inventory
        .metadata(provider_name)
        .ok_or_else(|| anyhow::anyhow!("Unknown provider: {provider_name}"))?;
    let mut txn = SecretTransaction::new(config);
    let mut reenter = false;
    let view = StepView::plain(columns, visible);
    loop {
        configure_provider_keys(
            config,
            &mut txn,
            metadata,
            detection,
            reenter,
            columns,
            KeysAsked::Settings,
        )
        .await?;
        match choose_and_test_model(config, &mut txn, inventory, provider_name, &view).await? {
            ModelOutcome::Chosen { model, effort, .. } => {
                save_provider(config, provider_name, &model, effort)?;
                txn.commit();
                return Ok(ProviderSetup::Saved);
            }
            ModelOutcome::ReEnterKey => reenter = true,
            ModelOutcome::ChooseAnotherProvider => return Ok(ProviderSetup::ChooseAnother),
        }
    }
}

enum ModelOutcome {
    Chosen {
        model: String,
        effort: Option<ThinkingEffort>,
        tested: bool,
    },
    ReEnterKey,
    ChooseAnotherProvider,
}

/// Lists the provider's models, lets the user pick one, and makes one real
/// test call. Nothing is saved here.
async fn choose_and_test_model(
    config: &Config,
    txn: &mut SecretTransaction<'_>,
    inventory: &ProviderInventory,
    provider_name: &str,
    view: &StepView,
) -> anyhow::Result<ModelOutcome> {
    let metadata = inventory
        .metadata(provider_name)
        .ok_or_else(|| anyhow::anyhow!("Unknown provider: {provider_name}"))?;
    let local = inventory
        .info(provider_name)
        .is_some_and(|info| info.kind == ProviderKind::Local);
    let display_name = metadata.display_name.as_str();
    let provider = create(provider_name, Vec::new()).await?;

    'models: loop {
        let spin = spinner();
        spin.start(format!("Asking {display_name} for its models..."));
        let fetched = retry_operation(&RetryConfig::default(), || async {
            provider
                .fetch_recommended_models(kaji::model_config::global_toolshim())
                .await
        })
        .await;
        let models = match fetched {
            Ok(models) => {
                spin.stop(format!("{display_name} answered"));
                models
            }
            Err(error) => {
                spin.error(format!("{display_name} did not list its models"));
                let (_, choice) = report_failure(
                    FailureStage::ModelList,
                    &error.to_string(),
                    display_name,
                    metadata,
                    false,
                )?;
                match choice {
                    Recovery::ReEnterKey => return Ok(ModelOutcome::ReEnterKey),
                    Recovery::TryAgain => continue 'models,
                    Recovery::ChooseAnotherProvider => {
                        return Ok(ModelOutcome::ChooseAnotherProvider)
                    }
                    Recovery::EnterModelManually
                    | Recovery::PickAnotherModel
                    | Recovery::SaveAnyway => Vec::new(),
                }
            }
        };
        let catalog = model_catalog(config, provider_name, metadata, local, &models);

        'pick: loop {
            let model = if models.is_empty() {
                pick_model_without_list(config, provider_name, metadata, view)?
            } else {
                pick_model(&catalog, metadata, view)?
            };
            let effort = choose_thinking_effort(&provider, &model, view).await?;

            loop {
                let spin = spinner();
                spin.start(format!("Testing {model} with a tool call..."));
                let toolshim_enabled = std::env::var("KAJI_TOOLSHIM")
                    .map(|val| val == "1" || val.to_lowercase() == "true")
                    .unwrap_or(false);
                let toolshim_model = std::env::var("KAJI_TOOLSHIM_OLLAMA_MODEL").ok();
                let tested = test_provider_configuration(
                    provider_name,
                    &model,
                    toolshim_enabled,
                    toolshim_model,
                )
                .await;
                let error = match tested {
                    Ok(()) => {
                        spin.stop(format!("{display_name} answered with {model}"));
                        return Ok(ModelOutcome::Chosen {
                            model,
                            effort,
                            tested: true,
                        });
                    }
                    Err(error) => error,
                };
                spin.error(format!("The test call to {model} failed"));
                let (kind, choice) = report_failure(
                    FailureStage::Test,
                    &error.to_string(),
                    display_name,
                    metadata,
                    false,
                )?;
                if kind == SetupErrorKind::Authentication {
                    for key in reenterable_secret_keys(metadata) {
                        txn.mark_rejected(&key.name);
                    }
                }
                match choice {
                    Recovery::ReEnterKey => return Ok(ModelOutcome::ReEnterKey),
                    Recovery::TryAgain => {}
                    Recovery::PickAnotherModel | Recovery::EnterModelManually => continue 'pick,
                    Recovery::ChooseAnotherProvider => {
                        return Ok(ModelOutcome::ChooseAnotherProvider)
                    }
                    Recovery::SaveAnyway => {
                        return Ok(ModelOutcome::Chosen {
                            model,
                            effort,
                            tested: false,
                        })
                    }
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WizardEnd {
    Started,
    Saved,
    Abandoned,
}

/// The first-run wizard: provider, model, permission mode, integrations,
/// then a summary. Nothing stays written unless the summary is confirmed.
async fn run_first_run_wizard(config: &Config, starts_session: bool) -> anyhow::Result<WizardEnd> {
    let (terminal_rows, columns) = terminal_size();
    let visible = rows::visible_rows(terminal_rows);
    let mut txn = SecretTransaction::new(config);

    #[cfg(feature = "telemetry")]
    configure_telemetry_consent_dialog()?;

    cliclack::intro(format!(
        "{} {}",
        style(" kaji setup ").on_cyan().black(),
        style("鍛冶").dim()
    ))?;
    let spin = spinner();
    spin.start("Looking for providers on this machine...");
    let mut inventory = load_inventory().await;
    let detection = detect_providers(config, &inventory).await;
    let team_provider = config
        .team()
        .and_then(|team| TeamPreset::from_team(team).provider);
    spin.stop(detection_summary(
        &inventory,
        &detection,
        team_provider.as_deref(),
    ));

    let mut state = match config.team() {
        Some(team) => Wizard::with_team(TeamPreset::from_team(team)),
        None => Wizard::new(),
    };
    loop {
        let answer = wizard_screen(
            &mut txn,
            &mut inventory,
            &detection,
            &state,
            columns,
            visible,
        )
        .await;
        let input = match answer {
            Ok(input) => input,
            Err(error) if is_go_back(&error) => Input::Back,
            Err(error) if is_interrupted(&error) => Input::Abandon,
            Err(error) => return Err(error),
        };
        let (next, effects) = state.next(input);
        state = next;
        for effect in &effects {
            match wizard::apply(&mut txn, effect)? {
                Applied::Continue => {}
                Applied::Started => {
                    set_extension(ExtensionEntry {
                        enabled: true,
                        config: ExtensionConfig::default(),
                    });
                    txn.commit();
                    cliclack::outro(saved_outro(&config.path(), starts_session))?;
                    return Ok(WizardEnd::Started);
                }
                Applied::Saved => {
                    set_extension(ExtensionEntry {
                        enabled: true,
                        config: ExtensionConfig::default(),
                    });
                    txn.commit();
                    cliclack::outro(untested_outro(&config.path()))?;
                    return Ok(WizardEnd::Saved);
                }
                Applied::Abandoned => return Ok(WizardEnd::Abandoned),
            }
        }
    }
}

async fn wizard_screen(
    txn: &mut SecretTransaction<'_>,
    inventory: &mut ProviderInventory,
    detection: &rows::Detection,
    state: &Wizard,
    columns: usize,
    visible: usize,
) -> anyhow::Result<Input> {
    let config = txn.config();
    let draft = &state.draft;
    let heading = state.step.heading();
    match state.step {
        Step::Team => {
            let team = config
                .team()
                .ok_or_else(|| anyhow::anyhow!("the team file is gone"))?;
            let missing = team_missing_items(config, inventory, &draft.preset);
            let rows = team::summary_rows(team, &|id| {
                inventory
                    .info(id)
                    .map_or(id.to_string(), |info| info.display_name.clone())
            });
            cliclack::note(
                team::summary_title(team),
                team::summary_body(&rows, &missing, columns),
            )?;
            Ok(match pick(&team::summary_screen(missing.len()))? {
                TeamChoice::Continue => Input::Confirm,
                TeamChoice::Quit => Input::Abandon,
            })
        }
        Step::Provider => {
            let provider = match (&draft.provider, draft.reenter_key, &draft.preset.provider) {
                (Some(provider), true, _) => provider.clone(),
                (_, _, Some(team_provider)) => team_provider.clone(),
                _ => {
                    choose_provider(
                        inventory,
                        detection,
                        columns,
                        visible,
                        &heading,
                        draft.provider.as_deref(),
                        Some(&mut *txn),
                    )
                    .await?
                }
            };
            let metadata = inventory
                .metadata(&provider)
                .ok_or_else(|| anyhow::anyhow!("Unknown provider: {provider}"))?;
            configure_provider_keys(
                config,
                txn,
                metadata,
                detection,
                draft.reenter_key,
                columns,
                if state.team_mode() {
                    KeysAsked::TeamFirstRun
                } else {
                    KeysAsked::FirstRun
                },
            )
            .await?;
            Ok(Input::ProviderChosen(provider))
        }
        Step::Model if draft.preset.model.is_some() => {
            let provider = draft
                .provider
                .clone()
                .ok_or_else(|| anyhow::anyhow!("no provider was chosen"))?;
            let model = draft.preset.model.clone().unwrap_or_default();
            verify_team_model(txn, inventory, &provider, &model).await
        }
        Step::Model => {
            let provider = draft
                .provider
                .clone()
                .ok_or_else(|| anyhow::anyhow!("no provider was chosen"))?;
            let view = StepView {
                columns,
                visible,
                heading,
                back: true,
                preselect: draft.model.clone(),
            };
            Ok(
                match choose_and_test_model(config, txn, inventory, &provider, &view).await? {
                    ModelOutcome::Chosen {
                        model,
                        effort,
                        tested: true,
                    } => Input::ModelTested { model, effort },
                    ModelOutcome::Chosen { model, effort, .. } => {
                        Input::ModelUntested { model, effort }
                    }
                    ModelOutcome::ReEnterKey => Input::ReEnterKey,
                    ModelOutcome::ChooseAnotherProvider => Input::ChooseAnotherProvider,
                },
            )
        }
        Step::Permission => Ok(
            match pick(&wizard::wizard_permission_screen(draft.mode, columns))? {
                ModeChoice::Mode(mode) => Input::ModeChosen(mode),
                ModeChoice::Back => Input::Back,
            },
        ),
        Step::Integrations if state.team_mode() => {
            team_tokens_step(config, &draft.preset.connectors, &draft.connectors, columns).await
        }
        Step::Integrations => integrations_step(config, &draft.connectors, columns).await,
        Step::Ready => {
            let provider = draft.provider.as_deref().unwrap_or_default();
            let name = inventory
                .info(provider)
                .map_or(provider, |info| info.display_name.as_str());
            cliclack::note(
                "Your setup",
                wizard::ready_summary(draft, name, &config.path()),
            )?;
            Ok(match pick(&wizard::ready_screen(draft.tested))? {
                ReadyChoice::Start => Input::Confirm,
                ReadyChoice::Back => Input::Back,
                ReadyChoice::Quit => Input::Abandon,
            })
        }
    }
}

/// What the developer still has to give when the team file sets the rest.
fn team_missing_items(
    config: &Config,
    inventory: &ProviderInventory,
    preset: &TeamPreset,
) -> Vec<String> {
    let provider = preset
        .provider
        .as_deref()
        .and_then(|provider| inventory.metadata(provider))
        .map(|metadata| {
            (
                metadata.display_name.clone(),
                check::missing_provider_keys(config, metadata),
            )
        });
    let required = config
        .team()
        .map(team::required_connectors)
        .unwrap_or_default();
    team::missing_items(
        preset,
        provider.as_ref(),
        &tokens_not_set(config, &preset.connectors),
        &required,
    )
}

/// What a successful model-list call proved: a provider that takes no key
/// was only reached.
fn access_checked(display_name: &str, keys: &[kaji::providers::base::ConfigKey]) -> String {
    if keys.iter().any(|key| key.secret && !key.oauth_flow) {
        format!("{display_name} accepted your key")
    } else {
        format!("{display_name} answered and lists its models")
    }
}

/// The team chose the model: one read-only call (the model list) checks
/// the developer's key before anything is saved.
async fn verify_team_model(
    txn: &mut SecretTransaction<'_>,
    inventory: &ProviderInventory,
    provider_name: &str,
    model: &str,
) -> anyhow::Result<Input> {
    let metadata = inventory
        .metadata(provider_name)
        .ok_or_else(|| anyhow::anyhow!("Unknown provider: {provider_name}"))?;
    let display_name = metadata.display_name.as_str();
    loop {
        let spin = spinner();
        spin.start(format!("Checking your access to {display_name}..."));
        let listed = match create(provider_name, Vec::new()).await {
            Ok(provider) => provider
                .fetch_supported_models()
                .await
                .map_err(|error| anyhow::anyhow!(error.to_string())),
            Err(error) => Err(error),
        };
        let error = match listed {
            Ok(models) if models.is_empty() => {
                spin.stop(format!(
                    "{display_name} does not list its models: your key is checked at the first request"
                ));
                return Ok(Input::ModelUntested {
                    model: model.to_string(),
                    effort: None,
                });
            }
            Ok(models) => {
                spin.stop(access_checked(display_name, &metadata.config_keys));
                if !models.iter().any(|listed| listed == model) {
                    let _ = cliclack::log::warning(format!(
                        "{model}, chosen by your team, is not in the models {display_name} lists"
                    ));
                }
                return Ok(Input::ModelTested {
                    model: model.to_string(),
                    effort: None,
                });
            }
            Err(error) => error,
        };
        spin.error(format!("{display_name} did not accept the request"));
        let (kind, choice) = report_failure(
            FailureStage::ModelList,
            &error.to_string(),
            display_name,
            metadata,
            true,
        )?;
        if kind == SetupErrorKind::Authentication {
            for key in reenterable_secret_keys(metadata) {
                txn.mark_rejected(&key.name);
            }
        }
        match choice {
            Recovery::ReEnterKey => return Ok(Input::ReEnterKey),
            Recovery::TryAgain => {}
            Recovery::ChooseAnotherProvider => return Ok(Input::ChooseAnotherProvider),
            Recovery::EnterModelManually | Recovery::PickAnotherModel | Recovery::SaveAnyway => {
                return Ok(Input::ModelUntested {
                    model: model.to_string(),
                    effort: None,
                })
            }
        }
    }
}

/// With a team file: only the tokens of the connectors it sets, each
/// checked read-only before saving.
#[cfg(feature = "connectors")]
async fn team_tokens_step(
    config: &Config,
    kinds: &[ConnectorKind],
    entered: &[ConnectorDraft],
    columns: usize,
) -> anyhow::Result<Input> {
    let statuses = connectors::current_statuses(config);
    let required = config
        .team()
        .map(team::required_connectors)
        .unwrap_or_default();
    let mut drafts = entered.to_vec();
    for status in statuses
        .iter()
        .filter(|status| kinds.contains(&status.kind) && !status.token.is_set())
    {
        if drafts.iter().any(|draft| draft.kind == status.kind) {
            continue;
        }
        let token = if required.contains(&status.kind) {
            TokenAsk::Required
        } else {
            TokenAsk::Optional
        };
        match back_returns_none(edit_connector(config, status, None, columns, token).await)? {
            Some(draft) => drafts.push(draft),
            None => return Ok(Input::IntegrationsBack(drafts)),
        }
    }
    Ok(Input::IntegrationsDone(drafts))
}

#[cfg(not(feature = "connectors"))]
async fn team_tokens_step(
    _config: &Config,
    _kinds: &[connectors::ConnectorKind],
    entered: &[ConnectorDraft],
    _columns: usize,
) -> anyhow::Result<Input> {
    Ok(Input::IntegrationsDone(entered.to_vec()))
}

#[cfg(feature = "connectors")]
async fn integrations_step(
    config: &Config,
    entered: &[ConnectorDraft],
    columns: usize,
) -> anyhow::Result<Input> {
    let statuses = connectors::current_statuses(config);
    let mut drafts = entered.to_vec();
    loop {
        match pick(&wizard::integrations_screen(&statuses, &drafts, columns))? {
            IntegrationChoice::Continue => return Ok(Input::IntegrationsDone(drafts)),
            IntegrationChoice::Back => return Ok(Input::IntegrationsBack(drafts)),
            IntegrationChoice::Connector(kind) => {
                let Some(status) = statuses.iter().find(|status| status.kind == kind) else {
                    continue;
                };
                let earlier = drafts.iter().find(|draft| draft.kind == kind).cloned();
                if let Some(draft) = back_returns_none(
                    edit_connector(config, status, earlier, columns, TokenAsk::WithAddress).await,
                )? {
                    drafts.retain(|existing| existing.kind != kind);
                    drafts.push(draft);
                    drafts.sort_by_key(|draft| draft.kind);
                }
            }
        }
    }
}

#[cfg(not(feature = "connectors"))]
async fn integrations_step(
    _config: &Config,
    entered: &[ConnectorDraft],
    columns: usize,
) -> anyhow::Result<Input> {
    Ok(
        match pick(&wizard::integrations_screen(&[], entered, columns))? {
            IntegrationChoice::Back => Input::IntegrationsBack(entered.to_vec()),
            _ => Input::IntegrationsDone(entered.to_vec()),
        },
    )
}

/// A "← Back" inside a sub-flow ends that sub-flow only.
fn back_returns_none<T>(result: anyhow::Result<Option<T>>) -> anyhow::Result<Option<T>> {
    match result {
        Err(error) if is_go_back(&error) => Ok(None),
        other => other,
    }
}

/// What `edit_connector` asks: the address and the token, or only the
/// token of a connector whose address the team file sets, which the team
/// may require or leave optional.
#[cfg(feature = "connectors")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenAsk {
    WithAddress,
    TokenOnly,
    Optional,
    Required,
}

/// Asks for a connector's address, token (and OKD namespaces), then checks
/// the connection. Returns what to save; nothing is written here.
#[cfg(feature = "connectors")]
async fn edit_connector(
    config: &Config,
    status: &ConnectorStatus,
    earlier: Option<ConnectorDraft>,
    columns: usize,
    ask: TokenAsk,
) -> anyhow::Result<Option<ConnectorDraft>> {
    let token_only = ask != TokenAsk::WithAddress;
    let kind = status.kind;
    let mut instance = earlier
        .as_ref()
        .map_or_else(|| status.instance.clone(), |draft| draft.instance.clone());
    let mut token = earlier.and_then(|draft| draft.token);
    loop {
        if !token_only {
            instance.url = Some(ask_connector_address(
                kind,
                instance.url.as_deref(),
                columns,
            )?);
            if kind == ConnectorKind::Okd {
                instance.namespaces = ask_okd_namespaces(&instance.namespaces)?;
            }
        }
        let current = if token.is_some() {
            TokenStatus::Saved
        } else {
            status.token
        };
        let _ = cliclack::log::remark(format!("Where to find it: {}", kind.token_steps()));
        match pick(&connectors::token_screen(
            kind,
            current,
            &|name| std::env::var(name).ok(),
            ask == TokenAsk::Optional,
        ))? {
            TokenChoice::Import(variable) => token = std::env::var(&variable).ok(),
            TokenChoice::Paste => {
                let value: String = cliclack::password(format!(
                    "Paste the {} {} ({})",
                    kind.label(),
                    kind.token_name(),
                    kind.secret_key()
                ))
                .mask('▪')
                .interact()?;
                token = Some(value.trim().to_string()).filter(|value| !value.is_empty());
            }
            TokenChoice::Keep => {}
            TokenChoice::Skip => {
                return Ok(Some(ConnectorDraft {
                    kind,
                    instance,
                    token: None,
                    check: None,
                }))
            }
            TokenChoice::Back => return Err(GoBack.into()),
        }

        let usable = token
            .clone()
            .or_else(|| config.get_secret::<String>(kind.secret_key()).ok());
        let check = match usable {
            Some(value) => {
                let outcome = run_connector_check(config, kind, &instance, &value).await;
                Some(outcome)
            }
            None if ask == TokenAsk::Required => {
                let _ = cliclack::log::error(format!(
                    "Your team file requires a {} {}: paste one, or press Esc to quit",
                    kind.label(),
                    kind.token_name()
                ));
                continue;
            }
            None => {
                let _ = cliclack::log::warning(format!(
                    "No {} yet: {} stays unusable until one is set",
                    kind.token_name(),
                    kind.label()
                ));
                None
            }
        };
        let passed = check.as_ref().is_none_or(CheckOutcome::passed);
        let draft = ConnectorDraft {
            kind,
            instance: instance.clone(),
            token: token.clone(),
            check: check.as_ref().map(|outcome| outcome.short().to_string()),
        };
        if passed {
            return Ok(Some(draft));
        }
        let next = pick(
            &rows::screen(
                format!("{} did not answer as expected", kind.label()),
                vec![
                    rows::row("edit", "Change the address or token"),
                    rows::row("keep", "Keep these settings anyway"),
                ],
                "edit",
                usize::MAX,
            )
            .with_back("back", usize::MAX),
        )?;
        match next {
            "keep" => return Ok(Some(draft)),
            "back" => return Err(GoBack.into()),
            _ => {}
        }
    }
}

#[cfg(feature = "connectors")]
async fn run_connector_check(
    config: &Config,
    kind: ConnectorKind,
    instance: &connectors::InstanceConfig,
    token: &str,
) -> CheckOutcome {
    let default_ca = config
        .get_param_from_files::<String>(settings::CA_CERT_KEY)
        .ok()
        .map(std::path::PathBuf::from);
    let spin = spinner();
    spin.start(format!(
        "Asking {} who this token belongs to...",
        kind.label()
    ));
    let outcome = connectors::check(kind, instance, token, default_ca).await;
    if outcome.passed() {
        spin.stop(outcome.line(kind));
    } else {
        spin.error(outcome.line(kind));
    }
    outcome
}

#[cfg(feature = "connectors")]
fn ask_connector_address(
    kind: ConnectorKind,
    current: Option<&str>,
    columns: usize,
) -> anyhow::Result<String> {
    let prompt = format!("{} server address", kind.label());
    let typed = || -> anyhow::Result<String> {
        loop {
            let value = prompt_text(&prompt, kind.address_example())?;
            match connectors::validate_address(kind, &value) {
                Ok(address) => return Ok(address),
                Err(error) => {
                    let _ = cliclack::log::error(format!("{error:#}"));
                }
            }
        }
    };
    let Some(current) = current else {
        return typed();
    };
    let screen = rows::value_screen(
        &prompt,
        &[Suggestion::new(current, "current setting")],
        "Enter another address",
        columns,
    )
    .with_back(ValueChoice::Back, usize::MAX);
    pick_value(&screen, typed)
}

#[cfg(feature = "connectors")]
fn ask_okd_namespaces(current: &[String]) -> anyhow::Result<Vec<String>> {
    let mut rows_list = vec![rows::row(
        "all",
        "Every namespace the token can read (no allow-list)",
    )];
    if !current.is_empty() {
        rows_list.insert(
            0,
            rows::row("keep", format!("Keep only {}", current.join(", "))),
        );
    }
    rows_list.push(rows::row("list", "Only some namespaces: enter them"));
    let default = rows_list[0].value;
    let choice = pick(
        &rows::screen(
            "Which OKD namespaces may kaji read?",
            rows_list,
            default,
            usize::MAX,
        )
        .with_back("back", usize::MAX),
    )?;
    Ok(match choice {
        "keep" => current.to_vec(),
        "all" => Vec::new(),
        "back" => return Err(GoBack.into()),
        _ => prompt_text("Namespaces, separated by commas", "team-dev, team-staging")?
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .collect(),
    })
}

/// Configure extensions that can be used with kaji
/// Dialog for toggling which extensions are enabled/disabled
pub fn toggle_extensions_dialog() -> anyhow::Result<()> {
    for warning in kaji::config::get_warnings() {
        eprintln!("{}", style(format!("Warning: {}", warning)).yellow());
    }

    let extensions = get_all_extensions();

    if extensions.is_empty() {
        cliclack::outro(
            "No extensions configured yet. Run configure and add some extensions first.",
        )?;
        return Ok(());
    }

    // Create a list of extension names and their enabled status
    let mut extension_status: Vec<(String, bool)> = extensions
        .iter()
        .map(|entry| (entry.config.name().to_string(), entry.enabled))
        .collect();

    // Sort extensions alphabetically by name
    extension_status.sort_by(|a, b| a.0.cmp(&b.0));

    // Get currently enabled extensions for the selection
    let enabled_extensions: Vec<&String> = extension_status
        .iter()
        .filter(|(_, enabled)| *enabled)
        .map(|(name, _)| name)
        .collect();

    // Let user toggle extensions
    let selected = cliclack::multiselect(
        "enable extensions: (use \"space\" to toggle and \"enter\" to submit)",
    )
    .required(false)
    .items(
        &extension_status
            .iter()
            .map(|(name, _)| (name, name.as_str(), MULTISELECT_VISIBILITY_HINT))
            .collect::<Vec<_>>(),
    )
    .initial_values(enabled_extensions)
    .interact()?;

    // Update enabled status for each extension
    for name in extension_status.iter().map(|(name, _)| name) {
        set_extension_enabled(
            &name_to_key(name),
            selected.iter().any(|s| s.as_str() == name),
        );
    }

    let config = Config::global();
    cliclack::outro(format!(
        "Extension settings saved successfully to {}",
        config.path()
    ))?;
    Ok(())
}

/// Choices for a number setting: `(value, description)`, the first one pre-selected.
pub fn number_suggestions(options: &[(u64, &str)]) -> Vec<Suggestion> {
    options
        .iter()
        .map(|(value, description)| Suggestion::new(value.to_string(), *description))
        .collect()
}

fn pick_number(prompt: &str, options: &[(u64, &str)], manual_label: &str) -> anyhow::Result<u64> {
    let (_, columns) = terminal_size();
    let screen = rows::value_screen(prompt, &number_suggestions(options), manual_label, columns);
    let placeholder = options
        .first()
        .map(|(value, _)| value.to_string())
        .unwrap_or_default();
    let value = pick_value(&screen, || {
        prompt_number::<u64>(prompt, &placeholder).map(|value| value.to_string())
    })?;
    Ok(value.parse()?)
}

fn prompt_extension_timeout() -> anyhow::Result<u64> {
    let default = kaji::config::DEFAULT_EXTENSION_TIMEOUT;
    let mut options = vec![(default, "default")];
    options.extend(
        [(60, "1 minute"), (600, "10 minutes"), (1800, "30 minutes")]
            .into_iter()
            .filter(|(value, _)| *value != default),
    );
    pick_number(
        "Timeout for this extension's tools, in seconds",
        &options,
        "Enter another timeout",
    )
}

const COMMON_HEADER_NAMES: [(&str, &str); 3] = [
    ("Authorization", "bearer or basic credentials"),
    ("X-API-Key", "API key header"),
    ("api-key", "Azure-style key header"),
];

fn pick_header_name() -> anyhow::Result<String> {
    let (_, columns) = terminal_size();
    let suggestions: Vec<Suggestion> = COMMON_HEADER_NAMES
        .iter()
        .map(|(name, description)| Suggestion::new(*name, *description))
        .collect();
    let screen = rows::value_screen(
        "Header name",
        &suggestions,
        "Enter another header name",
        columns,
    );
    pick_value(&screen, || {
        prompt_text("Header name:", "x-origin-client-id")
    })
}

fn prompt_extension_description() -> anyhow::Result<String> {
    Ok(cliclack::input("Enter a description for this extension:")
        .placeholder("Description")
        .validate(|input: &String| {
            if input.trim().is_empty() {
                Err("Please enter a valid description")
            } else {
                Ok(())
            }
        })
        .interact()?)
}

fn prompt_extension_name(placeholder: &str) -> anyhow::Result<String> {
    let extensions = get_all_extension_names();
    Ok(
        cliclack::input("What would you like to call this extension?")
            .placeholder(placeholder)
            .validate(move |input: &String| {
                if input.is_empty() {
                    Err("Please enter a name")
                } else if extensions.contains(input) {
                    Err("An extension with this name already exists")
                } else {
                    Ok(())
                }
            })
            .interact()?,
    )
}

fn try_store_secret(config: &Config, key_name: &str, value: String) -> anyhow::Result<bool> {
    match config.set_secret(key_name, &value) {
        Ok(_) => Ok(true),
        Err(ConfigError::FallbackToFileStorage) => {
            let secrets_path = Paths::config_dir().join("secrets.yaml");
            let _ = cliclack::log::warning(format!(
                "The system keyring is not available: {key_name} was saved in the plain text file {}",
                secrets_path.display()
            ));
            Ok(true)
        }
        Err(e) => {
            cliclack::outro(style(format!(
                "Failed to store {} securely: {}. Please ensure your system's secure storage is accessible. Alternatively you can run with KAJI_DISABLE_KEYRING=true or set the key in your environment variables",
                key_name, e
            )).on_red().white())?;
            Ok(false)
        }
    }
}

fn collect_env_vars() -> anyhow::Result<(HashMap<String, String>, Vec<String>)> {
    let envs = HashMap::new();
    let mut env_keys = Vec::new();
    let config = Config::global();

    if !cliclack::confirm("Would you like to add environment variables?").interact()? {
        return Ok((envs, env_keys));
    }

    let (_, columns) = terminal_size();
    let in_environment: Vec<String> = std::env::vars().map(|(name, _)| name).collect();
    loop {
        let screen = rows::value_screen(
            "Environment variable name",
            &settings::env_name_suggestions(
                &configured_extension_values().env_keys,
                &in_environment,
            ),
            "Type another name",
            columns,
        );
        let key = pick_value(&screen, || {
            prompt_text("Environment variable name", "API_KEY")
        })?;

        let value: String = cliclack::password("Environment variable value:")
            .mask('▪')
            .interact()?;

        if !try_store_secret(config, &key, value)? {
            return Err(anyhow::anyhow!("Failed to store secret"));
        }
        env_keys.push(key);

        if !cliclack::confirm("Add another environment variable?").interact()? {
            break;
        }
    }

    Ok((envs, env_keys))
}

fn collect_headers() -> anyhow::Result<HashMap<String, String>> {
    let mut headers = HashMap::new();

    if !cliclack::confirm("Would you like to add custom headers?").interact()? {
        return Ok(headers);
    }

    loop {
        let key = pick_header_name()?;

        let value: String = cliclack::input("Header value:")
            .placeholder("Bearer token123")
            .interact()?;

        headers.insert(key, value);

        if !cliclack::confirm("Add another header?").interact()? {
            break;
        }
    }

    Ok(headers)
}

fn configure_builtin_extension() -> anyhow::Result<()> {
    let extensions = vec![
        (
            "autovisualiser",
            "Auto Visualiser",
            "Data visualisation and UI generation tools",
        ),
        (
            "computercontroller",
            "Computer Controller",
            "controls for webscraping, file caching, and automations",
        ),
        (
            "developer",
            "Developer Tools",
            "Code editing and shell access",
        ),
        (
            "tutorial",
            "Tutorial",
            "Access interactive tutorials and guides",
        ),
    ];

    let mut select = cliclack::select("Which built-in extension would you like to enable?");
    for (id, name, desc) in &extensions {
        select = select.item(id, name, desc);
    }
    let extension = select.interact()?.to_string();
    let (display_name, description) = extensions
        .iter()
        .find(|(id, _, _)| id == &extension)
        .map(|(_, name, desc)| (name.to_string(), desc.to_string()))
        .unwrap_or_else(|| (extension.clone(), extension.clone()));

    let config = if PLATFORM_EXTENSIONS.contains_key(extension.as_str()) {
        ExtensionConfig::Platform {
            name: extension.clone(),
            description,
            display_name: Some(display_name),
            bundled: Some(true),
            available_tools: Vec::new(),
        }
    } else {
        let timeout = prompt_extension_timeout()?;
        ExtensionConfig::Builtin {
            name: extension.clone(),
            display_name: Some(display_name),
            timeout: Some(timeout),
            bundled: Some(true),
            description,
            available_tools: Vec::new(),
        }
    };

    set_extension(ExtensionEntry {
        enabled: true,
        config,
    });

    cliclack::outro(format!("Enabled {} extension", style(extension).green()))?;
    Ok(())
}

/// What the configured extensions already use, each with the extension's name.
#[derive(Default)]
struct ConfiguredValues {
    commands: Vec<(String, String)>,
    uris: Vec<(String, String)>,
    env_keys: Vec<(String, String)>,
}

fn configured_extension_values() -> ConfiguredValues {
    let mut values = ConfiguredValues::default();
    for entry in get_all_extensions() {
        match entry.config {
            ExtensionConfig::Stdio {
                name,
                cmd,
                args,
                env_keys,
                ..
            } => {
                let command = std::iter::once(cmd)
                    .chain(args)
                    .collect::<Vec<_>>()
                    .join(" ");
                values.commands.push((command, name.clone()));
                values
                    .env_keys
                    .extend(env_keys.into_iter().map(|key| (key, name.clone())));
            }
            ExtensionConfig::StreamableHttp {
                name,
                uri,
                env_keys,
                ..
            } => {
                values.uris.push((uri, name.clone()));
                values
                    .env_keys
                    .extend(env_keys.into_iter().map(|key| (key, name.clone())));
            }
            _ => {}
        }
    }
    values
}

fn on_path(program: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|paths| std::env::split_paths(&paths).any(|dir| dir.join(program).is_file()))
}

fn configure_stdio_extension() -> anyhow::Result<()> {
    let name = prompt_extension_name("my-extension")?;

    let (_, columns) = terminal_size();
    let screen = rows::value_screen(
        "What command should be run?",
        &settings::command_suggestions(&configured_extension_values().commands, &on_path),
        "Type another command",
        columns,
    );
    let command_str = pick_value(&screen, || {
        prompt_text("What command should be run?", "npx -y @block/gdrive")
    })?;
    let command_str = if settings::is_command_start(&command_str) {
        let completed: String = cliclack::input("Complete the command")
            .default_input(&command_str)
            .validate(|input: &String| {
                if settings::is_command_start(input) {
                    Err("Add the package or image to run")
                } else {
                    Ok(())
                }
            })
            .interact()?;
        completed.trim().to_string()
    } else {
        command_str
    };

    let timeout = prompt_extension_timeout()?;

    let mut parts = kaji::utils::split_command_args(&command_str)?;
    let cmd = if parts.is_empty() {
        String::new()
    } else {
        parts.remove(0)
    };
    let args = parts;

    let description = prompt_extension_description()?;
    let (envs, env_keys) = collect_env_vars()?;

    set_extension(ExtensionEntry {
        enabled: true,
        config: ExtensionConfig::Stdio {
            name: name.clone(),
            cmd,
            args,
            envs: Envs::new(envs),
            env_keys,
            description,
            timeout: Some(timeout),
            cwd: None,
            bundled: None,
            available_tools: Vec::new(),
        },
    });

    cliclack::outro(format!("Added {} extension", style(name).green()))?;
    Ok(())
}

fn configure_streamable_http_extension() -> anyhow::Result<()> {
    let name = prompt_extension_name("my-remote-extension")?;

    let (_, columns) = terminal_size();
    let screen = rows::value_screen(
        "What is the Streaming HTTP endpoint URI?",
        &settings::uri_suggestions(&configured_extension_values().uris),
        "Type another URI",
        columns,
    );
    let uri = pick_value(&screen, || loop {
        let value = prompt_text(
            "What is the Streaming HTTP endpoint URI?",
            "http://localhost:8000/messages",
        )?;
        if settings::is_endpoint(&value) {
            return Ok(value);
        }
        let _ = cliclack::log::error("The URI must start with http:// or https://");
    })?;

    let timeout = prompt_extension_timeout()?;
    let description = prompt_extension_description()?;
    let headers = collect_headers()?;

    // Original behavior: no env var collection for Streamable HTTP
    let envs = HashMap::new();
    let env_keys = Vec::new();

    set_extension(ExtensionEntry {
        enabled: true,
        config: ExtensionConfig::StreamableHttp {
            name: name.clone(),
            uri,
            envs: Envs::new(envs),
            env_keys,
            headers,
            description,
            timeout: Some(timeout),
            socket: None,
            bundled: None,
            available_tools: Vec::new(),
        },
    });

    cliclack::outro(format!("Added {} extension", style(name).green()))?;
    Ok(())
}

pub fn configure_extensions_dialog() -> anyhow::Result<()> {
    let extension_type = cliclack::select("What type of extension would you like to add?")
        .item(
            "built-in",
            "Built-in Extension",
            "Use an extension that comes with kaji",
        )
        .item(
            "stdio",
            "Command-line Extension",
            "Run a local command or script",
        )
        .item(
            "streamable_http",
            "Remote Extension (Streamable HTTP)",
            "Connect to a remote extension via MCP Streamable HTTP",
        )
        .interact()?;

    match extension_type {
        "built-in" => configure_builtin_extension()?,
        "stdio" => configure_stdio_extension()?,
        "streamable_http" => configure_streamable_http_extension()?,
        _ => unreachable!(),
    };

    print_config_file_saved()?;
    Ok(())
}

pub fn remove_extension_dialog() -> anyhow::Result<()> {
    for warning in kaji::config::get_warnings() {
        eprintln!("{}", style(format!("Warning: {}", warning)).yellow());
    }

    let extensions = get_all_extensions();

    // Create a list of extension names and their enabled status
    let mut extension_status: Vec<(String, bool)> = extensions
        .iter()
        .map(|entry| (entry.config.name().to_string(), entry.enabled))
        .collect();

    // Sort extensions alphabetically by name
    extension_status.sort_by(|a, b| a.0.cmp(&b.0));

    if extensions.is_empty() {
        cliclack::outro(
            "No extensions configured yet. Run configure and add some extensions first.",
        )?;
        return Ok(());
    }

    // Check if all extensions are enabled
    if extension_status.iter().all(|(_, enabled)| *enabled) {
        cliclack::outro(
            "All extensions are currently enabled. You must first disable extensions before removing them.",
        )?;
        return Ok(());
    }

    // Filter out only disabled extensions
    let disabled_extensions: Vec<_> = extensions
        .iter()
        .filter(|entry| !entry.enabled)
        .map(|entry| (entry.config.name().to_string(), entry.enabled))
        .collect();

    let selected = cliclack::multiselect("Select extensions to remove (note: you can only remove disabled extensions - use \"space\" to toggle and \"enter\" to submit)")
        .required(false)
        .items(
            &disabled_extensions
                .iter()
                .filter(|(_, enabled)| !enabled)
                .map(|(name, _)| (name, name.as_str(), MULTISELECT_VISIBILITY_HINT))
                .collect::<Vec<_>>(),
        )
        .interact()?;

    for name in selected {
        remove_extension(&name_to_key(name));
        PermissionManager::instance().remove_extension(&name_to_key(name));
        cliclack::outro(format!("Removed {} extension", style(name).green()))?;
    }

    print_config_file_saved()?;

    Ok(())
}

pub async fn configure_settings_dialog() -> anyhow::Result<()> {
    #[allow(unused_mut)]
    let mut setting_select = cliclack::select("What setting would you like to configure?").item(
        "kaji_mode",
        "kaji mode",
        "Configure kaji mode",
    );
    #[cfg(feature = "telemetry")]
    {
        setting_select = setting_select.item(
            "telemetry",
            "Telemetry",
            "Enable or disable anonymous usage data collection",
        );
    }
    let setting_type = setting_select
        .item(
            "tool_permission",
            "Tool Permission",
            "Set permission for individual tool of enabled extensions",
        )
        .item(
            "tool_output",
            "Tool Output",
            "Show more or less tool output",
        )
        .item(
            "max_turns",
            "Max Turns",
            "Set maximum number of turns without user input",
        )
        .item(
            "keyring",
            "Secret Storage",
            "Configure how secrets are stored (keyring vs file)",
        )
        .item(
            "experiment",
            "Toggle Experiment",
            "Enable or disable an experiment feature",
        )
        .item(
            "recipe",
            "kaji recipe github repo",
            "kaji will pull recipes from this repo if not found locally.",
        )
        .interact()?;

    let mut should_print_config_path = true;

    match setting_type {
        "kaji_mode" => {
            configure_kaji_mode_dialog()?;
        }
        #[cfg(feature = "telemetry")]
        "telemetry" => {
            configure_telemetry_dialog()?;
        }
        "tool_permission" => {
            configure_tool_permissions_dialog().await.and(Ok(()))?;
            // No need to print config file path since it's already handled.
            should_print_config_path = false;
        }
        "tool_output" => {
            configure_tool_output_dialog()?;
        }
        "max_turns" => {
            configure_max_turns_dialog()?;
        }
        "keyring" => {
            configure_keyring_dialog()?;
        }
        "experiment" => {
            toggle_experiments_dialog()?;
        }
        "recipe" => {
            configure_recipe_dialog()?;
        }
        _ => unreachable!(),
    };

    if should_print_config_path {
        print_config_file_saved()?;
    }

    Ok(())
}

pub fn configure_kaji_mode_dialog() -> anyhow::Result<()> {
    let config = Config::global();

    if std::env::var("KAJI_MODE").is_ok() {
        let _ =
            cliclack::log::info("KAJI_MODE is set in your environment and wins over this setting");
    }

    let (_, columns) = terminal_size();
    let current = config.get_param_from_files::<KajiMode>("KAJI_MODE").ok();
    let screen =
        settings::permission_screen(current, columns).with_back(ModeChoice::Back, usize::MAX);
    if let ModeChoice::Mode(mode) = pick(&screen)? {
        config.set_kaji_mode(mode)?;
        let _ = cliclack::log::success(format!(
            "Permission mode: {}, {}",
            settings::mode_name(mode),
            settings::mode_consequence(mode, true)
        ));
    }
    Ok(())
}

#[cfg(feature = "telemetry")]
pub fn configure_telemetry_dialog() -> anyhow::Result<()> {
    let config = Config::global();

    if std::env::var("KAJI_TELEMETRY_OFF").is_ok() {
        let _ = cliclack::log::info(
            "Notice: KAJI_TELEMETRY_OFF environment variable is set and will override the configuration here.",
        );
    }

    let current_choice = get_telemetry_choice();
    let current_status = match current_choice {
        Some(true) => "Enabled",
        Some(false) => "Disabled",
        None => "Not set",
    };

    let _ = cliclack::log::info(format!("Current telemetry status: {}", current_status));

    let enabled = cliclack::confirm("Share anonymous usage data to help improve kaji?")
        .initial_value(current_choice.unwrap_or(true))
        .interact()?;

    config.set_param(TELEMETRY_ENABLED_KEY, enabled)?;

    if enabled {
        cliclack::outro("Telemetry enabled - thank you for helping improve kaji!")?;
    } else {
        cliclack::outro("Telemetry disabled")?;
    }

    Ok(())
}

pub fn configure_tool_output_dialog() -> anyhow::Result<()> {
    let config = Config::global();

    if std::env::var("KAJI_CLI_MIN_PRIORITY").is_ok() {
        let _ = cliclack::log::info(
            "Notice: KAJI_CLI_MIN_PRIORITY environment variable is set and will override the configuration here.",
        );
    }
    let tool_log_level = cliclack::select("Which tool output would you like to show?")
        .item("high", "High Importance", "")
        .item("medium", "Medium Importance", "Ex. results of file-writes")
        .item("all", "All (default)", "Ex. shell command output")
        .interact()?;

    match tool_log_level {
        "high" => {
            config.set_param("KAJI_CLI_MIN_PRIORITY", 0.8)?;
            cliclack::outro("Showing tool output of high importance only.")?;
        }
        "medium" => {
            config.set_param("KAJI_CLI_MIN_PRIORITY", 0.2)?;
            cliclack::outro("Showing tool output of medium importance.")?;
        }
        "all" => {
            config.set_param("KAJI_CLI_MIN_PRIORITY", 0.0)?;
            cliclack::outro("Showing all tool output.")?;
        }
        _ => unreachable!(),
    };

    Ok(())
}

pub fn configure_keyring_dialog() -> anyhow::Result<()> {
    let config = Config::global();

    if std::env::var("KAJI_DISABLE_KEYRING").is_ok() {
        let _ = cliclack::log::info(
            "Notice: KAJI_DISABLE_KEYRING environment variable is set and will override the configuration here.",
        );
    }

    let currently_disabled = config.get_param::<String>("KAJI_DISABLE_KEYRING").is_ok();

    let current_status = if currently_disabled {
        "Disabled (using file-based storage)"
    } else {
        "Enabled (using system keyring)"
    };

    let _ = cliclack::log::info(format!("Current secret storage: {}", current_status));
    let secrets_path = Paths::config_dir().join("secrets.yaml");
    let _ = cliclack::log::warning(format!(
        "Note: Disabling the keyring stores secrets in a plain text file ({})",
        secrets_path.display()
    ));

    let storage_option = cliclack::select("How would you like to store secrets?")
        .item(
            "keyring",
            "System Keyring (recommended)",
            "Use secure system keyring for storing API keys and secrets",
        )
        .item(
            "file",
            "File-based Storage",
            "Store secrets in a local file (useful when keyring access is restricted)",
        )
        .interact()?;

    match storage_option {
        "keyring" => {
            // Set to empty string to enable keyring (absence or empty = enabled)
            config.set_param("KAJI_DISABLE_KEYRING", Value::String("".to_string()))?;
            cliclack::outro("Secret storage set to system keyring (secure)")?;
            let _ =
                cliclack::log::info("You may need to restart kaji for this change to take effect");
        }
        "file" => {
            // Set the disable flag to use file storage
            config.set_param("KAJI_DISABLE_KEYRING", Value::String("true".to_string()))?;
            cliclack::outro(format!(
                "Secret storage set to file ({}). Keep this file secure!",
                secrets_path.display(),
            ))?;
            let _ =
                cliclack::log::info("You may need to restart kaji for this change to take effect");
        }
        _ => unreachable!(),
    };

    Ok(())
}

/// Configure experiment features that can be used with kaji
/// Dialog for toggling which experiments are enabled/disabled
pub fn toggle_experiments_dialog() -> anyhow::Result<()> {
    let experiments = ExperimentManager::get_all()?;

    if experiments.is_empty() {
        cliclack::outro("No experiments supported yet.")?;
        return Ok(());
    }

    // Get currently enabled experiments for the selection
    let enabled_experiments: Vec<&String> = experiments
        .iter()
        .filter(|(_, enabled)| *enabled)
        .map(|(name, _)| name)
        .collect();

    // Let user toggle experiments
    let selected = cliclack::multiselect(
        "enable experiments: (use \"space\" to toggle and \"enter\" to submit)",
    )
    .required(false)
    .items(
        &experiments
            .iter()
            .map(|(name, _)| (name, name.as_str(), MULTISELECT_VISIBILITY_HINT))
            .collect::<Vec<_>>(),
    )
    .initial_values(enabled_experiments)
    .interact()?;

    // Update enabled status for each experiments
    for name in experiments.iter().map(|(name, _)| name) {
        ExperimentManager::set_enabled(name, selected.iter().any(|&s| s.as_str() == name))?;
    }

    cliclack::outro("Experiments settings updated successfully")?;
    Ok(())
}

pub async fn configure_tool_permissions_dialog() -> anyhow::Result<()> {
    let mut extensions: Vec<String> = get_enabled_extensions()
        .into_iter()
        .map(|ext| ext.name().clone())
        .collect();
    extensions.push("platform".to_string());

    extensions.sort();

    let selected_extension_name = cliclack::select("Choose an extension to configure tools")
        .items(
            &extensions
                .iter()
                .map(|ext| (ext.clone(), ext.clone(), ""))
                .collect::<Vec<_>>(),
        )
        .interact()?;

    let config = Config::global();

    let provider_name: String = config
        .get_kaji_provider()
        .expect("No provider configured. Please set model provider first");

    let model: String = config
        .get_kaji_model()
        .expect("No model configured. Please set model first");
    let model_config = kaji::model_config::model_config_from_user_config(&provider_name, &model)?;

    let agent = Agent::new();

    let session = agent
        .config
        .session_manager
        .create_session(
            std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from(".")),
            "Tool Permission Configuration".to_string(),
            SessionType::Hidden,
            agent.config.kaji_mode,
        )
        .await?;

    let extension_config = get_extension_by_name(&selected_extension_name);
    if let Some(config) = extension_config.as_ref() {
        agent
            .add_extension(config.clone(), &session.id)
            .await
            .unwrap_or_else(|_| {
                println!(
                    "{} Failed to check extension: {}",
                    style("Error").red().italic(),
                    config.name()
                );
            });
    } else {
        println!(
            "{} Configuration not found for extension: {}",
            style("Warning").yellow().italic(),
            selected_extension_name
        );
        return Ok(());
    }

    let extensions = extension_config.into_iter().collect::<Vec<_>>();
    let new_provider = create(&provider_name, extensions).await?;
    agent
        .update_provider(new_provider, model_config, &session.id)
        .await?;

    let permission_manager = PermissionManager::instance();
    let selected_tools = agent
        .list_tools(&session.id, Some(selected_extension_name.clone()))
        .await
        .into_iter()
        .map(|tool| {
            ToolInfo::new(
                &tool.name,
                tool.description
                    .as_ref()
                    .map(|d| d.as_ref())
                    .unwrap_or_default(),
                get_parameter_names(&tool),
                permission_manager.get_user_permission(&tool.name),
            )
        })
        .collect::<Vec<ToolInfo>>();

    let tool_name = cliclack::select("Choose a tool to update permission")
        .items(
            &selected_tools
                .iter()
                .map(|tool| {
                    let first_description = tool
                        .description
                        .split('.')
                        .next()
                        .unwrap_or("No description available")
                        .trim();
                    (tool.name.clone(), tool.name.clone(), first_description)
                })
                .collect::<Vec<_>>(),
        )
        .interact()?;

    // Find the selected tool
    let tool = selected_tools
        .iter()
        .find(|tool| tool.name == tool_name)
        .unwrap();

    // Display tool description and current permission level
    let current_permission = match tool.permission {
        Some(PermissionLevel::AlwaysAllow) => "Always Allow",
        Some(PermissionLevel::AskBefore) => "Ask Before",
        Some(PermissionLevel::NeverAllow) => "Never Allow",
        None => "Not Set",
    };
    let granted_calls = permission_manager
        .get_user_grants()
        .iter()
        .filter(|grant| grant.tool_name == tool.name)
        .filter_map(|grant| grant.spec.as_ref().map(|spec| spec.to_string()))
        .collect::<Vec<_>>();
    let current_permission = if granted_calls.is_empty() {
        current_permission.to_string()
    } else {
        format!("{current_permission} for {}", granted_calls.join(", "))
    };

    // Allow user to set the permission level
    let permission = cliclack::select(format!(
        "Set permission level for tool {}, current permission level: {}",
        tool.name, current_permission
    ))
    .item(
        "always_allow",
        "Always Allow",
        "Allow this tool to execute without asking",
    )
    .item(
        "ask_before",
        "Ask Before",
        "Prompt before executing this tool",
    )
    .item(
        "never_allow",
        "Never Allow",
        "Prevent this tool from executing",
    )
    .interact()?;

    let permission_label = match permission {
        "always_allow" => "Always Allow",
        "ask_before" => "Ask Before",
        "never_allow" => "Never Allow",
        _ => unreachable!(),
    };

    // Update the permission level in the configuration
    let new_permission = match permission {
        "always_allow" => PermissionLevel::AlwaysAllow,
        "ask_before" => PermissionLevel::AskBefore,
        "never_allow" => PermissionLevel::NeverAllow,
        _ => unreachable!(),
    };

    permission_manager.update_user_permission(&tool.name, new_permission);

    cliclack::outro(format!(
        "Updated permission level for tool {} to {}.",
        tool.name, permission_label
    ))?;

    cliclack::outro(format!(
        "Changes saved to {}",
        permission_manager.get_config_path().display()
    ))?;

    Ok(())
}

fn configure_recipe_dialog() -> anyhow::Result<()> {
    let key_name = KAJI_RECIPE_GITHUB_REPO_CONFIG_KEY;
    let config = Config::global();
    let current = std::env::var(key_name)
        .ok()
        .or_else(|| config.get_param(key_name).unwrap_or(None));
    let prompt = "GitHub repository kaji pulls recipes from (owner/repo)";
    let ask = || prompt_text(prompt, "my_org/kaji-recipes");

    let Some(current) = current else {
        config.set_param(key_name, ask()?)?;
        return Ok(());
    };
    let choice = pick(&Screen {
        prompt: prompt.to_string(),
        rows: vec![
            rows::Row {
                value: "keep",
                label: format!("Keep {current}"),
                hint: String::new(),
            },
            rows::Row {
                value: "none",
                label: "Stop using a recipe repository".to_string(),
                hint: String::new(),
            },
            rows::Row {
                value: "other",
                label: "Enter another repository".to_string(),
                hint: String::new(),
            },
        ],
        default: "keep",
        max_rows: None,
    })?;
    match choice {
        "none" => config.delete(key_name)?,
        "other" => config.set_param(key_name, ask()?)?,
        _ => {}
    }
    Ok(())
}

pub fn configure_max_turns_dialog() -> anyhow::Result<()> {
    let config = Config::global();

    let current_max_turns: u64 = config.get_param("KAJI_MAX_TURNS").unwrap_or(1000);
    let mut options = vec![(current_max_turns, "current setting")];
    options.extend(
        [
            (1000, "default"),
            (100, "stop sooner"),
            (25, "check in often"),
        ]
        .into_iter()
        .filter(|(value, _)| *value != current_max_turns),
    );
    let max_turns = pick_number(
        "Maximum number of agent turns without your input",
        &options,
        "Enter another number",
    )?
    .clamp(1, u64::from(u32::MAX));
    config.set_param("KAJI_MAX_TURNS", max_turns)?;

    cliclack::outro(format!(
        "Set maximum turns to {} - kaji will ask for input after {} consecutive actions",
        max_turns, max_turns
    ))?;

    Ok(())
}

/// Prompts the user to collect custom HTTP headers for a provider.
fn collect_custom_headers() -> anyhow::Result<Option<std::collections::HashMap<String, String>>> {
    let use_custom_headers = cliclack::confirm("Does this provider require custom headers?")
        .initial_value(false)
        .interact()?;

    if !use_custom_headers {
        return Ok(None);
    }

    let mut custom_headers = std::collections::HashMap::new();

    loop {
        let header_name = pick_header_name()?;

        let header_value: String = cliclack::password(format!("Value for '{}':", header_name))
            .mask('▪')
            .interact()?;

        custom_headers.insert(header_name, header_value);

        let add_more = cliclack::confirm("Add another header?")
            .initial_value(false)
            .interact()?;

        if !add_more {
            break;
        }
    }

    if custom_headers.is_empty() {
        Ok(None)
    } else {
        Ok(Some(custom_headers))
    }
}

/// Addresses offered for a new custom endpoint: local servers kaji knows the
/// default address of. Anthropic-compatible endpoints have no local default.
pub fn endpoint_url_suggestions(engine: &str) -> Vec<Suggestion> {
    match engine {
        "openai_compatible" => vec![
            Suggestion::new("http://localhost:11434/v1", "Ollama on this machine"),
            Suggestion::new("http://localhost:1234/v1", "LM Studio on this machine"),
            Suggestion::new("http://localhost:4000/v1", "LiteLLM proxy on this machine"),
        ],
        "ollama_compatible" => vec![Suggestion::new(
            detect::OLLAMA_DEFAULT_URL,
            "Ollama on this machine",
        )],
        _ => Vec::new(),
    }
}

fn is_http_url(input: &str) -> bool {
    input.starts_with("http://") || input.starts_with("https://")
}

fn prompt_endpoint_url() -> anyhow::Result<String> {
    let value: String = cliclack::input("Provider API URL:")
        .placeholder("https://api.example.com/v1")
        .validate(|input: &String| {
            if is_http_url(input.trim()) {
                Ok(())
            } else {
                Err("URL must start with either http:// or https://")
            }
        })
        .interact()?;
    Ok(value.trim().to_string())
}

fn prompt_model_list() -> anyhow::Result<Vec<String>> {
    let models_input: String = cliclack::input("Model ids (separate with commas):")
        .placeholder("model-a, model-b, model-c")
        .validate(|input: &String| {
            if input.trim().is_empty() {
                Err("Please enter at least one model id")
            } else {
                Ok(())
            }
        })
        .interact()?;
    Ok(models_input
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect())
}

const TYPE_OTHER_MODELS: &str = "__type_other_models__";

/// The models a new endpoint serves, listed from the endpoint when it answers;
/// typing ids stays possible as the last row.
/// A refused key is said at once, with the choice to type it again.
async fn choose_endpoint_models(
    engine: &str,
    api_url: &str,
    mut api_key: Option<&mut String>,
) -> anyhow::Result<Vec<String>> {
    let listed = loop {
        let spin = spinner();
        spin.start("Asking the endpoint for its models...");
        match detect::fetch_endpoint_models(engine, api_url, api_key.as_deref().map(String::as_str))
            .await
        {
            detect::EndpointModels::Listed(listed) => {
                spin.stop(format!("The endpoint serves {} models", listed.len()));
                break listed;
            }
            detect::EndpointModels::Unlisted => {
                spin.stop("The endpoint did not list its models");
                return prompt_model_list();
            }
            detect::EndpointModels::Rejected(status) => {
                spin.error(format!(
                    "The endpoint refused the key (HTTP {status}): calls with it will fail too"
                ));
                let Some(key) = api_key.as_deref_mut() else {
                    return prompt_model_list();
                };
                let reenter = cliclack::select("What now?")
                    .item(true, "Re-enter the key", "")
                    .item(false, "Continue without the list", "type the model ids")
                    .interact()?;
                if !reenter {
                    return prompt_model_list();
                }
                *key = cliclack::password("API key:").mask('▪').interact()?;
            }
        }
    };

    let mut items: Vec<(String, String, &str)> = listed
        .iter()
        .map(|model| (model.clone(), model.clone(), ""))
        .collect();
    items.push((
        TYPE_OTHER_MODELS.to_string(),
        "Type other model ids".to_string(),
        "",
    ));
    let (terminal_rows, _) = terminal_size();
    let visible = rows::visible_rows(terminal_rows);
    let mut prompt =
        "Which models should kaji offer? (Space to tick, Enter to confirm)".to_string();
    if items.len() > visible {
        prompt = format!("{prompt} {}", rows::scroll_note(visible, items.len()));
    }
    let chosen: Vec<String> = cliclack::multiselect(prompt)
        .items(&items)
        .initial_values(vec![listed[0].clone()])
        .max_rows(visible)
        .required(true)
        .interact()?;

    let mut models: Vec<String> = chosen
        .iter()
        .filter(|model| model.as_str() != TYPE_OTHER_MODELS)
        .cloned()
        .collect();
    if chosen.iter().any(|model| model == TYPE_OTHER_MODELS) {
        models.extend(prompt_model_list()?);
    }
    Ok(models)
}

/// Creates a custom provider from the user's answers and returns its id.
async fn add_custom_provider() -> anyhow::Result<String> {
    let provider_type = cliclack::select("What type of API is this?")
        .item(
            "openai_compatible",
            "OpenAI Compatible",
            "Uses OpenAI API format",
        )
        .item(
            "anthropic_compatible",
            "Anthropic Compatible",
            "Uses Anthropic API format",
        )
        .item(
            "ollama_compatible",
            "Ollama Compatible",
            "Uses Ollama API format",
        )
        .interact()?;

    let display_name: String = cliclack::input("What should we call this provider?")
        .placeholder("Your Provider Name")
        .validate(|input: &String| {
            if input.is_empty() {
                Err("Please enter a name")
            } else {
                Ok(())
            }
        })
        .interact()?;

    let (_, columns) = terminal_size();
    let url_screen = rows::value_screen(
        "Provider API URL",
        &endpoint_url_suggestions(provider_type),
        "Enter the API URL",
        columns,
    );
    let api_url = pick_value(&url_screen, prompt_endpoint_url)?;

    let requires_auth = cliclack::confirm("Does this provider require authentication?")
        .initial_value(true)
        .interact()?;

    let mut api_key: String = if requires_auth {
        cliclack::password("API key:").mask('▪').interact()?
    } else {
        String::new()
    };

    let models = choose_endpoint_models(
        provider_type,
        &api_url,
        requires_auth.then_some(&mut api_key),
    )
    .await?;

    let supports_streaming = cliclack::confirm("Does this provider support streaming responses?")
        .initial_value(true)
        .interact()?;

    let base_path_input: String = cliclack::input("API base path (optional, press Enter to skip):")
        .placeholder("e.g., v1/chat/completions or project_id/v1")
        .required(false)
        .interact()?;

    let base_path = if base_path_input.trim().is_empty() {
        None
    } else {
        Some(base_path_input)
    };

    let headers = collect_custom_headers()?;

    let provider_config = create_custom_provider(CreateCustomProviderParams {
        engine: provider_type.to_string(),
        display_name,
        api_url,
        api_key: requires_auth.then_some(api_key),
        models,
        supports_streaming: Some(supports_streaming),
        headers,
        requires_auth,
        catalog_provider_id: None,
        base_path,
        preserves_thinking: None,
    })?;
    Ok(provider_config.name)
}

async fn add_provider() -> anyhow::Result<()> {
    let provider_name = add_custom_provider().await?;
    kaji::providers::refresh_custom_providers().await?;
    let custom_providers = kaji::config::declarative_providers::load_custom_providers(
        &kaji::config::declarative_providers::custom_providers_dir(),
    )?;
    let Some(provider_config) = custom_providers
        .into_iter()
        .find(|provider| provider.name == provider_name)
    else {
        return Ok(());
    };

    if !provider_config.models.is_empty() {
        let config = Config::global();
        let model_items: Vec<_> = provider_config
            .models
            .iter()
            .map(|m| (m.name.as_str(), m.name.as_str(), ""))
            .collect();
        if let Ok(model) = cliclack::select("Which model should be the default?")
            .items(&model_items)
            .interact()
        {
            config.set_kaji_provider(&provider_config.name)?;
            config.set_kaji_model(model)?;
        }
    }

    cliclack::outro(format!(
        "Custom provider added: {}",
        provider_config.display_name
    ))?;
    Ok(())
}

async fn remove_provider() -> anyhow::Result<()> {
    let custom_providers_dir = kaji::config::declarative_providers::custom_providers_dir();
    let custom_providers = if custom_providers_dir.exists() {
        kaji::config::declarative_providers::load_custom_providers(&custom_providers_dir)?
    } else {
        Vec::new()
    };

    if custom_providers.is_empty() {
        cliclack::outro("No custom providers added just yet.")?;
        return Ok(());
    }

    let provider_items: Vec<_> = custom_providers
        .iter()
        .map(|p| (p.name.as_str(), p.display_name.as_str(), "Custom provider"))
        .collect();

    let selected_id = cliclack::select("Which custom provider would you like to remove?")
        .items(&provider_items)
        .interact()?;

    // Clean up provider-specific cache files (e.g., OAuth tokens) before removing config
    if let Err(e) = kaji::providers::cleanup_provider(selected_id).await {
        tracing::warn!("Failed to clean up provider cache: {}", e);
    }

    remove_custom_provider(selected_id)?;
    cliclack::outro(format!("Removed custom provider: {}", selected_id))?;
    Ok(())
}

pub async fn configure_custom_provider_dialog() -> anyhow::Result<()> {
    let action = cliclack::select("What would you like to do?")
        .item(
            "add",
            "Add A Custom Provider",
            "Add a new OpenAI/Anthropic/Ollama compatible Provider",
        )
        .item(
            "remove",
            "Remove Custom Provider",
            "Remove an existing custom provider",
        )
        .interact()?;

    match action {
        "add" => add_provider().await,
        "remove" => remove_provider().await,
        _ => unreachable!(),
    }?;

    print_config_file_saved()?;

    Ok(())
}

fn print_config_file_saved() -> anyhow::Result<()> {
    let config = Config::global();
    cliclack::outro(format!(
        "Configuration saved successfully to {}",
        config.path()
    ))?;
    Ok(())
}

#[cfg(test)]
mod access_tests {
    use super::*;

    #[test]
    fn leaving_the_hub_without_a_change_does_not_claim_a_save() {
        assert_eq!(hub_outro(false), "Nothing changed.");
        assert!(hub_outro(true).starts_with("Settings saved"));
    }

    #[test]
    fn a_provider_without_a_key_is_not_said_to_accept_one() {
        let ollama = kaji::providers::base::ConfigKey::new("OLLAMA_HOST", true, false, None, true);
        assert_eq!(
            access_checked("Ollama", &[ollama]),
            "Ollama answered and lists its models"
        );
        let key = kaji::providers::base::ConfigKey::new("OPENAI_API_KEY", true, true, None, true);
        assert_eq!(access_checked("OpenAI", &[key]), "OpenAI accepted your key");
    }
}
