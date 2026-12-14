//! `sonar`: read a project's quality gate and its issues (SonarQube Web API).

use super::args::{self, lenient_string, lenient_u64, required};
use super::http::{self, Auth, ConnectorHttp};
use super::output::{
    items, more_pages, next_page_from_total, one_line, render_list, scalar, text, PAGE_SIZE,
};
use anyhow::{bail, Result};
use rmcp::model::JsonObject;
use serde::Deserialize;
use serde_json::{json, Value};

pub const TOOL: &str = "sonar";

const ORIGIN: &str = "a SonarQube instance";
const KEY_CHARS: &[char] = &['-', '_', '.', ':'];

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Op {
    Gate,
    Issues,
}

impl Op {
    fn name(self) -> &'static str {
        match self {
            Op::Gate => "gate",
            Op::Issues => "issues",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Params {
    pub op: Op,
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default, deserialize_with = "lenient_string")]
    pub pull_request: Option<String>,
    #[serde(default)]
    pub new_code: Option<bool>,
    #[serde(default)]
    pub rule: Option<String>,
    #[serde(default, deserialize_with = "lenient_u64")]
    pub page: Option<u64>,
}

pub fn description() -> String {
    format!(
        "Read SonarQube (read-only). op and its arguments (* = required): gate(project*, branch \
         or pull_request) quality gate status and conditions · issues(project*, branch or \
         pull_request, new_code default true, rule, page) unresolved issues. Lists show \
         {PAGE_SIZE} items per page."
    )
}

pub fn schema() -> JsonObject {
    let schema = json!({
        "type": "object",
        "properties": {
            "op": {"type": "string", "enum": ["gate", "issues"]},
            "project": {"type": "string", "description": "Project key"},
            "branch": {"type": "string"},
            "pull_request": {"type": "string", "description": "Pull request id (instead of branch)"},
            "new_code": {"type": "boolean", "description": "issues: only new code (default true)"},
            "rule": {"type": "string", "description": "issues: rule key, e.g. typescript:S1854"},
            "page": {"type": "integer", "description": "From 1"}
        },
        "required": ["op"]
    });
    match schema {
        Value::Object(object) => object,
        _ => unreachable!("the sonar schema is a JSON object"),
    }
}

pub fn auth(token: String) -> Auth {
    Auth::BasicUser(token)
}

pub async fn call(
    http: &ConnectorHttp,
    auth: &Auth,
    arguments: Option<JsonObject>,
) -> Result<String> {
    let params: Params = args::parse(TOOL, arguments)?;
    let op = params.op.name();
    let project = http::plain_key(
        "project",
        required(&params.project, TOOL, op, "project")?,
        KEY_CHARS,
    )?;
    let target = target(&params)?;
    let body = match params.op {
        Op::Gate => gate(http, auth, &project, &target).await?,
        Op::Issues => issues(http, auth, &project, &target, &params).await?,
    };
    let source = format!("SonarQube {} — {op}", http.host());
    Ok(super::untrusted_frame(ORIGIN, &source, &body))
}

/// The branch or pull request filter, as `(parameter, value)`.
fn target(params: &Params) -> Result<Option<(&'static str, String)>> {
    match (&params.branch, &params.pull_request) {
        (Some(_), Some(_)) => bail!("sonar: give `branch` or `pull_request`, not both"),
        (Some(branch), None) => Ok(Some(("branch", http::git_ref("branch", branch)?))),
        (None, Some(pull_request)) => Ok(Some((
            "pullRequest",
            http::plain_key("pull_request", pull_request, KEY_CHARS)?,
        ))),
        (None, None) => Ok(None),
    }
}

fn target_label(target: &Option<(&'static str, String)>) -> String {
    match target {
        Some(("branch", branch)) => format!(" on branch {branch}"),
        Some((_, pull_request)) => format!(" on pull request {pull_request}"),
        None => " on the main branch".to_owned(),
    }
}

async fn gate(
    http: &ConnectorHttp,
    auth: &Auth,
    project: &str,
    target: &Option<(&'static str, String)>,
) -> Result<String> {
    let mut query = vec![("projectKey", project.to_owned())];
    if let Some((name, value)) = target {
        query.push((*name, value.clone()));
    }
    let url = http.url(&["api", "qualitygates", "project_status"], &query)?;
    let document = http.get(url, auth).await?.json(http.label())?;
    let lines: Vec<String> = items(&document, "/projectStatus/conditions")
        .iter()
        .map(|condition| {
            format!(
                "{} {} actual {} ({} {})",
                text(condition, "/metricKey"),
                text(condition, "/status"),
                scalar(condition, "/actualValue"),
                text(condition, "/comparator"),
                scalar(condition, "/errorThreshold"),
            )
        })
        .collect();
    Ok(render_list(
        &format!(
            "Quality gate of {project}{}: {}\nConditions (metric status actual (comparator threshold)):",
            target_label(target),
            text(&document, "/projectStatus/status")
        ),
        &lines,
        None,
    ))
}

async fn issues(
    http: &ConnectorHttp,
    auth: &Auth,
    project: &str,
    target: &Option<(&'static str, String)>,
    params: &Params,
) -> Result<String> {
    let page = args::page(params.page);
    let new_code = params.new_code.unwrap_or(true);
    let mut query = vec![
        ("componentKeys", project.to_owned()),
        ("resolved", "false".to_owned()),
        ("ps", PAGE_SIZE.to_string()),
        ("p", page.to_string()),
    ];
    if let Some((name, value)) = target {
        query.push((*name, value.clone()));
    }
    if new_code {
        query.push(("inNewCodePeriod", "true".to_owned()));
    }
    if let Some(rule) = &params.rule {
        query.push(("rules", http::plain_key("rule", rule, KEY_CHARS)?));
    }
    let url = http.url(&["api", "issues", "search"], &query)?;
    let document = http.get(url, auth).await?.json(http.label())?;
    let lines: Vec<String> = items(&document, "/issues")
        .iter()
        .map(|issue| {
            let severity = match text(issue, "/severity") {
                "" => items(issue, "/impacts")
                    .iter()
                    .map(|impact| {
                        format!(
                            "{}:{}",
                            text(impact, "/softwareQuality"),
                            text(impact, "/severity")
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(","),
                severity => severity.to_owned(),
            };
            let component = text(issue, "/component");
            let file = component
                .split_once(':')
                .map_or(component, |(_, path)| path);
            format!(
                "{severity} {} {} {file}:{} \"{}\" {}",
                text(issue, "/type"),
                text(issue, "/rule"),
                scalar(issue, "/line"),
                one_line(text(issue, "/message"), 200),
                text(issue, "/key"),
            )
        })
        .collect();
    let total = document.pointer("/paging/total").and_then(Value::as_u64);
    let footer = total
        .and_then(|total| more_pages(next_page_from_total(page, PAGE_SIZE, total), Some(total)));
    let scope = if new_code { "new code" } else { "all code" };
    Ok(render_list(
        &format!(
            "Unresolved issues of {project}{} ({scope}), page {page} (severity type rule file:line message key):",
            target_label(target)
        ),
        &lines,
        footer,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_schema_property_is_a_field() {
        let example = json!({
            "op": "issues", "project": "eos-front", "branch": "develop", "pull_request": 412,
            "new_code": false, "rule": "typescript:S1854", "page": 1
        });
        let properties = schema()["properties"].as_object().unwrap().len();
        assert_eq!(properties, example.as_object().unwrap().len());
        let params: Params = serde_json::from_value(example).unwrap();
        assert!(target(&params).is_err(), "branch and pull_request together");
    }

    #[test]
    fn every_op_deserialises() {
        for op in ["gate", "issues"] {
            let params: Params = serde_json::from_value(json!({"op": op})).unwrap();
            assert_eq!(params.op.name(), op);
        }
    }
}
