//! Argument parsing shared by the connector tools. Models send ids as numbers
//! or as strings (`"412"`, `"!412"`, `"#14136"`); both are accepted.

use anyhow::{anyhow, Result};
use rmcp::model::JsonObject;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer};

pub fn parse<T: DeserializeOwned>(tool: &str, arguments: Option<JsonObject>) -> Result<T> {
    let arguments = arguments.unwrap_or_default();
    serde_json::from_value(serde_json::Value::Object(arguments))
        .map_err(|error| anyhow!("{tool}: unreadable arguments — {error}"))
}

#[derive(Deserialize)]
#[serde(untagged)]
enum NumberOrText {
    Number(u64),
    Text(String),
}

pub fn lenient_u64<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<u64>, D::Error> {
    match Option::<NumberOrText>::deserialize(deserializer)? {
        None => Ok(None),
        Some(NumberOrText::Number(number)) => Ok(Some(number)),
        Some(NumberOrText::Text(text)) => text
            .trim()
            .trim_start_matches(|ch: char| ch == '#' || ch == '!')
            .parse()
            .map(Some)
            .map_err(|_| serde::de::Error::custom(format!("expected a number, got {text:?}"))),
    }
}

pub fn lenient_string<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    Ok(match Option::<NumberOrText>::deserialize(deserializer)? {
        None => None,
        Some(NumberOrText::Number(number)) => Some(number.to_string()),
        Some(NumberOrText::Text(text)) => Some(text),
    })
}

pub fn required<'a, T>(value: &'a Option<T>, tool: &str, op: &str, name: &str) -> Result<&'a T> {
    value
        .as_ref()
        .ok_or_else(|| anyhow!("{tool} {op}: `{name}` is required"))
}

/// A 1-based page number, bounded so a model cannot ask for page 10^9.
pub fn page(value: Option<u64>) -> u32 {
    value.unwrap_or(1).clamp(1, 10_000) as u32
}

pub fn one_of(argument: &str, value: &str, allowed: &[&str]) -> Result<String> {
    let value = value.trim();
    if allowed.contains(&value) {
        return Ok(value.to_owned());
    }
    Err(anyhow!(
        "`{argument}` must be one of {}, got {value:?}",
        allowed.join(", ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Deserialize)]
    struct Probe {
        #[serde(default, deserialize_with = "lenient_u64")]
        id: Option<u64>,
        #[serde(default, deserialize_with = "lenient_string")]
        project: Option<String>,
    }

    #[test]
    fn ids_and_projects_accept_numbers_and_strings() {
        let probe: Probe =
            serde_json::from_value(serde_json::json!({"id": "!412", "project": 371})).unwrap();
        assert_eq!(probe.id, Some(412));
        assert_eq!(probe.project.as_deref(), Some("371"));
        let probe: Probe = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(probe.id, None);
    }

    #[test]
    fn a_page_is_bounded() {
        assert_eq!(page(None), 1);
        assert_eq!(page(Some(0)), 1);
        assert_eq!(page(Some(u64::MAX)), 10_000);
    }
}
