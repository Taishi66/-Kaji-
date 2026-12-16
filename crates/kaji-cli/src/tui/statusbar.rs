//! Permission mode and project on the left, labelled usage and activity on the right.
//!
//! Pure like [`crate::tui::gitstatus::render`], which it delegates the place
//! to: the whole line is built and fitted here, so it is unit-testable without
//! a terminal.

use crate::tui::app::{self, App};
use crate::tui::{gitstatus, icons, procs, theme};
use kaji::config::KajiMode;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

/// Two spaces (間) rather than a bullet: the bar separates by breathing.
const SEPARATOR: &str = "  ";

fn bounded_spans(spans: Vec<Span<'static>>, budget: usize) -> Vec<Span<'static>> {
    let mut remaining = budget;
    let mut output = Vec::new();
    for span in spans {
        if remaining == 0 {
            break;
        }
        let content = gitstatus::truncate_cells(&span.content, remaining);
        remaining = remaining.saturating_sub(gitstatus::display_width(&content));
        output.push(Span::styled(content, span.style));
    }
    output
}

pub fn render_project(app: &App, width: u16) -> Line<'static> {
    let width = usize::from(width);
    let mut spans = bounded_spans(seal_spans(app), width);
    let activity = bounded_spans(
        activity_spans(app),
        width.saturating_sub(total_width(&spans) + 8),
    );
    let remaining = width.saturating_sub(total_width(&spans) + total_width(&activity));
    let place = if width < 80 {
        let name = app
            .working_dir()
            .file_name()
            .unwrap_or_else(|| app.working_dir().as_os_str())
            .to_string_lossy();
        let mut place = vec![Span::styled(name.into_owned(), theme::text())];
        if let Some(git) = &app.git_status {
            place.push(Span::styled(
                format!(" {} {}", theme::PLACE_SEPARATOR, git.branch),
                theme::dim(),
            ));
        }
        bounded_spans(place, remaining)
    } else {
        bounded_spans(
            gitstatus::render(app.git_status.as_ref(), app.working_dir(), remaining),
            remaining,
        )
    };
    spans.extend(place);
    let padding = width.saturating_sub(total_width(&spans) + total_width(&activity));
    spans.push(Span::raw(" ".repeat(padding)));
    spans.extend(activity);
    Line::from(spans)
}

pub fn render_collapsed(app: &App, width: u16) -> Line<'static> {
    let mut spans = bounded_spans(seal_spans(app), usize::from(width));
    let remaining = usize::from(width).saturating_sub(total_width(&spans));
    let model = gitstatus::truncate_cells(
        if app.model.is_empty() {
            "model ?"
        } else {
            &app.model
        },
        remaining,
    );
    spans.push(Span::styled(model, theme::text()));
    Line::from(spans)
}

fn metric_count(value: i64) -> String {
    if value >= 1_000_000_000 {
        format!("{value:.0e}", value = value as f64)
    } else {
        compact_count(value)
    }
}

/// Cost as the bar shows it: `$0.31`, `≥$0.31` when some calls are unpriced,
/// `$?` when nothing could be priced. A positive cost never rounds to zero.
pub fn format_cost(cost: Option<f64>, partial: bool) -> String {
    match cost.filter(|value| value.is_finite() && *value >= 0.0) {
        None => "$?".to_string(),
        Some(value) => {
            let amount = if value >= 10_000.0 {
                format!("${value:.0e}")
            } else if value == 0.0 || value >= 0.01 {
                format!("${value:.2}")
            } else if value >= 0.0001 {
                format!("${value:.4}")
            } else {
                "$<0.0001".to_string()
            };
            if partial {
                format!("≥{amount}")
            } else {
                amount
            }
        }
    }
}

/// One figure of the telemetry line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Figure {
    Context,
    Cost,
    Last,
    Ttfb,
    Tool,
    Agents,
    Procs,
}

const FIGURE_SEPARATOR: &str = " · ";

/// A narrow terminal drops figures in this order; the context share is never
/// dropped, only cut. Running background processes outlast every turn and
/// have no pane of their own, so their count outlives the per-call metrics.
const DROP_ORDER: [Figure; 6] = [
    Figure::Agents,
    Figure::Ttfb,
    Figure::Last,
    Figure::Procs,
    Figure::Tool,
    Figure::Cost,
];

/// The live figures of the telemetry line, already worded. `None` hides a
/// figure: no call made yet, no tool running, no agent alive.
/// The context figures the status bar shows: what `/context` reports.
pub fn status_context(report: &kaji::agents::ContextBreakdown) -> (usize, Option<usize>) {
    (report.used, Some(report.limit).filter(|limit| *limit > 0))
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct LiveFigures {
    pub context: String,
    pub cost: String,
    pub last: Option<String>,
    pub ttfb: Option<String>,
    pub tool: Option<String>,
    pub agents: Option<String>,
    pub procs: Option<String>,
}

impl LiveFigures {
    pub fn from_app(app: &App) -> Self {
        let stale = if app.context_refreshing { "…" } else { "" };
        let context = match (
            app.context_used,
            app.context_limit.filter(|limit| *limit > 0),
        ) {
            (Some(used), Some(limit)) => format!(
                "ctx {}%{stale}",
                (((used as f64 / limit as f64) * 100.0).round() as u64).min(999)
            ),
            (Some(used), None) => format!(
                "ctx ≈{}{stale}",
                metric_count(i64::try_from(used).unwrap_or(i64::MAX))
            ),
            _ => format!("ctx {}", if app.context_refreshing { "…" } else { "n/a" }),
        };
        let last = app.last_call.map(|call| {
            let cache = call
                .cache_read_tokens
                .filter(|_| call.input_tokens > 0)
                .map(|cached| {
                    let share = (cached as f64 / call.input_tokens as f64 * 100.0)
                        .round()
                        .clamp(0.0, 100.0);
                    format!(" (cache {share:.0}%)")
                })
                .unwrap_or_default();
            format!(
                "last in {}{cache} out {}",
                metric_count(call.input_tokens),
                metric_count(call.output_tokens)
            )
        });
        let ttfb = app
            .last_call
            .and_then(|call| call.time_to_first_token_ms)
            .map(|ms| format!("ttfb {:.1}s", ms as f64 / 1000.0));
        let tool = app.running_tool().map(|tool| {
            let others = if tool.others > 0 {
                format!(" +{}", tool.others)
            } else {
                String::new()
            };
            format!(
                "{} {}s{others}",
                truncate_tool_name(&tool.name),
                tool.elapsed.as_secs()
            )
        });
        let agents = match app.forge.running_count() {
            0 => None,
            1 => Some("1 agent".to_string()),
            count => Some(format!("{count} agents")),
        };
        Self {
            context,
            cost: format_cost(app.cost_total, app.cost_partial),
            last,
            ttfb,
            tool,
            agents,
            procs: procs::count_label(app.procs.running_count()),
        }
    }

    fn shown(&self) -> Vec<(Figure, &str)> {
        [
            (Figure::Context, Some(self.context.as_str())),
            (Figure::Cost, Some(self.cost.as_str())),
            (Figure::Last, self.last.as_deref()),
            (Figure::Ttfb, self.ttfb.as_deref()),
            (Figure::Tool, self.tool.as_deref()),
            (Figure::Agents, self.agents.as_deref()),
            (Figure::Procs, self.procs.as_deref()),
        ]
        .into_iter()
        .filter_map(|(figure, text)| Some((figure, text?)))
        .collect()
    }

    /// The figures that fit in `width` cells once joined by ` · `.
    pub fn fit(&self, width: usize) -> Vec<(Figure, String)> {
        if width == 0 {
            return Vec::new();
        }
        let mut shown = self.shown();
        for dropped in DROP_ORDER {
            if joined_width(&shown) <= width {
                break;
            }
            shown.retain(|(figure, _)| *figure != dropped);
        }
        shown
            .into_iter()
            .map(|(figure, text)| (figure, gitstatus::truncate_cells(text, width)))
            .collect()
    }

    pub fn fit_text(&self, width: usize) -> String {
        self.fit(width)
            .into_iter()
            .map(|(_, text)| text)
            .collect::<Vec<_>>()
            .join(FIGURE_SEPARATOR)
    }
}

fn joined_width(figures: &[(Figure, &str)]) -> usize {
    figures
        .iter()
        .map(|(_, text)| gitstatus::display_width(text))
        .sum::<usize>()
        + gitstatus::display_width(FIGURE_SEPARATOR) * figures.len().saturating_sub(1)
}

/// The model name, then the live figures. The figures get the room first; the
/// model keeps at least a few cells and is cut, never dropped.
pub fn render_telemetry(app: &App, width: u16) -> Line<'static> {
    const MODEL_MIN_CELLS: usize = 8;
    let width = usize::from(width);
    let model_name = if app.model.is_empty() {
        "model ?"
    } else {
        &app.model
    };
    let figures =
        LiveFigures::from_app(app).fit(width.saturating_sub(
            width.min(MODEL_MIN_CELLS) + gitstatus::display_width(FIGURE_SEPARATOR),
        ));
    let figures_width = figures
        .iter()
        .map(|(_, text)| gitstatus::display_width(text))
        .sum::<usize>()
        + gitstatus::display_width(FIGURE_SEPARATOR) * figures.len();
    let model = gitstatus::truncate_cells(model_name, width.saturating_sub(figures_width));
    let pressure = app
        .context_used
        .zip(app.context_limit)
        .is_some_and(|(used, limit)| limit > 0 && used as f64 / limit as f64 >= 0.8);
    let mut spans = vec![Span::styled(model, theme::text())];
    for (figure, text) in figures {
        spans.push(Span::styled(FIGURE_SEPARATOR, theme::dim()));
        let style = match figure {
            Figure::Context if pressure => theme::gold(),
            Figure::Cost if app.cost_total.is_some() => theme::gold(),
            Figure::Tool => theme::accent(),
            Figure::Agents | Figure::Procs => theme::dim(),
            _ => theme::text(),
        };
        spans.push(Span::styled(text, style));
    }
    Line::from(bounded_spans(spans, width))
}

/// The word always explains the seal; bold briefly marks a mode change.
fn seal_spans(app: &App) -> Vec<Span<'static>> {
    let color = mode_color(app.kaji_mode);
    let mut spans = vec![Span::styled(
        format!(" {} ", app::kaji_mode_seal(app.kaji_mode)),
        theme::seal(color),
    )];

    if let Some(icon) = icons::mode_icon(app.icons, app.kaji_mode) {
        spans.push(Span::styled(format!(" {icon}"), Style::default().fg(color)));
    }

    let mut word_style = Style::default().fg(color);
    if app.seal_unfolded() {
        word_style = word_style.add_modifier(Modifier::BOLD);
    }
    spans.push(Span::styled(
        format!(" {}", app::kaji_mode_badge(app.kaji_mode)),
        word_style,
    ));

    spans.push(Span::raw("  "));
    spans
}

/// Ce que le sceau promet, en couleur : l'humain décide (indigo, celui de
/// `vous ▸`), kaji juge (or, celui de 鍛冶), personne n'est consulté
/// (vermillon), aucun outil ne tourne (gris).
pub(crate) fn mode_color(mode: KajiMode) -> Color {
    match mode {
        KajiMode::Approve => theme::user_color(),
        KajiMode::SmartApprove => theme::gold_color(),
        KajiMode::Auto => theme::accent_color(),
        KajiMode::Chat => theme::muted_color(),
    }
}

fn activity_spans(app: &App) -> Vec<Span<'static>> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let blades = app.forge.running_count();
    if blades > 0 && !app.forge.visible() {
        push_group(
            &mut spans,
            Span::styled(
                format!("{} {blades} agents", theme::SUBAGENT_GLYPH),
                theme::dim(),
            ),
        );
    }

    if app.turn_active {
        let elapsed = app.turn_started.map(|t| t.elapsed()).unwrap_or_default();
        let phase = app
            .current_tool()
            .map(truncate_tool_name)
            .unwrap_or_else(|| format!("{} thinking", theme::THINKING_GLYPH));
        push_group(
            &mut spans,
            Span::styled(
                format!(
                    "{} {} {phase}",
                    theme::FIRE_GLYPH,
                    theme::blade_frame(elapsed)
                ),
                theme::accent(),
            ),
        );
    }

    if !spans.is_empty() {
        spans.insert(0, Span::raw(SEPARATOR));
        spans.push(Span::raw(" "));
    }
    spans
}

/// Cells a tool name is owed on the fire before it is cut — the place keeps
/// priority through [`fits`], so a long MCP-qualified name never gets to
/// contest it.
const FIRE_PHASE_MAX_WIDTH: usize = 24;

fn truncate_tool_name(name: &str) -> String {
    gitstatus::truncate_cells(name, FIRE_PHASE_MAX_WIDTH)
}

fn push_group(spans: &mut Vec<Span<'static>>, group: Span<'static>) {
    if !spans.is_empty() {
        spans.push(Span::raw(SEPARATOR));
    }
    spans.push(group);
}

/// Four cells at most, truncated rather than rounded: a counter that grows must
/// never widen the telemetry and push the place around.
pub fn compact_count(n: i64) -> String {
    match n.max(0) {
        n @ 0..=999 => n.to_string(),
        n @ 1_000..=9_999 => format!("{}.{}k", n / 1_000, n % 1_000 / 100),
        n @ 10_000..=999_999 => format!("{}k", n / 1_000),
        n @ 1_000_000..=9_999_999 => format!("{}.{}M", n / 1_000_000, n % 1_000_000 / 100_000),
        n => format!("{}M", n / 1_000_000),
    }
}

fn total_width(spans: &[Span<'static>]) -> usize {
    spans.iter().map(Span::width).sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::forge::{ForgeStatus, ForgeTask, ForgeView};
    use crate::tui::gitstatus::GitStatus;
    use crate::tui::icons::IconSet;
    use kaji::agents::AgentEvent;
    use kaji::conversation::message::Message;
    use kaji::providers::base::{ProviderStats, ProviderUsage, Usage};
    use rmcp::model::{CallToolRequestParams, CallToolResult};
    use std::path::PathBuf;
    use std::time::{Duration, Instant};
    use test_case::test_case;

    #[test]
    fn positive_costs_never_round_to_zero_and_unknown_is_explicit() {
        assert_eq!(format_cost(None, false), "$?");
        assert_eq!(format_cost(Some(0.0), false), "$0.00");
        assert_eq!(format_cost(Some(0.31), false), "$0.31");
        assert_eq!(format_cost(Some(0.0012), false), "$0.0012");
        assert_eq!(format_cost(Some(0.000001), true), "≥$<0.0001");
        assert_eq!(format_cost(Some(12_345.0), false), "$1e4");
        assert_eq!(format_cost(Some(f64::NAN), false), "$?");
    }

    fn full_figures() -> LiveFigures {
        LiveFigures {
            context: "ctx 42%".to_string(),
            cost: "$0.31".to_string(),
            last: Some("last in 12k (cache 83%) out 640".to_string()),
            ttfb: Some("ttfb 0.8s".to_string()),
            tool: Some("shell 12s".to_string()),
            agents: Some("2 agents".to_string()),
            procs: Some("2 procs".to_string()),
        }
    }

    #[test_case(0, ""; "width_0")]
    #[test_case(20, "ctx 42% · $0.31"; "width_20")]
    #[test_case(40, "ctx 42% · $0.31 · shell 12s · 2 procs"; "width_40")]
    #[test_case(80, "ctx 42% · $0.31 · last in 12k (cache 83%) out 640 · shell 12s · 2 procs"; "width_80")]
    #[test_case(60, "ctx 42% · $0.31 · shell 12s · 2 procs"; "width_60")]
    #[test_case(76, "ctx 42% · $0.31 · last in 12k (cache 83%) out 640 · shell 12s · 2 procs"; "width_76")]
    #[test_case(120, "ctx 42% · $0.31 · last in 12k (cache 83%) out 640 · ttfb 0.8s · shell 12s · 2 agents · 2 procs"; "width_120")]
    fn figures_drop_from_the_least_needed_when_narrow(width: usize, expected: &str) {
        assert_eq!(full_figures().fit_text(width), expected);
    }

    #[test]
    fn a_context_wider_than_the_terminal_is_cut_not_wrapped() {
        let figures = full_figures();
        for width in 0..8 {
            let text = figures.fit_text(width);
            assert!(
                gitstatus::display_width(&text) <= width,
                "{width}: {text:?}"
            );
            assert!(!text.contains('\n'));
        }
        assert_eq!(figures.fit_text(5), "ctx …");
    }

    /// Every combination of the optional figures, at every reference width:
    /// never wider than the terminal, always in display order, and a figure is
    /// only missing if every figure dropped before it is missing too.
    #[test]
    fn every_shown_and_hidden_combination_fits_in_priority_order() {
        const DISPLAY: [Figure; 7] = [
            Figure::Context,
            Figure::Cost,
            Figure::Last,
            Figure::Ttfb,
            Figure::Tool,
            Figure::Agents,
            Figure::Procs,
        ];
        let full = full_figures();
        for mask in 0u8..32 {
            let figures = LiveFigures {
                last: full.last.clone().filter(|_| mask & 1 != 0),
                ttfb: full.ttfb.clone().filter(|_| mask & 2 != 0),
                tool: full.tool.clone().filter(|_| mask & 4 != 0),
                agents: full.agents.clone().filter(|_| mask & 8 != 0),
                procs: full.procs.clone().filter(|_| mask & 16 != 0),
                ..full.clone()
            };
            let present: Vec<Figure> = figures.shown().iter().map(|(f, _)| *f).collect();
            for width in [0, 20, 40, 60, 80, 120] {
                let fitted = figures.fit(width);
                let text = figures.fit_text(width);
                assert!(
                    gitstatus::display_width(&text) <= width,
                    "{mask:05b}@{width}: {text:?}"
                );
                let kept: Vec<Figure> = fitted.iter().map(|(f, _)| *f).collect();
                let order: Vec<usize> = kept
                    .iter()
                    .map(|f| DISPLAY.iter().position(|d| d == f).unwrap())
                    .collect();
                assert!(order.windows(2).all(|w| w[0] < w[1]), "{mask:05b}@{width}");
                if width > 0 {
                    assert!(kept.contains(&Figure::Context), "{mask:05b}@{width}");
                }
                for (index, dropped) in DROP_ORDER.iter().enumerate() {
                    if present.contains(dropped) && !kept.contains(dropped) {
                        assert!(
                            DROP_ORDER[..index]
                                .iter()
                                .all(|earlier| !kept.contains(earlier)),
                            "{mask:05b}@{width}: {dropped:?} dropped before {kept:?}"
                        );
                    }
                }
                if width >= 120 {
                    assert_eq!(kept, present, "{mask:05b}@{width}: all fit");
                }
            }
        }
    }

    fn usage_event(cost: Option<f64>) -> AgentEvent {
        let mut usage = ProviderUsage::new(
            "mock-model".to_string(),
            Usage::new(Some(12_400), Some(640), Some(13_040)).with_cache_tokens(Some(10_292), None),
        );
        usage.stats = Some(ProviderStats {
            time_to_first_token_ms: Some(800),
            ..ProviderStats::default()
        });
        usage.cost = cost;
        AgentEvent::Usage(usage)
    }

    fn tool_response(id: &str) -> AgentEvent {
        AgentEvent::Message(
            Message::user().with_tool_response(id, Ok(CallToolResult::success(vec![]))),
        )
    }

    /// The legacy loop yields a call's usage before its tool request and
    /// carries the cost; the state machine emits it after the messages,
    /// without cost. Both must light the same figures.
    #[test_case(true; "legacy")]
    #[test_case(false; "state_machine")]
    fn tool_and_usage_events_update_the_bar(legacy: bool) {
        let _theme = theme::test_guard();
        let mut app = app_at("/tmp/project");
        app.model = "mock-model".to_string();
        app.turn_active = true;
        let before = text(&render_telemetry(&app, 160));
        assert!(!before.contains("last "), "{before}");
        assert!(!before.contains("ttfb"), "{before}");

        let usage = usage_event(legacy.then_some(0.01));
        if legacy {
            app.apply_agent_event(&usage);
        }
        running_tool(&mut app, "shell");
        if !legacy {
            app.apply_agent_event(&usage);
        }
        let running = text(&render_telemetry(&app, 160));
        assert!(running.contains("shell 0s"), "{running}");
        assert!(
            running.contains("last in 12k (cache 83%) out 640"),
            "{running}"
        );
        assert!(running.contains("ttfb 0.8s"), "{running}");

        app.apply_agent_event(&tool_response("t1"));
        let done = text(&render_telemetry(&app, 160));
        assert!(!done.contains("shell"), "{done}");
        assert!(done.contains("last in 12k"), "{done}");
    }

    #[test]
    fn the_oldest_running_tool_is_named_with_the_count_of_the_others() {
        let _theme = theme::test_guard();
        let mut app = app_at("/tmp/project");
        app.apply_agent_event(&AgentEvent::Message(
            Message::assistant()
                .with_tool_request("a", Ok(CallToolRequestParams::new("shell")))
                .with_tool_request("b", Ok(CallToolRequestParams::new("read"))),
        ));
        app.apply_agent_event(&AgentEvent::Message(
            Message::assistant().with_tool_request("c", Ok(CallToolRequestParams::new("write"))),
        ));

        let figures = LiveFigures::from_app(&app);
        assert_eq!(figures.tool.as_deref(), Some("shell 0s +2"));

        app.apply_agent_event(&tool_response("a"));
        let figures = LiveFigures::from_app(&app);
        assert_eq!(figures.tool.as_deref(), Some("read 0s +1"));
    }

    /// A background start answers once the process is up; the process keeps
    /// running, but the call is over and the bar stops counting it.
    #[test]
    fn a_background_start_leaves_the_bar_when_its_call_returns() {
        let _theme = theme::test_guard();
        let mut app = app_at("/tmp/project");
        app.apply_agent_event(&AgentEvent::Message(
            Message::assistant().with_tool_request(
                "start",
                Ok(
                    CallToolRequestParams::new("shell").with_arguments(rmcp::object!({
                        "command": "npm run dev",
                        "background": true,
                        "wait_for": "ready",
                    })),
                ),
            ),
        ));
        assert_eq!(
            LiveFigures::from_app(&app).tool.as_deref(),
            Some("shell 0s")
        );

        app.apply_agent_event(&AgentEvent::Message(Message::user().with_tool_response(
            "start",
            Ok(CallToolResult::success(vec![
                rmcp::model::ContentBlock::text(
                    "[p1 running · pid 4242 · 0.4s · matched \"ready\"] lines 0-0 · next 1\nready",
                ),
            ])),
        )));
        assert_eq!(LiveFigures::from_app(&app).tool, None);

        app.apply_agent_event(&AgentEvent::Message(
            Message::assistant().with_tool_request(
                "read",
                Ok(CallToolRequestParams::new("process")
                    .with_arguments(rmcp::object!({ "action": "read", "id": "p1" }))),
            ),
        ));
        assert_eq!(
            LiveFigures::from_app(&app).tool.as_deref(),
            Some("process 0s")
        );
        app.apply_agent_event(&tool_response("read"));
        assert_eq!(LiveFigures::from_app(&app).tool, None);
    }

    #[test]
    fn running_agents_are_counted_and_hidden_at_zero() {
        let _theme = theme::test_guard();
        let mut app = app_at("/tmp/project");
        assert_eq!(LiveFigures::from_app(&app).agents, None);
        running_blade(&mut app, "t1");
        assert_eq!(
            LiveFigures::from_app(&app).agents.as_deref(),
            Some("1 agent")
        );
        running_blade(&mut app, "t2");
        assert_eq!(
            LiveFigures::from_app(&app).agents.as_deref(),
            Some("2 agents")
        );
    }

    #[test]
    fn running_processes_are_counted_and_hidden_at_zero() {
        use kaji::agents::platform_extensions::developer::process::{
            Exit, ProcessSnapshot, ProcessStatus,
        };
        let _theme = theme::test_guard();
        let mut app = app_at("/tmp/project");
        let process = |id: &str, status| ProcessSnapshot {
            id: id.to_string(),
            command: "npm run dev".to_string(),
            pid: 1,
            status,
            age: Duration::from_secs(1),
            last_line: None,
            exit_reported: false,
        };
        assert_eq!(LiveFigures::from_app(&app).procs, None);
        app.procs.apply_snapshot(vec![
            process("p1", ProcessStatus::Running),
            process("p2", ProcessStatus::Stopping),
            process(
                "p3",
                ProcessStatus::Exited {
                    exit: Exit::Code(0),
                    stopped_by: None,
                },
            ),
        ]);
        assert_eq!(
            LiveFigures::from_app(&app).procs.as_deref(),
            Some("2 procs")
        );
        running_tool(&mut app, "shell");
        let figures = LiveFigures::from_app(&app);
        assert_eq!(figures.tool.as_deref(), Some("shell 0s"));
        assert_eq!(figures.procs.as_deref(), Some("2 procs"));

        app.model = "deepseek-v4.1-flash".to_string();
        app.apply_agent_event(&usage_event(None));
        app.context_used = Some(4096);
        app.context_limit = Some(128000);
        app.context_refreshing = false;
        app.cost_total = Some(0.0012);
        assert_eq!(
            text(&render_telemetry(&app, 80)),
            "deepseek-v4.1-flash · ctx 3% · $0.0012 · shell 0s · 2 procs"
        );
        app.apply_agent_event(&tool_response("t1"));
        assert_eq!(
            text(&render_telemetry(&app, 80)),
            "deepseek-v4.1-fl… · ctx 3% · $0.0012 · last in 12k (cache 83%) out 640 · 2 procs"
        );
        assert_eq!(
            text(&render_telemetry(&app, 60)),
            "deepseek-v4.1-flash · ctx 3% · $0.0012 · 2 procs"
        );

        app.procs.apply_snapshot(Vec::new());
        assert_eq!(LiveFigures::from_app(&app).procs, None);
    }

    #[test]
    fn session_telemetry_keeps_model_context_usage_and_cost_at_all_widths() {
        let _theme = theme::test_guard();
        let mut app = App::new(None);
        app.model = "deepseek-v4.1-flash".to_string();
        app.context_used = Some(4096);
        app.context_limit = Some(128000);
        app.context_refreshing = false;
        app.usage_ready = true;
        app.tokens_total_in = 12000;
        app.tokens_total_out = 2400;
        app.cost_total = Some(0.0012);
        app.apply_agent_event(&usage_event(None));
        for width in [40, 80, 120, 200] {
            let line = render_telemetry(&app, width);
            let rendered = text(&line);
            assert!(line.width() <= usize::from(width), "{width}: {rendered}");
            assert!(rendered.contains("deep"), "{width}: {rendered}");
            assert!(rendered.contains("ctx 3%"), "{width}: {rendered}");
            assert!(rendered.contains("$0.0012"), "{width}: {rendered}");
            assert_eq!(
                rendered.contains("last in"),
                width >= 80,
                "{width}: {rendered}"
            );
        }
        assert_eq!(
            text(&render_telemetry(&app, 120)),
            "deepseek-v4.1-flash · ctx 3% · $0.0012 · last in 12k (cache 83%) out 640 · ttfb 0.8s"
        );
    }

    #[test]
    fn unknown_capacity_is_not_replaced_by_a_harness_default() {
        let _theme = theme::test_guard();
        let mut app = App::new(None);
        app.model = "local".to_string();
        app.context_used = Some(1000);
        app.context_refreshing = false;
        let telemetry = text(&render_telemetry(&app, 120));
        assert!(telemetry.contains("ctx ≈1.0k "), "{telemetry}");
        app.context_used = None;
        let telemetry = text(&render_telemetry(&app, 120));
        assert!(telemetry.contains("ctx n/a"), "{telemetry}");
    }

    fn app_at(dir: &str) -> App {
        let mut app = App::new(None);
        app.set_working_dir(PathBuf::from(dir));
        app
    }

    const LONG_DIR: &str =
        "/Users/someone/workspace/kaji/.claude/worktrees/agent-a14f887d1487790a3/crates/kaji-cli";

    /// A deep working directory is cut on its left at 80 columns and reduced
    /// to its leaf below, and the line never grows past the terminal.
    #[test_case(80, "…"; "eighty_columns_keep_the_tail")]
    #[test_case(60, " kaji-cli"; "sixty_columns_keep_the_leaf")]
    fn a_long_working_directory_is_cut_to_the_width(width: u16, marker: &str) {
        let _theme = theme::test_guard();
        let app = app_at(LONG_DIR);

        let rendered = text(&render_project(&app, width));

        assert_eq!(
            gitstatus::display_width(&rendered),
            usize::from(width),
            "{rendered:?}"
        );
        assert!(rendered.contains(marker), "{rendered:?}");
        assert!(rendered.trim_end().ends_with("kaji-cli"), "{rendered:?}");
    }

    #[test]
    fn a_leaf_wider_than_the_bar_is_cut_not_wrapped() {
        let _theme = theme::test_guard();
        let app = app_at(&format!("/tmp/{}", "x".repeat(120)));

        for width in [60, 80] {
            let rendered = text(&render_project(&app, width));
            assert_eq!(
                gitstatus::display_width(&rendered),
                usize::from(width),
                "{width}: {rendered:?}"
            );
            assert!(rendered.contains('…'), "{width}: {rendered:?}");
        }
    }

    /// Vingt-quatre kanji valent quarante-huit cellules : une coupe en
    /// `chars()` les laissait tous passer et le feu poussait le lieu hors de
    /// la barre.
    #[test]
    fn the_fire_cuts_a_tool_name_on_cells_not_chars() {
        let name = "工".repeat(24);

        let cut = truncate_tool_name(&name);

        assert!(
            gitstatus::display_width(&cut) <= FIRE_PHASE_MAX_WIDTH,
            "{cut:?} fait {} cellules",
            gitstatus::display_width(&cut)
        );
        assert!(cut.ends_with('…'), "la coupe se dit : {cut:?}");
    }

    fn running_tool(app: &mut App, name: &str) {
        app.apply_agent_event(&AgentEvent::Message(
            Message::assistant()
                .with_tool_request("t1", Ok(CallToolRequestParams::new(name.to_string()))),
        ));
    }

    fn running_blade(app: &mut App, id: &str) {
        app.forge.tasks.insert(
            id.to_string(),
            ForgeTask {
                id: id.to_string(),
                description: id.to_string(),
                status: ForgeStatus::Running,
                current_tool: None,
                elapsed_secs: 0,
                turns: 0,
                result: None,
                error: None,
                seq: 0,
            },
        );
    }

    fn text(line: &Line<'static>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    #[test_case(KajiMode::Auto, "自"; "auto")]
    #[test_case(KajiMode::Approve, "承"; "approve")]
    #[test_case(KajiMode::SmartApprove, "智"; "smart")]
    #[test_case(KajiMode::Chat, "話"; "chat")]
    fn the_seal_keeps_the_mode_word_visible_at_rest(mode: KajiMode, kanji: &str) {
        let _theme = theme::test_guard();
        let mut app = app_at("/tmp/project");
        app.kaji_mode = mode;

        let line = render_project(&app, 100);
        let rendered = text(&line);

        assert!(rendered.starts_with(&format!(" {kanji} ")), "{rendered:?}");
        assert!(
            rendered.contains(app::kaji_mode_badge(mode)),
            "{rendered:?}"
        );
        assert!(!rendered
            .chars()
            .any(|c| ('\u{e000}'..='\u{f8ff}').contains(&c)));
    }

    /// La couleur est la seconde traduction du kanji, et elle dit qui décide :
    /// l'humain, kaji, ou personne.
    #[test_case(KajiMode::Approve; "approve_est_indigo")]
    #[test_case(KajiMode::SmartApprove; "smart_est_or")]
    #[test_case(KajiMode::Auto; "auto_est_vermillon")]
    #[test_case(KajiMode::Chat; "chat_est_inerte")]
    fn the_seal_and_its_icon_take_the_modes_colour(mode: KajiMode) {
        let _theme = theme::test_guard();
        let mut app = app_at("/tmp/project");
        app.kaji_mode = mode;
        app.icons = IconSet::Nerd;
        let expected = match mode {
            KajiMode::Approve => theme::user_color(),
            KajiMode::SmartApprove => theme::gold_color(),
            KajiMode::Auto => theme::accent_color(),
            KajiMode::Chat => theme::muted_color(),
        };

        let line = render_project(&app, 100);

        assert_eq!(line.spans[0].style, theme::seal(expected), "{mode:?}");
        assert_eq!(
            line.spans[1].style,
            Style::default().fg(expected),
            "l'icône porte la couleur du sceau sans l'inverser : {mode:?}"
        );
    }

    #[test_case(KajiMode::Approve; "approve")]
    #[test_case(KajiMode::SmartApprove; "smart")]
    #[test_case(KajiMode::Auto; "auto")]
    #[test_case(KajiMode::Chat; "chat")]
    fn the_icon_follows_the_seal_and_the_text_fallback_drops_it(mode: KajiMode) {
        let _theme = theme::test_guard();
        let mut app = app_at("/tmp/project");
        app.kaji_mode = mode;
        app.icons = IconSet::Nerd;
        let icon = icons::mode_icon(IconSet::Nerd, mode).expect("une icône par mode");

        let with_icon = text(&render_project(&app, 100));
        app.icons = IconSet::Text;
        let without = text(&render_project(&app, 100));

        assert!(
            with_icon.contains(icon),
            "{mode:?} : icône absente de {with_icon:?}"
        );
        assert!(!without.contains(icon), "{mode:?} : {without:?}");
        assert!(
            without.starts_with(&format!(
                " {}  {}  {} ",
                app::kaji_mode_seal(mode),
                app::kaji_mode_badge(mode),
                theme::DIR_GLYPH
            )),
            "the text mode keeps its label: {without:?}"
        );
    }

    #[test]
    fn a_mode_change_emphasizes_the_word_without_hiding_it_at_rest() {
        let _theme = theme::test_guard();
        let mut app = app_at("/tmp/project");
        app.kaji_mode = KajiMode::SmartApprove;

        let resting = render_project(&app, 100);
        let word = resting
            .spans
            .iter()
            .find(|span| span.content.trim() == "smart")
            .expect("mode word");
        assert!(!word.style.add_modifier.contains(Modifier::BOLD));

        app.unfold_seal();
        let changed = render_project(&app, 100);
        let rendered = text(&changed);
        let word = changed
            .spans
            .iter()
            .find(|span| span.content.trim() == "smart")
            .expect("mode word");
        assert!(word.style.add_modifier.contains(Modifier::BOLD));

        assert!(rendered.starts_with(" 智 "), "{rendered:?}");
        assert!(rendered.contains("smart"), "{rendered:?}");
        assert!(
            rendered.contains(&format!("smart  {}", theme::DIR_GLYPH)),
            "the mode stays before the project: {rendered:?}"
        );
    }

    /// Le composer garde le chrono (`刻 12s`) : la barre dit ce qui brûle, pas
    /// depuis combien de temps.
    #[test]
    fn the_fire_names_the_running_tool_and_leaves_the_chrono_to_the_composer() {
        let _theme = theme::test_guard();
        let mut app = app_at("/tmp/project");
        app.turn_active = true;
        app.turn_started = Some(Instant::now() - Duration::from_secs(12));

        let thinking = text(&render_project(&app, 130));
        assert!(
            thinking.contains(&format!("{} ", theme::FIRE_GLYPH)),
            "{thinking:?}"
        );
        assert!(thinking.contains(theme::THINKING_GLYPH), "{thinking:?}");
        assert!(!thinking.contains("12s"), "{thinking:?}");

        running_tool(&mut app, "shell");
        let running = text(&render_project(&app, 130));

        assert!(running.contains("shell"), "{running:?}");
        assert!(!running.contains(theme::THINKING_GLYPH), "{running:?}");
        assert!(!running.contains("12s"), "{running:?}");
    }

    /// Un nom d'outil MCP à rallonge ne doit pas manger le lieu : le feu le
    /// coupe avant que `la mise en page ait à arbitrer.
    #[test]
    fn a_long_tool_name_is_cut_by_the_fire_itself() {
        let _theme = theme::test_guard();
        let mut app = app_at("/tmp/project");
        app.turn_active = true;
        running_tool(&mut app, "developer__shell_with_a_very_long_qualified_name");

        let rendered = text(&render_project(&app, 130));

        assert!(
            rendered.contains("developer__shell_with_a…"),
            "{rendered:?}"
        );
    }

    /// Le compte des lames n'a de valeur que quand le volet 炉 est replié :
    /// ouvert, il les nomme une par une et la barre se tairait pour rien.
    #[test]
    fn the_bar_counts_the_running_blades_only_while_the_forge_panel_is_folded() {
        let _theme = theme::test_guard();
        let mut app = app_at("/tmp/project");

        assert!(
            !text(&render_project(&app, 130)).contains(theme::SUBAGENT_GLYPH),
            "aucune lame déléguée"
        );

        running_blade(&mut app, "t1");
        running_blade(&mut app, "t2");
        assert!(app.forge.visible(), "deux lames vives ouvrent le volet");
        assert!(
            !text(&render_project(&app, 130)).contains(theme::SUBAGENT_GLYPH),
            "le volet dit déjà tout"
        );

        app.forge.view = ForgeView::ForcedClosed;
        let rendered = text(&render_project(&app, 130));
        assert!(
            rendered.contains(&format!("{} 2", theme::SUBAGENT_GLYPH)),
            "{rendered:?}"
        );

        app.forge.tasks.clear();
        assert!(
            !text(&render_project(&app, 130)).contains(theme::SUBAGENT_GLYPH),
            "plus rien ne tourne"
        );
    }

    #[test_case(0, "0"; "zero")]
    #[test_case(987, "987"; "hundreds_stay_exact")]
    #[test_case(1_249, "1.2k"; "thousands_keep_one_truncated_decimal")]
    #[test_case(1_250, "1.2k"; "thousands_never_round_up")]
    #[test_case(9_999, "9.9k"; "thousands_top")]
    #[test_case(12_345, "12k"; "ten_thousands_drop_the_decimal")]
    #[test_case(123_456, "123k"; "hundred_thousands")]
    #[test_case(1_234_567, "1.2M"; "millions_keep_one_truncated_decimal")]
    #[test_case(12_345_678, "12M"; "ten_millions_drop_the_decimal")]
    fn compact_count_keeps_every_magnitude_within_four_cells(n: i64, expected: &str) {
        assert_eq!(compact_count(n), expected);
    }

    #[test]
    fn the_last_call_shows_one_call_not_the_turn_or_the_session() {
        let _theme = theme::test_guard();
        let mut app = app_at("/tmp/project");
        app.turn_active = true;
        app.usage_ready = true;
        app.tokens_total_in = 99000;
        app.apply_agent_event(&usage_event(None));
        app.apply_agent_event(&usage_event(None));
        let line = text(&render_telemetry(&app, 120));
        assert!(line.contains("last in 12k (cache 83%) out 640"), "{line}");
        assert!(!line.contains("99k"), "{line}");
        assert!(!line.contains("24k"), "{line}");
    }

    #[test]
    fn project_and_telemetry_are_bounded_with_extreme_values() {
        let _theme = theme::test_guard();
        let mut app = app_at("/tmp/非常に長いプロジェクト名");
        app.model = "actual-model-非常に長いモデル".repeat(4);
        app.git_status = Some(GitStatus {
            branch: "long-branch".repeat(20),
            modified: usize::MAX,
            insertions: usize::MAX,
            ..GitStatus::default()
        });
        app.turn_active = true;
        app.usage_ready = true;
        app.tokens_total_in = i64::MAX;
        app.tokens_total_out = i64::MAX;
        app.context_used = Some(usize::MAX);
        app.cost_total = Some(0.000001);
        app.cost_partial = true;
        for limit in [None, Some(1), Some(usize::MAX)] {
            app.context_limit = limit;
            for width in [40, 80, 120, 200] {
                let line = render_telemetry(&app, width);
                assert!(
                    line.width() <= usize::from(width),
                    "{width}: {}",
                    text(&line)
                );
                assert!(
                    text(&line).starts_with("actual-"),
                    "{width}: {}",
                    text(&line)
                );
                assert!(text(&line).contains('$'), "{width}: {}", text(&line));
                assert!(render_project(&app, width).width() <= usize::from(width));
            }
        }
    }

    #[test]
    fn the_status_bar_measures_the_context_against_the_limit_context_reports() {
        let report = kaji::agents::ContextBreakdown {
            system: 1134,
            hints: 0,
            skills: 0,
            mcp: 0,
            tools: 3005,
            memory: 0,
            messages: 432,
            used: 4653,
            limit: 128_000,
            last_reported: None,
            compaction_threshold_pct: 60,
        };
        assert_eq!(status_context(&report), (4653, Some(128_000)));
    }
}
