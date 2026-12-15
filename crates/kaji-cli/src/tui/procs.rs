//! `/ps`: the session's background processes, as a visible list. Enter
//! follows the output of the selected one, `x` then `y` stops it. Fed by the
//! event loop's one-second beat, which also announces in the transcript a
//! process that ended without the model stopping it.
//!
//! Every function that decides what the screen says is pure, so the list,
//! the tail and the notices are tested at fixed widths without a terminal.

use crate::tui::chrome::{key_hints, Hint};
use crate::tui::gitstatus;
use crate::tui::ui::sanitize_for_display;
use kaji::agents::platform_extensions::developer::process::{
    Exit, ProcessOutput, ProcessSnapshot, ProcessStatus, StopOrigin,
};
use std::collections::{HashSet, VecDeque};
use std::time::Duration;

/// Output lines the tail keeps for scrolling back, the newest ones.
pub const TAIL_KEEP: usize = 2_000;
const NOTICE_COMMAND_CELLS: usize = 32;
const PAGE: usize = 10;
const INDENT: &str = "      ";

pub const LIST_HINTS: &[Hint] = &[
    ("↑↓", "select"),
    ("Enter", "output"),
    ("x", "stop"),
    ("Esc", "close"),
];
const TAIL_SCROLL: Hint = ("↑↓ PgUp PgDn", "scroll");
const TAIL_FOLLOW: Hint = ("End", "follow");
const TAIL_STOP: Hint = ("x", "stop");
const TAIL_BACK: Hint = ("Esc", "back");

#[derive(Debug, Default)]
pub struct ProcsState {
    pub rows: Vec<ProcessSnapshot>,
    /// Ids seen running at the previous beat.
    running: HashSet<String>,
    /// Ids whose end was already dealt with, announced or not.
    settled: HashSet<String>,
    pub panel: Option<ProcsPanel>,
}

#[derive(Debug, Default)]
pub struct ProcsPanel {
    pub selected: usize,
    pub tail: Option<Tail>,
    /// The process a `y` would stop; any other key forgets it.
    pub confirm_stop: Option<String>,
}

#[derive(Debug, Default)]
pub struct Tail {
    pub id: String,
    pub lines: VecDeque<String>,
    /// The next line number to ask for.
    pub next: u64,
    /// Lines before the first kept one that are no longer available here.
    pub dropped: u64,
    /// Lines scrolled up from the newest; 0 follows new output.
    pub scroll: usize,
}

/// What a key did to the panel, for the event loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PanelKey {
    Nothing,
    /// The view needs fresh data now rather than at the next beat.
    Refresh,
    Stop(String),
}

fn is_live(status: ProcessStatus) -> bool {
    matches!(status, ProcessStatus::Running | ProcessStatus::Stopping)
}

impl ProcsState {
    pub fn running_count(&self) -> usize {
        self.rows.iter().filter(|row| is_live(row.status)).count()
    }

    /// The beat keeps polling while something can still change on screen.
    pub fn watching(&self) -> bool {
        self.panel.is_some() || self.running_count() > 0
    }

    pub fn open(&mut self) {
        self.panel = Some(ProcsPanel::default());
    }

    /// Takes a fresh snapshot and returns the transcript notices it calls
    /// for: one per process that ended on its own, or was stopped by the
    /// user. A stop by the model is already in its own tool result.
    pub fn apply_snapshot(&mut self, rows: Vec<ProcessSnapshot>) -> Vec<String> {
        let mut notices = Vec::new();
        for row in &rows {
            let ProcessStatus::Exited { exit, stopped_by } = row.status else {
                self.running.insert(row.id.clone());
                continue;
            };
            let was_running = self.running.remove(&row.id);
            if !self.settled.insert(row.id.clone()) {
                continue;
            }
            let unseen = was_running || !row.exit_reported;
            if let Some(notice) = exit_notice(row, exit, stopped_by).filter(|_| unseen) {
                notices.push(notice);
            }
        }
        self.rows = rows;
        if let Some(panel) = self.panel.as_mut() {
            panel.selected = panel.selected.min(self.rows.len().saturating_sub(1));
        }
        notices
    }

    /// The process whose output the open tail wants, and from which line.
    pub fn tail_request(&self) -> Option<(String, u64)> {
        let tail = self.panel.as_ref()?.tail.as_ref()?;
        Some((tail.id.clone(), tail.next))
    }

    pub fn apply_output(&mut self, id: &str, output: ProcessOutput) {
        let Some(tail) = self
            .panel
            .as_mut()
            .and_then(|panel| panel.tail.as_mut())
            .filter(|tail| tail.id == id)
        else {
            return;
        };
        tail.dropped += output.first.saturating_sub(tail.next);
        let added = output.lines.len();
        tail.lines.extend(output.lines);
        tail.next = output.end;
        while tail.lines.len() > TAIL_KEEP {
            tail.lines.pop_front();
            tail.dropped += 1;
        }
        if tail.scroll > 0 {
            tail.scroll = (tail.scroll + added).min(tail.lines.len());
        }
    }

    fn selected_row(&self) -> Option<&ProcessSnapshot> {
        let panel = self.panel.as_ref()?;
        let id = match &panel.tail {
            Some(tail) => tail.id.as_str(),
            None => self.rows.get(panel.selected)?.id.as_str(),
        };
        self.rows.iter().find(|row| row.id == id)
    }

    /// `y` stops the process the question was about; any other key only
    /// drops the question.
    pub fn key(&mut self, code: PanelCode) -> PanelKey {
        let stoppable = self
            .selected_row()
            .filter(|row| row.status == ProcessStatus::Running)
            .map(|row| row.id.clone());
        let rows = self.rows.len();
        let Some(panel) = self.panel.as_mut() else {
            return PanelKey::Nothing;
        };
        if let Some(id) = panel.confirm_stop.take() {
            return if code == PanelCode::Confirm {
                PanelKey::Stop(id)
            } else {
                PanelKey::Nothing
            };
        }
        if code == PanelCode::Stop {
            panel.confirm_stop = stoppable;
            return PanelKey::Nothing;
        }
        if let Some(tail) = panel.tail.as_mut() {
            let top = tail.lines.len();
            match code {
                PanelCode::Up => tail.scroll = (tail.scroll + 1).min(top),
                PanelCode::Down => tail.scroll = tail.scroll.saturating_sub(1),
                PanelCode::PageUp => tail.scroll = (tail.scroll + PAGE).min(top),
                PanelCode::PageDown => tail.scroll = tail.scroll.saturating_sub(PAGE),
                PanelCode::Home => tail.scroll = top,
                PanelCode::End => tail.scroll = 0,
                PanelCode::Back => panel.tail = None,
                _ => {}
            }
            return PanelKey::Nothing;
        }
        match code {
            PanelCode::Up if rows > 0 => panel.selected = (panel.selected + rows - 1) % rows,
            PanelCode::Down if rows > 0 => panel.selected = (panel.selected + 1) % rows,
            PanelCode::Home => panel.selected = 0,
            PanelCode::End => panel.selected = rows.saturating_sub(1),
            PanelCode::Open => {
                if let Some(row) = self.rows.get(panel.selected) {
                    panel.tail = Some(Tail {
                        id: row.id.clone(),
                        ..Tail::default()
                    });
                    return PanelKey::Refresh;
                }
            }
            PanelCode::Back => self.panel = None,
            _ => {}
        }
        PanelKey::Nothing
    }
}

/// The keys the panel understands, decoupled from crossterm.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PanelCode {
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
    Open,
    Stop,
    Confirm,
    Back,
    Other,
}

/// `2 procs` while something runs, nothing at zero.
pub fn count_label(running: usize) -> Option<String> {
    match running {
        0 => None,
        1 => Some("1 proc".to_string()),
        count => Some(format!("{count} procs")),
    }
}

pub fn age(elapsed: Duration) -> String {
    let seconds = elapsed.as_secs();
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3600 {
        format!("{}m{:02}s", seconds / 60, seconds % 60)
    } else {
        format!("{}h{:02}m", seconds / 3600, (seconds % 3600) / 60)
    }
}

pub fn state_label(status: ProcessStatus) -> String {
    match status {
        ProcessStatus::Running => "running".to_string(),
        ProcessStatus::Stopping => "stopping".to_string(),
        ProcessStatus::Exited {
            stopped_by: Some(StopOrigin::User),
            ..
        } => "stopped".to_string(),
        ProcessStatus::Exited { exit, .. } => exit.describe(),
    }
}

fn one_line(text: &str) -> String {
    sanitize_for_display(&text.replace('\t', "    ")).replace('\n', " ")
}

fn exit_notice(
    row: &ProcessSnapshot,
    exit: Exit,
    stopped_by: Option<StopOrigin>,
) -> Option<String> {
    let command = gitstatus::truncate_cells(&one_line(&row.command), NOTICE_COMMAND_CELLS);
    match stopped_by {
        None => Some(format!(
            "process {} {} — {command}",
            row.id,
            exit.describe()
        )),
        Some(StopOrigin::User) => Some(format!(
            "process {} stopped by you ({}) — {command}",
            row.id,
            exit.describe()
        )),
        Some(StopOrigin::Model | StopOrigin::Shutdown) => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Selected,
    Plain,
    Dim,
}

/// Two lines per process, the selected one marked: its id, state, age and
/// command, then its last output line. Every line fits in `width` cells.
pub fn list_lines(rows: &[ProcessSnapshot], selected: usize, width: usize) -> Vec<(String, Tone)> {
    let state_width = rows
        .iter()
        .map(|row| gitstatus::display_width(&state_label(row.status)))
        .max()
        .unwrap_or(0);
    let mut lines = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        let is_selected = index == selected;
        let marker = if is_selected { "▸" } else { " " };
        let head = format!(
            "{marker} {:<4} {:<state_width$} {:>6}  {}",
            row.id,
            state_label(row.status),
            age(row.age),
            one_line(&row.command)
        );
        let last = row
            .last_line
            .as_deref()
            .map(one_line)
            .unwrap_or_else(|| "(no output yet)".to_string());
        lines.push((
            gitstatus::truncate_cells(&head, width),
            if is_selected {
                Tone::Selected
            } else {
                Tone::Plain
            },
        ));
        lines.push((
            gitstatus::truncate_cells(&format!("{INDENT}{last}"), width),
            Tone::Dim,
        ));
    }
    lines
}

/// The title of the tail: which process, and in what state.
pub fn tail_title(row: Option<&ProcessSnapshot>, id: &str, width: usize) -> String {
    let title = match row {
        Some(row) => format!(
            " {id} · {} · {} ",
            state_label(row.status),
            one_line(&row.command)
        ),
        None => format!(" {id} "),
    };
    gitstatus::truncate_cells(&title, width)
}

/// The `height` rows of output the tail shows: the newest ones while it
/// follows, an earlier window once scrolled up.
pub fn tail_lines(tail: &Tail, width: usize, height: usize) -> Vec<String> {
    if height == 0 {
        return Vec::new();
    }
    let kept = tail.lines.len();
    let end = kept.saturating_sub(tail.scroll).max(height.min(kept));
    let start = end.saturating_sub(height);
    let mut lines: Vec<String> = tail
        .lines
        .range(start..end)
        .map(|line| gitstatus::truncate_cells(&one_line(line), width))
        .collect();
    if start == 0 && tail.dropped > 0 && lines.len() == height {
        lines.remove(0);
    }
    if start == 0 && tail.dropped > 0 {
        lines.insert(
            0,
            gitstatus::truncate_cells(
                &format!("… {} earlier lines are no longer kept", tail.dropped),
                width,
            ),
        );
    }
    if lines.is_empty() {
        lines.push("(no output yet)".to_string());
    }
    lines
}

pub fn footer(panel: &ProcsPanel, width: usize) -> String {
    match (&panel.confirm_stop, &panel.tail) {
        (Some(id), _) => gitstatus::truncate_cells(
            &format!("stop {id}? y: TERM then KILL · other key: keep it"),
            width,
        ),
        (None, Some(tail)) if tail.scroll > 0 => {
            let newer = format!("{} newer", tail.scroll);
            key_hints(
                &[TAIL_SCROLL, TAIL_FOLLOW, TAIL_STOP, ("", &newer), TAIL_BACK],
                width,
            )
        }
        (None, Some(_)) => key_hints(&[TAIL_SCROLL, TAIL_FOLLOW, TAIL_STOP, TAIL_BACK], width),
        (None, None) => key_hints(LIST_HINTS, width),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_case::test_case;

    fn row(id: &str, status: ProcessStatus, command: &str, last: Option<&str>) -> ProcessSnapshot {
        ProcessSnapshot {
            id: id.to_string(),
            command: command.to_string(),
            pid: 4242,
            status,
            age: Duration::from_secs(125),
            last_line: last.map(str::to_string),
            exit_reported: false,
        }
    }

    fn rows() -> Vec<ProcessSnapshot> {
        vec![
            row(
                "p1",
                ProcessStatus::Running,
                "npm run dev -- --host 127.0.0.1 --port 5173",
                Some("  ➜  Local:   http://127.0.0.1:5173/"),
            ),
            row(
                "p2",
                ProcessStatus::Exited {
                    exit: Exit::Code(101),
                    stopped_by: None,
                },
                "cargo test --workspace",
                Some("test result: FAILED. 3 passed; 1 failed"),
            ),
            row(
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

    fn texts(lines: &[(String, Tone)]) -> Vec<&str> {
        lines.iter().map(|(text, _)| text.as_str()).collect()
    }

    #[test]
    fn the_list_at_80_columns() {
        assert_eq!(
            texts(&list_lines(&rows(), 0, 74)),
            [
                "▸ p1   running     2m05s  npm run dev -- --host 127.0.0.1 --port 5173",
                "        ➜  Local:   http://127.0.0.1:5173/",
                "  p2   exited 101  2m05s  cargo test --workspace",
                "      test result: FAILED. 3 passed; 1 failed",
                "  p3   stopped     2m05s  python3 -m http.server 8000",
                "      (no output yet)",
            ]
        );
    }

    #[test]
    fn the_list_at_60_columns_cuts_rather_than_wraps() {
        assert_eq!(
            texts(&list_lines(&rows(), 1, 54)),
            [
                "  p1   running     2m05s  npm run dev -- --host 127.0…",
                "        ➜  Local:   http://127.0.0.1:5173/",
                "▸ p2   exited 101  2m05s  cargo test --workspace",
                "      test result: FAILED. 3 passed; 1 failed",
                "  p3   stopped     2m05s  python3 -m http.server 8000",
                "      (no output yet)",
            ]
        );
    }

    #[test_case(60; "width_60")]
    #[test_case(80; "width_80")]
    #[test_case(120; "width_120")]
    fn every_list_line_fits_and_the_selection_is_marked(columns: usize) {
        let width = columns - 6;
        let lines = list_lines(&rows(), 2, width);
        assert_eq!(lines.len(), 6);
        for (text, _) in &lines {
            assert!(gitstatus::display_width(text) <= width, "{columns}: {text}");
            assert!(!text.contains('\n'));
        }
        assert_eq!(lines[4].1, Tone::Selected);
        assert!(lines[4].0.starts_with("▸ p3"), "{columns}");
        assert!(
            lines
                .iter()
                .filter(|(text, _)| text.starts_with('▸'))
                .count()
                == 1
        );
        assert!(gitstatus::display_width(&footer(&ProcsPanel::default(), width)) <= width);
    }

    #[test]
    fn a_command_with_controls_stays_on_one_visible_line() {
        let lines = list_lines(
            &[row(
                "p1",
                ProcessStatus::Running,
                "printf 'a\\tb'\nsleep 1",
                Some("x\ty\u{1b}"),
            )],
            0,
            74,
        );
        assert_eq!(lines[0].0, "▸ p1   running  2m05s  printf 'a\\tb' sleep 1");
        assert_eq!(lines[1].0, "      x    y␛");
    }

    fn tail(lines: usize) -> Tail {
        Tail {
            id: "p1".to_string(),
            lines: (1..=lines).map(|n| format!("GET /api/{n} 200")).collect(),
            next: lines as u64,
            ..Tail::default()
        }
    }

    #[test]
    fn the_tail_follows_the_newest_lines_and_scrolls_back() {
        let mut tail = tail(30);
        assert_eq!(
            tail_lines(&tail, 74, 3),
            ["GET /api/28 200", "GET /api/29 200", "GET /api/30 200"]
        );
        tail.scroll = 10;
        assert_eq!(
            tail_lines(&tail, 74, 3),
            ["GET /api/18 200", "GET /api/19 200", "GET /api/20 200"]
        );
        tail.scroll = 30;
        assert_eq!(
            tail_lines(&tail, 74, 3),
            ["GET /api/1 200", "GET /api/2 200", "GET /api/3 200"]
        );
    }

    #[test]
    fn the_tail_says_when_earlier_lines_are_gone() {
        let mut tail = tail(2);
        tail.dropped = 4_000;
        assert_eq!(
            tail_lines(&tail, 74, 5),
            [
                "… 4000 earlier lines are no longer kept",
                "GET /api/1 200",
                "GET /api/2 200"
            ]
        );
        assert_eq!(
            tail_lines(&tail, 74, 2),
            ["… 4000 earlier lines are no longer kept", "GET /api/2 200"]
        );
    }

    #[test_case(60; "width_60")]
    #[test_case(80; "width_80")]
    #[test_case(120; "width_120")]
    fn tail_title_lines_and_footer_fit(columns: usize) {
        let width = columns - 6;
        let mut long = tail(3);
        long.lines.push_back("x".repeat(500));
        for line in tail_lines(&long, width, 10) {
            assert!(
                gitstatus::display_width(&line) <= width,
                "{columns}: {line}"
            );
        }
        let rows = rows();
        let title = tail_title(rows.first(), "p1", width);
        assert!(
            gitstatus::display_width(&title) <= width,
            "{columns}: {title}"
        );
        assert!(title.starts_with(" p1 · running · npm run dev"), "{title}");
        let mut panel = ProcsPanel {
            tail: Some(long),
            ..ProcsPanel::default()
        };
        assert!(gitstatus::display_width(&footer(&panel, width)) <= width);
        panel.confirm_stop = Some("p1".to_string());
        let question = footer(&panel, width);
        assert!(question.starts_with("stop p1? y: TERM"), "{question}");
        assert!(gitstatus::display_width(&question) <= width);
    }

    #[test]
    fn the_footers_follow_the_shared_hint_pattern() {
        assert_eq!(
            footer(&ProcsPanel::default(), 80),
            "↑↓ select · Enter output · x stop · Esc close"
        );
        let mut panel = ProcsPanel {
            tail: Some(tail(3)),
            ..ProcsPanel::default()
        };
        assert_eq!(
            footer(&panel, 80),
            "↑↓ PgUp PgDn scroll · End follow · x stop · Esc back"
        );
        panel.tail.as_mut().unwrap().scroll = 4;
        assert_eq!(
            footer(&panel, 80),
            "↑↓ PgUp PgDn scroll · End follow · x stop · 4 newer · Esc back"
        );
        assert!(
            footer(&panel, 20).ends_with("Esc back"),
            "{}",
            footer(&panel, 20)
        );
    }

    #[test]
    fn the_count_hides_at_zero() {
        assert_eq!(count_label(0), None);
        assert_eq!(count_label(1).as_deref(), Some("1 proc"));
        assert_eq!(count_label(2).as_deref(), Some("2 procs"));
    }

    #[test]
    fn ages_are_compact() {
        assert_eq!(age(Duration::from_millis(3_900)), "3s");
        assert_eq!(age(Duration::from_secs(125)), "2m05s");
        assert_eq!(age(Duration::from_secs(3_725)), "1h02m");
    }

    fn running(id: &str) -> ProcessSnapshot {
        row(id, ProcessStatus::Running, "npm run dev", Some("ready"))
    }

    fn exited(
        id: &str,
        exit: Exit,
        stopped_by: Option<StopOrigin>,
        reported: bool,
    ) -> ProcessSnapshot {
        ProcessSnapshot {
            exit_reported: reported,
            ..row(
                id,
                ProcessStatus::Exited { exit, stopped_by },
                "npm run dev",
                Some("bye"),
            )
        }
    }

    #[test]
    fn an_end_is_announced_once_and_only_when_the_model_did_not_cause_it() {
        let mut procs = ProcsState::default();
        assert!(procs
            .apply_snapshot(vec![running("p1"), running("p2"), running("p3")])
            .is_empty());
        assert_eq!(procs.running_count(), 3);
        assert!(procs.watching());

        let notices = procs.apply_snapshot(vec![
            exited("p1", Exit::Code(3), None, false),
            exited("p2", Exit::Signal(15), Some(StopOrigin::User), false),
            exited("p3", Exit::Signal(15), Some(StopOrigin::Model), true),
        ]);
        assert_eq!(
            notices,
            [
                "process p1 exited 3 — npm run dev",
                "process p2 stopped by you (killed by SIGTERM) — npm run dev",
            ]
        );
        assert_eq!(procs.running_count(), 0);
        assert!(!procs.watching());
        assert!(procs
            .apply_snapshot(vec![exited("p1", Exit::Code(3), None, true)])
            .is_empty());
    }

    #[test]
    fn an_exit_the_model_already_read_is_not_announced() {
        let mut procs = ProcsState::default();
        let notices = procs.apply_snapshot(vec![
            exited("p1", Exit::Code(0), None, true),
            exited("p2", Exit::Signal(11), None, false),
        ]);
        assert_eq!(notices, ["process p2 killed by SIGSEGV — npm run dev"]);
    }

    #[test]
    fn a_stop_needs_its_confirmation_and_only_reaches_running_processes() {
        let mut procs = ProcsState::default();
        procs.apply_snapshot(vec![running("p1"), exited("p2", Exit::Code(0), None, true)]);
        procs.open();

        assert_eq!(procs.key(PanelCode::Stop), PanelKey::Nothing);
        assert_eq!(
            procs.panel.as_ref().unwrap().confirm_stop.as_deref(),
            Some("p1")
        );
        assert_eq!(
            procs.key(PanelCode::Down),
            PanelKey::Nothing,
            "any other key keeps it"
        );
        assert_eq!(procs.panel.as_ref().unwrap().confirm_stop, None);
        assert_eq!(
            procs.panel.as_ref().unwrap().selected,
            0,
            "the cancelling key does nothing else"
        );

        procs.key(PanelCode::Stop);
        assert_eq!(
            procs.key(PanelCode::Confirm),
            PanelKey::Stop("p1".to_string())
        );

        procs.key(PanelCode::Down);
        procs.key(PanelCode::Stop);
        assert_eq!(
            procs.panel.as_ref().unwrap().confirm_stop,
            None,
            "p2 already exited"
        );
    }

    #[test]
    fn enter_opens_the_tail_which_follows_until_scrolled() {
        let mut procs = ProcsState::default();
        procs.apply_snapshot(vec![running("p1")]);
        procs.open();
        assert_eq!(procs.key(PanelCode::Open), PanelKey::Refresh);
        assert_eq!(procs.tail_request(), Some(("p1".to_string(), 0)));

        procs.apply_output(
            "p1",
            ProcessOutput {
                first: 0,
                end: 3,
                dropped: 0,
                lines: vec!["a".into(), "b".into(), "c".into()],
            },
        );
        assert_eq!(procs.tail_request(), Some(("p1".to_string(), 3)));
        procs.key(PanelCode::Up);
        procs.apply_output(
            "p1",
            ProcessOutput {
                first: 3,
                end: 5,
                dropped: 0,
                lines: vec!["d".into(), "e".into()],
            },
        );
        let tail = procs.panel.as_ref().unwrap().tail.as_ref().unwrap();
        assert_eq!(
            tail.scroll, 3,
            "a scrolled view stays on the lines it showed"
        );
        assert_eq!(tail_lines(tail, 20, 2), ["a", "b"]);

        procs.key(PanelCode::End);
        let tail = procs.panel.as_ref().unwrap().tail.as_ref().unwrap();
        assert_eq!(tail_lines(tail, 20, 2), ["d", "e"]);

        procs.key(PanelCode::Back);
        assert!(
            procs.panel.as_ref().unwrap().tail.is_none(),
            "Esc goes back to the list"
        );
        procs.key(PanelCode::Back);
        assert!(procs.panel.is_none(), "then closes");
    }

    #[test]
    fn the_tail_keeps_a_bounded_buffer() {
        let mut procs = ProcsState::default();
        procs.apply_snapshot(vec![running("p1")]);
        procs.open();
        procs.key(PanelCode::Open);
        procs.apply_output(
            "p1",
            ProcessOutput {
                first: 10,
                end: 10 + TAIL_KEEP as u64 + 5,
                dropped: 10,
                lines: (0..TAIL_KEEP + 5).map(|n| n.to_string()).collect(),
            },
        );
        let tail = procs.panel.as_ref().unwrap().tail.as_ref().unwrap();
        assert_eq!(tail.lines.len(), TAIL_KEEP);
        assert_eq!(tail.dropped, 15);
        assert_eq!(tail.next, 10 + TAIL_KEEP as u64 + 5);
    }
}
