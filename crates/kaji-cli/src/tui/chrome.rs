//! The one look every list, overlay and modal shares: a rounded frame with
//! the title on top and the key hints in the bottom border, `▸` plus reverse
//! video on the selected row, and a visible notice when the terminal is too
//! small to draw the overlay that still owns the keyboard.
//!
//! Key names are `↑↓`, `Enter`, `Esc`, `Tab`; a hint is a key then its verb,
//! hints are separated by ` · ` and `Esc` comes last.

use crate::tui::{gitstatus, theme};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::symbols::border;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph, Wrap};
use ratatui::Frame;

pub const SELECTED_MARKER: &str = "▸ ";
pub const UNSELECTED_MARKER: &str = "  ";
const HINT_SEPARATOR: &str = " · ";

/// A key and what it does here. An empty key leaves the verb alone, for a
/// position such as `3/20`.
pub type Hint<'a> = (&'a str, &'a str);

/// `KAJI_GLYPHS=ascii`: the frame and the marker drawn in plain ASCII.
pub const ASCII_SELECTED_MARKER: &str = "> ";
pub const ASCII_BORDER: border::Set<'static> = border::Set {
    top_left: "+",
    top_right: "+",
    bottom_left: "+",
    bottom_right: "+",
    vertical_left: "|",
    vertical_right: "|",
    horizontal_top: "-",
    horizontal_bottom: "-",
};

pub fn marker(selected: bool) -> &'static str {
    if selected {
        SELECTED_MARKER
    } else {
        UNSELECTED_MARKER
    }
}

pub fn glyph_marker(selected: bool, ascii: bool) -> &'static str {
    match (selected, ascii) {
        (true, true) => ASCII_SELECTED_MARKER,
        _ => marker(selected),
    }
}

/// Reverse video carries the selection on a terminal without colour; the
/// marker carries it for a screen reader or a copy of the screen.
pub fn selected(style: Style) -> Style {
    style.add_modifier(Modifier::REVERSED)
}

/// One row of a list: the marker, then `spans`, the whole row reversed when
/// it is the selection.
pub fn list_row(is_selected: bool, spans: Vec<Span<'static>>) -> Line<'static> {
    let mut row = vec![Span::styled(marker(is_selected), theme::accent())];
    row.extend(spans);
    if is_selected {
        row = row
            .into_iter()
            .map(|span| {
                let style = selected(span.style);
                span.style(style)
            })
            .collect();
    }
    Line::from(row)
}

fn hint_text(hint: &Hint) -> String {
    match (hint.0.is_empty(), hint.1.is_empty()) {
        (true, _) => hint.1.to_string(),
        (false, true) => hint.0.to_string(),
        (false, false) => format!("{} {}", hint.0, hint.1),
    }
}

/// The hints as they fit in `width` cells: whole hints are dropped from the
/// right, the last one (`Esc …`) is always kept; then only the keys remain;
/// then the text is cut.
pub fn key_hints(hints: &[Hint], width: usize) -> String {
    let Some((last, rest)) = hints.split_last() else {
        return String::new();
    };
    for kept in (0..=rest.len()).rev() {
        let text = rest[..kept]
            .iter()
            .chain(std::iter::once(last))
            .map(hint_text)
            .collect::<Vec<_>>()
            .join(HINT_SEPARATOR);
        if gitstatus::display_width(&text) <= width {
            return text;
        }
    }
    let keys = hints
        .iter()
        .filter(|hint| !hint.0.is_empty())
        .map(|hint| hint.0)
        .collect::<Vec<_>>()
        .join(" ");
    gitstatus::truncate_cells(&keys, width)
}

/// The bottom-border line of a frame `outer_width` cells wide.
pub fn footer(hints: &[Hint], outer_width: u16) -> Line<'static> {
    let room = usize::from(outer_width.saturating_sub(4));
    let text = key_hints(hints, room);
    if text.is_empty() {
        return Line::default();
    }
    Line::from(Span::styled(format!(" {text} "), theme::dim()))
}

/// The frame of every overlay and modal, `outer_width` cells wide.
pub fn frame_block(title: &str, hints: &[Hint], outer_width: u16) -> Block<'static> {
    titled_block(title, footer(hints, outer_width), outer_width)
}

/// [`frame_block`] for a footer that is not a list of hints, such as a
/// question waiting for its answer.
pub fn titled_block(title: &str, footer: Line<'static>, outer_width: u16) -> Block<'static> {
    let room = usize::from(outer_width.saturating_sub(4));
    let title = gitstatus::truncate_cells(title, room);
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme::border_active())
        .title(Span::styled(format!(" {title} "), theme::title()))
        .title_bottom(footer)
}

/// Draws `block` over `area`, clearing what is beneath, and returns the
/// inside.
pub fn draw_frame(frame: &mut Frame, block: Block<'static>, area: Rect) -> Rect {
    let inner = block.inner(area);
    clear(frame, area);
    frame.render_widget(block, area);
    inner
}

/// Clears `area`, and a wide glyph just left of it whose second cell `area`
/// takes: a terminal shows nothing in a cell a wide glyph covers, so the
/// first column drawn there (a frame's corner) would vanish under it.
pub fn clear(frame: &mut Frame, area: Rect) {
    frame.render_widget(Clear, area);
    let Some(left) = area.x.checked_sub(1) else {
        return;
    };
    let buffer = frame.buffer_mut();
    for y in area.top()..area.bottom() {
        if let Some(cell) = buffer.cell_mut((left, y)) {
            if gitstatus::display_width(cell.symbol()) > 1 {
                cell.set_symbol(" ");
            }
        }
    }
}

/// `KAJI_GLYPHS=ascii` asks for plain ASCII glyphs.
pub fn ascii_glyphs_requested(value: Option<&std::ffi::OsStr>) -> bool {
    value.is_some_and(|value| value == "ascii")
}

/// The ASCII stand-in for a glyph the interface draws, as wide as the glyph:
/// two characters for a kanji, one otherwise. `None` for anything else, so
/// text the user or a tool wrote is left as it is.
fn ascii_stand_in(symbol: &str) -> Option<&'static str> {
    let mut chars = symbol.chars();
    let (Some(c), None) = (chars.next(), chars.next()) else {
        return None;
    };
    Some(match c {
        '─' | '━' | '═' | '╌' | '┄' | '—' | '–' | '−' | '▀' | '⊘' => "-",
        '│' | '┃' | '║' | '╎' | '┆' | '▏' | '▎' | '▍' | '▌' | '▋' | '▊' => {
            "|"
        }
        '╭' | '╮' | '╰' | '╯' | '┌' | '┐' | '└' | '┘' | '├' | '┤' | '┬' | '┴' | '┼' | '╔' | '╗'
        | '╚' | '╝' | '✓' | '✚' => "+",
        '·' | '…' | '○' | '░' => ".",
        '•' | '●' | '⠋' | '⠙' | '⠹' | '⠸' | '⠼' | '⠴' | '⠦' | '⠧' | '⠇' | '⠏' => {
            "*"
        }
        '◦' | '◐' | '◓' | '◑' | '◒' => "o",
        '▸' | '▶' | '›' | '⟩' | '→' | '≥' => ">",
        '‹' | '←' => "<",
        '↑' => "^",
        '↓' | '▼' => "v",
        '‖' => "=",
        '✗' => "x",
        '◔' | '⌕' => "?",
        '⚠' => "!",
        '≈' => "~",
        '␊' => "/",
        '█' => "#",
        '鍛' => "ka",
        '冶' => "ji",
        '自' => "A ",
        '承' => "P ",
        '智' => "S ",
        '話' => "C ",
        '樹' => "E ",
        '巻' => "V ",
        '在' => "@ ",
        '列' => "Q ",
        '工' => "T ",
        '刻' => "t ",
        '門' => "G ",
        '炭' => "# ",
        '火' => "* ",
        '思' => "~ ",
        '炉' => "F ",
        '遣' => "& ",
        '画' => "I ",
        '目' => "go",
        '標' => "al",
        '\u{e000}'..='\u{f8ff}' => " ",
        _ => return None,
    })
}

/// Rewrites every glyph of the drawn frame in ASCII, cell for cell, so no
/// width changes and nothing moves.
pub fn to_ascii(buffer: &mut ratatui::buffer::Buffer) {
    let area = buffer.area;
    for y in area.top()..area.bottom() {
        let mut x = area.left();
        while x < area.right() {
            let symbol = buffer[(x, y)].symbol().to_string();
            let width = gitstatus::display_width(&symbol).max(1);
            if let Some(stand_in) = ascii_stand_in(&symbol) {
                for (offset, c) in stand_in.chars().enumerate() {
                    let column = x + offset as u16;
                    if column < area.right() {
                        buffer[(column, y)].set_char(c);
                    }
                }
            }
            x += width as u16;
        }
    }
}

/// A rectangle of `width`×`height` centred in `full`, shrunk to fit.
pub fn centered(full: Rect, width: u16, height: u16) -> Rect {
    let width = width.min(full.width);
    let height = height.min(full.height);
    Rect {
        x: full.x + (full.width - width) / 2,
        y: full.y + (full.height - height) / 2,
        width,
        height,
    }
}

/// The area of a modal whose body is `body`: as wide as the terminal allows
/// up to `max_width`, as tall as the wrapped body plus the frame.
pub fn modal_area(full: Rect, body: &str, max_width: u16) -> Rect {
    let width = full.width.saturating_sub(4).min(max_width).max(1);
    let rows = Paragraph::new(body)
        .wrap(Wrap { trim: true })
        .line_count(width.saturating_sub(2).max(1));
    let height = u16::try_from(rows).unwrap_or(u16::MAX).saturating_add(2);
    centered(full, width, height)
}

/// What an overlay draws when it cannot draw itself: it still owns the
/// keyboard, so the screen has to say so and how to leave.
pub fn draw_too_small(frame: &mut Frame, what: &str) {
    let width = usize::from(frame.area().width);
    draw_notice(frame, &too_small_text(what, width));
}

/// The too-small notice for `width` cells: the way out (`Esc close`) is the
/// last thing to go.
pub fn too_small_text(what: &str, width: usize) -> String {
    fitting(
        &[
            &format!("Terminal too small · Esc close · {what}"),
            "Terminal too small · Esc close",
            "Too small · Esc close",
            "Esc close",
        ],
        width,
    )
}

/// The first notice that fits a `width`-cell notice row (one blank cell
/// each side), else the last one cut.
pub fn fitting(candidates: &[&str], width: usize) -> String {
    let room = width.saturating_sub(2);
    candidates
        .iter()
        .find(|text| gitstatus::display_width(text) <= room)
        .or(candidates.last())
        .map(|text| gitstatus::truncate_cells(text, room))
        .unwrap_or_default()
}

/// One reversed line across the middle of the screen.
pub fn draw_notice(frame: &mut Frame, notice: &str) {
    let full = frame.area();
    if full.width == 0 || full.height == 0 {
        return;
    }
    let text = gitstatus::truncate_cells(&format!(" {notice} "), usize::from(full.width));
    let row = Rect {
        x: full.x,
        y: full.y + full.height / 2,
        width: full.width,
        height: 1,
    };
    frame.render_widget(Clear, row);
    frame.render_widget(Paragraph::new(text).style(selected(theme::title())), row);
}

#[cfg(test)]
mod tests {
    use super::*;

    const PS: &[Hint] = &[
        ("↑↓", "select"),
        ("Enter", "open"),
        ("x", "stop"),
        ("Esc", "close"),
    ];

    #[test]
    fn hints_read_key_then_verb_and_end_with_esc() {
        assert_eq!(
            key_hints(PS, 80),
            "↑↓ select · Enter open · x stop · Esc close"
        );
    }

    #[test]
    fn the_too_small_notice_keeps_the_way_out_at_every_width() {
        assert_eq!(
            too_small_text("the help", 80),
            "Terminal too small · Esc close · the help"
        );
        assert_eq!(
            too_small_text("the help", 34),
            "Terminal too small · Esc close"
        );
        assert_eq!(too_small_text("the help", 28), "Too small · Esc close");
        assert_eq!(too_small_text("the help", 12), "Esc close");
        let tiny = too_small_text("the help", 6);
        assert!(tiny.starts_with("Esc") && gitstatus::display_width(&tiny) <= 4);
    }

    #[test]
    fn narrow_hints_drop_from_the_right_but_keep_esc() {
        assert_eq!(key_hints(PS, 40), "↑↓ select · Enter open · Esc close");
        assert_eq!(key_hints(PS, 25), "↑↓ select · Esc close");
        assert_eq!(key_hints(PS, 20), "Esc close");
        assert_eq!(key_hints(PS, 9), "Esc close");
        assert_eq!(key_hints(PS, 8), "↑↓ Ente…");
    }

    #[test]
    fn every_width_fits() {
        for width in 0..60 {
            assert!(gitstatus::display_width(&key_hints(PS, width)) <= width);
        }
    }

    #[test]
    fn a_position_is_shown_without_a_key() {
        let hints = [("↑↓", "select"), ("", "3/20"), ("Esc", "close")];
        assert_eq!(key_hints(&hints, 60), "↑↓ select · 3/20 · Esc close");
    }

    #[test]
    fn the_selected_row_carries_the_marker_and_reverse_video() {
        let row = list_row(true, vec![Span::raw("README.md")]);
        assert_eq!(row.spans[0].content, SELECTED_MARKER);
        assert!(row
            .spans
            .iter()
            .all(|span| span.style.add_modifier.contains(Modifier::REVERSED)));
        let row = list_row(false, vec![Span::raw("README.md")]);
        assert_eq!(row.spans[0].content, UNSELECTED_MARKER);
        assert!(row
            .spans
            .iter()
            .all(|span| !span.style.add_modifier.contains(Modifier::REVERSED)));
    }
}
