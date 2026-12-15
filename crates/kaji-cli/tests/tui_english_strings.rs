//! Guards the TUI against French text reaching the user again.
//!
//! Limits, by design: it reads the string literals of every `.rs` file under
//! `src/tui/` (sub-modules such as `missioncontrol/` included, their
//! `tests.rs` left out) outside the `#[cfg(test)] mod tests` block, so text assembled at run time from
//! other crates, or French words missing from the list below, still pass. The
//! list only holds words that never occur in this codebase's English strings,
//! so a hit is always worth reading.

use std::path::{Path, PathBuf};

kaji_test_support::isolated_home!();

const FRENCH_WORDS: &[&str] = &[
    "le",
    "la",
    "les",
    "des",
    "une",
    "pas",
    "pour",
    "par",
    "avec",
    "dans",
    "sur",
    "ou",
    "aux",
    "sans",
    "cette",
    "fichier",
    "dossier",
    "annuler",
    "restaurer",
    "lecture",
    "erreur",
    "introuvable",
    "illisible",
    "nouveau",
    "binaire",
    "dernier",
    "vide",
];

const FRENCH_LETTERS: &[char] = &[
    'é', 'è', 'ê', 'ë', 'à', 'â', 'ç', 'ù', 'û', 'ô', 'î', 'ï', 'œ',
];

fn production_part(source: &str) -> &str {
    source
        .split("#[cfg(test)]\nmod tests")
        .next()
        .unwrap_or(source)
}

/// The contents of every `"…"` and `r#"…"#` literal, with the line it starts
/// on. Comments and char literals are skipped; a lifetime (`'a`) is not a
/// char literal and is stepped over.
fn string_literals(source: &str) -> Vec<(usize, String)> {
    let chars: Vec<char> = source.chars().collect();
    let mut found = Vec::new();
    let mut line = 1;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        if c == '\n' {
            line += 1;
            i += 1;
        } else if c == '/' && next == Some('/') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && next == Some('*') {
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                line += usize::from(chars[i] == '\n');
                i += 1;
            }
            i += 2;
        } else if c == 'r'
            && matches!(next, Some('"') | Some('#'))
            && (i == 0 || !(chars[i - 1].is_alphanumeric() || chars[i - 1] == '_'))
        {
            let mut j = i + 1;
            let mut hashes = 0;
            while chars.get(j) == Some(&'#') {
                hashes += 1;
                j += 1;
            }
            if chars.get(j) != Some(&'"') {
                i += 1;
                continue;
            }
            j += 1;
            let start_line = line;
            let mut text = String::new();
            loop {
                if chars[j] == '"' && (1..=hashes).all(|k| chars.get(j + k) == Some(&'#')) {
                    break;
                }
                line += usize::from(chars[j] == '\n');
                text.push(chars[j]);
                j += 1;
            }
            found.push((start_line, text));
            i = j + 1 + hashes;
        } else if c == '"' {
            let start_line = line;
            let mut text = String::new();
            let mut j = i + 1;
            while chars[j] != '"' {
                if chars[j] == '\\' {
                    j += 2;
                    text.push(' ');
                    continue;
                }
                line += usize::from(chars[j] == '\n');
                text.push(chars[j]);
                j += 1;
            }
            found.push((start_line, text));
            i = j + 1;
        } else if c == '\'' {
            if next == Some('\\') {
                i += 3;
                while chars[i] != '\'' {
                    i += 1;
                }
                i += 1;
            } else if chars.get(i + 2) == Some(&'\'') {
                i += 3;
            } else {
                i += 1;
            }
        } else {
            i += 1;
        }
    }
    found
}

fn french_in(text: &str) -> Option<String> {
    if let Some(letter) = text.chars().find(|c| FRENCH_LETTERS.contains(c)) {
        return Some(format!("letter `{letter}`"));
    }
    text.split(|c: char| !c.is_alphabetic())
        .find(|word| FRENCH_WORDS.contains(&word.to_lowercase().as_str()))
        .map(|word| format!("word `{word}`"))
}

/// The production sources under `dir`, sub-directories included; a
/// sub-module's `tests.rs` is test code from its first line.
fn tui_sources(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).expect("readable source dir") {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            found.extend(tui_sources(&path));
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs")
            && path.file_name().and_then(|n| n.to_str()) != Some("tests.rs")
        {
            found.push(path);
        }
    }
    found
}

#[test]
fn tui_string_literals_carry_no_french() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/tui");
    let files = tui_sources(&dir);
    let mut hits = Vec::new();
    for path in &files {
        let source = std::fs::read_to_string(path).expect("readable source");
        for (line, text) in string_literals(production_part(&source)) {
            if let Some(why) = french_in(&text) {
                hits.push(format!(
                    "{}:{line}: {why} in {text:?}",
                    path.strip_prefix(&dir).unwrap_or(path).display()
                ));
            }
        }
    }
    assert!(
        files.len() > 10,
        "the scan must actually read the TUI sources"
    );
    for module in ["missioncontrol.rs", "missioncontrol/view.rs"] {
        assert!(
            files.iter().any(|path| path.ends_with(module)),
            "{module} must be scanned"
        );
    }
    assert!(
        hits.is_empty(),
        "French text in the TUI:\n{}",
        hits.join("\n")
    );
}

#[test]
fn the_scanner_sees_through_code_and_skips_comments() {
    let source = "// restaurer le filet\nlet a = 'x'; fn f<'a>() {}\nlet s = \"lecture impossible\";\nlet r = r#\"un \"dossier\"\"#;";
    let found = string_literals(source);
    assert_eq!(
        found,
        vec![
            (3, "lecture impossible".to_string()),
            (4, "un \"dossier\"".to_string()),
        ]
    );
    assert!(french_in("lecture impossible").is_some());
    assert!(french_in("cannot read: {error}").is_none());
    assert!(french_in("binary file (4 B)").is_none());
}
