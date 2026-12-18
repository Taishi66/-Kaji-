//! `/model` without an argument: pick a provider, then one of its models.
//! Both lists are on screen as soon as they are known; typing narrows the
//! list in view but is never needed. The provider rows and the model rows are
//! the ones the configure screens build, so both say the same thing about
//! readiness, context and price.

use crate::commands::configure::rows::{self, Detection, ModelCatalog, ProviderInfo};
use crate::session::model_switch::ModelList;
use crate::tui::chrome::{self, Hint};
use crate::tui::fuzzy;
use crate::tui::gitstatus::{display_width, truncate_cells};

const PAGE: usize = 10;
const WIDE_PROVIDER_ROOM: usize = 90;

/// The provider rows, already in the order they are shown.
#[derive(Debug, Clone)]
pub struct ProviderChoices {
    pub infos: Vec<ProviderInfo>,
    pub detection: Detection,
}

impl ProviderChoices {
    pub fn new(infos: &[ProviderInfo], detection: Detection) -> ProviderChoices {
        let infos = rows::provider_order(infos, &detection)
            .into_iter()
            .cloned()
            .collect();
        ProviderChoices { infos, detection }
    }
}

#[derive(Debug, Clone)]
pub enum ModelStage {
    Loading {
        provider: String,
    },
    Ready {
        provider: String,
        list: ModelList,
        catalog: ModelCatalog,
        ordered: Vec<String>,
    },
    Failed {
        provider: String,
        error: String,
    },
}

impl ModelStage {
    pub fn provider(&self) -> &str {
        match self {
            Self::Loading { provider }
            | Self::Ready { provider, .. }
            | Self::Failed { provider, .. } => provider,
        }
    }

    /// The list and catalog of a provider: the models kaji recommends first,
    /// then the rest in the provider's order, without the models that cannot
    /// chat. The model in use does not move the order: Enter by reflex on the
    /// top row must not be a switch to it.
    pub fn ready(provider: &str, list: ModelList, catalog: ModelCatalog) -> ModelStage {
        let unbiased = ModelCatalog {
            current_model: None,
            ..catalog.clone()
        };
        let mut ordered: Vec<String> = unbiased
            .recommended()
            .into_iter()
            .filter(|name| list.contains(name))
            .collect();
        for name in &list.names {
            if !ordered.contains(name) {
                ordered.push(name.clone());
            }
        }
        ordered.retain(|name| rows::is_chat_model(name));
        ModelStage::Ready {
            provider: provider.to_string(),
            list,
            catalog,
            ordered,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PickerKey {
    Nothing,
    Close,
    LoadModels(String),
    Choose {
        provider: String,
        model: String,
        list: Option<ModelList>,
    },
    /// The model chosen is the one in use: nothing to switch.
    AlreadyUsing(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Plain,
    Dim,
    Warning,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewRow {
    pub text: String,
    pub selected: bool,
    pub tone: Tone,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct View {
    pub title: String,
    pub hints: &'static [Hint<'static>],
    /// Lines above the list: the filter, a notice, a state.
    pub notes: Vec<ViewRow>,
    pub rows: Vec<ViewRow>,
}

const PROVIDER_HINTS: &[Hint<'static>] = &[
    ("↑↓", "select"),
    ("type", "filter"),
    ("Enter", "models"),
    ("Esc", "cancel"),
];
const MODEL_HINTS: &[Hint<'static>] = &[
    ("↑↓", "select"),
    ("type", "filter"),
    ("Enter", "switch"),
    ("←", "providers"),
    ("Esc", "cancel"),
];

/// One line of the model list: a model, or the text typed taken as an id.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ModelRow {
    Listed(String),
    Typed(String),
}

#[derive(Debug, Clone)]
pub struct ModelPicker {
    /// The session's provider, known once the providers are loaded.
    pub current_provider: Option<String>,
    pub current_model: String,
    pub providers: Option<ProviderChoices>,
    /// `Some` once a provider is chosen: the model list is on screen.
    pub models: Option<ModelStage>,
    pub filter: String,
    pub selected: usize,
    /// The provider row to come back to from the model list.
    provider_row: usize,
}

impl ModelPicker {
    pub fn new(current_model: &str) -> ModelPicker {
        ModelPicker {
            current_provider: None,
            current_model: current_model.to_string(),
            providers: None,
            models: None,
            filter: String::new(),
            selected: 0,
            provider_row: 0,
        }
    }

    pub fn set_providers(&mut self, current_provider: &str, choices: ProviderChoices) {
        self.current_provider = Some(current_provider.to_string());
        self.provider_row = choices
            .infos
            .iter()
            .position(|info| info.id == current_provider)
            .unwrap_or(0);
        self.providers = Some(choices);
        if self.models.is_none() {
            self.selected = self.provider_row;
        }
    }

    /// Takes the answer for `provider` only while its list is still awaited:
    /// a late answer for a provider the user already left is dropped.
    pub fn set_models(&mut self, stage: ModelStage) {
        let awaited = matches!(&self.models, Some(ModelStage::Loading { provider }) if provider == stage.provider());
        if !awaited {
            return;
        }
        self.selected = match &stage {
            ModelStage::Ready { ordered, .. } if self.is_current_provider(stage.provider()) => {
                ordered
                    .iter()
                    .position(|name| *name == self.current_model)
                    .unwrap_or(0)
            }
            _ => 0,
        };
        self.models = Some(stage);
    }

    fn is_current_provider(&self, provider: &str) -> bool {
        self.current_provider.as_deref() == Some(provider)
    }

    /// Provider rows matching the filter, as indexes into the ordered list.
    fn provider_rows(&self) -> Vec<usize> {
        let Some(choices) = &self.providers else {
            return Vec::new();
        };
        let keys: Vec<String> = choices
            .infos
            .iter()
            .map(|info| format!("{} {}", info.id, info.display_name).to_lowercase())
            .collect();
        filtered(&self.filter, &keys)
    }

    fn model_rows(&self) -> Vec<ModelRow> {
        let Some(ModelStage::Ready { ordered, .. }) = &self.models else {
            return Vec::new();
        };
        let keys: Vec<String> = ordered.iter().map(|name| name.to_lowercase()).collect();
        let mut model_rows: Vec<ModelRow> = filtered(&self.filter, &keys)
            .into_iter()
            .filter_map(|index| ordered.get(index).cloned().map(ModelRow::Listed))
            .collect();
        let typed = self.filter.trim();
        if !typed.is_empty() && !ordered.iter().any(|name| name == typed) {
            model_rows.push(ModelRow::Typed(typed.to_string()));
        }
        model_rows
    }

    fn row_count(&self) -> usize {
        match &self.models {
            Some(_) => self.model_rows().len(),
            None => self.provider_rows().len(),
        }
    }

    fn move_by(&mut self, delta: isize) {
        let count = self.row_count();
        if count == 0 {
            self.selected = 0;
            return;
        }
        let step = delta.rem_euclid(count as isize) as usize;
        self.selected = (self.selected.min(count - 1) + step) % count;
    }

    fn page_by(&mut self, delta: isize) {
        let last = self.row_count().saturating_sub(1);
        self.selected = if delta < 0 {
            self.selected.saturating_sub(PAGE)
        } else {
            self.selected.saturating_add(PAGE).min(last)
        };
    }

    fn back_to_providers(&mut self) {
        self.models = None;
        self.filter.clear();
        self.selected = self.provider_row;
    }

    pub fn type_text(&mut self, text: &str) {
        self.filter.extend(text.chars().filter(|c| !c.is_control()));
        self.selected = 0;
    }

    fn enter(&mut self) -> PickerKey {
        match &self.models {
            None => {
                let rows = self.provider_rows();
                let Some(index) = rows.get(self.selected).copied() else {
                    return PickerKey::Nothing;
                };
                let Some(info) = self
                    .providers
                    .as_ref()
                    .and_then(|choices| choices.infos.get(index))
                else {
                    return PickerKey::Nothing;
                };
                let provider = info.id.clone();
                self.provider_row = index;
                self.models = Some(ModelStage::Loading {
                    provider: provider.clone(),
                });
                self.filter.clear();
                self.selected = 0;
                PickerKey::LoadModels(provider)
            }
            Some(ModelStage::Ready { provider, list, .. }) => {
                let provider = provider.clone();
                let list = list.clone();
                match self.model_rows().get(self.selected) {
                    Some(ModelRow::Listed(model) | ModelRow::Typed(model))
                        if self.is_current_provider(&provider) && *model == self.current_model =>
                    {
                        PickerKey::AlreadyUsing(model.clone())
                    }
                    Some(ModelRow::Listed(model) | ModelRow::Typed(model)) => PickerKey::Choose {
                        provider,
                        model: model.clone(),
                        list: Some(list),
                    },
                    None => PickerKey::Nothing,
                }
            }
            Some(ModelStage::Loading { .. } | ModelStage::Failed { .. }) => PickerKey::Nothing,
        }
    }

    pub fn key(&mut self, key: &ratatui::crossterm::event::KeyEvent) -> PickerKey {
        use ratatui::crossterm::event::{KeyCode, KeyModifiers};
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => return PickerKey::Close,
            KeyCode::Up => self.move_by(-1),
            KeyCode::Down => self.move_by(1),
            KeyCode::Char('p' | 'k') if ctrl => self.move_by(-1),
            KeyCode::Char('n' | 'j') if ctrl => self.move_by(1),
            KeyCode::PageUp => self.page_by(-1),
            KeyCode::PageDown => self.page_by(1),
            KeyCode::Home => self.selected = 0,
            KeyCode::End => self.selected = self.row_count().saturating_sub(1),
            KeyCode::Enter => return self.enter(),
            KeyCode::Right if self.models.is_none() => return self.enter(),
            KeyCode::Left if self.models.is_some() => self.back_to_providers(),
            KeyCode::Backspace => {
                if self.filter.pop().is_some() {
                    self.selected = 0;
                } else if self.models.is_some() {
                    self.back_to_providers();
                }
            }
            KeyCode::Char(c) if !ctrl => {
                self.filter.push(c);
                self.selected = 0;
            }
            _ => {}
        }
        PickerKey::Nothing
    }

    /// What the frame shows, `width` cells inside its borders. `busy` says a
    /// turn is running, so a switch waits for its end.
    pub fn view(&self, width: usize, busy: bool) -> View {
        let label_room = width.saturating_sub(display_width(chrome::SELECTED_MARKER));
        let columns = label_room + 6;
        // The wide provider row spends 35 cells before the status: below
        // this room the status, and the "in use" mark that ends it, would be
        // cut, so the narrow row is used.
        let provider_columns = if label_room >= WIDE_PROVIDER_ROOM {
            columns
        } else {
            columns.min(rows::WIDE_LAYOUT_MIN_COLUMNS - 1)
        };
        let mut notes: Vec<ViewRow> = Vec::new();
        let mut out: Vec<ViewRow> = Vec::new();
        let note = |text: String, tone: Tone| ViewRow {
            text: truncate_cells(&text, width),
            selected: false,
            tone,
        };
        if !self.filter.is_empty() {
            notes.push(note(format!("filter: {}", self.filter), Tone::Dim));
        }
        let row = |label: String, selected: bool| ViewRow {
            text: format!(
                "{}{}",
                chrome::marker(selected),
                truncate_cells(&label, label_room)
            ),
            selected,
            tone: Tone::Plain,
        };
        let title = match &self.models {
            None => {
                match &self.providers {
                    None => notes.push(note("detecting providers…".to_string(), Tone::Dim)),
                    Some(choices) => {
                        let matching = self.provider_rows();
                        if matching.is_empty() {
                            notes.push(note(
                                "no provider matches the filter".to_string(),
                                Tone::Dim,
                            ));
                        }
                        for (position, index) in matching.into_iter().enumerate() {
                            if let Some(info) = choices.infos.get(index) {
                                out.push(row(
                                    rows::provider_label(
                                        info,
                                        &choices.detection,
                                        provider_columns,
                                    ),
                                    position == self.selected,
                                ));
                            }
                        }
                    }
                }
                "model · provider".to_string()
            }
            Some(stage) => {
                if busy {
                    notes.push(note(
                        "a turn is running: the switch applies to the next turn".to_string(),
                        Tone::Warning,
                    ));
                }
                match stage {
                    ModelStage::Loading { provider } => notes.push(note(
                        format!("asking {provider} for its models…"),
                        Tone::Dim,
                    )),
                    ModelStage::Failed { error, .. } => {
                        notes.push(note(error.clone(), Tone::Error));
                        notes.push(note("← back to the providers".to_string(), Tone::Dim));
                    }
                    ModelStage::Ready { list, catalog, .. } => {
                        if let Some(notice) = list.notice() {
                            notes.push(note(notice, Tone::Warning));
                        }
                        for (position, model_row) in self.model_rows().into_iter().enumerate() {
                            let label = match model_row {
                                ModelRow::Listed(name) => {
                                    rows::model_label(catalog, &name, columns)
                                }
                                ModelRow::Typed(name) => format!("use \"{name}\" as typed"),
                            };
                            out.push(row(label, position == self.selected));
                        }
                    }
                }
                format!("model · {}", stage.provider())
            }
        };
        View {
            title,
            hints: if self.models.is_some() {
                MODEL_HINTS
            } else {
                PROVIDER_HINTS
            },
            notes,
            rows: out,
        }
    }
}

/// Indexes of `keys` (already lowercased) matching `filter`, best first; with
/// no filter, all of them in their order.
fn filtered(filter: &str, keys: &[String]) -> Vec<usize> {
    if filter.trim().is_empty() {
        return (0..keys.len()).collect();
    }
    let mut scored: Vec<(usize, u32)> = keys
        .iter()
        .enumerate()
        .filter_map(|(index, key)| fuzzy::score(filter, key).map(|score| (index, score)))
        .collect();
    scored.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    scored.into_iter().map(|(index, _)| index).collect()
}

/// The rows to draw so that the selected one stays in view, at most `room`.
pub fn window(rows: &[ViewRow], room: usize) -> &[ViewRow] {
    if rows.len() <= room {
        return rows;
    }
    let selected = rows.iter().position(|row| row.selected).unwrap_or(0);
    let first = selected.saturating_sub(room.saturating_sub(1));
    rows.get(first..first + room).unwrap_or(rows)
}

#[cfg(test)]
pub(crate) mod fixtures {
    use super::*;
    use crate::commands::configure::rows::{ModelFacts, ProviderKind, Readiness};
    use crate::session::model_switch::ModelSource;
    use std::collections::BTreeMap;

    /// Four providers: OpenAI in use with its key in the environment, a local
    /// server running, two not set up.
    pub fn providers() -> ProviderChoices {
        let infos = vec![
            ProviderInfo::new("anthropic", "Anthropic", ProviderKind::ApiKey),
            ProviderInfo::new("ollama", "Ollama", ProviderKind::Local),
            ProviderInfo::new("openai", "OpenAI", ProviderKind::ApiKey),
            ProviderInfo::new("openrouter", "OpenRouter", ProviderKind::Router),
        ];
        let mut found = BTreeMap::new();
        found.insert(
            "openai".to_string(),
            Readiness::KeyInEnvironment {
                variable: "OPENAI_API_KEY".to_string(),
            },
        );
        found.insert(
            "ollama".to_string(),
            Readiness::Running {
                address: "localhost:11434".to_string(),
                models: 2,
            },
        );
        ProviderChoices::new(
            &infos,
            Detection {
                providers: found,
                current_provider: Some("openai".to_string()),
            },
        )
    }

    pub fn models(
        provider: &str,
        source: ModelSource,
        names: &[&str],
        current: Option<&str>,
    ) -> ModelStage {
        let list = ModelList::new(
            provider,
            source,
            names.iter().map(|name| name.to_string()).collect(),
        );
        let catalog = ModelCatalog {
            default_model: names
                .first()
                .map(|name| name.to_string())
                .unwrap_or_default(),
            fast_model: None,
            known_models: Vec::new(),
            current_model: current.map(str::to_string),
            local: false,
            models: list
                .names
                .iter()
                .map(|name| ModelFacts {
                    context: Some(128_000),
                    tools: Some(true),
                    ..ModelFacts::bare(name)
                })
                .collect(),
        };
        ModelStage::ready(provider, list, catalog)
    }

    pub fn openai_models() -> ModelStage {
        models(
            "openai",
            ModelSource::Live,
            &["gpt-4.1", "gpt-4o", "gpt-4o-mini", "o3"],
            Some("gpt-4.1"),
        )
    }
}
