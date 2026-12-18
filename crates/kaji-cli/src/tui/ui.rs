use crate::session::waiting::waiting_text;
use crate::tui::app::{self, App, ChatLine, Focus, Modal, RoledLine, Sender};
use crate::tui::chatcache::AgentRender;
use crate::tui::explorer::ExplorerState;
use crate::tui::forge::{ForgeStatus, ForgeTask};
use crate::tui::viewer::{self, Viewer};
use crate::tui::{
    approval, chrome, gitstatus, help, markdown, missioncontrol, modelpicker, procs, statusbar,
    theme,
};
use kaji_core::sdd::StageStatus;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};
use ratatui::Frame;

pub fn draw(frame: &mut Frame, app: &App) {
    draw_screen(frame, app);
    if app.ascii_glyphs {
        chrome::to_ascii(frame.buffer_mut());
    }
}

fn draw_screen(frame: &mut Frame, app: &App) {
    // Mission control replaces the column layout; the status bar stays under
    // it and the modals stay on top, so an approval is answered from there.
    if app.mission.open {
        let area = frame.area();
        let bar = match area.height {
            0..=2 => 0,
            3..=7 => 1,
            _ => 2,
        };
        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(0), Constraint::Length(bar)])
            .split(area);
        missioncontrol::draw(frame, app, rows[0]);
        if bar > 0 {
            draw_status_bar(frame, app, rows[1]);
        }
        draw_overlays(frame, app);
        return;
    }

    let root = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(if frame.area().height >= 8 { 2 } else { 1 }),
        ])
        .split(frame.area());

    draw_header(frame, app, root[0]);
    draw_status_bar(frame, app, root[2]);

    // Quatre colonnes au plus : explorateur | chat/composer | lecteur-ou-SPEC |
    // forge. La forge est prélevée la première, au bord droit : les trois
    // autres se partagent ce qui reste, comme si le terminal était plus étroit.
    let forge_cols = if app.forge.visible() {
        forge_width(root[1].width)
    } else {
        0
    };
    let (body_area, forge_area) = if forge_cols > 0 {
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Min(0), Constraint::Length(forge_cols)])
            .split(root[1]);
        (cols[0], Some(cols[1]))
    } else {
        (root[1], None)
    };

    // Both side widths are decided against the full body width before anything
    // is split, so the viewer keeps its share whatever the explorer takes.
    let viewer_cols = if app.viewer.is_some() {
        viewer_width(body_area.width, app.explorer.is_some())
    } else {
        0
    };
    // The SPEC panel is percentage-sized rather than fixed, but the explorer
    // still owes it a reservation before claiming its own share.
    let right_cols = if viewer_cols > 0 {
        viewer_cols
    } else if app.spec_panel_visible() {
        (u32::from(body_area.width) * u32::from(SPEC_PERCENT) / 100) as u16
    } else {
        0
    };
    let explorer_cols = if app.explorer.is_some() {
        explorer_width(body_area.width, right_cols)
    } else {
        0
    };
    let (explorer_area, body) = if explorer_cols > 0 {
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Length(explorer_cols), Constraint::Min(0)])
            .split(body_area);
        (Some(cols[0]), cols[1])
    } else {
        (None, body_area)
    };

    // One right column, two possible tenants: the file viewer takes the slot
    // while it is open and hands it straight back to the SPEC panel on close —
    // nothing to save and restore, the panel's own visibility answers again.
    // A focused viewer takes no right column at all: it folds the chat away and
    // reads in its place (task 21), the explorer keeping the width it had.
    let right = if app.zoomed_viewer().is_some() {
        None
    } else if app.viewer.is_some() {
        Some([Constraint::Min(0), Constraint::Length(viewer_cols)])
    } else if app.spec_panel_visible() {
        Some([
            Constraint::Percentage(100 - SPEC_PERCENT),
            Constraint::Percentage(SPEC_PERCENT),
        ])
    } else {
        None
    };
    let (main_area, right_area) = match right {
        Some(constraints) => {
            let cols = Layout::default()
                .direction(Direction::Horizontal)
                .constraints(constraints)
                .split(body);
            (cols[0], Some(cols[1]))
        }
        None => (body, None),
    };

    // The composer stays under whichever pane owns the column, so a message in
    // progress and the turn's chrono remain visible while reading.
    let column = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(3),
            Constraint::Length(if main_area.height < 15 { 3 } else { 4 }),
        ])
        .split(main_area);

    match app.zoomed_viewer() {
        Some(viewer) => draw_viewer(frame, app, viewer, column[0]),
        None => draw_chat(frame, app, column[0]),
    }
    draw_input(frame, app, column[1]);
    draw_palette(frame, app, column[1]);
    draw_mentions(frame, app, column[1]);
    draw_args(frame, app, column[1]);
    if let Some(area) = right_area {
        match &app.viewer {
            Some(viewer) => draw_viewer(frame, app, viewer, area),
            None => draw_spec(frame, app, area),
        }
    }
    if let (Some(area), Some(explorer)) = (explorer_area, &app.explorer) {
        draw_explorer(frame, app, explorer, area);
    }
    if let Some(area) = forge_area {
        draw_forge(frame, app, area);
    }
    draw_overlays(frame, app);
}

/// Ce qui flotte au-dessus de la mise en page, quelle qu'elle soit : les
/// sélecteurs puis, au plus une, la modale qui a la main.
fn draw_overlays(frame: &mut Frame, app: &App) {
    draw_finder(frame, app);
    draw_theme_picker(frame, app);
    draw_editor_picker(frame, app);
    draw_model_picker(frame, app);
    draw_procs(frame, app);
    help::draw(frame, app);

    match app.active_modal() {
        Some(Modal::ToolApproval) => {
            if let Some(request) = &app.tool_approval {
                approval::draw(frame, app, request);
            }
        }
        Some(Modal::Gate) => draw_gate_modal(frame, &app.modal_guard),
        Some(Modal::Restore) => {
            draw_restore_confirm_modal(frame, app.pending_restore_files_only, &app.modal_guard)
        }
        // Le plein écran cache le chat, où la question était jusqu'ici la
        // seule trace : sans cette modale, `x` sur une lame libre ouvrirait
        // une confirmation invisible qui avale la touche suivante.
        Some(Modal::ForgeCancel) => {
            if let Some(id) = app.pending_forge_cancel.as_deref() {
                let label = app
                    .forge
                    .tasks
                    .get(id)
                    .map(|task| task.description.clone())
                    .unwrap_or_else(|| id.to_string());
                draw_cancel_confirm_modal(frame, &label, &app.modal_guard);
            }
        }
        Some(Modal::WorkflowCancel) => {
            if let Some((stage, agent)) = app.pending_workflow_cancel.as_ref() {
                draw_cancel_confirm_modal(frame, &format!("{stage}.{agent}"), &app.modal_guard);
            }
        }
        Some(Modal::WorkflowGate) => {
            if let Some(stage) = app.pending_workflow_gate.as_deref() {
                draw_workflow_gate_modal(frame, stage, &app.modal_guard);
            }
        }
        None => {}
    }
}

/// The session and the running goal, nothing else: the telemetry belongs to the
/// status bar ([`statusbar::render`]) and used to read twice.
fn draw_header(frame: &mut Frame, app: &App, area: Rect) {
    let mut spans = vec![
        Span::styled(theme::KAJI_GLYPH, theme::title()),
        Span::styled(
            if app.header.is_empty() {
                " kaji".to_string()
            } else {
                format!(" kaji · {}", app.header)
            },
            theme::text(),
        ),
    ];
    if let Some(badge) = goal_badge(app) {
        spans.push(Span::styled(badge, theme::accent()));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn draw_status_bar(frame: &mut Frame, app: &App, area: Rect) {
    let lines = if area.height > 1 {
        vec![
            statusbar::render_project(app, area.width),
            statusbar::render_telemetry(app, area.width),
        ]
    } else {
        vec![statusbar::render_collapsed(app, area.width)]
    };
    frame.render_widget(Paragraph::new(lines), area);
}

/// Condition width in the header badge, in cells — the full text stays
/// available under `/goal`; the badge only has to say which goal is running.
const GOAL_BADGE_CONDITION_CELLS: usize = 28;

/// `None` once the loop is idle: a finished goal keeps its state for `/goal`,
/// but must stop claiming the header.
fn goal_badge(app: &App) -> Option<String> {
    let goal = app.goal.as_ref().filter(|goal| goal.is_active())?;
    let condition = sanitize_for_display(&goal.condition.replace('\n', "␊"));
    let condition = gitstatus::truncate_cells(&condition, GOAL_BADGE_CONDITION_CELLS);
    Some(format!(
        " · 目標 {condition} · it {}/{} · {}",
        goal.iteration,
        goal.max_iterations,
        goal.phase.label()
    ))
}

fn chat_title(app: &App) -> String {
    let mut parts = vec!["chat".to_string()];
    if !app.status.is_empty() {
        parts.push(app.status.clone());
    }
    if app.scroll_offset > 0 {
        parts.push(format!(
            "{} scrolled — End to come back",
            theme::SCROLL_INDICATOR
        ));
    }
    format!(" {} ", parts.join(" · "))
}

/// Base horizontal margin; wide transcripts get more breathing room.
const CHAT_HORIZONTAL_MARGIN: u16 = 1;

/// Le vide (間) que tout volet bordé garde sous sa bordure haute et au-dessus
/// de sa bordure basse.
const PANE_VERTICAL_MARGIN: u16 = 1;

/// Marge gauche des volets dont le texte est coupé plutôt qu'enroulé
/// (composer, lecteur, explorateur, SPEC) — le chat a la sienne, appliquée des
/// deux côtés sous son plafond de largeur.
const PANE_LEFT_MARGIN: u16 = 1;

fn chat_margin(width: u16) -> u16 {
    if width >= 120 {
        3 + width.saturating_sub(120) / 4
    } else {
        CHAT_HORIZONTAL_MARGIN
    }
}

/// Applies adaptive horizontal margins — every
/// downstream measurement (wrapped_rows, chat_overflow) must read
/// `chat_rect.width`/`chat_rect.height` rather than recompute them, so they
/// stay in sync.
fn chat_content_rect(inner: Rect) -> Rect {
    Rect {
        x: inner.x + chat_margin(inner.width),
        y: inner.y + PANE_VERTICAL_MARGIN,
        width: inner.width.saturating_sub(chat_margin(inner.width) * 2),
        height: inner.height.saturating_sub(PANE_VERTICAL_MARGIN * 2),
    }
}

/// Zone de texte d'un volet bordé, marges comprises. Le bloc, lui, reste
/// dessiné sur `area` : les bordures et leurs titres n'ont pas de marge.
fn pane_content_rect(inner: Rect) -> Rect {
    Rect {
        x: inner.x + PANE_LEFT_MARGIN,
        y: inner.y + PANE_VERTICAL_MARGIN,
        width: inner.width.saturating_sub(PANE_LEFT_MARGIN),
        height: inner.height.saturating_sub(PANE_VERTICAL_MARGIN * 2),
    }
}

fn scroll_offset_u16(value: usize) -> u16 {
    value.min(u16::MAX as usize) as u16
}

fn draw_chat(frame: &mut Frame, app: &App, area: Rect) {
    let block = Block::default()
        .borders(Borders::TOP)
        .border_style(theme::dim())
        .title(Span::styled(chat_title(app), theme::dim()));
    let inner = block.inner(area);
    let chat_rect = chat_content_rect(inner);

    app.user_turn_rows.borrow_mut().clear();
    let mut running_rows: usize = 0;
    let mut lines: Vec<Line> = Vec::new();
    let mut source_rows = Vec::new();
    let mut cache = app.chat_cache.borrow_mut();
    cache.prepare(chat_rect.width, theme::active_index(), app.chat.len());
    let streaming_idx = app.streaming_agent_line();
    let elapsed = app.turn_started.map(|t| t.elapsed()).unwrap_or_default();
    for (i, chat_line) in app.chat.iter().enumerate() {
        if chat_line.sender == Sender::User {
            app.user_turn_rows
                .borrow_mut()
                .push(scroll_offset_u16(running_rows));
        }
        let blade = (streaming_idx == Some(i)).then(|| theme::blade_frame(elapsed));
        if chat_line.sender == Sender::Agent {
            let mut rendered = match cache.get(i, &chat_line.text) {
                Some(rendered) => rendered,
                None => {
                    let rendered = render_agent_block(&chat_line.text, chat_rect.width);
                    cache.insert(i, &chat_line.text, &rendered);
                    rendered
                }
            };
            if let Some(glyph) = blade {
                let cursor = Span::styled(glyph.to_string(), theme::accent());
                if let Some(last) = rendered.lines.last_mut() {
                    if last.width() + cursor.width() <= usize::from(chat_rect.width) {
                        last.spans.push(cursor);
                    } else {
                        rendered.lines.push(Line::from(cursor));
                        rendered.positions.push(Vec::new());
                        rendered.rows = rendered.rows.saturating_add(1);
                    }
                }
            }
            running_rows = running_rows.saturating_add(rendered.rows).saturating_add(1);
            source_rows.extend(
                rendered
                    .positions
                    .iter()
                    .map(|positions| positions.iter().map(|position| (i, *position)).collect()),
            );
            source_rows.push(Vec::new());
            lines.extend(rendered.lines);
            lines.push(Line::from(""));
            continue;
        }
        let start = lines.len();
        let mut source_lines = Vec::new();
        push_chat_line(&mut source_lines, chat_line, chat_rect.width, blade);
        for (source, line) in source_lines.into_iter().enumerate() {
            let mut offset = 0;
            for line in markdown::wrap_line(line, chat_rect.width.min(88)) {
                let end = offset
                    + line
                        .spans
                        .iter()
                        .map(|span| span.content.chars().count())
                        .sum::<usize>();
                source_rows.push(vec![(
                    i,
                    markdown::SourcePosition {
                        line: source,
                        cell: 0,
                        start: offset,
                        end,
                    },
                )]);
                lines.push(line);
                offset = end;
            }
        }
        lines.push(Line::from(""));
        source_rows.push(Vec::new());
        for line in &lines[start..] {
            running_rows = running_rows.saturating_add(line_wrapped_rows(line, chat_rect.width));
        }
    }
    if let Some(loader) = loader_line(app) {
        running_rows = running_rows.saturating_add(line_wrapped_rows(&loader, chat_rect.width));
        source_rows.push(Vec::new());
        lines.push(loader);
    }

    let base_scroll = running_rows.saturating_sub(chat_rect.height as usize);
    app.chat_overflow.set(scroll_offset_u16(base_scroll));
    let scroll = cache.viewport.resolve(
        &source_rows,
        chat_rect.width,
        chat_rect.height,
        app.scroll_offset,
    );
    app.chat_effective_scroll
        .set(scroll_offset_u16(base_scroll.saturating_sub(scroll)));
    let scroll = scroll_offset_u16(scroll);

    frame.render_widget(block, area);
    let paragraph = Paragraph::new(Text::from(lines))
        .wrap(Wrap { trim: false })
        .scroll((scroll, 0));
    frame.render_widget(paragraph, chat_rect);
}

fn render_agent_block(text: &str, width: u16) -> AgentRender {
    let mut layout = markdown::render_markdown_layout(text, width);
    layout.lines.insert(
        0,
        Line::from(Span::styled(
            format!("{} kaji", theme::KAJI_GLYPH),
            theme::agent(),
        )),
    );
    layout.positions.insert(0, Vec::new());
    let mut rows: usize = 0;
    for line in &layout.lines {
        rows = rows.saturating_add(line_wrapped_rows(line, width));
    }
    AgentRender {
        lines: layout.lines,
        positions: layout.positions,
        rows,
    }
}

/// `blade` is the ninja-cursor glyph (T4) to append to this chat line's last
/// rendered `Line`, when `App::streaming_agent_line` says this is the one —
/// only the `Agent` arm ever consumes it, so it's silently ignored for every
/// other sender (a `Thinking` line, for instance, must never carry it).
fn push_chat_line(
    lines: &mut Vec<Line<'static>>,
    chat_line: &ChatLine,
    width: u16,
    blade: Option<char>,
) {
    match chat_line.sender {
        Sender::Agent => push_agent_lines(lines, &chat_line.text, width, blade),
        Sender::User => {
            for (index, raw) in chat_line.text.split('\n').enumerate() {
                let mut spans = Vec::new();
                if index == 0 {
                    spans.push(Span::styled(theme::USER_PREFIX, theme::user()));
                }
                spans.push(Span::styled(raw.to_string(), theme::text()));
                lines.push(Line::from(spans));
            }
        }
        Sender::System => push_system_line(lines, chat_line),
        Sender::Thinking => push_plain_lines(
            lines,
            &chat_line.text,
            theme::THINKING_PREFIX,
            theme::thinking(),
        ),
    }
}

/// The chat's trailing `{ensō} 思 thinking · {N}s` line while a turn
/// is in flight with nothing readable yet (`App::show_loader`). `None` once
/// the first visible chunk lands or the turn ends; no special redraw is
/// needed for the animation since the 250ms tick already re-renders
/// whenever a turn is active or pending.
fn loader_line(app: &App) -> Option<Line<'static>> {
    if !app.show_loader() {
        return None;
    }
    let elapsed = app.turn_started.map(|t| t.elapsed()).unwrap_or_default();
    let content = match &app.provider_stall {
        Some(stall) => format!(
            "{} 思 {} · Esc cancels",
            theme::enso_frame(elapsed),
            waiting_text(stall)
        ),
        None => format!(
            "{} 思 thinking · {}s",
            theme::enso_frame(elapsed),
            elapsed.as_secs()
        ),
    };
    Some(Line::from(Span::styled(content, theme::dim())))
}

fn push_agent_lines(lines: &mut Vec<Line<'static>>, text: &str, width: u16, blade: Option<char>) {
    let mut md_lines = markdown::render_markdown(text, width);
    if md_lines.is_empty() {
        md_lines.push(Line::from(""));
    }
    lines.push(Line::from(Span::styled(
        format!("{} kaji", theme::KAJI_GLYPH),
        theme::agent(),
    )));
    // Appended before `lines.extend` below, i.e. before `draw_chat` measures
    // wrapped rows for this block — the blade is part of what gets measured,
    // not tacked on after the fact.
    if let Some(glyph) = blade {
        if let Some(last) = md_lines.last_mut() {
            last.spans
                .push(Span::styled(glyph.to_string(), theme::accent()));
        }
    }
    lines.extend(md_lines);
}

fn push_plain_lines(lines: &mut Vec<Line<'static>>, text: &str, prefix: &str, style: Style) {
    for (i, raw_line) in text.split('\n').enumerate() {
        let content = if i == 0 {
            format!("{prefix}{raw_line}")
        } else {
            raw_line.to_string()
        };
        lines.push(Line::from(Span::styled(content, style)));
    }
}

fn push_system_line(lines: &mut Vec<Line<'static>>, chat_line: &ChatLine) {
    if let Some(tool) = &chat_line.tool {
        let spinner = theme::spinner_frame(tool.started.elapsed());
        let content = format!(
            "{}{} {} {spinner}",
            theme::SYSTEM_PREFIX,
            theme::TOOL_GLYPH,
            tool.name
        );
        lines.push(Line::from(Span::styled(content, theme::system())));
        return;
    }
    if let Some(rendered) = &chat_line.rendered {
        push_rendered_lines(lines, rendered);
        return;
    }
    push_plain_lines(
        lines,
        &chat_line.text,
        theme::SYSTEM_PREFIX,
        theme::system(),
    );
}

/// On-demand report blocks (`/cost`, `/docker`) — each span carries a
/// semantic role that becomes a `Style` HERE, at every frame, so a `/theme`
/// in session re-colours blocks pushed before it. Only the leading
/// `SYSTEM_PREFIX` marker is spliced onto the first line so the block still
/// reads as a system message.
fn push_rendered_lines(lines: &mut Vec<Line<'static>>, rendered: &[RoledLine]) {
    for (index, roled) in rendered.iter().enumerate() {
        let mut spans = Vec::with_capacity(roled.len() + 1);
        if index == 0 {
            spans.push(Span::styled(theme::SYSTEM_PREFIX, theme::dim()));
        }
        spans.extend(
            roled
                .iter()
                .map(|span| Span::styled(span.text.clone(), theme::style(span.role))),
        );
        lines.push(Line::from(spans));
    }
}

/// Row count for one already-built `Line`, measured with the SAME
/// `WordWrapper` ratatui's renderer uses (`Paragraph::line_count`, gated
/// behind the `unstable-rendered-line-info` feature) instead of a
/// hand-rolled char-count/width division — that div_ceil undercounted CJK
/// text (unicode-width cells, not `chars().count()`) and ignored word-break
/// boundaries entirely. `WordWrapper` wraps each source `Line` of a
/// `Paragraph` independently (it never merges adjacent lines), so measuring
/// one `Line` at a time here and summing gives the same total as measuring
/// the whole chat `Text` at once the way `draw_chat` renders it.
fn line_wrapped_rows(line: &Line, width: u16) -> usize {
    let width = width.max(1);
    Paragraph::new(Text::from(vec![line.clone()]))
        .wrap(Wrap { trim: false })
        .line_count(width)
}

/// The composer's title during a turn. `Esc cancels` always shows: the
/// waiting text is what gets cut when the width runs out.
fn turn_title(elapsed: u64, waiting: Option<&str>, room: usize) -> String {
    let head = format!(" {} {elapsed}s", theme::ELAPSED_GLYPH);
    let tail = " — Esc cancels ";
    let separator = " — ";
    let fixed = gitstatus::display_width(&head)
        + gitstatus::display_width(separator)
        + gitstatus::display_width(tail);
    match waiting.map(|text| gitstatus::truncate_cells(text, room.saturating_sub(fixed))) {
        Some(text) if !text.is_empty() => format!("{head}{separator}{text}{tail}"),
        _ => format!("{head}{tail}"),
    }
}

fn draw_input(frame: &mut Frame, app: &App, area: Rect) {
    let queued = (app.steer_len() > 0).then(|| {
        format!(
            " {} {} queued — Ctrl+S ",
            theme::STEER_GLYPH,
            app.steer_len()
        )
    });
    let queued_width = queued.as_deref().map_or(0, gitstatus::display_width);
    let (title, title_style) = if app.turn_active {
        let elapsed = app.turn_started.map(|t| t.elapsed().as_secs()).unwrap_or(0);
        let waiting = app.provider_stall.as_ref().map(waiting_text);
        (
            turn_title(
                elapsed,
                waiting.as_deref(),
                usize::from(area.width).saturating_sub(queued_width),
            ),
            theme::accent(),
        )
    } else {
        (" message ".to_string(), theme::title())
    };
    let (title, title_style) = match queued {
        Some(queued) => (format!("{title}{queued}"), theme::accent()),
        None => (title, title_style),
    };
    let block = Block::default()
        .borders(Borders::TOP)
        .border_style(theme::dim())
        .title(Span::styled(title, title_style));
    let inner = block.inner(area);
    let content = Rect {
        x: inner.x + chat_margin(inner.width),
        y: inner.y + u16::from(inner.height > 2),
        width: inner.width.saturating_sub(chat_margin(inner.width) * 2),
        height: inner.height.saturating_sub(u16::from(inner.height > 2)),
    };

    let paragraph = if app.input.is_empty() && !app.turn_active {
        if app.suggestion_loading {
            Paragraph::new("suggestion…").style(theme::dim())
        } else if let Some(suggestion) = app.suggestion.as_ref() {
            Paragraph::new(suggestion.clone()).style(theme::dim())
        } else {
            Paragraph::new("Describe a task… (/ for commands)").style(theme::dim())
        }
    } else {
        Paragraph::new(app.input.as_str()).style(theme::text())
    };
    let scroll_x = app.input_scroll_x(content.width.max(1));
    frame.render_widget(block, area);
    frame.render_widget(paragraph.scroll((0, scroll_x)), content);

    let cursor_x =
        content.x + (app.input_cursor_cells() - scroll_x).min(content.width.saturating_sub(1));
    frame.set_cursor_position((cursor_x, content.y));
}

const PALETTE_MAX_VISIBLE_COMMANDS: usize = 10;
const PALETTE_MIN_INLINE_DESCRIPTION: usize = 24;

/// Command palette (T5) — overlay anchored just above the input box, drawn
/// after `draw_input` like the y/n modals: it reads `input_area` only to
/// position itself and never touches the chat's own `chat_overflow`/
/// `user_turn_rows` measurement.
fn draw_palette(frame: &mut Frame, app: &App, input_area: Rect) {
    if !app.palette_visible() {
        return;
    }
    let matches = app.palette_matches();
    let name_w = matches
        .iter()
        .map(|c| gitstatus::display_width(c.name))
        .max()
        .unwrap_or(0);
    let inner_w = matches
        .iter()
        .map(|c| name_w + 2 + gitstatus::display_width(&c.summary()) + 2)
        .max()
        .unwrap_or(0) as u16;
    // Ceiling last: the 20-column floor must never win over the space
    // actually available, or the box is drawn wider than `input_area` and
    // spills into neighboring UI (or past the terminal on narrower widths).
    let width = (inner_w + 2)
        .max(20)
        .min(input_area.width.saturating_sub(2));
    let content_width = usize::from(width.saturating_sub(2));
    let inline = content_width >= name_w + 4 + PALETTE_MIN_INLINE_DESCRIPTION;
    let description_below = !inline && input_area.y >= 4;
    let rows_per_command = if description_below { 2 } else { 1 };
    let slots = matches
        .len()
        .min(PALETTE_MAX_VISIBLE_COMMANDS)
        .min(usize::from(input_area.y.saturating_sub(2)) / rows_per_command);
    if width < 8 || slots == 0 {
        return;
    }
    let height = (slots * rows_per_command + 2) as u16;
    // Sliding window: keep the selection visible when the filtered list is
    // taller than the space available above the input.
    let first = app.palette_selected.saturating_sub(slots.saturating_sub(1));
    let area = Rect {
        x: input_area.x + 1,
        y: input_area.y - height,
        width,
        height,
    };
    let position = format!("{}/{}", app.palette_selected + 1, matches.len());
    let block = chrome::frame_block(
        "commands",
        &[
            ("↑↓", "select"),
            ("Enter", "run"),
            ("", &position),
            ("Esc", "close"),
        ],
        width,
    );
    let mut lines = Vec::with_capacity(slots * rows_per_command);
    for (i, cmd) in matches.iter().enumerate().skip(first).take(slots) {
        let selected = i == app.palette_selected;
        if inline {
            let description = gitstatus::truncate_cells(&cmd.summary(), content_width - name_w - 4);
            lines.push(chrome::list_row(
                selected,
                vec![
                    Span::styled(format!("{:<name_w$}", cmd.name), theme::text()),
                    Span::styled(format!("  {description}"), theme::dim()),
                ],
            ));
        } else {
            let name = gitstatus::truncate_cells(cmd.name, content_width - 2);
            let description = gitstatus::truncate_cells(&cmd.summary(), content_width - 2);
            lines.push(chrome::list_row(
                selected,
                vec![Span::styled(name, theme::text())],
            ));
            if description_below {
                lines.push(Line::from(Span::styled(
                    format!("  {description}"),
                    theme::dim(),
                )));
            }
        }
    }
    let inner = chrome::draw_frame(frame, block, area);
    frame.render_widget(Paragraph::new(Text::from(lines)), inner);
}

/// @-mention completion dropdown (item 4 ante) — same anchored-above-input
/// overlay as the command palette, listing path completions for the live
/// `@` fragment. Selection is cyclic ↑/↓, Tab/Enter confirms.
fn draw_mentions(frame: &mut Frame, app: &App, input_area: Rect) {
    let indexing = app.mention_indexing_visible();
    if !app.mention_dropdown_visible() && !indexing {
        return;
    }
    let empty: Vec<String> = Vec::new();
    let matches = if indexing {
        &empty
    } else {
        &app.mention_matches
    };
    let hint = if indexing {
        Some("indexing…")
    } else if app.mention_index_truncated() {
        Some("… index truncated (20,000 entries)")
    } else {
        None
    };
    let inner_w = matches
        .iter()
        .map(|m| m.chars().count())
        .chain(hint.map(|h| h.chars().count()))
        .max()
        .unwrap_or(0) as u16;
    let width = (inner_w + 4)
        .max(20)
        .min(input_area.width.saturating_sub(2));
    let height = ((matches.len() + usize::from(hint.is_some())) as u16 + 2).min(input_area.y);
    if width < 4 || height < 3 {
        return;
    }
    let rows = (height - 2) as usize;
    // The hint owns the last row; the matches scroll inside what's left.
    let rows = if hint.is_some() {
        rows.saturating_sub(1)
    } else {
        rows
    };
    let first = app.mention_selected.saturating_sub(rows.saturating_sub(1));
    let area = Rect {
        x: input_area.x + 1,
        y: input_area.y - height,
        width,
        height,
    };
    let block = chrome::frame_block(
        "files",
        &[("↑↓", "select"), ("Tab", "complete"), ("Esc", "close")],
        width,
    );
    let mut lines: Vec<Line> = matches
        .iter()
        .enumerate()
        .skip(first)
        .take(rows)
        .map(|(i, path)| {
            chrome::list_row(
                i == app.mention_selected,
                vec![Span::styled(path.clone(), theme::text())],
            )
        })
        .collect();
    if let Some(hint) = hint {
        lines.push(Line::from(Span::styled(hint, theme::dim())));
    }
    let inner = chrome::draw_frame(frame, block, area);
    frame.render_widget(Paragraph::new(Text::from(lines)), inner);
}

/// Liste des arguments possibles armée par Tab — même encadré au-dessus du
/// composer que la palette et les mentions. Dessinée après elles : la palette
/// du NOM de commande reste visible sous `/workflow <arg>`, et c'est
/// l'argument qu'on est en train de choisir.
fn draw_args(frame: &mut Frame, app: &App, input_area: Rect) {
    if !app.arg_dropdown_visible() {
        return;
    }
    let matches = app.arg_matches();
    let inner_w = matches
        .iter()
        .map(|m| gitstatus::display_width(m))
        .max()
        .unwrap_or(0) as u16;
    // Plancher taillé sur le pied de l'encadré : plus étroit, la ligne de
    // touches est tronquée et ne dit plus comment sortir de la liste.
    let width = (inner_w + 4)
        .max(24)
        .min(input_area.width.saturating_sub(2));
    let height = (matches.len() as u16 + 2).min(input_area.y);
    if width < 4 || height < 3 {
        return;
    }
    let rows = (height - 2) as usize;
    let selected = app.arg_selected();
    let first = selected.unwrap_or(0).saturating_sub(rows.saturating_sub(1));
    let area = Rect {
        x: input_area.x + 1,
        y: input_area.y - height,
        width,
        height,
    };
    let block = chrome::frame_block(
        "arguments",
        &[("Tab ↑↓", "select"), ("Esc", "close")],
        width,
    );
    let lines: Vec<Line> = matches
        .iter()
        .enumerate()
        .skip(first)
        .take(rows)
        .map(|(i, candidate)| {
            chrome::list_row(
                selected == Some(i),
                vec![Span::styled(candidate.clone(), theme::text())],
            )
        })
        .collect();
    let inner = chrome::draw_frame(frame, block, area);
    frame.render_widget(Paragraph::new(Text::from(lines)), inner);
}

const FINDER_MAX_WIDTH: u16 = 100;
const FINDER_MAX_HEIGHT: u16 = 24;
const FINDER_PROMPT: &str = "› ";

/// Fuzzy file finder (`Ctrl+P`, `/files`) — centered, unlike the palette and
/// the mention dropdown which hug the composer: this one is a place you go to,
/// not a completion of what you are already typing. Drawn after the panes and
/// before the y/n modals, which stay on top of everything.
fn draw_finder(frame: &mut Frame, app: &App) {
    let Some(finder) = &app.finder else {
        return;
    };
    let full = frame.area();
    let width = (u32::from(full.width) * 90 / 100).min(FINDER_MAX_WIDTH.into()) as u16;
    let height = (u32::from(full.height) * 70 / 100).min(FINDER_MAX_HEIGHT.into()) as u16;
    if width < 12 || height < 5 {
        chrome::draw_too_small(frame, "the file finder");
        return;
    }
    let area = chrome::centered(full, width, height);
    let total = finder.results.len();
    let position = format!(
        "{}/{total}",
        if total == 0 { 0 } else { finder.selected + 1 }
    );
    let block = chrome::frame_block(
        "⌕ files",
        &[
            ("↑↓", "select"),
            ("Enter", "open"),
            ("Tab", "attach @"),
            ("", &position),
            ("Esc", "close"),
        ],
        width,
    );
    let inner = chrome::draw_frame(frame, block, area);

    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(0)])
        .split(inner);
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(FINDER_PROMPT, theme::accent()),
            Span::styled(sanitize_for_display(&finder.query), theme::text()),
        ])),
        rows[0],
    );
    let cursor_x = rows[0].x + (FINDER_PROMPT.chars().count() + finder.cursor) as u16;
    frame.set_cursor_position((cursor_x.min(rows[0].right().saturating_sub(1)), rows[0].y));

    let hint = if app.finder_indexing() {
        Some("indexing…")
    } else if app.mention_index_truncated() {
        Some("… index truncated (20,000 entries)")
    } else {
        None
    };
    let list_rows = (rows[1].height as usize).saturating_sub(usize::from(hint.is_some()));
    // Sliding window: the selection stays visible however far down the list it
    // has walked.
    let first = finder.selected.saturating_sub(list_rows.saturating_sub(1));
    let mut lines: Vec<Line> = finder
        .results
        .iter()
        .enumerate()
        .skip(first)
        .take(list_rows)
        .map(|(i, path)| {
            chrome::list_row(
                i == finder.selected,
                vec![Span::styled(sanitize_for_display(path), theme::text())],
            )
        })
        .collect();
    if let Some(hint) = hint {
        lines.push(Line::from(Span::styled(hint, theme::dim())));
    }
    frame.render_widget(Paragraph::new(Text::from(lines)), rows[1]);
}

/// Wide enough for the footer in the bottom border, never more than 90 % of
/// the terminal.
const THEME_PICKER_WIDTH: u16 = 46;
const THEME_PICKER_HINTS: &[chrome::Hint] =
    &[("↑↓", "preview"), ("Enter", "confirm"), ("Esc", "cancel")];

/// Rows a picker shows so that `selected` stays in view, at most `room`.
fn picker_window(len: usize, selected: usize, room: usize) -> (usize, usize) {
    let shown = len.min(room);
    let first = selected.saturating_sub(shown.saturating_sub(1));
    (first, shown)
}

/// Theme picker (`/theme`): the selected palette is already applied, so
/// everything around the box is the preview.
fn draw_theme_picker(frame: &mut Frame, app: &App) {
    let Some(picker) = &app.theme_picker else {
        return;
    };
    let full = frame.area();
    let width = (u32::from(full.width) * 90 / 100).min(THEME_PICKER_WIDTH.into()) as u16;
    if width < 16 || full.height < 4 {
        chrome::draw_too_small(frame, "the theme picker");
        return;
    }
    let (first, shown) = picker_window(
        theme::THEMES.len(),
        picker.selected,
        usize::from(full.height - 2),
    );
    let area = chrome::centered(full, width, shown as u16 + 2);
    let inner = chrome::draw_frame(
        frame,
        chrome::frame_block("theme", THEME_PICKER_HINTS, width),
        area,
    );
    let lines: Vec<Line> = theme::THEMES
        .iter()
        .enumerate()
        .skip(first)
        .take(shown)
        .map(|(i, palette)| {
            let mut spans = vec![Span::styled(palette.name, theme::text())];
            if i == picker.initial {
                spans.push(Span::styled(" (current)", theme::dim()));
            }
            chrome::list_row(i == picker.selected, spans)
        })
        .collect();
    frame.render_widget(Paragraph::new(Text::from(lines)), inner);
}

/// Wider than the theme picker: a row carries a command, not a palette name.
const EDITOR_PICKER_WIDTH: u16 = 56;
const EDITOR_PICKER_HINTS: &[chrome::Hint] =
    &[("↑↓", "select"), ("Enter", "select"), ("Esc", "cancel")];

/// Editor picker (`/editor`): the editors found on `PATH`, plus
/// `$VISUAL`/`$EDITOR` when set. Nothing applies before Enter.
fn draw_editor_picker(frame: &mut Frame, app: &App) {
    let Some(picker) = &app.editor_picker else {
        return;
    };
    let full = frame.area();
    let width = (u32::from(full.width) * 90 / 100).min(EDITOR_PICKER_WIDTH.into()) as u16;
    if width < 16 || full.height < 4 {
        chrome::draw_too_small(frame, "the editor picker");
        return;
    }
    let (first, shown) = picker_window(
        picker.rows.len(),
        picker.selected,
        usize::from(full.height - 2),
    );
    let area = chrome::centered(full, width, shown as u16 + 2);
    let inner = chrome::draw_frame(
        frame,
        chrome::frame_block("editor", EDITOR_PICKER_HINTS, width),
        area,
    );
    let lines: Vec<Line> = picker
        .rows
        .iter()
        .enumerate()
        .skip(first)
        .take(shown)
        .map(|(i, row)| {
            let mut spans = vec![Span::styled(row.name().to_string(), theme::text())];
            if let Some(detail) = row.detail() {
                spans.push(Span::styled(format!("  {detail}"), theme::dim()));
            }
            if picker.current == Some(i) {
                spans.push(Span::styled(" (current)", theme::dim()));
            }
            chrome::list_row(i == picker.selected, spans)
        })
        .collect();
    frame.render_widget(Paragraph::new(Text::from(lines)), inner);
}

const MODEL_PICKER_MAX_WIDTH: u16 = 100;

/// `/model`: the providers, then the models of the one chosen. The frame
/// keeps a column free on each side, as the process list does.
fn draw_model_picker(frame: &mut Frame, app: &App) {
    let Some(picker) = &app.model_picker else {
        return;
    };
    let full = frame.area();
    let width = full.width.saturating_sub(4).min(MODEL_PICKER_MAX_WIDTH);
    if width < 20 || full.height < 6 {
        chrome::draw_too_small(frame, "the model picker");
        return;
    }
    let view = picker.view(usize::from(width - 2), app.turn_active || app.turn_pending);
    let room = usize::from(full.height - 2)
        .saturating_sub(view.notes.len())
        .max(1);
    let style = |row: &modelpicker::ViewRow| {
        let base = match row.tone {
            modelpicker::Tone::Plain => theme::text(),
            modelpicker::Tone::Dim => theme::dim(),
            modelpicker::Tone::Warning => theme::warning(),
            modelpicker::Tone::Error => theme::error(),
        };
        if row.selected {
            chrome::selected(base)
        } else {
            base
        }
    };
    let lines: Vec<Line> = view
        .notes
        .iter()
        .chain(modelpicker::window(&view.rows, room))
        .map(|row| Line::from(Span::styled(row.text.clone(), style(row))))
        .collect();
    let area = chrome::centered(full, width, lines.len().max(1) as u16 + 2);
    let inner = chrome::draw_frame(
        frame,
        chrome::frame_block(&view.title, view.hints, width),
        area,
    );
    frame.render_widget(Paragraph::new(Text::from(lines)), inner);
}

const PROCS_MAX_WIDTH: u16 = 100;

/// `/ps`: the list of the session's background processes, or the output of
/// the one opened with Enter. Both leave a column on each side so the chat
/// underneath still reads as the place they float over.
fn draw_procs(frame: &mut Frame, app: &App) {
    let Some(panel) = &app.procs.panel else {
        return;
    };
    let full = frame.area();
    let width = full.width.saturating_sub(4).min(PROCS_MAX_WIDTH);
    if width < 20 || full.height < 6 {
        chrome::draw_too_small(frame, "the process list");
        return;
    }
    let inner_width = usize::from(width - 2);
    let room = usize::from(full.height - 2);
    let (title, lines, height) = match &panel.tail {
        Some(tail) => {
            let row = app.procs.rows.iter().find(|row| row.id == tail.id);
            let body = procs::tail_lines(tail, inner_width, room - 2)
                .into_iter()
                .map(|line| Line::from(Span::styled(line, theme::text())))
                .collect::<Vec<_>>();
            (procs::tail_title(row, &tail.id, inner_width), body, room)
        }
        None => {
            let all = procs::list_lines(&app.procs.rows, panel.selected, inner_width);
            let shown = (room - 2) / 2 * 2;
            let first = (panel.selected * 2 + 2).saturating_sub(shown);
            let body: Vec<Line> = all
                .into_iter()
                .skip(first)
                .take(shown)
                .map(|(text, tone)| match tone {
                    procs::Tone::Selected => {
                        Line::from(Span::styled(text, chrome::selected(theme::text())))
                    }
                    procs::Tone::Plain => Line::from(Span::styled(text, theme::text())),
                    procs::Tone::Dim => Line::from(Span::styled(text, theme::dim())),
                })
                .collect();
            let height = body.len().max(1) + 2;
            ("background processes".to_string(), body, height)
        }
    };
    let area = chrome::centered(full, width, height as u16);
    let footer = procs::footer(panel, usize::from(width.saturating_sub(4)));
    let footer = Line::from(Span::styled(
        format!(" {footer} "),
        if panel.confirm_stop.is_some() {
            chrome::selected(theme::gold())
        } else {
            theme::dim()
        },
    ));
    let block = chrome::titled_block(title.trim(), footer, width);
    let inner = chrome::draw_frame(frame, block, area);
    frame.render_widget(Paragraph::new(Text::from(lines)), inner);
}

/// Share of the body the SPEC panel takes when it owns the right column.
const SPEC_PERCENT: u16 = 28;

const VIEWER_PERCENT: u16 = 45;
/// Share of the body the viewer takes once the explorer tree is also open.
/// Lower than [`VIEWER_PERCENT`] because the chat, not the reader, is why the
/// side panes exist — a second pane opening must not grow the reader's cut of
/// the space the explorer just freed, or the chat keeps shrinking every time
/// another pane joins it.
const VIEWER_PERCENT_WITH_EXPLORER: u16 = 40;
const VIEWER_MIN_WIDTH: u16 = 40;
/// Columns the chat keeps whatever the side panes ask for — a layout that eats
/// the whole terminal would hide the conversation they are opened for.
const MIN_CHAT_WIDTH: u16 = 20;

/// Percentage of the body the viewer claims depends on whether the explorer
/// tree is also open: with the tree open, the viewer is sized off what is
/// left after the tree's share rather than the full body, and at a lower
/// percentage — see [`VIEWER_PERCENT_WITH_EXPLORER`].
fn viewer_width(total: u16, explorer_open: bool) -> u16 {
    let (base, percent) = if explorer_open {
        (
            total.saturating_sub(explorer_target(total)),
            VIEWER_PERCENT_WITH_EXPLORER,
        )
    } else {
        (total, VIEWER_PERCENT)
    };
    let target = (u32::from(base) * u32::from(percent) / 100) as u16;
    target
        .max(VIEWER_MIN_WIDTH)
        .min(total.saturating_sub(MIN_CHAT_WIDTH))
}

const EXPLORER_PERCENT: u16 = 22;
const EXPLORER_MIN_WIDTH: u16 = 24;
const EXPLORER_MAX_WIDTH: u16 = 40;

fn explorer_target(total: u16) -> u16 {
    ((u32::from(total) * u32::from(EXPLORER_PERCENT) / 100) as u16)
        .clamp(EXPLORER_MIN_WIDTH, EXPLORER_MAX_WIDTH)
}

/// Sacrifice order on a narrow terminal: the explorer gives way first, then the
/// viewer, and the chat never drops under [`MIN_CHAT_WIDTH`]. `right` is what
/// the viewer already reserved, so the tree only ever takes what is left; `0`
/// means the pane stays open but unpainted rather than crushing the chat.
fn explorer_width(total: u16, right: u16) -> u16 {
    let room = total.saturating_sub(right).saturating_sub(MIN_CHAT_WIDTH);
    if room < EXPLORER_MIN_WIDTH {
        return 0;
    }
    explorer_target(total).min(room)
}

/// Colonne fixe du volet forge : les deux lignes d'une tâche sont calibrées
/// dessus, il ne gagnerait rien à s'élargir.
const FORGE_WIDTH: u16 = 32;

/// Même arbitrage que [`explorer_width`], sans le dégradé : le volet s'ouvre
/// entier ou pas du tout, et jamais sur les [`MIN_CHAT_WIDTH`] colonnes du chat.
fn forge_width(total: u16) -> u16 {
    if total.saturating_sub(MIN_CHAT_WIDTH) < FORGE_WIDTH {
        return 0;
    }
    FORGE_WIDTH
}

/// Left-column file tree (task 9). The pane keeps no scroll offset of its own:
/// the window slides to keep the cursor row visible, the way the finder's list
/// does.
fn draw_explorer(frame: &mut Frame, app: &App, explorer: &ExplorerState, area: Rect) {
    let root_label = explorer
        .root
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| explorer.root.to_string_lossy().into_owned());
    let footer = if explorer.filter.is_empty() {
        " . dotfiles · a attach · q close ".to_string()
    } else {
        format!(
            " ⌕ {} · {} entries · Esc clears the filter ",
            sanitize_for_display(&explorer.filter),
            explorer.entry_count()
        )
    };
    let border = if app.focus == Focus::Explorer {
        theme::border_active()
    } else {
        theme::border_inactive()
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(border)
        .title(Span::styled(
            format!(
                " {} {} · {} ",
                theme::EXPLORER_GLYPH,
                sanitize_for_display(&root_label),
                explorer.entry_count()
            ),
            theme::title(),
        ))
        .title_bottom(Line::from(footer).style(theme::dim()));

    let rows = usize::from(area.height.saturating_sub(2 + PANE_VERTICAL_MARGIN * 2)).max(1);
    let visible = explorer.visible();
    let position = visible
        .iter()
        .position(|index| *index == explorer.cursor)
        .unwrap_or(0);
    let first = position.saturating_sub(rows.saturating_sub(1));
    let lines: Vec<Line> = visible
        .iter()
        .enumerate()
        .skip(first)
        .take(rows)
        .map(|(row, index)| {
            let node = &explorer.nodes[*index];
            let (glyph, label) = match node.overflow {
                Some(dropped) => ("  ", format!("… +{dropped}")),
                None if node.is_dir => (
                    if node.expanded { "- " } else { "+ " },
                    format!("{}/", sanitize_for_display(&node.name)),
                ),
                None => ("  ", sanitize_for_display(&node.name)),
            };
            let selected = row == position;
            let style = if selected {
                chrome::selected(theme::accent())
            } else if node.overflow.is_some() {
                theme::dim()
            } else {
                theme::text()
            };
            let indent = "  ".repeat(node.depth);
            Line::from(Span::styled(
                format!("{}{indent}{glyph}{label}", chrome::marker(selected)),
                style,
            ))
        })
        .collect();
    let content = pane_content_rect(block.inner(area));
    frame.render_widget(block, area);
    frame.render_widget(Paragraph::new(Text::from(lines)), content);
}

/// Ce que le volet promet en pied, et qui n'a de sens qu'avec une lame à
/// désigner — les touches sont celles de la task 4.
const FORGE_HINTS: &[chrome::Hint<'static>] = &[("Enter", "view"), ("x", "stop"), ("f", "full")];

/// Deux lignes par lame : la première la nomme, la seconde dit ce qu'elle
/// brûle. Le main agent ouvre la liste sur le même patron, sans être
/// sélectionnable.
const FORGE_ROWS_PER_BLADE: usize = 2;

/// Cells a `{cursor}{glyph} 遣 ` takes before the description.
const FORGE_BLADE_INDENT: u16 = 6;

/// Volet droit des lames déléguées (炉). Comme l'explorateur, il ne garde pas
/// de décalage à lui : la fenêtre glisse pour tenir la sélection visible.
fn draw_forge(frame: &mut Frame, app: &App, area: Rect) {
    let border = if app.focus == Focus::Forge {
        theme::border_active()
    } else {
        theme::border_inactive()
    };
    let mut block = Block::default()
        .borders(Borders::ALL)
        .border_style(border)
        .title(Span::styled(
            format!(" {} forge ", theme::FORGE_GLYPH),
            theme::title(),
        ));
    if !app.forge.tasks.is_empty() {
        block = block.title_bottom(chrome::footer(FORGE_HINTS, area.width));
    }

    let content = pane_content_rect(block.inner(area));
    let lines = forge_lines(app, content.width, usize::from(content.height));
    frame.render_widget(block, area);
    frame.render_widget(Paragraph::new(Text::from(lines)), content);
}

fn forge_lines(app: &App, width: u16, rows: usize) -> Vec<Line<'static>> {
    let running_tool = app.current_tool().filter(|_| app.turn_active);
    let mut lines = vec![
        Line::from(vec![
            Span::styled(
                format!(" {} ", app::kaji_mode_seal(app.kaji_mode)),
                theme::seal(statusbar::mode_color(app.kaji_mode)),
            ),
            Span::styled(format!(" {}", theme::KAJI_GLYPH), theme::title()),
        ]),
        Line::from(if app.turn_active {
            Span::styled(format!("   {}", forge_phase(running_tool)), theme::accent())
        } else {
            Span::styled("   idle", theme::dim())
        }),
    ];

    let slots = rows.saturating_sub(FORGE_ROWS_PER_BLADE) / FORGE_ROWS_PER_BLADE;
    let first = app.forge.selected.saturating_sub(slots.saturating_sub(1));
    let ordered = app.forge.ordered();
    let shared = forge_shared_prefix(&ordered);
    let cursor = if app.mission.ascii { ">" } else { "▸" };
    for (rank, task) in ordered.into_iter().enumerate().skip(first).take(slots) {
        let (mark, mut style) = forge_mark(task);
        let mut marker = " ";
        if rank == app.forge.selected {
            style = chrome::selected(style);
            marker = cursor;
        }
        lines.push(Line::from(Span::styled(
            format!(
                "{marker}{mark} {} {}",
                theme::SUBAGENT_GLYPH,
                forge_description(&task.description, width, shared)
            ),
            style,
        )));
        lines.push(Line::from(Span::styled(
            format!(
                "   {} · {}",
                forge_verdict(task),
                forge_duration(task.elapsed_secs)
            ),
            style,
        )));
    }
    lines
}

/// Le glyphe dit l'issue d'un coup d'œil, la couleur dit si elle est encore
/// en jeu : une lame vive pulse, un verdict inerte s'éteint.
///
/// La lame bat sur son propre chrono, pas sur celui du tour : le cas d'usage du
/// volet est le parent revenu au repos pendant que des délégations tournent, et
/// `turn_started` y est déjà `None` — l'animation serait figée là où elle a le
/// plus à dire.
fn forge_mark(task: &ForgeTask) -> (String, Style) {
    match task.status {
        ForgeStatus::Running => (
            theme::blade_frame(std::time::Duration::from_secs(task.elapsed_secs)).to_string(),
            theme::accent(),
        ),
        ForgeStatus::Done => ("✓".to_string(), theme::dim()),
        ForgeStatus::Failed => ("✗".to_string(), theme::accent()),
        ForgeStatus::Cancelled => ("⊘".to_string(), theme::dim()),
    }
}

fn forge_verdict(task: &ForgeTask) -> String {
    match task.status {
        ForgeStatus::Running => forge_phase(task.current_tool.as_deref()),
        ForgeStatus::Done => "done".to_string(),
        ForgeStatus::Failed => "failed".to_string(),
        ForgeStatus::Cancelled => "cancelled".to_string(),
    }
}

/// Ce qui brûle, ou la réflexion quand rien ne brûle — même partage que le feu
/// de la barre d'état.
fn forge_phase(tool: Option<&str>) -> String {
    match tool {
        Some(tool) => format!("{} {tool}", theme::FIRE_GLYPH),
        None => format!("{} thinking", theme::THINKING_GLYPH),
    }
}

/// Sous la minute le chrono se compte en secondes ; au-delà, la seconde près
/// n'apprend plus rien. La fiche détail (`App::forge_sheet`) lit le même chrono
/// que le volet.
pub fn forge_duration(secs: u64) -> String {
    if secs < 60 {
        return format!("{secs}s");
    }
    format!("{}m{:02}s", secs / 60, secs % 60)
}

/// Au-delà de cette part de la colonne, un préfixe commun ne distingue plus
/// rien : cinq délégations nées du même gabarit rendent cinq fois la même tête
/// suivie du même `…`, et le volet ne dit plus qui fait quoi.
const FORGE_SHARED_PREFIX_SHARE: usize = 40;

/// Les cellules que les lames vivantes ont en commun en tête. Une lame seule
/// ne partage rien : il faut deux descriptions pour qu'un préfixe commun
/// existe, et les verdicts ne comptent pas — c'est entre les lames encore en
/// jeu que l'œil doit trancher.
fn forge_shared_prefix(tasks: &[&ForgeTask]) -> usize {
    let living: Vec<&str> = tasks
        .iter()
        .filter(|task| task.status == ForgeStatus::Running)
        .map(|task| task.description.as_str())
        .collect();
    let Some((head, rest)) = living.split_first() else {
        return 0;
    };
    if rest.is_empty() {
        return 0;
    }
    let shared: String = head
        .chars()
        .enumerate()
        .take_while(|(rank, glyph)| {
            rest.iter()
                .all(|description| description.chars().nth(*rank) == Some(*glyph))
        })
        .map(|(_, glyph)| glyph)
        .collect();
    gitstatus::display_width(&shared)
}

/// Le budget se compte en cellules, comme [`gitstatus::display_width`] le fait
/// pour le lieu de la barre d'état : un kanji en vaut deux, et un budget en
/// `chars()` laisserait une description japonaise déborder la colonne — où le
/// `Paragraph` la rognerait en silence, sans le `…` qui signale la coupe.
///
/// La coupe passe en queue par défaut, et en tête quand les lames vivantes
/// partagent trop de leur début : garder une tête que toutes ont en commun,
/// c'est rendre la même ligne autant de fois.
fn forge_description(description: &str, width: u16, shared_prefix: usize) -> String {
    let budget = usize::from(width.saturating_sub(FORGE_BLADE_INDENT));
    let description = sanitize_for_display(&description.replace('\n', "␊"));
    if shared_prefix * 100 > budget * FORGE_SHARED_PREFIX_SHARE {
        return gitstatus::truncate_left(&description, budget);
    }
    gitstatus::truncate_cells(&description, budget)
}

/// Read-only file pane (task 8). Lines are already sanitized and tab-expanded
/// by `viewer::load`. Code keeps its line numbers; extracted document prose
/// uses a bounded layout cached for the current width.
fn draw_viewer(frame: &mut Frame, app: &App, viewer: &Viewer, area: Rect) {
    app.viewer_area.set(area);
    let visible = area.height.saturating_sub(2 + PANE_VERTICAL_MARGIN * 2) as usize;
    viewer.prepare_layout(usize::from(area.width.saturating_sub(3 + 5)));
    let layout = viewer.layout.borrow();
    let source = layout
        .as_ref()
        .map_or(&viewer.lines, |layout| &layout.lines);
    let total = source.len();
    let last_page = if layout.is_some() {
        total.saturating_sub(visible.max(1))
    } else {
        total.saturating_sub(1)
    };
    let first = viewer.scroll.min(last_page);
    let title = if viewer.binary {
        format!(
            " {} {} ",
            theme::VIEWER_GLYPH,
            sanitize_for_display(&viewer.path)
        )
    } else {
        let last = (first + visible).min(total);
        let start = if total == 0 { 0 } else { first + 1 };
        format!(
            " {} {} · L{start}-{last}/{total} ",
            theme::VIEWER_GLYPH,
            sanitize_for_display(&viewer.path)
        )
    };
    // Les touches de sortie sont nommées telles qu'elles agissent : avec un
    // arbre derrière, `Esc`/`h` y ramènent et `q` seul ferme ; sans arbre les
    // trois font la même chose.
    let focused = app.focus == Focus::Viewer;
    let edit = if viewer.editable() { " · e edit" } else { "" };
    let primary = if focused {
        "q close"
    } else if area.width < 25 {
        "Ctrl+O→q close"
    } else {
        "Ctrl+O focus · q close"
    };
    let mut keys = primary.to_string();
    for action in [
        if app.explorer.is_some() {
            "Esc tree"
        } else {
            "Esc close"
        },
        "j/k scroll",
        edit.trim_start_matches(" · "),
        "r reload",
        "a attach @",
    ] {
        if action.is_empty() {
            continue;
        }
        let candidate = format!("{keys} · {action}");
        if gitstatus::display_width(&candidate) <= usize::from(area.width.saturating_sub(4)) {
            keys = candidate;
        }
    }
    let footer = if viewer.truncated || layout.as_ref().is_some_and(|layout| layout.truncated) {
        format!(" {keys} · … {} ", viewer::preview_limit_label())
    } else {
        format!(" {keys} ")
    };
    let border = if focused {
        theme::border_active()
    } else {
        theme::border_inactive()
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(border)
        .title(Span::styled(title, theme::title()))
        .title_bottom(Line::from(footer).style(theme::dim()));

    let lines: Vec<Line> = if viewer.binary {
        source
            .iter()
            .skip(first)
            .take(visible)
            .map(|text| Line::from(Span::styled(text.as_str(), theme::dim())))
            .collect()
    } else {
        let number_width = total.to_string().len();
        source
            .iter()
            .enumerate()
            .skip(first)
            .take(visible)
            .map(|(i, text)| {
                Line::from(vec![
                    Span::styled(format!("{:>number_width$} ", i + 1), theme::dim()),
                    Span::styled(text.as_str(), theme::text()),
                ])
            })
            .collect()
    };
    let content = pane_content_rect(block.inner(area));
    frame.render_widget(block, area);
    if let Some(image) = &viewer.image {
        draw_image(frame.buffer_mut(), image, content);
    } else {
        frame.render_widget(Paragraph::new(Text::from(lines)), content);
    }
}

fn draw_image(
    buffer: &mut ratatui::buffer::Buffer,
    image: &super::documents::ImagePreview,
    area: Rect,
) {
    use ratatui::style::Color;
    let (iw, ih) = image.pixels.dimensions();
    if area.width == 0 || area.height == 0 || iw == 0 || ih == 0 {
        return;
    }
    let scale = (f64::from(area.width) / f64::from(iw))
        .min(f64::from(area.height) * 2.0 / f64::from(ih))
        .min(1.0);
    let width = (f64::from(iw) * scale).ceil() as u16;
    let height = (f64::from(ih) * scale).ceil() as u16;
    let left = area.x + area.width.saturating_sub(width) / 2;
    let top = area.y + area.height.saturating_sub(height.div_ceil(2)) / 2;
    for y in 0..height.div_ceil(2) {
        for x in 0..width {
            let sx = (u32::from(x) * iw / u32::from(width)).min(iw - 1);
            let sy = (u32::from(y) * 2 * ih / u32::from(height)).min(ih - 1);
            let bottom = ((u32::from(y) * 2 + 1) * ih / u32::from(height)).min(ih - 1);
            let fg = image.pixels.get_pixel(sx, sy).0;
            let bg = image.pixels.get_pixel(sx, bottom).0;
            let blend = |p: [u8; 4]| {
                Color::Rgb(
                    (u16::from(p[0]) * u16::from(p[3]) / 255) as u8,
                    (u16::from(p[1]) * u16::from(p[3]) / 255) as u8,
                    (u16::from(p[2]) * u16::from(p[3]) / 255) as u8,
                )
            };
            buffer[(left + x, top + y)]
                .set_symbol("▀")
                .set_fg(blend(fg))
                .set_bg(blend(bg));
        }
    }
}

fn draw_spec(frame: &mut Frame, app: &App, area: Rect) {
    let title = app
        .spec
        .as_ref()
        .map(|spec| spec.title.clone())
        .unwrap_or_else(|| "no SPEC".to_string());

    let mut lines = vec![Line::from(Span::styled(title, theme::title()))];
    if app.spec.is_none() {
        lines.push(Line::from(Span::styled(
            "SPEC.md in the current folder, or kaji tui --spec <file>",
            theme::dim(),
        )));
    }
    lines.push(Line::from(""));

    for (stage, status) in app.pass.stages() {
        let (symbol, style) = match status {
            StageStatus::Pending => ("·", theme::dim()),
            StageStatus::Running => ("▶", theme::accent()),
            StageStatus::Done => ("✓", theme::title()),
            StageStatus::Failed => ("✗", theme::accent()),
        };
        lines.push(Line::from(Span::styled(
            format!("{symbol} {}", stage.label()),
            style,
        )));
    }

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(theme::border_inactive())
        .title(" SPEC ");
    let content = pane_content_rect(block.inner(area));
    frame.render_widget(block, area);
    frame.render_widget(Paragraph::new(Text::from(lines)), content);
}

/// Widest a question modal gets: past this a line of prose reads badly.
const QUESTION_MAX_WIDTH: u16 = 64;

/// A question that owns the keyboard: the question as the title, what each
/// answer does in the body, the answers as hints in the bottom border — which
/// never wraps away, however short the terminal.
fn draw_question_modal(
    frame: &mut Frame,
    title: &str,
    body: &str,
    hints: &[chrome::Hint],
    guard: &approval::KeyGuard,
) {
    let (body, hints) = guarded_question(body, hints, guard);
    let body = body.as_str();
    let hints = hints.as_slice();
    let full = frame.area();
    if full.width < 20 || full.height < 3 {
        chrome::draw_too_small(frame, "this question");
        return;
    }
    let area = chrome::modal_area(full, body, QUESTION_MAX_WIDTH);
    let inner = chrome::draw_frame(frame, chrome::frame_block(title, hints, area.width), area);
    let body = truncate_for_modal(body, inner.width, inner.height, true);
    frame.render_widget(
        Paragraph::new(body)
            .style(theme::text())
            .wrap(Wrap { trim: true }),
        inner,
    );
}

/// A question that waits for the keyboard says so: only the focus key and
/// Esc are offered, and the body says why.
fn guarded_question<'a>(
    body: &str,
    hints: &[chrome::Hint<'a>],
    guard: &approval::KeyGuard,
) -> (String, Vec<chrome::Hint<'a>>) {
    let body = match guard.note() {
        Some(note) => format!("{body}\n{note}"),
        None => body.to_string(),
    };
    if !guard.needs_focus {
        return (body, hints.to_vec());
    }
    let mut focused = vec![(approval::FOCUS_KEY_LABEL, "answer this")];
    focused.extend(hints.iter().filter(|(key, _)| key.contains("Esc")).copied());
    (body, focused)
}

/// The `/restore` y/n confirmation. When the target is a pre-restore
/// safety net (`files_only`), the modal must say so: the tree is rewound
/// but the conversation is left untouched, and announcing anything else
/// would be a lie.
fn draw_restore_confirm_modal(frame: &mut Frame, files_only: bool, guard: &approval::KeyGuard) {
    let (title, body) = if files_only {
        (
            format!("{} Restore the pre-restore safety net?", theme::GATE_GLYPH),
            "Safety net (pre-restore): FILES ONLY.\nThe work tree will be rewound; the conversation is left as is, and its deleted messages are unrecoverable.",
        )
    } else {
        (
            format!("{} Restore this checkpoint?", theme::GATE_GLYPH),
            "The work tree and the conversation will be brought back to this checkpoint's state.",
        )
    };
    draw_question_modal(
        frame,
        &title,
        body,
        &[("y", "restore"), ("n/Esc", "cancel")],
        guard,
    );
}

/// A workflow stage's gate. Three outcomes, because they differ: `n` decides
/// a denial, which is logged and so replayed, while Esc leaves the gate open.
fn draw_workflow_gate_modal(frame: &mut Frame, stage: &str, guard: &approval::KeyGuard) {
    draw_question_modal(
        frame,
        &format!(
            "{} gate \"{}\" — approve?",
            theme::GATE_GLYPH,
            sanitize_for_display(&stage.replace('\n', "␊"))
        ),
        "Deny cancels this stage and every stage after it. Esc leaves the gate open to decide later.",
        &[("y", "approve"), ("n", "deny"), ("Esc", "leave open")],
        guard,
    );
}

/// Stopping a subagent or a workflow agent: anything but a plain `y` lets it
/// run.
fn draw_cancel_confirm_modal(frame: &mut Frame, label: &str, guard: &approval::KeyGuard) {
    draw_question_modal(
        frame,
        &format!("{} Stop this agent?", theme::SUBAGENT_GLYPH),
        &format!(
            "{}\nAny other key keeps it running.",
            sanitize_for_display(&label.replace('\n', "␊"))
        ),
        &[("y", "stop"), ("Esc", "keep running")],
        guard,
    );
}

fn draw_gate_modal(frame: &mut Frame, guard: &approval::KeyGuard) {
    draw_question_modal(
        frame,
        &format!("{} Gate — approve the SPEC?", theme::GATE_GLYPH),
        "Approving sends the SPEC to the agent to carry out.",
        &[("y", "approve"), ("n/Esc", "deny")],
        guard,
    );
}

/// Anti-masquage : rend visible tout caractère qui pourrait cacher une
/// partie d'une commande à l'humain qui approuve — tabs qui poussent du
/// contenu hors champ, contrôles C0/C1 et ESC (tue les séquences ANSI à la
/// source), zero-width/invisibles, overrides et isolats bidi qui
/// inversent l'ordre visuel. `\n` est préservé : le rendu multi-ligne de
/// `Paragraph` (`Text::from(&str)`, qui découpe sur `\n`) en dépend.
pub(crate) fn sanitize_for_display(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\n' => out.push(c),
            '\u{0000}'..='\u{001F}' => {
                // Unicode "Control Pictures" block mirrors C0 1:1 at
                // 0x2400 + code point (TAB 0x09 → ␉ U+2409, ESC 0x1B → ␛
                // U+241B, CR 0x0D → ␍ U+240D, ...).
                out.push(char::from_u32(0x2400 + c as u32).expect("C0 control picture"));
            }
            '\u{007F}' => out.push('\u{2421}'),
            '\u{0080}'..='\u{009F}' => out.push('\u{FFFD}'),
            '\u{200B}' | '\u{200C}' | '\u{200D}' | '\u{2060}' | '\u{FEFF}' => out.push('·'),
            '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' => out.push_str("‹bidi›"),
            _ => out.push(c),
        }
    }
    out
}

/// Measures wrapped rows against the wrap mode the caller will actually
/// render with — same idiom as `line_wrapped_rows`, targeted at this modal's
/// own wrap settings rather than the chat's. The detail panel renders
/// untrimmed (a diff's leading spaces are content), so measuring it as trimmed
/// would under-count rows and let the tail clip silently.
fn modal_wrapped_rows(text: &str, width: u16, trim: bool) -> usize {
    Paragraph::new(text)
        .wrap(Wrap { trim })
        .line_count(width.max(1))
}

/// `Paragraph` neither scrolls nor truncates on its own: content past
/// `height` wrapped rows is simply not painted — confirmed against this
/// exact modal by `approval_modal_renders_hostile_command_with_visible_markers`
/// before this function existed (hostile separators vanished with no
/// indication anything was cut). Anti-masquage forbids a silent hidden
/// tail, so this clips the sanitized body itself and appends an explicit
/// `… (+N car.)` marker sized to what's actually hidden. Bounds the search
/// to `width * height` **cells** up front — the maximum ever paintable
/// regardless of wrapping — so a pathologically long hostile string can't
/// turn this into quadratic work.
pub(crate) fn truncate_for_modal(text: &str, width: u16, height: u16, trim: bool) -> String {
    let width = width.max(1);
    let height = height.max(1);
    if modal_wrapped_rows(text, width, trim) <= height as usize {
        return text.to_string();
    }
    let total_chars = text.chars().count();
    let budget = (width as usize).saturating_mul(height as usize);
    let chars = prefix_within_cells(text, budget);

    let fits = |cut: usize| -> bool {
        let hidden = total_chars - cut;
        let candidate = format!(
            "{}… (+{hidden} chars)",
            chars[..cut].iter().collect::<String>()
        );
        modal_wrapped_rows(&candidate, width, trim) <= height as usize
    };

    let mut lo = 0usize;
    let mut hi = chars.len();
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        if fits(mid) {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let hidden = total_chars - lo;
    format!(
        "{}… (+{hidden} chars)",
        chars[..lo].iter().collect::<String>()
    )
}

/// Le plus long préfixe de `text` qui tient en `cells` cellules. Un plafond en
/// `chars()` mentait dans les deux sens : il gardait deux fois trop de CJK à
/// parcourir, et il coupait un texte dense en marques de largeur nulle avant
/// que le `Paragraph` ait eu à le faire — le modal annonçait alors une coupe
/// qui n'avait pas lieu d'être. Le plafond dur en chars reste, uniquement pour
/// garder le parcours linéaire face à une chaîne hostile.
fn prefix_within_cells(text: &str, cells: usize) -> Vec<char> {
    let ceiling = cells.saturating_mul(MODAL_SCAN_CHARS_PER_CELL);
    let mut used = 0usize;
    let mut kept = Vec::new();
    let mut buffer = [0u8; 4];
    for c in text.chars() {
        if kept.len() >= ceiling {
            break;
        }
        let cell = gitstatus::display_width(c.encode_utf8(&mut buffer));
        if cell > 0 && used + cell > cells {
            break;
        }
        used += cell;
        kept.push(c);
    }
    kept
}

/// Combien de chars une cellule peut coûter avant que [`prefix_within_cells`]
/// arrête de compter : une grappe emoji en aligne une poignée, une chaîne
/// hostile en alignerait des millions.
const MODAL_SCAN_CHARS_PER_CELL: usize = 8;

#[cfg(test)]
mod tests {
    #[test]
    fn resizing_a_document_at_the_end_keeps_the_last_page_filled() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let mut app = App::new(None);
        app.viewer = Some(Viewer {
            path: "document.docx".to_owned(),
            lines: vec!["une longue phrase lisible ".repeat(1000)],
            scroll: 0,
            truncated: false,
            binary: false,
            image: None,
            layout: Default::default(),
        });
        app.focus = Focus::Viewer;
        let mut narrow = Terminal::new(TestBackend::new(80, 24)).unwrap();
        narrow.draw(|frame| draw(frame, &app)).unwrap();
        let viewport = app.viewer_area.get().height.saturating_sub(4) as usize;
        app.viewer.as_mut().unwrap().scroll_to_end(viewport);
        let mut wide = Terminal::new(TestBackend::new(120, 24)).unwrap();
        wide.draw(|frame| draw(frame, &app)).unwrap();
        let area = app.viewer_area.get();
        for y in area.y + 2..area.bottom() - 2 {
            assert!((area.x + 3..area.right() - 1)
                .any(|x| wide.backend().buffer()[(x, y)].symbol() != " "));
        }
    }

    #[test]
    fn image_preview_uses_two_pixel_colours_per_cell_and_stays_in_its_viewport() {
        let image = super::super::documents::ImagePreview {
            pixels: image::RgbaImage::from_fn(2, 2, |x, y| {
                if y == 0 {
                    image::Rgba([255, (x * 100) as u8, 0, 255])
                } else {
                    image::Rgba([0, 0, 255, 255])
                }
            }),
        };
        let area = Rect::new(2, 3, 2, 1);
        let mut buffer = ratatui::buffer::Buffer::empty(Rect::new(0, 0, 8, 8));
        draw_image(&mut buffer, &image, area);
        assert_eq!(buffer[(2, 3)].symbol(), "▀");
        assert_eq!(buffer[(2, 3)].fg, ratatui::style::Color::Rgb(255, 0, 0));
        assert_eq!(buffer[(2, 3)].bg, ratatui::style::Color::Rgb(0, 0, 255));
        for y in 0..8 {
            for x in 0..8 {
                if !area.contains(ratatui::layout::Position::new(x, y)) {
                    assert_eq!(buffer[(x, y)].symbol(), " ");
                }
            }
        }
        for (w, h) in [(0, 0), (1, 1), (40, 24), (120, 30)] {
            let area = Rect::new(0, 0, w, h);
            let mut buffer = ratatui::buffer::Buffer::empty(area);
            draw_image(&mut buffer, &image, area);
        }
    }

    use super::*;
    use ratatui::crossterm::event::{
        Event, KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers,
    };
    use ratatui::style::Modifier;

    fn key(code: KeyCode) -> Event {
        Event::Key(KeyEvent {
            code,
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        })
    }

    fn buffer_as_string(buffer: &ratatui::buffer::Buffer) -> String {
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn palette_renders_filtered_commands_above_the_input() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut app = App::new(None);
        for c in "/s".chars() {
            app.on_event(&key(KeyCode::Char(c)));
        }

        let backend = TestBackend::new(80, 14);
        let mut terminal = Terminal::new(backend).expect("test backend terminal");
        terminal.draw(|f| draw(f, &app)).expect("draw");
        let content = buffer_as_string(terminal.backend().buffer());

        assert!(content.contains("commands"));
        assert!(content.contains("/sdd"));
        assert!(content.contains("/spec"));
        assert!(!content.contains("/quit"), "filtré hors de la liste");
        assert!(content.contains("▸"), "marqueur de sélection visible");
    }

    #[test]
    fn palette_is_absent_without_slash_input_and_without_matches() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        for input in ["", "hello", "/xyz"] {
            let mut app = App::new(None);
            for c in input.chars() {
                app.on_event(&key(KeyCode::Char(c)));
            }
            let backend = TestBackend::new(80, 14);
            let mut terminal = Terminal::new(backend).expect("test backend terminal");
            terminal.draw(|f| draw(f, &app)).expect("draw");
            let content = buffer_as_string(terminal.backend().buffer());

            assert!(
                !content.contains("╭ commands"),
                "input {input:?} ne doit pas ouvrir la palette"
            );
        }
    }

    #[test]
    fn palette_keeps_ten_commands_and_follows_selection_to_the_last_one() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut app = App::new(None);
        app.on_event(&key(KeyCode::Char('/')));
        for _ in 1..app::COMMANDS.len() {
            app.on_event(&key(KeyCode::Down));
        }
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("terminal");
        terminal
            .draw(|frame| draw_palette(frame, &app, Rect::new(0, 18, 80, 5)))
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let content = buffer_as_string(buffer);

        assert_eq!(
            (0..24).filter(|&y| buffer[(4, y)].symbol() == "/").count(),
            10
        );
        let last = app.palette_matches().last().expect("commands").name;
        assert!(content.contains(&format!("▸ {last}")), "{content}");
        assert!(!content.contains("/help"), "{content}");
        assert!(
            content.contains(&format!("{0}/{0}", app::COMMANDS.len())),
            "{content}"
        );
    }

    #[test]
    fn a_narrow_palette_places_the_description_below_the_command_and_marks_the_cut() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut app = App::new(None);
        for glyph in "/files".chars() {
            app.on_event(&key(KeyCode::Char(glyph)));
        }
        let mut terminal = Terminal::new(TestBackend::new(28, 24)).expect("terminal");
        terminal
            .draw(|frame| draw_palette(frame, &app, Rect::new(0, 18, 28, 5)))
            .expect("draw");
        let content = buffer_as_string(terminal.backend().buffer());
        let rows: Vec<_> = content.lines().collect();
        let command = rows
            .iter()
            .position(|row| row.contains("▸ /files"))
            .expect("selected command");

        assert!(rows[command + 1].contains("find a file"), "{content}");
        assert!(rows[command + 1].contains('…'), "{content}");
        assert!(content.contains("Esc"), "{content}");
    }

    #[test]
    fn a_short_palette_keeps_the_selected_command_when_only_one_row_fits() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut app = App::new(None);
        for glyph in "/files".chars() {
            app.on_event(&key(KeyCode::Char(glyph)));
        }
        let mut terminal = Terminal::new(TestBackend::new(28, 8)).expect("terminal");
        terminal
            .draw(|frame| draw_palette(frame, &app, Rect::new(0, 3, 28, 5)))
            .expect("draw");
        let content = buffer_as_string(terminal.backend().buffer());

        assert!(content.contains("▸ /files"), "{content}");
        assert!(!content.contains("find a file"), "{content}");
    }

    /// Regression for the wrap-measure divergence: `line_wrapped_rows` must
    /// count what ratatui actually renders, not `chars().count()` — CJK
    /// graphemes are 2 terminal cells wide, so 10 of them (20 cells) at a
    /// 12-cell width wrap onto 2 rows, not the 1 row a char-count/width
    /// division would report. Ground truth comes from an independent
    /// TestBackend render (not from `line_wrapped_rows` itself) so the test
    /// can't pass by construction.
    #[test]
    fn line_wrapped_rows_matches_ratatui_actual_wrap_for_cjk_text() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let text = "鍛冶".repeat(5); // 10 CJK chars, 20 cells wide
        let line = Line::from(text.clone());
        let width = 12u16;

        let backend = TestBackend::new(width, 8);
        let mut terminal = Terminal::new(backend).expect("test backend terminal");
        terminal
            .draw(|frame| {
                let paragraph =
                    Paragraph::new(Text::from(vec![line.clone()])).wrap(Wrap { trim: false });
                frame.render_widget(paragraph, frame.area());
            })
            .expect("draw must succeed against a TestBackend");
        let buffer = terminal.backend().buffer();
        let rendered_rows = (0..buffer.area.height)
            .filter(|&y| (0..buffer.area.width).any(|x| buffer[(x, y)].symbol() != " "))
            .count();

        assert_eq!(
            rendered_rows, 2,
            "sanity check on the oracle itself: 20 cells at width 12 must take 2 rows"
        );
        assert_eq!(
            line_wrapped_rows(&line, width),
            rendered_rows,
            "line_wrapped_rows must match the row count ratatui actually renders"
        );
    }

    #[test]
    fn chat_measure_uses_available_width_with_adaptive_margins() {
        for width in [40, 80, 120, 200] {
            let rect = chat_content_rect(Rect::new(0, 0, width, 20));
            assert_eq!(rect.width, width - chat_margin(width) * 2);
        }
    }

    /// Terminal scroll coordinates must clamp instead of wrapping past
    /// `u16::MAX` (e.g. 70000 → 4464).
    #[test]
    fn scroll_offset_u16_saturates_instead_of_truncating() {
        assert_eq!(scroll_offset_u16(70_000), u16::MAX);
        assert_eq!(scroll_offset_u16(30), 30);
    }

    #[test]
    fn chat_content_rect_applies_adaptive_horizontal_margin() {
        let wide = Rect {
            x: 1,
            y: 0,
            width: 200,
            height: 10,
        };
        let rect = chat_content_rect(wide);
        assert_eq!(rect.x, 24);
        assert_eq!(rect.width, 154);

        let narrow = Rect {
            x: 1,
            y: 0,
            width: 40,
            height: 10,
        };
        let rect = chat_content_rect(narrow);
        assert_eq!(rect.x, 2);
        assert_eq!(rect.width, 38);
    }

    /// Le vide (間) autour du texte : une ligne sous la bordure haute, une
    /// au-dessus de la bordure basse.
    #[test]
    fn chat_content_rect_reserves_a_blank_row_above_and_below_the_text() {
        let inner = Rect {
            x: 1,
            y: 1,
            width: 80,
            height: 10,
        };
        let rect = chat_content_rect(inner);
        assert_eq!(rect.y, 2);
        assert_eq!(rect.height, 8);
    }

    /// Un volet trop court pour ses marges rend zéro ligne plutôt que de
    /// déborder sur ses bordures.
    #[test]
    fn chat_content_rect_saturates_on_a_pane_too_short_for_its_margins() {
        let inner = Rect {
            x: 1,
            y: 1,
            width: 80,
            height: 1,
        };
        assert_eq!(chat_content_rect(inner).height, 0);
    }

    use kaji::agents::AgentEvent;
    use kaji::conversation::message::Message;

    fn thinking_message(id: &str, text: &str) -> AgentEvent {
        let mut m = Message::assistant().with_thinking(text, "");
        m.id = Some(id.to_string());
        AgentEvent::Message(m)
    }

    fn text_message(id: &str, text: &str) -> AgentEvent {
        let mut m = Message::assistant().with_text(text);
        m.id = Some(id.to_string());
        AgentEvent::Message(m)
    }

    /// Scans the whole rendered buffer for any ninja-cursor glyph
    /// (`theme::BLADE_FRAMES`) — used by the absence tests below, which only
    /// care that the blade never appears anywhere for their scenario.
    fn any_blade_glyph(buffer: &ratatui::buffer::Buffer) -> bool {
        (0..buffer.area.height).any(|y| {
            (0..buffer.area.width).any(|x| {
                theme::BLADE_FRAMES.contains(&buffer[(x, y)].symbol().chars().next().unwrap_or(' '))
            })
        })
    }

    #[test]
    fn thinking_chat_line_renders_with_prefix_and_dim_italic_style() {
        let _theme = theme::test_guard();
        let mut lines = Vec::new();
        let chat_line = ChatLine {
            sender: Sender::Thinking,
            text: "raisonnement".to_string(),
            tool: None,
            rendered: None,
        };
        push_chat_line(&mut lines, &chat_line, 80, None);

        assert_eq!(lines.len(), 1);
        let content: String = lines[0].spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(content.starts_with(theme::THINKING_PREFIX));
        assert!(content.contains("raisonnement"));
        assert_eq!(lines[0].spans[0].style, theme::thinking());
    }

    #[test]
    fn loader_line_absent_while_idle() {
        let app = App::new(None);
        assert!(loader_line(&app).is_none());
    }

    #[test]
    fn loader_line_present_while_turn_pending_and_nothing_visible() {
        let mut app = App::new(None);
        app.turn_pending = true;

        let line = loader_line(&app).expect("loader must show while nothing is visible yet");
        let content: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(content.contains("thinking"));
    }

    #[test]
    fn chat_scroll_includes_the_loader_row() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut app = App::new(None);
        app.push_user("hello");
        let mut terminal = Terminal::new(TestBackend::new(80, 5)).expect("terminal");
        terminal
            .draw(|frame| draw_chat(frame, &app, frame.area()))
            .expect("draw");
        assert_eq!(app.chat_overflow.get(), 0);

        app.turn_pending = true;
        terminal
            .draw(|frame| draw_chat(frame, &app, frame.area()))
            .expect("draw");

        assert_eq!(app.chat_overflow.get(), 1);
        assert!(buffer_as_string(terminal.backend().buffer()).contains("thinking"));
        assert_eq!(*app.user_turn_rows.borrow(), vec![0]);
    }

    #[test]
    fn loader_line_absent_once_turn_output_is_visible() {
        let mut app = App::new(None);
        app.turn_active = true;
        app.turn_has_visible_output = true;

        assert!(loader_line(&app).is_none());
    }

    #[test]
    fn loader_line_absent_when_thinking_already_displayed_and_enabled() {
        let mut app = App::new(None);
        app.turn_active = true;
        app.show_thinking = true;
        app.apply_agent_event(&thinking_message("m1", "raisonnement"));

        assert!(loader_line(&app).is_none());
    }

    /// T4 — ninja cursor. `turn_active` plus a streaming agent text line
    /// must render a `theme::BLADE_FRAMES` glyph, styled `theme::accent()`,
    /// appended right after the agent's own text on the last rendered
    /// `Line` of that block.
    #[test]
    fn streaming_agent_line_carries_the_blade_cursor() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let _theme = theme::test_guard();
        let mut app = App::new(None);
        app.begin_turn();
        app.apply_agent_event(&text_message("m1", "réponse"));

        let backend = TestBackend::new(40, 10);
        let mut terminal = Terminal::new(backend).expect("test backend terminal");
        terminal
            .draw(|frame| draw_chat(frame, &app, frame.area()))
            .expect("draw must succeed against a TestBackend");

        let buffer = terminal.backend().buffer();
        let blade_cells: Vec<(u16, u16)> = (0..buffer.area.height)
            .flat_map(|y| (0..buffer.area.width).map(move |x| (x, y)))
            .filter(|&(x, y)| {
                theme::BLADE_FRAMES.contains(&buffer[(x, y)].symbol().chars().next().unwrap_or(' '))
            })
            .collect();

        assert_eq!(
            blade_cells.len(),
            1,
            "exactly one blade glyph must be rendered"
        );
        let (bx, by) = blade_cells[0];
        assert_eq!(
            buffer[(bx, by)].fg,
            theme::accent_color(),
            "the blade must be styled with the palette accent"
        );

        let row_text: String = (0..buffer.area.width)
            .map(|x| buffer[(x, by)].symbol().chars().next().unwrap_or(' '))
            .collect();
        assert!(
            row_text.contains("réponse"),
            "the blade must trail the streaming agent line's own text, got: {row_text:?}"
        );
    }

    /// Buffer du chat seul dessiné dans une grille 80×20 — ce que le terminal
    /// affiche, pas les `Line` construites.
    fn drawn_chat(app: &App) -> ratatui::buffer::Buffer {
        drawn_chat_at(app, 80, 20)
    }

    fn drawn_chat_at(app: &App, width: u16, height: u16) -> ratatui::buffer::Buffer {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).expect("test backend terminal");
        terminal
            .draw(|frame| draw_chat(frame, app, frame.area()))
            .expect("draw must succeed against a TestBackend");
        terminal.backend().buffer().clone()
    }

    const CLEAN_READING: &str = include_str!("../../tests/fixtures/responsive-reading-clean.md");

    const RESPONSIVE_READING: &str = include_str!("../../tests/fixtures/responsive-reading.md");

    fn reading_fixture_app() -> App {
        let mut app = App::new(None);
        app.push_user("Review the strengths and weaknesses in complete detail.");
        app.apply_agent_event(&text_message("reading-fixture", RESPONSIVE_READING));
        app
    }

    #[test]
    fn complete_reading_fixture_is_visible_at_small_and_large_widths() {
        let _theme = theme::test_guard();
        for width in [40, 80, 120, 200] {
            let app = reading_fixture_app();
            let buffer = drawn_chat_at(&app, width, 400);
            let text: String = buffer_as_string(&buffer)
                .chars()
                .filter(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            for marker in [
                "COMPLETE_TOOLS",
                "COMPLETE_PARALLEL",
                "COMPLETE_NAVIGATION",
                "COMPLETE_CONTEXT",
                "COMPLETE_SECOND_TOOLS",
                "COMPLETE_SECOND_NAVIGATION",
                "COMPLETE_SECOND_CONTEXT",
                "COMPLETE_DEPENDENCIES",
                "COMPLETE_EXAMPLE",
                "READING_FIXTURE_DONE",
            ] {
                assert!(text.contains(marker), "missing {marker} at {width}");
            }
            assert_eq!(app.chat_overflow.get(), 0);
            assert_cached_chat_matches_fresh_render(&app, width, 400);
        }
    }

    #[test]
    fn reading_passage_stays_anchored_through_table_record_resize_and_scroll() {
        let _theme = theme::test_guard();
        let mut app = reading_fixture_app();
        let source = RESPONSIVE_READING
            .lines()
            .position(|line| line.contains("SECOND_NAV_RECORD"))
            .unwrap();
        let first = drawn_chat_at(&app, 80, 24);
        let content = chat_content_rect(
            Block::default()
                .borders(Borders::TOP)
                .inner(Rect::new(0, 0, 80, 24)),
        );
        let layout = render_agent_block(RESPONSIVE_READING, content.width);
        let target = layout
            .positions
            .iter()
            .position(|positions| {
                positions.iter().any(|position| {
                    position.line == source && position.cell == 1 && position.start == 0
                })
            })
            .unwrap()
            + 2;
        assert!(!buffer_as_string(&first).contains("FIRST_TOOL_RECORD"));
        app.scroll_offset = app.chat_overflow.get().saturating_sub(target as u16);
        for width in [80, 40, 200, 40, 120, 80] {
            let buffer = drawn_chat_at(&app, width, 24);
            assert!(
                buffer_as_string(&buffer).contains("SECOND_NAV_RECORD"),
                "lost passage at {width}: {}",
                buffer_as_string(&buffer)
            );
            assert!(app.chat_effective_scroll.get() > 0);
        }
        let before = app.chat_effective_scroll.get();
        app.scroll_wheel_down();
        assert_eq!(app.scroll_offset, before.saturating_sub(3));
        drawn_chat_at(&app, 80, 24);
        app.scroll_end();
        assert!(buffer_as_string(&drawn_chat_at(&app, 40, 24)).contains("READING_FIXTURE_DONE"));
        assert_eq!(app.chat_effective_scroll.get(), 0);
        assert!(buffer_as_string(&drawn_chat_at(&app, 200, 24)).contains("READING_FIXTURE_DONE"));
    }

    #[test]
    fn resize_scroll_sync_preserves_turn_navigation() {
        let _theme = theme::test_guard();
        let mut app = reading_fixture_app();
        app.push_user("TURN_TWO");
        app.apply_agent_event(&text_message(
            "tail-fixture",
            &"tail answer words ".repeat(80),
        ));
        drawn_chat_at(&app, 80, 24);
        app.scroll_home();
        drawn_chat_at(&app, 80, 24);
        drawn_chat_at(&app, 40, 24);
        app.jump_next_turn();
        let next = buffer_as_string(&drawn_chat_at(&app, 40, 24));
        assert!(next.contains("TURN_TWO"), "{next}");
        app.jump_prev_turn();
        let previous = buffer_as_string(&drawn_chat_at(&app, 40, 24));
        assert!(previous.contains("Review the strengths"), "{previous}");
    }

    #[test]
    fn a_scroll_gesture_after_resize_is_honored_when_it_reuses_the_previous_number() {
        let _theme = theme::test_guard();
        let mut app = reading_fixture_app();
        drawn_chat_at(&app, 40, 24);
        app.scroll_offset = 5;
        drawn_chat_at(&app, 40, 24);
        drawn_chat_at(&app, 40, 25);
        assert_eq!(app.chat_effective_scroll.get(), 4);
        app.scroll_line_up();
        assert_eq!(app.scroll_offset, 5);
        drawn_chat_at(&app, 40, 25);
        assert_eq!(app.chat_effective_scroll.get(), 5);
    }

    #[test]
    #[ignore = "manual bounded responsive render timing"]
    fn measure_responsive_reading_render_cost() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        use std::time::Instant;
        let _theme = theme::test_guard();
        for count in [32, 128] {
            let mut app = App::new(None);
            for index in 0..count {
                app.chat.push(ChatLine {
                    sender: Sender::Agent,
                    text: format!(
                        "Answer {index}\n\n| Name | Description |\n| - | - |\n| record | {} |",
                        "word ".repeat(60)
                    ),
                    tool: None,
                    rendered: None,
                });
            }
            for width in [40, 200] {
                let mut terminal = Terminal::new(TestBackend::new(width, 24)).unwrap();
                terminal
                    .draw(|frame| draw_chat(frame, &app, frame.area()))
                    .unwrap();
                app.chat_cache.borrow().reset_metrics();
                let started = Instant::now();
                for _ in 0..20 {
                    terminal
                        .draw(|frame| draw_chat(frame, &app, frame.area()))
                        .unwrap();
                }
                println!(
                    "debug history={count} width={width} warm={:.3} ms/frame metrics={:?}",
                    started.elapsed().as_secs_f64() * 50.0,
                    app.chat_cache.borrow().metrics()
                );
            }
        }
        let cell = "x".repeat(64 * 1024);
        for width in [40, 200] {
            let started = Instant::now();
            let layout = markdown::render_markdown_layout(
                &format!("| Name | Description |\n| - | - |\n| record | {cell} |"),
                width,
            );
            assert_eq!(layout.lines.len(), layout.positions.len());
            let count: usize = layout
                .lines
                .iter()
                .flat_map(|line| &line.spans)
                .map(|span| span.content.matches('x').count())
                .sum();
            assert_eq!(count, cell.len());
            println!(
                "debug 64KiB cell width={width} render={:.3} ms rows={}",
                started.elapsed().as_secs_f64() * 1000.0,
                layout.lines.len()
            );
            let mut app = App::new(None);
            app.chat.push(ChatLine {
                sender: Sender::Agent,
                text: format!("| Name | Description |\n| - | - |\n| record | {cell} |"),
                tool: None,
                rendered: None,
            });
            let mut terminal = Terminal::new(TestBackend::new(width, 24)).unwrap();
            terminal
                .draw(|frame| draw_chat(frame, &app, frame.area()))
                .unwrap();
            app.chat_cache.borrow().reset_metrics();
            let started = Instant::now();
            for _ in 0..20 {
                terminal
                    .draw(|frame| draw_chat(frame, &app, frame.area()))
                    .unwrap();
            }
            println!(
                "debug 64KiB cell width={width} warm={:.3} ms/frame metrics={:?}",
                started.elapsed().as_secs_f64() * 50.0,
                app.chat_cache.borrow().metrics()
            );
        }
    }

    #[test]
    #[ignore = "writes review artifacts"]
    fn capture_responsive_reading_buffers() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let _theme = theme::test_guard();
        let root = std::path::Path::new("/tmp/kaji-responsive-review-2026-10-09");
        std::fs::create_dir_all(root).unwrap();
        for (variant, text) in [("technical", RESPONSIVE_READING), ("clean", CLEAN_READING)] {
            for name in ["zen", "light", "gruvbox"] {
                theme::set_active(name).unwrap();
                for width in [40, 80, 120, 200] {
                    let mut app = reading_fixture_app();
                    app.chat.last_mut().unwrap().text = text.to_string();
                    let mut terminal = Terminal::new(TestBackend::new(width, 45)).unwrap();
                    terminal.draw(|frame| draw(frame, &app)).unwrap();
                    app.scroll_home();
                    terminal.draw(|frame| draw(frame, &app)).unwrap();
                    let buffer = terminal.backend().buffer();
                    std::fs::write(
                        root.join(format!("{variant}-{name}-{width}.txt")),
                        buffer_as_string(buffer),
                    )
                    .unwrap();
                    let cells: Vec<_> = (0..buffer.area.height).flat_map(|y| (0..buffer.area.width).map(move |x| {
                    let cell = &buffer[(x, y)];
                    serde_json::json!({ "x":x, "y":y, "text":cell.symbol(), "fg":format!("{:?}", cell.fg), "bg":format!("{:?}", cell.bg), "modifiers":format!("{:?}", cell.modifier) })
                })).collect();
                    std::fs::write(root.join(format!("{variant}-{name}-{width}.json")), serde_json::to_vec(&serde_json::json!({"width":width,"height":buffer.area.height,"cells":cells})).unwrap()).unwrap();
                }
            }
        }
    }

    #[test]
    #[ignore = "writes status review artifacts"]
    fn capture_session_status_buffers() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let _theme = theme::test_guard();
        let root = std::path::Path::new("/tmp/kaji-status-review-2026-10-09");
        std::fs::create_dir_all(root).unwrap();
        for variant in ["unknown", "micro", "partial", "reader"] {
            for name in ["zen", "light", "gruvbox"] {
                theme::set_active(name).unwrap();
                for width in [40, 80, 120, 200] {
                    let (mut app, _dir) = if variant == "reader" {
                        let (mut app, dir) = app_with_a_focused_viewer(false);
                        app.focus = Focus::Composer;
                        app.viewer.as_mut().unwrap().truncated = true;
                        (app, Some(dir))
                    } else {
                        let mut app = reading_fixture_app();
                        app.chat.last_mut().unwrap().text = CLEAN_READING.to_string();
                        (app, None)
                    };
                    app.header = "workspace".to_string();
                    app.model = "deepseek-v4.1-flash".to_string();
                    app.usage_ready = true;
                    app.usage_refreshing = false;
                    app.tokens_total_in = 18000;
                    app.tokens_total_out = 2700;
                    app.context_refreshing = false;
                    app.context_used = Some(4200);
                    app.context_limit = if variant == "unknown" {
                        None
                    } else {
                        Some(128000)
                    };
                    app.cost_total = match variant {
                        "micro" => Some(0.0012),
                        "partial" => Some(0.00002),
                        _ => None,
                    };
                    app.cost_partial = variant == "partial";
                    let mut terminal = Terminal::new(TestBackend::new(width, 30)).unwrap();
                    terminal.draw(|frame| draw(frame, &app)).unwrap();
                    let buffer = terminal.backend().buffer();
                    std::fs::write(
                        root.join(format!("{variant}-{name}-{width}.txt")),
                        buffer_as_string(buffer),
                    )
                    .unwrap();
                    let cells: Vec<_> = (0..buffer.area.height).flat_map(|y| (0..buffer.area.width).map(move |x| {
                        let cell = &buffer[(x, y)];
                        serde_json::json!({ "x":x, "y":y, "text":cell.symbol(), "fg":format!("{:?}", cell.fg), "bg":format!("{:?}", cell.bg), "modifiers":format!("{:?}", cell.modifier) })
                    })).collect();
                    std::fs::write(root.join(format!("{variant}-{name}-{width}.json")), serde_json::to_vec(&serde_json::json!({"width":width,"height":buffer.area.height,"cells":cells})).unwrap()).unwrap();
                }
            }
        }
    }

    fn assert_cached_chat_matches_fresh_render(app: &App, width: u16, height: u16) {
        let cached = drawn_chat_at(app, width, height);
        let turns = app.user_turn_rows.borrow().clone();
        let overflow = app.chat_overflow.get();
        app.chat_cache.borrow_mut().clear();
        assert_eq!(cached, drawn_chat_at(app, width, height));
        assert_eq!(turns, *app.user_turn_rows.borrow());
        assert_eq!(overflow, app.chat_overflow.get());
    }

    #[test]
    fn cached_markdown_preserves_cells_styles_and_turn_positions_after_resize_and_theme_change() {
        let _theme = theme::test_guard();
        let mut app = App::new(None);
        let markdown = "# Résumé\n\n**Clair** et `simple` 日本語 🐈\n\n| Fichier | État |\n| --- | --- |\n| main.rs | prêt |\n\n```rust\nlet answer = 42;\n```\n\n- étape une\n- étape deux";
        for index in 0..3 {
            app.chat.push(ChatLine {
                sender: Sender::User,
                text: format!("Question {index}"),
                tool: None,
                rendered: None,
            });
            app.apply_agent_event(&text_message(&format!("m{index}"), markdown));
        }
        for name in ["zen", "nord", "mono"] {
            theme::set_active(name).expect("built-in theme");
            for (width, height) in [(80, 24), (32, 12), (120, 30)] {
                drawn_chat_at(&app, width, height);
                assert_cached_chat_matches_fresh_render(&app, width, height);
            }
        }
        app.chat[1].text = "# Nouveau\n\nLe contenu a changé au même index.".to_string();
        assert_cached_chat_matches_fresh_render(&app, 80, 24);
    }

    #[test]
    fn cached_streaming_answer_tracks_new_text_and_drops_its_cursor_when_the_turn_ends() {
        let _theme = theme::test_guard();
        let mut app = App::new(None);
        app.begin_turn();
        app.turn_started = None;
        app.apply_agent_event(&text_message("m1", "**Réponse** 日本語"));
        let first = drawn_chat_at(&app, 32, 12);
        assert!(any_blade_glyph(&first));
        assert_cached_chat_matches_fresh_render(&app, 32, 12);

        app.apply_agent_event(&text_message(
            "m1",
            " avec une suite longue qui passe à la ligne.",
        ));
        let streamed = drawn_chat_at(&app, 32, 12);
        assert_ne!(first, streamed);
        assert!(any_blade_glyph(&streamed));
        assert_cached_chat_matches_fresh_render(&app, 32, 12);

        app.turn_active = false;
        let finished = drawn_chat_at(&app, 32, 12);
        assert!(!any_blade_glyph(&finished));
        assert_cached_chat_matches_fresh_render(&app, 32, 12);
    }

    #[test]
    #[ignore = "manual render timing; run with --ignored --nocapture"]
    fn measure_chat_render_cache() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        use std::time::Instant;

        let _theme = theme::test_guard();
        theme::set_active("zen").expect("built-in theme");
        let markdown = "## Résultat\n\n**Clair**, `simple`, 日本語.\n\n| Fichier | État |\n| --- | --- |\n| main.rs | prêt |\n\n```rust\nlet answer = 42;\n```\n\n- étape une\n- étape deux";
        for count in [32, 128] {
            let mut app = App::new(None);
            for index in 0..count {
                app.apply_agent_event(&text_message(&format!("m{index}"), markdown));
            }
            let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("test terminal");
            let mut elapsed = [std::time::Duration::ZERO; 2];
            for pass in 0..4 {
                for variant in [pass % 2, (pass + 1) % 2] {
                    app.chat_cache.borrow_mut().set_disabled(variant == 0);
                    terminal
                        .draw(|frame| draw_chat(frame, &app, frame.area()))
                        .expect("warm up");
                    let started = Instant::now();
                    for _ in 0..50 {
                        terminal
                            .draw(|frame| draw_chat(frame, &app, frame.area()))
                            .expect("render");
                    }
                    elapsed[variant] += started.elapsed();
                }
            }
            println!(
                "{count} answers, 80x24, 200 frames: no_cache={:.3} ms/frame, cache={:.3} ms/frame",
                elapsed[0].as_secs_f64() * 5.0,
                elapsed[1].as_secs_f64() * 5.0,
            );
        }
    }

    fn row_containing(buffer: &ratatui::buffer::Buffer, needle: &str) -> u16 {
        for y in 0..buffer.area.height {
            let row: String = (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol().chars().next().unwrap_or(' '))
                .collect();
            if row.contains(needle) {
                return y;
            }
        }
        panic!("aucune ligne du chat ne contient {needle:?}");
    }

    fn cell_starting_with(buffer: &ratatui::buffer::Buffer, row: u16, head: char) -> u16 {
        (0..buffer.area.width)
            .find(|&x| buffer[(x, row)].symbol().starts_with(head))
            .unwrap_or_else(|| panic!("aucune cellule de la ligne {row} ne commence par {head:?}"))
    }

    /// Couleur de la première cellule portant l'initiale de `needle`, dans la
    /// première ligne du chat dessiné qui contient `needle`.
    fn drawn_fg(app: &App, needle: &str) -> ratatui::style::Color {
        let buffer = drawn_chat(app);
        let row = row_containing(&buffer, needle);
        let head = needle.chars().next().expect("non-empty needle");
        buffer[(cell_starting_with(&buffer, row, head), row)].fg
    }

    /// Rectangle du texte de chat pour un buffer dessiné par [`drawn_chat`] —
    /// mêmes bordures et marges que [`draw_chat`].

    #[test]
    fn user_role_is_colored_while_query_and_answer_remain_neutral_without_a_band() {
        let _theme = theme::test_guard();
        for name in ["mono", "zen", "light"] {
            theme::set_active(name).unwrap();
            let mut app = App::new(None);
            app.push_user("bonjour");
            app.apply_agent_event(&text_message("m1", "réponse"));
            let buffer = drawn_chat(&app);
            let row = row_containing(&buffer, "bonjour");
            let role = cell_starting_with(&buffer, row, 'y');
            let body = cell_starting_with(&buffer, row, 'b');
            assert_eq!(buffer[(role, row)].fg, theme::user_color());
            assert_eq!(buffer[(body, row)].fg, theme::active().text);
            assert_eq!(buffer[(role, row)].bg, ratatui::style::Color::Reset);
            assert_eq!(buffer[(body, row)].bg, ratatui::style::Color::Reset);
        }
    }

    #[test]
    fn user_role_and_neutral_body_follow_theme_changes() {
        let _theme = theme::test_guard();
        let mut app = App::new(None);
        app.push_user("bonjour");
        for name in ["zen", "light", "mono"] {
            theme::set_active(name).unwrap();
            let buffer = drawn_chat(&app);
            let row = row_containing(&buffer, "bonjour");
            let x = cell_starting_with(&buffer, row, 'b');
            assert_eq!(buffer[(x, row)].fg, theme::active().text);
            assert_eq!(buffer[(x, row)].bg, ratatui::style::Color::Reset);
        }
    }

    #[test]
    fn a_rendered_system_line_follows_a_theme_change_after_the_fact() {
        let _theme = theme::test_guard();
        theme::set_active("zen").expect("zen is a built-in theme");
        let mut app = App::new(None);
        app.push_error("boom");
        let zen_alert = theme::accent_color();

        theme::set_active("nord").expect("nord is a built-in theme");

        let fg = drawn_fg(&app, "boom");
        assert_eq!(fg, theme::accent_color(), "l'erreur suit la palette active");
        assert_ne!(fg, zen_alert, "la palette du push ne doit rien figer");
    }

    /// Même contrat pour un bloc rapport aligné (`/cost`) — son titre est le
    /// span le plus visiblement teinté du bloc.
    #[test]
    fn a_cost_block_is_drawn_with_the_theme_active_at_draw_time() {
        use crate::tui::report;
        use kaji::session::{UsageAggregate, UsageWindows};

        let aggregate = |input: i64, output: i64| UsageAggregate {
            input_tokens: input,
            output_tokens: output,
            total_tokens: input + output,
            cost: None,
        };
        let windows = UsageWindows {
            session: aggregate(10, 2),
            last_5h: aggregate(100, 20),
            last_7d: aggregate(1_000, 200),
        };

        let _theme = theme::test_guard();
        theme::set_active("zen").expect("zen is a built-in theme");
        let mut app = App::new(None);
        app.push_system_lines(report::cost_table_lines(
            &windows, "ollama", "qwen", None, None,
        ));
        let zen_title = theme::gold_color();

        theme::set_active("gruvbox").expect("gruvbox is a built-in theme");

        let fg = drawn_fg(&app, "/cost");
        assert_eq!(fg, theme::gold_color(), "le titre suit la palette active");
        assert_ne!(fg, zen_title, "la palette du push ne doit rien figer");
    }

    #[test]
    fn blade_cursor_absent_once_turn_has_finished() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut app = App::new(None);
        app.begin_turn();
        app.apply_agent_event(&text_message("m1", "réponse"));
        app.finish_turn();

        let backend = TestBackend::new(40, 10);
        let mut terminal = Terminal::new(backend).expect("test backend terminal");
        terminal
            .draw(|frame| draw_chat(frame, &app, frame.area()))
            .expect("draw must succeed against a TestBackend");

        assert!(
            !any_blade_glyph(terminal.backend().buffer()),
            "no blade once the turn has ended"
        );
    }

    #[test]
    fn blade_cursor_absent_for_tool_line() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut app = App::new(None);
        app.begin_turn();
        let mut req = Message::assistant()
            .with_tool_request("t1", Ok(rmcp::model::CallToolRequestParams::new("shell")));
        req.id = Some("m1".to_string());
        app.apply_agent_event(&AgentEvent::Message(req));

        let backend = TestBackend::new(40, 10);
        let mut terminal = Terminal::new(backend).expect("test backend terminal");
        terminal
            .draw(|frame| draw_chat(frame, &app, frame.area()))
            .expect("draw must succeed against a TestBackend");

        assert!(
            !any_blade_glyph(terminal.backend().buffer()),
            "tool lines never carry the blade"
        );
    }

    #[test]
    fn blade_cursor_absent_for_thinking_line() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut app = App::new(None);
        app.begin_turn();
        app.show_thinking = true;
        app.apply_agent_event(&thinking_message("m1", "raisonnement"));

        let backend = TestBackend::new(40, 10);
        let mut terminal = Terminal::new(backend).expect("test backend terminal");
        terminal
            .draw(|frame| draw_chat(frame, &app, frame.area()))
            .expect("draw must succeed against a TestBackend");

        assert!(
            !any_blade_glyph(terminal.backend().buffer()),
            "thinking lines never carry the blade"
        );
    }

    #[test]
    fn blade_cursor_absent_for_system_line() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut app = App::new(None);
        app.begin_turn();
        app.push_system("intro");

        let backend = TestBackend::new(40, 10);
        let mut terminal = Terminal::new(backend).expect("test backend terminal");
        terminal
            .draw(|frame| draw_chat(frame, &app, frame.area()))
            .expect("draw must succeed against a TestBackend");

        assert!(
            !any_blade_glyph(terminal.backend().buffer()),
            "system lines never carry the blade"
        );
    }

    /// `draw_chat` is the only place that measures where each user turn
    /// starts (in wrapped-row coordinates) — Ctrl+↑/↓ (`App::jump_prev_turn`
    /// / `jump_next_turn`) reads `app.user_turn_rows` and has no other way
    /// to learn these offsets. Asserts the exact offsets (not just their
    /// order) with a first message long enough to genuinely wrap across
    /// several rows at the TestBackend's width, so a regression that
    /// undercounts wrapped rows (the char-count/width bug this replaced)
    /// would move these numbers, not just their relative order.
    #[test]
    fn draw_chat_records_a_row_offset_for_every_user_turn() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut app = App::new(None);
        app.push_system("intro");
        app.push_user(&"m".repeat(80));
        for i in 0..5 {
            app.push_system(&format!("filler {i}"));
        }
        app.push_user("second message");

        let backend = TestBackend::new(80, 10);
        let mut terminal = Terminal::new(backend).expect("test backend terminal");
        terminal
            .draw(|frame| draw(frame, &app))
            .expect("draw must succeed against a TestBackend");

        let rows = app.user_turn_rows.borrow();
        assert_eq!(rows.len(), 2, "one row offset per user turn");
        // Golden values measured against ratatui's real WordWrapper output
        // (chat width 76 for an 80-column TestBackend — see
        // `chat_content_rect`) — not recomputed via `line_wrapped_rows`
        // here, so the assertion can't pass by construction. Row math:
        // "intro" (1) + blank (1) = 2 → first offset. The 80-`m` message
        // (with the 7-cell `vous ▸ ` prefix) wraps across 3 rows + its
        // blank (4), then 5 filler lines at 2 rows each (content + blank,
        // 10) → 2 + 4 + 10 = 16, the second offset.
        assert_eq!(rows[0], 2);
        assert_eq!(rows[1], 16);
    }

    #[test]
    fn draw_chat_clears_stale_user_turn_rows_when_no_user_lines_remain() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut app = App::new(None);
        app.user_turn_rows.borrow_mut().push(7);
        app.push_system("only system output this draw");

        let backend = TestBackend::new(80, 10);
        let mut terminal = Terminal::new(backend).expect("test backend terminal");
        terminal
            .draw(|frame| draw(frame, &app))
            .expect("draw must succeed against a TestBackend");

        assert!(app.user_turn_rows.borrow().is_empty());
    }

    /// Regression: the width clamp used to apply `.max(20)` *after*
    /// `.min(available)`, so the floor could win over the ceiling — on a
    /// narrow column (e.g. the left side of the 72/28 SPEC-panel split on a
    /// small terminal) the palette was drawn wider than the space actually
    /// available and spilled past its own `input_area` into neighboring UI.
    /// `input_area` here is computed with the exact same `Layout` calls
    /// `draw()` uses for a 24x12 terminal with the SPEC panel visible (left
    /// column narrows to 17 columns), so the assertion can't pass by
    /// construction. `draw_palette` is driven directly (not the full
    /// `draw()`) because the SPEC panel is rendered *after* the palette in
    /// `draw()` and would silently paint over any overflow into its own
    /// column, masking the very bug this test targets.
    #[test]
    fn palette_does_not_panic_nor_overflow_on_a_narrow_terminal() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut app = App::new(None);
        for c in "/s".chars() {
            app.on_event(&key(KeyCode::Char(c)));
        }

        let root = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(1), Constraint::Min(0)])
            .split(Rect::new(0, 0, 24, 12));
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(72), Constraint::Percentage(28)])
            .split(root[1]);
        let left = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(3), Constraint::Length(5)])
            .split(cols[0]);
        let input_area = left[1];

        let backend = TestBackend::new(24, 12);
        let mut terminal = Terminal::new(backend).expect("test backend terminal");
        terminal
            .draw(|f| draw_palette(f, &app, input_area))
            .expect("draw_palette must not panic on a narrow input_area");

        let buffer = terminal.backend().buffer();
        let boundary = input_area.x + input_area.width - 1;
        for y in 0..buffer.area.height {
            for x in (boundary + 1)..buffer.area.width {
                assert_eq!(
                    buffer[(x, y)].symbol(),
                    " ",
                    "palette cell at ({x},{y}) spills past input_area's right edge (boundary {boundary})"
                );
            }
        }

        // Full-pipeline sanity check: the exact scenario the fix targets
        // (SPEC panel visible on a 24x12 terminal) must never panic ratatui.
        let mut full_app = App::new(None);
        full_app.toggle_spec_panel();
        for c in "/s".chars() {
            full_app.on_event(&key(KeyCode::Char(c)));
        }
        let backend = TestBackend::new(24, 12);
        let mut terminal = Terminal::new(backend).expect("test backend terminal");
        terminal
            .draw(|f| draw(f, &full_app))
            .expect("draw() must not panic on a narrow terminal with the SPEC panel visible");
    }

    /// Anti-masquage — tabs (push content out of the box) and ESC (kills
    /// ANSI sequences at the source) must become visible control pictures;
    /// the raw bytes must never survive into what the approver reads.
    #[test]
    fn sanitize_reveals_tabs_and_controls() {
        let hostile = "echo ok\t\x1b[2K && rm -rf /";
        let sanitized = sanitize_for_display(hostile);

        assert!(
            sanitized.contains('␉'),
            "tab must surface as a visible control picture, got: {sanitized:?}"
        );
        assert!(
            sanitized.contains('␛'),
            "ESC must surface as a visible control picture, got: {sanitized:?}"
        );
        assert!(!sanitized.contains('\t'), "raw tab must not survive");
        assert!(!sanitized.contains('\x1b'), "raw ESC must not survive");
    }

    /// Zero-width chars (invisible padding/joiners) and bidi overrides
    /// (visual reordering) are the other two masking primitives from the
    /// Claude Code 2.1.223 bypass set — both must leave a visible trace.
    #[test]
    fn sanitize_reveals_zero_width_and_bidi() {
        let hostile = "rm\u{200B} -rf\u{202E} /tmp";
        let sanitized = sanitize_for_display(hostile);

        assert!(
            sanitized.contains('·'),
            "zero-width space must surface as a visible marker, got: {sanitized:?}"
        );
        assert!(
            sanitized.contains("‹bidi›"),
            "RLO bidi override must surface as a visible marker, got: {sanitized:?}"
        );
        assert!(
            !sanitized.contains('\u{200B}'),
            "raw zero-width space must not survive"
        );
        assert!(
            !sanitized.contains('\u{202E}'),
            "raw RLO override must not survive"
        );
    }

    /// The helper must be a no-op for legitimate text — plain ASCII
    /// commands and non-Latin scripts (CJK here) pass through byte-for-byte
    /// identical, or this would break every ordinary approval prompt.
    #[test]
    fn sanitize_leaves_legitimate_text_untouched() {
        assert_eq!(
            sanitize_for_display("cargo test -p kaji-cli"),
            "cargo test -p kaji-cli"
        );
        assert_eq!(sanitize_for_display("鍛冶"), "鍛冶");
    }

    /// End-to-end: a hostile tool confirmation (tab + zero-width space in
    /// the params/prompt) must render with visible markers in the actual
    /// modal buffer — not just in the pure helper. This is what an approver
    /// would actually see on screen.
    #[test]
    fn approval_modal_renders_hostile_command_with_visible_markers() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut app = App::new(None);
        let hostile_prompt = "Exécuter `echo ok\t\u{200B}rm -rf /`\u{202E} ?".to_string();
        let msg = Message::assistant().with_action_required(
            "req-hostile".to_string(),
            "shell".to_string(),
            Default::default(),
            Some(hostile_prompt),
        );
        app.apply_agent_event(&AgentEvent::Message(msg));
        assert!(
            app.tool_approval.is_some(),
            "test setup: modal must be open"
        );

        let backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).expect("test backend terminal");
        terminal
            .draw(|f| draw(f, &app))
            .expect("draw must succeed against a TestBackend");
        let content = buffer_as_string(terminal.backend().buffer());

        assert!(
            content.contains('␉'),
            "rendered modal must reveal the tab, got:\n{content}"
        );
        assert!(
            content.contains('·'),
            "rendered modal must reveal the zero-width space, got:\n{content}"
        );
        assert!(
            content.contains("‹bidi›"),
            "rendered modal must reveal the bidi override, got:\n{content}"
        );
        assert!(
            !content.contains('\t'),
            "raw tab must never reach the rendered buffer"
        );
    }

    /// `Paragraph` silently clips content past its rendered height — proven
    /// by `approval_modal_renders_hostile_command_with_visible_markers`'s
    /// pre-fix buffer dump above (a hostile string's tail vanished with no
    /// on-screen indication). A long prompt must instead surface an
    /// explicit `… (+N car.)` marker so the approver knows text was cut,
    /// rather than unknowingly approving a truncated view of the command.
    #[test]
    fn approval_modal_marks_truncation_explicitly_instead_of_clipping_silently() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut app = App::new(None);
        let long_prompt = format!("rm -rf {}", "x".repeat(2000));
        let msg = Message::assistant().with_action_required(
            "req-long".to_string(),
            "shell".to_string(),
            Default::default(),
            Some(long_prompt),
        );
        app.apply_agent_event(&AgentEvent::Message(msg));
        assert!(
            app.tool_approval.is_some(),
            "test setup: modal must be open"
        );

        let backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).expect("test backend terminal");
        terminal
            .draw(|f| draw(f, &app))
            .expect("draw must succeed against a TestBackend");
        let content = buffer_as_string(terminal.backend().buffer());

        assert!(
            content.contains("chars)"),
            "an overflowing prompt must carry an explicit truncation marker, got:\n{content}"
        );
    }

    fn approval_app(tool_name: &str, arguments: rmcp::model::JsonObject) -> App {
        let mut app = App::new(None);
        let msg = Message::assistant().with_action_required(
            "req-render".to_string(),
            tool_name.to_string(),
            arguments,
            None,
        );
        app.apply_agent_event(&AgentEvent::Message(msg));
        assert!(
            app.tool_approval.is_some(),
            "test setup: modal must be open"
        );
        app
    }

    fn render_approval_at(
        tool_name: &str,
        arguments: rmcp::model::JsonObject,
        size: (u16, u16),
    ) -> String {
        rendered(&approval_app(tool_name, arguments), size.0, size.1)
    }

    fn render_approval(tool_name: &str, arguments: rmcp::model::JsonObject) -> String {
        render_approval_at(tool_name, arguments, (100, 30))
    }

    /// The dialog's own rows: from its top border to its bottom border.
    fn approval_box(content: &str) -> String {
        let rows: Vec<&str> = content.lines().collect();
        let top = rows
            .iter()
            .position(|row| row.contains("Allow "))
            .expect("the dialog title");
        let bottom = (top + 1..rows.len())
            .find(|&y| rows[y].contains('╰'))
            .expect("the dialog bottom border");
        rows[top..=bottom].join("\n")
    }

    #[test]
    fn approval_names_the_shell_grant_without_opening_details() {
        for size in [(80, 24), (40, 24)] {
            let content = render_approval_at(
                "shell",
                rmcp::object!({ "command": "echo KAJI_PREVIEW_OK" }),
                size,
            );
            assert!(content.contains("KAJI_PREVIEW_OK"), "{size:?}:\n{content}");
            assert!(content.contains("deny"), "{size:?}:\n{content}");
            assert!(content.contains("always"), "{size:?}:\n{content}");
        }
    }

    /// The answers are a visible list that says what each one grants, read
    /// from the rule the core would store, before any key is pressed.
    #[test]
    fn approval_lists_every_answer_with_what_it_grants() {
        let content = render_approval(
            "shell",
            rmcp::object!({ "command": "cargo test -p kaji-cli" }),
        );
        for expected in [
            "Allow shell?",
            "$ cargo test -p kaji-cli",
            "y     Yes, this time",
            "s     Yes, for this session: shell cargo test *",
            "a     Yes, always, in every project (saved): shell cargo test *",
            "n/Esc No",
            "e     No, and tell the model why…",
            "Esc deny",
        ] {
            assert!(
                content.contains(expected),
                "dialog must show {expected:?}, got:\n{content}"
            );
        }
        assert!(
            !content.contains('▸'),
            "no answer is preselected, got:\n{content}"
        );
    }

    #[test]
    fn approval_shows_the_whole_shell_command_by_default() {
        let content = render_approval(
            "shell",
            rmcp::object!({ "command": "rm -rf /tmp/kaji-scratch" }),
        );
        assert!(
            content.contains("$ rm -rf /tmp/kaji-scratch"),
            "got:\n{content}"
        );
        assert!(content.contains("Tab raw arguments"), "got:\n{content}");
    }

    #[test]
    fn approval_shows_an_edit_as_a_diff_with_its_path_and_counts() {
        let content = render_approval(
            "developer__edit",
            rmcp::object!({ "path": "a.rs", "before": "let a = 1;\nkeep", "after": "let a = 2;\nkeep" }),
        );
        assert!(
            content.contains("edit a.rs · +1 −1 lines"),
            "got:\n{content}"
        );
        assert!(content.contains("-let a = 1;"), "got:\n{content}");
        assert!(content.contains("+let a = 2;"), "got:\n{content}");
    }

    #[test]
    fn approval_names_the_process_an_input_goes_to() {
        let mut app = App::new(None);
        app.procs.rows =
            vec![kaji::agents::platform_extensions::developer::process::ProcessSnapshot {
            id: "p1".to_string(),
            command: "python3 -i".to_string(),
            pid: 4242,
            status: kaji::agents::platform_extensions::developer::process::ProcessStatus::Running,
            age: std::time::Duration::from_secs(3),
            last_line: None,
            exit_reported: false,
        }];
        let msg = Message::assistant().with_action_required(
            "req-input".to_string(),
            "process".to_string(),
            rmcp::object!({ "action": "input", "id": "p1", "text": "import os\n" }),
            None,
        );
        app.apply_agent_event(&AgentEvent::Message(msg));

        let content = rendered(&app, 80, 24);
        assert!(content.contains("Allow input to p1?"), "got:\n{content}");
        assert!(
            content.contains("background process p1: python3 -i · running"),
            "got:\n{content}"
        );
        assert!(content.contains("stdin ← import os"), "got:\n{content}");
        assert!(
            content.contains("for this session: every process call"),
            "got:\n{content}"
        );
    }

    #[test]
    fn approval_of_another_tool_pretty_prints_its_arguments() {
        let content = render_approval("other__tool", rmcp::object!({ "depth": 3 }));
        assert!(content.contains("\"depth\": 3"), "got:\n{content}");
        assert!(
            content.contains("Arguments of other__tool"),
            "got:\n{content}"
        );
    }

    /// The panel carries the same anti-masquage contract as the prompt above
    /// it: a hostile command must not be able to hide half of itself behind a
    /// control character, and a command longer than the dialog says how much
    /// is below.
    #[test]
    fn approval_sanitizes_the_call_and_marks_what_is_below() {
        let content = render_approval(
            "shell",
            rmcp::object!({ "command": "echo ok\t\u{200B}rm -rf /\u{202E}" }),
        );
        assert!(content.contains('␉'), "got:\n{content}");
        assert!(content.contains("‹bidi›"), "got:\n{content}");
        assert!(!content.contains('\t'), "got:\n{content}");

        let mut app = approval_app(
            "shell",
            rmcp::object!({ "command": format!("rm -rf {}", "x".repeat(4000)) }),
        );
        let content = rendered(&app, 80, 24);
        assert!(content.contains("more lines · PgDn"), "got:\n{content}");
        assert!(content.contains("PgUp PgDn scroll"), "got:\n{content}");
        assert!(
            content.contains("for this session: the rule shown above"),
            "a rule too long for the list is written out with the call, got:\n{content}"
        );

        app.approval_guard = std::time::Duration::ZERO;
        for _ in 0..100 {
            app.on_event(&key(KeyCode::PageDown));
        }
        let content = rendered(&app, 80, 24);
        assert!(content.contains("lines above · PgUp"), "got:\n{content}");
        assert!(!content.contains("more lines ·"), "got:\n{content}");
    }

    /// A terminal too small to show the call says so and how to leave; it
    /// never panics.
    #[test]
    fn approval_on_a_terminal_too_small_to_hold_it_says_so() {
        for size in [(12u16, 4u16), (20, 6), (40, 8)] {
            let content = render_approval_at(
                "developer__edit",
                rmcp::object!({ "path": "a.rs", "before": "a", "after": "b" }),
                size,
            );
            if size.0 >= 20 {
                assert!(content.contains("n/Esc deny"), "{size:?}:\n{content}");
            }
            if size.0 >= 40 {
                assert!(
                    content.to_lowercase().contains("too small"),
                    "{size:?}:\n{content}"
                );
            }
        }
    }

    /// At every supported size the dialog keeps its title, every answer and
    /// its key hints on screen, inside the terminal.
    #[test]
    fn approval_holds_at_60_80_and_120_columns() {
        let cases: Vec<(&str, rmcp::model::JsonObject)> = vec![
            (
                "shell",
                rmcp::object!({ "command": "cargo test -p kaji-cli -- --nocapture" }),
            ),
            (
                "developer__edit",
                rmcp::object!({ "path": "src/lib.rs", "before": "a\nb\nc", "after": "a\nB\nc\nd" }),
            ),
            (
                "write",
                rmcp::object!({ "path": "/nonexistent/kaji/new.txt", "content": "hello\nworld" }),
            ),
            (
                "gitlab_write",
                rmcp::object!({ "op": "resolve", "issue": 3 }),
            ),
        ];
        for (width, height) in [(60u16, 20u16), (80, 24), (120, 40)] {
            for (tool, arguments) in &cases {
                let app = approval_app(tool, arguments.clone());
                let content = rendered(&app, width, height);
                let dialog = approval_box(&content);
                for needle in ["Yes, this time", "No, and tell the model why", "Esc deny"] {
                    assert!(
                        dialog.contains(needle),
                        "{tool} {width}x{height}: {needle} missing\n{content}"
                    );
                }
                let grants = app.tool_approval.as_ref().unwrap().offers_grants();
                assert_eq!(dialog.contains("Yes, always"), grants, "{tool}\n{content}");
            }
        }
    }

    /// The literal dialogs quoted in the change report.
    #[test]
    fn approval_screens_at_80_columns() {
        let shell = approval_box(&render_approval_at(
            "shell",
            rmcp::object!({ "command": "cargo test -p kaji-cli -- --nocapture" }),
            (80, 24),
        ));
        let edit = approval_box(&render_approval_at(
            "developer__edit",
            rmcp::object!({
                "path": "src/lib.rs",
                "before": "fn answer() -> u32 {\n    41\n}",
                "after": "fn answer() -> u32 {\n    42\n}"
            }),
            (80, 24),
        ));
        println!("SHELL-80\n{shell}\nEDIT-80\n{edit}");
        assert!(
            shell.contains("$ cargo test -p kaji-cli -- --nocapture"),
            "{shell}"
        );
        assert!(edit.contains("+    42"), "{edit}");
    }

    /// The mode badge moved to the status bar with task 15 — the header must
    /// not carry it twice — and became a seal with the « hanko & forge » bar.
    #[test]
    fn the_status_bar_carries_the_current_mode_and_the_header_no_longer_does() {
        let mut app = App::new(None);
        app.kaji_mode = kaji::config::KajiMode::SmartApprove;

        let content = rendered(&app, 100, 10);
        let mut rows = content.lines();
        let header = rows.next().expect("ligne de header");
        let bar = rows.nth_back(1).expect("project status bar");

        assert!(bar.contains("智"), "got:\n{content}");
        assert!(bar.contains("smart"), "got:\n{content}");
        assert!(!header.contains("智"), "got:\n{content}");
        assert!(!header.contains("smart"), "got:\n{content}");
    }

    /// The telemetry lives on the bar alone since the « hanko & forge » task:
    /// the header keeps the session and the goal.
    #[test]
    fn the_telemetry_left_the_header_for_the_status_bar() {
        let mut app = App::new(None);
        app.header = "abcdef".to_string();
        app.model = "claude-fable-5".to_string();
        app.cost_total = Some(0.42);

        let content = rendered(&app, 120, 10);
        let mut rows = content.lines();
        let header = rows.next().expect("ligne de header");
        let bar = rows.next_back().expect("status bar");

        assert!(header.contains("abcdef"), "got:\n{content}");
        for gone in ["↑", "$", "claude-fable-5"] {
            assert!(!header.contains(gone), "{gone} : got:\n{content}");
        }
        assert!(bar.contains("claude-fable-5"), "got:\n{content}");
        assert!(bar.contains("$0.42"), "got:\n{content}");
    }

    #[test]
    fn the_status_bar_shows_the_working_directory_and_the_repository_state() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = App::new(None);
        app.set_working_dir(dir.path().to_path_buf());
        app.git_status = Some(crate::tui::gitstatus::GitStatus {
            branch: "feat/kaji-init".to_string(),
            modified: 2,
            ..crate::tui::gitstatus::GitStatus::default()
        });

        let content = rendered(&app, 120, 10);
        let bar = content.lines().nth_back(1).expect("project status bar");

        assert!(bar.contains(theme::DIR_GLYPH), "got:\n{content}");
        assert!(bar.contains("feat/kaji-init"), "got:\n{content}");
        assert!(bar.contains("✚2"), "got:\n{content}");
        assert!(
            bar.contains(crate::tui::app::kaji_mode_seal(app.kaji_mode)),
            "got:\n{content}"
        );
        assert!(
            !content.lines().next().expect("header").contains('±'),
            "le header a rendu l'état git à la barre, got:\n{content}"
        );
    }

    #[test]
    fn the_header_carries_the_live_goal_but_drops_it_once_finished() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut app = App::new(None);
        app.goal_set("les tests passent", 10);

        let badge = goal_badge(&app).expect("un but actif a un bandeau");
        assert!(badge.contains("目標"), "{badge}");
        assert!(badge.contains("les tests passent"), "{badge}");
        assert!(badge.contains("it 1/10"), "{badge}");
        assert!(badge.contains("working"), "{badge}");

        let backend = TestBackend::new(120, 10);
        let mut terminal = Terminal::new(backend).expect("test backend terminal");
        terminal
            .draw(|f| draw(f, &app))
            .expect("draw must succeed against a TestBackend");
        let content = buffer_as_string(terminal.backend().buffer());
        assert!(content.contains("les tests passent"), "got:\n{content}");

        app.goal_clear();
        assert!(
            goal_badge(&app).is_none(),
            "un but terminé libère le header"
        );
    }

    #[test]
    fn the_goal_badge_bounds_and_sanitizes_the_condition() {
        let mut app = App::new(None);
        app.goal_set(&format!("{}\n\u{1b}malicious", "x".repeat(60)), 10);

        let badge = goal_badge(&app).expect("un but actif a un bandeau");

        assert!(!badge.contains('\n'), "{badge}");
        assert!(!badge.contains('\u{1b}'), "{badge}");
        assert!(badge.chars().count() < 60, "{badge}");
    }

    /// Vingt-huit kanji valent cinquante-six cellules : un bandeau borné en
    /// `chars()` doublait de largeur sur une condition japonaise et poussait
    /// la session hors du header.
    #[test]
    fn the_goal_badge_bounds_the_condition_in_cells_not_chars() {
        let mut app = App::new(None);
        app.goal_set(&"目".repeat(40), 10);

        let badge = goal_badge(&app).expect("un but actif a un bandeau");

        let condition = badge
            .split(" · ")
            .find_map(|part| part.strip_prefix("目標 "))
            .expect("le bandeau nomme sa condition");
        assert!(
            gitstatus::display_width(condition) <= GOAL_BADGE_CONDITION_CELLS,
            "{condition:?} fait {} cellules",
            gitstatus::display_width(condition)
        );
        assert!(condition.contains('…'), "la coupe se dit : {condition:?}");
    }

    /// Le préfixe se borne en cellules : compter en chars gardait deux fois
    /// trop de CJK à parcourir et, à l'inverse, coupait un texte dense en
    /// marques de largeur nulle avant que le `Paragraph` ait eu à le faire.
    #[test]
    fn the_modal_prefix_is_bounded_in_cells() {
        let cjk = "監".repeat(50);
        let prefix: String = prefix_within_cells(&cjk, 20).into_iter().collect();
        assert_eq!(gitstatus::display_width(&prefix), 20, "{prefix:?}");

        let combining = "e\u{0301}".repeat(50);
        let prefix: String = prefix_within_cells(&combining, 20).into_iter().collect();
        assert_eq!(
            gitstatus::display_width(&prefix),
            20,
            "une marque de largeur nulle ne consomme pas de cellule : {prefix:?}"
        );
        assert!(
            prefix.chars().count() > 20,
            "elle consomme pourtant des chars : {}",
            prefix.chars().count()
        );
    }

    /// Ce que le modal peint doit tenir dans les lignes qu'on lui donne, quel
    /// que soit le script — c'est le contrat anti-masquage.
    #[test]
    fn a_clipped_modal_body_fits_its_rows_whatever_the_script() {
        for text in ["監査".repeat(400), "👩‍🚀".repeat(200), "x".repeat(800)] {
            let clipped = truncate_for_modal(&text, 40, 6, true);
            assert!(
                modal_wrapped_rows(&clipped, 40, true) <= 6,
                "{} lignes pour six",
                modal_wrapped_rows(&clipped, 40, true)
            );
            assert!(clipped.contains("chars)"), "la coupe se dit : {clipped:?}");
        }
    }

    fn rendered(app: &App, width: u16, height: u16) -> String {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).expect("test backend terminal");
        terminal
            .draw(|frame| draw(frame, app))
            .expect("draw must succeed against a TestBackend");
        buffer_as_string(terminal.backend().buffer())
    }

    /// An App rooted on a tempdir holding one file, index already delivered.
    fn app_on_a_project(file: &str, content: &str) -> (App, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(file), content).unwrap();
        let mut app = App::new(None);
        app.set_working_dir(dir.path().to_path_buf());
        app.on_mention_index_ready(crate::tui::mentions::MentionIndex::build(
            dir.path().to_path_buf(),
        ));
        (app, dir)
    }

    #[test]
    fn the_finder_overlay_lists_matches_with_its_key_hints() {
        let (mut app, _dir) = app_on_a_project("README.md", "x");
        app.open_finder();

        let content = rendered(&app, 80, 20);

        assert!(content.contains("files"), "got:\n{content}");
        assert!(content.contains("README.md"), "got:\n{content}");
        assert!(content.contains("Tab attach @"), "got:\n{content}");
        assert!(content.contains("▸"), "marqueur de sélection visible");
    }

    #[test]
    fn the_theme_picker_lists_every_palette_and_marks_the_active_one() {
        let _theme = theme::test_guard();
        theme::set_active("nord").expect("nord is a built-in theme");
        let mut app = App::new(None);
        app.open_theme_picker();

        let content = rendered(&app, 80, 20);

        assert!(content.contains("theme"), "got:\n{content}");
        for palette in &theme::THEMES {
            assert!(
                content.contains(palette.name),
                "{} manquant, got:\n{content}",
                palette.name
            );
        }
        assert!(content.contains("nord (current)"), "got:\n{content}");
        assert!(content.contains("▸ nord"), "sélection sur l'actif");
        assert!(content.contains("Enter confirm"), "got:\n{content}");
    }

    fn overlay_rows(screen: &str) -> Vec<String> {
        screen
            .lines()
            .filter(|line| matches!(line.chars().nth(2), Some('╭' | '│' | '╰')))
            .map(|line| line.chars().skip(2).take(76).collect::<String>())
            .collect()
    }

    fn sample_processes(
    ) -> Vec<kaji::agents::platform_extensions::developer::process::ProcessSnapshot> {
        use kaji::agents::platform_extensions::developer::process::{
            Exit, ProcessSnapshot, ProcessStatus, StopOrigin,
        };
        let process = |id: &str, status, command: &str, last: Option<&str>| ProcessSnapshot {
            id: id.to_string(),
            command: command.to_string(),
            pid: 4242,
            status,
            age: std::time::Duration::from_secs(125),
            last_line: last.map(str::to_string),
            exit_reported: true,
        };
        vec![
            process(
                "p1",
                ProcessStatus::Running,
                "npm run dev -- --host 127.0.0.1 --port 5173",
                Some("GET /api/3 200"),
            ),
            process(
                "p2",
                ProcessStatus::Exited {
                    exit: Exit::Code(101),
                    stopped_by: None,
                },
                "cargo test --workspace",
                Some("test result: FAILED. 3 passed; 1 failed"),
            ),
            process(
                "p3",
                ProcessStatus::Exited {
                    exit: Exit::Signal(15),
                    stopped_by: Some(StopOrigin::User),
                },
                "python3 -m http.server 8000",
                None,
            ),
        ]
    }

    const PROCESS_LIST_80: &str = "\
╭ background processes ────────────────────────────────────────────────────╮
│▸ p1   running     2m05s  npm run dev -- --host 127.0.0.1 --port 5173     │
│      GET /api/3 200                                                      │
│  p2   exited 101  2m05s  cargo test --workspace                          │
│      test result: FAILED. 3 passed; 1 failed                             │
│  p3   stopped     2m05s  python3 -m http.server 8000                     │
│      (no output yet)                                                     │
╰ ↑↓ select · Enter output · x stop · Esc close ───────────────────────────╯";

    const PROCESS_TAIL_80: &str = "\
╭ p1 · running · npm run dev -- --host 127.0.0.1 --port 5173 ──────────────╮
│VITE v5.4.2  ready in 812 ms                                              │
│GET /api/1 200                                                            │
│GET /api/3 200                                                            │
│                                                                          │
│                                                                          │
│                                                                          │
│                                                                          │
│                                                                          │
╰ stop p1? y: stop it · other key: keep it ────────────────────────────────╯";

    #[test]
    fn the_process_list_and_tail_at_80_columns() {
        let _theme = theme::test_guard();
        let mut app = App::new(None);
        app.set_working_dir(std::path::PathBuf::from("/p"));
        app.procs.apply_snapshot(sample_processes());
        app.open_procs();
        let list = overlay_rows(&rendered(&app, 80, 16)).join("\n");
        assert_eq!(list, PROCESS_LIST_80, "got:\n{list}");

        app.on_event(&key(KeyCode::Enter));
        app.procs.apply_output(
            "p1",
            kaji::agents::platform_extensions::developer::process::ProcessOutput {
                first: 0,
                end: 3,
                dropped: 0,
                lines: vec![
                    "VITE v5.4.2  ready in 812 ms".to_string(),
                    "GET /api/1 200".to_string(),
                    "GET /api/3 200".to_string(),
                ],
            },
        );
        app.on_event(&key(KeyCode::Char('x')));
        let screen = rendered(&app, 80, 12);
        let tail = overlay_rows(&screen).join("\n");
        assert_eq!(tail, PROCESS_TAIL_80, "got:\n{screen}");
        assert!(
            screen.lines().nth(10).is_some_and(|row| {
                row.contains(" stop p1? y: stop it · other key: keep it ─")
                    && row.trim_end().ends_with("──╯")
            }),
            "the question sits in the bottom border, like every footer: {screen}"
        );
    }

    #[test]
    fn the_process_overlays_fit_60_columns() {
        let _theme = theme::test_guard();
        let mut app = App::new(None);
        app.procs.apply_snapshot(sample_processes());
        app.open_procs();
        let list = rendered(&app, 60, 16);
        assert!(
            list.contains("▸ p1   running     2m05s  npm run dev -- --host 127.0…"),
            "got:\n{list}"
        );
        assert!(
            list.contains("↑↓ select · Enter output · x stop · Esc close"),
            "got:\n{list}"
        );
        app.on_event(&key(KeyCode::Enter));
        let tail = rendered(&app, 60, 12);
        assert!(tail.contains(" p1 · running · npm run dev"), "got:\n{tail}");
        assert!(tail.contains("(no output yet)"), "got:\n{tail}");
        assert!(
            tail.contains("End follow · x stop · Esc back"),
            "got:\n{tail}"
        );
    }

    #[test]
    fn the_editor_picker_lists_what_was_detected_and_the_environment() {
        let _theme = theme::test_guard();
        let mut app = App::new(None);
        app.editors = crate::tui::editors::EditorState {
            detected: crate::tui::editors::EDITORS
                .iter()
                .filter(|spec| matches!(spec.id, "nvim" | "emacs"))
                .collect(),
            visual: Some("nvim".to_string()),
            ..Default::default()
        };
        app.open_editor_picker();

        let content = rendered(&app, 80, 20);

        assert!(content.contains("editor"), "got:\n{content}");
        assert!(content.contains("nvim"), "got:\n{content}");
        assert!(
            content.contains("▸ (env)"),
            "$VISUAL l'emporte sans KAJI_EDITOR, got:\n{content}"
        );
        assert!(
            content.contains("emacs  emacs -nw"),
            "la commande complète quand elle diffère de l'id, got:\n{content}"
        );
        assert!(content.contains("(env)"), "got:\n{content}");
        assert!(
            content.contains("$VISUAL = nvim (current)"),
            "got:\n{content}"
        );
        assert!(content.contains("Enter select"), "got:\n{content}");
    }

    #[test]
    fn the_viewer_takes_the_spec_slot_and_hands_it_back_on_close() {
        let (mut app, _dir) = app_on_a_project("a.rs", "fn main() {}\n");
        app.toggle_spec_panel();
        assert!(app.spec_panel_visible());
        assert!(rendered(&app, 100, 20).contains("SPEC"));

        app.open_viewer("a.rs");

        app.complete_viewer_load();
        let content = rendered(&app, 100, 20);
        assert!(content.contains("a.rs"), "got:\n{content}");
        assert!(content.contains("fn main()"), "got:\n{content}");
        assert!(
            content.contains("j/k scroll · e edit · r reload"),
            "got:\n{content}"
        );
        assert!(
            !content.contains("SPEC"),
            "le lecteur occupe la colonne du volet SPEC, got:\n{content}"
        );

        app.close_viewer();
        assert!(
            rendered(&app, 100, 20).contains("SPEC"),
            "le volet SPEC revient à la fermeture"
        );
    }

    #[test]
    fn the_viewer_numbers_its_lines_and_scrolls_to_the_offset() {
        let file: String = (1..=60).map(|i| format!("ligne{i}\n")).collect();
        let (mut app, _dir) = app_on_a_project("n.txt", &file);
        app.open_viewer("n.txt");
        app.complete_viewer_load();
        assert!(rendered(&app, 100, 20).contains(" 1 ligne1"));

        app.viewer.as_mut().unwrap().scroll = 40;
        let content = rendered(&app, 100, 20);
        assert!(content.contains("41 ligne41"), "got:\n{content}");
        assert!(
            !content.contains(" 1 ligne1"),
            "la première ligne est passée au-dessus, got:\n{content}"
        );
        assert!(content.contains("L41-"), "got:\n{content}");
    }

    #[test]
    fn viewer_width_keeps_a_floor_for_both_columns() {
        assert_eq!(viewer_width(120, false), 54);
        assert_eq!(viewer_width(60, false), 40, "plancher de 40 colonnes");
        assert_eq!(viewer_width(50, false), 30, "le chat garde ses 20 colonnes");
    }

    #[test]
    fn layout_widths_follow_the_agreed_table() {
        let cases = [
            (200u16, 40u16, 64u16, 96u16),
            (120, 26, 40, 54),
            (100, 24, 40, 36),
            (80, 0, 40, 40),
        ];
        for (total, expected_explorer, expected_viewer, expected_chat) in cases {
            let viewer = viewer_width(total, true);
            let explorer = explorer_width(total, viewer);
            let chat = total - explorer - viewer;
            assert_eq!(viewer, expected_viewer, "lecteur @ {total}");
            assert_eq!(explorer, expected_explorer, "explorateur @ {total}");
            assert_eq!(chat, expected_chat, "chat @ {total}");
        }

        assert_eq!(
            viewer_width(200, false),
            90,
            "45 % inchangé sans explorateur"
        );
    }

    #[test]
    fn chat_never_drops_below_its_floor_across_terminal_widths() {
        for total in 0..=400u16 {
            for explorer_open in [false, true] {
                let viewer = viewer_width(total, explorer_open);
                let explorer = if explorer_open {
                    explorer_width(total, viewer)
                } else {
                    0
                };
                let chat = total.saturating_sub(explorer).saturating_sub(viewer);
                assert!(
                    chat >= total.min(MIN_CHAT_WIDTH),
                    "chat={chat} plancher={} @ total={total}, explorer_open={explorer_open}",
                    total.min(MIN_CHAT_WIDTH)
                );
            }
        }
    }

    #[test]
    fn an_empty_file_renders_without_a_line_range_and_without_panicking() {
        let (mut app, _dir) = app_on_a_project("vide.txt", "");
        app.open_viewer("vide.txt");
        app.complete_viewer_load();
        assert!(app.viewer.as_ref().unwrap().lines.is_empty());
        let content = rendered(&app, 100, 20);
        assert!(content.contains("L0-0/0"), "got:\n{content}");
    }

    #[test]
    fn explorer_width_gives_way_before_the_viewer_and_the_chat() {
        assert_eq!(explorer_width(120, 0), 26, "22 % sans lecteur");
        assert_eq!(
            explorer_width(120, viewer_width(120, true)),
            26,
            "22 % avec lecteur"
        );
        assert_eq!(explorer_width(200, 0), EXPLORER_MAX_WIDTH, "plafond de 40");
        assert_eq!(explorer_width(50, 0), EXPLORER_MIN_WIDTH, "plancher de 24");
        assert_eq!(
            explorer_width(80, viewer_width(80, true)),
            0,
            "l'explorateur cède en premier plutôt que d'écraser le chat"
        );
        assert_eq!(explorer_width(40, 0), 0);
    }

    #[test]
    fn the_explorer_takes_the_left_column_next_to_the_viewer() {
        let (mut app, dir) = app_on_a_project("README.md", "hello\n");
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        app.toggle_explorer();
        app.open_viewer("README.md");
        app.complete_viewer_load();

        let content = rendered(&app, 120, 20);
        assert!(content.contains("+ src"), "dossier replié, got:\n{content}");
        assert!(content.contains(". dotfiles · a attach"), "got:\n{content}");

        let row = content
            .lines()
            .find(|line| line.contains("+ src"))
            .expect("ligne de l'arbre");
        let tree = row
            .chars()
            .position(|c| c == '+')
            .expect("glyphe de dossier");
        let file = row
            .split_once("hello")
            .map(|(before, _)| before.chars().count())
            .expect("le lecteur reste à droite");
        assert!(
            tree < 36 && tree < file,
            "arbre à gauche ({tree}), lecteur à droite ({file}) : {row:?}"
        );
    }

    fn blade(id: &str, description: &str, status: ForgeStatus) -> ForgeTask {
        ForgeTask {
            id: id.to_string(),
            description: description.to_string(),
            status,
            current_tool: None,
            elapsed_secs: 7,
            turns: 2,
            result: None,
            error: None,
            seq: 0,
        }
    }

    /// L'ordre du `Vec` est l'ordre d'arrivée : c'est lui que le volet rend,
    /// pas celui des ids.
    fn app_at_the_forge(blades: Vec<ForgeTask>) -> App {
        let mut app = App::new(None);
        for (rank, mut blade) in blades.into_iter().enumerate() {
            blade.seq = rank as u64;
            app.forge.tasks.insert(blade.id.clone(), blade);
        }
        app
    }

    #[test]
    fn the_forge_panel_names_every_blade_and_what_it_burns() {
        let _theme = theme::test_guard();
        let mut app = app_at_the_forge(vec![
            blade("t1", "auditer les tests", ForgeStatus::Running),
            blade("t2", "relire le diff", ForgeStatus::Running),
            blade("t3", "compter les lignes", ForgeStatus::Done),
        ]);
        app.forge.tasks.get_mut("t1").unwrap().current_tool = Some("developer__shell".to_string());

        let content = rendered(&app, 130, 24);

        // Un kanji occupe deux cellules, dont la seconde se relit comme une
        // espace : le tampon ne rend jamais « 炉 forge » d'un bloc.
        for expected in [
            theme::FORGE_GLYPH,
            "forge",
            theme::SUBAGENT_GLYPH,
            "auditer les tests",
            "relire le diff",
            "compter les lignes",
            "developer__shell",
            theme::THINKING_GLYPH,
            "✓",
            "done",
            "7s",
            "x stop · f full",
        ] {
            assert!(
                content.contains(expected),
                "{expected} manquant, got:\n{content}"
            );
        }
    }

    /// Le cas signalé en usage réel : cinq délégations nées du même gabarit,
    /// coupées en queue, rendent cinq fois la même lame. C'est leur fin qui les
    /// nomme, donc c'est leur tête que la coupe sacrifie.
    #[test]
    fn blades_that_share_a_head_are_told_apart_by_their_tails() {
        let _theme = theme::test_guard();
        let mut app = app_at_the_forge(vec![
            blade(
                "t1",
                "Reste vivant en continu et audite les tests",
                ForgeStatus::Running,
            ),
            blade(
                "t2",
                "Reste vivant en continu et relis le diff",
                ForgeStatus::Running,
            ),
            blade(
                "t3",
                "Reste vivant en continu et compte les lignes",
                ForgeStatus::Running,
            ),
        ]);
        app.forge.view = crate::tui::forge::ForgeView::ForcedOpen;

        let lines = forge_lines(&app, 29, 18);
        let blades: Vec<String> = [2, 4, 6]
            .iter()
            .map(|row| lines[*row].to_string())
            .collect();

        for tail in ["audite les tests", "relis le diff", "compte les lignes"] {
            assert!(
                blades.iter().any(|line| line.contains(tail)),
                "{tail} manquant : {blades:?}"
            );
        }
        let distinct: std::collections::HashSet<&String> = blades.iter().collect();
        assert_eq!(distinct.len(), 3, "trois lames, trois lignes : {blades:?}");
    }

    /// Une lame seule ne partage rien : elle garde sa tête, qui est ce qu'on
    /// lit d'abord. Sans la garde, un préfixe « commun » d'une description avec
    /// elle-même ferait basculer tout le volet en coupe de tête.
    #[test]
    fn a_lone_blade_keeps_its_head() {
        let _theme = theme::test_guard();
        let mut app = app_at_the_forge(vec![blade(
            "t1",
            "Reste vivant en continu et audite les tests",
            ForgeStatus::Running,
        )]);
        app.forge.view = crate::tui::forge::ForgeView::ForcedOpen;

        let line = forge_lines(&app, 29, 18)[2].to_string();

        assert!(line.contains("Reste vivant"), "{line:?}");
        assert!(line.trim_end().ends_with('…'), "{line:?}");
    }

    /// Deux verdicts au même préfixe ne font pas basculer la coupe : le tri met
    /// les lames vivantes en tête, et c'est entre elles que l'œil doit trancher.
    #[test]
    fn finished_blades_do_not_drive_the_cut() {
        let _theme = theme::test_guard();
        let mut app = app_at_the_forge(vec![
            blade(
                "t1",
                "Reste vivant en continu et audite les tests",
                ForgeStatus::Done,
            ),
            blade(
                "t2",
                "Reste vivant en continu et relis le diff",
                ForgeStatus::Done,
            ),
        ]);
        app.forge.view = crate::tui::forge::ForgeView::ForcedOpen;

        let line = forge_lines(&app, 29, 18)[2].to_string();

        assert!(line.contains("Reste vivant"), "{line:?}");
    }

    /// La ligne d'activité dit ce que la lame brûle, pas seulement qu'elle
    /// pense : c'est la seule chose qui sépare deux lames au même libellé.
    #[test]
    fn the_activity_line_names_the_burning_tool() {
        let _theme = theme::test_guard();
        let mut app =
            app_at_the_forge(vec![blade("t1", "auditer les tests", ForgeStatus::Running)]);
        app.forge.view = crate::tui::forge::ForgeView::ForcedOpen;

        let idle = forge_lines(&app, 29, 18)[3].to_string();
        assert!(
            idle.contains(&format!("{} thinking", theme::THINKING_GLYPH)),
            "{idle:?}"
        );

        app.forge.tasks.get_mut("t1").unwrap().current_tool = Some("developer__shell".to_string());
        let burning = forge_lines(&app, 29, 18)[3].to_string();

        assert!(burning.contains(theme::FIRE_GLYPH), "{burning:?}");
        assert!(burning.contains("developer__shell"), "{burning:?}");
    }

    /// The main agent's line says in a word whether it works: a kanji alone
    /// is an accent, never the only carrier of the meaning.
    #[test]
    fn the_main_agent_line_names_its_state_in_english() {
        let _theme = theme::test_guard();
        let mut app =
            app_at_the_forge(vec![blade("t1", "auditer les tests", ForgeStatus::Running)]);

        assert_eq!(forge_lines(&app, 29, 18)[1].to_string().trim(), "idle");

        app.turn_active = true;
        assert_eq!(
            forge_lines(&app, 29, 18)[1].to_string().trim(),
            format!("{} thinking", theme::THINKING_GLYPH)
        );
    }

    /// Mission control's words and glyphs: a cancelled blade is not drawn
    /// with the failure cross.
    #[test]
    fn blade_verdicts_use_the_mission_control_words_and_glyphs() {
        let _theme = theme::test_guard();
        let app = app_at_the_forge(vec![
            blade("t1", "auditer les tests", ForgeStatus::Failed),
            blade("t2", "relire le diff", ForgeStatus::Cancelled),
        ]);
        let lines: Vec<String> = forge_lines(&app, 29, 18)
            .iter()
            .map(|line| line.to_string())
            .collect();

        let failed = lines
            .iter()
            .position(|line| line.contains("auditer"))
            .expect("t1");
        let cancelled = lines
            .iter()
            .position(|line| line.contains("relire"))
            .expect("t2");
        assert!(lines[failed].contains('✗'), "{lines:?}");
        assert!(lines[failed + 1].contains("failed"), "{lines:?}");
        assert!(lines[cancelled].contains('⊘'), "{lines:?}");
        assert!(!lines[cancelled].contains('✗'), "{lines:?}");
        assert!(lines[cancelled + 1].contains("cancelled"), "{lines:?}");
    }

    /// Le pied du volet est un titre de bloc : ratatui le rogne en silence
    /// s'il dépasse, et la touche qui ouvre le plein écran disparaîtrait sans
    /// que rien ne le dise.
    #[test]
    fn the_forge_footer_fits_the_column_it_hangs_under() {
        let footer = chrome::footer(FORGE_HINTS, FORGE_WIDTH).to_string();
        assert_eq!(footer, " Enter view · x stop · f full ");
        assert!(
            gitstatus::display_width(&footer) <= usize::from(FORGE_WIDTH - 2),
            "{footer:?}"
        );
    }

    #[test]
    fn a_folded_forge_leaves_the_column_to_the_chat() {
        let mut app =
            app_at_the_forge(vec![blade("t1", "auditer les tests", ForgeStatus::Running)]);
        assert!(app.forge.visible());

        app.forge.view = crate::tui::forge::ForgeView::ForcedClosed;
        let content = rendered(&app, 130, 24);

        assert!(!content.contains("forge"), "got:\n{content}");
        assert!(!content.contains("auditer les tests"), "got:\n{content}");
    }

    /// Ouvert à la main sur une forge vide, le volet n'a personne à désigner :
    /// son pied promettrait des touches sans effet.
    #[test]
    fn an_empty_panel_opens_without_promising_any_key() {
        let mut app = App::new(None);
        app.forge.view = crate::tui::forge::ForgeView::ForcedOpen;

        let content = rendered(&app, 130, 24);

        assert!(content.contains("forge"), "got:\n{content}");
        assert!(!content.contains("x coupe"), "got:\n{content}");
    }

    /// The selection is a `▸` and reverse video on both lines of the blade,
    /// as in mission control: it reads without colour.
    #[test]
    fn the_selected_blade_wears_the_marker_and_reverse_video_on_both_its_lines() {
        let _theme = theme::test_guard();
        let mut app = app_at_the_forge(vec![
            blade("t1", "auditer les tests", ForgeStatus::Done),
            blade("t2", "relire le diff", ForgeStatus::Done),
        ]);
        app.forge.view = crate::tui::forge::ForgeView::ForcedOpen;
        let selected = theme::dim().add_modifier(Modifier::REVERSED);

        let lines = forge_lines(&app, 29, 18);

        assert_eq!(lines.len(), 6, "two header lines, two per blade");
        assert!(lines[2].to_string().starts_with('▸'), "{:?}", lines[2]);
        assert!(lines[4].to_string().starts_with(' '), "{:?}", lines[4]);
        assert_eq!(lines[2].spans[0].style, selected);
        assert_eq!(lines[3].spans[0].style, selected);
        assert_eq!(lines[4].spans[0].style, theme::dim());
        assert_eq!(lines[5].spans[0].style, theme::dim());

        app.forge.selected = 1;
        let lines = forge_lines(&app, 29, 18);

        assert!(lines[4].to_string().starts_with('▸'), "{:?}", lines[4]);
        assert_eq!(lines[2].spans[0].style, theme::dim());
        assert_eq!(lines[3].spans[0].style, theme::dim());
        assert_eq!(lines[4].spans[0].style, selected);
        assert_eq!(lines[5].spans[0].style, selected);
    }

    /// Le cas d'usage principal du volet est justement le parent au repos
    /// pendant que des lames tournent : la lame s'anime sur son propre chrono,
    /// sinon `turn_started` remis à `None` en fin de tour la fige.
    #[test]
    fn a_blade_spins_on_its_own_clock_while_the_parent_sits_idle() {
        let mut app =
            app_at_the_forge(vec![blade("t1", "auditer les tests", ForgeStatus::Running)]);
        assert!(!app.turn_active && app.turn_started.is_none());

        app.forge.tasks.get_mut("t1").unwrap().elapsed_secs = 1;
        let first = forge_lines(&app, 29, 18)[2].spans[0].content.clone();
        app.forge.tasks.get_mut("t1").unwrap().elapsed_secs = 2;
        let second = forge_lines(&app, 29, 18)[2].spans[0].content.clone();

        assert_ne!(first, second, "la lame doit tourner : {first} / {second}");
    }

    /// Two live blades share a foreground: the marker and reverse video tell
    /// apart the one `x` would cancel.
    #[test]
    fn a_live_selected_blade_is_told_apart_without_colour() {
        let _theme = theme::test_guard();
        let mut app = app_at_the_forge(vec![
            blade("t1", "auditer les tests", ForgeStatus::Running),
            blade("t2", "relire le diff", ForgeStatus::Running),
        ]);
        app.forge.view = crate::tui::forge::ForgeView::ForcedOpen;

        let lines = forge_lines(&app, 29, 18);

        let reversed = |row: usize| {
            lines[row].spans[0]
                .style
                .add_modifier
                .contains(Modifier::REVERSED)
        };
        assert!(reversed(2) && reversed(3));
        assert!(!reversed(4) && !reversed(5), "a blade not selected");
        assert!(lines[2].to_string().starts_with('▸'));
        assert!(!lines[4].to_string().contains('▸'));
        assert_eq!(
            lines[4].spans[0].style.fg, lines[2].spans[0].style.fg,
            "the foreground still tells the state"
        );
    }

    /// Le volet qui a le clavier le dit par sa bordure, comme l'explorateur —
    /// sans quoi ↑/↓ et `x` agiraient depuis un volet d'apparence inerte.
    #[test]
    fn the_focused_forge_wears_the_active_border() {
        let _theme = theme::test_guard();
        let mut app =
            app_at_the_forge(vec![blade("t1", "auditer les tests", ForgeStatus::Running)]);

        let inactive = border_row_fg(&app);
        app.focus = Focus::Forge;

        assert_ne!(border_row_fg(&app), inactive);
        assert_eq!(border_row_fg(&app), theme::accent_color());
    }

    /// Couleur de la bordure droite du volet forge, prise sur la colonne la
    /// plus à droite du cadre.
    fn border_row_fg(app: &App) -> ratatui::style::Color {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let backend = TestBackend::new(130, 24);
        let mut terminal = Terminal::new(backend).expect("test backend terminal");
        terminal
            .draw(|frame| draw(frame, app))
            .expect("draw must succeed against a TestBackend");
        let buffer = terminal.backend().buffer();
        buffer[(129, 1)].fg
    }

    #[test]
    fn a_blade_chrono_switches_to_minutes_past_the_minute() {
        assert_eq!(forge_duration(7), "7s");
        assert_eq!(forge_duration(59), "59s");
        assert_eq!(forge_duration(60), "1m00s");
        assert_eq!(forge_duration(605), "10m05s");
    }

    #[test]
    fn forge_width_gives_way_rather_than_crushing_the_chat() {
        assert_eq!(forge_width(130), FORGE_WIDTH);
        assert_eq!(
            forge_width(52),
            FORGE_WIDTH,
            "le chat garde ses 20 colonnes"
        );
        assert_eq!(forge_width(51), 0);
        assert_eq!(forge_width(0), 0);
    }

    #[test]
    fn a_sixty_column_terminal_keeps_the_forge_and_the_chat_gives_way() {
        let app = app_at_the_forge(vec![blade("t1", "auditer les tests", ForgeStatus::Running)]);

        let content = rendered(&app, 60, 20);

        let row = content
            .lines()
            .find(|line| line.contains("forge"))
            .expect("le volet garde son titre");
        assert!(
            row.contains("chat"),
            "le chat cède sans disparaître : {row:?}"
        );
        assert!(
            row.find("chat") < row.find("forge"),
            "le volet reste au bord droit : {row:?}"
        );
        assert!(
            row.ends_with('┐'),
            "le volet tient dans la largeur : {row:?}"
        );
        assert!(content.contains("auditer les tests"), "got:\n{content}");
    }

    /// Le volet range les lames vives en tête, chaque groupe dans son ordre
    /// d'arrivée : le `BTreeMap` trie par id, ce qui entrelacerait deux vagues
    /// de délégations et rendrait la colonne illisible.
    #[test]
    fn the_panel_renders_the_living_blades_first_in_arrival_order() {
        let _theme = theme::test_guard();
        let app = app_at_the_forge(vec![
            blade("b", "auditer les tests", ForgeStatus::Running),
            blade("a", "compter les lignes", ForgeStatus::Done),
            blade("c", "relire le diff", ForgeStatus::Running),
        ]);

        let lines = forge_lines(&app, 29, 18);

        let rendered: Vec<&str> = [2, 4, 6]
            .iter()
            .map(|row| lines[*row].spans[0].content.as_ref())
            .collect();
        assert!(rendered[0].contains("auditer les tests"), "{rendered:?}");
        assert!(rendered[1].contains("relire le diff"), "{rendered:?}");
        assert!(rendered[2].contains("compter les lignes"), "{rendered:?}");
    }

    /// Le volet plus court que la liste : la fenêtre glisse pour garder la
    /// sélection visible, comme l'arbre de l'explorateur.
    #[test]
    fn a_twelve_row_terminal_slides_the_window_onto_the_selection() {
        let app_blades = |selected: usize| {
            let mut app = app_at_the_forge(vec![
                blade("t1", "auditer les tests", ForgeStatus::Running),
                blade("t2", "relire le diff", ForgeStatus::Running),
                blade("t3", "compter les lignes", ForgeStatus::Running),
                blade("t4", "relever les logs", ForgeStatus::Running),
            ]);
            app.forge.selected = selected;
            app
        };

        let top = rendered(&app_blades(0), 130, 12);
        assert!(top.contains("auditer les tests"), "got:\n{top}");
        assert!(!top.contains("relever les logs"), "got:\n{top}");

        let bottom = rendered(&app_blades(3), 130, 12);
        assert!(bottom.contains("relever les logs"), "got:\n{bottom}");
        assert!(!bottom.contains("auditer les tests"), "got:\n{bottom}");
    }

    #[test]
    fn a_long_description_is_cut_by_an_ellipsis_inside_the_panel() {
        let app = app_at_the_forge(vec![blade(
            "t1",
            &"écriture du rapport ".repeat(5),
            ForgeStatus::Running,
        )]);

        let content = rendered(&app, 130, 24);

        let row = content
            .lines()
            .find(|line| line.contains("écriture"))
            .expect("la tâche est nommée");
        assert!(row.contains("écriture du rapport éc…"), "{row:?}");
    }

    /// Un kanji vaut deux cellules : un budget compté en `chars()` laisse une
    /// description japonaise déborder la colonne, où le `Paragraph` la rogne en
    /// silence — sans le `…` qui dit qu'il manque du texte.
    #[test]
    fn a_wide_glyph_description_is_cut_on_cells_not_on_characters() {
        let description = "鍛冶場の遣いを探す長い説明テキスト";
        let budget = usize::from(29 - FORGE_BLADE_INDENT);
        assert!(
            description.chars().count() <= budget,
            "le cas ne prouve rien si le compte de caractères tronque déjà"
        );

        let cut = forge_description(description, 29, 0);

        assert!(cut.ends_with('…'), "{cut:?}");
        assert!(
            gitstatus::display_width(&cut) <= budget,
            "{} cellules pour {budget} : {cut:?}",
            gitstatus::display_width(&cut)
        );

        let app = app_at_the_forge(vec![blade("t1", description, ForgeStatus::Running)]);
        let content = rendered(&app, 130, 24);
        let row = content
            .lines()
            .find(|line| line.contains('探'))
            .expect("la tâche est nommée");
        assert!(row.contains('…'), "{row:?}");
    }

    #[test]
    fn the_explorer_gives_way_rather_than_crush_the_chat_next_to_the_spec_panel() {
        let (mut app, dir) = app_on_a_project("README.md", "x");
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        app.toggle_spec_panel();
        app.toggle_explorer();

        let wide = rendered(&app, 120, 12);
        assert!(wide.contains("+ src"), "got:\n{wide}");
        assert!(wide.contains("SPEC"), "got:\n{wide}");

        let narrow = rendered(&app, 50, 12);
        assert!(
            !narrow.contains("+ src"),
            "l'explorateur cède en premier, got:\n{narrow}"
        );
        assert!(narrow.contains("SPEC"), "got:\n{narrow}");
    }

    /// The entry count belongs to the title so the status line stays short
    /// enough to survive the pane's own 48-column ceiling uncut.
    #[test]
    fn the_explorer_status_line_names_its_keys() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let (mut app, dir) = app_on_a_project("README.md", "x");
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        app.toggle_explorer();

        let backend = TestBackend::new(EXPLORER_MAX_WIDTH, 8);
        let mut terminal = Terminal::new(backend).expect("test backend terminal");
        terminal
            .draw(|frame| {
                draw_explorer(
                    frame,
                    &app,
                    app.explorer.as_ref().expect("explorateur ouvert"),
                    Rect::new(0, 0, EXPLORER_MAX_WIDTH, 8),
                )
            })
            .expect("draw_explorer must succeed against a TestBackend");
        let content = buffer_as_string(terminal.backend().buffer());

        let title = content.lines().next().expect("bordure haute");
        assert!(title.contains(theme::EXPLORER_GLYPH), "got:\n{content}");
        assert!(title.contains(" · 2 "), "compte au titre, got:\n{content}");

        let status = content.lines().next_back().expect("bordure basse");
        assert_eq!(
            status.trim_matches(|c: char| c == '└' || c == '┘' || c == '─' || c == ' '),
            ". dotfiles · a attach · q close",
            "got:\n{content}"
        );
    }

    #[test]
    fn an_expanded_directory_marks_its_children_by_indentation() {
        let (mut app, dir) = app_on_a_project("README.md", "x");
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/main.rs"), "x").unwrap();
        app.toggle_explorer();
        app.explorer.as_mut().unwrap().toggle_selected();

        let content = rendered(&app, 120, 20);
        assert!(content.contains("- src/"), "got:\n{content}");
        assert!(
            content.contains("    main.rs"),
            "indentation 2 col, got:\n{content}"
        );
    }

    fn explorer_terminal(app: &App) -> ratatui::Terminal<ratatui::backend::TestBackend> {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
        terminal.draw(|frame| draw(frame, app)).unwrap();
        terminal
    }

    fn explorer_app() -> (App, tempfile::TempDir) {
        let (mut app, dir) = app_on_a_project("README.md", "x");
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        app.toggle_explorer();
        (app, dir)
    }

    /// The cursor row of the explorer must read without colour: a marker in
    /// the text and reverse video on the row.
    #[test]
    fn the_explorer_cursor_is_a_marker_and_reverse_video_not_a_colour() {
        let (app, _dir) = explorer_app();
        let terminal = explorer_terminal(&app);
        let buffer = terminal.backend().buffer();
        let content = buffer_as_string(buffer);

        let cursor_rows: Vec<&str> = content.lines().filter(|row| row.contains("▸ ")).collect();
        assert_eq!(cursor_rows.len(), 1, "one cursor row, got:\n{content}");
        assert!(cursor_rows[0].contains("src/"), "got:\n{content}");
        let y = content
            .lines()
            .position(|row| row.contains("▸ "))
            .expect("cursor row") as u16;
        let x = (0..buffer.area.width)
            .find(|x| buffer[(*x, y)].symbol() == "▸")
            .expect("marker cell");
        assert!(
            buffer[(x, y)]
                .modifier
                .contains(ratatui::style::Modifier::REVERSED),
            "the cursor row is drawn in reverse video"
        );
        assert!(content.contains("+ src/"), "collapsed directory: {content}");
    }

    /// `NO_COLOR`: not one cell keeps a colour, and the explorer cursor still
    /// reads through its marker and reverse video.
    #[test]
    fn no_color_paints_nothing_and_keeps_the_cursor_readable() {
        let _theme = theme::test_guard();
        theme::set_active("gruvbox").expect("built-in theme");
        theme::set_no_color(true);
        let (app, _dir) = explorer_app();

        let terminal = explorer_terminal(&app);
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
        let content = buffer_as_string(buffer);
        assert!(content.contains("▸ "), "got:\n{content}");
    }

    /// The chat block's own top-left corner, which is what tells a folded chat
    /// (task 21) from the `Ctrl+O chat` hint the folded reader's footer carries.
    fn chat_frame_row(content: &str) -> Option<&str> {
        content
            .lines()
            .find(|line| line.contains(" chat ") && !line.contains("Ctrl+O chat"))
    }

    /// Column a needle sits at in a rendered row. Wide glyphs count as one
    /// column here rather than two, so distances are compared with slack.
    fn column_of(row: &str, needle: &str) -> usize {
        let (before, _) = row
            .split_once(needle)
            .unwrap_or_else(|| panic!("{needle} absent de {row:?}"));
        before.chars().count()
    }

    fn ctrl(code: KeyCode) -> Event {
        Event::Key(KeyEvent {
            code,
            modifiers: KeyModifiers::CONTROL,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        })
    }

    fn app_with_a_focused_viewer(explorer: bool) -> (App, tempfile::TempDir) {
        let (mut app, dir) = app_on_a_project("README.md", "hello\n");
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        if explorer {
            app.toggle_explorer();
        }
        app.open_viewer("README.md");
        app.complete_viewer_load();
        assert_eq!(app.focus, Focus::Viewer);
        (app, dir)
    }

    #[test]
    fn truncated_unfocused_reader_keeps_focus_and_close_controls_at_40() {
        let _theme = theme::test_guard();
        let (mut app, _dir) = app_with_a_focused_viewer(false);
        app.focus = Focus::Composer;
        app.viewer.as_mut().unwrap().truncated = true;
        let content = rendered(&app, 40, 25);
        assert!(content.contains("Ctrl+O→q close"), "{content}");
    }

    #[test]
    fn the_three_columns_stand_while_the_composer_holds_the_focus() {
        let (mut app, _dir) = app_with_a_focused_viewer(true);
        app.focus = Focus::Composer;

        let content = rendered(&app, 200, 40);
        let row = chat_frame_row(&content)
            .unwrap_or_else(|| panic!("le chat garde sa colonne, got:\n{content}"));
        assert!(row.contains(theme::EXPLORER_GLYPH), "got:\n{content}");
        assert!(row.contains(theme::VIEWER_GLYPH), "got:\n{content}");
        assert!(
            column_of(row, theme::VIEWER_GLYPH) - column_of(row, " chat ") >= 90,
            "colonne de chat trop étroite : {row:?}"
        );
    }

    #[test]
    fn the_focused_viewer_folds_the_chat_and_keeps_the_composer() {
        let (app, _dir) = app_with_a_focused_viewer(false);

        let content = rendered(&app, 200, 40);
        assert!(
            chat_frame_row(&content).is_none(),
            "le chat est replié, got:\n{content}"
        );
        let row = content
            .lines()
            .find(|line| line.contains(theme::VIEWER_GLYPH))
            .expect("cadre du lecteur");
        assert!(
            column_of(row, "┐") >= 150,
            "le lecteur prend la place du chat : {row:?}"
        );
        assert!(content.contains("hello"), "got:\n{content}");
        assert!(content.contains(" message "), "composer, got:\n{content}");
        assert!(content.contains("q close"), "got:\n{content}");
    }

    /// Le pied du lecteur est la seule surface qui dit comment en sortir, et il
    /// nomme les touches telles qu'elles agissent : avec un arbre derrière
    /// `Esc`/`h` y ramènent et `q` seul ferme, sans arbre les trois ferment.
    #[test]
    fn the_reader_footer_names_the_keys_that_get_out_of_it() {
        let (with_tree, _dir) = app_with_a_focused_viewer(true);
        let content = rendered(&with_tree, 200, 40);
        assert!(content.contains("q close · Esc tree"), "got:\n{content}");

        let (alone, _dir) = app_with_a_focused_viewer(false);
        let content = rendered(&alone, 200, 40);
        assert!(content.contains("q close · Esc close"), "got:\n{content}");
    }

    #[test]
    fn the_explorer_keeps_its_column_beside_a_folded_chat() {
        let (app, _dir) = app_with_a_focused_viewer(true);

        let content = rendered(&app, 200, 40);
        assert!(
            chat_frame_row(&content).is_none(),
            "le chat est replié, got:\n{content}"
        );
        let row = content
            .lines()
            .find(|line| line.contains(theme::VIEWER_GLYPH))
            .expect("cadre du lecteur");
        assert!(row.contains(theme::EXPLORER_GLYPH), "got:\n{content}");
        assert!(
            column_of(row, theme::EXPLORER_GLYPH) < column_of(row, theme::VIEWER_GLYPH),
            "arbre à gauche, lecteur à droite : {row:?}"
        );
        assert!(content.contains("+ src"), "got:\n{content}");
    }

    #[test]
    fn ctrl_o_out_of_the_viewer_unfolds_the_chat() {
        let (mut app, _dir) = app_with_a_focused_viewer(false);
        assert!(chat_frame_row(&rendered(&app, 200, 40)).is_none());

        app.on_event(&ctrl(KeyCode::Char('o')));

        assert_eq!(app.focus, Focus::Composer);
        let content = rendered(&app, 200, 40);
        assert!(
            chat_frame_row(&content).is_some(),
            "le chat revient avec le focus, got:\n{content}"
        );
        assert!(content.contains(theme::VIEWER_GLYPH), "got:\n{content}");
    }

    #[test]
    fn attaching_from_the_viewer_unfolds_the_chat() {
        let (mut app, _dir) = app_with_a_focused_viewer(false);

        app.on_event(&key(KeyCode::Char('a')));

        assert_eq!(app.focus, Focus::Composer);
        assert!(app.input.contains("README.md"), "input : {:?}", app.input);
        let content = rendered(&app, 200, 40);
        assert!(
            chat_frame_row(&content).is_some(),
            "le chat revient avec le focus, got:\n{content}"
        );
    }

    #[test]
    fn the_folded_viewer_keeps_a_column_across_terminal_widths() {
        for total in 0..=400u16 {
            for explorer_open in [false, true] {
                let explorer = if explorer_open {
                    explorer_width(total, viewer_width(total, true))
                } else {
                    0
                };
                let folded = total.saturating_sub(explorer);
                assert!(
                    folded > 0 || total == 0,
                    "lecteur replié à 0 @ total={total}, explorateur={explorer}"
                );
                if total >= VIEWER_MIN_WIDTH + explorer {
                    assert!(
                        folded >= VIEWER_MIN_WIDTH,
                        "lecteur={folded} @ total={total}, explorateur={explorer}"
                    );
                }
            }
        }

        let (app, _dir) = app_with_a_focused_viewer(true);
        for width in [40u16, 60, 100, 200] {
            let content = rendered(&app, width, 12);
            assert!(
                content.contains(theme::VIEWER_GLYPH),
                "lecteur absent @ {width}, got:\n{content}"
            );
        }
    }

    /// Ce qu'une ligne rendue porte entre ses bordures verticales : vide pour
    /// une ligne de marge.
    fn between_borders(row: &str) -> &str {
        row.trim_matches(|c: char| c == '│' || c == ' ')
    }

    fn row_index(content: &str, needle: &str) -> usize {
        content
            .lines()
            .position(|line| line.contains(needle))
            .unwrap_or_else(|| panic!("{needle} absent de :\n{content}"))
    }

    fn drawn_at(width: u16, height: u16, render: impl FnOnce(&mut Frame)) -> String {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).expect("test backend terminal");
        terminal
            .draw(render)
            .expect("draw must succeed against a TestBackend");
        buffer_as_string(terminal.backend().buffer())
    }

    #[test]
    fn the_chat_leaves_a_blank_row_under_its_top_border() {
        let mut app = App::new(None);
        app.push_user("bonjour");

        let content = rendered(&app, 100, 20);
        let rows: Vec<&str> = content.lines().collect();
        let top = row_index(&content, " chat ");

        assert_eq!(between_borders(rows[top + 1]), "", "got:\n{content}");
        assert!(rows[top + 2].contains("bonjour"), "got:\n{content}");
    }

    #[test]
    fn the_composer_separates_its_input_line_with_breathing_room() {
        let app = App::new(None);
        let content = rendered(&app, 100, 20);
        let rows: Vec<&str> = content.lines().collect();
        let top = row_index(&content, " message ");
        assert_eq!(between_borders(rows[top + 1]), "", "got:\n{content}");
        assert!(
            rows[top + 2].contains("Describe a task…"),
            "got:\n{content}"
        );
        assert_eq!(between_borders(rows[top + 3]), "", "got:\n{content}");
    }

    /// Le défilement au plus bas (`End`) s'arrête sur la marge, pas sous la
    /// bordure : la hauteur utile du chat est celle de `chat_content_rect`.
    #[test]
    fn the_chat_keeps_its_bottom_margin_when_scrolled_to_the_end() {
        let mut app = App::new(None);
        for i in 1..=50 {
            app.push_system(&format!("ligne{i}"));
        }

        let content = rendered(&app, 100, 20);
        let rows: Vec<&str> = content.lines().collect();
        let bottom = row_index(&content, " message ");

        assert_eq!(between_borders(rows[bottom - 1]), "", "got:\n{content}");
        assert!(content.contains("ligne50"), "got:\n{content}");

        assert!(!content.contains("ligne45"), "got:\n{content}");
        assert!(content.contains("ligne46"), "got:\n{content}");
    }

    #[test]
    fn the_viewer_frames_its_lines_with_a_blank_row_and_a_left_column() {
        let file: String = (1..=100).map(|i| format!("ligne{i}\n")).collect();
        let (mut app, _dir) = app_on_a_project("n.txt", &file);
        app.open_viewer("n.txt");
        app.complete_viewer_load();

        let content = drawn_at(60, 20, |frame| {
            draw_viewer(
                frame,
                &app,
                app.viewer.as_ref().expect("lecteur ouvert"),
                frame.area(),
            )
        });
        let rows: Vec<&str> = content.lines().collect();

        assert_eq!(between_borders(rows[1]), "", "got:\n{content}");
        assert_eq!(
            column_of(rows[2], "ligne1"),
            6,
            "bordure + marge + numéro sur 3 colonnes + espace, got:\n{content}"
        );
        assert!(content.contains("ligne16"), "16 lignes, got:\n{content}");
        assert!(!content.contains("ligne17"), "got:\n{content}");
        assert_eq!(between_borders(rows[18]), "", "got:\n{content}");
    }

    #[test]
    fn the_explorer_frames_its_entries_with_a_blank_row_and_a_left_column() {
        let (mut app, dir) = app_on_a_project("f01.txt", "x");
        for i in 2..=12 {
            std::fs::write(dir.path().join(format!("f{i:02}.txt")), "x").unwrap();
        }
        app.toggle_explorer();

        let content = drawn_at(40, 12, |frame| {
            draw_explorer(
                frame,
                &app,
                app.explorer.as_ref().expect("explorateur ouvert"),
                frame.area(),
            )
        });
        let rows: Vec<&str> = content.lines().collect();

        assert_eq!(between_borders(rows[1]), "", "got:\n{content}");
        assert_eq!(
            column_of(rows[2], "f01.txt"),
            6,
            "border, margin, cursor marker, file glyph, got:\n{content}"
        );
        assert!(content.contains("f08.txt"), "8 entrées, got:\n{content}");
        assert!(!content.contains("f09.txt"), "got:\n{content}");
        assert_eq!(between_borders(rows[10]), "", "got:\n{content}");
    }

    #[test]
    fn a_short_terminal_keeps_its_status_bar_and_does_not_panic() {
        let mut app = App::new(None);
        app.push_user("bonjour");

        for height in [4u16, 6, 8, 10, 12] {
            let content = rendered(&app, 80, height);
            let rows: Vec<&str> = content.lines().collect();
            assert_eq!(rows.len(), usize::from(height));
            assert!(
                rows[usize::from(height) - if height >= 8 { 2 } else { 1 }]
                    .contains(crate::tui::app::kaji_mode_seal(app.kaji_mode)),
                "barre d'état @ {height}, got:\n{content}"
            );
        }
    }

    fn rendered_buffer(app: &App, width: u16, height: u16) -> ratatui::buffer::Buffer {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| draw(frame, app)).unwrap();
        terminal.backend().buffer().clone()
    }

    fn type_keys(app: &mut App, text: &str) {
        for c in text.chars() {
            app.on_event(&key(KeyCode::Char(c)));
        }
    }

    type OverlaySetup = fn(&mut App);

    /// Every overlay and modal this module draws, with whether it shows a
    /// list whose selection must be marked.
    fn overlay_setups() -> Vec<(&'static str, OverlaySetup, bool)> {
        vec![
            ("palette", |app| type_keys(app, "/"), true),
            ("mentions", |app| type_keys(app, "@R"), true),
            (
                "arguments",
                |app| {
                    type_keys(app, "/cost ");
                    app.on_event(&key(KeyCode::Tab));
                },
                false,
            ),
            ("finder", |app| app.open_finder(), true),
            ("theme picker", |app| app.open_theme_picker(), true),
            (
                "editor picker",
                |app| {
                    app.editors = crate::tui::editors::EditorState {
                        detected: crate::tui::editors::EDITORS
                            .iter()
                            .filter(|spec| matches!(spec.id, "nvim" | "emacs"))
                            .collect(),
                        ..Default::default()
                    };
                    app.open_editor_picker();
                },
                true,
            ),
            (
                "process list",
                |app| {
                    app.procs.apply_snapshot(sample_processes());
                    app.open_procs();
                },
                true,
            ),
            (
                "restore",
                |app| app.open_restore_confirm("cp-1".to_string(), true),
                false,
            ),
            ("SPEC gate", |app| app.gate_open = true, false),
            (
                "stop agent",
                |app| app.pending_forge_cancel = Some("lame-1".to_string()),
                false,
            ),
            (
                "stop workflow agent",
                |app| {
                    app.pending_workflow_cancel =
                        Some(("collect".to_string(), "scanner".to_string()))
                },
                false,
            ),
            (
                "workflow gate",
                |app| app.pending_workflow_gate = Some("deploy".to_string()),
                false,
            ),
        ]
    }

    /// The shared chrome, everywhere and at every supported size: a rounded
    /// frame, the key hints in its bottom border ending on `Esc`, and the
    /// selection marked by `▸` drawn in reverse video.
    #[test]
    fn every_overlay_wears_the_shared_chrome_at_60_80_and_120_columns() {
        let _theme = theme::test_guard();
        for (width, height) in [(60u16, 20u16), (80, 24), (120, 40)] {
            for (name, setup, has_selection) in overlay_setups() {
                let (mut app, _dir) = app_on_a_project("README.md", "x");
                setup(&mut app);
                let buffer = rendered_buffer(&app, width, height);
                let content = buffer_as_string(&buffer);
                let at = format!("{name} {width}x{height}");

                assert!(content.contains('╭'), "{at}: rounded frame\n{content}");
                let footer = content
                    .lines()
                    .filter_map(|row| {
                        let (_, from_corner) = row.split_once('╰')?;
                        let (border, _) = from_corner.split_once('╯')?;
                        Some(format!("╰{border}"))
                    })
                    .find(|border| border.contains("Esc"));
                let footer =
                    footer.unwrap_or_else(|| panic!("{at}: hints in the bottom border\n{content}"));
                let hints = footer.trim_start_matches('╰').trim_end_matches('─').trim();
                assert!(
                    hints.ends_with("Esc close")
                        || hints.ends_with("Esc cancel")
                        || hints.ends_with("Esc keep running")
                        || hints.ends_with("Esc leave open")
                        || hints.ends_with("n/Esc deny")
                        || hints.ends_with("n/Esc cancel"),
                    "{at}: Esc comes last, got {hints:?}"
                );

                if has_selection {
                    let marked = (0..buffer.area.height).any(|y| {
                        (0..buffer.area.width).any(|x| {
                            let cell = &buffer[(x, y)];
                            cell.symbol() == "▸"
                                && cell.modifier.contains(ratatui::style::Modifier::REVERSED)
                        })
                    });
                    assert!(marked, "{at}: ▸ in reverse video\n{content}");
                }
            }
        }
    }

    const MODES: [kaji::config::KajiMode; 4] = [
        kaji::config::KajiMode::Auto,
        kaji::config::KajiMode::Approve,
        kaji::config::KajiMode::SmartApprove,
        kaji::config::KajiMode::Chat,
    ];

    /// The cell `c` sits in, on a row read cell by cell from the terminal
    /// buffer (one symbol per cell), or `None` when the row does not show it.
    fn cell_column_of(row: &str, c: char) -> Option<usize> {
        row.chars().position(|cell| cell == c)
    }

    /// The `/help` frame overlaps the status bar, whose mode seal is a wide
    /// kanji: the frame still shows its four corners, aligned, at every
    /// supported width.
    #[test]
    fn the_help_frame_keeps_its_corners_beside_the_wide_mode_seal() {
        let _theme = theme::test_guard();
        for (width, height) in [(60u16, 20u16), (80, 24), (120, 40)] {
            for mode in MODES {
                let mut app = App::new(None);
                app.set_working_dir(std::path::PathBuf::from("/p"));
                app.kaji_mode = mode;
                app.open_help();
                let screen = rendered(&app, width, height);
                let rows: Vec<&str> = screen.lines().collect();
                let at = format!("{mode:?} {width}x{height}");

                let top = rows
                    .iter()
                    .position(|row| row.contains('╭'))
                    .unwrap_or_else(|| panic!("{at}: top border\n{screen}"));
                let bottom = rows
                    .iter()
                    .rposition(|row| row.contains('╯'))
                    .unwrap_or_else(|| panic!("{at}: bottom border\n{screen}"));
                assert_eq!(
                    cell_column_of(rows[bottom], '╰'),
                    cell_column_of(rows[top], '╭'),
                    "{at}: bottom-left corner under the top-left one\n{screen}"
                );
                assert_eq!(
                    cell_column_of(rows[bottom], '╯'),
                    cell_column_of(rows[top], '╮'),
                    "{at}: bottom-right corner under the top-right one\n{screen}"
                );
            }
        }
    }

    /// `KAJI_GLYPHS=ascii`: the main screen in every mode, mission control,
    /// `/help`, the process output and every overlay draw nothing but ASCII
    /// at every supported size.
    #[test]
    fn ascii_glyphs_leave_only_ascii_on_screen() {
        let _theme = theme::test_guard();
        let mut screens: Vec<(&'static str, OverlaySetup)> = vec![
            ("main", |_| {}),
            ("help", |app| app.open_help()),
            ("mission control", |app| app.open_mission_control()),
            ("busy turn", |app| {
                app.model = "local".to_string();
                app.turn_active = true;
                app.turn_started = Some(std::time::Instant::now());
                app.context_used = Some(1000);
                app.context_limit = Some(1200);
            }),
            ("process output", |app| {
                app.procs.apply_snapshot(sample_processes());
                app.open_procs();
                app.on_event(&key(KeyCode::Enter));
            }),
        ];
        screens.extend(
            overlay_setups()
                .into_iter()
                .map(|(name, setup, _)| (name, setup)),
        );
        for (width, height) in [(60u16, 20u16), (80, 24), (120, 40)] {
            for (name, setup) in &screens {
                for mode in MODES {
                    let (mut app, _dir) = app_on_a_project("README.md", "x");
                    app.ascii_glyphs = true;
                    app.mission.ascii = true;
                    app.kaji_mode = mode;
                    setup(&mut app);
                    let screen = rendered(&app, width, height);
                    for (y, row) in screen.lines().enumerate() {
                        let others: String = row.chars().filter(|c| !c.is_ascii()).collect();
                        assert!(
                            others.is_empty(),
                            "{name} {mode:?} {width}x{height}, row {y}: {others:?}\n{screen}"
                        );
                    }
                }
            }
        }
    }

    /// An overlay that cannot be drawn still owns the keyboard: the screen
    /// has to say so, and how to leave.
    #[test]
    fn an_overlay_too_small_to_draw_says_so_instead_of_hiding() {
        for (name, setup, _) in overlay_setups() {
            if !matches!(
                name,
                "finder" | "theme picker" | "editor picker" | "process list"
            ) {
                continue;
            }
            let (mut app, _dir) = app_on_a_project("README.md", "x");
            setup(&mut app);
            let content = rendered(&app, 40, 3);
            assert!(
                content.contains("Terminal too small · Esc close"),
                "{name}:\n{content}"
            );
        }
    }

    /// `x` stops, in every footer and question that offers it.
    #[test]
    fn x_and_y_say_stop_wherever_they_stop_something() {
        let (mut app, _dir) = app_on_a_project("README.md", "x");
        app.pending_forge_cancel = Some("lame-1".to_string());
        let content = rendered(&app, 80, 24);
        assert!(content.contains("y stop"), "{content}");
        for word in ["cut", "cancel?"] {
            assert!(!content.contains(word), "{word}: {content}");
        }
        let footer = chrome::footer(FORGE_HINTS, FORGE_WIDTH).to_string();
        assert!(!footer.contains("cut"), "{footer}");
        assert!(footer.contains("x stop"), "{footer}");
    }
    fn picker_on_openai(app: &mut App) {
        app.model = "gpt-4.1".to_string();
        app.open_model_picker();
        app.model_picker_providers("openai", crate::tui::modelpicker::fixtures::providers());
    }

    /// Rows of the `/model` frame drawn on `screen`, from its top to its
    /// bottom corner, each cut at the frame's right border.
    fn frame_rows(screen: &str) -> Vec<String> {
        let lines: Vec<&str> = screen.lines().collect();
        let Some(top) = lines.iter().position(|line| line.contains("╭ model · ")) else {
            return Vec::new();
        };
        let left = lines[top]
            .find("╭ model · ")
            .and_then(|at| lines[top].get(..at))
            .map(|head| head.chars().count())
            .unwrap();
        let right = lines[top]
            .chars()
            .enumerate()
            .skip(left)
            .find(|(_, c)| *c == '╮')
            .map(|(at, _)| at)
            .unwrap();
        let mut rows = Vec::new();
        for line in &lines[top..] {
            rows.push(line.chars().skip(left).take(right - left + 1).collect());
            if line.chars().nth(left) == Some('╰') {
                break;
            }
        }
        rows
    }

    #[test]
    fn the_model_picker_at_80_columns() {
        let _theme = theme::test_guard();
        let mut app = App::new(None);
        picker_on_openai(&mut app);
        let providers = frame_rows(&rendered(&app, 80, 16)).join("\n");
        assert_eq!(providers, MODEL_PICKER_PROVIDERS_80, "got:\n{providers}");

        app.on_event(&key(KeyCode::Enter));
        app.model_picker_models(crate::tui::modelpicker::fixtures::openai_models());
        let models = frame_rows(&rendered(&app, 80, 16)).join("\n");
        assert_eq!(models, MODEL_PICKER_MODELS_80, "got:\n{models}");
    }

    #[test]
    fn the_model_picker_fits_60_and_120_columns() {
        let _theme = theme::test_guard();
        for (width, current) in [
            (60, "· in use"),
            (120, "OPENAI_API_KEY found in environment · in use"),
        ] {
            let mut app = App::new(None);
            picker_on_openai(&mut app);
            let screen = rendered(&app, width, 16);
            let rows = frame_rows(&screen);
            assert_eq!(rows.len(), 4 + 2, "{width}: got:\n{screen}");
            let frame_width = rows[0].chars().count();
            assert_eq!(frame_width, (usize::from(width) - 4).min(100), "{width}");
            for row in &rows[1..rows.len() - 1] {
                assert!(row.starts_with('│') && row.ends_with('│'), "{width}: {row}");
            }
            assert!(rows[1].contains(current), "{width}: got:\n{screen}");

            app.on_event(&key(KeyCode::Enter));
            app.model_picker_models(crate::tui::modelpicker::fixtures::openai_models());
            let screen = rendered(&app, width, 16);
            let rows = frame_rows(&screen);
            assert_eq!(rows.len(), 4 + 2, "{width}: got:\n{screen}");
            for row in &rows[1..rows.len() - 1] {
                assert!(row.starts_with('│') && row.ends_with('│'), "{width}: {row}");
            }
            assert!(
                rows[1].contains("gpt-4.1") && rows[1].contains("in use"),
                "{width}: got:\n{screen}"
            );
        }
    }

    #[test]
    fn a_long_model_list_keeps_the_selection_in_view() {
        let _theme = theme::test_guard();
        let mut app = App::new(None);
        picker_on_openai(&mut app);
        app.on_event(&key(KeyCode::Enter));
        let names: Vec<String> = (0..40).map(|n| format!("model-{n:02}")).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        app.model_picker_models(crate::tui::modelpicker::fixtures::models(
            "openai",
            crate::session::model_switch::ModelSource::Live,
            &names,
            None,
        ));
        app.on_event(&key(KeyCode::End));
        let screen = rendered(&app, 80, 12);
        assert!(screen.contains("▸ model-39"), "got:\n{screen}");
        assert!(!screen.contains("model-00"), "got:\n{screen}");
    }

    fn waiting_on(provider: &str) -> App {
        let mut app = App::new(None);
        app.turn_active = true;
        app.turn_started = Some(std::time::Instant::now());
        app.provider_stall = Some(kaji::agents::provider_stall::ProviderStall {
            session_id: None,
            provider: provider.to_string(),
            waited: std::time::Duration::from_secs(30),
            retry: 0,
            retries: 0,
            kind: kaji_providers::retry::StallKind::StillWaiting,
        });
        app
    }

    fn composer_title(screen: &str) -> String {
        screen
            .lines()
            .find(|line| line.contains(theme::ELAPSED_GLYPH))
            .unwrap_or_else(|| panic!("no composer title:\n{screen}"))
            .trim_end()
            .to_string()
    }

    #[test]
    fn esc_cancels_stays_in_the_composer_title_at_every_width() {
        let _theme = theme::test_guard();
        let app = waiting_on("ollama");
        for width in [60, 80, 120] {
            let screen = rendered(&app, width, 20);
            let title = composer_title(&screen);
            assert!(title.contains("— Esc cancels"), "{width}: {title}");
            assert!(title.contains("waiting for ollama"), "{width}: {title}");
            assert!(
                title.chars().count() <= usize::from(width),
                "{width}: {title}"
            );
        }
        let title = composer_title(&rendered(&app, 200, 20));
        assert!(
            title.contains("waiting for ollama — no reply after 30s (a local model may be loading"),
            "{title}"
        );
    }

    #[test]
    fn a_remote_provider_wait_has_no_loading_guess() {
        let _theme = theme::test_guard();
        let app = waiting_on("openai");
        let title = composer_title(&rendered(&app, 120, 20));
        assert!(
            title.contains("waiting for openai — no reply after 30s — Esc cancels"),
            "{title}"
        );
        assert!(!rendered(&app, 120, 20).contains("loading"));
    }

    #[test]
    fn esc_cancels_survives_a_queued_steer_at_60_columns() {
        let _theme = theme::test_guard();
        let mut app = waiting_on("ollama");
        app.queue_steer("also check the README");
        let title = composer_title(&rendered(&app, 60, 20));
        assert!(title.contains("— Esc cancels"), "{title}");
        assert!(title.contains("1 queued"), "{title}");
    }

    #[test]
    fn a_folded_paste_shows_its_marker_at_every_width() {
        let _theme = theme::test_guard();
        let mut app = App::new(None);
        let pasted: String = (1..=40).map(|n| format!("line {n}\n")).collect();
        app.on_event(&Event::Paste(pasted));
        for width in [60, 80, 120] {
            let screen = rendered(&app, width, 20);
            assert!(
                screen.contains("[pasted 40 lines #1]"),
                "{width}:\n{screen}"
            );
            assert!(!screen.contains("line 1"), "{width}:\n{screen}");
        }
    }

    #[test]
    fn the_cancelled_line_shows_whole_at_every_width() {
        let _theme = theme::test_guard();
        let mut app = App::new(None);
        app.turn_active = true;
        app.on_event(&key(KeyCode::Esc));
        app.turn_active = false;
        for width in [60, 80, 120] {
            let screen = rendered(&app, width, 20);
            assert!(screen.contains(app::TURN_CANCELLED), "{width}:\n{screen}");
        }
    }

    fn picker_with_gpt_4o_in_use(app: &mut App) {
        app.model = "gpt-4o".to_string();
        app.open_model_picker();
        app.model_picker_providers("openai", crate::tui::modelpicker::fixtures::providers());
        app.on_event(&key(KeyCode::Enter));
        app.model_picker_models(crate::tui::modelpicker::fixtures::models(
            "openai",
            crate::session::model_switch::ModelSource::Live,
            &[
                "gpt-4.1",
                "gpt-4o",
                "text-embedding-3-small",
                "bge-reranker-v2",
                "o3",
            ],
            Some("gpt-4o"),
        ));
    }

    #[test]
    fn the_model_in_use_keeps_its_place_and_no_embedding_model_is_offered() {
        let _theme = theme::test_guard();
        let mut app = App::new(None);
        picker_with_gpt_4o_in_use(&mut app);
        let models = frame_rows(&rendered(&app, 80, 16)).join("\n");
        assert_eq!(models, MODEL_PICKER_IN_USE_80, "got:\n{models}");
        for width in [60, 120] {
            let screen = rendered(&app, width, 16);
            let rows = frame_rows(&screen);
            assert_eq!(rows.len(), 3 + 2, "{width}: got:\n{screen}");
            for row in &rows[1..rows.len() - 1] {
                assert!(row.starts_with('│') && row.ends_with('│'), "{width}: {row}");
            }
            assert!(rows[2].starts_with("│▸ gpt-4o"), "{width}: got:\n{screen}");
        }
    }

    const MODEL_PICKER_IN_USE_80: &str = "\
╭ model · openai ──────────────────────────────────────────────────────────╮
│  gpt-4.1                               128k ctx price n/a        tools ✓ │
│▸ gpt-4o                    in use      128k ctx price n/a        tools ✓ │
│  o3                                    128k ctx price n/a        tools ✓ │
╰ ↑↓ select · type filter · Enter switch · ← providers · Esc cancel ───────╯";

    const MODEL_PICKER_PROVIDERS_80: &str = "\
╭ model · provider ────────────────────────────────────────────────────────╮
│▸ OpenAI               ✓ key in environment · in use                      │
│  Ollama               ✓ running · 2 models                               │
│  Anthropic            needs an API key                                   │
│  OpenRouter           one key, many vendors                              │
╰ ↑↓ select · type filter · Enter models · Esc cancel ─────────────────────╯";
    const MODEL_PICKER_MODELS_80: &str = "\
╭ model · openai ──────────────────────────────────────────────────────────╮
│▸ gpt-4.1                   in use      128k ctx price n/a        tools ✓ │
│  gpt-4o                                128k ctx price n/a        tools ✓ │
│  gpt-4o-mini                           128k ctx price n/a        tools ✓ │
│  o3                                    128k ctx price n/a        tools ✓ │
╰ ↑↓ select · type filter · Enter switch · ← providers · Esc cancel ───────╯";
}
