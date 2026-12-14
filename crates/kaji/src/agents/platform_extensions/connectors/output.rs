//! Output budget shared by every connector: each result is bounded here,
//! before it is returned, so it never reaches the large-response handler.

use serde_json::Value;

pub const MAX_OUTPUT_CHARS: usize = 16_000;
pub const PAGE_SIZE: u32 = 20;
pub const REDACTED: &str = "[redacted]";

/// A short value (title, branch, user) kept on one line.
pub fn one_line(text: &str, max_chars: usize) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_chars(&collapsed, max_chars)
}

pub fn truncate_chars(text: &str, max_chars: usize) -> String {
    match text.char_indices().nth(max_chars) {
        Some((cut, _)) => format!("{}…", text.get(..cut).unwrap_or(text)),
        None => text.to_owned(),
    }
}

/// Keeps the head of `text` within the cap, with a marker that says what was cut.
pub fn cap_head(text: String) -> String {
    let total = text.chars().count();
    if total <= MAX_OUTPUT_CHARS {
        return text;
    }
    let marker = format!(
        "\n… truncated: {} more characters not shown (output cap {MAX_OUTPUT_CHARS})",
        total - MAX_OUTPUT_CHARS
    );
    let kept: String = text.chars().take(MAX_OUTPUT_CHARS).collect();
    kept + marker.as_str()
}

/// Keeps the tail of `text` (logs: the end is what explains a crash).
pub fn cap_tail(text: &str) -> String {
    let total = text.chars().count();
    if total <= MAX_OUTPUT_CHARS {
        return text.to_owned();
    }
    let skipped = total - MAX_OUTPUT_CHARS;
    let tail: String = text.chars().skip(skipped).collect();
    let omitted_bytes = text.len() - tail.len();
    format!("… {omitted_bytes} bytes omitted from the start\n{tail}")
}

/// Lines of a list, added until the cap; the cut is always named.
pub fn render_list(header: &str, lines: &[String], footer: Option<String>) -> String {
    let mut rendered = String::from(header);
    let mut used = header.chars().count();
    let mut shown = 0;
    for line in lines {
        let cost = line.chars().count() + 1;
        if used + cost > MAX_OUTPUT_CHARS {
            break;
        }
        rendered.push('\n');
        rendered.push_str(line);
        used += cost;
        shown += 1;
    }
    if shown < lines.len() {
        rendered.push_str(&format!(
            "\n… truncated: {} more items on this page not shown (output cap {MAX_OUTPUT_CHARS})",
            lines.len() - shown
        ));
    }
    if let Some(footer) = footer {
        rendered.push('\n');
        rendered.push_str(&footer);
    }
    rendered
}

pub fn more_pages(next_page: Option<u32>, total: Option<u64>) -> Option<String> {
    let next_page = next_page?;
    Some(match total {
        Some(total) => format!("… more results ({total} in total): ask for page={next_page}"),
        None => format!("… more results: ask for page={next_page}"),
    })
}

/// Offset-based APIs (Redmine, SonarQube) report a total; the next page exists
/// when the items already served fall short of it.
pub fn next_page_from_total(page: u32, page_size: u32, total: u64) -> Option<u32> {
    (u64::from(page) * u64::from(page_size) < total).then_some(page + 1)
}

pub fn strip_ansi(text: &str) -> String {
    let mut cleaned = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\u{1b}' {
            cleaned.push(ch);
            continue;
        }
        match chars.peek() {
            Some('[') => {
                chars.next();
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
            Some(']') => {
                chars.next();
                while let Some(next) = chars.next() {
                    if next == '\u{7}' {
                        break;
                    }
                    if next == '\u{1b}' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
            Some(_) => {
                chars.next();
            }
            None => {}
        }
    }
    cleaned
}

/// Replaces every occurrence of each secret. Empty secrets are skipped: they
/// would match everywhere.
pub fn redact(text: &str, secrets: &[String]) -> String {
    let mut redacted = text.to_owned();
    for secret in secrets {
        if !secret.is_empty() && redacted.contains(secret.as_str()) {
            redacted = redacted.replace(secret.as_str(), REDACTED);
        }
    }
    redacted
}

pub fn text<'a>(value: &'a Value, pointer: &str) -> &'a str {
    value.pointer(pointer).and_then(Value::as_str).unwrap_or("")
}

/// Any scalar at `pointer`, rendered as text; missing or null is empty.
pub fn scalar(value: &Value, pointer: &str) -> String {
    match value.pointer(pointer) {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        Some(Value::Bool(flag)) => flag.to_string(),
        _ => String::new(),
    }
}

pub fn items<'a>(value: &'a Value, pointer: &str) -> &'a [Value] {
    value
        .pointer(pointer)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

/// The date part of an ISO-8601 timestamp (`2026-12-10T08:00:00Z` → `2026-12-10`).
pub fn day(timestamp: &str) -> &str {
    timestamp.get(..10).unwrap_or(timestamp)
}

pub fn short_sha(sha: &str) -> &str {
    sha.get(..8).unwrap_or(sha)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_output_is_cut_with_a_marker() {
        let capped = cap_head("x".repeat(MAX_OUTPUT_CHARS + 10));
        assert!(capped.ends_with("… truncated: 10 more characters not shown (output cap 16000)"));
    }

    #[test]
    fn logs_keep_their_tail() {
        let log = format!("{}END", "a".repeat(MAX_OUTPUT_CHARS));
        let capped = cap_tail(&log);
        assert!(capped.starts_with("… 3 bytes omitted from the start\n"));
        assert!(capped.ends_with("END"));
    }

    #[test]
    fn a_list_names_the_items_it_drops() {
        let lines = vec!["y".repeat(MAX_OUTPUT_CHARS - 10), "z".repeat(50)];
        let rendered = render_list("head", &lines, more_pages(Some(2), Some(40)));
        assert!(rendered.contains("… truncated: 1 more items on this page not shown"));
        assert!(rendered.ends_with("… more results (40 in total): ask for page=2"));
    }

    #[test]
    fn ansi_sequences_are_removed() {
        assert_eq!(
            strip_ansi("\u{1b}[31mred\u{1b}[0m \u{1b}]0;title\u{7}plain"),
            "red plain"
        );
    }

    #[test]
    fn secrets_are_replaced_and_empty_ones_ignored() {
        let secrets = vec!["glpat-abc".to_owned(), String::new()];
        assert_eq!(
            redact("echo glpat-abc and glpat-abc", &secrets),
            "echo [redacted] and [redacted]"
        );
    }

    #[test]
    fn the_next_page_follows_the_total() {
        assert_eq!(next_page_from_total(1, 20, 45), Some(2));
        assert_eq!(next_page_from_total(3, 20, 45), None);
    }

    #[test]
    fn one_line_collapses_and_truncates() {
        assert_eq!(one_line("a\n b\tc", 10), "a b c");
        assert_eq!(one_line("abcdef", 3), "abc…");
    }
}
