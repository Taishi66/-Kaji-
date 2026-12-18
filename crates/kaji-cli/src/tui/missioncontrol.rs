//! Mission control: what the whole session is doing, on one screen.
//!
//! One row per actor — the main agent, each delegated subagent, each workflow
//! stage (and its running or failed agents), each background process — under
//! a "Needs you" list of what waits for a human. [`scene`] reads the `App` at
//! a given instant into plain data; [`view`] turns that data into lines for a
//! given width; the ratatui draw only paints those lines. Nothing here
//! invents a figure: an unknown cost reads `-`, never `$0.00`.

mod view;

pub use view::{draw, footer_text, render, screen_lines, summary_text};

use crate::session::waiting::waiting_text;
use crate::tui::app::{App, ForgeThread, ToolApprovalRequest};
use crate::tui::forge::{ForgeStatus, ForgeTask};
use crate::tui::ui::sanitize_for_display;
use crate::tui::{app, procs, statusbar, theme};
use kaji::agents::platform_extensions::developer::process::{
    Exit, ProcessSnapshot, ProcessStatus, StopOrigin,
};
use kaji::workflow::{
    AgentState, AgentStatus, BudgetLimit, FailureCause, StageState, StageStatus, WorkflowState,
};
use ratatui::style::{Modifier, Style};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

/// Output lines kept for the selected process in the details.
pub const OUTPUT_LINES: usize = 5;

/// Thread lines kept for the selected agent in the details.
const RECENT_ACTIONS: usize = 5;

/// Token and cost figures the usage ledger holds for one agent session.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct AgentUsage {
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    pub cost: Option<f64>,
}

/// A one-key question asked from the view; any other key drops it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Confirm {
    StopProcess(String),
    StopTurn,
}

#[derive(Debug)]
pub struct MissionState {
    pub open: bool,
    pub selected: usize,
    /// The item the cursor was on, so a row appearing above it does not move
    /// the cursor onto another actor.
    selected_key: Option<MissionTarget>,
    pub workflow: Option<WorkflowState>,
    /// Ledger usage by agent session id.
    pub usage: HashMap<String, AgentUsage>,
    /// Stages a pause targets, as `WorkflowHandle::paused_stages` reports them:
    /// a stage paused before it started only reads `Paused` once it reaches
    /// its stop point.
    pub paused: HashSet<String>,
    /// The answer to the last action, shown above the footer until the
    /// cursor moves or the view closes.
    pub notice: Option<String>,
    pub confirm: Option<Confirm>,
    /// The thread of the selected agent, read on its session at each beat.
    pub thread: Option<ForgeThread>,
    /// The last output lines of the selected process, by process id.
    pub output: Option<(String, Vec<String>)>,
    /// `KAJI_GLYPHS=ascii`: plain ASCII state glyphs and no kanji accent.
    pub ascii: bool,
    /// When this kaji process started the session view.
    pub started: Instant,
    /// When each stage and workflow agent entered the state it shows: the
    /// executor only measures an agent's duration once it finishes.
    since: HashMap<String, (&'static str, Instant)>,
}

impl Default for MissionState {
    fn default() -> Self {
        Self {
            open: false,
            selected: 0,
            selected_key: None,
            workflow: None,
            usage: HashMap::new(),
            paused: HashSet::new(),
            notice: None,
            confirm: None,
            thread: None,
            output: None,
            ascii: std::env::var("KAJI_GLYPHS").is_ok_and(|value| value == "ascii"),
            started: Instant::now(),
            since: HashMap::new(),
        }
    }
}

impl MissionState {
    /// Takes the executor's snapshot and remembers when each stage and agent
    /// entered its current state.
    pub fn set_workflow(&mut self, workflow: Option<WorkflowState>, now: Instant) {
        let mut seen = HashSet::new();
        if let Some(workflow) = &workflow {
            for stage in &workflow.stages {
                let key = stage_key(&stage.name);
                observe(&mut self.since, &key, stage_state_word(&stage.state), now);
                seen.insert(key);
                for agent in &stage.agents {
                    let key = agent_key(&stage.name, &agent.name);
                    observe(&mut self.since, &key, agent_state_word(&agent.state), now);
                    seen.insert(key);
                }
            }
        }
        self.since.retain(|key, _| seen.contains(key));
        self.workflow = workflow;
    }

    fn since(&self, key: &str) -> Option<Instant> {
        self.since.get(key).map(|(_, at)| *at)
    }

    pub fn selected_key(&self) -> Option<&MissionTarget> {
        self.selected_key.as_ref()
    }

    pub fn select(&mut self, index: usize, target: Option<MissionTarget>) {
        self.selected = index;
        self.selected_key = target;
    }
}

fn observe(
    since: &mut HashMap<String, (&'static str, Instant)>,
    key: &str,
    word: &'static str,
    now: Instant,
) {
    match since.get(key) {
        Some((current, _)) if *current == word => {}
        _ => {
            since.insert(key.to_string(), (word, now));
        }
    }
}

fn stage_key(stage: &str) -> String {
    format!("stage\u{0}{stage}")
}

fn agent_key(stage: &str, agent: &str) -> String {
    format!("agent\u{0}{stage}\u{0}{agent}")
}

fn stage_state_word(state: &StageState) -> &'static str {
    match state {
        StageState::Pending => "pending",
        StageState::Running => "running",
        StageState::Waiting => "waiting",
        StageState::Paused => "paused",
        StageState::Done => "done",
        StageState::Failed(_) => "failed",
        StageState::Cancelled => "cancelled",
    }
}

fn agent_state_word(state: &AgentState) -> &'static str {
    match state {
        AgentState::Pending => "pending",
        AgentState::Running => "running",
        AgentState::Done => "done",
        AgentState::Failed(_) => "failed",
        AgentState::Cancelled => "cancelled",
    }
}

/// The state vocabulary shared by mission control and the agents pane: a
/// glyph and an English word, the colour only doubling them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Queued,
    Running,
    Idle,
    NeedsYou,
    Paused,
    Done,
    Failed,
    Cancelled,
    Stopping,
    Stopped,
    Exit(i32),
    Killed,
    Ended,
}

impl State {
    pub fn glyph(self, ascii: bool) -> &'static str {
        let (unicode, plain) = match self {
            State::Queued => ("○", "."),
            State::Running | State::Stopping => ("●", "*"),
            State::Idle => ("◦", "o"),
            State::NeedsYou => ("◔", "?"),
            State::Paused => ("‖", "="),
            State::Done | State::Exit(0) => ("✓", "+"),
            State::Failed | State::Exit(_) | State::Killed => ("✗", "x"),
            State::Cancelled | State::Stopped => ("⊘", "-"),
            State::Ended => ("·", "."),
        };
        if ascii {
            plain
        } else {
            unicode
        }
    }

    pub fn word(self) -> String {
        match self {
            State::Queued => "queued".to_string(),
            State::Running => "running".to_string(),
            State::Idle => "idle".to_string(),
            State::NeedsYou => "needs you".to_string(),
            State::Paused => "paused".to_string(),
            State::Done => "done".to_string(),
            State::Failed => "failed".to_string(),
            State::Cancelled => "cancelled".to_string(),
            State::Stopping => "stopping".to_string(),
            State::Stopped => "stopped".to_string(),
            State::Exit(code) => format!("exit {code}"),
            State::Killed => "killed".to_string(),
            State::Ended => "ended".to_string(),
        }
    }

    pub fn badge(self, ascii: bool) -> String {
        format!("{} {}", self.glyph(ascii), self.word())
    }

    /// Running reads as plain bold text and failure as the accent: the two
    /// never share a hue.
    pub fn style(self) -> Style {
        match self {
            State::Running | State::Stopping => theme::text().add_modifier(Modifier::BOLD),
            State::NeedsYou => theme::warning().add_modifier(Modifier::BOLD),
            State::Paused => theme::warning(),
            State::Done | State::Exit(0) => theme::success(),
            State::Failed | State::Exit(_) | State::Killed => {
                theme::error().add_modifier(Modifier::BOLD)
            }
            State::Queued | State::Idle | State::Cancelled | State::Stopped | State::Ended => {
                theme::dim()
            }
        }
    }

    fn is_failure(self) -> bool {
        matches!(self, State::Failed | State::Killed)
            || matches!(self, State::Exit(code) if code != 0)
    }
}

pub fn forge_state(status: ForgeStatus) -> State {
    match status {
        ForgeStatus::Running => State::Running,
        ForgeStatus::Done => State::Done,
        ForgeStatus::Failed => State::Failed,
        ForgeStatus::Cancelled => State::Cancelled,
    }
}

/// What a row designates; every key acts on this and nothing else.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum MissionTarget {
    Main,
    Approval,
    SpecGate,
    Agent { stage: String, agent: String },
    Blade { id: String },
    Stage { stage: String },
    Process { id: String },
}

/// What Enter does on a row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Enter {
    /// Back to the chat.
    Chat,
    /// The dialog is already on screen and owns the keyboard.
    Dialog,
    Decide {
        stage: String,
    },
    AgentSheet {
        stage: String,
        agent: String,
    },
    BladeSheet {
        id: String,
    },
    Output {
        id: String,
    },
}

impl Enter {
    pub fn verb(&self) -> &'static str {
        match self {
            Enter::Chat => "chat",
            Enter::Dialog => "answer",
            Enter::Decide { .. } => "decide",
            Enter::AgentSheet { .. } | Enter::BladeSheet { .. } => "view",
            Enter::Output { .. } => "output",
        }
    }
}

/// What `x` stops on a row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stop {
    Turn,
    Blade { id: String },
    Agent { stage: String, agent: String },
    Process { id: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Main,
    Agent,
    Stage,
    Process,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Detail {
    pub label: &'static str,
    pub value: String,
}

fn detail(label: &'static str, value: impl Into<String>) -> Detail {
    Detail {
        label,
        value: value.into(),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub kind: Kind,
    /// `Main agent`, `Agent`, `Stage`, `Process p1`.
    pub label: String,
    /// What the actor is and does, one line.
    pub text: String,
    pub state: State,
    pub elapsed: Option<Duration>,
    pub cost: Option<f64>,
    pub target: MissionTarget,
    pub title: String,
    pub details: Vec<Detail>,
    pub enter: Option<Enter>,
    pub stop: Option<Stop>,
    pub pause: Option<String>,
}

impl Row {
    /// The label under 70 columns, and the text that then carries the rest.
    pub fn short(&self) -> (&'static str, String) {
        match self.kind {
            Kind::Main => ("Main", self.text.clone()),
            Kind::Agent => ("Agent", self.text.clone()),
            Kind::Stage => ("Stage", self.text.clone()),
            Kind::Process => {
                let id = self.label.trim_start_matches("Process ");
                ("Proc", format!("{id} {}", self.text))
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Need {
    pub state: State,
    pub text: String,
    pub target: MissionTarget,
    pub title: String,
    pub details: Vec<Detail>,
    pub enter: Option<Enter>,
    pub stop: Option<Stop>,
    pub pause: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Summary {
    pub context_used: Option<usize>,
    pub context_limit: Option<usize>,
    pub cost: String,
    pub agents_cost: Option<f64>,
    pub elapsed: Duration,
    pub mode: &'static str,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Scene {
    pub session: String,
    pub workflow: Option<String>,
    pub summary: Summary,
    pub needs: Vec<Need>,
    pub activity: Vec<Row>,
    pub ascii: bool,
    pub notice: Option<String>,
    pub confirm: Option<String>,
}

/// One selectable line, whichever section it sits in.
#[derive(Debug, Clone, Copy)]
pub struct Item<'a> {
    pub target: &'a MissionTarget,
    pub title: &'a str,
    pub details: &'a [Detail],
    pub enter: Option<&'a Enter>,
    pub stop: Option<&'a Stop>,
    pub pause: Option<&'a str>,
}

impl Scene {
    pub fn len(&self) -> usize {
        self.needs.len() + self.activity.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn item(&self, index: usize) -> Option<Item<'_>> {
        if let Some(need) = self.needs.get(index) {
            return Some(Item {
                target: &need.target,
                title: &need.title,
                details: &need.details,
                enter: need.enter.as_ref(),
                stop: need.stop.as_ref(),
                pause: need.pause.as_deref(),
            });
        }
        let row = self.activity.get(index - self.needs.len())?;
        Some(Item {
            target: &row.target,
            title: &row.title,
            details: &row.details,
            enter: row.enter.as_ref(),
            stop: row.stop.as_ref(),
            pause: row.pause.as_deref(),
        })
    }

    /// The selected index, following the actor the cursor was on when rows
    /// appear or vanish above it.
    pub fn resolve(&self, selected: usize, key: Option<&MissionTarget>) -> usize {
        let in_needs = self.needs.iter().position(|need| Some(&need.target) == key);
        let in_activity = self
            .activity
            .iter()
            .position(|row| Some(&row.target) == key)
            .map(|index| index + self.needs.len());
        let found = if selected < self.needs.len() {
            in_needs.or(in_activity)
        } else {
            in_activity.or(in_needs)
        };
        found.unwrap_or_else(|| selected.min(self.len().saturating_sub(1)))
    }
}

/// The selection the view and the keys agree on.
pub fn selection(app: &App, scene: &Scene) -> usize {
    scene.resolve(app.mission.selected, app.mission.selected_key.as_ref())
}

/// Reads the session at `now`.
pub fn scene(app: &App, now: Instant) -> Scene {
    let mission = &app.mission;
    let ascii = mission.ascii;
    let mut activity = Vec::new();
    let mut agent_costs = Vec::new();

    let mut blades = Vec::new();
    for task in app.forge.ordered() {
        let usage = mission.usage.get(&task.id).copied();
        agent_costs.push(usage.and_then(|usage| usage.cost));
        blades.push(blade_row(task, usage, mission.thread.as_ref(), ascii));
    }

    let mut stages = Vec::new();
    if let Some(workflow) = &mission.workflow {
        for (index, stage) in workflow.stages.iter().enumerate() {
            for agent in &stage.agents {
                if agent.session_id.is_some() {
                    agent_costs.push(agent_usage(mission, agent).and_then(|usage| usage.cost));
                }
            }
            stages.extend(stage_rows(workflow, index, stage, mission, now, ascii));
        }
    }

    let agents_cost = agent_costs
        .iter()
        .flatten()
        .copied()
        .reduce(|total, cost| total + cost);
    let all_priced = agent_costs.iter().all(Option::is_some);
    activity.push(main_row(app, now, agents_cost, all_priced, ascii));
    activity.extend(blades);
    activity.extend(stages);
    for process in &app.procs.rows {
        activity.push(process_row(process, mission.output.as_ref(), ascii));
    }

    Scene {
        session: sanitize_for_display(&app.header),
        workflow: mission
            .workflow
            .as_ref()
            .map(|workflow| one_line(&workflow.workflow)),
        summary: Summary {
            context_used: app.context_used,
            context_limit: app.context_limit.filter(|limit| *limit > 0),
            cost: statusbar::format_cost(app.cost_total, app.cost_partial),
            agents_cost,
            elapsed: now.saturating_duration_since(mission.started),
            mode: app::kaji_mode_badge(app.kaji_mode),
        },
        needs: needs(app, &activity),
        activity,
        ascii,
        notice: mission.notice.as_deref().map(one_line),
        confirm: mission.confirm.as_ref().map(confirm_question),
    }
}

fn confirm_question(confirm: &Confirm) -> String {
    match confirm {
        Confirm::StopProcess(id) => format!("stop {id}? y: stop it · other key: keep it"),
        Confirm::StopTurn => "stop the current turn? y: stop · other key: keep it".to_string(),
    }
}

fn one_line(text: &str) -> String {
    sanitize_for_display(&text.replace('\t', " ").replace('\n', "␊"))
}

pub fn duration(elapsed: Duration) -> String {
    procs::age(elapsed)
}

pub fn money(cost: f64) -> String {
    statusbar::format_cost(Some(cost), false)
}

fn tokens_line(usage: &AgentUsage) -> String {
    let cache = if usage.input > 0 && usage.cache_read > 0 {
        let share = (usage.cache_read as f64 / usage.input as f64 * 100.0)
            .round()
            .clamp(0.0, 100.0);
        format!(" (cache {share:.0}%)")
    } else {
        String::new()
    };
    format!(
        "in {}{cache} · out {} tokens",
        statusbar::compact_count(usage.input),
        statusbar::compact_count(usage.output)
    )
}

fn state_for(state: State, elapsed: Option<Duration>, ascii: bool) -> String {
    match elapsed {
        Some(elapsed) if matches!(state, State::Running | State::NeedsYou | State::Paused) => {
            format!("{} for {}", state.badge(ascii), duration(elapsed))
        }
        Some(elapsed) if elapsed > Duration::ZERO => {
            format!("{} after {}", state.badge(ascii), duration(elapsed))
        }
        _ => state.badge(ascii),
    }
}

fn approval_subject(approval: &ToolApprovalRequest) -> String {
    match approval
        .arguments
        .get("command")
        .and_then(|value| value.as_str())
    {
        Some(command) => one_line(command),
        None => one_line(&approval.grant_label()),
    }
}

fn main_row(
    app: &App,
    now: Instant,
    agents_cost: Option<f64>,
    all_priced: bool,
    ascii: bool,
) -> Row {
    let model = if app.model.is_empty() {
        "the model".to_string()
    } else {
        one_line(&app.model)
    };
    let turn = app
        .turn_started
        .filter(|_| app.turn_active || app.turn_pending)
        .map(|started| now.saturating_duration_since(started));
    let (state, text) = if let Some(approval) = app
        .tool_approval
        .as_ref()
        .filter(|approval| approval.origin.is_none())
    {
        (
            State::NeedsYou,
            format!("waiting for approval: {}", one_line(&approval.tool_name)),
        )
    } else if let Some(stall) = app
        .provider_stall
        .as_ref()
        .filter(|_| app.turn_active || app.turn_pending)
    {
        (
            State::Running,
            format!("{} · Esc cancels", waiting_text(stall)),
        )
    } else if app.turn_active || app.turn_pending {
        match app.current_tool() {
            Some(tool) => (State::Running, format!("tool: {}", one_line(tool))),
            None if app.turn_has_visible_output => {
                (State::Running, format!("calling {model} (streaming)"))
            }
            None => (State::Running, format!("calling {model} (no reply yet)")),
        }
    } else {
        (State::Idle, "waiting for your message".to_string())
    };
    let cost = app
        .cost_total
        .filter(|_| all_priced && !app.cost_partial)
        .map(|total| (total - agents_cost.unwrap_or(0.0)).max(0.0));

    let mut details = vec![
        detail("State", state_for(state, turn, ascii)),
        detail("Doing", text.clone()),
        detail("Model", model),
    ];
    if let Some(call) = app.last_call {
        let usage = AgentUsage {
            input: call.input_tokens,
            output: call.output_tokens,
            cache_read: call.cache_read_tokens.unwrap_or(0),
            cost: None,
        };
        let first_token = call
            .time_to_first_token_ms
            .map(|ms| format!(" · first token {:.1}s", ms as f64 / 1000.0))
            .unwrap_or_default();
        details.push(detail(
            "Last call",
            format!("{}{first_token}", tokens_line(&usage)),
        ));
    }
    if app.usage_ready {
        details.push(detail(
            "Session",
            format!(
                "in {} · out {} tokens · {} with agents",
                statusbar::compact_count(app.tokens_total_in),
                statusbar::compact_count(app.tokens_total_out),
                statusbar::format_cost(app.cost_total, app.cost_partial)
            ),
        ));
    }
    details.push(detail("Mode", app::kaji_mode_badge(app.kaji_mode)));

    Row {
        kind: Kind::Main,
        label: "Main agent".to_string(),
        text,
        state,
        elapsed: turn,
        cost,
        target: MissionTarget::Main,
        title: "Main agent".to_string(),
        details,
        enter: Some(Enter::Chat),
        stop: (app.turn_active || app.turn_pending).then_some(Stop::Turn),
        pause: None,
    }
}

fn recent_actions(details: &mut Vec<Detail>, thread: Option<&ForgeThread>) {
    let Some(thread) = thread else {
        return;
    };
    let lines: Vec<&String> = thread
        .lines
        .iter()
        .filter(|line| !line.starts_with("  "))
        .collect();
    let skip = lines.len().saturating_sub(RECENT_ACTIONS);
    for (rank, line) in lines.into_iter().skip(skip).enumerate() {
        details.push(detail(
            if rank == 0 { "Recent" } else { "" },
            one_line(line),
        ));
    }
}

fn blade_row(
    task: &ForgeTask,
    usage: Option<AgentUsage>,
    thread: Option<&ForgeThread>,
    ascii: bool,
) -> Row {
    let thread = thread.filter(|thread| thread.id == task.id);
    let state = forge_state(task.status);
    let name = one_line(&task.description);
    let tool = thread
        .and_then(|thread| thread.tool.as_deref())
        .or(task.current_tool.as_deref())
        .filter(|_| task.status == ForgeStatus::Running)
        .map(one_line);
    let text = match &tool {
        Some(tool) => format!("{name} · {tool}"),
        None => name.clone(),
    };
    let elapsed = Duration::from_secs(task.elapsed_secs);

    let mut details = vec![
        detail("Task", name.clone()),
        detail("State", state_for(state, Some(elapsed), ascii)),
    ];
    if task.status == ForgeStatus::Running {
        details.push(detail(
            "Doing",
            tool.map(|tool| format!("tool: {tool}"))
                .unwrap_or_else(|| "no tool running".to_string()),
        ));
    }
    details.push(detail("Turns", task.turns.to_string()));
    if let Some(usage) = &usage {
        details.push(detail("Tokens", tokens_line(usage)));
    }
    if let Some(cost) = usage.and_then(|usage| usage.cost) {
        details.push(detail("Cost", money(cost)));
    }
    if let Some(error) = &task.error {
        details.push(detail("Error", one_line(error)));
    }
    recent_actions(&mut details, thread);

    Row {
        kind: Kind::Agent,
        label: "Agent".to_string(),
        text,
        state,
        elapsed: Some(elapsed),
        cost: usage.and_then(|usage| usage.cost),
        target: MissionTarget::Blade {
            id: task.id.clone(),
        },
        title: format!("Agent {name}"),
        details,
        enter: Some(Enter::BladeSheet {
            id: task.id.clone(),
        }),
        stop: (task.status == ForgeStatus::Running).then(|| Stop::Blade {
            id: task.id.clone(),
        }),
        pause: None,
    }
}

fn agent_usage(mission: &MissionState, agent: &AgentStatus) -> Option<AgentUsage> {
    agent
        .session_id
        .as_deref()
        .and_then(|id| mission.usage.get(id).copied())
}

/// Shown state of a stage: a pause asked before the stage started lives only
/// in the executor's pause table, and an open gate wins over a pause.
fn stage_state(stage: &StageStatus, paused: &HashSet<String>) -> State {
    if stage.state != StageState::Paused
        && stage.state != StageState::Waiting
        && !stage.state.is_terminal()
        && paused.contains(&stage.name)
    {
        return State::Paused;
    }
    match stage.state {
        StageState::Pending => State::Queued,
        StageState::Running => State::Running,
        StageState::Waiting => State::NeedsYou,
        StageState::Paused => State::Paused,
        StageState::Done => State::Done,
        StageState::Failed(_) => State::Failed,
        StageState::Cancelled => State::Cancelled,
    }
}

fn agent_state(agent: &AgentState, stage: &StageState) -> State {
    match agent {
        AgentState::Running => State::Running,
        AgentState::Done => State::Done,
        AgentState::Failed(_) => State::Failed,
        AgentState::Cancelled => State::Cancelled,
        AgentState::Pending => match stage {
            StageState::Waiting => State::NeedsYou,
            StageState::Paused => State::Paused,
            _ => State::Queued,
        },
    }
}

fn cause_text(cause: &FailureCause) -> String {
    match cause {
        FailureCause::Budget(BudgetLimit::Tokens) => "token budget exceeded".to_string(),
        FailureCause::Budget(BudgetLimit::Duration) => "time budget exceeded".to_string(),
        FailureCause::Error(error) => one_line(error),
    }
}

fn cause_detail(cause: &FailureCause) -> String {
    match cause {
        FailureCause::Budget(limit) => format!("{} ({})", cause_text(cause), limit.field()),
        FailureCause::Error(error) => one_line(error),
    }
}

fn agent_cause(agent: &AgentStatus) -> Option<&FailureCause> {
    match &agent.state {
        AgentState::Failed(cause) => Some(cause),
        _ => None,
    }
}

fn measured(duration_ms: i64) -> Option<Duration> {
    (duration_ms > 0).then(|| Duration::from_millis(duration_ms as u64))
}

fn agent_elapsed(
    mission: &MissionState,
    stage: &str,
    agent: &AgentStatus,
    now: Instant,
) -> Option<Duration> {
    match agent.state {
        AgentState::Pending => None,
        AgentState::Running => mission
            .since(&agent_key(stage, &agent.name))
            .map(|since| now.saturating_duration_since(since)),
        _ => measured(agent.duration_ms),
    }
}

fn stage_rows(
    workflow: &WorkflowState,
    index: usize,
    stage: &StageStatus,
    mission: &MissionState,
    now: Instant,
    ascii: bool,
) -> Vec<Row> {
    let state = stage_state(stage, &mission.paused);
    let name = one_line(&stage.name);
    let flow = one_line(&workflow.workflow);
    let elapsed = match state {
        State::Running | State::NeedsYou | State::Paused => mission
            .since(&stage_key(&stage.name))
            .map(|since| now.saturating_duration_since(since)),
        State::Queued => None,
        _ => stage
            .agents
            .iter()
            .filter_map(|agent| measured(agent.duration_ms))
            .max(),
    };
    let costs: Vec<f64> = stage
        .agents
        .iter()
        .filter_map(|agent| agent_usage(mission, agent).and_then(|usage| usage.cost))
        .collect();
    let cost = costs.iter().copied().reduce(|total, cost| total + cost);
    let text = if stage.agents.len() > 1 {
        format!("{flow} › {name} ({} agents)", stage.agents.len())
    } else {
        format!("{flow} › {name}")
    };
    let failed_agent = stage
        .agents
        .iter()
        .find(|agent| matches!(agent.state, AgentState::Failed(_)));

    let mut details = vec![
        detail(
            "Workflow",
            format!("{flow} (stage {} of {})", index + 1, workflow.stages.len()),
        ),
        detail("State", state_for(state, elapsed, ascii)),
    ];
    let agents = stage
        .agents
        .iter()
        .map(|agent| {
            format!(
                "{} {}",
                one_line(&agent.name),
                agent_state(&agent.state, &stage.state).word()
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    if !agents.is_empty() {
        details.push(detail("Agents", agents));
    }
    if let Some(cost) = cost {
        details.push(detail("Cost", money(cost)));
    }
    if let StageState::Failed(cause) = &stage.state {
        details.push(detail("Cause", cause_detail(cause)));
    }
    if state == State::NeedsYou {
        details.push(detail(
            "Decide",
            "Enter, then y approve · n deny · Esc leave it open",
        ));
    }
    let enter = if state == State::NeedsYou {
        Some(Enter::Decide {
            stage: stage.name.clone(),
        })
    } else {
        failed_agent.map(|agent| Enter::AgentSheet {
            stage: stage.name.clone(),
            agent: agent.name.clone(),
        })
    };

    let mut rows = vec![Row {
        kind: Kind::Stage,
        label: "Stage".to_string(),
        text,
        state,
        elapsed,
        cost,
        target: MissionTarget::Stage {
            stage: stage.name.clone(),
        },
        title: format!("Stage {flow} › {name}"),
        details,
        enter,
        stop: None,
        pause: (!stage.state.is_terminal()).then(|| stage.name.clone()),
    }];

    for agent in &stage.agents {
        if !matches!(agent.state, AgentState::Running | AgentState::Failed(_)) {
            continue;
        }
        rows.push(workflow_agent_row(stage, agent, mission, now, ascii));
    }
    rows
}

fn workflow_agent_row(
    stage: &StageStatus,
    agent: &AgentStatus,
    mission: &MissionState,
    now: Instant,
    ascii: bool,
) -> Row {
    let state = agent_state(&agent.state, &stage.state);
    let stage_name = one_line(&stage.name);
    let name = one_line(&agent.name);
    let usage = agent_usage(mission, agent);
    let elapsed = agent_elapsed(mission, &stage.name, agent, now);
    let thread = mission
        .thread
        .as_ref()
        .filter(|thread| agent.session_id.as_deref() == Some(thread.id.as_str()));

    let mut details = vec![
        detail("Stage", stage_name.clone()),
        detail("State", state_for(state, elapsed, ascii)),
    ];
    if let Some(tool) = thread.and_then(|thread| thread.tool.as_deref()) {
        details.push(detail("Doing", format!("tool: {}", one_line(tool))));
    }
    if let Some(usage) = &usage {
        details.push(detail("Tokens", tokens_line(usage)));
    }
    if let Some(cost) = usage.and_then(|usage| usage.cost) {
        details.push(detail("Cost", money(cost)));
    }
    if let Some(cause) = agent_cause(agent) {
        details.push(detail("Cause", cause_detail(cause)));
    }
    if let Some(session) = &agent.session_id {
        details.push(detail("Session", one_line(session)));
    }
    recent_actions(&mut details, thread);

    Row {
        kind: Kind::Agent,
        label: "Agent".to_string(),
        text: format!("{stage_name} › {name}"),
        state,
        elapsed,
        cost: usage.and_then(|usage| usage.cost),
        target: MissionTarget::Agent {
            stage: stage.name.clone(),
            agent: agent.name.clone(),
        },
        title: format!("Agent {stage_name} › {name}"),
        details,
        enter: Some(Enter::AgentSheet {
            stage: stage.name.clone(),
            agent: agent.name.clone(),
        }),
        stop: (!agent.state.is_terminal()).then(|| Stop::Agent {
            stage: stage.name.clone(),
            agent: agent.name.clone(),
        }),
        pause: (!stage.state.is_terminal()).then(|| stage.name.clone()),
    }
}

pub fn process_state(status: ProcessStatus) -> State {
    match status {
        ProcessStatus::Running => State::Running,
        ProcessStatus::Stopping => State::Stopping,
        ProcessStatus::Exited {
            stopped_by: Some(StopOrigin::User),
            ..
        } => State::Stopped,
        ProcessStatus::Exited { exit, .. } => match exit {
            Exit::Code(code) => State::Exit(code),
            Exit::Signal(_) => State::Killed,
            Exit::Unknown => State::Ended,
        },
    }
}

fn process_row(
    process: &ProcessSnapshot,
    output: Option<&(String, Vec<String>)>,
    ascii: bool,
) -> Row {
    let state = process_state(process.status);
    let id = one_line(&process.id);
    let command = one_line(&process.command);
    let state_text = match process.status {
        ProcessStatus::Exited {
            exit: exit @ Exit::Signal(_),
            ..
        } => format!("{} {}", state.glyph(ascii), exit.describe()),
        _ => state.badge(ascii),
    };
    let mut details = vec![
        detail("Command", command.clone()),
        detail(
            "State",
            format!(
                "{state_text} · pid {} · started {} ago",
                process.pid,
                duration(process.age)
            ),
        ),
    ];
    let lines: Vec<String> = match output.filter(|(of, _)| *of == process.id) {
        Some((_, lines)) => lines.iter().map(|line| one_line(line)).collect(),
        None => process
            .last_line
            .iter()
            .map(|line| one_line(line))
            .collect(),
    };
    if lines.is_empty() {
        details.push(detail("Output", "(no output yet)"));
    }
    for (rank, line) in lines.into_iter().enumerate() {
        details.push(detail(if rank == 0 { "Output" } else { "" }, line));
    }

    Row {
        kind: Kind::Process,
        label: format!("Process {id}"),
        text: command,
        state,
        elapsed: Some(process.age),
        cost: None,
        target: MissionTarget::Process {
            id: process.id.clone(),
        },
        title: format!("Process {id}"),
        details,
        enter: Some(Enter::Output {
            id: process.id.clone(),
        }),
        stop: (process.status == ProcessStatus::Running).then(|| Stop::Process {
            id: process.id.clone(),
        }),
        pause: None,
    }
}

fn need_from(row: &Row, state: State, text: String) -> Need {
    Need {
        state,
        text,
        target: row.target.clone(),
        title: row.title.clone(),
        details: row.details.clone(),
        enter: row.enter.clone(),
        stop: row.stop.clone(),
        pause: row.pause.clone(),
    }
}

/// What waits for a human: the pending tool approval, the SPEC gate, open
/// workflow gates, then failures.
fn needs(app: &App, activity: &[Row]) -> Vec<Need> {
    let mut needs = Vec::new();
    for (queued, approval) in app
        .tool_approval
        .iter()
        .map(|approval| (false, approval))
        .chain(app.approval_queue.iter().map(|approval| (true, approval)))
    {
        let tool = one_line(&approval.tool_name);
        let subject = approval_subject(approval);
        let mut details = vec![
            detail("Tool", tool.clone()),
            detail("Asks", subject.clone()),
        ];
        if let Some(agent) = &approval.origin {
            details.insert(0, detail("Agent", one_line(agent)));
        }
        if queued {
            details.push(detail(
                "Queue",
                "asked once the dialog on screen is answered",
            ));
        }
        if approval.offers_grants() {
            details.push(detail(
                "Rule",
                format!("{} (used by s and a)", one_line(&approval.grant_label())),
            ));
            details.push(detail(
                "Answer",
                "in the dialog: y once · s session · a always · n deny",
            ));
        } else {
            details.push(detail("Answer", "in the dialog: y once · n deny"));
        }
        let text = match &approval.origin {
            Some(agent) => format!("Agent {} wants to run {tool}: {subject}", one_line(agent)),
            None => format!("Approve {tool}: {subject}"),
        };
        needs.push(Need {
            state: State::NeedsYou,
            text,
            target: MissionTarget::Approval,
            title: format!("Approval {tool}"),
            details,
            enter: Some(Enter::Dialog),
            stop: None,
            pause: None,
        });
    }
    if app.gate_open {
        needs.push(Need {
            state: State::NeedsYou,
            text: "SPEC gate waits for your decision".to_string(),
            target: MissionTarget::SpecGate,
            title: "SPEC gate".to_string(),
            details: vec![detail("Answer", "in the dialog: y approve · n deny")],
            enter: Some(Enter::Dialog),
            stop: None,
            pause: None,
        });
    }
    for row in activity {
        if row.kind == Kind::Stage && row.state == State::NeedsYou {
            if let MissionTarget::Stage { stage } = &row.target {
                needs.push(need_from(
                    row,
                    State::NeedsYou,
                    format!("Gate \"{}\" waits for your decision", one_line(stage)),
                ));
            }
        }
    }
    let failed_agent_stages: HashSet<&str> = activity
        .iter()
        .filter(|row| row.state.is_failure())
        .filter_map(|row| match &row.target {
            MissionTarget::Agent { stage, .. } => Some(stage.as_str()),
            _ => None,
        })
        .collect();
    for row in activity.iter().filter(|row| row.state.is_failure()) {
        let text = match (&row.target, row.kind) {
            (MissionTarget::Stage { stage }, _) if failed_agent_stages.contains(stage.as_str()) => {
                continue
            }
            (MissionTarget::Agent { stage, agent }, _) => {
                let cause = app
                    .mission
                    .workflow
                    .as_ref()
                    .and_then(|workflow| workflow.stage(stage))
                    .and_then(|status| status.agents.iter().find(|status| status.name == *agent))
                    .and_then(agent_cause)
                    .map(|cause| format!(": {}", cause_text(cause)))
                    .unwrap_or_default();
                format!("Agent {} failed{cause}", row.text)
            }
            (MissionTarget::Blade { id }, _) => {
                let error = app
                    .forge
                    .tasks
                    .get(id)
                    .and_then(|task| task.error.as_deref())
                    .map(|error| format!(": {}", one_line(error)))
                    .unwrap_or_default();
                let name = app
                    .forge
                    .tasks
                    .get(id)
                    .map(|task| one_line(&task.description))
                    .unwrap_or_default();
                format!("Agent {name} failed{error}")
            }
            (MissionTarget::Process { .. }, _) => {
                format!("{} {}: {}", row.label, row.state.word(), row.text)
            }
            _ => format!("{} {} failed", row.label, row.text),
        };
        needs.push(need_from(row, row.state, text));
    }
    needs
}

/// The event loop keeps its one-second beat while anything on screen can
/// still change by itself: a turn, a subagent, a workflow, a running process,
/// or an open mission control whose clocks must keep moving.
pub fn wants_beat(app: &App, workflow_live: bool) -> bool {
    app.turn_active
        || !app.forge.tasks.is_empty()
        || app.forge.visible()
        || app.mission.open
        || workflow_live
        || app.procs.watching()
}

/// The session whose thread the details show, and the process whose output
/// they show: only the selected row is ever read.
pub fn detail_sources(app: &App) -> (Option<String>, Option<String>) {
    if !app.mission.open {
        return (None, None);
    }
    let scene = scene(app, Instant::now());
    let Some(item) = scene.item(selection(app, &scene)) else {
        return (None, None);
    };
    match item.target {
        MissionTarget::Blade { id } => (Some(id.clone()), None),
        MissionTarget::Agent { stage, agent } => (
            app.mission
                .workflow
                .as_ref()
                .and_then(|workflow| workflow.stage(stage))
                .and_then(|status| status.agents.iter().find(|status| status.name == *agent))
                .and_then(|status| status.session_id.clone()),
            None,
        ),
        MissionTarget::Process { id } => (None, Some(id.clone())),
        _ => (None, None),
    }
}

#[cfg(test)]
mod tests;
