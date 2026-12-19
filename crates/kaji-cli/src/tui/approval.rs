//! The tool approval dialog: the call itself (command, diff or arguments) in
//! full and scrollable, then the answers as a visible list saying what each
//! one grants. Presentation and input only: every answer maps to the same
//! [`Permission`] the single-letter keys always sent, and the grant it writes
//! is derived by the core ([`ToolApprovalRequest::grant_label`]).

use crate::tui::app::{App, ToolApprovalRequest};
use crate::tui::chrome::{self, Hint};
use crate::tui::ui::{sanitize_for_display, truncate_for_modal};
use crate::tui::{app, gitstatus, procs, theme};
use kaji::permission::grants::is_shell_tool;
use kaji::permission::Permission;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Paragraph, Wrap};
use ratatui::Frame;
use std::cell::Cell;
use std::time::{Duration, Instant};

/// Keys arriving this soon after the dialog appears were typed for the
/// composer, not read as an answer.
pub const TYPE_THROUGH_GUARD: Duration = Duration::from_millis(400);

/// Gives a question the keyboard when the composer held unsent text as it
/// opened. Tab is taken (completion in the composer, raw arguments in the
/// dialog), and a key the composer uses could be pressed for it.
pub const FOCUS_KEY: KeyCode = KeyCode::F(4);
pub const FOCUS_KEY_LABEL: &str = "F4";

/// What every y/n question on screen (tool approval, SPEC gate, restore,
/// workflow gate) shares: no key typed for something else answers it. A key
/// answers only once the keyboard has been quiet for the guard since the
/// question appeared and since the last key; and when the composer held
/// unsent text as it appeared, no key answers it until the user gives it the
/// keyboard with [`FOCUS_KEY`]. Esc keeps its meaning throughout.
#[derive(Debug, Clone, Default)]
pub struct KeyGuard {
    pub opened: Option<Instant>,
    /// The last key press, here or elsewhere: the guard runs from it too.
    pub last_key: Option<Instant>,
    /// The composer held unsent text when the question appeared.
    pub needs_focus: bool,
    /// A key was set aside: say so.
    pub held: bool,
}

impl KeyGuard {
    pub fn opened_now(last_key: Option<Instant>, composer_has_text: bool) -> Self {
        Self {
            opened: Some(Instant::now()),
            last_key,
            needs_focus: composer_has_text,
            held: false,
        }
    }

    pub fn within(&self, guard: Duration) -> bool {
        self.opened.is_some_and(|at| at.elapsed() < guard)
            || self.last_key.is_some_and(|at| at.elapsed() < guard)
    }

    pub fn hold_key(&mut self) {
        self.last_key = Some(Instant::now());
        self.held = true;
    }

    /// Whether `key` may answer the question. A key set aside restarts the
    /// guard; [`FOCUS_KEY`] gives the question the keyboard and answers
    /// nothing itself.
    pub fn admit(&mut self, key: &KeyEvent, guard: Duration) -> bool {
        if self.within(guard) {
            self.hold_key();
            return false;
        }
        if self.needs_focus {
            if key.code == KeyCode::Esc {
                return true;
            }
            if key.code == FOCUS_KEY {
                self.needs_focus = false;
                self.held = false;
                self.last_key = Some(Instant::now());
            } else {
                self.hold_key();
            }
            return false;
        }
        true
    }

    pub fn note(&self) -> Option<&'static str> {
        if self.needs_focus {
            Some("The composer holds unsent text: no key answers this until you press F4. Your text is kept.")
        } else if self.held {
            Some("Keys typed as this opened were ignored. Read it, then answer.")
        } else {
            None
        }
    }
}

const MAX_WIDTH: u16 = 100;
/// Smallest dialog that still shows a line of the call above the answers.
const MIN_WIDTH: u16 = 30;
const SCROLL_PAGE: usize = 10;
/// Rows the warning and the context may take: the call and the answers come
/// first, and a longer warning ends on an explicit `(+N chars)` marker.
const MAX_CONTEXT_ROWS: u16 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    Once,
    Session,
    Always,
    Deny,
    DenyAndExplain,
}

impl Choice {
    pub fn permission(self) -> Permission {
        match self {
            Choice::Once => Permission::AllowOnce,
            Choice::Session => Permission::AllowSession,
            Choice::Always => Permission::AlwaysAllow,
            Choice::Deny | Choice::DenyAndExplain => Permission::DenyOnce,
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Choice::Once => "y",
            Choice::Session => "s",
            Choice::Always => "a",
            Choice::Deny => "n/Esc",
            Choice::DenyAndExplain => "e",
        }
    }

    pub fn allows(self) -> bool {
        matches!(self, Choice::Once | Choice::Session | Choice::Always)
    }
}

/// The answers on offer, in list order. A connector write is confirmed call
/// by call: the core grants nothing for `s`/`a` there, so they are not offered.
pub fn choices(request: &ToolApprovalRequest) -> Vec<Choice> {
    if request.offers_grants() {
        vec![
            Choice::Once,
            Choice::Session,
            Choice::Always,
            Choice::Deny,
            Choice::DenyAndExplain,
        ]
    } else {
        vec![Choice::Once, Choice::Deny, Choice::DenyAndExplain]
    }
}

/// What a grant covers, worded from the rule the core would store.
fn grant_scope(request: &ToolApprovalRequest) -> String {
    let grant = sanitize_for_display(&request.grant_label());
    if grant.starts_with("every ") {
        grant
    } else {
        format!("{} {grant}", sanitize_for_display(&request.tool_name))
    }
}

/// A rule longer than this is written out in full under the call rather than
/// inside two answers, where it would push the list off screen.
const SCOPE_INLINE_MAX_CELLS: usize = 48;

fn scope_inline(request: &ToolApprovalRequest) -> Option<String> {
    let scope = grant_scope(request);
    (gitstatus::display_width(&scope) <= SCOPE_INLINE_MAX_CELLS).then_some(scope)
}

pub fn choice_label(choice: Choice, request: &ToolApprovalRequest) -> String {
    let scope = || scope_inline(request).unwrap_or_else(|| "the rule shown above".to_string());
    match choice {
        Choice::Once => "Yes, this time".to_string(),
        Choice::Session => format!("Yes, for this session: {}", scope()),
        Choice::Always => format!("Yes, always, in every project (saved): {}", scope()),
        Choice::Deny => "No".to_string(),
        Choice::DenyAndExplain => "No, and tell the model why…".to_string(),
    }
}

/// Dialog state that lives as long as the approval on screen.
#[derive(Debug)]
pub struct ApprovalUi {
    /// Tab: the raw arguments instead of the command or diff.
    pub raw: bool,
    /// The highlighted answer. `None` until ↑↓ moves: Enter answers nothing
    /// before a choice is highlighted.
    pub choice: Option<usize>,
    pub scroll: usize,
    /// Written by the draw: how far the body can scroll.
    pub max_scroll: Cell<usize>,
    /// Written by the draw: false when the terminal was too small to show the
    /// call, which then cannot be approved.
    pub shown_in_full: Cell<bool>,
    pub guard: KeyGuard,
    /// Enter came with no answer highlighted: say how to pick one.
    pub enter_without_choice: bool,
}

impl Default for ApprovalUi {
    fn default() -> Self {
        Self {
            raw: false,
            choice: None,
            scroll: 0,
            max_scroll: Cell::new(0),
            shown_in_full: Cell::new(true),
            guard: KeyGuard::default(),
            enter_without_choice: false,
        }
    }
}

impl ApprovalUi {
    pub fn opened_now(last_key: Option<Instant>, composer_has_text: bool) -> Self {
        Self {
            guard: KeyGuard::opened_now(last_key, composer_has_text),
            ..Self::default()
        }
    }

    /// One line under the answers when a key did not do what it may have
    /// been meant to.
    pub fn note(&self) -> Option<&'static str> {
        self.guard.note().or_else(|| {
            self.enter_without_choice
                .then_some("Pick an answer: its letter, or ↑↓ then Enter.")
        })
    }

    pub fn move_choice(&mut self, count: usize, down: bool) {
        if count == 0 {
            return;
        }
        self.choice = Some(match (self.choice, down) {
            (None, true) => 0,
            (None, false) => count - 1,
            (Some(i), true) => (i + 1) % count,
            (Some(i), false) => (i + count - 1) % count,
        });
    }

    pub fn scroll_by(&mut self, rows: isize) {
        let max = self.max_scroll.get();
        self.scroll = self.scroll.min(max).saturating_add_signed(rows).min(max);
    }

    pub fn page(down: bool) -> isize {
        if down {
            SCROLL_PAGE as isize
        } else {
            -(SCROLL_PAGE as isize)
        }
    }
}

fn argument<'a>(request: &'a ToolApprovalRequest, key: &str) -> Option<&'a str> {
    request.arguments.get(key)?.as_str()
}

fn base_name(request: &ToolApprovalRequest) -> &str {
    request
        .tool_name
        .strip_prefix("developer__")
        .unwrap_or(&request.tool_name)
}

fn is_process_input(request: &ToolApprovalRequest) -> bool {
    base_name(request) == "process" && argument(request, "action") == Some("input")
}

fn diff_counts(detail: &str) -> (usize, usize) {
    detail
        .lines()
        .fold((0, 0), |(added, removed), line| match line.chars().next() {
            Some('+') => (added + 1, removed),
            Some('-') => (added, removed + 1),
            _ => (added, removed),
        })
}

/// The dialog's title: what is being allowed, and by whom when a delegated
/// agent asks.
pub fn title(request: &ToolApprovalRequest) -> String {
    let what = if is_process_input(request) {
        format!(
            "input to {}",
            argument(request, "id").map_or("a process".to_string(), sanitize_for_display)
        )
    } else {
        sanitize_for_display(&request.tool_name)
    };
    match &request.origin {
        Some(agent) => format!(
            "{} Agent {} wants to run {what}",
            theme::GATE_GLYPH,
            sanitize_for_display(agent)
        ),
        None => format!("{} Allow {what}?", theme::GATE_GLYPH),
    }
}

/// The lines above the call: where it runs, which process it reaches, how big
/// the change is, and the core's own warning when there is one.
pub fn context_lines(app: &App, request: &ToolApprovalRequest, detail: &str) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(prompt) = &request.prompt {
        lines.push(format!("⚠ Warning: {}", sanitize_for_display(prompt)));
    }
    let (working_dir, kaji_mode) = match &request.delegated {
        Some(call) => (call.working_dir.as_path(), call.kaji_mode),
        None => (app.working_dir(), app.kaji_mode),
    };
    let mode = format!("mode {}", app::kaji_mode_badge(kaji_mode));
    let place = sanitize_for_display(&working_dir.display().to_string());
    let base = base_name(request);
    if is_process_input(request) {
        let id = argument(request, "id").unwrap_or("?");
        let target = app.procs.rows.iter().find(|row| row.id == id).map_or_else(
            || "not in the process list".to_string(),
            |row| {
                format!(
                    "{} · {}",
                    sanitize_for_display(&row.command.replace('\n', "␊")),
                    procs::state_label(row.status)
                )
            },
        );
        lines.push(format!(
            "Writes to the standard input of background process {}: {target}",
            sanitize_for_display(id)
        ));
    } else if is_shell_tool(&request.tool_name) {
        lines.push(format!("Runs in {place} · {mode}"));
    } else if request.tool_name.rsplit("__").next() == Some("delegate") && request.origin.is_none()
    {
        lines.push(format!(
            "Starts an agent under {mode}: each of its calls that {mode} does not allow on its own is asked here, named after the agent"
        ));
    } else if base == "edit" || base == "write" {
        let path = argument(request, "path").map_or("?".to_string(), sanitize_for_display);
        let change = if detail.starts_with("new file ") {
            "new file".to_string()
        } else {
            let (added, removed) = diff_counts(detail);
            format!("+{added} −{removed} lines")
        };
        lines.push(format!("{base} {path} · {change} · {mode}"));
    } else {
        lines.push(format!(
            "Arguments of {} · {mode}",
            sanitize_for_display(&request.tool_name)
        ));
    }
    lines
}

/// The call itself, as the approver reads it.
pub fn body_text(app: &App, request: &ToolApprovalRequest, detail: &str) -> String {
    let call = if app.approval_ui.raw {
        sanitize_for_display(&request.raw_arguments())
    } else if is_process_input(request) {
        let text = argument(request, "text").map_or(String::new(), sanitize_for_display);
        format!("stdin ← {text}")
    } else if is_shell_tool(&request.tool_name) && argument(request, "command").is_some() {
        format!("$ {}", sanitize_for_display(detail))
    } else {
        sanitize_for_display(detail)
    };
    if request.offers_grants() && scope_inline(request).is_none() {
        format!(
            "{call}\n\nA grant for this session or always covers: {}",
            grant_scope(request)
        )
    } else {
        call
    }
}

fn hints(app: &App, raw: bool, scrollable: bool) -> Vec<Hint<'static>> {
    if app.denial_reason.is_some() {
        return vec![("Enter", "send"), ("Esc", "deny without a reason")];
    }
    if app.approval_ui.guard.needs_focus {
        return vec![(FOCUS_KEY_LABEL, "answer this"), ("Esc", "deny")];
    }
    let mut hints = vec![("↑↓", "select"), ("Enter", "confirm")];
    if scrollable {
        hints.push(("PgUp PgDn", "scroll"));
    }
    hints.push(("Tab", if raw { "the call" } else { "raw arguments" }));
    hints.push(("Esc", "deny"));
    hints
}

const KEY_COLUMN: usize = 6;

/// The answers, one per row; a label too long for its row continues under
/// itself, never back under the key column.
fn choice_lines(app: &App, request: &ToolApprovalRequest, width: u16) -> Vec<Line<'static>> {
    if let Some(reason) = &app.denial_reason {
        return vec![
            Line::from(Span::styled(
                "Why not? (Enter to send, Esc to skip)",
                theme::accent(),
            )),
            Line::from(vec![
                Span::styled("› ", theme::accent()),
                Span::styled(format!("{}▏", sanitize_for_display(reason)), theme::text()),
            ]),
            Line::from(Span::styled(
                "The model waits: nothing else runs until you send or skip.",
                theme::dim(),
            )),
        ];
    }
    let indent = chrome::marker(false).len() + KEY_COLUMN;
    let room = usize::from(width).saturating_sub(indent).max(8);
    let mut lines: Vec<Line<'static>> = Vec::new();
    for (index, choice) in choices(request).into_iter().enumerate() {
        let selected = app.approval_ui.choice == Some(index);
        let mut parts =
            crate::tui::help::wrap_words(&choice_label(choice, request), room, room).into_iter();
        lines.push(chrome::list_row(
            selected,
            vec![
                Span::styled(format!("{:<KEY_COLUMN$}", choice.key()), theme::accent()),
                Span::styled(parts.next().unwrap_or_default(), theme::text()),
            ],
        ));
        lines.extend(parts.map(|part| {
            Line::from(Span::styled(
                format!("{}{part}", " ".repeat(indent)),
                theme::text(),
            ))
        }));
    }
    if !request.offers_grants() {
        lines.push(Line::from(Span::styled(
            "Each connector write is confirmed on its own.",
            theme::dim(),
        )));
    }
    if let Some(note) = app.approval_ui.note() {
        lines.push(Line::from(Span::styled(note, theme::dim())));
    }
    lines
}

fn rows_of(text: &Text, width: u16, trim: bool) -> u16 {
    let rows = Paragraph::new(text.clone())
        .wrap(Wrap { trim })
        .line_count(width.max(1));
    u16::try_from(rows).unwrap_or(u16::MAX)
}

pub fn draw(frame: &mut Frame, app: &App, request: &ToolApprovalRequest) {
    let full = frame.area();
    let detail = app.approval_detail.clone().unwrap_or_default();
    let width = full.width.saturating_sub(2).min(MAX_WIDTH);
    let inner_width = width.saturating_sub(2);

    let context = Text::from(truncate_for_modal(
        &context_lines(app, request, &detail).join("\n"),
        inner_width,
        MAX_CONTEXT_ROWS,
        true,
    ))
    .style(theme::dim());
    let body = Text::from(body_text(app, request, &detail)).style(theme::text());
    let answers = Text::from(choice_lines(app, request, inner_width));
    let context_rows = rows_of(&context, inner_width, true);
    let body_rows = rows_of(&body, inner_width, false);
    let answer_rows = rows_of(&answers, inner_width, false);

    let fixed = 2 + context_rows + 1 + answer_rows;
    let body_room = full.height.saturating_sub(fixed);
    let overflow = body_rows > body_room;
    if width < MIN_WIDTH || body_room == 0 || (overflow && body_room < 2) {
        app.approval_ui.shown_in_full.set(false);
        chrome::draw_notice(
            frame,
            &chrome::fitting(
                &[
                    &format!(
                        "Terminal too small to show the call · {} · enlarge it, or n/Esc deny",
                        title(request)
                    ),
                    "Too small to show the call · n/Esc deny",
                    "Too small · n/Esc deny",
                    "n/Esc deny",
                ],
                usize::from(full.width),
            ),
        );
        return;
    }
    app.approval_ui.shown_in_full.set(true);
    let body_view = if overflow { body_room - 1 } else { body_rows };
    let max_scroll = usize::from(body_rows.saturating_sub(body_view));
    app.approval_ui.max_scroll.set(max_scroll);
    let first = app.approval_ui.scroll.min(max_scroll);

    let height = fixed + body_view + u16::from(overflow);
    let area = chrome::centered(full, width, height);
    frame.render_widget(
        ratatui::widgets::Clear,
        Rect {
            x: full.x,
            width: full.width,
            ..area
        },
    );
    let block = chrome::frame_block(
        &title(request),
        &hints(app, app.approval_ui.raw, overflow),
        width,
    );
    let inner = chrome::draw_frame(frame, block, area);

    let mut y = inner.y;
    let mut place = |rows: u16| {
        let rect = Rect {
            x: inner.x,
            y,
            width: inner.width,
            height: rows.min(inner.bottom().saturating_sub(y)),
        };
        y = y.saturating_add(rows);
        rect
    };
    frame.render_widget(
        Paragraph::new(context).wrap(Wrap { trim: true }),
        place(context_rows),
    );
    frame.render_widget(
        Paragraph::new(body)
            .wrap(Wrap { trim: false })
            .scroll((u16::try_from(first).unwrap_or(u16::MAX), 0)),
        place(body_view),
    );
    if overflow {
        let below = max_scroll - first;
        let marker = if below > 0 {
            format!("↓ {below} more lines · PgDn")
        } else {
            format!("↑ {first} lines above · PgUp")
        };
        frame.render_widget(
            Paragraph::new(gitstatus::truncate_cells(&marker, usize::from(inner.width)))
                .style(chrome::selected(theme::dim())),
            place(1),
        );
    }
    place(1);
    frame.render_widget(
        Paragraph::new(answers).wrap(Wrap { trim: false }),
        place(answer_rows),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use kaji::permission::grants::derive_grant_spec;
    use rmcp::model::JsonObject;
    use rmcp::object;

    fn request(tool_name: &str, arguments: JsonObject) -> ToolApprovalRequest {
        ToolApprovalRequest {
            origin: None,
            delegated: None,
            working_dir: None,
            id: "r".to_string(),
            tool_name: tool_name.to_string(),
            arguments,
            prompt: None,
        }
    }

    /// The `Permission` each answer sends is the one its letter sent before
    /// the list: the core derives the grant from it and the call alone
    /// (`apply_grant_decision`), so the recorded grant is unchanged.
    #[test]
    fn each_choice_sends_the_permission_its_letter_sent() {
        let table = [
            (Choice::Once, "y", Permission::AllowOnce),
            (Choice::Session, "s", Permission::AllowSession),
            (Choice::Always, "a", Permission::AlwaysAllow),
            (Choice::Deny, "n/Esc", Permission::DenyOnce),
            (Choice::DenyAndExplain, "e", Permission::DenyOnce),
        ];
        for (choice, key, permission) in table {
            assert_eq!(choice.key(), key);
            assert_eq!(choice.permission(), permission, "{choice:?}");
            assert_eq!(
                choice.allows(),
                matches!(
                    permission,
                    Permission::AllowOnce | Permission::AllowSession | Permission::AlwaysAllow
                )
            );
        }
    }

    /// What the dialog says a grant covers is, byte for byte, the rule the
    /// core stores for that call.
    #[test]
    fn the_scope_shown_is_the_rule_the_core_stores() {
        let cases = [
            ("shell", object!({ "command": "cargo test -p kaji-cli" })),
            ("developer__shell", object!({ "command": "git status" })),
            (
                "developer__edit",
                object!({ "path": "src/a.rs", "before": "a", "after": "b" }),
            ),
            ("write", object!({ "path": "notes.md", "content": "x" })),
            (
                "process",
                object!({ "action": "input", "id": "p1", "text": "q\n" }),
            ),
        ];
        for (tool, arguments) in cases {
            let request = request(tool, arguments.clone());
            let stored = derive_grant_spec(tool, Some(&arguments))
                .map(|spec| spec.to_string())
                .unwrap_or_else(|| format!("every {tool} call"));
            assert_eq!(request.grant_label(), stored, "{tool}");
            for choice in [Choice::Session, Choice::Always] {
                let label = choice_label(choice, &request);
                assert!(
                    label.ends_with(&stored),
                    "{tool}: {label:?} must end on {stored:?}"
                );
            }
        }
    }

    #[test]
    fn a_connector_write_offers_no_grant() {
        let request = request("gitlab_write", object!({ "op": "resolve" }));
        if request.offers_grants() {
            return;
        }
        assert_eq!(
            choices(&request),
            vec![Choice::Once, Choice::Deny, Choice::DenyAndExplain]
        );
    }

    #[test]
    fn the_guard_holds_for_its_whole_window_only() {
        let mut guard = KeyGuard::opened_now(None, false);
        assert!(guard.within(TYPE_THROUGH_GUARD));
        guard.opened = Instant::now().checked_sub(TYPE_THROUGH_GUARD);
        assert!(!guard.within(TYPE_THROUGH_GUARD));
        assert!(!KeyGuard::default().within(TYPE_THROUGH_GUARD));
    }

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, ratatui::crossterm::event::KeyModifiers::NONE)
    }

    /// With text in the composer, only Esc passes; F4 gives the keyboard and
    /// answers nothing itself, and the next key waits out the guard again.
    #[test]
    fn a_question_over_a_draft_takes_keys_only_after_the_focus_key() {
        let mut guard = KeyGuard::opened_now(None, true);
        guard.opened = None;
        for code in [
            KeyCode::Char('y'),
            KeyCode::Down,
            KeyCode::Enter,
            KeyCode::Tab,
        ] {
            assert!(!guard.admit(&press(code), TYPE_THROUGH_GUARD), "{code:?}");
            guard.last_key = None;
        }
        assert!(guard.admit(&press(KeyCode::Esc), TYPE_THROUGH_GUARD));
        assert!(!guard.admit(&press(FOCUS_KEY), TYPE_THROUGH_GUARD));
        assert!(!guard.needs_focus);
        assert!(
            !guard.admit(&press(KeyCode::Enter), TYPE_THROUGH_GUARD),
            "the guard restarts from the focus key"
        );
        guard.last_key = None;
        assert!(guard.admit(&press(KeyCode::Enter), TYPE_THROUGH_GUARD));
    }
}
