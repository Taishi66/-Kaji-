//! How a typed line that starts with `/` is read, shared by the full-screen
//! interface and the line interface: a `/word` is a command and never reaches
//! the model; `//word` sends the line with a single `/`. A pasted absolute
//! path (`/home/user/file.txt`) has another `/` in its first word, so it stays
//! a message.

/// The command word of `line` without its `/`, when the line is a command.
pub fn command_word(line: &str) -> Option<&str> {
    let rest = line.trim_start().strip_prefix('/')?;
    let word = rest.split_whitespace().next()?;
    if !rest.starts_with(word) || word.contains('/') {
        return None;
    }
    let first = word.chars().next()?;
    (first.is_alphanumeric() || first == '?').then_some(word)
}

/// `//word …` written to send `/word …` as a message: the text to send.
pub fn escaped_message(line: &str) -> Option<&str> {
    let unescaped = line.trim_start().strip_prefix('/')?;
    command_word(unescaped).map(|_| unescaped)
}

/// The three names closest to `word`, nearest first; a name `word` starts
/// counts as nearest.
pub fn closest<'a>(word: &str, names: impl IntoIterator<Item = &'a str>) -> Vec<&'a str> {
    let word = word.to_lowercase();
    let mut ranked: Vec<(usize, &str)> = names
        .into_iter()
        .map(|name| {
            let bare = name.trim_start_matches('/').to_lowercase();
            let distance = if bare.starts_with(&word) {
                0
            } else {
                let word: Vec<char> = word.chars().collect();
                let bare: Vec<char> = bare.chars().collect();
                super::model_switch::edit_distance(&word, &bare)
            };
            (distance, name)
        })
        .collect();
    ranked.sort();
    ranked.dedup_by(|a, b| a.1 == b.1);
    ranked.into_iter().take(3).map(|(_, name)| name).collect()
}

/// The one line an unknown command gets instead of reaching the model.
pub fn unknown_command_line<'a>(word: &str, names: impl IntoIterator<Item = &'a str>) -> String {
    let near: Vec<String> = closest(word, names)
        .into_iter()
        .map(|name| format!("/{}", name.trim_start_matches('/')))
        .collect();
    if near.is_empty() {
        format!("unknown command /{word} — /help lists the commands")
    } else {
        format!(
            "unknown command /{word} — closest: {} · /help lists all · //{word} sends it as text",
            near.join(", ")
        )
    }
}

/// The agent core answers this line itself (built-in, recipe or skill
/// command), so it may be sent as typed.
pub fn agent_core_knows(line: &str, working_dir: Option<&std::path::Path>) -> bool {
    kaji::agents::execute_commands::is_known_slash_command(line, working_dir)
}

/// Every command name the agent core answers to, for suggestions.
pub fn agent_core_names(working_dir: Option<&std::path::Path>) -> Vec<String> {
    kaji::slash_commands::slash_command::list_acp_commands(working_dir)
        .into_iter()
        .map(|command| command.name)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slash_word_is_a_command() {
        assert_eq!(command_word("/exit"), Some("exit"));
        assert_eq!(command_word("  /model qwen3:8b"), Some("model"));
        assert_eq!(command_word("/?"), Some("?"));
    }

    #[test]
    fn a_pasted_path_or_a_lone_slash_is_not_a_command() {
        assert_eq!(command_word("/home/user/file.txt"), None);
        assert_eq!(command_word("/home/user/file.txt explain this"), None);
        assert_eq!(command_word("/"), None);
        assert_eq!(command_word("/ hello"), None);
        assert_eq!(command_word("//help"), None);
        assert_eq!(command_word("/.config"), None);
        assert_eq!(command_word("plain text"), None);
    }

    #[test]
    fn a_double_slash_escapes_one_command() {
        assert_eq!(escaped_message("//exit now"), Some("/exit now"));
        assert_eq!(escaped_message("//server/share"), None);
        assert_eq!(escaped_message("/exit"), None);
    }

    #[test]
    fn closest_names_put_prefixes_and_near_typos_first() {
        let names = ["/quit", "/status", "/help", "/model", "/cost"];
        assert_eq!(closest("stauts", names)[0], "/status");
        assert_eq!(closest("mod", names)[0], "/model");
        assert_eq!(closest("hlep", names)[0], "/help");
        assert_eq!(closest("x", names).len(), 3);
    }

    #[test]
    fn the_unknown_line_names_three_commands_and_help() {
        let line = unknown_command_line("stauts", ["/quit", "/status", "/help", "/model"]);
        assert!(
            line.starts_with("unknown command /stauts — closest: /status, "),
            "{line}"
        );
        assert!(line.ends_with("· /help lists all · //stauts sends it as text"));
        assert_eq!(line.matches(", ").count(), 2, "three names: {line}");
    }
}
