use super::*;
use crate::tui::app::{LastCall, ToolApprovalRequest};
use crate::tui::forge::{ForgeStatus, ForgeTask};
use crate::tui::{gitstatus, ui};
use kaji::agents::platform_extensions::developer::process::{
    Exit, ProcessSnapshot, ProcessStatus, StopOrigin,
};
use kaji::config::KajiMode;
use kaji::workflow::{
    AgentState, AgentStatus, BudgetLimit, FailureCause, StageState, StageStatus, WorkflowState,
};
use kaji_core::workflow::Gate;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::widgets::Paragraph;
use ratatui::Terminal;
use std::time::{Duration, Instant};

fn blade(id: &str, description: &str, status: ForgeStatus, secs: u64, seq: u64) -> ForgeTask {
    ForgeTask {
        id: id.to_string(),
        description: description.to_string(),
        status,
        current_tool: None,
        elapsed_secs: secs,
        turns: 3,
        result: None,
        error: None,
        seq,
    }
}

fn agent(name: &str, state: AgentState, millis: i64) -> AgentStatus {
    AgentStatus {
        name: name.to_string(),
        state,
        session_id: Some(format!("sess-{name}")),
        tokens: 0,
        duration_ms: millis,
    }
}

fn stage(name: &str, state: StageState, agents: Vec<AgentStatus>) -> StageStatus {
    StageStatus {
        name: name.to_string(),
        state,
        gate: Gate::Auto,
        agents,
    }
}

fn process(id: &str, command: &str, status: ProcessStatus, secs: u64) -> ProcessSnapshot {
    ProcessSnapshot {
        id: id.to_string(),
        command: command.to_string(),
        pid: 4242,
        status,
        age: Duration::from_secs(secs),
        last_line: None,
        exit_reported: false,
    }
}

fn usage(input: i64, output: i64, cache_read: i64, cost: f64) -> AgentUsage {
    AgentUsage {
        input,
        output,
        cache_read,
        cost: Some(cost),
    }
}

fn shell_approval(command: &str) -> ToolApprovalRequest {
    ToolApprovalRequest {
        origin: None,
        delegated: None,
        working_dir: None,
        id: "req-1".to_string(),
        tool_name: "shell".to_string(),
        arguments: serde_json::json!({ "command": command })
            .as_object()
            .cloned()
            .expect("an object"),
        prompt: None,
    }
}

/// An idle session: nothing but the main agent.
fn quiet(now: Instant) -> App {
    let mut app = App::new(None);
    app.header = "20261215-3".to_string();
    app.model = "claude-sonnet-4.5".to_string();
    app.kaji_mode = KajiMode::Approve;
    app.set_working_dir(std::path::PathBuf::from("/work/kaji"));
    app.mission.ascii = false;
    app.mission.started = now - Duration::from_secs(5);
    app.mission.open = true;
    app
}

/// A busy session: a turn waiting on a shell approval, two subagents (one
/// running a tool), a workflow with a failed stage, two background
/// processes, the context at 62 %.
fn realistic(now: Instant) -> App {
    let mut app = quiet(now);
    app.mission.started = now - Duration::from_secs(724);
    app.context_used = Some(124_000);
    app.context_limit = Some(200_000);
    app.cost_total = Some(1.84);
    app.tokens_total_in = 152_000;
    app.tokens_total_out = 6_400;
    app.usage_ready = true;
    app.last_call = Some(LastCall {
        input_tokens: 12_000,
        output_tokens: 450,
        cache_read_tokens: Some(9_600),
        time_to_first_token_ms: Some(1_200),
    });
    app.turn_active = true;
    app.turn_started = Some(now - Duration::from_secs(14));
    app.turn_has_visible_output = true;
    app.tool_approval = Some(shell_approval("cargo test -p kaji-cli"));

    let mut review = blade("t1", "review-api", ForgeStatus::Running, 220, 0);
    review.current_tool = Some("developer__shell".to_string());
    app.forge.tasks.insert("t1".to_string(), review);
    app.forge.tasks.insert(
        "t2".to_string(),
        blade("t2", "docs-sync", ForgeStatus::Running, 95, 1),
    );

    app.mission.set_workflow(
        Some(WorkflowState {
            workflow: "review".to_string(),
            stages: vec![
                stage(
                    "collect",
                    StageState::Done,
                    vec![
                        agent("scanner", AgentState::Done, 12_000),
                        agent("linter", AgentState::Done, 9_000),
                    ],
                ),
                stage(
                    "validate",
                    StageState::Failed(FailureCause::Budget(BudgetLimit::Tokens)),
                    vec![agent(
                        "verdict",
                        AgentState::Failed(FailureCause::Budget(BudgetLimit::Tokens)),
                        122_000,
                    )],
                ),
                stage(
                    "report",
                    StageState::Pending,
                    vec![AgentStatus {
                        session_id: None,
                        ..agent("writer", AgentState::Pending, 0)
                    }],
                ),
            ],
        }),
        now,
    );
    app.mission.usage = HashMap::from([
        ("t1".to_string(), usage(48_000, 3_100, 38_400, 0.31)),
        ("t2".to_string(), usage(9_000, 800, 0, 0.11)),
        ("sess-scanner".to_string(), usage(6_000, 300, 0, 0.12)),
        ("sess-linter".to_string(), usage(5_000, 250, 0, 0.09)),
        ("sess-verdict".to_string(), usage(4_000, 200, 0, 0.06)),
    ]);

    let mut dev = process("p1", "npm run dev", ProcessStatus::Running, 495);
    dev.last_line = Some("Local: http://127.0.0.1:5173/".to_string());
    app.procs.apply_snapshot(vec![
        dev,
        process(
            "p2",
            "cargo test --workspace",
            ProcessStatus::Exited {
                exit: Exit::Code(0),
                stopped_by: None,
            },
            48,
        ),
    ]);
    app
}

fn row<'a>(scene: &'a Scene, target: &MissionTarget) -> &'a Row {
    scene
        .activity
        .iter()
        .find(|row| row.target == *target)
        .unwrap_or_else(|| panic!("no row for {target:?}"))
}

fn blade_target(id: &str) -> MissionTarget {
    MissionTarget::Blade { id: id.to_string() }
}

fn stage_target(stage: &str) -> MissionTarget {
    MissionTarget::Stage {
        stage: stage.to_string(),
    }
}

fn process_target(id: &str) -> MissionTarget {
    MissionTarget::Process { id: id.to_string() }
}

/// The screen as the user sees it: mission control over the two status-bar
/// rows, drawn the way `ui::draw` lays them out, overlays left aside.
fn screen(app: &App, now: Instant, width: u16, height: u16) -> Vec<String> {
    let scene = scene(app, now);
    let selected = selection(app, &scene);
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
    terminal
        .draw(|frame| {
            let bar = if height >= 8 {
                2
            } else {
                u16::from(height >= 3)
            };
            render(
                frame,
                &scene,
                selected,
                Rect::new(0, 0, width, height - bar),
            );
            if bar == 2 {
                frame.render_widget(
                    Paragraph::new(vec![
                        statusbar::render_project(app, width),
                        statusbar::render_telemetry(app, width),
                    ]),
                    Rect::new(0, height - 2, width, 2),
                );
            }
        })
        .expect("draw");
    rows_of(terminal.backend().buffer())
}

fn rows_of(buffer: &ratatui::buffer::Buffer) -> Vec<String> {
    (0..buffer.area.height)
        .map(|y| {
            let mut line = String::new();
            let mut x = 0;
            while x < buffer.area.width {
                let symbol = buffer[(x, y)].symbol();
                line.push_str(symbol);
                x += u16::try_from(gitstatus::display_width(symbol).max(1)).unwrap_or(1);
            }
            line.trim_end().to_string()
        })
        .collect()
}

/// The status bar's blade cursor pulses with the clock; the pulse is
/// normalised so the rest of the row can be compared.
fn steady(rows: Vec<String>) -> Vec<String> {
    rows.into_iter()
        .map(|row| row.replace(['▋', '▌', '▍'], "▊"))
        .collect()
}

fn assert_screen(actual: &[String], expected: &[&str]) {
    let expected: Vec<String> = expected.iter().map(|row| row.to_string()).collect();
    assert_eq!(
        actual,
        expected.as_slice(),
        "\nactual:\n{}\nexpected:\n{}",
        actual.join("\n"),
        expected.join("\n")
    );
}

const SCREEN_80X24: &[&str] = &[
    "╭ 炉 Mission control · session 20261215-3 · workflow review ───────────────────╮",
    "│ Context 62% (124k of 200k) · Cost $1.84 (agents $0.69) · 12m04s · approve    │",
    "│ NEEDS YOU (2) ───────────────────────────────────────────────────────────────│",
    "│▸ ◔ Approve shell: cargo test -p kaji-cli                     answer in dialog│",
    "│  ✗ Agent validate › verdict failed: token budget exceeded          Enter view│",
    "│ ACTIVITY (9) ────────────────────────────────────── state ─────── time ─ cost│",
    "│  Main agent  waiting for approval: shell            ◔ needs you    14s  $1.15│",
    "│  Agent       review-api · developer__shell          ● running    3m40s  $0.31│",
    "│  Agent       docs-sync                              ● running    1m35s  $0.11│",
    "│  Stage       review › collect (2 agents)            ✓ done         12s  $0.21│",
    "│  Stage       review › validate                      ✗ failed     2m02s  $0.06│",
    "│  Agent       validate › verdict                     ✗ failed     2m02s  $0.06│",
    "│  Stage       review › report                        ○ queued         -      -│",
    "│  Process p1  npm run dev                            ● running    8m15s      -│",
    "│  Process p2  cargo test --workspace                 ✓ exit 0       48s      -│",
    "│ DETAILS · Approval shell ────────────────────────────────────────────────────│",
    "│  Tool      shell                                                             │",
    "│  Asks      cargo test -p kaji-cli                                            │",
    "│  Rule      cargo test * (used by s and a)                                    │",
    "│  Answer    in the dialog: y once · s session · a always · n deny             │",
    "│                                                                              │",
    "╰ ↑↓ select · Esc close ───────────────────────────────────────────────────────╯",
    "STATUS-1",
    "STATUS-2",
];

const SCREEN_60X20: &[&str] = &[
    "╭ 炉 Mission control · workflow review ────────────────────╮",
    "│ Ctx 62% (124k/200k) · $1.84 · 12m04s · approve           │",
    "│ NEEDS YOU (2) ───────────────────────────────────────────│",
    "│▸ ◔ Approve shell: cargo test -p kaji-c…  answer in dialog│",
    "│  ✗ Agent validate › verdict failed: to…        Enter view│",
    "│ ACTIVITY (9) ───────────────────────── state ─────── time│",
    "│  Main   waiting for approval: shell    ◔ needs you    14s│",
    "│  Agent  review-api · developer__shell  ● running    3m40s│",
    "│  Agent  docs-sync                      ● running    1m35s│",
    "│  Stage  review › collect (2 agents)    ✓ done         12s│",
    "│  Stage  review › validate              ✗ failed     2m02s│",
    "│  Agent  validate › verdict             ✗ failed     2m02s│",
    "│  Stage  review › report                ○ queued         -│",
    "│  Proc   p1 npm run dev                 ● running    8m15s│",
    "│  Proc   p2 cargo test --workspace      ✓ exit 0       48s│",
    "│                                                          │",
    "│                                                          │",
    "╰ ↑↓ select · Esc close ───────────────────────────────────╯",
    "STATUS-1",
    "STATUS-2",
];

const SCREEN_120X40: &[&str] = &[
    "╭ 炉 Mission control · session 20261215-3 · workflow review ───────────────────────────────────────────────────────────╮",
    "│ Context 62% (124k of 200k tokens) · Cost $1.84 this session (agents $0.69) · Session 12m04s · Mode approve           │",
    "│ NEEDS YOU (2) ───────────────────────────────────────────────────────────────│ DETAILS · Approval shell ─────────────│",
    "│▸ ◔ Approve shell: cargo test -p kaji-cli                     answer in dialog│  Tool      shell                      │",
    "│  ✗ Agent validate › verdict failed: token budget exceeded          Enter view│  Asks      cargo test -p kaji-cli     │",
    "│ ACTIVITY (9) ────────────────────────────────────── state ─────── time ─ cost│  Rule      cargo test * (used by s and│",
    "│  Main agent  waiting for approval: shell            ◔ needs you    14s  $1.15│            a)                         │",
    "│  Agent       review-api · developer__shell          ● running    3m40s  $0.31│  Answer    in the dialog: y once · s  │",
    "│  Agent       docs-sync                              ● running    1m35s  $0.11│            session · a always · n deny│",
    "│  Stage       review › collect (2 agents)            ✓ done         12s  $0.21│                                       │",
    "│  Stage       review › validate                      ✗ failed     2m02s  $0.06│                                       │",
    "│  Agent       validate › verdict                     ✗ failed     2m02s  $0.06│                                       │",
    "│  Stage       review › report                        ○ queued         -      -│                                       │",
    "│  Process p1  npm run dev                            ● running    8m15s      -│                                       │",
    "│  Process p2  cargo test --workspace                 ✓ exit 0       48s      -│                                       │",
    "│                                                                              │                                       │",
    "│                                                                              │                                       │",
    "│                                                                              │                                       │",
    "│                                                                              │                                       │",
    "│                                                                              │                                       │",
    "│                                                                              │                                       │",
    "│                                                                              │                                       │",
    "│                                                                              │                                       │",
    "│                                                                              │                                       │",
    "│                                                                              │                                       │",
    "│                                                                              │                                       │",
    "│                                                                              │                                       │",
    "│                                                                              │                                       │",
    "│                                                                              │                                       │",
    "│                                                                              │                                       │",
    "│                                                                              │                                       │",
    "│                                                                              │                                       │",
    "│                                                                              │                                       │",
    "│                                                                              │                                       │",
    "│                                                                              │                                       │",
    "│                                                                              │                                       │",
    "│                                                                              │                                       │",
    "╰ ↑↓ select · Esc close ───────────────────────────────────────────────────────────────────────────────────────────────╯",
    "STATUS-1",
    "STATUS-2",
];

const EMPTY_80X24: &[&str] = &[
    "╭ 炉 Mission control · session 20261215-3 ─────────────────────────────────────╮",
    "│ Context ? · Cost $? · 5s · approve                                           │",
    "│ ACTIVITY (1) ────────────────────────────────────── state ─────── time ─ cost│",
    "│▸ Main agent  waiting for your message               ◦ idle           -      -│",
    "│  Subagents, workflow stages (/workflow) and background processes appear here.│",
    "│ DETAILS · Main agent ────────────────────────────────────────────────────────│",
    "│  State     ◦ idle                                                            │",
    "│  Doing     waiting for your message                                          │",
    "│  Model     claude-sonnet-4.5                                                 │",
    "│  Mode      approve                                                           │",
    "│                                                                              │",
    "│                                                                              │",
    "│                                                                              │",
    "│                                                                              │",
    "│                                                                              │",
    "│                                                                              │",
    "│                                                                              │",
    "│                                                                              │",
    "│                                                                              │",
    "│                                                                              │",
    "│                                                                              │",
    "╰ ↑↓ select · Enter chat · Esc close ──────────────────────────────────────────╯",
    "STATUS-1",
    "STATUS-2",
];

/// The two status-bar rows are the status bar's own; mission control only
/// promises they are there, under it.
fn with_status(expected: &[&str], actual: &[String]) -> Vec<String> {
    let mut rows: Vec<String> = expected.iter().map(|row| row.to_string()).collect();
    let count = rows.len();
    rows[count - 2] = actual[count - 2].clone();
    rows[count - 1] = actual[count - 1].clone();
    rows
}

fn check_screen(app: &App, now: Instant, width: u16, height: u16, expected: &[&str]) {
    let _theme = theme::test_guard();
    let actual = steady(screen(app, now, width, height));
    let status = &actual[actual.len() - 2..];
    assert!(
        status[0].contains("approve") && status[1].contains("claude-sonnet-4.5"),
        "the status bar stays under mission control: {status:?}"
    );
    let expected = with_status(expected, &actual);
    let expected: Vec<&str> = expected.iter().map(String::as_str).collect();
    assert_screen(&actual, &expected);
    for row in &actual {
        assert!(
            gitstatus::display_width(row) <= usize::from(width),
            "{row:?} overflows {width} columns"
        );
    }
}

#[test]
fn the_busy_session_reads_at_eighty_by_twenty_four() {
    let now = Instant::now();
    check_screen(&realistic(now), now, 80, 24, SCREEN_80X24);
}

#[test]
fn the_busy_session_degrades_at_sixty_by_twenty() {
    let now = Instant::now();
    check_screen(&realistic(now), now, 60, 20, SCREEN_60X20);
}

#[test]
fn the_busy_session_uses_the_width_at_one_twenty_by_forty() {
    let now = Instant::now();
    check_screen(&realistic(now), now, 120, 40, SCREEN_120X40);
}

#[test]
fn an_empty_session_shows_the_main_agent_and_where_work_appears() {
    let now = Instant::now();
    check_screen(&quiet(now), now, 80, 24, EMPTY_80X24);
}

/// The real `ui::draw` keeps the status bar under the view.
#[test]
fn the_status_bar_stays_under_mission_control() {
    let _theme = theme::test_guard();
    let app = quiet(Instant::now());
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("terminal");
    terminal.draw(|frame| ui::draw(frame, &app)).expect("draw");
    let rows = rows_of(terminal.backend().buffer());

    assert!(rows[0].contains("Mission control"), "{rows:#?}");
    assert!(rows[21].contains("Esc close"), "{rows:#?}");
    assert!(rows[23].contains("claude-sonnet-4.5"), "{rows:#?}");
}

#[test]
fn no_size_makes_the_view_panic_or_overflow() {
    let _theme = theme::test_guard();
    let now = Instant::now();
    for app in [realistic(now), quiet(now)] {
        let scene = scene(&app, now);
        for width in [
            0u16, 1, 2, 5, 10, 20, 33, 59, 60, 69, 70, 79, 80, 99, 100, 120, 200,
        ] {
            for height in [0u16, 1, 2, 3, 4, 5, 8, 12, 24, 40] {
                for selected in [0, 4, scene.len().saturating_sub(1)] {
                    let lines = screen_lines(&scene, selected, width, height);
                    assert_eq!(lines.len(), usize::from(height), "{width}x{height}");
                    for line in lines {
                        assert!(
                            line.width() <= usize::from(width),
                            "{width}x{height}: {line:?}"
                        );
                    }
                }
            }
        }
        let mut terminal = Terminal::new(TestBackend::new(20, 5)).expect("terminal");
        terminal.draw(|frame| ui::draw(frame, &app)).expect("20x5");
    }
}

/// The kanji is an accent before an English title, never a label alone.
#[test]
fn the_only_kanji_sits_next_to_its_english_title() {
    let now = Instant::now();
    for width in [60, 80, 120] {
        let rows = screen(&realistic(now), now, width, 30);
        for row in &rows[..rows.len() - 2] {
            let rest = row.replace("炉 Mission control", "");
            assert!(
                !rest.chars().any(|c| ('\u{3000}'..='\u{9fff}').contains(&c)),
                "{row:?}"
            );
        }
    }
}

#[test]
fn ascii_glyphs_replace_every_state_symbol_and_the_kanji() {
    let now = Instant::now();
    let mut app = realistic(now);
    app.mission.ascii = true;
    let rows = screen(&app, now, 80, 24);

    for row in &rows[..22] {
        assert!(
            row.is_ascii() || row.contains('·') || row.contains('›') || row.contains('↑'),
            "{row:?}"
        );
        for glyph in ["○", "●", "◦", "◔", "‖", "✓", "✗", "⊘", "▸", "─", "炉"] {
            assert!(!row.contains(glyph), "{glyph} in {row:?}");
        }
    }
    assert!(rows[0].starts_with("+ Mission control"), "{:?}", rows[0]);
    assert!(rows[3].starts_with("|> ? Approve shell"), "{:?}", rows[3]);
    assert!(rows[21].starts_with("+ ↑↓ select"), "{:?}", rows[21]);
    assert!(rows[13].contains("* running"), "{:?}", rows[13]);
}

#[test]
fn every_state_reads_as_a_glyph_and_a_word_and_running_never_looks_failed() {
    let states = [
        State::Queued,
        State::Running,
        State::Idle,
        State::NeedsYou,
        State::Paused,
        State::Done,
        State::Failed,
        State::Cancelled,
        State::Stopping,
        State::Stopped,
        State::Exit(0),
        State::Exit(101),
        State::Killed,
        State::Ended,
    ];
    for state in states {
        for ascii in [false, true] {
            let badge = state.badge(ascii);
            let (glyph, word) = badge.split_once(' ').expect("glyph and word");
            assert_eq!(gitstatus::display_width(glyph), 1, "{badge}");
            assert!(word.is_ascii(), "{badge}");
            assert!(!word.is_empty());
            if ascii {
                assert!(glyph.is_ascii(), "{badge}");
            }
        }
    }
    let _theme = theme::test_guard();
    assert_ne!(State::Running.style(), State::Failed.style());
    assert_ne!(State::Running.style().fg, State::Failed.style().fg);
    assert_eq!(State::Exit(0).glyph(false), "✓");
    assert_eq!(State::Exit(101).glyph(false), "✗");
    assert_eq!(State::Cancelled.glyph(false), "⊘");
}

#[test]
fn the_main_agent_row_says_what_the_turn_is_doing() {
    let now = Instant::now();
    let mut app = quiet(now);
    let main = |app: &App| row(&scene(app, now), &MissionTarget::Main).clone();

    let idle = main(&app);
    assert_eq!(idle.state, State::Idle);
    assert_eq!(idle.text, "waiting for your message");
    assert_eq!(idle.elapsed, None);
    assert_eq!(idle.stop, None, "nothing to stop");

    app.turn_active = true;
    app.turn_started = Some(now - Duration::from_secs(3));
    let waiting = main(&app);
    assert_eq!(waiting.state, State::Running);
    assert_eq!(waiting.text, "calling claude-sonnet-4.5 (no reply yet)");
    assert_eq!(waiting.elapsed, Some(Duration::from_secs(3)));
    assert_eq!(waiting.stop, Some(Stop::Turn));

    app.turn_has_visible_output = true;
    assert_eq!(main(&app).text, "calling claude-sonnet-4.5 (streaming)");

    app.tool_approval = Some(shell_approval("ls"));
    let blocked = main(&app);
    assert_eq!(blocked.state, State::NeedsYou);
    assert_eq!(blocked.text, "waiting for approval: shell");
}

#[test]
fn the_main_agent_cost_is_the_session_minus_the_priced_agents() {
    let now = Instant::now();
    let scene = scene(&realistic(now), now);
    let main = row(&scene, &MissionTarget::Main);

    assert_eq!(main.cost.map(money).as_deref(), Some("$1.15"));
    assert_eq!(
        scene.summary.agents_cost.map(money).as_deref(),
        Some("$0.69")
    );

    let mut app = realistic(now);
    app.mission.usage.remove("t2");
    let scene = super::scene(&app, now);
    assert_eq!(
        row(&scene, &MissionTarget::Main).cost,
        None,
        "an unpriced agent makes the main share unknown, not inflated"
    );
    assert_eq!(row(&scene, &blade_target("t2")).cost, None);
}

#[test]
fn a_subagent_row_names_its_tool_its_state_and_its_figures() {
    let now = Instant::now();
    let mut app = realistic(now);
    let mut failed = blade("t3", "dep-audit", ForgeStatus::Failed, 122, 2);
    failed.error = Some("token budget exceeded".to_string());
    app.forge.tasks.insert("t3".to_string(), failed);
    app.forge.tasks.insert(
        "t4".to_string(),
        blade("t4", "cleanup", ForgeStatus::Cancelled, 4, 3),
    );
    let scene = scene(&app, now);

    let running = row(&scene, &blade_target("t1"));
    assert_eq!(running.text, "review-api · developer__shell");
    assert_eq!(running.state, State::Running);
    assert_eq!(running.elapsed, Some(Duration::from_secs(220)));
    assert!(running
        .details
        .contains(&detail("Tokens", "in 48k (cache 80%) · out 3.1k tokens")));
    assert_eq!(
        running.stop,
        Some(Stop::Blade {
            id: "t1".to_string()
        })
    );

    let failed = row(&scene, &blade_target("t3"));
    assert_eq!(failed.state, State::Failed);
    assert_eq!(failed.stop, None);
    assert!(scene
        .needs
        .iter()
        .any(|need| need.text == "Agent dep-audit failed: token budget exceeded"));

    let cancelled = row(&scene, &blade_target("t4"));
    assert_eq!(cancelled.state.badge(false), "⊘ cancelled");
}

#[test]
fn stage_rows_cover_every_stage_and_only_the_live_or_failed_agents() {
    let now = Instant::now();
    let scene = scene(&realistic(now), now);
    let kinds: Vec<(Kind, &str)> = scene
        .activity
        .iter()
        .map(|row| (row.kind, row.text.as_str()))
        .collect();

    assert_eq!(
        kinds,
        vec![
            (Kind::Main, "waiting for approval: shell"),
            (Kind::Agent, "review-api · developer__shell"),
            (Kind::Agent, "docs-sync"),
            (Kind::Stage, "review › collect (2 agents)"),
            (Kind::Stage, "review › validate"),
            (Kind::Agent, "validate › verdict"),
            (Kind::Stage, "review › report"),
            (Kind::Process, "npm run dev"),
            (Kind::Process, "cargo test --workspace"),
        ]
    );
    assert_eq!(row(&scene, &stage_target("collect")).state, State::Done);
    assert_eq!(row(&scene, &stage_target("validate")).state, State::Failed);
    assert_eq!(row(&scene, &stage_target("report")).state, State::Queued);
    assert!(row(&scene, &stage_target("validate"))
        .details
        .contains(&detail("Cause", "token budget exceeded (max_tokens)")));
}

#[test]
fn an_open_gate_is_a_need_and_enter_decides_it() {
    let now = Instant::now();
    let mut app = quiet(now);
    app.mission.set_workflow(
        Some(WorkflowState {
            workflow: "review".to_string(),
            stages: vec![stage(
                "validate",
                StageState::Waiting,
                vec![agent("verdict", AgentState::Pending, 0)],
            )],
        }),
        now - Duration::from_secs(250),
    );
    let scene = scene(&app, now);

    assert_eq!(scene.needs.len(), 1);
    assert_eq!(
        scene.needs[0].text,
        "Gate \"validate\" waits for your decision"
    );
    assert_eq!(
        scene.needs[0].enter,
        Some(Enter::Decide {
            stage: "validate".to_string()
        })
    );
    let gate = row(&scene, &stage_target("validate"));
    assert_eq!(gate.state, State::NeedsYou);
    assert_eq!(gate.elapsed, Some(Duration::from_secs(250)), "waiting for");
}

#[test]
fn needs_list_the_approval_then_gates_then_failures() {
    let now = Instant::now();
    let mut app = realistic(now);
    app.gate_open = true;
    app.procs.apply_snapshot(vec![
        process(
            "p3",
            "cargo build",
            ProcessStatus::Exited {
                exit: Exit::Code(101),
                stopped_by: None,
            },
            20,
        ),
        process(
            "p4",
            "python3 -m http.server",
            ProcessStatus::Exited {
                exit: Exit::Signal(15),
                stopped_by: Some(StopOrigin::User),
            },
            20,
        ),
    ]);
    let scene = scene(&app, now);
    let needs: Vec<&str> = scene.needs.iter().map(|need| need.text.as_str()).collect();

    assert_eq!(
        needs,
        vec![
            "Approve shell: cargo test -p kaji-cli",
            "SPEC gate waits for your decision",
            "Agent validate › verdict failed: token budget exceeded",
            "Process p3 exit 101: cargo build",
        ],
        "a process the user stopped needs nothing"
    );
    assert_eq!(
        row(&scene, &process_target("p4")).state.badge(false),
        "⊘ stopped"
    );
    assert_eq!(scene.needs[0].enter, Some(Enter::Dialog));
}

#[test]
fn a_process_row_shows_its_command_and_its_last_output() {
    let now = Instant::now();
    let mut app = realistic(now);
    let scene_before = scene(&app, now);
    let dev = row(&scene_before, &process_target("p1"));
    assert!(dev
        .details
        .contains(&detail("Output", "Local: http://127.0.0.1:5173/")));
    assert_eq!(
        dev.enter,
        Some(Enter::Output {
            id: "p1".to_string()
        })
    );
    assert_eq!(
        dev.stop,
        Some(Stop::Process {
            id: "p1".to_string()
        })
    );

    app.mission.output = Some((
        "p1".to_string(),
        vec!["ready in 300 ms".to_string(), "GET / 200".to_string()],
    ));
    let scene = scene(&app, now);
    let dev = row(&scene, &process_target("p1"));
    assert!(dev.details.contains(&detail("Output", "ready in 300 ms")));
    assert!(dev.details.contains(&detail("", "GET / 200")));
    assert_eq!(row(&scene, &process_target("p2")).stop, None);
}

#[test]
fn the_summary_keeps_its_units_at_every_width() {
    let now = Instant::now();
    let scene = scene(&realistic(now), now);

    assert_eq!(
        summary_text(&scene, 119),
        "Context 62% (124k of 200k tokens) · Cost $1.84 this session (agents $0.69) · Session 12m04s · Mode approve"
    );
    assert_eq!(
        summary_text(&scene, 79),
        "Context 62% (124k of 200k) · Cost $1.84 (agents $0.69) · 12m04s · approve"
    );
    assert_eq!(
        summary_text(&scene, 59),
        "Ctx 62% (124k/200k) · $1.84 · 12m04s · approve"
    );
    assert_eq!(summary_text(&scene, 30), "62% · $1.84 · 12m04s");
    assert!(gitstatus::display_width(&summary_text(&scene, 10)) <= 10);
}

#[test]
fn the_footer_offers_only_the_keys_the_row_answers() {
    let now = Instant::now();
    let app = realistic(now);
    let scene = scene(&app, now);
    let index = |target: &MissionTarget| {
        scene.needs.len()
            + scene
                .activity
                .iter()
                .position(|row| row.target == *target)
                .expect("a row")
    };

    assert_eq!(footer_text(&scene, 0, 80), "↑↓ select · Esc close");
    assert_eq!(
        footer_text(&scene, index(&blade_target("t1")), 80),
        "↑↓ select · Enter view · x stop · Esc close"
    );
    assert_eq!(
        footer_text(&scene, index(&process_target("p1")), 80),
        "↑↓ select · Enter output · x stop · Esc close"
    );
    assert_eq!(
        footer_text(&scene, index(&stage_target("report")), 80),
        "↑↓ select · p pause · Esc close"
    );
    assert_eq!(
        footer_text(&scene, index(&blade_target("t1")), 36),
        "↑↓ select · Enter view · Esc close"
    );
    assert_eq!(
        footer_text(&scene, index(&blade_target("t1")), 30),
        "↑↓ select · Esc close"
    );
    assert_eq!(footer_text(&scene, 0, 12), "Esc close");
    assert!(gitstatus::display_width(&footer_text(&scene, 0, 4)) <= 4);
}

#[test]
fn a_pending_confirmation_takes_the_footer() {
    let now = Instant::now();
    let mut app = realistic(now);
    app.mission.confirm = Some(Confirm::StopProcess("p1".to_string()));
    let scene = scene(&app, now);

    assert_eq!(
        footer_text(&scene, 0, 80),
        "stop p1? y: stop it · other key: keep it"
    );
}

#[test]
fn the_selected_row_carries_the_marker_and_reverse_video() {
    let _theme = theme::test_guard();
    let now = Instant::now();
    let app = realistic(now);
    let scene = scene(&app, now);
    let selected = scene.needs.len() + 1;
    let lines = screen_lines(&scene, selected, 80, 22);
    let row = lines
        .iter()
        .find(|line| line.to_string().contains("review-api"))
        .expect("the subagent row");

    assert!(row.to_string().starts_with("▸ "), "{row:?}");
    assert!(row
        .spans
        .iter()
        .all(|span| span.style.add_modifier.contains(Modifier::REVERSED)));
    let other = lines
        .iter()
        .find(|line| line.to_string().contains("docs-sync"))
        .expect("another row");
    assert!(other.to_string().starts_with("  "));
    assert!(!other
        .spans
        .iter()
        .any(|span| span.style.add_modifier.contains(Modifier::REVERSED)));
}

#[test]
fn the_details_follow_the_selection() {
    let now = Instant::now();
    let app = realistic(now);
    let scene = scene(&app, now);
    let selected = scene.needs.len() + 1;
    let rows: Vec<String> = screen_lines(&scene, selected, 80, 22)
        .iter()
        .map(|line| line.to_string().trim_end().to_string())
        .collect();

    let header = rows
        .iter()
        .position(|row| row.starts_with(" DETAILS · Agent review-api"))
        .unwrap_or_else(|| panic!("{rows:#?}"));
    assert_eq!(rows[header + 1], "  Task      review-api");
    assert_eq!(rows[header + 2], "  State     ● running for 3m40s");
    assert_eq!(rows[header + 3], "  Doing     tool: developer__shell");
}

/// The executor only measures an agent once it finishes: a running agent's
/// clock comes from when the view first saw it running, so it keeps moving
/// while the main agent sits idle.
#[test]
fn a_running_workflow_agent_keeps_counting_while_the_main_agent_is_idle() {
    let started = Instant::now();
    let mut app = quiet(started);
    let running = WorkflowState {
        workflow: "review".to_string(),
        stages: vec![stage(
            "collect",
            StageState::Running,
            vec![agent("scanner", AgentState::Running, 0)],
        )],
    };
    app.mission.set_workflow(Some(running.clone()), started);
    app.mission
        .set_workflow(Some(running), started + Duration::from_secs(30));
    let scanner = MissionTarget::Agent {
        stage: "collect".to_string(),
        agent: "scanner".to_string(),
    };

    let later = scene(&app, started + Duration::from_secs(65));
    assert_eq!(
        row(&later, &scanner).elapsed,
        Some(Duration::from_secs(65)),
        "the clock counts from the first sight, not from the last snapshot"
    );
    assert_eq!(
        row(&later, &stage_target("collect")).elapsed,
        Some(Duration::from_secs(65))
    );
    assert_eq!(row(&later, &MissionTarget::Main).state, State::Idle);
}

#[test]
fn the_beat_keeps_running_while_anything_on_screen_can_change() {
    let mut app = App::new(None);
    assert!(!wants_beat(&app, false), "an idle session sleeps");
    assert!(wants_beat(&app, true), "a live workflow");

    app.mission.open = true;
    assert!(
        wants_beat(&app, false),
        "an open mission control keeps its clocks"
    );
    app.mission.open = false;

    app.forge.tasks.insert(
        "t1".to_string(),
        blade("t1", "audit", ForgeStatus::Running, 1, 0),
    );
    assert!(!app.turn_active);
    assert!(
        wants_beat(&app, false),
        "a subagent runs under an idle main agent"
    );
    app.forge.tasks.clear();
    app.forge.view = crate::tui::forge::ForgeView::ForcedClosed;

    app.procs.apply_snapshot(vec![process(
        "p1",
        "npm run dev",
        ProcessStatus::Running,
        1,
    )]);
    assert!(wants_beat(&app, false), "a background process runs");
}

#[test]
fn the_cursor_follows_its_actor_when_a_need_appears_above() {
    let now = Instant::now();
    let mut app = realistic(now);
    app.tool_approval = None;
    let before = scene(&app, now);
    let index = before.needs.len() + 2;
    let target = before.item(index).expect("a row").target.clone();
    assert_eq!(target, blade_target("t2"));
    app.mission.select(index, Some(target.clone()));

    app.tool_approval = Some(shell_approval("ls"));
    let after = scene(&app, now);
    let resolved = selection(&app, &after);

    assert_eq!(after.item(resolved).expect("a row").target, &target);
    assert_eq!(resolved, index + 1);
}

/// `NO_COLOR`: not one cell keeps a colour; every state still reads as a
/// glyph and a word, and the selection as the marker and reverse video.
#[test]
fn no_color_keeps_every_state_and_the_selection_readable() {
    let _theme = theme::test_guard();
    theme::set_active("gruvbox").expect("built-in theme");
    theme::set_no_color(true);
    let now = Instant::now();
    let app = realistic(now);
    let scene = scene(&app, now);
    let selected = selection(&app, &scene);
    let mut terminal = Terminal::new(TestBackend::new(80, 22)).expect("terminal");
    terminal
        .draw(|frame| render(frame, &scene, selected, Rect::new(0, 0, 80, 22)))
        .expect("draw");
    let buffer = terminal.backend().buffer();

    for y in 0..buffer.area.height {
        for x in 0..buffer.area.width {
            let cell = &buffer[(x, y)];
            assert_eq!(
                (cell.fg, cell.bg),
                (ratatui::style::Color::Reset, ratatui::style::Color::Reset),
                "cell ({x},{y}) {:?} keeps a colour",
                cell.symbol()
            );
        }
    }
    let rows = rows_of(buffer);
    for state in [
        "◔ needs you",
        "● running",
        "✓ done",
        "✗ failed",
        "○ queued",
        "✓ exit 0",
    ] {
        assert!(
            rows.iter().any(|row| row.contains(state)),
            "{state}: {rows:#?}"
        );
    }
    assert!(rows[3].starts_with("│▸ ◔ Approve shell"), "{:?}", rows[3]);
    assert!((1..79).all(|x| buffer[(x, 3)].modifier.contains(Modifier::REVERSED)));
    assert!(!buffer[(1, 4)].modifier.contains(Modifier::REVERSED));
}

/// An approval is answered in its dialog, never from the list: the dialog is
/// drawn over mission control and takes every key, so ↓ and Enter act in the
/// dialog, the view's cursor stays where it was, and the row says where the
/// answer goes instead of offering an Enter that would never reach it.
#[test]
fn an_approval_is_answered_in_its_dialog_in_front_of_mission_control() {
    let _theme = theme::test_guard();
    let now = Instant::now();
    let mut app = realistic(now);
    let request = app.tool_approval.take().expect("the scene's approval");
    app.approval_guard = Duration::ZERO;
    app.open_tool_approval(request);
    let cursor = (app.mission.selected, app.mission.selected_key().cloned());

    let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("terminal");
    terminal.draw(|frame| ui::draw(frame, &app)).expect("draw");
    let rows = rows_of(terminal.backend().buffer());
    assert!(
        rows.iter().any(|row| row.contains("Allow shell?")),
        "{rows:#?}"
    );
    assert!(
        rows.iter().any(|row| row.contains("Mission control")),
        "{rows:#?}"
    );

    let scene = scene(&app, now);
    let need = view::need_line(&scene, &scene.needs[0], true, 16, 78).to_string();
    assert!(need.ends_with("answer in dialog"), "{need:?}");
    assert!(!footer_text(&scene, 0, 78).contains("Enter"));

    assert_eq!(app.on_event(&key(KeyCode::Enter)), app::Action::None);
    assert!(app.tool_approval.is_some() && app.mission.open);
    app.on_event(&key(KeyCode::Down));
    assert_eq!(app.approval_ui.choice, Some(0));
    assert_eq!(
        (app.mission.selected, app.mission.selected_key().cloned()),
        cursor
    );
    assert_eq!(
        app.on_event(&key(KeyCode::Enter)),
        app::Action::ToolAnswer(kaji::permission::Permission::AllowOnce)
    );
    assert!(app.mission.open, "answering leaves mission control open");
}

/// `g` and `G` jump to the first and last row, as in every other list.
#[test]
fn g_goes_to_the_top_and_capital_g_to_the_bottom() {
    let now = Instant::now();
    let mut app = realistic(now);
    app.tool_approval = None;
    let last = scene(&app, now).len() - 1;

    app.on_event(&key(KeyCode::Char('G')));
    assert_eq!(selection(&app, &scene(&app, now)), last);
    app.on_event(&key(KeyCode::Char('g')));
    assert_eq!(selection(&app, &scene(&app, now)), 0);
}

fn key(code: KeyCode) -> Event {
    Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
}
