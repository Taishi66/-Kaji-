pub mod app;
pub mod approval;
pub mod argcomplete;
mod attachments;
mod chatcache;
pub mod chrome;
mod copy;
pub mod diff;
mod documents;
pub mod editors;
pub mod explorer;
mod fileio;
pub mod forge;
pub mod fuzzy;
pub mod gitstatus;
pub mod help;
pub mod icons;
pub mod markdown;
pub mod mentions;
pub mod missioncontrol;
pub mod modelpicker;
pub mod procs;
pub mod report;
pub mod statusbar;
mod suggestions;
pub mod theme;
pub mod ui;
pub mod viewer;

use crate::session::model_switch::{self, ModelList, Prepared, PreparedSwitch, SwitchRequest};
use anyhow::{Context, Result};
use app::{Action, App, PassDriver, RoledLine, RoledSpan, ToolApprovalRequest};
use futures::stream::BoxStream;
use kaji::agents::{Agent, AgentEvent, LiveTurn, SessionConfig};
use kaji::checkpoint::{CheckpointId, CheckpointStore};
use kaji::checkpoint_restore::{restore_checkpoint, RestoreOutcome};
use kaji::config::{Config, KajiMode};
use kaji::conversation::message::Message;
use kaji::permission::permission_confirmation::PrincipalType;
use kaji::permission::{Permission, PermissionConfirmation};
use kaji::session::session_manager::{InterruptedTurn, SessionEvent};
use kaji::session::SessionManager;
use kaji_core::sdd::SpecDoc;
use ratatui::crossterm::cursor::Show;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use std::future::Future;
use std::io::stdout;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use theme::SpanRole;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// How often the status bar re-reads the repository. Slow enough that a
/// terminal left open costs two short `git` calls every 5 s, fast enough that
/// a commit made in another window shows up on its own.
const GIT_REFRESH_INTERVAL: Duration = Duration::from_secs(5);

/// Le rythme du volet forge : assez rapide pour que le chrono d'une lame
/// avance à l'œil, assez lent pour qu'un parent au repos ne relise pas l'état
/// des subagents en boucle.
const FORGE_REFRESH_INTERVAL: Duration = Duration::from_secs(1);

pub async fn run(
    agent: Agent,
    session_id: String,
    conversation: kaji::conversation::Conversation,
    spec: Option<SpecDoc>,
    resume: bool,
) -> Result<()> {
    let agent = Arc::new(agent);
    let header = build_header(&session_id);
    let (input_tx, input_rx) = mpsc::channel::<Event>(64);
    let gate = Arc::new(InputGate::default());
    let reader_gate = Arc::clone(&gate);
    std::thread::spawn(move || input_thread(input_tx, &reader_gate));
    let mut terminal = ratatui::init();
    let mouse = mouse_enabled();
    // Bracketed paste (item 4 ante): without it a pasted path arrives as a
    // burst of `Char` events and nothing can tell it apart from typing.
    let _ = execute!(stdout(), EnableBracketedPaste);
    if mouse {
        let _ = execute!(stdout(), EnableMouseCapture);
    }
    install_terminal_panic_hook(mouse);
    let result = event_loop(
        &mut terminal,
        &agent,
        &session_id,
        conversation,
        spec,
        header,
        input_rx,
        &gate,
        resume,
    )
    .await;
    if mouse {
        let _ = execute!(stdout(), DisableMouseCapture);
    }
    let _ = execute!(stdout(), DisableBracketedPaste);
    ratatui::restore();
    result
}

/// `ratatui::init()` already installed a panic hook that restores raw
/// mode/alt-screen, but neither mouse capture nor bracketed paste — a panic
/// while either is on would otherwise leave the user's shell eating raw
/// escape sequences after the crash. Chains onto the existing hook
/// (installed before this runs, and while still in alt-screen) rather than
/// replacing it, so both cleanups happen. The nominal disables in `run`
/// still run on the non-panic path — calling them twice is a harmless no-op.
fn install_terminal_panic_hook(mouse: bool) {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if mouse {
            let _ = execute!(stdout(), DisableMouseCapture);
        }
        let _ = execute!(stdout(), DisableBracketedPaste);
        previous(info);
    }));
}

/// `KAJI_MOUSE` kill-switch — mirrors the `condense::enabled` idiom: absent
/// or unrecognized values default to on, `0|false|FALSE|no` turns it off.
/// Off keeps the legacy line-scroll arrow behavior (`App::mouse_enabled`)
/// and skips `EnableMouseCapture`/`DisableMouseCapture` entirely so native
/// terminal text selection (Option/Shift+drag) still works.
fn mouse_enabled() -> bool {
    !std::env::var("KAJI_MOUSE")
        .map(|v| matches!(v.as_str(), "0" | "false" | "FALSE" | "no"))
        .unwrap_or(false)
}

/// Thème de démarrage : `KAJI_THEME` — `Config::get_param` lit déjà la
/// variable d'environnement avant le fichier de config, la précédence env >
/// config n'a donc pas à être refaite ici. Une valeur inconnue laisse le thème
/// par défaut (`zen`, déjà actif au lancement), jamais un lancement qui échoue.
/// L'avertissement éventuel est rendu par l'appelant après
/// `maybe_push_welcome`, sinon il rendrait le chat non vide et masquerait la
/// bannière d'accueil.
///
/// Le thème actif au lancement ne fige plus rien : les blocs pré-rendus
/// portent un rôle, résolu au draw (`ui::push_rendered_lines`).
fn apply_startup_theme() -> Option<String> {
    let requested = Config::global().get_param::<String>("KAJI_THEME").ok()?;
    let err = theme::set_active(&requested).err()?;
    let fallback = theme::resolve_theme(Some(&requested), None);
    Some(format!("{err} — {fallback} applied"))
}

/// How the answer reads on the call's own transcript line, after its outcome.
fn tool_answer_label(permission: &Permission) -> &'static str {
    match permission {
        Permission::AllowOnce => "allowed by you",
        Permission::AllowSession => "allowed by you for this session",
        Permission::AlwaysAllow => "allowed by you, always",
        Permission::DenyOnce | Permission::AlwaysDeny | Permission::Cancel => "denied by you",
    }
}

/// A session-wide or permanent grant must say what it just covered, in the
/// same form the permission list stores — "allowed" alone would hide that the
/// answer widened `cargo test -p x` into every `cargo test`. Worded as a rule,
/// never as a result, so it cannot be read as the call having run.
fn tool_grant_note(req: &ToolApprovalRequest, permission: &Permission) -> Option<String> {
    match permission {
        Permission::AllowSession => Some(format!(
            "{} rule for this session: {} may run {}",
            theme::GATE_GLYPH,
            req.tool_name,
            req.grant_label()
        )),
        Permission::AlwaysAllow => Some(format!(
            "{} rule saved for every project: {} may run {}",
            theme::GATE_GLYPH,
            req.tool_name,
            req.grant_label()
        )),
        _ => None,
    }
}

/// A delegated agent's call has no line of its own in this transcript: the
/// answer gets one, saying whose call it was.
/// What the transcript says of a denial: never that a reason was sent when
/// the provider has no way to carry it.
fn denial_label(reason_given: bool, reaches_model: bool) -> &'static str {
    match (reason_given, reaches_model) {
        (false, _) => "denied by you",
        (true, true) => "denied by you, reason sent to the model",
        (true, false) => "denied by you, reason not sent: this provider does not accept it",
    }
}

fn delegated_answer_line(req: &ToolApprovalRequest, label: &str) -> String {
    match &req.origin {
        Some(agent) => format!(
            "{} agent {agent}: {} {label}",
            theme::GATE_GLYPH,
            req.tool_name
        ),
        None => format!("{} {} {label}", theme::GATE_GLYPH, req.tool_name),
    }
}

fn answer_delegated(id: &str, permission: Permission, note: Option<String>) {
    kaji::agents::subagent_approval::answer(
        id,
        kaji::agents::subagent_approval::SubagentAnswer { permission, note },
    );
}

fn build_header(session_id: &str) -> String {
    session_id.to_string()
}

fn push_startup_welcome(app: &mut App) {
    app.push_system_lines(vec![
        vec![RoledSpan::title("welcome to kaji")],
        vec![],
        vec![RoledSpan::new(
            "Describe a task or ask a question. Enter to send.",
            SpanRole::Text,
        )],
        vec![RoledSpan::new(
            "/ commands · /help keyboard shortcuts",
            SpanRole::Dim,
        )],
        vec![RoledSpan::new(
            "@ attach a file · Ctrl+P find a file",
            SpanRole::Dim,
        )],
    ]);
}

fn budget_from_env(var: &str) -> Option<report::Budget> {
    std::env::var(var)
        .ok()
        .and_then(|v| report::parse_budget(&v))
}

/// Horloge locale lue hors boucle agent : `/cost` ne fait que relire le
/// ledger, rien n'entre dans un prompt, donc pas de seam replay à traverser.
fn now_local() -> chrono::DateTime<chrono::Local> {
    chrono::Local::now()
}

async fn cost_report(
    agent: &Agent,
    session_manager: &SessionManager,
    session_id: &str,
    view: report::CostView,
) -> Vec<RoledLine> {
    let lines = match view {
        report::CostView::Windows => cost_windows_report(agent, session_manager, session_id).await,
        report::CostView::Projection => {
            match kaji::metrics::burn(session_manager, now_local()).await {
                Ok(burn) => Ok(report::projection_lines(&burn)),
                Err(e) => Err(e),
            }
        }
        _ => {
            let window = view.window().expect("tabular views have a window");
            kaji::metrics::report(
                session_manager,
                window,
                kaji::metrics::MetricsDimension::Model,
                now_local(),
            )
            .await
            .map(|metrics| report::metrics_table_lines(view, &metrics))
        }
    };
    match lines {
        Ok(lines) => lines,
        Err(e) => vec![vec![RoledSpan::dim(format!("/cost failed: {e}"))]],
    }
}

/// The provider and model the session runs on now: after a `/model` switch
/// they are no longer the configured ones.
async fn session_model(agent: &Agent, session_id: &str) -> (String, String) {
    let config = Config::global();
    let provider = match agent.provider().await {
        Ok(provider) => provider.get_name().to_string(),
        Err(_) => config
            .get_kaji_provider()
            .unwrap_or_else(|_| "?".to_string()),
    };
    let model = match agent.model_config_for_session(session_id).await {
        Ok(model_config) => model_config.model_name,
        Err(_) => config.get_kaji_model().unwrap_or_else(|_| "?".to_string()),
    };
    (provider, model)
}

async fn cost_windows_report(
    agent: &Agent,
    session_manager: &SessionManager,
    session_id: &str,
) -> anyhow::Result<Vec<RoledLine>> {
    let (provider, model) = session_model(agent, session_id).await;
    let windows = session_manager.usage_windows(session_id).await?;
    let mut lines = report::cost_table_lines(
        &windows,
        &provider,
        &model,
        budget_from_env("KAJI_BUDGET_5H"),
        budget_from_env("KAJI_BUDGET_7J"),
    );
    if let Some(line) = report::condense_line(&kaji::context_mgmt::condense::totals()) {
        lines.push(line);
    }
    if let Ok(burn) = kaji::metrics::burn(session_manager, now_local()).await {
        lines.extend(report::budget_warning_lines(&burn.budgets));
    }
    Ok(lines)
}

/// Avertissements de budget au démarrage : un seuil déjà franchi doit se voir
/// sans que le user pense à taper `/cost`. Une seule fois, au boot, pour les
/// **quatre** lectures de `metrics::burn` — coût du jour, coût de la semaine,
/// lignes du mois, regroupement par provider — chacune bornée à sa propre
/// fenêtre (jour, semaine, mois : la semaine chevauche deux mois en fin de
/// mois) et servie par `idx_usage_ledger_created`.
async fn boot_budget_lines(session_manager: &SessionManager) -> Vec<RoledLine> {
    match kaji::metrics::burn(session_manager, now_local()).await {
        Ok(burn) => report::budget_warning_lines(&burn.budgets),
        Err(_) => Vec::new(),
    }
}

/// `working_dir` comes from the session itself — the same source the turn
/// uses (`Agent::reply` → `session.working_dir`) — never the process cwd,
/// which a resumed session may no longer be running from.
async fn context_report_lines(
    agent: &Agent,
    session_manager: &SessionManager,
    session_id: &str,
) -> Vec<RoledLine> {
    let (provider, model) = session_model(agent, session_id).await;

    let report = match session_manager.get_session(session_id, false).await {
        Ok(session) => {
            agent
                .context_report(session_id, session.working_dir.as_path())
                .await
        }
        Err(e) => Err(e),
    };

    match report {
        Ok(breakdown) => report::context_table_lines(&breakdown, &provider, &model),
        Err(e) => vec![vec![RoledSpan::dim(format!("/context failed: {e}"))]],
    }
}

/// A task the event loop waits on in its `select!`; dropping it (a newer
/// request, the loop ending) stops the task.
struct Background<T>(tokio::task::JoinHandle<T>);

impl<T> Drop for Background<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl<T: Send + 'static> Background<T> {
    fn spawn(work: impl Future<Output = T> + Send + 'static) -> Self {
        Background(tokio::spawn(work))
    }
}

/// The result of the task in `slot`; never resolves while the slot is empty,
/// so the arm that awaits it is simply idle.
async fn finished<T>(slot: &mut Option<Background<T>>) -> Result<T, tokio::task::JoinError> {
    match slot {
        Some(task) => (&mut task.0).await,
        None => std::future::pending().await,
    }
}

struct ProviderLoad {
    current: String,
    choices: modelpicker::ProviderChoices,
}

/// The providers the picker lists, with what detection found ready, the
/// session's provider marked as in use.
async fn load_providers(agent: Arc<Agent>) -> ProviderLoad {
    let current = agent
        .provider()
        .await
        .map(|provider| provider.get_name().to_string())
        .unwrap_or_default();
    let inventory = crate::commands::configure::load_inventory().await;
    let mut detection =
        crate::commands::configure::detect_providers(Config::global(), &inventory).await;
    detection.current_provider = Some(current.clone()).filter(|name| !name.is_empty());
    ProviderLoad {
        choices: modelpicker::ProviderChoices::new(&inventory.infos, detection),
        current,
    }
}

/// The models of `provider_name` for the picker: the session's own provider
/// is asked directly, any other is built first, which is where a missing key
/// shows up.
async fn load_models(
    agent: Arc<Agent>,
    provider_name: String,
    local: bool,
    current_model: Option<String>,
) -> modelpicker::ModelStage {
    let provider = match agent.provider().await {
        Ok(provider) if provider.get_name() == provider_name => Ok(provider),
        _ => kaji::providers::create(&provider_name, agent.get_extension_configs().await).await,
    };
    let provider = match provider {
        Ok(provider) => provider,
        Err(error) => {
            return modelpicker::ModelStage::Failed {
                error: model_switch::provider_not_ready(&provider_name, &error),
                provider: provider_name,
            }
        }
    };
    let list = model_switch::list_models(provider.as_ref(), model_switch::MODEL_LIST_TIMEOUT).await;
    let mut catalog = match kaji::providers::get_from_registry(&provider_name).await {
        Ok(entry) => crate::commands::configure::model_catalog(
            Config::global(),
            &provider_name,
            entry.metadata(),
            local,
            &list.names,
        ),
        Err(_) => crate::commands::configure::rows::ModelCatalog {
            default_model: String::new(),
            fast_model: None,
            known_models: Vec::new(),
            current_model: None,
            local,
            models: list
                .names
                .iter()
                .map(|name| crate::commands::configure::rows::ModelFacts::bare(name))
                .collect(),
        },
    };
    catalog.current_model = current_model;
    modelpicker::ModelStage::ready(&provider_name, list, catalog)
}

/// What Tab offers after `/model `: the models of the session's provider,
/// then every provider id.
async fn model_completion_names(agent: Arc<Agent>) -> Vec<String> {
    let mut names = match agent.provider().await {
        Ok(provider) => model_switch::known_models(provider.get_name()).await,
        Err(_) => Vec::new(),
    };
    for (metadata, _) in kaji::providers::providers().await {
        names.push(metadata.name);
    }
    let mut seen = std::collections::HashSet::new();
    names.retain(|name| seen.insert(name.clone()));
    names
}

async fn check_model_switch(
    agent: Arc<Agent>,
    session_id: String,
    request: SwitchRequest,
    listed: Option<ModelList>,
) -> Result<Prepared, String> {
    model_switch::prepare(&agent, &session_id, request, listed).await
}

/// Puts a checked switch on the session and shows the new model and its
/// context window at once; on failure the session keeps the model it had,
/// and the line says so.
async fn apply_model_switch(
    app: &mut App,
    agent: &Agent,
    session_id: &str,
    switch: &PreparedSwitch,
) {
    match model_switch::apply(agent, session_id, switch).await {
        Ok(()) => {
            app.model = switch.to_model.clone();
            app.context_limit = Some(switch.context_limit);
            app.push_system(&format!(
                "model: {} (was {}/{})",
                switch.target(),
                switch.from_provider,
                switch.from_model
            ));
        }
        Err(error) => {
            if let Ok(model_config) = agent.model_config_for_session(session_id).await {
                app.model = model_config.model_name;
            }
            app.push_error(&format!(
                "model not switched: {}; the session stays on {}/{}",
                model_switch::first_line(&error),
                switch.from_provider,
                switch.from_model
            ));
        }
    }
}

/// A switch checked while a turn runs waits for its end: the turn finishes
/// on the model it started with, and nothing is interrupted. Returns `true`
/// when the switch was applied now.
async fn offer_model_switch(
    app: &mut App,
    agent: &Agent,
    session_id: &str,
    queued: &mut Option<PreparedSwitch>,
    switch: PreparedSwitch,
) -> bool {
    for note in &switch.notes {
        app.push_system(&format!("note: {note}"));
    }
    if app.turn_active || app.turn_pending {
        if let Some(previous) = queued.as_ref() {
            app.push_system(&format!(
                "replaces the switch to {} asked earlier",
                previous.target()
            ));
        }
        app.push_system(&format!(
            "model: {} applies to the next turn",
            switch.target()
        ));
        *queued = Some(switch);
        false
    } else {
        apply_model_switch(app, agent, session_id, &switch).await;
        true
    }
}

/// What the event loop does with the outcome of a switch check. Returns
/// `true` when the switch was applied now.
async fn take_checked_switch(
    app: &mut App,
    agent: &Agent,
    session_id: &str,
    queued: &mut Option<PreparedSwitch>,
    checked: Result<Result<Prepared, String>, tokio::task::JoinError>,
) -> bool {
    match checked {
        Ok(Ok(Prepared::Switch(switch))) => {
            offer_model_switch(app, agent, session_id, queued, *switch).await
        }
        Ok(Ok(Prepared::Unchanged(message))) => {
            app.push_system(&message);
            false
        }
        Ok(Err(refusal)) => {
            app.push_error(&format!("model not switched: {refusal}"));
            false
        }
        Err(error) => {
            app.push_error(&format!(
                "model not switched: the check stopped ({error}); the session keeps its model"
            ));
            false
        }
    }
}

/// The switch waiting for the end of the turn, applied now that the turn is
/// over. Returns `true` when there was one.
async fn apply_queued_switch(
    app: &mut App,
    agent: &Agent,
    session_id: &str,
    queued: &mut Option<PreparedSwitch>,
) -> bool {
    let Some(switch) = queued.take() else {
        return false;
    };
    apply_model_switch(app, agent, session_id, &switch).await;
    true
}

/// After a switch: the status bar reads the session again, and Tab offers
/// the models of the new provider.
fn refresh_after_switch(
    app: &mut App,
    agent: &Arc<Agent>,
    status_generation: &mut u64,
    status_pending: &mut Option<StatusRead>,
    completions: &mut Option<Background<Vec<String>>>,
) {
    *status_generation = status_generation.wrapping_add(1);
    app.context_refreshing = true;
    *status_pending = None;
    *completions = Some(Background::spawn(model_completion_names(Arc::clone(agent))));
}

struct StatusSnapshot {
    model: Option<String>,
    context: Option<(usize, Option<usize>)>,
}

struct StatusRead(tokio::task::JoinHandle<StatusSnapshot>);

impl Drop for StatusRead {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn status_read(agent: &Arc<Agent>, session_id: &str) -> StatusRead {
    let agent = Arc::clone(agent);
    let session_id = session_id.to_string();
    StatusRead(tokio::spawn(async move {
        tokio::time::timeout(Duration::from_secs(15), async {
            let manager = SessionManager::instance();
            let config = agent.model_config_for_session(&session_id).await.ok();
            let context = tokio::time::timeout(Duration::from_secs(10), async {
                let session = manager.get_session(&session_id, false).await.ok()?;
                agent
                    .context_report(&session_id, &session.working_dir)
                    .await
                    .ok()
            })
            .await
            .ok()
            .flatten();
            StatusSnapshot {
                model: config.as_ref().map(|config| config.model_name.clone()),
                context: context.map(|report| statusbar::status_context(&report)),
            }
        })
        .await
        .unwrap_or(StatusSnapshot {
            model: None,
            context: None,
        })
    }))
}

/// The cascade state the status bar shows from the start: none while
/// KAJI_CASCADE is unset.
fn startup_cascade_state(config: &Config) -> Option<&'static str> {
    use kaji::agents::cascade::{cascade_problem, configured_setting, CascadeSetting};
    config
        .get_param::<serde_json::Value>("KAJI_CASCADE")
        .ok()
        .filter(|value| !value.is_null())?;
    match configured_setting(config).0 {
        CascadeSetting::Auto if cascade_problem(config).is_none() => Some("cascade on"),
        _ => Some("cascade off"),
    }
}

fn apply_status_snapshot(app: &mut App, snapshot: StatusSnapshot) {
    if let Some(model) = snapshot.model {
        app.model = model;
    }
    app.context_refreshing = false;
    app.context_used = snapshot.context.map(|context| context.0);
    app.context_limit = snapshot.context.and_then(|context| context.1);
}

fn apply_usage_snapshot(
    app: &mut App,
    usage: Option<kaji::session::session_manager::SessionUsageTotals>,
) {
    app.usage_refreshing = false;
    if let Some(usage) = usage {
        app.tokens_total_in = i64::from(usage.accumulated_usage.input_tokens.unwrap_or(0));
        app.tokens_total_out = i64::from(usage.accumulated_usage.output_tokens.unwrap_or(0));
        app.cost_total = usage.accumulated_cost;
        app.cost_partial = usage.unpriced_entries > 0 || usage.coverage_unknown;
        app.usage_ready = true;
    } else {
        app.usage_ready = false;
        app.cost_total = None;
    }
}

struct LedgerRefresh {
    dirty: bool,
    generation: u64,
    next: tokio::time::Instant,
}

impl LedgerRefresh {
    fn new() -> Self {
        Self {
            dirty: true,
            generation: 0,
            next: tokio::time::Instant::now(),
        }
    }
    fn request(&mut self) {
        self.dirty = true;
    }
    fn ready(&self, now: tokio::time::Instant, inflight: bool) -> bool {
        self.dirty && !inflight && now >= self.next
    }
    fn started(&mut self, generation: u64, now: tokio::time::Instant) {
        self.generation = generation;
        self.dirty = false;
        self.next = now + Duration::from_millis(750);
    }
    fn accept(&mut self, generation: u64) -> bool {
        if self.generation == generation {
            true
        } else {
            self.dirty = true;
            false
        }
    }
}

struct UsageRead(
    tokio::task::JoinHandle<Option<kaji::session::session_manager::SessionUsageTotals>>,
);
impl Drop for UsageRead {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn usage_read(session_id: &str) -> UsageRead {
    let session_id = session_id.to_string();
    UsageRead(tokio::spawn(async move {
        tokio::time::timeout(
            Duration::from_secs(2),
            SessionManager::instance().get_session_usage_totals(&session_id),
        )
        .await
        .ok()
        .and_then(Result::ok)
    }))
}

fn docker_failure_summary(stderr: &str) -> &'static str {
    if stderr.contains("colima")
        && (stderr.contains("no such file")
            || stderr.contains("Cannot connect")
            || stderr.contains("failed to connect"))
    {
        "Docker unavailable · check Colima · /docker details"
    } else {
        "Docker unavailable · check the selected daemon · /docker details"
    }
}

struct DockerOutput {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    success: bool,
    truncated: bool,
}

struct DockerChild(tokio::process::Child);
impl Drop for DockerChild {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.0.id() {
            kaji::subprocess::kill_process_group(pid);
        }
        let _ = self.0.start_kill();
    }
}

async fn read_docker_pipe(
    reader: impl tokio::io::AsyncRead + Unpin,
) -> std::io::Result<(Vec<u8>, bool)> {
    use tokio::io::AsyncReadExt;
    const LIMIT: usize = 64 * 1024;
    let mut bytes = Vec::new();
    reader
        .take((LIMIT + 1) as u64)
        .read_to_end(&mut bytes)
        .await?;
    let truncated = bytes.len() > LIMIT;
    bytes.truncate(LIMIT);
    Ok((bytes, truncated))
}

async fn docker_output_command(
    command: &mut tokio::process::Command,
) -> std::io::Result<DockerOutput> {
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    let mut child = DockerChild(command.spawn()?);
    let stdout = child.0.stdout.take().expect("stdout piped");
    let stderr = child.0.stderr.take().expect("stderr piped");
    let mut stdout = Box::pin(read_docker_pipe(stdout));
    let mut stderr = Box::pin(read_docker_pipe(stderr));
    let (out, err, truncated) = tokio::select! {
        result = &mut stdout => {
            let (out, truncated) = result?;
            if truncated { (out, Vec::new(), true) } else {
                let (err, truncated) = stderr.await?;
                (out, err, truncated)
            }
        }
        result = &mut stderr => {
            let (err, truncated) = result?;
            if truncated { (Vec::new(), err, true) } else {
                let (out, truncated) = stdout.await?;
                (out, err, truncated)
            }
        }
    };
    let success = if truncated {
        false
    } else {
        child.0.wait().await?.success()
    };
    Ok(DockerOutput {
        stdout: out,
        stderr: err,
        success,
        truncated,
    })
}

async fn docker_output() -> std::io::Result<DockerOutput> {
    let mut command = tokio::process::Command::new("docker");
    command.args([
        "ps",
        "--format",
        "{{.Names}}\t{{.Image}}\t{{.Status}}\t{{.Ports}}",
    ]);
    docker_output_command(&mut command).await
}

async fn docker_report(details: bool) -> Vec<RoledLine> {
    let output = tokio::time::timeout(Duration::from_secs(3), docker_output()).await;
    match output {
        Ok(Ok(out)) if out.success => {
            report::docker_table_lines(&String::from_utf8_lossy(&out.stdout))
        }
        Ok(Ok(out)) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let mut lines = vec![vec![RoledSpan::dim(if out.truncated {
                "Docker output exceeded the 64 KiB preview limit · /docker details"
            } else {
                docker_failure_summary(&stderr)
            })]];
            if details {
                lines.push(vec![RoledSpan::text(
                    "Check docker context show and your daemon status; start it only if needed.",
                )]);
                for line in stderr.lines().take(12) {
                    lines.push(vec![RoledSpan::dim(ui::sanitize_for_display(line))]);
                }
            }
            lines
        }
        Ok(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            vec![vec![RoledSpan::dim(
                "Docker unavailable · docker command not installed",
            )]]
        }
        Ok(Err(_)) => vec![vec![RoledSpan::dim(
            "Docker unavailable · unable to run docker · /docker details",
        )]],
        Err(_) => vec![vec![RoledSpan::dim(
            "Docker check timed out after 3s · check the daemon · /docker details",
        )]],
    }
}

struct DockerRead(tokio::task::JoinHandle<Vec<RoledLine>>);
impl Drop for DockerRead {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Builds the `/checkpoints` listing from the session's full event log —
/// pure (no `SessionManager`) so the formatting is unit-testable on its own,
/// mirroring `interrupted_turn_line`. Each line carries the
/// `checkpoint_id` — it is the handle `/restore <id>` takes, so a listing
/// without it would make restore un-typable. Pre-restore snapshots
/// (`captured: "pre_restore"`, journaled by `restore_checkpoint`) are marked
/// as such to distinguish them from the per-turn ones. The payload carries
/// no prompt text, so the preview prefers the sibling `turn_start` event's
/// `query_preview` (same `turn_seq`) — falling back to the checkpoint's own
/// `boundary_message_id`, then a placeholder, if that event is missing
/// (e.g. an old/replayed log).
fn checkpoints_lines(events: &[SessionEvent]) -> Vec<RoledLine> {
    events
        .iter()
        .filter(|event| event.kind == "checkpoint")
        .filter_map(|checkpoint| {
            let payload: serde_json::Value = serde_json::from_str(&checkpoint.payload_json).ok()?;
            let id = payload
                .get("checkpoint_id")
                .and_then(|v| v.as_str())
                .unwrap_or("?")
                .to_string();
            let marker = if payload.get("captured").and_then(|v| v.as_str()) == Some("pre_restore")
            {
                " · pre-restore"
            } else {
                ""
            };
            let preview = events
                .iter()
                .find(|event| event.kind == "turn_start" && event.turn_seq == checkpoint.turn_seq)
                .and_then(|turn_start| {
                    serde_json::from_str::<serde_json::Value>(&turn_start.payload_json).ok()
                })
                .and_then(|v| {
                    v.get("query_preview")
                        .and_then(|q| q.as_str())
                        .map(str::to_string)
                })
                .or_else(|| {
                    payload
                        .get("boundary_message_id")
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                })
                .unwrap_or_else(|| "(no preview)".to_string());
            let preview = crate::tui::ui::sanitize_for_display(&preview);
            Some(vec![RoledSpan::system(format!(
                "turn {} · {id}{marker} · {preview}",
                checkpoint.turn_seq
            ))])
        })
        .collect()
}

/// Drives the coupled restore (the session project's tree + this session's
/// conversation) through to completion on the store the caller already has.
///
/// `store` is the agent's own wired store (`Agent::checkpoint_store`, pinned
/// to `session.working_dir`) — never one derived here from
/// `std::env::current_dir()`: a resumed session may run from a different
/// directory, and a cwd-derived store keys a different on-disk store than
/// the one holding this session's snapshots. See
/// `perform_restore_uses_the_passed_store_not_the_process_cwd`.
///
/// `restore_checkpoint` is itself `async` and does its blocking git I/O via
/// `tokio::task::block_in_place` internally (requires the multi-thread
/// runtime `main.rs` builds — see `Builder::new_multi_thread`), so this just
/// awaits it directly on `event_loop`'s existing runtime; no extra
/// `spawn`/`block_in_place` wrapping needed here.
async fn perform_restore(
    store: &CheckpointStore,
    session_manager: &SessionManager,
    session_id: &str,
    checkpoint_id: &str,
) -> Result<RestoreOutcome> {
    restore_checkpoint(
        store,
        session_manager,
        session_id,
        &CheckpointId(checkpoint_id.to_string()),
    )
    .await
}

/// Hand-off of stdin between the input thread and an external editor, which
/// needs the terminal whole: both would otherwise read the same keystrokes,
/// and crossterm's reader would consume the ones meant for vim.
///
/// The reader is the only writer of `parked`, the loop the only writer of
/// `suspended` — the confirmation is what tells the loop the reader is out of
/// the way, rather than assuming it after a sleep.
#[derive(Debug, Default)]
struct InputGate {
    suspended: AtomicBool,
    parked: AtomicBool,
}

/// How long a parked reader sleeps before looking at the gate again.
const GATE_PARK_SLEEP: Duration = Duration::from_millis(20);
/// The loop's own beat while it waits for that confirmation, and how long it
/// waits at all before starting the editor anyway.
const GATE_POLL: Duration = Duration::from_millis(5);
const GATE_PARK_TIMEOUT: Duration = Duration::from_millis(500);

impl InputGate {
    /// Called by the reader before every poll: `true` means stdin is off
    /// limits until further notice.
    fn park_if_suspended(&self) -> bool {
        if self.suspended.load(Ordering::Acquire) {
            self.parked.store(true, Ordering::Release);
            std::thread::sleep(GATE_PARK_SLEEP);
            true
        } else {
            self.parked.store(false, Ordering::Release);
            false
        }
    }

    /// Asks the reader for stdin and waits for it to confirm. `false` when it
    /// never did within [`GATE_PARK_TIMEOUT`]: the editor still runs — a
    /// reader that can't be reached is not a reason to refuse an edit, and it
    /// polls with a 50 ms timeout, so it is about to see the flag anyway.
    fn suspend(&self) -> bool {
        self.suspended.store(true, Ordering::Release);
        let deadline = std::time::Instant::now() + GATE_PARK_TIMEOUT;
        while std::time::Instant::now() < deadline {
            if self.parked.load(Ordering::Acquire) {
                return true;
            }
            std::thread::sleep(GATE_POLL);
        }
        false
    }

    fn resume(&self) {
        self.suspended.store(false, Ordering::Release);
    }
}

fn input_thread(tx: mpsc::Sender<Event>, gate: &InputGate) {
    loop {
        if gate.park_if_suspended() {
            if tx.is_closed() {
                return;
            }
            continue;
        }
        match event::poll(Duration::from_millis(50)) {
            Ok(true) => {
                let Ok(ev) = event::read() else { return };
                if tx.blocking_send(ev).is_err() {
                    return;
                }
            }
            Ok(false) => {
                if tx.is_closed() {
                    return;
                }
            }
            Err(_) => return,
        }
    }
}

/// Éditeur de démarrage : `KAJI_EDITOR` — comme pour le thème, `get_param` lit
/// déjà la variable d'environnement avant le fichier de config, la précédence
/// env > config n'a donc pas à être refaite ici.
fn startup_editors() -> editors::EditorState {
    editors::EditorState::from_env(Config::global().get_param::<String>("KAJI_EDITOR").ok())
}

/// `KAJI_EDIT_MODE` — même précédence env > config que le thème et
/// l'éditeur. Une valeur inconnue ne bloque jamais le lancement : `auto`
/// s'applique, et l'avertissement est rendu par l'appelant après
/// `maybe_push_welcome` — même contrainte d'ordre que `apply_startup_theme`.
fn startup_edit_mode() -> (editors::EditMode, Option<String>) {
    match Config::global().get_param::<String>("KAJI_EDIT_MODE") {
        Ok(value) => match editors::EditMode::parse(&value) {
            Some(mode) => (mode, None),
            None => (
                editors::EditMode::Auto,
                Some(format!("invalid KAJI_EDIT_MODE ({value}) — auto applied")),
            ),
        },
        Err(_) => (editors::EditMode::Auto, None),
    }
}

/// `KAJI_ICONS` — même précédence env > config que `KAJI_EDIT_MODE`. Une
/// valeur inconnue ne bloque jamais le lancement : les icônes s'appliquent,
/// et l'avertissement est rendu par l'appelant après `maybe_push_welcome`.
fn startup_icons() -> (icons::IconSet, Option<String>) {
    let value = Config::global().get_param::<String>("KAJI_ICONS").ok();
    icons::resolve(value.as_deref())
}

/// Ce que kaji voit de son terminal hôte — lu une fois au démarrage, jamais
/// relu : ces variables ne changent pas en cours de session.
fn launch_context(working_dir: &Path) -> editors::LaunchContext {
    editors::LaunchContext {
        nvim: std::env::var("NVIM").ok(),
        zellij: std::env::var_os("ZELLIJ").is_some(),
        tmux: std::env::var_os("TMUX").is_some(),
        cwd: working_dir.to_path_buf(),
    }
}

/// Un mode forcé (`remote`/`pane`/`gui`) qui ne peut pas s'appliquer dans le
/// contexte courant retombe sur `Suspend` à l'intérieur même de
/// `editors::plan` — sa signature pure n'a pas de place pour l'expliquer.
/// `auto`/`suspend` qui atterrissent sur `Suspend` sont le cas ordinaire et
/// restent silencieux.
fn edit_mode_fallback_note(mode: editors::EditMode, launch: &editors::Launch) -> Option<String> {
    if !matches!(launch, editors::Launch::Suspend(_)) {
        return None;
    }
    let reason = match mode {
        editors::EditMode::Remote => "$NVIM missing or editor is not nvim",
        editors::EditMode::Pane => "neither Zellij nor tmux detected",
        editors::EditMode::Gui => "editor is not graphical",
        editors::EditMode::Auto | editors::EditMode::Suspend => return None,
    };
    Some(format!(
        "mode {} indisponible ({reason}) — suspend",
        mode.as_str()
    ))
}

fn launch_spawn_failure(launch: &editors::Launch, editor: &editors::Editor, err: &str) -> String {
    format!(
        "{}: failed ({err}) — fall back to $EDITOR?",
        editors::launch_label(launch, editor)
    )
}

fn editor_not_found(program: &str) -> String {
    format!("editor not found: {program} — set $EDITOR or use /editor to pick one")
}

/// Suspends the TUI, hands the terminal to the user's editor, takes it back:
/// the lazygit/yazi bargain, kaji doesn't grow an editor of its own.
///
/// `Ok(None)` = the editor ran and exited cleanly, `Ok(Some(note))` = it ran
/// and said something (non-zero code), `Err(note)` = it never started. Every
/// step of the return path runs whatever the child did, so a missing `$EDITOR`
/// can't leave the shell in raw mode outside the alternate screen with a
/// parked reader.
fn edit_file(
    terminal: &mut ratatui::DefaultTerminal,
    gate: &InputGate,
    mouse: bool,
    editor: &editors::Editor,
    path: &Path,
    line: Option<usize>,
    working_dir: &Path,
) -> std::result::Result<Option<String>, String> {
    gate.suspend();
    leave_terminal(mouse);
    let status = std::process::Command::new(&editor.program)
        .args(editor.argv(path, line))
        .current_dir(working_dir)
        .status();
    enter_terminal(mouse);
    let _ = terminal.clear();
    gate.resume();
    match status {
        Ok(status) if status.success() => Ok(None),
        Ok(status) => Ok(Some(match status.code() {
            Some(code) => format!("editor: exit code {code}"),
            None => "editor: interrupted".to_string(),
        })),
        Err(_) => Err(editor_not_found(&editor.program)),
    }
}

/// Flux au vide, `spawn()` seul : ni la sortie ni le code de retour d'un
/// lancement non bloquant n'intéressent kaji. Un `NotFound` garde l'indice
/// actionnable de `editor_not_found` (le programme en tête d'argv est bien
/// celui qui manque) ; les autres erreurs remontent telles quelles.
fn spawn_child(
    argv: &[String],
    working_dir: &Path,
) -> std::result::Result<std::process::Child, String> {
    let [program, args @ ..] = argv else {
        return Err("empty command".to_string());
    };
    std::process::Command::new(program)
        .args(args)
        .current_dir(working_dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => editor_not_found(program),
            _ => e.to_string(),
        })
}

/// Un lancement `Detached`/`Pane` n'a pas besoin du terminal : on le lance et
/// on le laisse vivre — ni suspension, ni attente. Un fil à part attend le
/// lanceur, qui rend la main aussitôt : sans ce `wait`, chaque édition
/// laisserait un zombie jusqu'à la fin de la session.
fn spawn_launch(argv: &[String], working_dir: &Path) -> std::result::Result<(), String> {
    let mut child = spawn_child(argv, working_dir)?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

/// `Remote` fait deux allers au serveur nvim hôte à la suite : `--remote-tab`
/// (ouvre le fichier), puis — seulement si une ligne est demandée —
/// `--remote-send` (saute dessus une fois le tab en place, `remote.txt` ne
/// supportant pas `+{cmd}` sur `--remote-tab`). `open` doit avoir fini avant
/// que `goto` ait un sens, mais rien de tout ça ne doit geler la boucle
/// d'événements : les deux tournent dans le même fil moissonneur, comme
/// `spawn_launch`. Seul l'échec du premier `spawn()` (celui d'`open`, encore
/// sur ce fil) remonte à l'appelant — celui de `goto`, plus tard sur le fil
/// à part, n'a pas de canal de retour vers le chat.
fn spawn_remote(
    open: &[String],
    goto: Option<&[String]>,
    working_dir: &Path,
) -> std::result::Result<(), String> {
    let mut open_child = spawn_child(open, working_dir)?;
    let goto = goto.map(<[String]>::to_vec);
    let working_dir = working_dir.to_path_buf();
    std::thread::spawn(move || {
        let _ = open_child.wait();
        if let Some(goto) = goto {
            if let Ok(mut goto_child) = spawn_child(&goto, &working_dir) {
                let _ = goto_child.wait();
            }
        }
    });
    Ok(())
}

/// Le chemin `Suspend` (T18), tiré en commun par ses deux appelants : le
/// lancement ordinaire, et le repli d'un spawn non bloquant en échec quand
/// aucun tour n'est actif.
fn run_suspend_edit(
    terminal: &mut ratatui::DefaultTerminal,
    gate: &InputGate,
    app: &mut App,
    editor: &editors::Editor,
    path: &Path,
    line: Option<usize>,
    working_dir: &Path,
) {
    let shown = path.strip_prefix(working_dir).unwrap_or(path);
    let mouse = app.mouse_enabled;
    match tokio::task::block_in_place(|| {
        edit_file(terminal, gate, mouse, editor, path, line, working_dir)
    }) {
        Ok(note) => {
            if let Some(note) = note {
                app.push_system(&note);
            }
            app.on_file_edited(path);
            app.push_system(&format!(
                "{} {} edited",
                theme::VIEWER_GLYPH,
                shown.display()
            ));
        }
        Err(note) => app.push_system(&note),
    }
}

/// Mirrors exactly what `run` turned on, in reverse — anything left on here
/// is an escape sequence the editor would have to make sense of.
fn leave_terminal(mouse: bool) {
    if mouse {
        let _ = execute!(stdout(), DisableMouseCapture);
    }
    let _ = execute!(stdout(), DisableBracketedPaste);
    let _ = disable_raw_mode();
    let _ = execute!(stdout(), LeaveAlternateScreen, Show);
}

fn enter_terminal(mouse: bool) {
    let _ = enable_raw_mode();
    let _ = execute!(stdout(), EnterAlternateScreen, EnableBracketedPaste);
    if mouse {
        let _ = execute!(stdout(), EnableMouseCapture);
    }
}

/// Every relative path the TUI resolves — @-mention index, pasted paths, the
/// `write` preview of the approval modal — must share the base the tools
/// themselves write against (`Agent::reply` → `session.working_dir`). A resumed
/// session only *proposes* the chdir (`session/builder.rs`), so the process cwd
/// is a different tree as soon as the user declines; it stays the fallback for
/// a session that can't be read.
/// `checkpoints désactivés — <raison>` when `wire_checkpoint_store` declined
/// to snapshot this session's working directory (see
/// `kaji::checkpoint::eligibility`), `None` otherwise. An absent store with no
/// reason stays silent: that is the ordinary shape of every non-TUI caller,
/// not a refusal that needs explaining.
fn checkpoints_disabled_line(has_store: bool, reason: Option<&str>) -> Option<String> {
    if has_store {
        return None;
    }
    reason.map(|reason| format!("checkpoints disabled — {reason}"))
}

/// L'usage ledger par session d'agent, tel que le mission-control le lit. La
/// fenêtre glisse sur sept jours plutôt que sur le mois calendaire : une lame
/// lancée hier soir et encore vivante ne doit pas perdre ses lignes à minuit.
/// Un ledger illisible rend une carte muette (`炭 —`), jamais un zéro.
async fn agent_usage(
    session_manager: &SessionManager,
) -> std::collections::HashMap<String, missioncontrol::AgentUsage> {
    let Ok(report) = kaji::metrics::report(
        session_manager,
        kaji::metrics::MetricsWindow::Last7d,
        kaji::metrics::MetricsDimension::Session,
        now_local(),
    )
    .await
    else {
        return std::collections::HashMap::new();
    };
    report
        .rows
        .into_iter()
        .map(|row| {
            (
                row.key,
                missioncontrol::AgentUsage {
                    input: row.input_tokens,
                    output: row.output_tokens,
                    cache_read: row.cache_read_tokens,
                    cost: row.cost,
                },
            )
        })
        .collect()
}

/// Le fil vivant de la lame dont la fiche est ouverte, lu sur sa session.
///
/// L'id d'une tâche déléguée **est** l'id de sa session
/// (`SummonClient::handle_async_delegate`), et le sous-agent y persiste ses
/// messages au fil de son tour : la fiche montre donc ce que la lame vient de
/// faire, pas ce que la dernière notification a eu le temps de dire. Une
/// session illisible rend `None` — la fiche retombe alors sur ce que le
/// snapshot et les notifications savent.
async fn forge_thread(session_manager: &SessionManager, id: &str) -> Option<app::ForgeThread> {
    let session = session_manager.get_session(id, true).await.ok()?;
    let conversation = session.conversation.as_ref()?;
    let tokens = i64::from(session.accumulated_usage.total_tokens.unwrap_or(0));
    Some(app::forge_thread(id, conversation, tokens))
}

/// Reads the session's background processes into `/ps` and the status bar,
/// announces the ones that ended, and feeds an open tail. Developer reads:
/// the model's read cursor stays where its own calls left it.
pub async fn refresh_procs(app: &mut App, agent: &Agent, session_id: &str) {
    let notices = app
        .procs
        .apply_snapshot(agent.process_snapshot(session_id).await);
    for notice in notices {
        app.push_action_notice(&notice);
    }
    if let Some((id, since)) = app.procs.tail_request() {
        if let Some(output) = agent
            .process_output(session_id, &id, since, procs::TAIL_KEEP)
            .await
        {
            app.procs.apply_output(&id, output);
        }
    }
}

/// The developer's stop from `/ps`. It is asked outside any tool call, so
/// nothing is journaled or judged as the model's; the model reads "stopped by
/// the user" in the process state, and the beat announces the end once the
/// group is gone.
pub async fn stop_proc(app: &mut App, agent: &Agent, session_id: &str, id: &str) {
    if !agent.stop_process(session_id, id).await {
        app.push_action_notice(&format!("process {id} had already exited"));
    }
    refresh_procs(app, agent, session_id).await;
}

/// Le run que la session TUI pilote : son `WorkflowHandle` — la seule prise
/// sur les gates, les pauses et les annulations d'agents — et la tâche qui
/// déroule le DAG.
///
/// Le workflow tourne sur la session **courante**, pas sur une session cachée
/// comme `kaji workflow run` : c'est ce qui met ses events v2 dans le journal
/// que l'utilisateur rejoue, et ce qui donne au mission-control autre chose
/// que ses summons libres à montrer. Corollaire : une session ne porte qu'un
/// workflow (`claim_exclusive_turn_start`), et un second `/workflow` est
/// refusé par le recorder avec son propre message.
struct LiveWorkflow {
    handle: kaji::workflow::WorkflowHandle,
    run: tokio::task::JoinHandle<Result<kaji::workflow::WorkflowState>>,
}

/// Ouvre le journal du workflow sur la session courante, puis lance son DAG.
/// La spec est lue et validée **avant** toute écriture : un YAML illisible ne
/// laisse pas un tour d'orchestration ouvert derrière lui.
async fn start_workflow(
    session_id: &str,
    working_dir: &Path,
    path: &Path,
) -> Result<(LiveWorkflow, String)> {
    let yaml = std::fs::read_to_string(path)
        .with_context(|| format!("spec \"{}\" unreadable", path.display()))?;
    let spec = kaji_core::workflow::WorkflowSpec::from_yaml(&yaml)
        .with_context(|| format!("spec \"{}\" invalid", path.display()))?;
    let name = spec.name.clone();

    let session_manager = Arc::new(SessionManager::instance());
    let recorder = kaji::workflow::events::WorkflowRecorder::open(
        Arc::clone(&session_manager),
        session_id.to_string(),
        &name,
    )
    .await?;
    let executor = kaji::workflow::WorkflowExecutor::new(
        spec,
        Arc::new(kaji::workflow::SubagentRunner::new(session_manager)),
        recorder,
        session_id.to_string(),
        working_dir.to_path_buf(),
    )?;
    let handle = executor.handle();
    Ok((
        LiveWorkflow {
            handle,
            run: tokio::spawn(executor.run()),
        },
        name,
    ))
}

/// Ferme le workflow que la session pilotait avant de rendre la main.
///
/// Quitter la TUI droppait son `JoinHandle` : la tâche restait détachée, le
/// DAG n'était pas annulé et le tour d'orchestration ne se refermait jamais —
/// ni `workflow_done`, ni `turn_end`. La session gardait alors son `turn_start`
/// exclusif (un second `/workflow` s'y heurtait) et son journal était tronqué,
/// donc refusé au rejeu. La sortie annule et attend, comme `kaji workflow run`
/// le fait sur Ctrl+C, avec la grâce de fermeture de l'exécuteur — plus longue
/// que sa grâce d'annulation d'agent, qu'elle doit couvrir.
async fn shutdown_workflow(live: LiveWorkflow) {
    live.handle.cancel().await;
    if tokio::time::timeout(kaji::workflow::SHUTDOWN_GRACE, live.run)
        .await
        .is_err()
    {
        tracing::warn!(
            "workflow still in flight after the cancellation grace period — session left without it"
        );
    }
}

/// Le verdict d'un run tel que la bannière du mission-control le lit :
/// `WorkflowOutcome::label` s'arrête à `failed`, on veut aussi la cause.
fn workflow_outcome_line(state: &kaji::workflow::WorkflowState) -> String {
    let outcome = match state.outcome() {
        kaji::workflow::WorkflowOutcome::Done => "done".to_string(),
        kaji::workflow::WorkflowOutcome::Cancelled => "cancelled".to_string(),
        kaji::workflow::WorkflowOutcome::Failed(kaji::workflow::FailureCause::Budget(limit)) => {
            format!("failed: budget {} exceeded", limit.field())
        }
        kaji::workflow::WorkflowOutcome::Failed(kaji::workflow::FailureCause::Error(error)) => {
            format!("failed: {error}")
        }
    };
    format!("workflow \"{}\" {outcome}", state.workflow)
}

/// Un run qui n'a pas pu partir, ou qui est mort en route. Deux helpers là où
/// deux `format!` en ligne suffiraient : la bannière est la surface anglophone
/// du produit, et un littéral posé au fil du code échappe à toute relecture —
/// nommé, il se teste.
fn workflow_failure_line(error: &str) -> String {
    format!("workflow failed: {error}")
}

/// Le join de la tâche de fond a lâché : le workflow n'a pas rendu de verdict,
/// il a été coupé.
fn workflow_interrupted_line(error: &str) -> String {
    format!("workflow interrupted: {error}")
}

async fn session_working_dir(session_manager: &SessionManager, session_id: &str) -> PathBuf {
    match session_manager.get_session(session_id, false).await {
        Ok(session) => session.working_dir,
        Err(_) => std::env::current_dir().unwrap_or_default(),
    }
}

type TurnStream<'a> = BoxStream<'a, anyhow::Result<AgentEvent>>;

type AgentSetup<'a> = Pin<Box<dyn Future<Output = anyhow::Result<TurnStream<'a>>> + 'a>>;

enum Pending<'a> {
    Attachments(Pin<Box<dyn Future<Output = Result<mentions::MentionExpansion>> + Send>>),
    Agent(AgentSetup<'a>),
    /// Finished while the event loop was writing to the session store.
    Ready(Option<Result<PreparedTurn<'a>>>),
}

enum PreparedTurn<'a> {
    Attachments(mentions::MentionExpansion),
    Agent(TurnStream<'a>),
}

impl<'a> Pending<'a> {
    async fn next(&mut self) -> Result<PreparedTurn<'a>> {
        match self {
            Self::Attachments(future) => future.await.map(PreparedTurn::Attachments),
            Self::Agent(future) => future.await.map(PreparedTurn::Agent),
            Self::Ready(prepared) => prepared
                .take()
                .unwrap_or_else(|| Err(anyhow::anyhow!("the turn setup was already consumed"))),
        }
    }

    async fn alongside<F: Future>(&mut self, work: F) -> F::Output {
        tokio::pin!(work);
        if !matches!(self, Self::Ready(_)) {
            let prepared = tokio::select! {
                biased;
                output = &mut work => return output,
                prepared = self.next() => prepared,
            };
            *self = Self::Ready(Some(prepared));
        }
        work.await
    }
}

async fn next_turn_event(turn: &mut Option<LiveTurn<'_>>) -> Option<anyhow::Result<AgentEvent>> {
    match turn {
        Some(stream) => stream.next().await,
        None => std::future::pending().await,
    }
}

/// Runs a session-store write of the event loop while the turn being set up or
/// streamed keeps being polled. The loop polls the turn only from its own
/// `select!`, so the turn can be suspended inside a store transaction while an
/// arm writes; without this the write would wait out that transaction's lock
/// (the 30 s busy timeout) with the whole interface frozen.
async fn alongside_turn<'a, F: Future>(
    turn: &mut Option<LiveTurn<'a>>,
    pending: &mut Option<Pending<'a>>,
    work: F,
) -> F::Output {
    match (turn, pending) {
        (Some(turn), _) => turn.alongside(work).await,
        (None, Some(pending)) => pending.alongside(work).await,
        (None, None) => work.await,
    }
}

#[allow(clippy::too_many_arguments)]
async fn event_loop(
    terminal: &mut ratatui::DefaultTerminal,
    agent: &Arc<Agent>,
    session_id: &str,
    conversation: kaji::conversation::Conversation,
    spec: Option<SpecDoc>,
    header: String,
    mut input_rx: mpsc::Receiver<Event>,
    gate: &InputGate,
    resume: bool,
) -> Result<()> {
    let mut app = App::new(spec);
    app.header = header;
    app.model = tokio::time::timeout(
        Duration::from_secs(2),
        agent.model_config_for_session(session_id),
    )
    .await
    .ok()
    .and_then(Result::ok)
    .map(|config| config.model_name)
    .unwrap_or_else(|| "?".to_string());
    app.mouse_enabled = mouse_enabled();
    app.kaji_mode = agent.kaji_mode().await;
    app.mode_lock = agent.config.mode_lock.clone();
    if let Some(problem) = Config::global().kaji_mode_problem() {
        app.push_system(&problem);
    }
    if let Some(problem) = kaji::agents::cascade::cascade_problem(Config::global()) {
        app.push_system(&problem);
    }
    app.cascade = startup_cascade_state(Config::global());
    let session_manager = SessionManager::instance();
    let working_dir = session_working_dir(&session_manager, session_id).await;
    app.set_working_dir(working_dir.clone());
    app.editors = startup_editors();
    let (edit_mode, edit_mode_warning) = startup_edit_mode();
    app.edit_mode = edit_mode;
    let (icons, icons_warning) = startup_icons();
    app.icons = icons;
    app.ascii_glyphs = chrome::ascii_glyphs_requested(std::env::var_os("KAJI_GLYPHS").as_deref());
    app.suggestions_enabled = Config::global()
        .get_param::<bool>("KAJI_SUGGESTIONS")
        .unwrap_or(false);
    app.launch_ctx = launch_context(&working_dir);
    app.request_git_refresh();
    theme::set_no_color(theme::no_color_requested(
        std::env::var_os("NO_COLOR").as_deref(),
    ));
    let theme_warning = apply_startup_theme();
    seed_chat(&mut app, &conversation);
    maybe_push_welcome(&mut app);
    if let Some(warning) = theme_warning {
        app.push_system(&warning);
    }
    if let Some(warning) = edit_mode_warning {
        app.push_system(&warning);
    }
    if let Some(warning) = icons_warning {
        app.push_system(&warning);
    }
    let disabled_checkpoints = checkpoints_disabled_line(
        agent.checkpoint_store().is_some(),
        agent.checkpoint_disabled_reason(),
    );
    if let Some(line) = &disabled_checkpoints {
        app.push_system(&format!("{line} ({})", working_dir.display()));
    }
    if let Some(notice) =
        crate::commands::configure::check::sandbox_startup_notice(kaji::config::Config::global())
            .await
    {
        app.push_system(&format!("{} {notice}", theme::GATE_GLYPH));
    }
    let budget_lines = boot_budget_lines(&session_manager).await;
    if !budget_lines.is_empty() {
        app.push_system_lines(budget_lines);
    }
    let mut subagent_approvals = kaji::agents::subagent_approval::subscribe(session_id);
    let mut provider_stalls = kaji::agents::provider_stall::subscribe();
    if resume {
        apply_interrupted_turn_marker(
            &mut app,
            session_manager.last_turn_is_interrupted(session_id).await,
        );
        apply_interrupted_goal_marker(&mut app, &session_manager, session_id).await;
    }
    let session_config = SessionConfig {
        id: session_id.to_string(),
        schedule_id: None,
        max_turns: None,
        retry_config: None,
    };
    let mut turn: Option<LiveTurn<'_>> = None;
    let mut cancel: Option<CancellationToken> = None;
    let attachment_reader = attachments::Reader::new()?;
    let mut pending: Option<Pending<'_>> = None;
    let mut suggestions = suggestions::Suggestions::default();
    let mut preview_reader = viewer::Reader::new()?;
    let (index_tx, mut index_rx) = mpsc::channel::<mentions::MentionIndex>(1);
    let (git_tx, mut git_rx) = mpsc::channel::<Option<gitstatus::GitStatus>>(1);
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // The status bar's own beat, armed even when nothing is running: the
    // working tree changes under a `git` run in another terminal too, and a
    // read that is already in flight is never doubled (`request_git_refresh`).
    let mut git_tick = tokio::time::interval(GIT_REFRESH_INTERVAL);
    git_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Le battement du volet forge. `turn_active` est ce qui fait découvrir la
    // première tâche — un `delegate` se produit forcément pendant un tour ; les
    // deux autres gardes prennent le relais quand le parent est retombé au
    // repos mais que des lames tournent encore.
    let mut forge_tick = tokio::time::interval(FORGE_REFRESH_INTERVAL);
    forge_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut workflow: Option<LiveWorkflow> = None;
    let mut status_pending = Some(status_read(agent, session_id));
    let mut status_generation = 0u64;
    let mut status_read_generation = status_generation;
    let mut previous_busy = false;
    let mut docker_pending: Option<DockerRead> = None;
    let mut usage_pending: Option<UsageRead> = None;
    let mut usage_refresh = LedgerRefresh::new();
    let mut picker_providers: Option<Background<ProviderLoad>> = None;
    let mut picker_models: Option<Background<modelpicker::ModelStage>> = None;
    let mut switch_check: Option<Background<Result<Prepared, String>>> = None;
    let mut queued_switch: Option<PreparedSwitch> = None;
    let mut completions: Option<Background<Vec<String>>> =
        Some(Background::spawn(model_completion_names(Arc::clone(agent))));

    loop {
        if !(app.turn_active || app.turn_pending)
            && apply_queued_switch(&mut app, agent, session_id, &mut queued_switch).await
        {
            refresh_after_switch(
                &mut app,
                agent,
                &mut status_generation,
                &mut status_pending,
                &mut completions,
            );
        }
        let busy = app.turn_active || app.turn_pending;
        if busy != previous_busy {
            status_generation = status_generation.wrapping_add(1);
            app.context_refreshing = true;
            previous_busy = busy;
            if !busy {
                usage_refresh.request();
            }
        }
        if !busy && status_pending.is_none() && app.context_refreshing {
            status_read_generation = status_generation;
            status_pending = Some(status_read(agent, session_id));
        }
        if usage_refresh.ready(tokio::time::Instant::now(), usage_pending.is_some()) {
            app.usage_refreshing = true;
            usage_pending = Some(usage_read(session_id));
            usage_refresh.started(status_generation, tokio::time::Instant::now());
        }
        app.sync_modal_guard();
        terminal.draw(|frame| ui::draw(frame, &app))?;
        // Honored after the `select!` returns, never inside it: suspending
        // the terminal while an arm could still redraw would paint the TUI
        // over the editor.
        let mut edit_request: Option<(PathBuf, Option<usize>)> = None;
        tokio::select! {
            _ = tokio::time::sleep_until(usage_refresh.next), if usage_refresh.dirty && usage_pending.is_none() => {}
            usage = async { (&mut usage_pending.as_mut().expect("usage read armed").0).await }, if usage_pending.is_some() => {
                usage_pending = None;
                if usage_refresh.accept(status_generation) {
                    apply_usage_snapshot(&mut app, usage.ok().flatten());
                }
            }
            report = async { (&mut docker_pending.as_mut().expect("docker read armed").0).await }, if docker_pending.is_some() => {
                docker_pending = None;
                if let Ok(lines) = report { app.push_system_lines(lines); }
            }
            snapshot = async { (&mut status_pending.as_mut().expect("status read armed").0).await }, if status_pending.is_some() => {
                status_pending = None;
                if status_read_generation == status_generation {
                    match snapshot {
                        Ok(snapshot) => apply_status_snapshot(&mut app, snapshot),
                        Err(_) => app.context_refreshing = false,
                    }
                }
            }
            loaded = finished(&mut picker_providers), if picker_providers.is_some() => {
                picker_providers = None;
                if let Ok(loaded) = loaded {
                    app.model_picker_providers(&loaded.current, loaded.choices);
                }
            }
            stage = finished(&mut picker_models), if picker_models.is_some() => {
                picker_models = None;
                if let Ok(stage) = stage {
                    app.model_picker_models(stage);
                }
            }
            checked = finished(&mut switch_check), if switch_check.is_some() => {
                switch_check = None;
                if take_checked_switch(&mut app, agent, session_id, &mut queued_switch, checked).await {
                    refresh_after_switch(&mut app, agent, &mut status_generation, &mut status_pending, &mut completions);
                }
            }
            names = finished(&mut completions), if completions.is_some() => {
                completions = None;
                if let Ok(names) = names {
                    app.model_completions = names;
                }
            }
            Ok(stall) = provider_stalls.recv() => {
                if stall.session_id.as_deref() == Some(session_id) {
                    app.note_provider_stall(stall);
                }
            }
            Some(request) = subagent_approvals.recv() => {
                app.open_tool_approval(ToolApprovalRequest {
                    id: request.id,
                    tool_name: request.tool_name,
                    arguments: request.arguments,
                    prompt: request.prompt,
                    origin: Some(request.agent),
                    delegated: Some(app::DelegatedCall {
                        working_dir: request.working_dir,
                        kaji_mode: request.kaji_mode,
                        reason_reaches_model: request.reason_reaches_model,
                    }),
                    working_dir: None,
                });
            }
            _ = tick.tick(), if app.turn_active || app.turn_pending || app.seal_unfolded() => {}
            _ = git_tick.tick() => app.request_git_refresh(),
            _ = forge_tick.tick(), if missioncontrol::wants_beat(&app, workflow.is_some()) => {
                app.forge.apply_snapshot(agent.subagent_snapshot().await);
                refresh_procs(&mut app, agent, session_id).await;
                // L'exécuteur n'a pas de canal d'événements : la vue le sonde,
                // au même rythme que le volet forge (patron `drive_run`).
                if let Some(live) = &workflow {
                    app.apply_workflow_snapshot(Some(live.handle.snapshot()));
                    app.apply_workflow_pauses(live.handle.paused_stages());
                }
                // Le tick forge purge les tâches terminées dès qu'une nouvelle
                // lame arrive (`ForgeState::insert` → `retire_finished`) —
                // c'est la seule construction de plateau que `apply_workflow_snapshot`
                // ne couvre pas, donc la sélection ne se reclampe pas toute seule.
                app.clamp_mission_selection();
                // La session n'est relue que sous les yeux d'une fiche ouverte :
                // une lame au repos ne coûte rien, et la fiche est la seule vue
                // qui montre le fil.
                if let Some(id) = app.forge_sheet_id().map(str::to_string) {
                    app.apply_forge_thread(forge_thread(&session_manager, &id).await);
                }
                app.refresh_forge_sheet();
                // Le ledger n'est interrogé que sous les yeux du
                // mission-control : c'est la seule vue qui lit l'usage par
                // agent, et l'agrégat coûte une requête par battement.
                if app.mission.open {
                    app.apply_agent_usage(agent_usage(&session_manager).await);
                    let (thread, process) = missioncontrol::detail_sources(&app);
                    app.mission.thread = match thread {
                        Some(id) => forge_thread(&session_manager, &id).await,
                        None => None,
                    };
                    app.mission.output = match process {
                        Some(id) => agent
                            .process_output(session_id, &id, 0, missioncontrol::OUTPUT_LINES)
                            .await
                            .map(|output| (id, output.lines)),
                        None => None,
                    };
                }
            }
            ev = input_rx.recv() => {
                let Some(ev) = ev else { break };
                match app.on_event(&ev) {
                    Action::Quit => break,
                    Action::CancelTurn => {
                        if let Some(token) = &cancel {
                            token.cancel();
                        }
                        if app.turn_pending {
                            let preparing = matches!(pending.as_ref(), Some(Pending::Attachments(_)));
                            // Dropping the setup future is the interruption — nothing
                            // else observes it, so there is no completion event to
                            // wait for the way a running turn's stream provides one.
                            pending = None;
                            cancel = None;
                            app.turn_pending = false;
                            app.status.clear();
                            app.push_system(if preparing {
                                "attachment preparation cancelled — nothing sent to the model"
                            } else {
                                "turn start cancelled — the message sent may already be recorded on the session"
                            });
                        }
                        if app.driver != PassDriver::Idle {
                            app.pass_abort("turn cancelled — pass interrupted");
                        }
                        app.goal_abort("目標 turn cancelled — goal interrupted");
                    }
                    Action::SteerNow => {
                        // Live guidance (item 2 ante): interrupt the running
                        // turn — the queued message then auto-submits on the
                        // turn's natural teardown path below, exactly like the
                        // auto-flush at turn end.
                        if let Some(token) = &cancel {
                            token.cancel();
                        }
                        if app.turn_pending {
                            pending = None;
                            cancel = None;
                            app.turn_pending = false;
                            app.status.clear();
                        }
                        if app.driver != PassDriver::Idle {
                            app.pass_abort("turn steered — pass interrupted");
                        }
                        app.goal_abort("目標 turn steered — goal interrupted");
                        if !app.turn_active {
                            // No stream is running to drain the queue on
                            // teardown (cancel of a pending setup falls here) —
                            // flush the queue straight into a fresh turn.
                            flush_steer_queue(
                                &mut app,
                                &mut pending,
                                &mut cancel,
                                &working_dir,
                                &attachment_reader,
                            );
                        }
                        app.push_system(&format!(
                            "{} steering — message injected as guidance",
                            theme::STEER_GLYPH
                        ));
                    }
                    Action::Submit(text) => {
                        app.push_user(&text);
                        pending = Some(begin_submission(&mut app, &attachment_reader, &text, &working_dir, &mut cancel));
                    }
                    Action::StartPass => app.start_pass(),
                    // Goal session (item 5 ante): the first work turn starts
                    // here, every following one from `turn_end` — the same
                    // chaining the SDD pass uses.
                    Action::GoalSet(condition) => {
                        if let Some(prompt) = app.goal_set(&condition, goal_max_iterations()) {
                            pending = Some(begin_submission(&mut app, &attachment_reader, &prompt, &working_dir, &mut cancel));
                        }
                    }
                    Action::GoalStatus => app.push_goal_status(),
                    // The goal itself is already stopped (`App::goal_clear`);
                    // what's left is the turn it was driving, cancelled here
                    // exactly as Esc would.
                    Action::GoalClear => {
                        if let Some(token) = &cancel {
                            token.cancel();
                        }
                        if app.turn_pending {
                            pending = None;
                            cancel = None;
                            app.turn_pending = false;
                            app.status.clear();
                        }
                    }
                    Action::GateApprove => {
                        if let Some(prompt) = app.gate_approve() {
                            app.push_system("Exec: sending the SPEC to the agent");
                            let message = Message::user().with_text(&prompt);
                            pending = Some(Pending::Agent(begin_setup(&mut app, agent, &session_config, message, &mut cancel)));
                        }
                    }
                    Action::GateReject => app.gate_reject(),
                    Action::ToolAnswer(permission) => {
                        if let Some(req) = app.take_tool_approval() {
                            let label = tool_answer_label(&permission);
                            if !app.note_tool_answer(&req.id, label.to_string()) {
                                app.push_system(&delegated_answer_line(&req, label));
                            }
                            if let Some(note) = tool_grant_note(&req, &permission) {
                                app.push_system(&note);
                            }
                            if req.origin.is_some() {
                                answer_delegated(&req.id, permission, None);
                            } else {
                                alongside_turn(&mut turn, &mut pending, agent.handle_confirmation(req.id, PermissionConfirmation {
                                    principal_type: PrincipalType::Tool,
                                    permission,
                                })).await;
                            }
                        }
                    }
                    Action::ToolDeny { reason } => {
                        if let Some(req) = app.take_tool_approval() {
                            let reaches = match &req.delegated {
                                Some(call) => call.reason_reaches_model,
                                None => agent.denial_notes_reach_model().await,
                            };
                            let label = denial_label(reason.is_some(), reaches);
                            if !app.note_tool_answer(&req.id, label.to_string()) {
                                app.push_system(&delegated_answer_line(&req, label));
                            }
                            let note = reason.as_deref().map(kaji::agents::user_reason_note);
                            if req.origin.is_some() {
                                answer_delegated(&req.id, Permission::DenyOnce, note);
                            } else {
                                alongside_turn(&mut turn, &mut pending, agent.handle_confirmation_with_note(
                                    req.id,
                                    PermissionConfirmation {
                                        principal_type: PrincipalType::Tool,
                                        permission: Permission::DenyOnce,
                                    },
                                    note,
                                )).await;
                            }
                        }
                    }
                    // `App` already switched its own badge — this applies the
                    // switch to the running session, and only then persists it
                    // globally. `Auto` stays session-scoped (yolo mirror): a
                    // ramp to full autonomy must not outlive the session that
                    // asked for it.
                    Action::Mode(mode) => {
                        if let Err(e) = alongside_turn(&mut turn, &mut pending, agent.update_kaji_mode(mode, session_id)).await {
                            app.kaji_mode = agent.kaji_mode().await;
                            match e.downcast_ref::<kaji::config::ModeLocked>() {
                                Some(locked) => app.push_system(&locked.to_string()),
                                None => app.push_system(&format!("mode not applied: {e}")),
                            }
                        } else if matches!(mode, KajiMode::Approve | KajiMode::SmartApprove) {
                            if let Err(e) = Config::global().set_kaji_mode(mode) {
                                app.push_system(&format!("mode applied but not saved: {e}"));
                            }
                        }
                    }
                    Action::Help => app.open_help(),
                    Action::Copy(sequence) => {
                        use std::io::Write;
                        let mut out = stdout();
                        if out.write_all(sequence.as_bytes()).and_then(|()| out.flush()).is_err() {
                            app.push_system("the copy could not be sent to the terminal");
                        }
                    }
                    Action::Theme(name) => {
                        if let Err(e) = Config::global().set_param("KAJI_THEME", &name) {
                            app.push_system(&format!("theme applied but not saved: {e}"));
                        }
                    }
                    Action::Suggestions(enabled) => {
                        suggestions.cancel();
                        if let Err(e) = Config::global().set_param("KAJI_SUGGESTIONS", enabled) {
                            app.push_system(&format!("suggestions applied but not saved: {e}"));
                        }
                    }
                    // `App` a déjà changé d'éditeur pour la session — comme le
                    // thème, l'écriture de config ne doit pas retarder le
                    // prochain `e`.
                    Action::Editor(command) => {
                        if let Err(e) = Config::global().set_param("KAJI_EDITOR", &command) {
                            app.push_system(&format!("editor applied but not saved: {e}"));
                        }
                    }
                    Action::EditorReset => {
                        if let Err(e) = Config::global().delete("KAJI_EDITOR") {
                            app.push_system(&format!("editor forgotten but config unchanged: {e}"));
                        }
                    }
                    // Comme `Action::Editor` — `App` a déjà basculé le mode
                    // pour la session, l'event loop ne fait que le persister.
                    Action::EditMode(value) => {
                        if let Err(e) = Config::global().set_param("KAJI_EDIT_MODE", &value) {
                            app.push_system(&format!(
                                "edit mode applied but not saved: {e}"
                            ));
                        }
                    }
                    Action::Cost(view) => {
                        let report = cost_report(agent, &session_manager, session_id, view).await;
                        app.push_system_lines(report);
                    }
                    Action::Report => {
                        let request = crate::commands::report::ReportRequest {
                            session_id: Some(session_id.to_string()),
                            ..Default::default()
                        };
                        match crate::commands::report::write_report(&request).await {
                            Ok(paths) => {
                                for path in paths {
                                    app.push_system(&format!(
                                        "diagnostic report written: {}",
                                        path.display()
                                    ));
                                }
                            }
                            Err(e) => app.push_system(&format!("/report failed: {e}")),
                        }
                    }
                    Action::Context => {
                        let report = context_report_lines(agent, &session_manager, session_id).await;
                        app.push_system_lines(report);
                    }
                    Action::Docker(details) => {
                        if docker_pending.is_none() {
                            docker_pending = Some(DockerRead(tokio::spawn(docker_report(details))));
                        }
                    }
                    Action::Checkpoints => match &disabled_checkpoints {
                        // Sans store, le journal ne contient aucun checkpoint :
                        // « aucun checkpoint » se lirait comme un historique
                        // vide plutôt que comme une fonctionnalité coupée.
                        Some(line) => app.push_system(line),
                        None => match session_manager.events_for_session(session_id).await {
                            Ok(events) => {
                                let lines = checkpoints_lines(&events);
                                if lines.is_empty() {
                                    app.push_system("no checkpoint");
                                } else {
                                    app.push_system_lines(lines);
                                }
                            }
                            Err(e) => app.push_system(&format!("/checkpoints failed: {e}")),
                        },
                    },
                    // Only opens the confirmation modal — spec §3: "jamais
                    // automatique", the actual store/session mutation only
                    // ever runs from `Action::RestoreConfirm` below.
                    Action::Restore(id) => {
                        if let Some(line) = &disabled_checkpoints {
                            // Ouvrir la modale mènerait à un refus après
                            // confirmation, pour un id qui n'a jamais pu exister.
                            app.push_system(line);
                        } else {
                            let is_net =
                                match session_manager.events_for_session(session_id).await {
                                    Ok(events) => is_pre_restore_checkpoint(&events, &id),
                                    Err(e) => {
                                        app.push_system(&format!("/restore failed: {e}"));
                                        false
                                    }
                                };
                            app.open_restore_confirm(id, is_net);
                        }
                    }
                    Action::RestoreConfirm => {
                        status_generation = status_generation.wrapping_add(1);
                        app.context_refreshing = true;
                        usage_refresh.request();
                        if let Some(id) = app.take_pending_restore() {
                            // The agent's own store, pinned to
                            // `session.working_dir` — see `perform_restore`.
                            match agent.checkpoint_store() {
                                Some(store) => {
                                    match perform_restore(&store, &session_manager, session_id, &id)
                                        .await
                                    {
                                        Ok(outcome) => {
                                            // The session's real conversation
                                            // (truncated for a coupled restore)
                                            // is what the screen must show now.
                                            if let Ok(session) = session_manager
                                                .get_session(session_id, true)
                                                .await
                                            {
                                                if let Some(current) = session.conversation {
                                                    app.reseed_chat(&current);
                                                }
                                            }
                                            if outcome.files_only {
                                                app.push_system(&format!(
                                                    "⚠ safety net restored (turn {}) — work tree rewound, conversation left as is (deleted messages are unrecoverable)",
                                                    outcome.restored_turn
                                                ));
                                            } else {
                                                app.push_system(&format!(
                                                    "⚠ restored to turn {} — work tree and conversation aligned",
                                                    outcome.restored_turn
                                                ));
                                            }
                                        }
                                        Err(e) => app.push_system(&format!("restore error: {e}")),
                                    }
                                }
                                None => app.push_system(
                                    "restore unavailable: no checkpoint store for this session",
                                ),
                            }
                        }
                    }
                    Action::RestoreCancel => app.push_system("restore cancelled"),
                    // Le summon fait foi : une lame qui a fini pendant que la
                    // question était à l'écran refuse d'être annulée, et le
                    // volet ne doit pas prétendre le contraire.
                    Action::ForgeCancel => {
                        if let Some(id) = app.take_pending_forge_cancel() {
                            let description = app
                                .forge
                                .tasks
                                .get(&id)
                                .map(|task| task.description.clone())
                                .unwrap_or_else(|| id.clone());
                            if agent.cancel_subagent(&id).await {
                                app.forge.mark_cancelled(&id);
                                app.push_action_notice(&format!(
                                    "{} {description} — cancelled",
                                    theme::SUBAGENT_GLYPH
                                ));
                            } else {
                                app.push_action_notice("forge: task already finished");
                            }
                        }
                    }
                    Action::WorkflowRun(path) => {
                        if workflow.is_some() {
                            app.push_mission_notice("workflow: a run is already in flight in this session");
                        } else {
                            match start_workflow(session_id, &working_dir, &path).await {
                                Ok((live, name)) => {
                                    app.apply_workflow_snapshot(Some(live.handle.snapshot()));
                                    workflow = Some(live);
                                    app.open_mission_control();
                                    app.push_mission_notice(&format!("workflow \"{name}\" started"));
                                }
                                Err(error) => {
                                    app.push_system(&workflow_failure_line(&format!("{error:#}")))
                                }
                            }
                        }
                    }
                    // Le verdict est LU, jamais supposé : une décision posée
                    // sur un stage mort, inconnu ou sans gate n'est pas
                    // appliquée, et la vue doit dire laquelle des trois.
                    Action::WorkflowGate { stage, approve } => {
                        match workflow.as_ref() {
                            Some(live) => {
                                let verdict = if approve {
                                    live.handle.approve(&stage)
                                } else {
                                    live.handle.deny(&stage)
                                };
                                let decision = if approve { "approved" } else { "denied" };
                                if verdict.applied() {
                                    app.push_mission_notice(&format!("gate \"{stage}\" {decision}"));
                                } else {
                                    app.push_mission_notice(&format!(
                                        "gate \"{stage}\" not settled — {}",
                                        verdict.label()
                                    ));
                                }
                            }
                            None => app.push_mission_notice("no workflow in flight"),
                        }
                    }
                    Action::WorkflowPause { stage, paused } => {
                        match workflow.as_ref() {
                            Some(live) => {
                                let verdict = if paused {
                                    live.handle.pause(&stage)
                                } else {
                                    live.handle.resume(&stage)
                                };
                                let verb = if paused { "paused" } else { "resumed" };
                                // Relu tout de suite : la table de l'exécuteur
                                // décide du sens du prochain `p`, et le tick
                                // qui la rafraîchit est une seconde plus loin.
                                app.apply_workflow_pauses(live.handle.paused_stages());
                                if verdict.applied() {
                                    app.push_mission_notice(&format!("stage \"{stage}\" {verb}"));
                                } else {
                                    app.push_mission_notice(&format!(
                                        "stage \"{stage}\" not {verb} — {}",
                                        verdict.label()
                                    ));
                                }
                            }
                            None => app.push_mission_notice("no workflow in flight"),
                        }
                    }
                    Action::WorkflowCancelAgent { stage, agent } => {
                        match workflow.as_ref() {
                            Some(live) => {
                                if live.handle.cancel_agent(&stage, &agent) {
                                    app.push_mission_notice(&format!("{stage}.{agent} — cancellation requested"));
                                } else {
                                    app.push_mission_notice(&format!("{stage}.{agent} — already finished"));
                                }
                            }
                            None => app.push_mission_notice("no workflow in flight"),
                        }
                    }
                    Action::EditFile { path, line } => edit_request = Some((path, line)),
                    Action::ModelProviders => {
                        picker_providers = Some(Background::spawn(load_providers(Arc::clone(agent))));
                    }
                    Action::ModelList(provider) => {
                        let picker = app.model_picker.as_ref();
                        let local = picker
                            .and_then(|picker| picker.providers.as_ref())
                            .and_then(|choices| choices.infos.iter().find(|info| info.id == provider))
                            .is_some_and(|info| info.kind == crate::commands::configure::rows::ProviderKind::Local);
                        let current_model = picker
                            .filter(|picker| picker.current_provider.as_deref() == Some(provider.as_str()))
                            .map(|picker| picker.current_model.clone());
                        picker_models = Some(Background::spawn(load_models(Arc::clone(agent), provider, local, current_model)));
                    }
                    Action::ModelSwitch { request, listed } => {
                        if switch_check.is_some() {
                            app.push_system("a model switch is already being checked — try again in a moment");
                        } else {
                            switch_check = Some(Background::spawn(check_model_switch(
                                Arc::clone(agent),
                                session_id.to_string(),
                                request,
                                listed,
                            )));
                        }
                    }
                    Action::Processes => {
                        refresh_procs(&mut app, agent, session_id).await;
                        app.open_procs();
                    }
                    Action::ProcessRefresh => refresh_procs(&mut app, agent, session_id).await,
                    Action::ProcessStop(id) => stop_proc(&mut app, agent, session_id, &id).await,
                    Action::None => {}
                }
                // @-mention index (item 4 ante): the walk runs on a blocking
                // task, never here — this select! also owns `terminal.draw`
                // and the running turn's stream, so a project-sized walk
                // inline would freeze the screen mid-keystroke.
                if let Some(root) = app.take_mention_index_request() {
                    let tx = index_tx.clone();
                    tokio::task::spawn_blocking(move || {
                        let _ = tx.blocking_send(mentions::MentionIndex::build(root));
                    });
                }
            }
            // The setup future (Agent::reply through its first yield: hooks,
            // add_message, tokenizer…) is polled by this arm of the same
            // select! that polls input_rx — every internal .await it hits
            // hands control back to the other arms, so input stays live for
            // the whole setup instead of freezing the loop for its duration.
            res = async { pending.as_mut().unwrap().next().await }, if pending.is_some() => {
                pending = None;
                let failed = match res {
                    Ok(PreparedTurn::Attachments(expansion)) => {
                        let message = prepared_message(&mut app, expansion);
                        pending = Some(Pending::Agent(begin_setup(&mut app, agent, &session_config, message, &mut cancel)));
                        false
                    }
                    Ok(PreparedTurn::Agent(stream)) => !install_turn(&mut app, &mut turn, &mut cancel, Ok(stream)),
                    Err(error) => !install_turn(&mut app, &mut turn, &mut cancel, Err(error)),
                };
                if failed {
                    if app.driver != PassDriver::Idle {
                        app.pass_abort("turn failed to start — pass interrupted");
                    }
                    app.goal_abort("目標 turn failed to start — goal interrupted");
                }
            }
            item = next_turn_event(&mut turn), if turn.is_some() => {
                match item {
                    Some(Ok(ev)) => {
                        if matches!(ev, AgentEvent::Usage(_)) { usage_refresh.request(); }
                        app.apply_agent_event(&ev);
                    },
                    Some(Err(e)) => {
                        app.push_error(&format!("{e}"));
                        turn = None;
                        cancel = None;
                        teardown_turn(&mut app);
                        if apply_queued_switch(&mut app, agent, session_id, &mut queued_switch).await {
                            refresh_after_switch(&mut app, agent, &mut status_generation, &mut status_pending, &mut completions);
                        }
                        if app.driver != PassDriver::Idle {
                            app.pass_abort("error during the pass — pass interrupted");
                        }
                        app.goal_abort("目標 error during the turn — goal interrupted");
                    }
                    None => {
                        turn = None;
                        cancel = None;
                        teardown_turn(&mut app);
                        // Before the next turn of a goal, a pass or a queued
                        // message starts: that turn is the one a switch asked
                        // for during this one applies to.
                        if apply_queued_switch(&mut app, agent, session_id, &mut queued_switch).await {
                            refresh_after_switch(&mut app, agent, &mut status_generation, &mut status_pending, &mut completions);
                        }
                        if let Some(prompt) = app.turn_end() {
                            let message = Message::user().with_text(&prompt);
                            pending = Some(Pending::Agent(begin_setup(&mut app, agent, &session_config, message, &mut cancel)));
                        } else if flush_steer_queue(
                            &mut app,
                            &mut pending,
                            &mut cancel,
                            &working_dir,
                            &attachment_reader,
                        ) {
                            // Queued steering message auto-submitted as a new
                            // turn (item 2 ante "do nothing — queued messages
                            // are submitted automatically once the turn ends").
                        } else if app.suggestions_ready() {
                            app.suggestion_loading = true;
                            suggest_next_prompt(agent, session_id, suggestions::context(&app.chat), &mut suggestions).await;
                            if !suggestions.pending() {
                                app.suggestion_loading = false;
                            }
                        }
                    }
                }
            }
            maybe = suggestions.finish(), if suggestions.pending() => {
                if app.suggestion_loading && app.suggestions_ready() && !app.turn_pending && !app.turn_active {
                    app.suggestion = maybe;
                }
                app.suggestion_loading = false;
            }
            // Freshly built index snapshot: swaps in and re-runs the current
            // fragment, so a completion typed before the walk finished lights
            // up on arrival instead of waiting for the next keystroke.
            maybe = index_rx.recv() => {
                if let Some(index) = maybe {
                    app.on_mention_index_ready(index);
                }
            }
            maybe = git_rx.recv() => {
                if let Some(status) = maybe {
                    app.on_git_status(status);
                }
            }
            Some(loaded) = preview_reader.results.recv() => {
                preview_reader.completed();
                app.on_viewer_loaded(loaded);
            }
            // Le DAG a conclu. Le handle est relâché : un second `/workflow`
            // ira alors se faire refuser par le recorder, qui est seul à savoir
            // qu'une session ne porte qu'un workflow — le dire ici en
            // dupliquerait la règle.
            finished = async { (&mut workflow.as_mut().expect("workflow armed").run).await }, if workflow.is_some() => {
                workflow = None;
                match finished {
                    // Le snapshot d'abord : son `clamp_mission_selection`
                    // efface la notice dès que le curseur bouge, et le verdict
                    // poussé avant lui se ferait avaler par le plateau qu'il
                    // annonce.
                    Ok(Ok(state)) => {
                        let outcome = workflow_outcome_line(&state);
                        app.apply_workflow_snapshot(Some(state));
                        app.push_mission_notice(&outcome);
                    }
                    Ok(Err(error)) => {
                        app.push_mission_notice(&workflow_failure_line(&format!("{error:#}")))
                    }
                    Err(error) => {
                        app.push_mission_notice(&workflow_interrupted_line(&error.to_string()))
                    }
                }
            }
        }
        if !app.suggestion_loading || app.turn_pending || app.turn_active || !app.input.is_empty() {
            suggestions.cancel();
            app.suggestion_loading = false;
        }
        if !preview_reader.busy() {
            if let Some(request) = app.take_viewer_request() {
                if let Err(error) = preview_reader.start(request) {
                    app.close_viewer();
                    app.push_system(&format!("preview unavailable: {error}"));
                }
            }
        }
        // `Suspend` owns the terminal for as long as it runs: a blocking call
        // on a runtime worker, so `block_in_place` hands the worker's other
        // tasks to a sibling thread (multi-thread runtime, see `main.rs`)
        // instead of stalling them. `Detached`/`Remote`/`Pane` take nothing
        // and are simply spawned (`spawn_launch`/`spawn_remote`) — `None`
        // below stands for `Suspend`, which never goes through a spawn at
        // all.
        if let Some((path, line)) = edit_request {
            let shown = path.strip_prefix(&working_dir).unwrap_or(&path).to_owned();
            match app.editors.resolve() {
                Err(note) => app.push_system(&note),
                Ok(editor) => {
                    let launch =
                        editors::plan(app.edit_mode, &app.launch_ctx, &editor, &path, line);
                    if let Some(note) = edit_mode_fallback_note(app.edit_mode, &launch) {
                        app.push_system(&note);
                    }
                    let busy = app.turn_active || app.turn_pending;
                    let spawned = match &launch {
                        editors::Launch::Suspend(_) => None,
                        editors::Launch::Detached(argv) | editors::Launch::Pane(argv) => {
                            Some(spawn_launch(argv, &working_dir))
                        }
                        editors::Launch::Remote { open, goto } => {
                            Some(spawn_remote(open, goto.as_deref(), &working_dir))
                        }
                    };
                    match spawned {
                        None => {
                            run_suspend_edit(
                                terminal,
                                gate,
                                &mut app,
                                &editor,
                                &path,
                                line,
                                &working_dir,
                            );
                        }
                        Some(Ok(())) => app.push_system(&format!(
                            "{} {} ouvert ({})",
                            theme::VIEWER_GLYPH,
                            shown.display(),
                            editors::launch_label(&launch, &editor)
                        )),
                        Some(Err(err)) => {
                            app.push_system(&launch_spawn_failure(&launch, &editor, &err));
                            if !busy {
                                run_suspend_edit(
                                    terminal,
                                    gate,
                                    &mut app,
                                    &editor,
                                    &path,
                                    line,
                                    &working_dir,
                                );
                            }
                        }
                    }
                }
            }
        }
        // Status bar (task 15): same hand-off as the @-mention index, drained
        // here rather than in the input arm because the tick and the end of a
        // turn arm it too.
        if let Some(dir) = app.take_git_refresh_request() {
            let tx = git_tx.clone();
            tokio::task::spawn_blocking(move || {
                let _ = tx.blocking_send(gitstatus::read(&dir));
            });
        }
        // Single drain point for the goal event log: every arm above can end
        // a goal (a verdict, Esc, a stream error), and journaling from here
        // keeps the write off the keystroke path in all of them.
        alongside_turn(
            &mut turn,
            &mut pending,
            persist_goal_events(&session_manager, session_id, &mut app),
        )
        .await;
    }
    if let Some(live) = workflow {
        shutdown_workflow(live).await;
    }
    Ok(())
}

/// The first work prompt carries the condition verbatim, so an `@path` typed
/// in `/goal` must expand exactly as it does in a submitted message. Only this
/// first prompt: the turns that follow share the same session history, and
/// re-expanding the condition every iteration would attach the same file over
/// and over. The goal keeps the raw condition — it is what `/goal` reports and
/// what the evaluator is asked about.
#[cfg(test)]
fn goal_work_message(app: &mut App, condition: &str, working_dir: &Path) -> Option<Message> {
    let prompt = app.goal_set(condition, goal_max_iterations())?;
    Some(user_message(app, &prompt, working_dir))
}

/// `KAJI_GOAL_MAX_ITERATIONS` — backstop of the unsupervised loop, distinct
/// from the session's `max_turns`. Absent or unusable values fall back to the
/// core default rather than disarming it.
fn goal_max_iterations() -> usize {
    kaji_core::goal::max_iterations(std::env::var("KAJI_GOAL_MAX_ITERATIONS").ok().as_deref())
}

/// Journals the goal events `App` queued, on the turn they belong to: the
/// event log's last `turn_seq`, as `journal_pre_restore` does for a
/// checkpoint. A failed append never interrupts the session.
async fn persist_goal_events(session_manager: &SessionManager, session_id: &str, app: &mut App) {
    let events = app.take_goal_events();
    if events.is_empty() {
        return;
    }
    let turn_seq = session_manager
        .next_turn_seq(session_id)
        .await
        .map(|seq| seq - 1)
        .unwrap_or(0);
    for (kind, payload) in events {
        if let Err(error) = session_manager
            .append_event(session_id, turn_seq, kind, &payload)
            .await
        {
            tracing::warn!(?error, "event log append failed for goal event");
        }
    }
}

/// Builds the `Agent::reply` future WITHOUT awaiting it, so `event_loop` can
/// store it as `pending` and poll it from inside its own `select!` — the
/// borrow checker forces this split: a single async fn holding `&mut turn`
/// across the setup await would collide with the other `select!` arms that
/// also need `turn` every iteration `pending` is alive. The cancellation
/// token is created here and written into `cancel` immediately (before any
/// `.await`), not after setup completes, so Esc can reach it right away.
fn begin_setup<'a>(
    app: &mut App,
    agent: &'a Agent,
    session_config: &SessionConfig,
    message: Message,
    cancel: &mut Option<CancellationToken>,
) -> Pin<Box<dyn Future<Output = anyhow::Result<TurnStream<'a>>> + 'a>> {
    app.status = "starting the turn…".to_string();
    app.turn_pending = true;
    app.reset_turn_visibility();
    let token = CancellationToken::new();
    let fut = agent.reply(message, session_config.clone(), Some(token.clone()));
    *cancel = Some(token);
    Box::pin(fut)
}

/// Expands the mentions of a submitted line into the message the provider
/// receives (S1): text attachments stay inline, image mentions become
/// multimodal content blocks. Everything the composer decided about images
/// lands in the transcript here — a placeholder line per attached image, an
/// error line per refusal — so what left with the message is visible without
/// reading the message.
#[cfg(test)]
fn user_message(app: &mut App, text: &str, working_dir: &Path) -> Message {
    prepared_message(app, mentions::expand_mentions(text, working_dir))
}

fn prepared_message(app: &mut App, expansion: mentions::MentionExpansion) -> Message {
    let mut message = Message::user().with_text(&expansion.text);
    for image in expansion.images {
        app.push_system(&image.placeholder());
        message = message.with_image(image.data, image.mime);
    }
    for notice in &expansion.notices {
        app.push_error(notice);
    }
    message
}

fn begin_submission<'a>(
    app: &mut App,
    reader: &attachments::Reader,
    text: &str,
    working_dir: &Path,
    cancel: &mut Option<CancellationToken>,
) -> Pending<'a> {
    let preparation = reader.prepare(text.to_owned(), working_dir.to_owned());
    app.status = if text.contains('@') {
        "preparing attachments…"
    } else {
        "starting the turn…"
    }
    .to_owned();
    app.turn_pending = true;
    app.reset_turn_visibility();
    *cancel = None;
    Pending::Attachments(Box::pin(async move { preparation?.finish().await }))
}

/// Consumes the resolved setup future: on success, stores the stream and
/// hands off to `begin_turn`; on failure, resets to a clean idle state
/// (mirrors what `Action::CancelTurn` does when setup is interrupted before
/// it resolves).
fn install_turn<'a>(
    app: &mut App,
    turn: &mut Option<LiveTurn<'a>>,
    cancel: &mut Option<CancellationToken>,
    result: anyhow::Result<TurnStream<'a>>,
) -> bool {
    match result {
        Ok(stream) => {
            app.begin_turn();
            app.status.clear();
            *turn = Some(LiveTurn::new(stream));
            true
        }
        Err(e) => {
            app.turn_pending = false;
            app.status.clear();
            *cancel = None;
            app.push_system(&format!("error: {e}"));
            false
        }
    }
}

/// Shared cleanup once a turn's event stream ends — cleanly, by error, or
/// by Esc cancellation reaching this arm as the stream's trailing `None`.
/// Clears the turn clock/token bookkeeping (which also arms a git read for the
/// status bar) and closes any tool line still awaiting its response (Esc
/// mid-tool-call, or the stream ending with a tool pending) so the 工 spinner
/// doesn't stay frozen forever. `close_orphaned_tool_requests` only touches
/// still-pending entries, so calling it here is safe even when every tool
/// already completed normally.
fn teardown_turn(app: &mut App) {
    app.finish_turn();
    app.close_orphaned_tool_requests();
}

/// Submits the next queued steering message as a fresh turn (item 2 ante).
/// Returns `true` when a message was consumed and a setup future armed, so
/// the caller knows the queue is non-empty at this point. Used both by the
/// turn-end auto-flush and by `Ctrl+S` when no stream is running to drain.
fn flush_steer_queue<'a>(
    app: &mut App,
    pending: &mut Option<Pending<'a>>,
    cancel: &mut Option<CancellationToken>,
    working_dir: &Path,
    reader: &attachments::Reader,
) -> bool {
    let Some(text) = app.next_steer() else {
        return false;
    };
    app.push_user(&text);
    *pending = Some(begin_submission(app, reader, &text, working_dir, cancel));
    true
}

async fn suggest_next_prompt(
    agent: &Agent,
    session_id: &str,
    context: String,
    jobs: &mut suggestions::Suggestions,
) {
    if context.is_empty() {
        return;
    }
    let Ok(provider) = agent.provider().await else {
        return;
    };
    let Ok(mut model_config) = agent.model_config_for_session(session_id).await else {
        return;
    };
    model_config.max_tokens = Some(model_config.max_tokens.unwrap_or(256).min(256));
    jobs.start(async move {
        let system = "You are kaji, a terminal agent. After this exchange, suggest a single next prompt (one sentence, a concrete action, with no prefix or quoting) that the user would likely want to send.";
        let messages = vec![Message::user().with_text(context)];
        tokio::time::timeout(Duration::from_secs(10), async {
            let stream = provider.stream(&model_config, system, &messages, &[]).await.ok()?;
            suggestions::collect(stream).await
        }).await.ok().flatten()
    });
}

pub fn resolve_spec(spec_path: Option<PathBuf>) -> Result<Option<SpecDoc>> {
    if let Some(path) = spec_path {
        return SpecDoc::load(&path)
            .map(Some)
            .with_context(|| format!("--spec {}", path.display()));
    }
    let default = PathBuf::from("SPEC.md");
    Ok(default
        .exists()
        .then(|| SpecDoc::load(&default).ok())
        .flatten())
}

/// `true` when `id` is the checkpoint event of a pre-restore safety net
/// (`captured == "pre_restore"`). Such checkpoints are files-only by
/// construction — `restore_checkpoint` rewinds the tree and leaves the
/// conversation untouched, so the confirm modal and the success message
/// must both say so instead of promising a full rewind.
fn is_pre_restore_checkpoint(events: &[SessionEvent], id: &str) -> bool {
    events.iter().any(|event| {
        if event.kind != "checkpoint" {
            return false;
        }
        let Ok(payload) = serde_json::from_str::<serde_json::Value>(&event.payload_json) else {
            return false;
        };
        payload.get("checkpoint_id").and_then(|v| v.as_str()) == Some(id)
            && payload.get("captured").and_then(|v| v.as_str()) == Some("pre_restore")
    })
}

fn seed_chat(app: &mut App, conversation: &kaji::conversation::Conversation) {
    for message in conversation.messages() {
        app.apply_agent_event(&AgentEvent::Message(message.clone()));
    }
    app.close_orphaned_tool_requests();
}

/// Skips the first-run welcome banner once a `--resume`d conversation has
/// replayed messages into the chat — repeating "welcome to kaji" after
/// pages of history reads as a bug, not onboarding.
fn maybe_push_welcome(app: &mut App) {
    if app.chat.is_empty() {
        push_startup_welcome(app);
        app.push_system(&format!(
            "{} · Shift+Tab to change",
            app::mode_line(app.kaji_mode)
        ));
        app.unfold_seal();
    }
}

/// Formats the system-line text for a detected interrupted turn — kept pure
/// (no `App`/`SessionManager`) so the wording is unit-testable on its own.
fn interrupted_turn_line(it: &InterruptedTurn) -> String {
    let mut line = format!(
        "⚠ turn interrupted at resume — {} journaled events left unfinished",
        it.event_count
    );
    if let Some(preview) = &it.query_preview {
        // `\n` is preserved by `sanitize_for_display` for the modal's multi-line
        // rendering; this is a single-line system message, so fold it into a
        // visible marker first — otherwise it (like other unsanitized control
        // chars) can break the line or reintroduce the masking the anti-masquage
        // fix on the approval modal closed.
        let preview = crate::tui::ui::sanitize_for_display(&preview.replace('\n', "␊"));
        line.push_str(&format!(" · last prompt: \"{preview}\""));
    }
    line
}

/// Applies the outcome of `SessionManager::last_turn_is_interrupted` to the
/// chat: pushes a system line iff the last turn was left open, stays silent
/// on a clean close, and never blocks the resume on a read error — logged,
/// not surfaced, per the spec ("ne jamais bloquer l'ouverture"). Takes the
/// already-resolved `Result` rather than the session/id so the plumbing
/// (this function + `interrupted_turn_line`) is testable without a live
/// `SessionManager`.
fn apply_interrupted_turn_marker(app: &mut App, interrupted: Result<Option<InterruptedTurn>>) {
    match interrupted {
        Ok(Some(it)) => app.push_system(&interrupted_turn_line(&it)),
        Ok(None) => {}
        Err(e) => tracing::warn!("failed to detect an interrupted turn at resume: {e}"),
    }
}

/// A goal session whose last journaled event isn't `goal_end` was cut short
/// (crash, kill, closed terminal). The resume says so and stops there: a loop
/// that relaunches itself on its own after a crash is exactly what the
/// iteration cap exists to prevent.
fn interrupted_goal_line(events: &[SessionEvent]) -> Option<String> {
    let last = events
        .iter()
        .rfind(|event| event.kind.starts_with("goal_"))?;
    if last.kind == "goal_end" {
        return None;
    }
    let payload: serde_json::Value = serde_json::from_str(&last.payload_json).ok()?;
    let condition = goal_condition(events)?;
    let iteration = payload
        .get("iteration")
        .and_then(|v| v.as_i64())
        .unwrap_or(1);
    let max_iterations = goal_start_payload(events)?
        .get("max_iterations")
        .and_then(|v| v.as_i64())
        .unwrap_or(kaji_core::goal::DEFAULT_MAX_ITERATIONS as i64);
    Some(format!(
        "⚠ goal interrupted: {condition} (it {iteration}/{max_iterations}) — `/goal <condition>` to restart it"
    ))
}

fn goal_start_payload(events: &[SessionEvent]) -> Option<serde_json::Value> {
    let last_start = events.iter().rfind(|event| event.kind == "goal_start")?;
    serde_json::from_str(&last_start.payload_json).ok()
}

fn goal_condition(events: &[SessionEvent]) -> Option<String> {
    goal_start_payload(events)?
        .get("condition")
        .and_then(|v| v.as_str())
        .map(|c| crate::tui::ui::sanitize_for_display(&c.replace('\n', "␊")))
}

/// Same contract as `apply_interrupted_turn_marker`: a read error is logged,
/// never turned into a blocked resume.
async fn apply_interrupted_goal_marker(
    app: &mut App,
    session_manager: &SessionManager,
    session_id: &str,
) {
    match session_manager.events_for_session(session_id).await {
        Ok(events) => {
            if let Some(line) = interrupted_goal_line(&events) {
                app.push_system(&line);
            }
        }
        Err(e) => tracing::warn!("failed to detect an interrupted goal at resume: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use app::Sender;
    use kaji::conversation::Conversation;

    /// The transcript never says a reason went to the model when the
    /// provider (claude_code, ACP) has no way to carry it.
    #[test]
    fn a_denial_says_whether_its_reason_reached_the_model() {
        assert_eq!(denial_label(false, true), "denied by you");
        assert_eq!(
            denial_label(true, true),
            "denied by you, reason sent to the model"
        );
        let dropped = denial_label(true, false);
        assert!(dropped.contains("reason not sent"), "{dropped}");
        assert!(!dropped.contains("sent to the model"), "{dropped}");
    }

    /// Le mission-control est anglophone de bout en bout : ce que la bannière
    /// affiche vient d'ici, et les verdicts qu'elle relaie viennent du cœur —
    /// un label retombé en français y ressortirait tel quel.
    #[test]
    fn every_workflow_answer_the_banner_shows_is_english() {
        use kaji::workflow::{
            FailureCause, GateVerdict, PauseVerdict, StageState, StageStatus, WorkflowState,
        };

        let failed = WorkflowState {
            workflow: "demo".to_string(),
            stages: vec![StageStatus {
                name: "build".to_string(),
                state: StageState::Failed(FailureCause::Error("provider timeout".to_string())),
                gate: kaji_core::workflow::Gate::Auto,
                agents: vec![],
            }],
        };
        assert_eq!(
            workflow_outcome_line(&failed),
            "workflow \"demo\" failed: provider timeout"
        );

        let done = WorkflowState {
            workflow: "demo".to_string(),
            stages: vec![StageStatus {
                name: "build".to_string(),
                state: StageState::Done,
                gate: kaji_core::workflow::Gate::Auto,
                agents: vec![],
            }],
        };
        assert_eq!(workflow_outcome_line(&done), "workflow \"demo\" done");

        assert_eq!(GateVerdict::NoGate.label(), "stage has no gate");
        assert_eq!(PauseVerdict::Settled.label(), "stage already finished");
        assert_eq!(
            workflow_failure_line("provider timeout"),
            "workflow failed: provider timeout"
        );
        assert_eq!(
            workflow_interrupted_line("task panicked"),
            "workflow interrupted: task panicked"
        );

        for reason in [
            GateVerdict::Applied.label(),
            GateVerdict::UnknownStage.label(),
            GateVerdict::Settled.label(),
            PauseVerdict::Applied.label(),
            PauseVerdict::UnknownStage.label(),
            PauseVerdict::AlreadyLaunched.label(),
        ] {
            assert!(
                !reason.chars().any(|c| "àâçéèêëîïôùûü".contains(c)),
                "un verdict user-facing ne parle plus français : {reason:?}"
            );
        }
    }

    /// Le trou que le round précédent a laissé : la traduction couvrait les
    /// helpers, pas les littéraux posés en ligne sur le même chemin. Ce scan
    /// lit la source des deux fichiers qui alimentent la bannière et refuse
    /// tout littéral accentué sur une ligne d'appel — un helper oublié se voit
    /// désormais sans qu'un humain relise le diff.
    #[test]
    fn no_banner_call_site_still_carries_a_french_literal() {
        const SOURCES: [(&str, &str); 2] = [
            ("mod.rs", include_str!("mod.rs")),
            ("app.rs", include_str!("app.rs")),
        ];
        const CALLS: [&str; 2] = ["push_mission_notice(", "push_action_notice("];

        for (name, source) in SOURCES {
            for (number, line) in source.lines().enumerate() {
                let code = line.split("//").next().unwrap_or(line);
                if !CALLS.iter().any(|call| code.contains(call)) {
                    continue;
                }
                assert!(
                    !code.chars().any(|c| "àâçéèêëîïôùûü«»".contains(c)),
                    "{name}:{} pousse encore une bannière française : {code:?}",
                    number + 1
                );
            }
        }
    }

    #[test]
    fn resolve_spec_errors_when_explicit_flag_path_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.md");

        let err = resolve_spec(Some(missing.clone())).expect_err("missing --spec must error");

        assert!(err.to_string().contains(&missing.display().to_string()));
    }

    #[test]
    fn resolve_spec_loads_explicit_flag_path_successfully() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("SPEC.md");
        std::fs::write(&path, "# Demo\ncorps").unwrap();

        let spec = resolve_spec(Some(path))
            .expect("existing --spec must load")
            .expect("Some(path) must resolve to Some(SpecDoc)");

        assert_eq!(spec.title, "Demo");
        assert_eq!(spec.body, "# Demo\ncorps");
    }

    fn line_text(line: &RoledLine) -> String {
        line.iter().map(|span| span.text.as_str()).collect()
    }

    /// The reader is the only thing that touches stdin, and the editor needs
    /// it whole: this locks the hand-off protocol (`suspended` → the reader
    /// confirms with `parked`, lifted → it goes back to polling) against the
    /// same check loop `input_thread` runs, minus the stdin poll.
    #[test]
    fn the_input_gate_parks_the_reader_then_gives_stdin_back() {
        let gate = Arc::new(InputGate::default());
        let reader = Arc::clone(&gate);
        let stop = Arc::new(AtomicBool::new(false));
        let reader_stop = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            while !reader_stop.load(Ordering::Acquire) {
                if !reader.park_if_suspended() {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        });

        assert!(gate.suspend(), "le lecteur confirme avoir lâché stdin");
        assert!(gate.parked.load(Ordering::Acquire));

        gate.resume();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while gate.parked.load(Ordering::Acquire) && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            !gate.parked.load(Ordering::Acquire),
            "le lecteur a repris stdin"
        );

        stop.store(true, Ordering::Release);
        handle.join().expect("reader thread");
    }

    /// BARRIER — a restore must operate on the store the session's snapshots
    /// were written to, never one derived from the process's current
    /// directory: a resumed session may legitimately run from elsewhere
    /// (`handle_resumed_session_workdir` lets the user decline switching
    /// back), and a cwd-derived store keys a different on-disk store — the
    /// session's own checkpoints become unrestorable and the pre-restore
    /// snapshot `git add -A`s an unrelated directory. The test's own cwd is
    /// the kaji repo, deliberately *not* the project being restored.
    #[tokio::test(flavor = "multi_thread")]
    async fn perform_restore_uses_the_passed_store_not_the_process_cwd() {
        use kaji::conversation::message::Message;
        use kaji::session::session_manager::SessionType;

        let data_root = tempfile::tempdir().unwrap();
        let project_root = tempfile::tempdir().unwrap();
        let session_root = tempfile::tempdir().unwrap();
        let _guard = env_lock::lock_env([(
            "KAJI_PATH_ROOT",
            Some(data_root.path().to_str().expect("utf8 temp path")),
        )]);
        let project = project_root.path();
        let store = CheckpointStore::for_project(project).expect("store for the session project");
        let session_manager = SessionManager::new(session_root.path().to_path_buf());
        let session = session_manager
            .create_session(
                project.to_path_buf(),
                "restore-cwd".to_string(),
                SessionType::User,
                Default::default(),
            )
            .await
            .unwrap();

        session_manager
            .add_message(&session.id, &Message::user().with_text("t1").with_id("m1"))
            .await
            .unwrap();
        std::fs::write(project.join("a.txt"), "v1").unwrap();
        let (checkpoint_id, tree) = store.snapshot("turn-1").unwrap();
        session_manager
            .append_event(
                &session.id,
                1,
                "checkpoint",
                &serde_json::json!({
                    "checkpoint_id": checkpoint_id.0,
                    "tree_sha": tree,
                    "captured": "pre_turn",
                    "boundary_message_id": "m1",
                })
                .to_string(),
            )
            .await
            .unwrap();
        std::fs::write(project.join("a.txt"), "v2").unwrap();

        let outcome = perform_restore(&store, &session_manager, &session.id, &checkpoint_id.0)
            .await
            .expect("restore must find the checkpoint in the session's own store");

        assert_eq!(outcome.restored_turn, 1);
        assert_eq!(
            std::fs::read_to_string(project.join("a.txt")).unwrap(),
            "v1",
            "le work-tree de la session est restauré, pas celui du cwd du process"
        );
    }

    #[test]
    fn checkpoints_lines_show_the_restorable_id_and_prompt_preview() {
        let events = vec![
            SessionEvent {
                id: 1,
                turn_seq: 1,
                ts_ms: 0,
                kind: "turn_start".into(),
                payload_json: r#"{"query_preview":"corrige le bug"}"#.into(),
            },
            SessionEvent {
                id: 2,
                turn_seq: 1,
                ts_ms: 0,
                kind: "checkpoint".into(),
                payload_json: r#"{"checkpoint_id":"a1b2c3d4e5f6","tree_sha":"t","captured":"pre_turn","boundary_message_id":"m1"}"#.into(),
            },
        ];

        let lines = checkpoints_lines(&events);

        assert_eq!(lines.len(), 1);
        let text = line_text(&lines[0]);
        assert!(
            text.contains("a1b2c3d4e5f6"),
            "sans l'id dans la ligne, /restore <id> est impossible à saisir : {text}"
        );
        assert!(text.contains("corrige le bug"), "aperçu du prompt : {text}");
    }

    /// La ligne sert au boot, à `/checkpoints` et à `/restore` : muette dès
    /// qu'un store existe, et muette aussi sans raison (un store absent sans
    /// refus explicite n'a rien à annoncer).
    #[test]
    fn checkpoints_disabled_line_speaks_only_for_an_explicit_refusal() {
        assert_eq!(
            checkpoints_disabled_line(false, Some("outside a git work tree")).as_deref(),
            Some("checkpoints disabled — outside a git work tree")
        );
        assert_eq!(checkpoints_disabled_line(false, None), None);
        assert_eq!(
            checkpoints_disabled_line(true, Some("home directory")),
            None
        );
    }

    #[test]
    fn checkpoints_lines_mark_pre_restore_snapshots() {
        let events = vec![SessionEvent {
            id: 3,
            turn_seq: 2,
            ts_ms: 0,
            kind: "checkpoint".into(),
            payload_json: r#"{"checkpoint_id":"fedcba987654","tree_sha":"t","captured":"pre_restore","boundary_message_id":"m9"}"#.into(),
        }];

        let lines = checkpoints_lines(&events);

        assert_eq!(lines.len(), 1);
        let text = line_text(&lines[0]);
        assert!(
            text.contains("pre-restore"),
            "un snapshot pre-restore doit être distinguable d'un pre-turn : {text}"
        );
        assert!(text.contains("fedcba987654"), "id restaurable : {text}");
    }

    #[test]
    fn is_pre_restore_checkpoint_only_matches_pre_restore_nets() {
        let events = vec![
            SessionEvent {
                id: 1,
                turn_seq: 1,
                ts_ms: 0,
                kind: "checkpoint".into(),
                payload_json: r#"{"checkpoint_id":"a1b2c3d4e5f6","tree_sha":"t","captured":"pre_restore","boundary_message_id":"m9"}"#.into(),
            },
            SessionEvent {
                id: 2,
                turn_seq: 1,
                ts_ms: 0,
                kind: "checkpoint".into(),
                payload_json: r#"{"checkpoint_id":"bbbbbbbbbbbb","tree_sha":"t","captured":"pre_turn"}"#.into(),
            },
        ];

        assert!(
            is_pre_restore_checkpoint(&events, "a1b2c3d4e5f6"),
            "le filet pre-restore doit être identifié comme fichiers-seule"
        );
        assert!(
            !is_pre_restore_checkpoint(&events, "bbbbbbbbbbbb"),
            "un checkpoint pre-turn n'est pas un filet"
        );
        assert!(
            !is_pre_restore_checkpoint(&events, "inconnu"),
            "un id absent ne doit pas matcher"
        );
        assert!(
            !is_pre_restore_checkpoint(
                &[SessionEvent {
                    id: 3,
                    turn_seq: 1,
                    ts_ms: 0,
                    kind: "checkpoint".into(),
                    payload_json: "pas du json".into(),
                }],
                "a1b2c3d4e5f6"
            ),
            "un payload illisible ne doit pas être un filet"
        );
    }

    #[test]
    fn seed_chat_replays_persisted_messages_into_chat_lines() {
        let mut app = App::new(None);
        let conversation = Conversation::new_unvalidated([
            Message::user().with_text("salut"),
            Message::assistant().with_text("bonjour"),
        ]);

        seed_chat(&mut app, &conversation);

        assert_eq!(app.chat.len(), 2);
        assert_eq!(app.chat[0].sender, Sender::User);
        assert_eq!(app.chat[0].text, "salut");
        assert_eq!(app.chat[1].sender, Sender::Agent);
        assert_eq!(app.chat[1].text, "bonjour");
    }

    #[test]
    fn resume_and_restore_hide_internal_context_but_keep_user_text() {
        use kaji::conversation::message::MessageMetadata;

        let user_text = "<turn-context>explain this example</turn-context>";
        let conversation = Conversation::new_unvalidated([
            Message::user().with_text("hello"),
            Message::user()
                .with_text("internal clock and working directory")
                .with_metadata(MessageMetadata::default().with_turn_context()),
            Message::assistant().with_text("ready"),
            Message::user().with_text(user_text),
        ]);
        let renderers: [fn(&mut App, &Conversation); 2] = [seed_chat, App::reseed_chat];
        for render in renderers {
            let mut app = App::new(None);
            render(&mut app, &conversation);
            assert_eq!(app.chat.len(), 3);
            assert_eq!(app.chat[0].text, "hello");
            assert_eq!(app.chat[1].text, "ready");
            assert_eq!(app.chat[2].text, user_text);
            assert_eq!(conversation.messages().len(), 4);
        }
    }

    /// `show_thinking` defaults off — a persisted `Thinking` block replayed
    /// via `--resume` must be dropped the same way it would be live,
    /// instead of surfacing reasoning the user never opted into seeing.
    #[test]
    fn seed_chat_drops_persisted_thinking_blocks_when_show_thinking_is_off_by_default() {
        let mut app = App::new(None);
        let mut thinking_msg = Message::assistant().with_thinking("raisonnement persisté", "sig");
        thinking_msg.id = Some("m1".to_string());
        let conversation = Conversation::new_unvalidated([thinking_msg]);

        assert!(!app.show_thinking);
        seed_chat(&mut app, &conversation);

        assert!(!app
            .chat
            .iter()
            .any(|l| matches!(l.sender, Sender::Thinking)));
    }

    #[test]
    fn seed_chat_replays_tool_request_and_response_pair() {
        let mut app = App::new(None);
        let conversation = Conversation::new_unvalidated([
            Message::assistant()
                .with_tool_request("t1", Ok(rmcp::model::CallToolRequestParams::new("shell"))),
            Message::user()
                .with_tool_response("t1", Ok(rmcp::model::CallToolResult::success(vec![]))),
        ]);

        seed_chat(&mut app, &conversation);

        assert!(app
            .chat
            .iter()
            .any(|l| l.text.contains('✓') && l.text.contains("shell")));
        assert!(!app.chat.iter().any(|l| l.tool.is_some()));
    }

    #[test]
    fn seed_chat_closes_unmatched_tool_request_as_interrupted() {
        let mut app = App::new(None);
        let conversation = Conversation::new_unvalidated([Message::assistant()
            .with_tool_request("t1", Ok(rmcp::model::CallToolRequestParams::new("shell")))]);

        seed_chat(&mut app, &conversation);

        assert!(!app.chat.iter().any(|l| l.tool.is_some()));
        assert!(app
            .chat
            .iter()
            .any(|l| l.text.contains("interrupted") && l.text.contains("shell")));
    }

    /// Finding 1: a session interrupted mid-approval persists its
    /// `ActionRequired`/`ToolConfirmation` block (agent.rs adds it before
    /// yielding). Replaying it via `--resume` must not reopen the modal —
    /// the confirmation channel behind it is dead, so `y`/`n` would go
    /// nowhere and swallow all input.
    #[test]
    fn seed_chat_clears_stale_tool_approval_left_by_an_interrupted_resume() {
        let mut app = App::new(None);
        let conversation = Conversation::new_unvalidated([Message::assistant()
            .with_action_required(
                "req-1".to_string(),
                "shell".to_string(),
                Default::default(),
                Some("exécuter `rm -rf /tmp/x` ?".to_string()),
            )]);

        seed_chat(&mut app, &conversation);

        assert!(app.tool_approval.is_none());
    }

    /// Finding 2: after Esc cancels a running turn mid-tool-call (or the
    /// stream ends with a tool pending), the 工 spinner must not stay frozen
    /// forever — `teardown_turn` is the shared cleanup every stream-end site
    /// in `event_loop` calls, and it must close orphaned tool lines the same
    /// way `close_orphaned_tool_requests` already does for `--resume`.
    #[test]
    fn teardown_turn_closes_orphaned_tool_line_left_pending_by_a_cancelled_or_errored_stream() {
        let mut app = App::new(None);
        let req_msg = Message::assistant()
            .with_tool_request("t1", Ok(rmcp::model::CallToolRequestParams::new("shell")));
        app.apply_agent_event(&AgentEvent::Message(req_msg));
        assert!(
            app.chat.iter().any(|l| l.tool.is_some()),
            "tool line starts pending"
        );

        teardown_turn(&mut app);

        assert!(
            !app.chat.iter().any(|l| l.tool.is_some()),
            "spinner must not stay frozen after teardown"
        );
        assert!(app.chat.iter().any(|l| l.text.contains('✗')
            && l.text.contains("shell")
            && l.text.contains("interrupted")));
    }

    #[tokio::test]
    async fn resume_surfaces_an_interrupted_turn_marker() {
        use kaji::config::KajiMode;
        use kaji::session::SessionType;

        let temp_dir = tempfile::tempdir().unwrap();
        let sm = SessionManager::new(temp_dir.path().to_path_buf());
        let sid = sm
            .create_session(
                PathBuf::from("/tmp"),
                "s".to_string(),
                SessionType::User,
                KajiMode::default(),
            )
            .await
            .unwrap()
            .id;
        sm.append_event(&sid, 1, "turn_start", r#"{"query_preview":"q1"}"#)
            .await
            .unwrap();
        sm.append_event(&sid, 1, "message", "{}").await.unwrap();

        let mut app = App::new(None);
        apply_interrupted_turn_marker(&mut app, sm.last_turn_is_interrupted(&sid).await);

        assert!(app
            .chat
            .iter()
            .any(|l| l.sender == Sender::System && l.text.contains("turn interrupted")));
    }

    #[tokio::test]
    async fn resume_stays_silent_when_last_turn_closed_cleanly() {
        use kaji::config::KajiMode;
        use kaji::session::SessionType;

        let temp_dir = tempfile::tempdir().unwrap();
        let sm = SessionManager::new(temp_dir.path().to_path_buf());
        let sid = sm
            .create_session(
                PathBuf::from("/tmp"),
                "s".to_string(),
                SessionType::User,
                KajiMode::default(),
            )
            .await
            .unwrap()
            .id;
        sm.append_event(&sid, 1, "turn_start", r#"{"query_preview":"q1"}"#)
            .await
            .unwrap();
        sm.append_event(&sid, 1, "turn_end", "{}").await.unwrap();

        let mut app = App::new(None);
        apply_interrupted_turn_marker(&mut app, sm.last_turn_is_interrupted(&sid).await);

        assert!(!app.chat.iter().any(|l| l.text.contains("turn interrupted")));
    }

    /// I1 : quitter la TUI (`q`, `Ctrl+C`, terminal fermé) droppait le
    /// `JoinHandle` du workflow en vol — tâche détachée, DAG jamais annulé,
    /// donc ni `workflow_done` ni `turn_end`. La session restait porteuse d'un
    /// `turn_start` exclusif (tout `/workflow` suivant s'y heurtait) et son
    /// journal, tronqué, était refusé au rejeu. La sortie annule et attend.
    #[tokio::test]
    async fn quitting_the_tui_closes_the_journal_of_the_workflow_in_flight() {
        use kaji::config::KajiMode;
        use kaji::replay::cursor::EventCursor;
        use kaji::session::SessionType;
        use kaji::workflow::{AgentRunRequest, AgentRunner, StageState, WorkflowExecutor};
        use tokio_util::sync::CancellationToken;

        /// Un agent qui ne rend la main que coupé : sans lui, le DAG finirait
        /// tout seul et la sortie n'aurait rien à annuler.
        struct HangingRunner;

        #[async_trait::async_trait]
        impl AgentRunner for HangingRunner {
            async fn prepare(&self, _request: &AgentRunRequest) -> Result<String, String> {
                Ok("enfant".to_string())
            }

            async fn run(
                &self,
                _request: AgentRunRequest,
                _session_id: &str,
                cancel: CancellationToken,
            ) -> Result<String, String> {
                cancel.cancelled().await;
                Err("cancelled".to_string())
            }
        }

        let temp_dir = tempfile::tempdir().unwrap();
        let session_manager = Arc::new(SessionManager::new(temp_dir.path().join("data")));
        let session_id = session_manager
            .create_session(
                temp_dir.path().to_path_buf(),
                "s".to_string(),
                SessionType::User,
                KajiMode::default(),
            )
            .await
            .unwrap()
            .id;

        let spec = kaji_core::workflow::WorkflowSpec::from_yaml(
            "name: revue\nstages:\n  - name: collecte\n    agents:\n      - name: scanner\n        prompt: scanne\n",
        )
        .unwrap();
        let recorder = kaji::workflow::events::WorkflowRecorder::open(
            Arc::clone(&session_manager),
            session_id.clone(),
            &spec.name,
        )
        .await
        .unwrap();
        let executor = WorkflowExecutor::new(
            spec,
            Arc::new(HangingRunner),
            recorder,
            session_id.clone(),
            temp_dir.path().to_path_buf(),
        )
        .unwrap();
        let live = LiveWorkflow {
            handle: executor.handle(),
            run: tokio::spawn(executor.run()),
        };

        // L'annulation n'a de sens qu'une fois l'agent réellement en vol.
        for _ in 0..200 {
            if live.handle.snapshot().stages[0].state == StageState::Running {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(
            live.handle.snapshot().stages[0].state,
            StageState::Running,
            "l'agent doit tourner avant qu'on quitte"
        );

        shutdown_workflow(live).await;

        let events = session_manager.session_events(&session_id).await.unwrap();
        let kinds: Vec<&str> = events.iter().map(|event| event.kind.as_str()).collect();
        assert!(
            kinds.contains(&"workflow_done"),
            "le workflow doit conclure : {kinds:?}"
        );
        assert_eq!(
            kinds.last(),
            Some(&"turn_end"),
            "le tour d'orchestration doit se refermer : {kinds:?}"
        );
        assert!(
            EventCursor::load(&session_manager, &session_id)
                .await
                .is_ok(),
            "le journal doit rester rejouable après un Ctrl+C"
        );
    }

    #[test]
    fn interrupted_turn_line_includes_event_count_and_query_preview() {
        let it = InterruptedTurn {
            turn_seq: 2,
            event_count: 3,
            query_preview: Some("q2".to_string()),
        };

        let line = interrupted_turn_line(&it);

        assert!(line.contains("turn interrupted"));
        assert!(line.contains('3'));
        assert!(line.contains("q2"));
    }

    #[test]
    fn interrupted_turn_line_sanitizes_control_chars_in_preview() {
        let it = InterruptedTurn {
            turn_seq: 2,
            event_count: 1,
            query_preview: Some("line one\nline two\x1bmalicious".to_string()),
        };

        let line = interrupted_turn_line(&it);

        assert!(
            !line.contains('\n'),
            "a raw newline must not reach the single-line system message: {line:?}"
        );
        assert!(
            !line.contains('\x1b'),
            "a raw ESC must not reach the terminal unsanitized: {line:?}"
        );
        assert!(line.contains("line one"));
        assert!(line.contains("line two"));
        assert!(line.contains("malicious"));
    }

    /// ⛔ BARRIÈRE — un goal coupé net (crash, kill) est signalé au resume,
    /// jamais relancé tout seul.
    #[tokio::test]
    async fn resume_warns_about_a_goal_left_without_its_end_event() {
        use kaji::config::KajiMode;
        use kaji::session::SessionType;

        let temp_dir = tempfile::tempdir().unwrap();
        let sm = SessionManager::new(temp_dir.path().to_path_buf());
        let sid = sm
            .create_session(
                PathBuf::from("/tmp"),
                "s".to_string(),
                SessionType::User,
                KajiMode::default(),
            )
            .await
            .unwrap()
            .id;
        sm.append_event(
            &sid,
            1,
            "goal_start",
            r#"{"condition":"les tests passent","max_iterations":10}"#,
        )
        .await
        .unwrap();
        sm.append_event(
            &sid,
            1,
            "goal_iteration",
            r#"{"iteration":2,"verdict":"continue","feedback":"il reste X"}"#,
        )
        .await
        .unwrap();

        let mut app = App::new(None);
        apply_interrupted_goal_marker(&mut app, &sm, &sid).await;

        let line = app
            .chat
            .iter()
            .find(|l| l.text.contains("goal interrupted"))
            .expect("une ligne d'avertissement");
        assert!(line.text.contains("les tests passent"), "{}", line.text);
        assert!(line.text.contains("2/10"), "{}", line.text);
        assert!(line.text.contains("/goal <condition>"), "{}", line.text);
    }

    #[tokio::test]
    async fn resume_stays_silent_when_the_goal_ended_cleanly() {
        use kaji::config::KajiMode;
        use kaji::session::SessionType;

        let temp_dir = tempfile::tempdir().unwrap();
        let sm = SessionManager::new(temp_dir.path().to_path_buf());
        let sid = sm
            .create_session(
                PathBuf::from("/tmp"),
                "s".to_string(),
                SessionType::User,
                KajiMode::default(),
            )
            .await
            .unwrap()
            .id;
        sm.append_event(
            &sid,
            1,
            "goal_start",
            r#"{"condition":"c","max_iterations":10}"#,
        )
        .await
        .unwrap();
        sm.append_event(&sid, 1, "goal_end", r#"{"outcome":"met","iteration":1}"#)
            .await
            .unwrap();

        let mut app = App::new(None);
        apply_interrupted_goal_marker(&mut app, &sm, &sid).await;

        assert!(!app.chat.iter().any(|l| l.text.contains("goal interrupted")));
    }

    #[tokio::test]
    async fn goal_events_are_journaled_on_the_current_turn() {
        use kaji::config::KajiMode;
        use kaji::session::SessionType;

        let temp_dir = tempfile::tempdir().unwrap();
        let sm = SessionManager::new(temp_dir.path().to_path_buf());
        let sid = sm
            .create_session(
                PathBuf::from("/tmp"),
                "s".to_string(),
                SessionType::User,
                KajiMode::default(),
            )
            .await
            .unwrap()
            .id;
        sm.append_event(&sid, 1, "turn_start", "{}").await.unwrap();

        let mut app = App::new(None);
        app.goal_set("les tests passent", 4);
        persist_goal_events(&sm, &sid, &mut app).await;

        let events = sm.events_for_session(&sid).await.unwrap();
        let start = events
            .iter()
            .find(|e| e.kind == "goal_start")
            .expect("un goal_start journalisé");
        assert_eq!(start.turn_seq, 1, "le tour courant, pas le suivant");
        assert!(start.payload_json.contains("les tests passent"));
        assert!(app.take_goal_events().is_empty(), "la file est drainée");
    }

    #[test]
    fn goal_max_iterations_reads_the_env_and_falls_back_on_the_default() {
        {
            let _guard = env_lock::lock_env([("KAJI_GOAL_MAX_ITERATIONS", Some("3"))]);
            assert_eq!(goal_max_iterations(), 3);
        }
        let _guard = env_lock::lock_env([("KAJI_GOAL_MAX_ITERATIONS", None::<&str>)]);
        assert_eq!(
            goal_max_iterations(),
            kaji_core::goal::DEFAULT_MAX_ITERATIONS
        );
    }

    #[test]
    fn apply_interrupted_turn_marker_stays_silent_on_read_error() {
        let mut app = App::new(None);

        apply_interrupted_turn_marker(&mut app, Err(anyhow::anyhow!("boom")));

        assert!(app.chat.is_empty());
    }

    /// `seed_chat` ne stocke plus qu'un rôle : le thème actif au replay ne
    /// fige rien, la couleur est résolue au draw (`ui::push_rendered_lines`).
    #[test]
    fn a_replayed_error_line_keeps_its_role_whatever_the_theme_at_seed_time() {
        let _theme = theme::test_guard();

        theme::set_active("zen").unwrap();
        let zen = seeded_error_role();
        theme::set_active("nord").unwrap();
        let nord = seeded_error_role();

        assert_eq!(zen, Some(SpanRole::Error));
        assert_eq!(zen, nord);
    }

    fn seeded_error_role() -> Option<SpanRole> {
        use kaji::conversation::message::MessageErrorKind;

        let mut app = App::new(None);
        let conversation = Conversation::new_unvalidated([
            Message::assistant().with_error(MessageErrorKind::Other, "boom")
        ]);
        seed_chat(&mut app, &conversation);
        app.chat
            .iter()
            .find_map(|line| Some(line.rendered.as_ref()?.first()?.first()?.role))
    }

    #[tokio::test]
    async fn the_working_dir_comes_from_the_session_not_the_process_cwd() {
        use kaji::config::KajiMode;
        use kaji::session::SessionType;

        let temp_dir = tempfile::tempdir().unwrap();
        let project = temp_dir.path().join("projet");
        std::fs::create_dir_all(&project).unwrap();
        let sm = SessionManager::new(temp_dir.path().to_path_buf());
        let sid = sm
            .create_session(
                project.clone(),
                "s".to_string(),
                SessionType::User,
                KajiMode::default(),
            )
            .await
            .unwrap()
            .id;

        assert_eq!(session_working_dir(&sm, &sid).await, project);
    }

    /// Fixture image: eight bytes of PNG header, enough for a real base64
    /// payload without carrying a picture into the repo.
    const PNG_FIXTURE: [u8; 8] = [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];

    /// S1 — `@capture.png` leaves the text alone and rides as multimodal
    /// content, with a placeholder line so the transcript shows what left.
    #[test]
    fn an_image_mention_becomes_multimodal_content_and_a_placeholder_line() {
        use base64::Engine as _;
        use kaji::conversation::message::MessageContentBlock;

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("capture.png"), PNG_FIXTURE).unwrap();
        let mut app = App::new(None);

        let message = user_message(&mut app, "décris @capture.png", dir.path());

        assert_eq!(message.as_concat_text(), "décris @capture.png");
        let images: Vec<_> = message
            .content
            .iter()
            .filter_map(|block| match block {
                MessageContentBlock::Image(image) => Some(image),
                _ => None,
            })
            .collect();
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].mime_type, "image/png");
        assert_eq!(
            base64::prelude::BASE64_STANDARD
                .decode(&images[0].data)
                .unwrap(),
            PNG_FIXTURE
        );
        assert!(
            app.chat
                .iter()
                .any(|line| line.text.contains("画 capture.png (8 B)")),
            "{:?}",
            app.chat.iter().map(|l| &l.text).collect::<Vec<_>>()
        );
    }

    /// Cap dépassé : la ligne d'erreur part dans le chat, l'image n'est pas
    /// attachée, et le message lui-même est envoyé tel quel.
    #[test]
    fn a_refused_image_leaves_the_message_intact_and_says_why() {
        use kaji::conversation::message::MessageContentBlock;

        let dir = tempfile::tempdir().unwrap();
        for name in ["a.png", "b.png", "c.png", "d.png"] {
            std::fs::write(dir.path().join(name), PNG_FIXTURE).unwrap();
        }
        let mut app = App::new(None);

        let message = user_message(&mut app, "@a.png @b.png @c.png @d.png", dir.path());

        assert_eq!(
            message
                .content
                .iter()
                .filter(|block| matches!(block, MessageContentBlock::Image(_)))
                .count(),
            3
        );
        assert_eq!(message.as_concat_text(), "@a.png @b.png @c.png @d.png");
        assert!(
            app.chat
                .iter()
                .any(|line| line.text.contains("d.png") && line.text.contains("not attached")),
            "{:?}",
            app.chat.iter().map(|l| &l.text).collect::<Vec<_>>()
        );
    }

    /// Le `Tab` du finder n'a pas de chemin à lui : il pose `@chemin` dans le
    /// composer, donc une image suit exactement la même expansion qu'une
    /// mention tapée.
    #[test]
    fn the_finder_attach_gesture_feeds_the_same_image_path() {
        use kaji::conversation::message::MessageContentBlock;

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("capture.png"), PNG_FIXTURE).unwrap();
        let mut app = App::new(None);
        app.attach_mention("capture.png");

        let submitted = app.input.trim().to_string();
        let message = user_message(&mut app, &submitted, dir.path());

        assert_eq!(submitted, "@capture.png");
        assert!(message
            .content
            .iter()
            .any(|block| matches!(block, MessageContentBlock::Image(_))));
    }

    /// `/goal corriger @notes.md` must reach the agent with the file attached,
    /// exactly like the same text submitted as a message — while the goal
    /// itself keeps the raw condition it reports and evaluates.
    #[test]
    fn goal_expands_the_mentions_of_its_condition_into_the_first_work_prompt() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("notes.md"), "corps du fichier").unwrap();
        let mut app = App::new(None);

        let message = goal_work_message(&mut app, "corriger @notes.md", dir.path())
            .expect("message de travail");

        let text = message.as_concat_text();
        assert!(text.contains("corps du fichier"), "{text}");
        assert_eq!(
            app.goal.as_ref().expect("un but").condition,
            "corriger @notes.md"
        );
    }

    #[tokio::test]
    async fn submitted_goal_and_queued_prompts_share_async_attachment_preparation() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join("notes du jour.md"),
            "SHARED_ATTACHMENT",
        )
        .unwrap();
        let reader = attachments::Reader::new().unwrap();
        let mut app = App::new(None);
        app.attach_mention("notes du jour.md");
        let text = app.input.trim().to_owned();
        assert_eq!(text, "@\"notes du jour.md\"");
        let mut cancel = None;
        let mut pending = begin_submission(&mut app, &reader, &text, directory.path(), &mut cancel);
        assert!(app.turn_pending && cancel.is_none());
        let PreparedTurn::Attachments(expansion) = pending.next().await.unwrap() else {
            panic!("preparation first")
        };
        let message = prepared_message(&mut app, expansion);
        assert!(message.as_concat_text().contains("SHARED_ATTACHMENT"));

        let condition = "read @\"notes du jour.md\"";
        let prompt = app.goal_set(condition, 1).unwrap();
        let mut pending =
            begin_submission(&mut app, &reader, &prompt, directory.path(), &mut cancel);
        let PreparedTurn::Attachments(expansion) = pending.next().await.unwrap() else {
            panic!("preparation first")
        };
        assert!(prepared_message(&mut app, expansion)
            .as_concat_text()
            .contains("SHARED_ATTACHMENT"));
        assert_eq!(app.goal.as_ref().unwrap().condition, condition);

        app.steer_queue.push(condition.to_owned());
        let mut pending = None;
        assert!(flush_steer_queue(
            &mut app,
            &mut pending,
            &mut cancel,
            directory.path(),
            &reader
        ));
        let PreparedTurn::Attachments(expansion) = pending.as_mut().unwrap().next().await.unwrap()
        else {
            panic!("preparation first")
        };
        assert!(expansion.text.contains("SHARED_ATTACHMENT"));
        assert!(app.next_steer().is_none());
    }

    #[tokio::test]
    async fn a_dropped_preparation_cannot_publish_image_placeholders_or_refusals() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("capture.png"), PNG_FIXTURE).unwrap();
        std::fs::write(directory.path().join("bad.docx"), "invalid ZIP").unwrap();
        let reader = attachments::Reader::new().unwrap();
        let mut app = App::new(None);
        let mut cancel = None;
        let pending = begin_submission(
            &mut app,
            &reader,
            "@capture.png @bad.docx",
            directory.path(),
            &mut cancel,
        );
        drop(pending);
        assert!(app.chat.is_empty());
        let mut next = begin_submission(
            &mut app,
            &reader,
            "plain message",
            directory.path(),
            &mut cancel,
        );
        let PreparedTurn::Attachments(expansion) = next.next().await.unwrap() else {
            panic!("preparation first")
        };
        assert_eq!(
            prepared_message(&mut app, expansion).as_concat_text(),
            "plain message"
        );
        assert!(app.chat.is_empty());
    }

    #[test]
    fn ledger_refresh_keeps_events_during_reads_and_retries_stale_generations() {
        let mut refresh = LedgerRefresh::new();
        let start = refresh.next;
        assert!(refresh.ready(start, false));
        refresh.started(0, start);
        refresh.request();
        assert!(!refresh.ready(start + Duration::from_millis(750), true));
        assert!(refresh.accept(0));
        assert!(!refresh.ready(start + Duration::from_millis(749), false));
        assert!(refresh.ready(start + Duration::from_millis(750), false));
        refresh.started(0, start + Duration::from_millis(750));
        assert!(!refresh.accept(1));
        assert!(refresh.dirty);
    }

    #[tokio::test]
    async fn oversized_docker_producer_stops_before_timeout_with_stderr_open() {
        let mut command = tokio::process::Command::new("sh");
        command.args(["-c", "while :; do printf '%08000d' 0; done"]);
        let output =
            tokio::time::timeout(Duration::from_secs(2), docker_output_command(&mut command))
                .await
                .unwrap()
                .unwrap();
        assert!(output.truncated);
        assert_eq!(output.stdout.len(), 64 * 1024);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn docker_timeout_kills_its_descendant_group() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("child-survived");
        let mut command = tokio::process::Command::new("sh");
        command
            .args(["-c", r#"(sleep 0.3; printf alive > "$1") & wait"#, "sh"])
            .arg(&marker);
        assert!(tokio::time::timeout(
            Duration::from_millis(80),
            docker_output_command(&mut command)
        )
        .await
        .is_err());
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(!marker.exists(), "descendant survived timeout");
    }

    #[test]
    fn failed_status_refresh_clears_context_without_touching_newer_usage() {
        let mut app = App::new(None);
        app.context_used = Some(100);
        app.context_limit = Some(1000);
        app.tokens_total_in = 42;
        app.cost_total = Some(0.5);
        apply_status_snapshot(
            &mut app,
            StatusSnapshot {
                model: None,
                context: None,
            },
        );
        assert_eq!(app.context_used, None);
        assert_eq!(app.context_limit, None);
        assert_eq!(app.tokens_total_in, 42);
        assert_eq!(app.cost_total, Some(0.5));
        apply_usage_snapshot(&mut app, None);
        assert!(!app.usage_ready);
        assert_eq!(app.cost_total, None);
    }

    #[test]
    fn docker_failure_summary_is_short_and_omits_socket_details() {
        let line = docker_failure_summary(
            "failed to connect unix:///Users/person/.colima/default/docker.sock: no such file",
        );
        assert!(line.contains("Colima"));
        assert!(line.contains("/docker details"));
        assert!(!line.contains("/Users/"));
    }

    #[test]
    fn persisted_status_snapshots_replace_totals_and_preserve_partial_coverage() {
        let mut app = App::new(None);
        app.tokens_total_in = 900;
        app.cost_total = Some(90.0);
        let snapshot = || StatusSnapshot {
            model: Some("actual-model".to_string()),
            context: Some((42, None)),
        };
        let usage = || {
            Some(kaji::session::session_manager::SessionUsageTotals {
                accumulated_usage: kaji::providers::base::Usage::new(Some(100), Some(20), None),
                accumulated_cost: Some(0.001),
                priced_entries: 1,
                unpriced_entries: 1,
                coverage_unknown: false,
            })
        };
        apply_usage_snapshot(&mut app, usage());
        apply_status_snapshot(&mut app, snapshot());
        apply_usage_snapshot(&mut app, usage());
        assert_eq!(app.tokens_total_in, 100);
        assert_eq!(app.cost_total, Some(0.001));
        assert!(app.cost_partial);
        assert_eq!(app.context_limit, None);
        assert_eq!(app.model, "actual-model");
    }

    #[test]
    fn maybe_push_welcome_shows_banner_on_empty_chat() {
        let mut app = App::new(None);

        maybe_push_welcome(&mut app);

        assert!(!app.chat.is_empty());
    }

    #[test]
    fn startup_fits_without_scrolling_and_keeps_the_mode_and_help_visible() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        for mode in [
            KajiMode::Approve,
            KajiMode::SmartApprove,
            KajiMode::Auto,
            KajiMode::Chat,
        ] {
            for (width, height) in [(60, 24), (80, 24), (120, 30)] {
                let mut app = App::new(None);
                app.kaji_mode = mode;
                maybe_push_welcome(&mut app);

                let mut terminal =
                    Terminal::new(TestBackend::new(width, height)).expect("terminal");
                terminal.draw(|frame| ui::draw(frame, &app)).expect("draw");
                let buffer = terminal.backend().buffer();
                let content = (0..height)
                    .map(|y| {
                        (0..width)
                            .map(|x| buffer[(x, y)].symbol())
                            .collect::<String>()
                    })
                    .collect::<Vec<_>>()
                    .join("\n");

                assert_eq!(app.chat_overflow.get(), 0, "{width}x{height}: {content}");
                for hint in [
                    "welcome to kaji",
                    "Enter to send",
                    "/help",
                    "@ attach a file",
                    "Shift+Tab",
                ] {
                    assert!(content.contains(hint), "{hint} missing: {content}");
                }
                assert!(
                    content.contains(&format!("mode: {}", app::kaji_mode_badge(mode))),
                    "{content}"
                );
                assert!(!content.contains("/workflow"), "{content}");
                assert!(!content.contains("navigation"), "{content}");
            }
        }
    }

    #[test]
    fn maybe_push_welcome_stays_silent_after_replayed_history() {
        let mut app = App::new(None);
        let conversation = Conversation::new_unvalidated([Message::user().with_text("salut")]);
        seed_chat(&mut app, &conversation);
        let count_before = app.chat.len();

        maybe_push_welcome(&mut app);

        assert_eq!(app.chat.len(), count_before);
    }

    fn welcome_text(app: &App) -> String {
        app.chat
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Le mode est une information de sécurité : au premier démarrage la
    /// session dit en clair ce qu'il autorise, et par où en changer.
    #[test]
    fn maybe_push_welcome_says_what_the_current_mode_allows() {
        let mut app = App::new(None);
        app.kaji_mode = KajiMode::Approve;

        maybe_push_welcome(&mut app);

        let text = welcome_text(&app);
        assert!(text.contains(&app::mode_line(KajiMode::Approve)), "{text}");
        assert!(text.contains("Shift+Tab to change"), "{text}");
    }

    /// Renders `app` against a fixed-size `TestBackend` and returns each row
    /// as a plain string, one cell per character — wide-glyph continuation
    /// cells come back empty from `symbol()` and fall back to a space here,
    /// which keeps column offsets in the returned strings matching terminal
    /// columns 1:1.
    fn rendered_rows(app: &App) -> Vec<String> {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let backend = TestBackend::new(120, 60);
        let mut terminal = Terminal::new(backend).expect("test backend terminal");
        terminal
            .draw(|frame| ui::draw(frame, app))
            .expect("draw must succeed against a TestBackend");
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol().chars().next().unwrap_or(' '))
                    .collect::<String>()
            })
            .collect()
    }

    fn welcome_line_fg(app: &App, needle: &str) -> ratatui::style::Color {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let backend = TestBackend::new(120, 60);
        let mut terminal = Terminal::new(backend).expect("test backend terminal");
        terminal
            .draw(|frame| ui::draw(frame, app))
            .expect("draw must succeed against a TestBackend");
        let buffer = terminal.backend().buffer();
        let target = needle.chars().next().expect("non-empty needle");

        for (y, row) in rendered_rows(app).iter().enumerate() {
            if !row.contains(needle) {
                continue;
            }
            for x in 0..buffer.area.width {
                if buffer[(x, y as u16)].symbol() == target.to_string() {
                    return buffer[(x, y as u16)].fg;
                }
            }
        }
        panic!("row containing {needle:?} not found in rendered buffer");
    }

    #[test]
    fn startup_invitation_is_readable_and_secondary_hints_are_dim() {
        let _theme = theme::test_guard();
        let mut app = App::new(None);

        push_startup_welcome(&mut app);

        assert_eq!(
            welcome_line_fg(&app, "Describe a task"),
            theme::text_color(),
        );
        assert_eq!(welcome_line_fg(&app, "/help"), theme::active().muted,);
    }
    mod model_switching {
        use super::*;
        use crate::session::model_switch::test_support::{fixture, persisted, serve_models};

        fn openai(model: &str) -> (String, String) {
            ("openai".to_string(), model.to_string())
        }

        fn request(provider: Option<&str>, model: &str) -> SwitchRequest {
            SwitchRequest {
                provider: provider.map(str::to_string),
                model: Some(model.to_string()),
            }
        }

        fn status_bar(app: &App) -> String {
            use ratatui::backend::TestBackend;
            let mut terminal = ratatui::Terminal::new(TestBackend::new(120, 10)).unwrap();
            terminal.draw(|frame| ui::draw(frame, app)).unwrap();
            let buffer = terminal.backend().buffer();
            let y = buffer.area.height - 1;
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect()
        }

        fn last_line(app: &App) -> String {
            app.chat
                .last()
                .map(|line| line.text.clone())
                .unwrap_or_default()
        }

        async fn check(
            agent: &Arc<Agent>,
            session_id: &str,
            request: SwitchRequest,
        ) -> Result<Result<Prepared, String>, tokio::task::JoinError> {
            Ok(check_model_switch(Arc::clone(agent), session_id.to_string(), request, None).await)
        }

        #[tokio::test]
        async fn a_switch_asked_during_a_turn_waits_for_its_end_then_shows_on_the_status_bar() {
            let host = serve_models(&["gpt-4.1", "gpt-4o", "gpt-4o-mini"]).await;
            let _env = env_lock::lock_env([
                ("OPENAI_API_KEY", Some("test-key")),
                ("OPENAI_HOST", Some(host.as_str())),
                ("KAJI_DISABLE_KEYRING", Some("1")),
            ]);
            let fixture = fixture("gpt-4.1", None).await;
            let mut app = App::new(None);
            app.model = "gpt-4.1".to_string();
            app.context_used = Some(64_000);
            app.context_limit = Some(1_000_000);
            app.turn_active = true;
            let mut queued = None;

            let checked = check(&fixture.agent, &fixture.session_id, request(None, "gpt-4o")).await;
            let applied = take_checked_switch(
                &mut app,
                &fixture.agent,
                &fixture.session_id,
                &mut queued,
                checked,
            )
            .await;

            assert!(!applied);
            assert_eq!(
                last_line(&app),
                "model: openai/gpt-4o applies to the next turn"
            );
            assert_eq!(persisted(&fixture).await, openai("gpt-4.1"));
            assert_eq!(app.model, "gpt-4.1");
            assert!(status_bar(&app).contains("gpt-4.1"));

            app.turn_active = false;
            assert!(
                apply_queued_switch(&mut app, &fixture.agent, &fixture.session_id, &mut queued)
                    .await
            );
            assert!(queued.is_none());
            assert_eq!(persisted(&fixture).await, openai("gpt-4o"));
            assert_eq!(app.model, "gpt-4o");
            assert_eq!(last_line(&app), "model: openai/gpt-4o (was openai/gpt-4.1)");
            let limit = app.context_limit.expect("the new window is shown at once");
            assert_ne!(limit, 1_000_000);
            let bar = status_bar(&app);
            let percent = ((64_000.0 / limit as f64) * 100.0).round() as u64;
            assert!(bar.contains("gpt-4o"), "{bar}");
            assert!(bar.contains(&format!("ctx {percent}%")), "{bar}");
            assert_eq!(
                session_model(&fixture.agent, &fixture.session_id).await,
                openai("gpt-4o"),
                "/cost and /context read the session's model"
            );
        }

        #[tokio::test]
        async fn an_idle_switch_applies_at_once_and_a_second_one_replaces_a_queued_one() {
            let host = serve_models(&["gpt-4.1", "gpt-4o", "gpt-4o-mini"]).await;
            let _env = env_lock::lock_env([
                ("OPENAI_API_KEY", Some("test-key")),
                ("OPENAI_HOST", Some(host.as_str())),
                ("KAJI_DISABLE_KEYRING", Some("1")),
            ]);
            let fixture = fixture("gpt-4.1", None).await;
            let mut app = App::new(None);
            let mut queued = None;

            let checked = check(&fixture.agent, &fixture.session_id, request(None, "gpt-4o")).await;
            assert!(
                take_checked_switch(
                    &mut app,
                    &fixture.agent,
                    &fixture.session_id,
                    &mut queued,
                    checked
                )
                .await
            );
            assert_eq!(persisted(&fixture).await, openai("gpt-4o"));

            app.turn_pending = true;
            for model in ["gpt-4o-mini", "gpt-4.1"] {
                let checked = check(
                    &fixture.agent,
                    &fixture.session_id,
                    request(Some("openai"), model),
                )
                .await;
                take_checked_switch(
                    &mut app,
                    &fixture.agent,
                    &fixture.session_id,
                    &mut queued,
                    checked,
                )
                .await;
            }
            assert!(
                app.chat
                    .iter()
                    .any(|line| line.text
                        == "replaces the switch to openai/gpt-4o-mini asked earlier")
            );
            assert_eq!(
                queued.as_ref().map(PreparedSwitch::target).as_deref(),
                Some("openai/gpt-4.1")
            );
            assert_eq!(persisted(&fixture).await, openai("gpt-4o"));
        }

        #[tokio::test]
        async fn every_refusal_is_one_line_and_keeps_the_session_on_its_model() {
            let host = serve_models(&["gpt-4.1", "gpt-4o", "gpt-4o-mini", "o3"]).await;
            let _env = env_lock::lock_env([
                ("OPENAI_API_KEY", Some("test-key")),
                ("OPENAI_HOST", Some(host.as_str())),
                ("ANTHROPIC_API_KEY", None),
                ("KAJI_DISABLE_KEYRING", Some("1")),
            ]);
            let open = fixture("gpt-4.1", None).await;
            let locked = fixture(
                "gpt-4.1",
                Some(kaji::config::ModelLock::new(
                    Some("openai"),
                    Some("gpt-4.1"),
                    "/etc/kaji/team.yaml",
                )),
            )
            .await;
            let cases = [
                (
                    &open,
                    request(None, "gpt-4p"),
                    "✗ model not switched: openai does not offer 'gpt-4p'; try gpt-4o, gpt-4.1, gpt-4o-mini; the session stays on openai/gpt-4.1",
                ),
                (
                    &open,
                    request(Some("anthropic"), "some-model"),
                    "✗ model not switched: anthropic is not ready (",
                ),
                (
                    &locked,
                    request(None, "gpt-4o"),
                    "✗ model not switched: Model is locked to gpt-4.1 by your team settings (/etc/kaji/team.yaml).",
                ),
            ];
            for (fixture, request, expected) in cases {
                let mut app = App::new(None);
                app.model = "gpt-4.1".to_string();
                app.turn_active = true;
                let mut queued = None;
                let checked = check(&fixture.agent, &fixture.session_id, request).await;
                assert!(
                    !take_checked_switch(
                        &mut app,
                        &fixture.agent,
                        &fixture.session_id,
                        &mut queued,
                        checked
                    )
                    .await
                );
                let line = last_line(&app);
                assert!(line.starts_with(expected), "{line}");
                assert!(!line.contains('\n'), "{line}");
                assert!(queued.is_none());
                assert_eq!(app.model, "gpt-4.1");
                assert_eq!(persisted(fixture).await, openai("gpt-4.1"));
            }
        }
    }
}
