//! Pure builders for the configure screens: they take the provider inventory
//! and what detection found, and return the ordered rows with their labels.
//! Nothing here touches the terminal, the network or the config, so every
//! screen can be checked by tests at any terminal width.

use std::collections::{BTreeMap, HashSet};

use kaji::providers::base::{ConfigKey, ProviderMetadata, ProviderType};
use kaji::providers::catalog::ProviderSetupMethod;

pub const DEFAULT_COLUMNS: usize = 80;
pub const WIDE_LAYOUT_MIN_COLUMNS: usize = 72;
/// The bar, the two spaces and the radio symbol cliclack prints before a label.
const ROW_PREFIX_WIDTH: usize = 5;
const MIN_LABEL_WIDTH: usize = 30;
/// A list longer than this is split into "Show all" groups instead of shown flat.
pub const SHORT_LIST_MAX: usize = 10;
const MAX_RECOMMENDED_MODELS: usize = 5;

/// Providers offered on the first screen even when nothing is detected, in this order.
pub const RECOMMENDED_PROVIDERS: [&str; 7] = [
    "ollama",
    "anthropic",
    "openai",
    "github_copilot",
    "azure_openai",
    "litellm",
    "openrouter",
];

const LOCAL_PROVIDERS: &[&str] = &[
    "ollama",
    "lmstudio",
    "llama_swap",
    "omlx",
    "atomic_chat",
    "local",
];
const COMPANY_PROVIDERS: &[&str] = &[
    "azure_openai",
    "azure_foundry",
    "aws_bedrock",
    "sagemaker_tgi",
    "gcp_vertex_ai",
    "databricks",
    "databricks_v2",
    "snowflake",
    "litellm",
    "tanzu_ai",
];
const ROUTER_PROVIDERS: &[&str] = &[
    "openrouter",
    "tetrate",
    "vercel_ai_gateway",
    "orcarouter",
    "routstr",
    "nano-gpt",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row<V> {
    pub value: V,
    pub label: String,
    pub hint: String,
}

impl<V> Row<V> {
    fn new(value: V, label: String) -> Row<V> {
        Row {
            value,
            label,
            hint: String::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Screen<V> {
    pub prompt: String,
    pub rows: Vec<Row<V>>,
    pub default: V,
    /// Set when the rows do not all fit: the list scrolls and the prompt says so.
    pub max_rows: Option<usize>,
}

impl<V: Clone + PartialEq> Screen<V> {
    fn new(
        prompt: impl Into<String>,
        mut rows: Vec<Row<V>>,
        default: V,
        visible: usize,
    ) -> Screen<V> {
        let mut prompt = prompt.into();
        let max_rows = (rows.len() > visible).then_some(visible);
        if max_rows.is_some() {
            prompt = format!("{prompt} {}", scroll_note(visible, rows.len()));
            // cliclack opens a scrolled list on its first page: keep the default there.
            if let Some(index) = rows
                .iter()
                .position(|row| row.value == default)
                .filter(|index| *index >= visible)
            {
                let row = rows.remove(index);
                rows.insert(0, row);
            }
        }
        Screen {
            prompt,
            rows,
            default,
            max_rows,
        }
    }

    pub fn default_index(&self) -> usize {
        self.rows
            .iter()
            .position(|row| row.value == self.default)
            .unwrap_or(0)
    }

    pub fn values(&self) -> Vec<V> {
        self.rows.iter().map(|row| row.value.clone()).collect()
    }

    pub fn labels(&self) -> Vec<&str> {
        self.rows.iter().map(|row| row.label.as_str()).collect()
    }

    /// Adds a last "← Back" row; the scroll note is recomputed for the new size.
    pub fn with_back(self, back: V, visible: usize) -> Screen<V> {
        let prompt = match self.max_rows {
            Some(shown) => {
                let note = format!(" {}", scroll_note(shown, self.rows.len()));
                self.prompt
                    .strip_suffix(note.as_str())
                    .unwrap_or(&self.prompt)
                    .to_string()
            }
            None => self.prompt,
        };
        let mut rows = self.rows;
        rows.push(Row::new(back, BACK_LABEL.to_string()));
        Screen::new(prompt, rows, self.default, visible)
    }

    /// Puts `heading` (a step indicator) before the question.
    pub fn titled(mut self, heading: &str) -> Screen<V> {
        if !heading.is_empty() {
            self.prompt = format!("{heading} · {}", self.prompt);
        }
        self
    }
}

pub const BACK_LABEL: &str = "← Back";

/// Builds a screen from rows whose labels are already laid out.
pub fn screen<V: Clone + PartialEq>(
    prompt: impl Into<String>,
    rows: Vec<Row<V>>,
    default: V,
    visible: usize,
) -> Screen<V> {
    Screen::new(prompt, rows, default, visible)
}

pub fn row<V>(value: V, label: impl Into<String>) -> Row<V> {
    Row::new(value, label.into())
}

pub fn scroll_note(visible: usize, total: usize) -> String {
    format!("({visible} of {total} shown, scroll with ↓)")
}

/// Number of list rows that fit on a terminal with `terminal_rows` lines,
/// leaving room for the prompt, the earlier steps and the footer.
pub fn visible_rows(terminal_rows: usize) -> usize {
    terminal_rows.saturating_sub(8).clamp(5, 20)
}

pub fn label_width(columns: usize) -> usize {
    columns
        .saturating_sub(ROW_PREFIX_WIDTH + 1)
        .max(MIN_LABEL_WIDTH)
}

/// Renders a screen the way cliclack lays it out, for tests and documentation.
pub fn render_plain<V: Clone + PartialEq>(screen: &Screen<V>) -> String {
    let default = screen.default_index();
    let mut out = format!("◆  {}\n", screen.prompt);
    let shown = screen.max_rows.unwrap_or(screen.rows.len());
    for (index, row) in screen.rows.iter().take(shown).enumerate() {
        let radio = if index == default { '●' } else { '○' };
        out.push_str(&format!("│  {radio} {}\n", row.label));
    }
    out.push('└');
    out
}

fn width(text: &str) -> usize {
    text.chars().count()
}

fn fit(text: &str, cell: usize) -> String {
    if width(text) <= cell {
        return text.to_string();
    }
    let kept: String = text.chars().take(cell.saturating_sub(1)).collect();
    format!("{kept}…")
}

/// Lays cells out in fixed columns; the last cell takes what is left of `total`.
pub fn layout(cells: &[(&str, usize)], total: usize) -> String {
    let mut line = String::new();
    let mut used = 0;
    for (index, (text, cell)) in cells.iter().enumerate() {
        let last = index + 1 == cells.len();
        let room = if last {
            total.saturating_sub(used)
        } else {
            *cell
        };
        let text = fit(text, room);
        used += room + 1;
        if last {
            line.push_str(&text);
        } else {
            line.push_str(&format!("{text:<room$} "));
        }
    }
    line.trim_end().to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ProviderKind {
    Local,
    ApiKey,
    SignIn,
    Cli,
    Company,
    Router,
    Custom,
}

impl ProviderKind {
    fn column(self) -> &'static str {
        match self {
            ProviderKind::Local => "local",
            ProviderKind::ApiKey => "API key",
            ProviderKind::SignIn => "sign-in",
            ProviderKind::Cli => "CLI",
            ProviderKind::Company => "company",
            ProviderKind::Router => "router",
            ProviderKind::Custom => "custom",
        }
    }

    fn not_ready(self) -> &'static str {
        match self {
            ProviderKind::Local => "not detected",
            ProviderKind::ApiKey => "needs an API key",
            ProviderKind::SignIn => "browser sign-in",
            ProviderKind::Cli => "needs its CLI",
            ProviderKind::Company => "endpoint + key",
            ProviderKind::Router => "one key, many vendors",
            ProviderKind::Custom => "custom endpoint",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ProviderGroup {
    Local,
    Subscriptions,
    CloudApiKey,
    Company,
    Routers,
    Custom,
    Deprecated,
}

impl ProviderGroup {
    pub const ALL: [ProviderGroup; 7] = [
        ProviderGroup::Local,
        ProviderGroup::Subscriptions,
        ProviderGroup::CloudApiKey,
        ProviderGroup::Company,
        ProviderGroup::Routers,
        ProviderGroup::Custom,
        ProviderGroup::Deprecated,
    ];

    pub fn title(self) -> &'static str {
        match self {
            ProviderGroup::Local => "Local models",
            ProviderGroup::Subscriptions => "Subscriptions and coding CLIs",
            ProviderGroup::CloudApiKey => "Cloud APIs with an API key",
            ProviderGroup::Company => "Company and cloud platforms",
            ProviderGroup::Routers => "Routers and gateways",
            ProviderGroup::Custom => "Your custom providers",
            ProviderGroup::Deprecated => "Deprecated",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderInfo {
    pub id: String,
    pub display_name: String,
    pub kind: ProviderKind,
    pub preferred: bool,
    pub deprecated: bool,
    /// Listed only once detection finds it installed.
    pub hidden_unless_detected: bool,
}

impl ProviderInfo {
    pub fn new(id: &str, display_name: &str, kind: ProviderKind) -> ProviderInfo {
        ProviderInfo {
            id: id.to_string(),
            display_name: display_name.to_string(),
            kind,
            preferred: false,
            deprecated: false,
            hidden_unless_detected: false,
        }
    }

    pub fn from_metadata(
        metadata: &ProviderMetadata,
        provider_type: ProviderType,
        setup_method: Option<ProviderSetupMethod>,
        hidden_unless_detected: bool,
    ) -> ProviderInfo {
        ProviderInfo {
            id: metadata.name.clone(),
            display_name: metadata.display_name.clone(),
            kind: provider_kind(
                &metadata.name,
                provider_type,
                setup_method,
                &metadata.config_keys,
            ),
            preferred: provider_type == ProviderType::Preferred,
            deprecated: metadata.description.starts_with("[Deprecated")
                || metadata.display_name.starts_with("[Deprecated"),
            hidden_unless_detected,
        }
    }

    pub fn group(&self) -> ProviderGroup {
        if self.deprecated {
            return ProviderGroup::Deprecated;
        }
        match self.kind {
            ProviderKind::Local => ProviderGroup::Local,
            ProviderKind::SignIn | ProviderKind::Cli => ProviderGroup::Subscriptions,
            ProviderKind::ApiKey => ProviderGroup::CloudApiKey,
            ProviderKind::Company => ProviderGroup::Company,
            ProviderKind::Router => ProviderGroup::Routers,
            ProviderKind::Custom => ProviderGroup::Custom,
        }
    }
}

/// A provider served from this machine.
pub fn is_local_provider(id: &str) -> bool {
    LOCAL_PROVIDERS.contains(&id)
}

pub fn provider_kind(
    id: &str,
    provider_type: ProviderType,
    setup_method: Option<ProviderSetupMethod>,
    config_keys: &[ConfigKey],
) -> ProviderKind {
    if provider_type == ProviderType::Custom {
        return ProviderKind::Custom;
    }
    if LOCAL_PROVIDERS.contains(&id) {
        return ProviderKind::Local;
    }
    if COMPANY_PROVIDERS.contains(&id) {
        return ProviderKind::Company;
    }
    if ROUTER_PROVIDERS.contains(&id) {
        return ProviderKind::Router;
    }
    match setup_method {
        Some(ProviderSetupMethod::CliAuth) => return ProviderKind::Cli,
        Some(ProviderSetupMethod::OauthBrowser | ProviderSetupMethod::OauthDeviceCode) => {
            return ProviderKind::SignIn
        }
        Some(ProviderSetupMethod::Local) => return ProviderKind::Local,
        Some(
            ProviderSetupMethod::CloudCredentials | ProviderSetupMethod::HostWithOauthFallback,
        ) => return ProviderKind::Company,
        _ => {}
    }
    if config_keys.iter().any(|key| key.name.ends_with("_COMMAND")) {
        return ProviderKind::Cli;
    }
    if config_keys.iter().any(|key| key.oauth_flow) {
        return ProviderKind::SignIn;
    }
    ProviderKind::ApiKey
}

/// What detection found for one provider. Never carries a secret value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Readiness {
    Running { address: String, models: usize },
    KeyInEnvironment { variable: String },
    SignedIn,
    Installed { binary: String },
    KeySaved,
    AdapterMissing { binary: String },
}

impl Readiness {
    fn rank(&self) -> u8 {
        match self {
            Readiness::Running { .. } => 0,
            Readiness::KeyInEnvironment { .. } => 1,
            Readiness::SignedIn => 2,
            Readiness::Installed { .. } => 3,
            Readiness::KeySaved => 4,
            Readiness::AdapterMissing { .. } => 5,
        }
    }

    pub fn is_ready(&self) -> bool {
        !matches!(self, Readiness::AdapterMissing { .. })
    }

    pub fn describe(&self) -> String {
        self.badge(true)
    }

    fn badge(&self, wide: bool) -> String {
        match (self, wide) {
            (Readiness::Running { address, models }, true) => {
                format!("✓ running on {address} · {}", model_count(*models))
            }
            (Readiness::Running { models, .. }, false) => {
                format!("✓ running · {}", model_count(*models))
            }
            (Readiness::KeyInEnvironment { variable }, true) => {
                format!("✓ {variable} found in environment")
            }
            (Readiness::KeyInEnvironment { .. }, false) => "✓ key in environment".to_string(),
            (Readiness::SignedIn, _) => "✓ signed in".to_string(),
            (Readiness::Installed { binary }, true) => format!("✓ {binary} installed"),
            (Readiness::Installed { .. }, false) => "✓ installed".to_string(),
            (Readiness::KeySaved, _) => "✓ key saved".to_string(),
            (Readiness::AdapterMissing { binary }, true) => {
                format!("! {binary} found · adapter missing")
            }
            (Readiness::AdapterMissing { .. }, false) => "! adapter missing".to_string(),
        }
    }
}

fn model_count(models: usize) -> String {
    match models {
        1 => "1 model".to_string(),
        n => format!("{n} models"),
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Detection {
    pub providers: BTreeMap<String, Readiness>,
    /// The provider of the existing configuration, if any.
    pub current_provider: Option<String>,
}

impl Detection {
    pub fn readiness(&self, provider_id: &str) -> Option<&Readiness> {
        self.providers.get(provider_id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ProviderChoice {
    Provider(String),
    ShowAll,
    Group(ProviderGroup),
    CustomEndpoint,
    Back,
}

pub fn provider_label(info: &ProviderInfo, detection: &Detection, columns: usize) -> String {
    let total = label_width(columns);
    let wide = columns >= WIDE_LAYOUT_MIN_COLUMNS;
    let current = detection.current_provider.as_deref() == Some(info.id.as_str());
    let mut status = match detection.readiness(&info.id) {
        Some(readiness) => readiness.badge(wide),
        None if current => "✓ configured".to_string(),
        None => info.kind.not_ready().to_string(),
    };
    if current {
        status = format!("{status} · in use");
    }
    if wide {
        layout(
            &[
                (info.display_name.as_str(), 24),
                (info.kind.column(), 9),
                (status.as_str(), 0),
            ],
            total,
        )
    } else {
        layout(
            &[(info.display_name.as_str(), 20), (status.as_str(), 0)],
            total,
        )
    }
}

fn recommended_rank(id: &str) -> usize {
    RECOMMENDED_PROVIDERS
        .iter()
        .position(|recommended| *recommended == id)
        .unwrap_or(RECOMMENDED_PROVIDERS.len())
}

fn visible_providers<'a>(
    providers: &'a [ProviderInfo],
    detection: &Detection,
) -> Vec<&'a ProviderInfo> {
    providers
        .iter()
        .filter(|info| !info.hidden_unless_detected || detection.readiness(&info.id).is_some())
        .collect()
}

/// Ready providers first (current one on top), then the recommended block,
/// then "Show all" and the custom endpoint entry.
pub fn provider_screen(
    providers: &[ProviderInfo],
    detection: &Detection,
    columns: usize,
    visible: usize,
) -> Screen<ProviderChoice> {
    let visible_infos = visible_providers(providers, detection);
    let mut listed: HashSet<&str> = HashSet::new();
    let mut rows = Vec::new();

    let mut ready: Vec<&ProviderInfo> = visible_infos
        .iter()
        .copied()
        .filter(|info| {
            detection.readiness(&info.id).is_some()
                || detection.current_provider.as_deref() == Some(info.id.as_str())
        })
        .collect();
    ready.sort_by_key(|info| {
        (
            detection.current_provider.as_deref() != Some(info.id.as_str()),
            detection
                .readiness(&info.id)
                .map_or(u8::MAX, Readiness::rank),
            recommended_rank(&info.id),
            !info.preferred,
            info.display_name.to_lowercase(),
        )
    });
    for info in ready {
        listed.insert(&info.id);
        rows.push(Row::new(
            ProviderChoice::Provider(info.id.clone()),
            provider_label(info, detection, columns),
        ));
    }

    for id in RECOMMENDED_PROVIDERS {
        if listed.contains(id) {
            continue;
        }
        if let Some(info) = visible_infos.iter().find(|info| info.id == id) {
            listed.insert(&info.id);
            rows.push(Row::new(
                ProviderChoice::Provider(info.id.clone()),
                provider_label(info, detection, columns),
            ));
        }
    }

    let total = visible_infos.len();
    rows.push(Row::new(
        ProviderChoice::ShowAll,
        format!("Show all {total} providers…"),
    ));
    rows.push(Row::new(
        ProviderChoice::CustomEndpoint,
        "Add an OpenAI-compatible endpoint…".to_string(),
    ));

    let default = default_provider_choice(&rows, providers, detection);
    Screen::new(
        "Which model provider should kaji use?",
        rows,
        default,
        visible,
    )
}

/// Every listable provider in one flat list, in the short list's order:
/// ready providers (current one on top), the recommended ones, then the rest
/// by group and name.
pub fn provider_order<'a>(
    providers: &'a [ProviderInfo],
    detection: &Detection,
) -> Vec<&'a ProviderInfo> {
    let current =
        |info: &ProviderInfo| detection.current_provider.as_deref() == Some(info.id.as_str());
    let mut ready: Vec<&ProviderInfo> = Vec::new();
    let mut rest: Vec<&ProviderInfo> = Vec::new();
    for info in visible_providers(providers, detection) {
        if detection.readiness(&info.id).is_some() || current(info) {
            ready.push(info);
        } else {
            rest.push(info);
        }
    }
    ready.sort_by_key(|info| {
        (
            !current(info),
            detection
                .readiness(&info.id)
                .map_or(u8::MAX, Readiness::rank),
            recommended_rank(&info.id),
            !info.preferred,
            info.display_name.to_lowercase(),
        )
    });
    rest.sort_by_key(|info| {
        (
            recommended_rank(&info.id),
            info.group(),
            !info.preferred,
            info.display_name.to_lowercase(),
        )
    });
    ready.into_iter().chain(rest).collect()
}

fn default_provider_choice(
    rows: &[Row<ProviderChoice>],
    providers: &[ProviderInfo],
    detection: &Detection,
) -> ProviderChoice {
    let listed = |id: &str| {
        rows.iter()
            .any(|row| row.value == ProviderChoice::Provider(id.to_string()))
    };
    if let Some(current) = detection
        .current_provider
        .as_deref()
        .filter(|id| listed(id))
    {
        return ProviderChoice::Provider(current.to_string());
    }
    let first_ready = rows.iter().find_map(|row| match &row.value {
        ProviderChoice::Provider(id) => detection
            .readiness(id)
            .filter(|readiness| readiness.is_ready())
            .map(|_| id.clone()),
        _ => None,
    });
    if let Some(id) = first_ready {
        return ProviderChoice::Provider(id);
    }
    let first_not_local = rows.iter().find_map(|row| match &row.value {
        ProviderChoice::Provider(id) => providers
            .iter()
            .find(|info| &info.id == id && info.kind != ProviderKind::Local)
            .map(|info| info.id.clone()),
        _ => None,
    });
    first_not_local.map_or_else(|| rows[0].value.clone(), ProviderChoice::Provider)
}

/// The "Show all" screen: one row per non-empty group, with its size.
pub fn provider_groups_screen(
    providers: &[ProviderInfo],
    detection: &Detection,
    visible: usize,
) -> Screen<ProviderChoice> {
    let visible_infos = visible_providers(providers, detection);
    let mut rows: Vec<Row<ProviderChoice>> = ProviderGroup::ALL
        .iter()
        .filter_map(|group| {
            let count = visible_infos
                .iter()
                .filter(|info| info.group() == *group)
                .count();
            (count > 0).then(|| {
                Row::new(
                    ProviderChoice::Group(*group),
                    format!("{} ({count})", group.title()),
                )
            })
        })
        .collect();
    let default = rows
        .first()
        .map_or(ProviderChoice::Back, |row| row.value.clone());
    rows.push(Row::new(
        ProviderChoice::Back,
        "Back to the short list".to_string(),
    ));
    Screen::new(
        format!("All {} providers, by kind", visible_infos.len()),
        rows,
        default,
        visible,
    )
}

/// One group's providers: preferred and detected ones first, then by name.
pub fn provider_group_screen(
    group: ProviderGroup,
    providers: &[ProviderInfo],
    detection: &Detection,
    columns: usize,
    visible: usize,
) -> Screen<ProviderChoice> {
    let mut members: Vec<&ProviderInfo> = visible_providers(providers, detection)
        .into_iter()
        .filter(|info| info.group() == group)
        .collect();
    members.sort_by_key(|info| {
        (
            detection
                .readiness(&info.id)
                .map_or(u8::MAX, Readiness::rank),
            !info.preferred,
            info.display_name.to_lowercase(),
        )
    });
    let mut rows: Vec<Row<ProviderChoice>> = members
        .iter()
        .map(|info| {
            Row::new(
                ProviderChoice::Provider(info.id.clone()),
                provider_label(info, detection, columns),
            )
        })
        .collect();
    let default = rows
        .first()
        .map_or(ProviderChoice::Back, |row| row.value.clone());
    rows.push(Row::new(ProviderChoice::Back, "Back".to_string()));
    Screen::new(group.title(), rows, default, visible)
}

/// Model lists give names only, so a model that cannot hold a conversation
/// (embedding, reranking) is told by its name.
pub fn is_chat_model(id: &str) -> bool {
    let id = id.to_lowercase();
    !id.contains("embed") && !id.contains("rerank")
}

/// What the model screens know about one model; unknown facts stay `None`.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelFacts {
    pub id: String,
    pub context: Option<usize>,
    /// USD per million input and output tokens.
    pub price: Option<(f64, f64)>,
    pub tools: Option<bool>,
}

impl ModelFacts {
    pub fn bare(id: &str) -> ModelFacts {
        ModelFacts {
            id: id.to_string(),
            context: None,
            price: None,
            tools: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ModelCatalog {
    pub default_model: String,
    pub fast_model: Option<String>,
    pub known_models: Vec<String>,
    pub current_model: Option<String>,
    /// Models run on this machine: no price column.
    pub local: bool,
    pub models: Vec<ModelFacts>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ModelChoice {
    Model(String),
    ShowAll,
    Vendor(String),
    Manual,
    Back,
}

pub const MANUAL_MODEL_LABEL: &str = "Enter a model id manually";

impl ModelCatalog {
    fn has(&self, id: &str) -> bool {
        self.models.iter().any(|model| model.id == id)
    }

    fn facts(&self, id: &str) -> Option<&ModelFacts> {
        self.models.iter().find(|model| model.id == id)
    }

    /// The models a session can chat with: embedding models are left out.
    fn chat_models(&self) -> impl Iterator<Item = &ModelFacts> {
        self.models.iter().filter(|model| is_chat_model(&model.id))
    }

    /// A model kaji has a reason to recommend: in use, the provider's default
    /// or fast model, or one it knows.
    fn grounded(&self, id: &str) -> bool {
        self.current_model.as_deref() == Some(id)
            || self.default_model == id
            || self.fast_model.as_deref() == Some(id)
            || self.known_models.iter().any(|known| known == id)
    }

    /// Current model, provider default, fast model, then the provider's known
    /// models that the endpoint serves; with none of those, the first models
    /// not known to lack tool support. At most five.
    pub fn recommended(&self) -> Vec<String> {
        let mut picks: Vec<String> = Vec::new();
        let candidates = self
            .current_model
            .iter()
            .chain(std::iter::once(&self.default_model))
            .chain(self.fast_model.iter())
            .chain(self.known_models.iter());
        for id in candidates {
            if self.has(id) && !picks.contains(id) {
                picks.push(id.clone());
            }
        }
        if picks.is_empty() {
            let (remote, on_machine): (Vec<&ModelFacts>, Vec<&ModelFacts>) = self
                .chat_models()
                .filter(|model| model.tools != Some(false))
                .partition(|model| self.local && model.id.ends_with(":cloud"));
            picks = on_machine
                .into_iter()
                .chain(remote)
                .map(|model| model.id.clone())
                .collect();
        }
        picks.truncate(MAX_RECOMMENDED_MODELS);
        picks
    }

    pub fn default_choice(&self) -> Option<String> {
        if let Some(current) = self.current_model.as_ref().filter(|id| self.has(id)) {
            return Some(current.clone());
        }
        if self.has(&self.default_model) {
            return Some(self.default_model.clone());
        }
        self.recommended().into_iter().next()
    }

    fn badge(&self, id: &str) -> &'static str {
        if self.current_model.as_deref() == Some(id) {
            "in use"
        } else if self.default_choice().as_deref() == Some(id) && self.grounded(id) {
            "recommended"
        } else if self.fast_model.as_deref() == Some(id) {
            "fast"
        } else {
            ""
        }
    }

    pub fn vendors(&self) -> Vec<(String, usize)> {
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for model in self.chat_models() {
            *counts.entry(model_vendor(&model.id)).or_default() += 1;
        }
        let mut vendors: Vec<(String, usize)> = counts.into_iter().collect();
        vendors.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        vendors
    }
}

/// Who makes a model, from its id: the `vendor/` prefix when there is one,
/// otherwise the model family.
pub fn model_vendor(id: &str) -> String {
    if let Some((vendor, _)) = id.split_once('/') {
        return vendor.to_lowercase();
    }
    let lower = id.to_lowercase();
    let families: &[(&[&str], &str)] = &[
        (&["claude"], "anthropic"),
        (&["gpt", "o1", "o3", "o4", "chatgpt", "codex"], "openai"),
        (&["gemini", "gemma"], "google"),
        (&["llama"], "meta"),
        (&["qwen", "qwq"], "qwen"),
        (
            &["mistral", "mixtral", "codestral", "devstral", "magistral"],
            "mistral",
        ),
        (&["deepseek"], "deepseek"),
        (&["grok"], "xai"),
        (&["glm"], "zhipu"),
        (&["kimi"], "moonshot"),
        (&["phi"], "microsoft"),
    ];
    for (prefixes, vendor) in families {
        if prefixes.iter().any(|prefix| lower.starts_with(prefix)) {
            return vendor.to_string();
        }
    }
    lower
        .split(['-', ':', '.', '_'])
        .next()
        .filter(|part| !part.is_empty())
        .unwrap_or("other")
        .to_string()
}

pub fn format_context(tokens: usize) -> String {
    if tokens >= 1_000_000 {
        let millions = tokens as f64 / 1_000_000.0;
        if (millions - millions.round()).abs() < 0.1 {
            format!("{}M", millions.round() as usize)
        } else {
            format!("{millions:.1}M")
        }
    } else if tokens >= 1_000 {
        format!("{}k", (tokens as f64 / 1_000.0).round() as usize)
    } else {
        tokens.to_string()
    }
}

pub fn format_price(usd_per_million: f64) -> String {
    let text = format!("{usd_per_million:.2}");
    let text = text.trim_end_matches('0').trim_end_matches('.');
    format!("${text}")
}

pub fn model_label(catalog: &ModelCatalog, id: &str, columns: usize) -> String {
    let total = label_width(columns);
    let wide = columns >= WIDE_LAYOUT_MIN_COLUMNS;
    let facts = catalog.facts(id);
    let context = facts.and_then(|facts| facts.context).map_or_else(
        || "ctx n/a".to_string(),
        |tokens| format!("{} ctx", format_context(tokens)),
    );
    let tools = match facts.and_then(|facts| facts.tools) {
        Some(true) => "tools ✓",
        Some(false) => "no tools",
        None => "tool n/a",
    };
    let badge = catalog.badge(id);
    if wide {
        let price = if catalog.local && id.ends_with(":cloud") {
            "cloud".to_string()
        } else if catalog.local {
            "local".to_string()
        } else {
            facts.and_then(|facts| facts.price).map_or_else(
                || "price n/a".to_string(),
                |(input, output)| format!("{}/{} per M", format_price(input), format_price(output)),
            )
        };
        let id_width = total.saturating_sub(12 + 9 + 17 + 9).max(16);
        layout(
            &[
                (id, id_width),
                (badge, 11),
                (context.as_str(), 8),
                (price.as_str(), 16),
                (tools, 0),
            ],
            total,
        )
    } else {
        let id_width = total.saturating_sub(12 + 9 + 9).max(14);
        layout(
            &[
                (id, id_width),
                (badge, 11),
                (context.as_str(), 8),
                (tools, 0),
            ],
            total,
        )
    }
}

fn model_rows(catalog: &ModelCatalog, ids: &[String], columns: usize) -> Vec<Row<ModelChoice>> {
    ids.iter()
        .map(|id| {
            Row::new(
                ModelChoice::Model(id.clone()),
                model_label(catalog, id, columns),
            )
        })
        .collect()
}

fn manual_row() -> Row<ModelChoice> {
    Row::new(ModelChoice::Manual, MANUAL_MODEL_LABEL.to_string())
}

/// The model picker: everything when the list is short, otherwise the
/// recommended models and a "Show all" row. Manual entry is always last.
pub fn model_screen(catalog: &ModelCatalog, columns: usize, visible: usize) -> Screen<ModelChoice> {
    let recommended = catalog.recommended();
    let mut ids = recommended.clone();
    let total = catalog.chat_models().count();
    let short = total <= SHORT_LIST_MAX;
    if short {
        ids.extend(
            catalog
                .chat_models()
                .map(|model| model.id.clone())
                .filter(|id| !recommended.contains(id)),
        );
    }
    let mut rows = model_rows(catalog, &ids, columns);
    if !short {
        rows.push(Row::new(
            ModelChoice::ShowAll,
            format!("Show all {total} models…"),
        ));
    }
    rows.push(manual_row());
    let default = catalog
        .default_choice()
        .map_or(ModelChoice::Manual, ModelChoice::Model);
    Screen::new("Which model?", rows, default, visible)
}

/// True when "Show all" should first list vendors instead of every model.
pub fn group_models_by_vendor(catalog: &ModelCatalog) -> bool {
    catalog.models.len() > 2 * SHORT_LIST_MAX && catalog.vendors().len() > 1
}

pub fn model_vendors_screen(catalog: &ModelCatalog, visible: usize) -> Screen<ModelChoice> {
    let mut rows: Vec<Row<ModelChoice>> = catalog
        .vendors()
        .into_iter()
        .map(|(vendor, count)| {
            let label = format!("{vendor} ({})", model_count(count));
            Row::new(ModelChoice::Vendor(vendor), label)
        })
        .collect();
    let default = rows
        .first()
        .map_or(ModelChoice::Back, |row| row.value.clone());
    rows.push(Row::new(ModelChoice::Back, "Back".to_string()));
    rows.push(manual_row());
    Screen::new(
        format!("All {} models, by vendor", catalog.models.len()),
        rows,
        default,
        visible,
    )
}

/// Every model, or one vendor's models, in the order the provider listed them.
pub fn model_list_screen(
    catalog: &ModelCatalog,
    vendor: Option<&str>,
    columns: usize,
    visible: usize,
) -> Screen<ModelChoice> {
    let ids: Vec<String> = catalog
        .chat_models()
        .map(|model| model.id.clone())
        .filter(|id| vendor.is_none_or(|vendor| model_vendor(id) == vendor))
        .collect();
    let mut rows = model_rows(catalog, &ids, columns);
    let default = catalog
        .default_choice()
        .filter(|id| ids.contains(id))
        .or_else(|| ids.first().cloned())
        .map_or(ModelChoice::Back, ModelChoice::Model);
    rows.push(Row::new(ModelChoice::Back, "Back".to_string()));
    rows.push(manual_row());
    let prompt = match vendor {
        Some(vendor) => format!("{vendor} models"),
        None => format!("All {} models", ids.len()),
    };
    Screen::new(prompt, rows, default, visible)
}

/// A value kaji can list: shown with where it comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Suggestion {
    pub value: String,
    pub source: String,
}

impl Suggestion {
    pub fn new(value: impl Into<String>, source: impl Into<String>) -> Suggestion {
        Suggestion {
            value: value.into(),
            source: source.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ValueChoice {
    Value(String),
    Manual,
    Back,
}

/// A list of known values for a free-text setting; typing another value is
/// the last row. Duplicates keep their first source.
pub fn value_screen(
    prompt: &str,
    suggestions: &[Suggestion],
    manual_label: &str,
    columns: usize,
) -> Screen<ValueChoice> {
    let total = label_width(columns);
    let mut seen: HashSet<&str> = HashSet::new();
    let mut rows: Vec<Row<ValueChoice>> = Vec::new();
    let value_width = suggestions
        .iter()
        .map(|suggestion| width(&suggestion.value))
        .max()
        .unwrap_or(0)
        .min(total / 2);
    for suggestion in suggestions {
        if suggestion.value.is_empty() || !seen.insert(suggestion.value.as_str()) {
            continue;
        }
        let label = layout(
            &[
                (suggestion.value.as_str(), value_width),
                (suggestion.source.as_str(), 0),
            ],
            total,
        );
        rows.push(Row::new(
            ValueChoice::Value(suggestion.value.clone()),
            label,
        ));
    }
    let default = rows
        .first()
        .map_or(ValueChoice::Manual, |row| row.value.clone());
    rows.push(Row::new(ValueChoice::Manual, manual_label.to_string()));
    Screen::new(prompt, rows, default, usize::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_cells_are_cut_with_an_ellipsis() {
        assert_eq!(fit("abcdef", 4), "abc…");
        assert_eq!(fit("abc", 4), "abc");
    }

    #[test]
    fn last_column_takes_the_rest_of_the_width() {
        assert_eq!(layout(&[("a", 3), ("bcdef", 0)], 9), "a   bcdef");
        assert_eq!(layout(&[("a", 3), ("bcdefgh", 0)], 8), "a   bcd…");
    }
}
