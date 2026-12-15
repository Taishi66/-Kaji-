//! Mission control for a given width and height: the shared frame (title on
//! top, keys in the bottom border), and inside it lines built from the scene,
//! one per row, none wider than the frame.

use super::{duration, money, scene, selection, Detail, Enter, Item, Need, Row, Scene};
use crate::tui::app::App;
use crate::tui::chrome::{self, Hint};
use crate::tui::{gitstatus, statusbar, theme};
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph};
use ratatui::Frame;
use std::time::Instant;

/// From this width the details move to a column on the right.
const WIDE: usize = 100;
/// Under this width the kind label shortens and the cost column goes; the
/// session cost stays in the summary.
const COMPACT: usize = 70;
const LABEL_CELLS: usize = 11;
const SHORT_LABEL_CELLS: usize = 6;
const STATE_CELLS: usize = 11;
const TIME_CELLS: usize = 6;
const COST_CELLS: usize = 6;
const MIN_TEXT_CELLS: usize = 6;
const DETAIL_LABEL_CELLS: usize = 10;
/// Fewest detail rows worth a section of their own under the list.
const MIN_DETAIL_ROWS: usize = 3;
/// Under this the frame, the summary and one row do not fit: the view says
/// so rather than hiding while it keeps the keyboard.
pub const MIN_WIDTH: u16 = 30;
pub const MIN_HEIGHT: u16 = 5;

pub fn draw(frame: &mut Frame, app: &App, area: Rect) {
    frame.render_widget(Clear, area);
    let scene = scene(app, Instant::now());
    let selected = selection(app, &scene);
    render(frame, &scene, selected, area);
}

pub fn render(frame: &mut Frame, scene: &Scene, selected: usize, area: Rect) {
    if area.width < MIN_WIDTH || area.height < MIN_HEIGHT {
        chrome::draw_too_small(frame, "mission control");
        return;
    }
    let inner = chrome::draw_frame(frame, block(scene, selected, area.width), area);
    frame.render_widget(
        Paragraph::new(screen_lines(scene, selected, inner.width, inner.height)),
        inner,
    );
}

/// The shared frame: the title on top, the keys the selected row answers in
/// the bottom border, or the pending question in their place.
pub fn block(scene: &Scene, selected: usize, width: u16) -> Block<'static> {
    let room = usize::from(width.saturating_sub(4));
    let title = title_text(scene, room);
    let block = match &scene.confirm {
        Some(question) => chrome::titled_block(
            &title,
            Line::from(Span::styled(
                format!(" {} ", fit(question, room)),
                theme::accent(),
            )),
            width,
        ),
        None => chrome::frame_block(&title, &footer_hints(scene, selected), width),
    };
    if scene.ascii {
        block.border_set(chrome::ASCII_BORDER)
    } else {
        block
    }
}

/// The inside of the frame: exactly `height` lines, none wider than `width`.
pub fn screen_lines(scene: &Scene, selected: usize, width: u16, height: u16) -> Vec<Line<'static>> {
    let width = usize::from(width);
    let height = usize::from(height);
    if height == 0 {
        return Vec::new();
    }
    let mut lines = vec![Line::from(Span::styled(
        fit(
            &format!(" {}", summary_text(scene, width.saturating_sub(1))),
            width,
        ),
        theme::text(),
    ))];
    if height == 1 {
        return lines;
    }
    let notice = scene.notice.as_ref().filter(|_| height > 2).map(|notice| {
        Line::from(Span::styled(
            fit(&format!(" {notice}"), width),
            theme::accent(),
        ))
    });
    let body_rows = height - 1 - usize::from(notice.is_some());
    if width >= WIDE {
        lines.extend(wide_body(scene, selected, width, body_rows));
    } else {
        lines.extend(narrow_body(scene, selected, width, body_rows));
    }
    lines.extend(notice);
    lines
}

fn fit(text: &str, width: usize) -> String {
    gitstatus::truncate_cells(text, width)
}

fn pad(text: &str, width: usize) -> String {
    let text = fit(text, width);
    let fill = width.saturating_sub(gitstatus::display_width(&text));
    format!("{text}{}", " ".repeat(fill))
}

fn right(text: &str, width: usize) -> String {
    let text = fit(text, width);
    let fill = width.saturating_sub(gitstatus::display_width(&text));
    format!("{}{text}", " ".repeat(fill))
}

fn rule_char(scene: &Scene) -> &'static str {
    if scene.ascii {
        "-"
    } else {
        "─"
    }
}

fn marker(scene: &Scene, selected: bool) -> &'static str {
    chrome::glyph_marker(selected, scene.ascii)
}

fn column_rule(scene: &Scene) -> &'static str {
    if scene.ascii {
        "|"
    } else {
        "│"
    }
}

fn title_text(scene: &Scene, width: usize) -> String {
    let accent = if scene.ascii {
        String::new()
    } else {
        format!("{} ", theme::FORGE_GLYPH)
    };
    let session = (!scene.session.is_empty()).then(|| format!(" · session {}", scene.session));
    let workflow = scene
        .workflow
        .as_ref()
        .map(|workflow| format!(" · workflow {workflow}"));
    let candidates = [
        format!(
            "{accent}Mission control{}{}",
            session.clone().unwrap_or_default(),
            workflow.clone().unwrap_or_default()
        ),
        format!(
            "{accent}Mission control{}",
            workflow.clone().unwrap_or_default()
        ),
        format!("{accent}Mission control"),
    ];
    candidates
        .iter()
        .find(|candidate| gitstatus::display_width(candidate) <= width)
        .cloned()
        .unwrap_or_else(|| "Mission control".to_string())
}

/// Context, session cost with the agents' share, elapsed time and mode, in
/// the longest wording that fits.
pub fn summary_text(scene: &Scene, width: usize) -> String {
    let summary = &scene.summary;
    let count = |value: usize| statusbar::compact_count(i64::try_from(value).unwrap_or(i64::MAX));
    let share = summary
        .context_used
        .zip(summary.context_limit)
        .map(|(used, limit)| (((used as f64 / limit as f64) * 100.0).round() as u64).min(999));
    let (context_wide, context, context_short) =
        match (summary.context_used, summary.context_limit, share) {
            (Some(used), Some(limit), Some(share)) => (
                format!(
                    "Context {share}% ({} of {} tokens)",
                    count(used),
                    count(limit)
                ),
                format!("Context {share}% ({} of {})", count(used), count(limit)),
                format!("Ctx {share}% ({}/{})", count(used), count(limit)),
            ),
            (Some(used), _, _) => (
                format!("Context {} tokens", count(used)),
                format!("Context {} tokens", count(used)),
                format!("Ctx {}", count(used)),
            ),
            _ => (
                "Context ?".to_string(),
                "Context ?".to_string(),
                "Ctx ?".to_string(),
            ),
        };
    let agents = summary
        .agents_cost
        .map(|cost| format!(" (agents {})", money(cost)))
        .unwrap_or_default();
    let elapsed = duration(summary.elapsed);
    let tiny_context = share
        .map(|share| format!("{share}%"))
        .unwrap_or_else(|| "?".to_string());
    let candidates = [
        format!(
            "{context_wide} · Cost {} this session{agents} · Session {elapsed} · Mode {}",
            summary.cost, summary.mode
        ),
        format!(
            "{context} · Cost {}{agents} · {elapsed} · {}",
            summary.cost, summary.mode
        ),
        format!(
            "{context_short} · {} · {elapsed} · {}",
            summary.cost, summary.mode
        ),
        format!("{tiny_context} · {} · {elapsed}", summary.cost),
    ];
    let first = usize::from(width + 1 < WIDE);
    candidates
        .iter()
        .skip(first)
        .find(|candidate| gitstatus::display_width(candidate) <= width)
        .cloned()
        .unwrap_or_else(|| fit(&candidates[3], width))
}

/// The keys the selected row answers, in the shared hint pattern. Enter is
/// left out on an approval or a SPEC gate: their dialog is in front and
/// takes every key, Enter included.
pub fn footer_hints(scene: &Scene, selected: usize) -> Vec<Hint<'static>> {
    let item = scene.item(selected);
    let mut hints: Vec<Hint<'static>> = vec![("↑↓", "select")];
    if let Some(enter) = item
        .and_then(|item| item.enter)
        .filter(|enter| **enter != Enter::Dialog)
    {
        hints.push(("Enter", enter.verb()));
    }
    if item.and_then(|item| item.stop).is_some() {
        hints.push(("x", "stop"));
    }
    if item.and_then(|item| item.pause).is_some() {
        hints.push(("p", "pause"));
    }
    hints.push(("Esc", "close"));
    hints
}

/// The bottom border's text in `width` cells: the keys, or the question
/// waiting for its answer.
pub fn footer_text(scene: &Scene, selected: usize, width: usize) -> String {
    match &scene.confirm {
        Some(question) => fit(question, width),
        None => chrome::key_hints(&footer_hints(scene, selected), width),
    }
}

fn rule(scene: &Scene, title: &str, width: usize, labels: &[(usize, &str)]) -> Line<'static> {
    let line = rule_text(scene, title, width, labels);
    Line::from(Span::styled(line, theme::dim()))
}

/// ` TITLE ──── label ── label`, labels starting at the given columns when
/// there is room for them.
fn rule_text(scene: &Scene, title: &str, width: usize, labels: &[(usize, &str)]) -> String {
    let rule = rule_char(scene);
    let mut out = fit(&format!(" {title} "), width);
    let mut cursor = gitstatus::display_width(&out);
    for (column, label) in labels {
        let start = column.saturating_sub(1);
        let end = column + label.len();
        if start <= cursor || end > width {
            continue;
        }
        out.push_str(&rule.repeat(start - cursor));
        out.push(' ');
        out.push_str(label);
        cursor = end;
        if cursor < width {
            out.push(' ');
            cursor += 1;
        }
    }
    out.push_str(&rule.repeat(width.saturating_sub(cursor)));
    out
}

fn selected_style(style: Style, selected: bool) -> Style {
    if selected {
        chrome::selected(style)
    } else {
        style
    }
}

struct Columns {
    label: usize,
    text: usize,
    cost: bool,
}

impl Columns {
    fn at(width: usize) -> Option<Self> {
        let compact = width < COMPACT;
        let label = if compact {
            SHORT_LABEL_CELLS
        } else {
            LABEL_CELLS
        };
        let cost = !compact;
        let fixed = 2
            + label
            + 1
            + 1
            + STATE_CELLS
            + 1
            + TIME_CELLS
            + if cost { 1 + COST_CELLS } else { 0 };
        (width >= fixed + MIN_TEXT_CELLS).then(|| Self {
            label,
            text: width - fixed,
            cost,
        })
    }

    fn state_start(&self) -> usize {
        2 + self.label + 1 + self.text + 1
    }

    fn time_end(&self) -> usize {
        self.state_start() + STATE_CELLS + 1 + TIME_CELLS
    }
}

fn activity_header(scene: &Scene, width: usize) -> Line<'static> {
    let title = format!("ACTIVITY ({})", scene.activity.len());
    let labels = match Columns::at(width) {
        Some(columns) => {
            let mut labels = vec![
                (columns.state_start(), "state"),
                (columns.time_end() - "time".len(), "time"),
            ];
            if columns.cost {
                labels.push((columns.time_end() + 1 + COST_CELLS - "cost".len(), "cost"));
            }
            labels
        }
        None => Vec::new(),
    };
    rule(scene, &title, width, &labels)
}

pub fn activity_line(scene: &Scene, row: &Row, selected: bool, width: usize) -> Line<'static> {
    let badge = row.state.badge(scene.ascii);
    let Some(columns) = Columns::at(width) else {
        let text = pad(
            &format!("{}{badge} {}", marker(scene, selected), row.text),
            width,
        );
        return Line::from(Span::styled(text, selected_style(theme::text(), selected)));
    };
    let (label, text) = if columns.label == LABEL_CELLS {
        (row.label.clone(), row.text.clone())
    } else {
        let (label, text) = row.short();
        (label.to_string(), text)
    };
    let time = row.elapsed.map(duration).unwrap_or_else(|| "-".to_string());
    let mut spans = vec![
        Span::styled(
            format!(
                "{}{} {} ",
                marker(scene, selected),
                pad(&label, columns.label),
                pad(&text, columns.text)
            ),
            selected_style(theme::text(), selected),
        ),
        Span::styled(
            pad(&badge, STATE_CELLS),
            selected_style(row.state.style(), selected),
        ),
        Span::styled(
            format!(" {}", right(&time, TIME_CELLS)),
            selected_style(theme::text(), selected),
        ),
    ];
    if columns.cost {
        let cost = row.cost.map(money).unwrap_or_else(|| "-".to_string());
        spans.push(Span::styled(
            format!(" {}", right(&cost, COST_CELLS)),
            selected_style(theme::text(), selected),
        ));
    }
    Line::from(spans)
}

/// What the right of a need says: the Enter verb, or where the answer goes
/// when a dialog is in front.
fn need_hint(enter: &Enter) -> String {
    match enter {
        Enter::Dialog => "answer in dialog".to_string(),
        enter => format!("Enter {}", enter.verb()),
    }
}

fn verb_cells(needs: &[Need]) -> usize {
    needs
        .iter()
        .filter_map(|need| need.enter.as_ref())
        .map(|enter| gitstatus::display_width(&need_hint(enter)))
        .max()
        .unwrap_or(0)
}

pub fn need_line(
    scene: &Scene,
    need: &Need,
    selected: bool,
    verb_width: usize,
    width: usize,
) -> Line<'static> {
    let mark = marker(scene, selected);
    let glyph = format!("{} ", need.state.glyph(scene.ascii));
    let lead = gitstatus::display_width(mark) + gitstatus::display_width(&glyph);
    if width <= lead {
        return Line::from(Span::styled(
            pad(&format!("{mark}{glyph}"), width),
            selected_style(need.state.style(), selected),
        ));
    }
    let with_verb = verb_width > 0 && width >= lead + 10 + 2 + verb_width;
    let text_cells = if with_verb {
        width - lead - 2 - verb_width
    } else {
        width - lead
    };
    let mut spans = vec![
        Span::styled(mark, selected_style(theme::text(), selected)),
        Span::styled(glyph, selected_style(need.state.style(), selected)),
        Span::styled(
            pad(&need.text, text_cells),
            selected_style(theme::text(), selected),
        ),
    ];
    if with_verb {
        let verb = need.enter.as_ref().map(need_hint).unwrap_or_default();
        spans.push(Span::styled(
            format!("  {}", right(&verb, verb_width)),
            selected_style(theme::dim(), selected),
        ));
    }
    Line::from(spans)
}

fn detail_lines(
    scene: &Scene,
    item: Option<Item<'_>>,
    width: usize,
    rows: usize,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    if rows == 0 {
        return lines;
    }
    let title = item
        .map(|item| format!("DETAILS · {}", item.title))
        .unwrap_or_else(|| "DETAILS".to_string());
    lines.push(rule(scene, &title, width, &[]));
    let budget = width.saturating_sub(2 + DETAIL_LABEL_CELLS);
    for Detail { label, value } in item.map(|item| item.details).unwrap_or_default() {
        for (rank, chunk) in wrap(value, budget).into_iter().enumerate() {
            if lines.len() == rows {
                return lines;
            }
            let label = if rank == 0 { *label } else { "" };
            lines.push(Line::from(vec![
                Span::styled(
                    fit(&format!("  {label:<DETAIL_LABEL_CELLS$}"), width),
                    theme::dim(),
                ),
                Span::styled(chunk, theme::text()),
            ]));
        }
    }
    lines
}

/// Greedy word wrap in cells; a word wider than the line is cut.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut line = String::new();
    for word in text.split(' ') {
        let candidate = if line.is_empty() {
            word.to_string()
        } else {
            format!("{line} {word}")
        };
        if gitstatus::display_width(&candidate) <= width {
            line = candidate;
            continue;
        }
        if !line.is_empty() {
            lines.push(line);
        }
        line = fit(word, width);
    }
    lines.push(line);
    lines
}

/// The first of `visible` rows out of `total`, keeping `selected` in view.
fn window(selected: Option<usize>, visible: usize, total: usize) -> usize {
    match selected {
        Some(selected) if total > visible && visible > 0 => {
            selected.saturating_sub(visible - 1).min(total - visible)
        }
        _ => 0,
    }
}

/// Needs you, then activity, in at most `rows` lines.
fn list_lines(scene: &Scene, selected: usize, width: usize, rows: usize) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let mut room = rows;
    let needs = scene.needs.len();
    if needs > 0 && room >= 2 {
        let reserve = if room >= 4 { 2 } else { 0 };
        let shown = needs.min(room - 1 - reserve);
        let first = window((selected < needs).then_some(selected), shown, needs);
        let verb_width = verb_cells(&scene.needs);
        lines.push(rule(scene, &format!("NEEDS YOU ({needs})"), width, &[]));
        for (index, need) in scene.needs.iter().enumerate().skip(first).take(shown) {
            lines.push(need_line(scene, need, index == selected, verb_width, width));
        }
        room -= 1 + shown;
    }
    if room >= 2 {
        let total = scene.activity.len();
        let shown = total.min(room - 1);
        let selected_row = selected.checked_sub(needs);
        let first = window(selected_row, shown, total);
        lines.push(activity_header(scene, width));
        for (index, row) in scene.activity.iter().enumerate().skip(first).take(shown) {
            lines.push(activity_line(
                scene,
                row,
                Some(index) == selected_row,
                width,
            ));
        }
        room -= 1 + shown;
        if total == 1 && needs == 0 && room > 0 {
            lines.push(Line::from(Span::styled(
                fit(
                    "  Subagents, workflow stages (/workflow) and background processes appear here.",
                    width,
                ),
                theme::dim(),
            )));
        }
    }
    lines
}

fn blank_to(lines: &mut Vec<Line<'static>>, rows: usize) {
    lines.truncate(rows);
    while lines.len() < rows {
        lines.push(Line::from(String::new()));
    }
}

fn narrow_body(scene: &Scene, selected: usize, width: usize, rows: usize) -> Vec<Line<'static>> {
    let mut lines = list_lines(scene, selected, width, rows);
    let left = rows.saturating_sub(lines.len());
    if left >= MIN_DETAIL_ROWS {
        lines.extend(detail_lines(scene, scene.item(selected), width, left));
    }
    blank_to(&mut lines, rows);
    lines
}

fn wide_body(scene: &Scene, selected: usize, width: usize, rows: usize) -> Vec<Line<'static>> {
    let right_width = width / 3;
    let left_width = width - right_width - 1;
    let mut left = list_lines(scene, selected, left_width, rows);
    blank_to(&mut left, rows);
    let mut details = detail_lines(scene, scene.item(selected), right_width, rows);
    blank_to(&mut details, rows);
    left.into_iter()
        .zip(details)
        .map(|(left, details)| {
            let used = left.width();
            let mut spans = left.spans;
            if used < left_width {
                spans.push(Span::raw(" ".repeat(left_width - used)));
            }
            spans.push(Span::styled(column_rule(scene), theme::dim()));
            spans.extend(details.spans);
            Line::from(spans)
        })
        .collect()
}
