//! `/copy`: the last reply goes to the clipboard through the terminal itself
//! (OSC 52), the one way that also works over SSH. Whether the terminal took
//! it cannot be read back, so the confirmation says what to do if it did not.

use base64::{engine::general_purpose::STANDARD, Engine as _};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Terminal {
    /// Takes OSC 52, or at least may.
    Plain,
    /// tmux forwards OSC 52 only with `set-clipboard on`.
    Tmux,
    /// Known to ignore OSC 52.
    NoClipboard,
}

impl Terminal {
    pub fn from_env(var: impl Fn(&str) -> Option<String>) -> Terminal {
        if var("TERM_PROGRAM").as_deref() == Some("Apple_Terminal") {
            Terminal::NoClipboard
        } else if var("TMUX").is_some_and(|value| !value.is_empty()) {
            Terminal::Tmux
        } else {
            Terminal::Plain
        }
    }
}

pub fn osc52(text: &str) -> String {
    format!("\x1b]52;c;{}\x07", STANDARD.encode(text))
}

fn lines(text: &str) -> String {
    match text.lines().count() {
        1 => "1 line".to_string(),
        count => format!("{count} lines"),
    }
}

/// Whether to send the sequence, and the one line the thread shows.
pub fn plan(text: &str, terminal: Terminal) -> (bool, String) {
    let size = lines(text);
    match terminal {
        Terminal::Plain => (
            true,
            format!(
                "copied the last reply ({size}) · empty paste? the terminal blocks programs: Shift+drag selects"
            ),
        ),
        Terminal::Tmux => (
            true,
            format!(
                "sent the last reply ({size}) to the clipboard · in tmux this needs `set -g set-clipboard on`"
            ),
        ),
        Terminal::NoClipboard => (
            false,
            "this terminal does not let programs copy: select with Option+drag, then Cmd+C".to_string(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.to_string())
        }
    }

    #[test]
    fn the_sequence_carries_the_text_in_base64() {
        assert_eq!(osc52("hi"), "\x1b]52;c;aGk=\x07");
    }

    #[test]
    fn the_terminal_is_read_from_the_environment() {
        assert_eq!(Terminal::from_env(env(&[])), Terminal::Plain);
        assert_eq!(
            Terminal::from_env(env(&[("TMUX", "/tmp/tmux-1/default,1,0")])),
            Terminal::Tmux
        );
        assert_eq!(
            Terminal::from_env(env(&[("TERM_PROGRAM", "Apple_Terminal")])),
            Terminal::NoClipboard
        );
    }

    #[test]
    fn a_terminal_that_cannot_copy_gets_no_sequence_and_a_way_out() {
        let (send, line) = plan("a\nb", Terminal::NoClipboard);
        assert!(!send);
        assert!(line.contains("Option+drag"), "{line}");
        let (send, line) = plan("a\nb", Terminal::Plain);
        assert!(send);
        assert!(
            line.starts_with("copied the last reply (2 lines)"),
            "{line}"
        );
    }
}
