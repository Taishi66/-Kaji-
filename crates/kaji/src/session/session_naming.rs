use std::sync::LazyLock;

use anyhow::Result;
use kaji_providers::conversation::{message::Message, Conversation};
use regex::Regex;

use crate::{providers::base::Provider, utils::safe_truncate};

pub static MSG_COUNT_FOR_SESSION_NAME_GENERATION: usize = 3;

/// Off by default: a model-written title is an extra call that sends the
/// user's first messages to the session's model, billed on a metered one.
/// Without it the title is the start of the first message.
pub const MODEL_SESSION_NAMING_KEY: &str = "KAJI_MODEL_SESSION_NAMING";

pub fn model_session_naming_enabled() -> bool {
    crate::config::Config::global()
        .get_param::<bool>(MODEL_SESSION_NAMING_KEY)
        .unwrap_or(false)
}

/// Longest local title, in characters, before the ellipsis.
const LOCAL_TITLE_MAX_CHARS: usize = 60;

/// A title taken from the first message the user wrote, without any model
/// call: its first non-empty line, whitespace collapsed, cut at a word
/// boundary with an ellipsis when it runs long. `None` when the user wrote
/// no text.
pub(crate) fn local_session_name(messages: &Conversation) -> Option<String> {
    let first = get_initial_user_messages(messages).into_iter().next()?;
    let line = strip_xml_tags(&first)
        .lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .find(|line| !line.is_empty())?;
    if line.chars().count() <= LOCAL_TITLE_MAX_CHARS {
        return Some(line);
    }
    let mut title = String::new();
    for word in line.split(' ') {
        let candidate = if title.is_empty() {
            word.to_string()
        } else {
            format!("{title} {word}")
        };
        if candidate.chars().count() > LOCAL_TITLE_MAX_CHARS {
            break;
        }
        title = candidate;
    }
    if title.is_empty() {
        title = line.chars().take(LOCAL_TITLE_MAX_CHARS).collect();
    }
    Some(format!("{title}…"))
}

fn strip_xml_tags(text: &str) -> String {
    static BLOCK_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?s)<([a-zA-Z][a-zA-Z0-9_]*)[^>]*>.*?</[a-zA-Z][a-zA-Z0-9_]*>").unwrap()
    });
    static TAG_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"</?[a-zA-Z][a-zA-Z0-9_]*[^>]*>").unwrap());
    let pass1 = BLOCK_RE.replace_all(text, "");
    TAG_RE.replace_all(&pass1, "").into_owned()
}

fn extract_short_title(text: &str) -> String {
    let word_count = text.split_whitespace().count();
    if word_count <= 8 {
        return text.to_string();
    }

    {
        let mut results = Vec::new();
        let mut quote_char: Option<char> = None;
        let mut current = String::new();
        let mut prev_char: Option<char> = None;

        for ch in text.chars() {
            match quote_char {
                None => {
                    if matches!(ch, '"' | '\'' | '`') {
                        let after_alnum = prev_char.map(|p| p.is_alphanumeric()).unwrap_or(false);
                        if !after_alnum {
                            quote_char = Some(ch);
                            current.clear();
                        }
                    }
                }
                Some(q) => {
                    if ch == q {
                        let trimmed = current.trim().to_string();
                        let wc = trimmed.split_whitespace().count();
                        if (2..=8).contains(&wc) {
                            results.push(trimmed);
                        }
                        quote_char = None;
                        current.clear();
                    } else {
                        current.push(ch);
                    }
                }
            }
            prev_char = Some(ch);
        }

        if let Some(title) = results.last() {
            return title.clone();
        }
    }

    if let Some(last) = text.lines().rev().find(|l| !l.trim().is_empty()) {
        return last.trim().to_string();
    }

    text.to_string()
}

/// Returns the first 3 user messages as strings for session naming,
/// filtering out assistant-only content (e.g. preprompt blocks).
fn get_initial_user_messages(messages: &Conversation) -> Vec<String> {
    messages
        .iter()
        .filter(|m| m.role == rmcp::model::Role::User && m.is_user_visible())
        .take(MSG_COUNT_FOR_SESSION_NAME_GENERATION)
        .map(|m| {
            m.content
                .iter()
                .filter_map(|c| c.filter_for_audience(rmcp::model::Role::User))
                .filter_map(|c| c.as_text().map(|s| s.to_string()))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .collect()
}

/// Extracts preprompt context (assistant-audience blocks) from the first user message.
/// These are content blocks visible to the assistant but not the user.
fn get_preprompt_context(messages: &Conversation) -> String {
    messages
        .iter()
        .filter(|m| m.role == rmcp::model::Role::User)
        .take(1)
        .flat_map(|m| m.content.iter())
        .filter_map(|c| {
            // If this block is NOT visible to the user, it's preprompt/assistant-only content
            if c.filter_for_audience(rmcp::model::Role::User).is_none() {
                c.as_text().map(|s| s.to_string())
            } else {
                None
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Generate a session name/description based on the conversation history
/// Creates a prompt asking for a concise description in 4 words or less.
pub(crate) async fn generate_session_name(
    provider: &dyn Provider,
    model_config: &kaji_providers::model::ModelConfig,
    session_id: &str,
    messages: &Conversation,
) -> Result<String> {
    let context = get_initial_user_messages(messages);
    let preprompt_context = get_preprompt_context(messages);
    let system = crate::prompt_template::render_template(
        "session_name.md",
        &std::collections::HashMap::<String, String>::new(),
    )?;

    use crate::providers::cli_common::{
        SESSION_NAME_BEGIN_MARKER, SESSION_NAME_END_MARKER, SESSION_NAME_SUFFIX,
    };

    let preprompt_section = if preprompt_context.is_empty() {
        String::new()
    } else {
        format!(
            "---BEGIN BACKGROUND CONTEXT (for understanding only, do NOT base the title on this)---\n{}\n---END BACKGROUND CONTEXT---\n\n",
            preprompt_context
        )
    };

    let user_text = format!(
        "{}{}\n{}\n{}\n\n{}",
        preprompt_section,
        SESSION_NAME_BEGIN_MARKER,
        context.join("\n"),
        SESSION_NAME_END_MARKER,
        SESSION_NAME_SUFFIX,
    );
    let message = Message::user().with_text(&user_text);
    let result = if provider.manages_own_context() {
        crate::providers::cli_common::generate_simple_session_description(
            provider.get_name(),
            &[message],
        )?
    } else {
        crate::model_config::complete_fast(
            provider,
            model_config,
            session_id,
            &system,
            &[message],
            &[],
        )
        .await?
    };

    let raw: String = result
        .0
        .content
        .iter()
        .filter_map(|c| c.as_text())
        .collect();
    let description = strip_xml_tags(&raw)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");

    Ok(safe_truncate(&extract_short_title(&description), 100))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_local_title_is_the_start_of_the_first_message() {
        let conversation = |texts: &[&str]| {
            Conversation::new_unvalidated(
                texts
                    .iter()
                    .map(|text| Message::user().with_text(*text))
                    .collect::<Vec<_>>(),
            )
        };
        assert_eq!(
            local_session_name(&conversation(&["  Fix the   pagination bug  ", "later"]))
                .as_deref(),
            Some("Fix the pagination bug")
        );
        assert_eq!(
            local_session_name(&conversation(&[
                "\n\nWhat does this project do?\nTwo sentences."
            ]))
            .as_deref(),
            Some("What does this project do?")
        );
        let long =
            "Add an optional done=true|false query filter to GET /tasks, with tests and docs";
        let title = local_session_name(&conversation(&[long])).unwrap();
        assert_eq!(
            title,
            "Add an optional done=true|false query filter to GET /tasks,…"
        );
        assert!(title.chars().count() <= LOCAL_TITLE_MAX_CHARS + 1);
        assert_eq!(local_session_name(&conversation(&["   "])), None);
    }

    #[test]
    fn test_strip_xml_tags() {
        assert_eq!(strip_xml_tags("<think>reasoning</think>answer"), "answer");
        assert_eq!(strip_xml_tags("before<t>mid</t>after"), "beforeafter");
        assert_eq!(strip_xml_tags("<a>x</a><b>y</b>z"), "z");
        assert_eq!(strip_xml_tags("no tags here"), "no tags here");
        assert_eq!(strip_xml_tags("a < b > c"), "a < b > c");
        assert_eq!(strip_xml_tags("<think>über</think>ok"), "ok");
        assert_eq!(strip_xml_tags("<think>日本語</think>hello"), "hello");
        assert_eq!(strip_xml_tags(""), "");
        assert_eq!(strip_xml_tags("<>stuff</>"), "<>stuff</>");
        // attributes
        assert_eq!(
            strip_xml_tags(r#"<think class="deep">reasoning</think>answer"#),
            "answer"
        );
        // self-closing tags
        assert_eq!(strip_xml_tags("<br/>self closing"), "self closing");
        // orphan closing tags
        assert_eq!(strip_xml_tags("orphan </think> tag"), "orphan  tag");
        // multiline content
        assert_eq!(
            strip_xml_tags("<think>\nline1\nline2\n</think>result"),
            "result"
        );
    }

    #[test]
    fn test_extract_short_title() {
        assert_eq!(extract_short_title("List files"), "List files");
        assert_eq!(
            extract_short_title(
                r#"blah blah blah blah blah blah blah blah blah "List files in folder""#
            ),
            "List files in folder"
        );
        assert_eq!(
            extract_short_title(
                "blah blah blah blah blah blah blah blah blah `View current files`"
            ),
            "View current files"
        );
        assert_eq!(
            extract_short_title(
                r#"stuff stuff stuff stuff stuff stuff stuff stuff "Abc title" "Zzz title""#
            ),
            "Zzz title"
        );
        assert_eq!(
            extract_short_title(
                "long long long long long long long long long\nList files in folder"
            ),
            "List files in folder"
        );
        assert_eq!(
            extract_short_title(
                r#"lots of words here and there and more and more "single" final line here"#
            ),
            "lots of words here and there and more and more \"single\" final line here"
        );
        assert_eq!(extract_short_title("Hello world"), "Hello world");
        assert_eq!(
            extract_short_title(
                r#"1. Analyze the request. 2. The user's message says list files. 3. "List current folder files" fits perfectly. Result: List current folder files"#
            ),
            "List current folder files"
        );
        assert_eq!(
            extract_short_title(
                r#"the user's phrasing is about listing files and the user's intent is clear. "List folder files" is best"#
            ),
            "List folder files"
        );
        assert_eq!(
            extract_short_title(
                "lots of reasoning here about what to call it\nList current folder files"
            ),
            "List current folder files"
        );
    }
}
