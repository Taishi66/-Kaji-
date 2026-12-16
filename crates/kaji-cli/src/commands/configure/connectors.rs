//! The connectors section of the settings: where each instance's address and
//! token live, the screens that list them, and a read-only check of each one.
//!
//! Addresses go to the `connectors` section of the config file only (the
//! connector never reads them from the environment); tokens go to the secret
//! store under the names the connector reads.

use std::collections::HashSet;

use anyhow::bail;
use kaji::config::connectors::{
    CONNECTORS_CONFIG_KEY, GITLAB_TOKEN_KEY, OKD_TOKEN_KEY, REDMINE_API_KEY_KEY,
    SONARQUBE_TOKEN_KEY,
};
use kaji::config::Config;
use serde_json::{Map, Value};

use super::recovery::SecretTransaction;
use super::rows::{label_width, layout, row, screen, Row, Screen};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ConnectorKind {
    GitLab,
    Redmine,
    SonarQube,
    Okd,
}

impl ConnectorKind {
    pub const ALL: [ConnectorKind; 4] = [
        ConnectorKind::GitLab,
        ConnectorKind::Redmine,
        ConnectorKind::SonarQube,
        ConnectorKind::Okd,
    ];

    pub fn label(self) -> &'static str {
        match self {
            ConnectorKind::GitLab => "GitLab",
            ConnectorKind::Redmine => "Redmine",
            ConnectorKind::SonarQube => "SonarQube",
            ConnectorKind::Okd => "OKD",
        }
    }

    /// The key under `connectors` in the config file.
    pub fn config_name(self) -> &'static str {
        match self {
            ConnectorKind::GitLab => "gitlab",
            ConnectorKind::Redmine => "redmine",
            ConnectorKind::SonarQube => "sonarqube",
            ConnectorKind::Okd => "okd",
        }
    }

    /// The secret the connector reads its token from.
    pub fn secret_key(self) -> &'static str {
        match self {
            ConnectorKind::GitLab => GITLAB_TOKEN_KEY,
            ConnectorKind::Redmine => REDMINE_API_KEY_KEY,
            ConnectorKind::SonarQube => SONARQUBE_TOKEN_KEY,
            ConnectorKind::Okd => OKD_TOKEN_KEY,
        }
    }

    /// The variable the vendor's own tools use, offered as an import.
    pub fn shell_variable(self) -> Option<&'static str> {
        match self {
            ConnectorKind::GitLab => Some("GITLAB_TOKEN"),
            ConnectorKind::Redmine => Some("REDMINE_API_KEY"),
            ConnectorKind::SonarQube => Some("SONARQUBE_TOKEN"),
            ConnectorKind::Okd => None,
        }
    }

    pub fn token_name(self) -> &'static str {
        match self {
            ConnectorKind::GitLab => "personal access token",
            ConnectorKind::Redmine => "API key",
            ConnectorKind::SonarQube => "user token",
            ConnectorKind::Okd => "token",
        }
    }

    pub fn address_example(self) -> &'static str {
        match self {
            ConnectorKind::GitLab => "https://gitlab.example.com",
            ConnectorKind::Redmine => "https://redmine.example.com",
            ConnectorKind::SonarQube => "https://sonarqube.example.com",
            ConnectorKind::Okd => "https://api.okd.example.com:6443",
        }
    }

    /// Where the user creates the token, in one line.
    pub fn token_steps(self) -> &'static str {
        match self {
            ConnectorKind::GitLab => {
                "GitLab: avatar > Edit profile > Access tokens, scope read_api (add api for writes)"
            }
            ConnectorKind::Redmine => "Redmine: My account > API access key > Show",
            ConnectorKind::SonarQube => "SonarQube: My Account > Security > Generate a user token",
            ConnectorKind::Okd => "OKD: user menu > Copy login command > Display token",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenStatus {
    NotSet,
    Saved,
    /// The secret's own name is set in the environment: it wins over the store.
    Environment,
}

/// "a token", "an API key".
pub fn with_article(noun: &str) -> String {
    let word = noun.split_whitespace().next().unwrap_or_default();
    let mut letters = word.chars().map(|c| c.to_ascii_lowercase());
    let is_vowel = |c: Option<char>| matches!(c, Some('a' | 'e' | 'i' | 'o' | 'u'));
    let sounds_like_a_vowel = match letters.next() {
        Some('a' | 'e' | 'i' | 'o') => true,
        // "user", "unique" and "URL" start with the sound of "you"
        Some('u') => {
            let acronym = word.len() > 1 && word.chars().all(|c| c.is_ascii_uppercase());
            let you_sound = !is_vowel(letters.next()) && is_vowel(letters.next());
            !acronym && !you_sound
        }
        _ => false,
    };
    let article = if sounds_like_a_vowel { "an" } else { "a" };
    format!("{article} {noun}")
}

impl TokenStatus {
    pub fn describe(self) -> &'static str {
        match self {
            TokenStatus::NotSet => "token not set",
            TokenStatus::Saved => "token set",
            TokenStatus::Environment => "token set (environment)",
        }
    }

    pub fn is_set(self) -> bool {
        self != TokenStatus::NotSet
    }
}

/// One instance as written under `connectors.<name>`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InstanceConfig {
    pub url: Option<String>,
    pub ca_cert_path: Option<String>,
    /// OKD only: the namespaces kaji may read; empty means no allow-list.
    pub namespaces: Vec<String>,
}

impl InstanceConfig {
    pub fn is_configured(&self) -> bool {
        self.url
            .as_deref()
            .is_some_and(|url| !url.trim().is_empty())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectorStatus {
    pub kind: ConnectorKind,
    pub instance: InstanceConfig,
    pub token: TokenStatus,
}

/// What to write for one connector. A new token is held here only until it
/// is saved, and never shown.
#[derive(Clone, PartialEq, Eq)]
pub struct ConnectorDraft {
    pub kind: ConnectorKind,
    pub instance: InstanceConfig,
    pub token: Option<String>,
    /// The one-line result of the last connection check.
    pub check: Option<String>,
}

impl std::fmt::Debug for ConnectorDraft {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnectorDraft")
            .field("kind", &self.kind)
            .field("instance", &self.instance)
            .field("token", &self.token.as_ref().map(|_| "new"))
            .field("check", &self.check)
            .finish()
    }
}

/// The `connectors` section as the config files hold it, team file included.
pub fn read_section(config: &Config) -> Map<String, Value> {
    match config.get_param_from_files::<Value>(CONNECTORS_CONFIG_KEY) {
        Ok(Value::Object(section)) => section,
        _ => Map::new(),
    }
}

/// The `connectors` section of the user's own file: what kaji writes back,
/// so values from the team file are not copied into it.
pub fn user_section(config: &Config) -> Map<String, Value> {
    match config.get_user_param::<Value>(CONNECTORS_CONFIG_KEY) {
        Ok(Value::Object(section)) => section,
        _ => Map::new(),
    }
}

/// The fields `kaji configure set connectors.<name>.<field>` accepts.
pub const CONNECTOR_FIELDS: [&str; 3] = ["url", "ca_cert_path", "namespaces"];

impl ConnectorKind {
    pub fn from_config_name(name: &str) -> Option<ConnectorKind> {
        ConnectorKind::ALL
            .into_iter()
            .find(|kind| kind.config_name() == name)
    }
}

/// `section` with one field of one connector set (`Some`) or removed
/// (`None`), checked with the same rules as the settings hub.
pub fn section_with_field(
    mut section: Map<String, Value>,
    kind: ConnectorKind,
    field: &str,
    value: Option<&str>,
) -> anyhow::Result<Map<String, Value>> {
    let mut entry = match section.remove(kind.config_name()) {
        Some(Value::Object(entry)) => entry,
        _ => Map::new(),
    };
    let value = match (field, value) {
        (_, None) => None,
        ("url", Some(address)) => Some(Value::String(validate_address(kind, address)?)),
        ("ca_cert_path", Some(path)) => {
            if !std::path::Path::new(path).is_file() {
                bail!("{path} is not a readable file");
            }
            Some(Value::String(path.to_string()))
        }
        ("namespaces", Some(_)) if kind != ConnectorKind::Okd => {
            bail!("only the OKD connector has namespaces")
        }
        ("namespaces", Some(list)) => Some(Value::Array(
            list.split(',')
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(|name| Value::String(name.to_string()))
                .collect(),
        )),
        (other, _) => bail!(
            "unknown connector field `{other}`; use one of {}",
            CONNECTOR_FIELDS.join(", ")
        ),
    };
    match value {
        Some(value) => {
            entry.insert(field.to_string(), value);
        }
        None => {
            entry.remove(field);
        }
    }
    if !entry.is_empty() {
        section.insert(kind.config_name().to_string(), Value::Object(entry));
    }
    validate_section(&section)?;
    Ok(section)
}

pub fn instance(section: &Map<String, Value>, kind: ConnectorKind) -> InstanceConfig {
    let Some(Value::Object(entry)) = section.get(kind.config_name()) else {
        return InstanceConfig::default();
    };
    let text = |key: &str| {
        entry
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    InstanceConfig {
        url: text("url"),
        ca_cert_path: text("ca_cert_path"),
        namespaces: entry
            .get("namespaces")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default(),
    }
}

pub fn token_status(
    kind: ConnectorKind,
    env: &dyn Fn(&str) -> Option<String>,
    stored: &HashSet<String>,
) -> TokenStatus {
    if env(kind.secret_key()).is_some_and(|value| !value.trim().is_empty()) {
        TokenStatus::Environment
    } else if stored.contains(kind.secret_key()) {
        TokenStatus::Saved
    } else {
        TokenStatus::NotSet
    }
}

pub fn statuses(
    section: &Map<String, Value>,
    env: &dyn Fn(&str) -> Option<String>,
    stored: &HashSet<String>,
) -> Vec<ConnectorStatus> {
    ConnectorKind::ALL
        .into_iter()
        .map(|kind| ConnectorStatus {
            kind,
            instance: instance(section, kind),
            token: token_status(kind, env, stored),
        })
        .collect()
}

/// The current state of every connector on this machine.
pub fn current_statuses(config: &Config) -> Vec<ConnectorStatus> {
    let stored: HashSet<String> = config
        .all_secrets()
        .map(|secrets| secrets.into_keys().collect())
        .unwrap_or_default();
    statuses(
        &read_section(config),
        &|name| std::env::var(name).ok(),
        &stored,
    )
}

/// `section` with `draft`'s instance written in; other keys are left alone.
pub fn section_with(
    mut section: Map<String, Value>,
    draft: &ConnectorDraft,
) -> anyhow::Result<Map<String, Value>> {
    let mut entry = match section.remove(draft.kind.config_name()) {
        Some(Value::Object(entry)) => entry,
        _ => Map::new(),
    };
    let mut put = |key: &str, value: Option<Value>| match value {
        Some(value) => {
            entry.insert(key.to_string(), value);
        }
        None => {
            entry.remove(key);
        }
    };
    put("url", draft.instance.url.clone().map(Value::String));
    put(
        "ca_cert_path",
        draft.instance.ca_cert_path.clone().map(Value::String),
    );
    if draft.kind == ConnectorKind::Okd {
        put(
            "namespaces",
            (!draft.instance.namespaces.is_empty()).then(|| {
                Value::Array(
                    draft
                        .instance
                        .namespaces
                        .iter()
                        .cloned()
                        .map(Value::String)
                        .collect(),
                )
            }),
        );
    }
    section.insert(draft.kind.config_name().to_string(), Value::Object(entry));
    validate_section(&section)?;
    Ok(section)
}

pub fn section_without(mut section: Map<String, Value>, kind: ConnectorKind) -> Map<String, Value> {
    section.remove(kind.config_name());
    section
}

/// An unknown key under `connectors` turns the whole extension off: refuse
/// to write one.
#[cfg(feature = "connectors")]
fn validate_section(section: &Map<String, Value>) -> anyhow::Result<()> {
    use kaji::agents::platform_extensions::connectors::ConnectorsSettings;
    if let Err(error) = serde_json::from_value::<ConnectorsSettings>(Value::Object(section.clone()))
    {
        bail!("the `connectors` section would not be readable ({error}); fix it in config.yaml");
    }
    Ok(())
}

#[cfg(not(feature = "connectors"))]
fn validate_section(_section: &Map<String, Value>) -> anyhow::Result<()> {
    Ok(())
}

/// `connectors.<name>.url`: https, or http on a loopback host only.
#[cfg(feature = "connectors")]
pub fn validate_address(kind: ConnectorKind, address: &str) -> anyhow::Result<String> {
    use kaji::agents::platform_extensions::connectors::http::parse_base_url;
    Ok(parse_base_url(kind.config_name(), address)?
        .as_str()
        .trim_end_matches('/')
        .to_string())
}

#[cfg(not(feature = "connectors"))]
pub fn validate_address(_kind: ConnectorKind, _address: &str) -> anyhow::Result<String> {
    bail!("this build of kaji has no connectors")
}

/// Writes the instance to the user's config file, unless it is what the
/// files already say (a team connector gets only its token), and the new
/// token, if any, to the secret store.
pub fn save(txn: &mut SecretTransaction<'_>, draft: &ConnectorDraft) -> anyhow::Result<()> {
    let config = txn.config();
    if instance(&read_section(config), draft.kind) != draft.instance {
        let section = section_with(user_section(config), draft)?;
        config.set_param(CONNECTORS_CONFIG_KEY, Value::Object(section))?;
    }
    if let Some(token) = draft.token.as_deref() {
        txn.store(draft.kind.secret_key(), token)?;
    }
    Ok(())
}

pub fn remove(config: &Config, kind: ConnectorKind) -> anyhow::Result<()> {
    if let Some(team) = config.team() {
        if team
            .source_of(&[CONNECTORS_CONFIG_KEY, kind.config_name()])
            .is_some()
        {
            bail!(
                "{} is set by the team file {}; it can be changed, not removed",
                kind.label(),
                team.path.display()
            );
        }
    }
    let section = section_without(user_section(config), kind);
    if section.is_empty() {
        config.delete(CONNECTORS_CONFIG_KEY)?;
    } else {
        config.set_param(CONNECTORS_CONFIG_KEY, Value::Object(section))?;
    }
    match config.delete_secret(kind.secret_key()) {
        Ok(()) | Err(kaji::config::ConfigError::FallbackToFileStorage) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn host_of(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    rest.split('/').next().unwrap_or(rest)
}

/// One connector's state in a few words: address host and token status.
pub fn describe(instance: &InstanceConfig, token: TokenStatus, check: Option<&str>) -> String {
    match instance.url.as_deref() {
        Some(url) if instance.is_configured() => {
            let mut text = format!("{} · {}", host_of(url), token.describe());
            if let Some(check) = check {
                text = format!("{text} · {check}");
            }
            text
        }
        _ => "not set".to_string(),
    }
}

/// A connector's state, with an edit not saved yet taking precedence.
pub fn state(status: &ConnectorStatus, draft: Option<&ConnectorDraft>) -> String {
    match draft {
        Some(draft) => {
            let token = if draft.token.is_some() {
                TokenStatus::Saved
            } else {
                status.token
            };
            describe(&draft.instance, token, draft.check.as_deref())
        }
        None => describe(&status.instance, status.token, None),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConnectorChoice {
    Edit(ConnectorKind),
    Back,
}

/// The connectors list: one row per connector with its address and token status.
pub fn connectors_screen(
    statuses: &[ConnectorStatus],
    columns: usize,
    locked: &[ConnectorKind],
) -> Screen<ConnectorChoice> {
    let total = label_width(columns);
    let rows: Vec<Row<ConnectorChoice>> = statuses
        .iter()
        .map(|status| {
            let mut text = state(status, None);
            if locked.contains(&status.kind) {
                text.push_str(" · locked");
            }
            row(
                ConnectorChoice::Edit(status.kind),
                layout(&[(status.kind.label(), 10), (text.as_str(), 0)], total),
            )
        })
        .collect();
    let default = rows.first().map_or(ConnectorChoice::Back, |row| row.value);
    screen(
        "Connectors: servers kaji can read for you",
        rows,
        default,
        usize::MAX,
    )
    .with_back(ConnectorChoice::Back, usize::MAX)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConnectorAction {
    Check,
    Edit,
    Remove,
    Back,
}

/// What can be done with a connector that already has an address.
pub fn connector_actions_screen(status: &ConnectorStatus) -> Screen<ConnectorAction> {
    let kind = status.kind;
    let edit = if kind == ConnectorKind::Okd {
        "Change the address, token or namespaces"
    } else {
        "Change the address or token"
    };
    let rows = vec![
        row(ConnectorAction::Check, "Check the connection (read-only)"),
        row(ConnectorAction::Edit, edit),
        row(
            ConnectorAction::Remove,
            format!("Remove the {} connector", kind.label()),
        ),
    ];
    let default = if status.token.is_set() {
        ConnectorAction::Check
    } else {
        ConnectorAction::Edit
    };
    let prompt = format!(
        "{}: {}",
        kind.label(),
        describe(&status.instance, status.token, None)
    );
    screen(prompt, rows, default, usize::MAX).with_back(ConnectorAction::Back, usize::MAX)
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TokenChoice {
    /// Copy the value of this environment variable, without showing it.
    Import(String),
    Keep,
    Paste,
    /// Leave an optional token for later.
    Skip,
    Back,
}

/// How to provide the token: the vendor's variable when it is set, the saved
/// token, or pasting a new one.
pub fn token_screen(
    kind: ConnectorKind,
    current: TokenStatus,
    env: &dyn Fn(&str) -> Option<String>,
    skippable: bool,
) -> Screen<TokenChoice> {
    let mut rows = Vec::new();
    if let Some(variable) = kind
        .shell_variable()
        .filter(|variable| env(variable).is_some_and(|value| !value.trim().is_empty()))
    {
        rows.push(row(
            TokenChoice::Import(variable.to_string()),
            format!("Use the value of {variable} from your environment"),
        ));
    }
    if current.is_set() {
        let source = if current == TokenStatus::Environment {
            format!(" (from {})", kind.secret_key())
        } else {
            String::new()
        };
        rows.push(row(
            TokenChoice::Keep,
            format!("Keep the current {}{source}", kind.token_name()),
        ));
    }
    rows.push(row(
        TokenChoice::Paste,
        format!("Paste {}", with_article(kind.token_name())),
    ));
    if skippable {
        rows.push(row(TokenChoice::Skip, "Skip for now"));
    }
    let default = rows[0].value.clone();
    screen(
        format!("{} {}", kind.label(), kind.token_name()),
        rows,
        default,
        usize::MAX,
    )
    .with_back(TokenChoice::Back, usize::MAX)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckOutcome {
    /// Who the server says the token belongs to.
    SignedIn(String),
    Failed(String),
}

impl CheckOutcome {
    pub fn line(&self, kind: ConnectorKind) -> String {
        match self {
            CheckOutcome::SignedIn(who) => format!("✓ {} answered: {who}", kind.label()),
            CheckOutcome::Failed(reason) => format!("✗ {}: {reason}", kind.label()),
        }
    }

    pub fn short(&self) -> &'static str {
        match self {
            CheckOutcome::SignedIn(_) => "checked",
            CheckOutcome::Failed(_) => "check failed",
        }
    }

    pub fn passed(&self) -> bool {
        matches!(self, CheckOutcome::SignedIn(_))
    }
}

/// Reads who the token belongs to, with the connector's own HTTP client: one
/// `GET`, never a write. The token never appears in the result.
#[cfg(feature = "connectors")]
pub async fn check(
    kind: ConnectorKind,
    instance: &InstanceConfig,
    token: &str,
    default_ca: Option<std::path::PathBuf>,
) -> CheckOutcome {
    use kaji::agents::platform_extensions::connectors::http::{
        parse_base_url, ConnectorHttp, ReadOnly,
    };
    use kaji::agents::platform_extensions::connectors::{gitlab, okd, redmine, sonar};

    const CHECK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

    let http = match parse_base_url(kind.config_name(), instance.url.as_deref().unwrap_or("")) {
        Ok(base) => {
            let ca = instance
                .ca_cert_path
                .clone()
                .map(std::path::PathBuf::from)
                .or(default_ca);
            ConnectorHttp::new(kind.label(), kind.secret_key(), base, ca)
        }
        Err(error) => return CheckOutcome::Failed(redact(&format!("{error:#}"), token)),
    };
    if let Err(error) = http.ready().await {
        return CheckOutcome::Failed(redact(&format!("{error:#}"), token));
    }
    let attempt = async {
        let reader = ReadOnly::new(&http);
        let token = token.to_string();
        let (segments, auth) = match kind {
            ConnectorKind::GitLab => (&["api", "v4", "user"][..], gitlab::auth(token)),
            ConnectorKind::Redmine => (&["users", "current.json"][..], redmine::auth(token)),
            ConnectorKind::SonarQube => (
                &["api", "authentication", "validate"][..],
                sonar::auth(token),
            ),
            ConnectorKind::Okd => (
                &["apis", "user.openshift.io", "v1", "users", "~"][..],
                okd::auth(token),
            ),
        };
        let reply = reader.get(reader.url(segments, &[])?, &auth).await?;
        let body = reply.json(kind.label())?;
        let signed_in = |pointer: &str| {
            body.pointer(pointer)
                .and_then(Value::as_str)
                .map(|name| format!("signed in as {name}"))
        };
        let who = match kind {
            ConnectorKind::GitLab => signed_in("/username"),
            ConnectorKind::Redmine => signed_in("/user/login"),
            ConnectorKind::SonarQube => match body.pointer("/valid").and_then(Value::as_bool) {
                Some(true) => Some("token accepted".to_string()),
                _ => bail!("the token was not accepted"),
            },
            ConnectorKind::Okd => signed_in("/metadata/name"),
        };
        anyhow::Ok(who.unwrap_or_else(|| "answered".to_string()))
    };
    match tokio::time::timeout(CHECK_TIMEOUT, attempt).await {
        Ok(Ok(who)) => CheckOutcome::SignedIn(who),
        Ok(Err(error)) => CheckOutcome::Failed(redact(&format!("{error:#}"), token)),
        Err(_) => CheckOutcome::Failed(format!("no answer within {} s", CHECK_TIMEOUT.as_secs())),
    }
}

#[cfg(feature = "connectors")]
fn redact(text: &str, token: &str) -> String {
    if token.trim().is_empty() {
        text.to_string()
    } else {
        text.replace(token, "[redacted]")
    }
}
