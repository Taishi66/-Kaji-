//! The first-run wizard as a state machine: four steps (provider, model,
//! permission mode, integrations), then a summary to confirm. Each screen's
//! answer is an [`Input`]; [`Wizard::next`] returns the next state and the
//! [`Effect`]s the caller carries out. Nothing is saved before the final
//! confirmation; what a live test wrote is rolled back on abandon.

use anyhow::Context;
use kaji::config::KajiMode;
use kaji_providers::thinking::ThinkingEffort;

use super::connectors::{self, ConnectorDraft, ConnectorKind, ConnectorStatus};
use super::recovery::SecretTransaction;
use super::rows::{label_width, layout, row, screen, Screen};
use super::settings::{mode_consequence, mode_name, RECOMMENDED_MODE};

pub const STEP_COUNT: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Provider,
    Model,
    Permission,
    Integrations,
    Ready,
}

impl Step {
    /// "Step 2 of 4", or "Ready" for the summary.
    pub fn heading(self) -> String {
        let number = match self {
            Step::Provider => 1,
            Step::Model => 2,
            Step::Permission => 3,
            Step::Integrations => 4,
            Step::Ready => return "Ready".to_string(),
        };
        format!("Step {number} of {STEP_COUNT}")
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Draft {
    pub provider: Option<String>,
    /// The last test rejected the key: the provider step asks for it again.
    pub reenter_key: bool,
    pub model: Option<String>,
    pub effort: Option<ThinkingEffort>,
    pub tested: bool,
    pub mode: KajiMode,
    pub connectors: Vec<ConnectorDraft>,
}

impl Default for Draft {
    fn default() -> Self {
        Draft {
            provider: None,
            reenter_key: false,
            model: None,
            effort: None,
            tested: false,
            mode: RECOMMENDED_MODE,
            connectors: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Input {
    /// A provider was chosen and its keys entered.
    ProviderChosen(String),
    /// The test call answered.
    ModelTested {
        model: String,
        effort: Option<ThinkingEffort>,
    },
    /// The test failed and the user chose to keep this model anyway.
    ModelUntested {
        model: String,
        effort: Option<ThinkingEffort>,
    },
    /// The test rejected the key: enter it again.
    ReEnterKey,
    ChooseAnotherProvider,
    ModeChosen(KajiMode),
    IntegrationsDone(Vec<ConnectorDraft>),
    /// Back from the integrations step, keeping what was entered there.
    IntegrationsBack(Vec<ConnectorDraft>),
    Confirm,
    Back,
    /// Esc, Ctrl-C or "Quit without saving".
    Abandon,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    /// Undo what was written for a live test (keys, provider settings).
    RollBack,
    Save(Draft),
    StartSession,
    /// Leave the wizard; nothing stays written.
    Exit,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Wizard {
    pub step: Step,
    pub draft: Draft,
}

impl Default for Wizard {
    fn default() -> Self {
        Wizard {
            step: Step::Provider,
            draft: Draft::default(),
        }
    }
}

impl Wizard {
    pub fn new() -> Wizard {
        Wizard::default()
    }

    pub fn next(mut self, input: Input) -> (Wizard, Vec<Effect>) {
        let mut effects = Vec::new();
        match (self.step, input) {
            (_, Input::Abandon) | (Step::Provider, Input::Back) => {
                effects.extend([Effect::RollBack, Effect::Exit]);
            }
            (Step::Provider, Input::ProviderChosen(provider)) => {
                if self
                    .draft
                    .provider
                    .as_ref()
                    .is_some_and(|old| *old != provider)
                {
                    effects.push(Effect::RollBack);
                    self.draft.model = None;
                    self.draft.effort = None;
                    self.draft.tested = false;
                }
                self.draft.provider = Some(provider);
                self.draft.reenter_key = false;
                self.step = Step::Model;
            }
            (Step::Model, Input::ModelTested { model, effort }) => {
                self.choose_model(model, effort, true);
            }
            (Step::Model, Input::ModelUntested { model, effort }) => {
                self.choose_model(model, effort, false);
            }
            (Step::Model, Input::ReEnterKey) => {
                self.draft.reenter_key = true;
                self.step = Step::Provider;
            }
            (Step::Model, Input::ChooseAnotherProvider) => {
                effects.push(Effect::RollBack);
                self.draft.provider = None;
                self.draft.model = None;
                self.draft.effort = None;
                self.draft.tested = false;
                self.step = Step::Provider;
            }
            (Step::Model, Input::Back) => self.step = Step::Provider,
            (Step::Permission, Input::ModeChosen(mode)) => {
                self.draft.mode = mode;
                self.step = Step::Integrations;
            }
            (Step::Permission, Input::Back) => self.step = Step::Model,
            (Step::Integrations, Input::IntegrationsDone(connectors)) => {
                self.draft.connectors = connectors;
                self.step = Step::Ready;
            }
            (Step::Integrations, Input::IntegrationsBack(connectors)) => {
                self.draft.connectors = connectors;
                self.step = Step::Permission;
            }
            (Step::Integrations, Input::Back) => self.step = Step::Permission,
            (Step::Ready, Input::Confirm) => {
                effects.extend([Effect::Save(self.draft.clone()), Effect::StartSession]);
            }
            (Step::Ready, Input::Back) => self.step = Step::Integrations,
            _ => {}
        }
        (self, effects)
    }

    fn choose_model(&mut self, model: String, effort: Option<ThinkingEffort>, tested: bool) {
        self.draft.model = Some(model);
        self.draft.effort = effort;
        self.draft.tested = tested;
        self.step = Step::Permission;
    }
}

/// Writes the confirmed choices: provider, model, effort, permission mode and
/// connectors. The caller commits the transaction afterwards.
pub fn save_draft(txn: &mut SecretTransaction<'_>, draft: &Draft) -> anyhow::Result<()> {
    let config = txn.config();
    let provider = draft
        .provider
        .as_deref()
        .context("no provider was chosen")?;
    let model = draft.model.as_deref().context("no model was chosen")?;
    kaji::config::set_active_provider(config, provider, model)?;
    if let Some(effort) = draft.effort {
        config.set_kaji_thinking_effort(effort)?;
    }
    config.set_kaji_mode(draft.mode)?;
    for connector in &draft.connectors {
        connectors::save(txn, connector)?;
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Applied {
    Continue,
    Started,
    Abandoned,
}

/// Carries out one effect. `Started` means the caller commits and starts
/// the session; `Abandoned` means everything was rolled back.
pub fn apply(txn: &mut SecretTransaction<'_>, effect: &Effect) -> anyhow::Result<Applied> {
    Ok(match effect {
        Effect::RollBack => {
            txn.rollback();
            Applied::Continue
        }
        Effect::Save(draft) => {
            save_draft(txn, draft)?;
            Applied::Continue
        }
        Effect::StartSession => Applied::Started,
        Effect::Exit => {
            txn.rollback();
            Applied::Abandoned
        }
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IntegrationChoice {
    Continue,
    Connector(ConnectorKind),
    Back,
}

/// Step 4: the connectors, each with what is set, then "Continue".
pub fn integrations_screen(
    statuses: &[ConnectorStatus],
    drafts: &[ConnectorDraft],
    columns: usize,
) -> Screen<IntegrationChoice> {
    let total = label_width(columns);
    let mut rows = vec![row(
        IntegrationChoice::Continue,
        if drafts.is_empty() {
            "Continue without integrations"
        } else {
            "Continue"
        },
    )];
    for status in statuses {
        let state = connectors::state(
            status,
            drafts.iter().find(|draft| draft.kind == status.kind),
        );
        rows.push(row(
            IntegrationChoice::Connector(status.kind),
            layout(
                &[
                    (format!("Connect {}", status.kind.label()).as_str(), 18),
                    (state.as_str(), 0),
                ],
                total,
            ),
        ));
    }
    screen(
        "Optional: connect your team's servers",
        rows,
        IntegrationChoice::Continue,
        usize::MAX,
    )
    .with_back(IntegrationChoice::Back, usize::MAX)
    .titled(&Step::Integrations.heading())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReadyChoice {
    Start,
    Back,
    Quit,
}

/// The summary shown before anything is saved, one line per choice.
pub fn ready_summary(draft: &Draft, provider_name: &str, config_path: &str) -> String {
    let model = match (&draft.model, draft.tested) {
        (Some(model), true) => format!("{model} (test call answered)"),
        (Some(model), false) => format!("{model} (not tested)"),
        (None, _) => "none".to_string(),
    };
    let integrations = if draft.connectors.is_empty() {
        "none".to_string()
    } else {
        draft
            .connectors
            .iter()
            .map(|connector| connector.kind.label())
            .collect::<Vec<_>>()
            .join(", ")
    };
    [
        format!("Provider      {provider_name}"),
        format!("Model         {model}"),
        format!(
            "Permission    {}: {}",
            mode_name(draft.mode),
            mode_consequence(draft.mode, false)
        ),
        format!("Integrations  {integrations}"),
        format!("Saved to      {config_path}"),
    ]
    .join("\n")
}

pub fn ready_screen() -> Screen<ReadyChoice> {
    screen(
        "Save these settings and start kaji?",
        vec![
            row(ReadyChoice::Start, "Save and start kaji"),
            row(ReadyChoice::Quit, "Quit without saving anything"),
        ],
        ReadyChoice::Start,
        usize::MAX,
    )
    .with_back(ReadyChoice::Back, usize::MAX)
    .titled(&Step::Ready.heading())
}

/// The permission step: the shared list with a back row and the step heading.
pub fn wizard_permission_screen(
    mode: KajiMode,
    columns: usize,
) -> Screen<super::settings::ModeChoice> {
    let mut screen = super::settings::permission_screen(None, columns);
    screen.default = super::settings::ModeChoice::Mode(mode);
    screen
        .with_back(super::settings::ModeChoice::Back, usize::MAX)
        .titled(&Step::Permission.heading())
}
