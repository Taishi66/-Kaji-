//! The `/help` overlay: every command from the one command table, grouped,
//! then the keys, text selection on Linux and macOS, and the status bar.

use crate::tui::app::{App, CommandGroup, COMMANDS};
use crate::tui::chrome;
use crate::tui::{gitstatus, theme};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::Paragraph;
use ratatui::Frame;
use std::cell::Cell;

pub const PAGE: isize = 10;
const MAX_WIDTH: u16 = 110;
const MIN_WIDTH: u16 = 30;
/// Past this a key column would squeeze the descriptions; longer keys wrap.
const KEY_COLUMN_MAX: usize = 22;

#[derive(Debug, Default)]
pub struct HelpView {
    pub scroll: usize,
    /// Written by the draw: how far the text can scroll at this size.
    pub max_scroll: Cell<usize>,
}

impl HelpView {
    pub fn scroll_by(&mut self, rows: isize) {
        let max = self.max_scroll.get();
        self.scroll = self.scroll.min(max).saturating_add_signed(rows).min(max);
    }
}

pub struct Section {
    pub title: &'static str,
    pub rows: Vec<(String, String)>,
}

/// What the two status-bar rows show ([`crate::tui::statusbar`]).
pub const STATUS_BAR_LEGEND: &[(&str, &str)] = &[
    (
        "top row",
        "mode seal · project and Git branch · activity (agents, running tool)",
    ),
    ("model", "the model answering"),
    (
        "ctx",
        "share of the context budget in use (… while refreshing)",
    ),
    ("$", "session cost · $? unknown · ≥$ some calls unpriced"),
    ("last in/out", "tokens of the last model call (cache share)"),
    ("ttfb", "time to the first token of the last call"),
    (
        "tool · agents · procs",
        "the running tool, live agents, background processes",
    ),
];

fn command_rows(group: CommandGroup) -> Vec<(String, String)> {
    COMMANDS
        .iter()
        .filter(|command| command.group == group)
        .map(|command| {
            let desc = if command.aliases.is_empty() {
                command.summary()
            } else {
                format!(
                    "{} · also {}",
                    command.summary(),
                    command.aliases.join(", ")
                )
            };
            (command.name.to_string(), desc)
        })
        .collect()
}

fn key_rows(mouse_enabled: bool) -> Vec<(String, String)> {
    let mut rows: Vec<(&str, &str)> = vec![
        (
            "/",
            "the command list — type to narrow it, ↑↓ and Enter to run",
        ),
        (
            "//",
            "send a line that starts with / as text: //exit → /exit",
        ),
        ("@", "attach a file to the message"),
        ("Enter", "send · Esc interrupts the turn · Ctrl+C quits"),
    ];
    if mouse_enabled {
        rows.extend([
            ("wheel", "scrolls the chat (3 lines per notch)"),
            ("↑/↓", "prompt history"),
        ]);
    } else {
        rows.push(("↑/↓", "scroll the chat a line (mouse capture is off)"));
    }
    rows.extend([
        (
            "PageUp/PageDown",
            "scroll by page · Home/End when the composer is empty",
        ),
        ("Ctrl+↑/↓", "jump to the previous/next turn"),
        (
            "←/→",
            "move the caret · Home/End (or Ctrl+A) line start/end · Ctrl+W deletes a word",
        ),
        (
            "Tab",
            "complete the command name, then its argument (/workflow → the recipes in the folder)",
        ),
        (
            "Ctrl+O",
            "cycle panes (composer → explorer → reader → forge)",
        ),
        (
            "q / Esc",
            "q closes the focused reader; Esc/h/← returns to its explorer, or closes it",
        ),
        (
            "e",
            "edit the file ($EDITOR, host nvim, or a Zellij/tmux pane per KAJI_EDIT_MODE)",
        ),
        (
            "Ctrl+S",
            "steer: send the queued messages into the running turn",
        ),
        (
            "Shift+Tab",
            "cycle the mode (承 approve → 智 smart → 自 auto; chat is not in the cycle)",
        ),
        (
            "g / G",
            "first / last row of a list (mission control, agents pane, /ps, explorer, reader)",
        ),
        (
            "x",
            "stop the selected agent or process (mission control, agents pane, /ps); asks first",
        ),
        (
            "Enter",
            "on a mission control row: view it, follow its output, or decide its gate",
        ),
    ]);
    let mut rows: Vec<(String, String)> = rows
        .into_iter()
        .map(|(key, desc)| (key.to_string(), desc.to_string()))
        .collect();
    rows.extend(shortcut_rows());
    rows
}

/// The keys of the command table, so a key and its command never drift.
fn shortcut_rows() -> Vec<(String, String)> {
    COMMANDS
        .iter()
        .filter_map(|command| {
            let key = command.shortcut?;
            Some((
                key.to_string(),
                format!("{} ({})", command.desc, command.name),
            ))
        })
        .collect()
}

fn selection_rows(mouse_enabled: bool) -> Vec<(String, String)> {
    let rows: Vec<(&str, &str)> = if mouse_enabled {
        vec![
            (
                "Linux",
                "Shift+drag selects; copy with the terminal's shortcut (Ctrl+Shift+C in most)",
            ),
            ("macOS", "Option+drag selects; Cmd+C copies"),
            (
                "either",
                "start kaji with KAJI_MOUSE=0 to select with the plain mouse",
            ),
            ("/copy", "copies the last reply without the mouse"),
        ]
    } else {
        vec![
            (
                "mouse",
                "capture is off (KAJI_MOUSE=0): select with the mouse as usual",
            ),
            (
                "copy",
                "Ctrl+Shift+C in most Linux terminals, Cmd+C on macOS",
            ),
            ("/copy", "copies the last reply without the mouse"),
        ]
    };
    rows.into_iter()
        .map(|(key, desc)| (key.to_string(), desc.to_string()))
        .collect()
}

pub fn sections(mouse_enabled: bool) -> Vec<Section> {
    let mut sections: Vec<Section> = CommandGroup::ALL
        .into_iter()
        .map(|group| Section {
            title: group.label(),
            rows: command_rows(group),
        })
        .filter(|section| !section.rows.is_empty())
        .collect();
    sections.push(Section {
        title: "Keys",
        rows: key_rows(mouse_enabled),
    });
    sections.push(Section {
        title: "Selecting and copying text",
        rows: selection_rows(mouse_enabled),
    });
    sections.push(Section {
        title: "Status bar",
        rows: STATUS_BAR_LEGEND
            .iter()
            .map(|(key, desc)| (key.to_string(), desc.to_string()))
            .collect(),
    });
    sections
}

fn key_column(section: &Section) -> usize {
    section
        .rows
        .iter()
        .map(|(key, _)| gitstatus::display_width(key))
        .filter(|width| *width <= KEY_COLUMN_MAX)
        .max()
        .unwrap_or(0)
}

pub fn lines(mouse_enabled: bool) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for (index, section) in sections(mouse_enabled).into_iter().enumerate() {
        if index > 0 {
            lines.push(Line::default());
        }
        lines.push(Line::from(Span::styled(section.title, theme::title())));
        let column = key_column(&section);
        for (key, desc) in section.rows {
            let pad = column.saturating_sub(gitstatus::display_width(&key));
            lines.push(Line::from(vec![
                Span::styled(format!("  {key}{}   ", " ".repeat(pad)), theme::accent()),
                Span::styled(desc, theme::text()),
            ]));
        }
    }
    lines
}

/// Narrower than this, a description starts on the line under its key.
const MIN_FIRST_ROOM: usize = 8;

/// Greedy word wrap in cells: `first` cells on the first line, `rest` on the
/// others; a word wider than its line is cut.
pub(crate) fn wrap_words(text: &str, first: usize, rest: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut line = String::new();
    for word in text.split(' ') {
        let room = if out.is_empty() { first } else { rest };
        let candidate = if line.is_empty() {
            word.to_string()
        } else {
            format!("{line} {word}")
        };
        if gitstatus::display_width(&candidate) <= room {
            line = candidate;
            continue;
        }
        if !line.is_empty() {
            out.push(std::mem::take(&mut line));
        }
        let room = if out.is_empty() { first } else { rest };
        line = gitstatus::truncate_cells(word, room);
    }
    out.push(line);
    out
}

/// [`lines`] laid out for `width` cells: a description too long for its row
/// continues under itself, never back under the key column.
pub fn wrapped_lines(mouse_enabled: bool, width: usize) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for (index, section) in sections(mouse_enabled).into_iter().enumerate() {
        if index > 0 {
            lines.push(Line::default());
        }
        lines.push(Line::from(Span::styled(
            gitstatus::truncate_cells(section.title, width),
            theme::title(),
        )));
        let column = key_column(&section);
        let indent = match 2 + column + 3 {
            full if width.saturating_sub(full) >= MIN_FIRST_ROOM => full,
            _ => 4.min(width / 2),
        };
        let rest = width.saturating_sub(indent).max(1);
        for (key, desc) in section.rows {
            let pad = column.saturating_sub(gitstatus::display_width(&key));
            let lead = format!("  {key}{}   ", " ".repeat(pad));
            let first_room = width.saturating_sub(gitstatus::display_width(&lead));
            let mut chunks = if first_room >= MIN_FIRST_ROOM {
                wrap_words(&desc, first_room, rest)
            } else {
                lines.push(Line::from(Span::styled(
                    gitstatus::truncate_cells(lead.trim_end(), width),
                    theme::accent(),
                )));
                wrap_words(&desc, rest, rest)
            }
            .into_iter();
            if first_room >= MIN_FIRST_ROOM {
                let first = chunks.next().unwrap_or_default();
                lines.push(Line::from(vec![
                    Span::styled(lead, theme::accent()),
                    Span::styled(first, theme::text()),
                ]));
            }
            for chunk in chunks {
                lines.push(Line::from(vec![
                    Span::raw(" ".repeat(indent)),
                    Span::styled(chunk, theme::text()),
                ]));
            }
        }
    }
    lines
}

pub fn draw(frame: &mut Frame, app: &App) {
    let Some(view) = &app.help else {
        return;
    };
    let full = frame.area();
    let width = full.width.saturating_sub(4).min(MAX_WIDTH);
    let height = full.height.saturating_sub(2);
    if width < MIN_WIDTH || height < 5 {
        chrome::draw_too_small(frame, "the help");
        return;
    }
    let inner_width = width - 2;
    let view_rows = usize::from(height - 2);
    let text = Text::from(wrapped_lines(app.mouse_enabled, usize::from(inner_width)));
    let rows = text.lines.len();
    let paragraph = Paragraph::new(text);
    let max_scroll = rows.saturating_sub(view_rows);
    view.max_scroll.set(max_scroll);
    let first = view.scroll.min(max_scroll);
    let last = (first + view_rows).min(rows);
    let position = format!("{}–{last} of {rows}", first + 1);
    let hints: Vec<chrome::Hint> = vec![
        ("↑↓ PgUp PgDn", "scroll"),
        ("", position.as_str()),
        ("Esc", "close"),
    ];
    let block = chrome::frame_block("help · commands and keys", &hints, width);
    let area = chrome::centered(full, width, height);
    let inner = chrome::draw_frame(frame, block, area);
    frame.render_widget(
        paragraph.scroll((u16::try_from(first).unwrap_or(u16::MAX), 0)),
        inner,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::find_command;
    use kaji::agents::execute_commands::list_commands;
    use ratatui::crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
    use std::collections::HashSet;

    /// A long description wraps under itself: every continuation row starts
    /// at the description column, and no row is wider than the overlay.
    #[test]
    fn a_long_description_continues_under_itself() {
        for width in [28usize, 56, 76, 106] {
            let rows: Vec<String> = wrapped_lines(true, width)
                .iter()
                .map(|line| line.to_string())
                .collect();
            for row in &rows {
                assert!(
                    gitstatus::display_width(row) <= width,
                    "{width}: {row:?} overflows"
                );
            }
            let goal = rows
                .iter()
                .position(|row| row.trim_start().starts_with("/goal"))
                .expect("/goal row");
            let column = rows[goal].find("show goal").expect("description");
            if width < 80 {
                let next = &rows[goal + 1];
                assert!(
                    next.chars().count() > column && next.chars().take(column).all(|c| c == ' '),
                    "{width}: {next:?} starts left of column {column}"
                );
            }
        }
        assert_eq!(
            wrap_words("one two three four", 7, 5),
            vec!["one two", "three", "four"]
        );
    }

    fn plain_text(mouse_enabled: bool) -> String {
        lines(mouse_enabled)
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn key(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn rendered(app: &App, width: u16, height: u16) -> String {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| crate::tui::ui::draw(frame, app))
            .unwrap();
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// One table, so nothing can drift: every command has help text, shows
    /// in the palette and in `/help`, and no two share a name or an alias.
    #[test]
    fn every_command_has_help_and_shows_in_the_palette_and_in_help() {
        let mut seen = HashSet::new();
        for command in COMMANDS {
            for name in std::iter::once(command.name).chain(command.aliases.iter().copied()) {
                assert!(name.starts_with('/'), "{name}");
                assert!(seen.insert(name), "{name} is taken twice");
            }
            assert!(
                !command.desc.trim().is_empty(),
                "{} has no help",
                command.name
            );
        }

        let mut app = App::new(None);
        app.set_input("/");
        let palette: Vec<&str> = app.palette_matches().iter().map(|c| c.name).collect();
        let help = plain_text(true);
        for command in COMMANDS {
            assert!(
                palette.contains(&command.name),
                "{} not in the palette",
                command.name
            );
            assert!(
                help.lines()
                    .any(|row| row.trim_start().starts_with(command.name)
                        && row.contains(&command.summary())),
                "{} not in /help",
                command.name
            );
        }
    }

    /// The agent core's commands work when typed: each one is in the table,
    /// under its own name or as an alias, so the palette offers it.
    #[test]
    fn every_agent_core_command_is_in_the_table() {
        for core in list_commands() {
            let name = format!("/{}", core.name);
            assert!(
                find_command(&name).is_some(),
                "{name} is missing from COMMANDS"
            );
        }
        assert!(find_command("/summarize").is_some_and(|c| c.name == "/compact"));
    }

    #[test]
    fn every_argument_completion_names_a_command_of_the_table() {
        for name in crate::tui::argcomplete::completed_commands() {
            assert!(
                find_command(name).is_some(),
                "{name} completes but is not a command"
            );
        }
    }

    #[test]
    fn typing_an_alias_offers_its_command_first() {
        let mut app = App::new(None);
        app.set_input("/summarize");
        assert_eq!(app.palette_matches()[0].name, "/compact");
        app.set_input("/edit");
        let names: Vec<&str> = app.palette_matches().iter().map(|c| c.name).collect();
        assert_eq!(names, ["/edit", "/editor"]);
    }

    #[test]
    fn help_groups_the_commands_and_explains_keys_and_selection() {
        let text = plain_text(true);
        let mut last = 0;
        for title in [
            "Session",
            "Context & cost",
            "Agents & processes",
            "Files",
            "Settings",
            "Keys",
            "Selecting and copying text",
            "Status bar",
        ] {
            let at = text
                .lines()
                .position(|row| row == title)
                .unwrap_or_else(|| panic!("{title} missing:\n{text}"));
            assert!(at >= last, "{title} out of order");
            last = at;
        }
        for needle in [
            "Shift+drag selects",
            "Option+drag selects",
            "KAJI_MOUSE=0",
            "Ctrl+F",
            "/compact",
            "also /summarize",
            "≥$",
            "ttfb",
            "chat is not in the cycle",
            "show active agents (/forge)",
            "/forge",
            "→ forge",
            "copies the last reply without the mouse",
        ] {
            assert!(text.contains(needle), "{needle} missing:\n{text}");
        }
        assert!(text.contains("wheel"), "{text}");
        assert!(
            !text.chars().any(|c| ('\u{e000}'..='\u{f8ff}').contains(&c)),
            "plain text, readable on a terminal without the icon font"
        );
        let without_mouse = plain_text(false);
        assert!(!without_mouse.contains("wheel"), "{without_mouse}");
        assert!(without_mouse.contains("capture is off"), "{without_mouse}");
    }

    /// A command's key comes from its row in the table: `/help` lists it
    /// under Keys and beside the command, the palette beside the command,
    /// and no two commands claim the same key.
    #[test]
    fn every_shortcut_in_the_table_shows_in_help_and_in_the_palette() {
        let text = plain_text(true);
        let keys = text
            .split("\nKeys\n")
            .nth(1)
            .expect("a Keys section")
            .to_string();
        let mut app = App::new(None);
        app.set_input("/");
        let palette: Vec<String> = app.palette_matches().iter().map(|c| c.summary()).collect();
        let mut seen = HashSet::new();
        for command in COMMANDS {
            let Some(key) = command.shortcut else {
                continue;
            };
            assert!(seen.insert(key), "{key} is claimed twice");
            assert!(
                keys.lines().any(|row| row.trim_start().starts_with(key)
                    && row.contains(&format!("({})", command.name))),
                "{key} for {} missing from Keys:\n{keys}",
                command.name
            );
            assert!(
                palette.iter().any(|row| row.ends_with(&format!("({key})"))),
                "{key} missing from the palette"
            );
        }
        let mission = find_command("/mission").expect("/mission is in the table");
        assert_eq!(mission.shortcut, Some("Ctrl+T"));
        assert!(keys.contains("Ctrl+T"), "{keys}");
    }

    #[test]
    fn help_opens_as_an_overlay_that_scrolls_and_closes() {
        let _theme = theme::test_guard();
        let mut app = App::new(None);
        app.set_input("/help");
        assert_eq!(
            app.on_event(&key(KeyCode::Enter)),
            crate::tui::app::Action::Help
        );
        app.open_help();

        for (width, height) in [(60u16, 20u16), (80, 24), (120, 40)] {
            let screen = rendered(&app, width, height);
            assert!(
                screen.contains("help · commands and keys"),
                "{width}x{height}\n{screen}"
            );
            assert!(screen.contains("Esc close"), "{width}x{height}\n{screen}");
            assert!(screen.contains("Session"), "{width}x{height}\n{screen}");
            assert!(screen.contains("/sdd"), "{width}x{height}\n{screen}");
        }

        let top = rendered(&app, 80, 24);
        app.on_event(&key(KeyCode::End));
        let bottom = rendered(&app, 80, 24);
        assert_ne!(top, bottom);
        assert!(bottom.contains("ttfb"), "{bottom}");
        app.on_event(&Event::Paste("y".to_string()));
        assert!(
            app.input.is_empty(),
            "a paste lands nowhere behind the help"
        );

        app.on_event(&key(KeyCode::Esc));
        assert!(app.help.is_none());
    }

    #[test]
    fn help_too_small_to_draw_says_so() {
        let mut app = App::new(None);
        app.open_help();
        let screen = rendered(&app, 40, 4);
        assert!(
            screen.contains("Terminal too small · Esc close"),
            "{screen}"
        );
    }

    #[test]
    fn help_rows_align_their_descriptions_within_a_section() {
        let text = plain_text(true);
        let column = |name: &str, desc: &str| {
            let row = text
                .lines()
                .find(|row| row.trim_start().starts_with(name))
                .unwrap_or_else(|| panic!("{name}"));
            row.find(desc).unwrap_or_else(|| panic!("{desc} in {row}"))
        };
        assert_eq!(
            column("/sdd", "start a task plan"),
            column("/checkpoints", "list saved snapshots")
        );
    }
}
