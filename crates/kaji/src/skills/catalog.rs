//! The skill list both agent loops put in the system prompt. Users collect
//! dozens of global skills with paragraph-long descriptions, so the list is
//! bounded: every name stays (any skill can still be loaded), descriptions are
//! shortened, and past a budget only names are listed. `load_skill` returns the
//! full description and instructions on demand. The output depends only on the
//! skills on disk, so it is identical from one turn to the next and keeps the
//! prompt prefix cacheable.

use kaji_sdk_types::custom_requests::{SourceEntry, SourceType};

const MAX_DESCRIPTION_CHARS: usize = 140;
const DESCRIPTION_BUDGET_CHARS: usize = 8_000;

pub(crate) const SHORTENED_NOTE: &str =
    "Some descriptions above are shortened or left out to save context; \
     load_skill returns a skill's full description and instructions.";

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CatalogEntry<'a> {
    pub name: &'a str,
    pub description: Option<String>,
}

pub(crate) struct Catalog<'a> {
    pub entries: Vec<CatalogEntry<'a>>,
    pub shortened: bool,
}

pub(crate) fn catalog(sources: &[SourceEntry]) -> Catalog<'_> {
    let mut skills: Vec<&SourceEntry> = sources
        .iter()
        .filter(|source| {
            matches!(
                source.source_type,
                SourceType::Skill | SourceType::BuiltinSkill
            )
        })
        .collect();
    skills.sort_by(|a, b| (&a.name, &a.path).cmp(&(&b.name, &b.path)));

    let mut budget = DESCRIPTION_BUDGET_CHARS;
    let mut shortened = false;
    let entries = skills
        .into_iter()
        .map(|skill| {
            let full = collapse_whitespace(&skill.description);
            let short = shorten(&full, MAX_DESCRIPTION_CHARS);
            let length = short.chars().count();
            let description = (!short.is_empty() && length <= budget).then(|| {
                budget -= length;
                short
            });
            shortened |= description.as_deref() != Some(full.as_str()) && !full.is_empty();
            CatalogEntry {
                name: &skill.name,
                description,
            }
        })
        .collect();
    Catalog { entries, shortened }
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Cuts at a word boundary when one falls in the second half of the limit.
fn shorten(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let head: String = text.chars().take(max_chars - 1).collect();
    let cut = match head.rfind(' ') {
        Some(space) if head[..space].chars().count() > max_chars / 2 => &head[..space],
        _ => head.as_str(),
    };
    format!(
        "{}…",
        cut.trim_end_matches(|c: char| c.is_whitespace() || c == ',' || c == ';')
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn skill(name: &str, description: &str) -> SourceEntry {
        SourceEntry {
            source_type: SourceType::Skill,
            name: name.to_string(),
            description: description.to_string(),
            content: String::new(),
            path: format!("/skills/{name}"),
            global: true,
            writable: true,
            supporting_files: Vec::new(),
            properties: Default::default(),
        }
    }

    #[test]
    fn short_descriptions_are_kept_whole() {
        let sources = vec![skill("b", "Second."), skill("a", "First\n  line.")];
        let catalog = catalog(&sources);
        assert_eq!(
            catalog.entries,
            vec![
                CatalogEntry {
                    name: "a",
                    description: Some("First line.".to_string())
                },
                CatalogEntry {
                    name: "b",
                    description: Some("Second.".to_string())
                },
            ]
        );
        assert!(!catalog.shortened);
    }

    #[test]
    fn long_descriptions_are_cut_at_a_word_boundary() {
        let long = "word ".repeat(100);
        let sources = vec![skill("a", &long)];
        let catalog = catalog(&sources);
        let description = catalog.entries[0].description.clone().unwrap();
        assert!(description.chars().count() <= MAX_DESCRIPTION_CHARS);
        assert!(description.ends_with("word…"), "{description}");
        assert!(catalog.shortened);
    }

    #[test]
    fn past_the_budget_only_names_are_listed() {
        let sources: Vec<SourceEntry> = (0..200)
            .map(|i| skill(&format!("skill-{i:03}"), &"x".repeat(500)))
            .collect();
        let catalog = catalog(&sources);

        assert_eq!(catalog.entries.len(), 200, "every skill stays loadable");
        let described: usize = catalog
            .entries
            .iter()
            .filter_map(|entry| entry.description.as_ref())
            .map(|description| description.chars().count())
            .sum();
        assert!(described <= DESCRIPTION_BUDGET_CHARS);
        assert!(catalog.entries.last().unwrap().description.is_none());
        assert!(catalog.shortened);
    }

    #[test]
    fn the_catalog_does_not_depend_on_discovery_order() {
        let forward = vec![skill("a", &"a ".repeat(300)), skill("b", &"b ".repeat(300))];
        let backward = vec![forward[1].clone(), forward[0].clone()];
        assert_eq!(catalog(&forward).entries, catalog(&backward).entries);
    }
}
