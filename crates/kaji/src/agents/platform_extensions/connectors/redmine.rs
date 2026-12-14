//! `redmine`: read issues, statuses, time-entry activities and projects
//! through the Redmine REST JSON API.

use super::args::{self, lenient_string, lenient_u64, required};
use super::http::{self, Auth, ConnectorHttp};
use super::output::{
    self, day, items, more_pages, next_page_from_total, one_line, render_list, scalar, text,
    PAGE_SIZE,
};
use anyhow::{bail, Result};
use rmcp::model::JsonObject;
use serde::Deserialize;
use serde_json::{json, Value};

pub const TOOL: &str = "redmine";
pub const AUTH_HEADER: &str = "x-redmine-api-key";

const ORIGIN: &str = "a Redmine instance";

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Op {
    Issue,
    Issues,
    Statuses,
    Activities,
    Projects,
}

impl Op {
    fn name(self) -> &'static str {
        match self {
            Op::Issue => "issue",
            Op::Issues => "issues",
            Op::Statuses => "statuses",
            Op::Activities => "activities",
            Op::Projects => "projects",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Params {
    pub op: Op,
    #[serde(default, deserialize_with = "lenient_u64")]
    pub id: Option<u64>,
    #[serde(default, deserialize_with = "lenient_string")]
    pub project: Option<String>,
    #[serde(default, deserialize_with = "lenient_string")]
    pub status: Option<String>,
    #[serde(default)]
    pub mine: Option<bool>,
    #[serde(default, deserialize_with = "lenient_u64")]
    pub page: Option<u64>,
}

pub fn description() -> String {
    format!(
        "Read Redmine (read-only). op and its arguments (* = required): issue(id*) with journals, \
         custom fields, allowed statuses and attachment names · issues(project, status = \
         open|closed|*|status id, default open; mine, default true; page) · statuses · \
         activities · projects(page). Lists show {PAGE_SIZE} items per page."
    )
}

pub fn schema() -> JsonObject {
    let schema = json!({
        "type": "object",
        "properties": {
            "op": {"type": "string", "enum": ["issue", "issues", "statuses", "activities", "projects"]},
            "id": {"type": "integer", "description": "Issue number"},
            "project": {"type": "string", "description": "Project identifier or id"},
            "status": {"type": "string", "description": "open, closed, * or a status id"},
            "mine": {"type": "boolean", "description": "Only issues assigned to you (default true)"},
            "page": {"type": "integer", "description": "From 1"}
        },
        "required": ["op"]
    });
    match schema {
        Value::Object(object) => object,
        _ => unreachable!("the redmine schema is a JSON object"),
    }
}

pub fn auth(token: String) -> Auth {
    Auth::Header {
        name: AUTH_HEADER,
        token,
    }
}

pub async fn call(
    http: &ConnectorHttp,
    auth: &Auth,
    arguments: Option<JsonObject>,
) -> Result<String> {
    let params: Params = args::parse(TOOL, arguments)?;
    let op = params.op.name();
    let page = args::page(params.page);
    let body = match params.op {
        Op::Issue => {
            let id = *required(&params.id, TOOL, op, "id")?;
            issue(http, auth, id).await?
        }
        Op::Issues => issues(http, auth, &params, page).await?,
        Op::Statuses => statuses(http, auth).await?,
        Op::Activities => activities(http, auth).await?,
        Op::Projects => projects(http, auth, page).await?,
    };
    let source = format!("Redmine {} — {op}", http.host());
    Ok(super::untrusted_frame(ORIGIN, &source, &body))
}

fn offset(page: u32) -> Vec<(&'static str, String)> {
    vec![
        ("limit", PAGE_SIZE.to_string()),
        (
            "offset",
            (u64::from(page - 1) * u64::from(PAGE_SIZE)).to_string(),
        ),
    ]
}

fn footer(value: &Value, page: u32) -> Option<String> {
    let total = value.get("total_count").and_then(Value::as_u64)?;
    more_pages(next_page_from_total(page, PAGE_SIZE, total), Some(total))
}

fn name_and_id(value: &Value, pointer: &str) -> String {
    let name = text(value, &format!("{pointer}/name"));
    let id = scalar(value, &format!("{pointer}/id"));
    match (name, id.as_str()) {
        ("", "") => "-".to_owned(),
        (name, "") => name.to_owned(),
        (name, id) => format!("{name} ({id})"),
    }
}

fn status_filter(status: &str) -> Result<String> {
    let status = status.trim();
    if matches!(status, "open" | "closed" | "*")
        || (!status.is_empty() && status.chars().all(|ch| ch.is_ascii_digit()))
    {
        return Ok(status.to_owned());
    }
    bail!("`status` must be open, closed, * or a numeric status id, got {status:?}")
}

async fn issue(http: &ConnectorHttp, auth: &Auth, id: u64) -> Result<String> {
    let file = format!("{id}.json");
    let url = http.url(
        &["issues", file.as_str()],
        &[(
            "include",
            "journals,attachments,allowed_statuses".to_owned(),
        )],
    )?;
    let document = http.get(url, auth).await?.json(http.label())?;
    let missing = Value::Null;
    let issue = document.get("issue").unwrap_or(&missing);

    let mut rendered = format!(
        "#{} [{}] {}\nproject {} · status {} · priority {} · done {} %\nauthor {} · assignee {} · target version {}\nstart {} · due {} · created {} · updated {}",
        scalar(issue, "/id"),
        text(issue, "/tracker/name"),
        one_line(text(issue, "/subject"), 300),
        name_and_id(issue, "/project"),
        name_and_id(issue, "/status"),
        text(issue, "/priority/name"),
        scalar(issue, "/done_ratio"),
        text(issue, "/author/name"),
        text(issue, "/assigned_to/name"),
        name_and_id(issue, "/fixed_version"),
        text(issue, "/start_date"),
        text(issue, "/due_date"),
        day(text(issue, "/created_on")),
        day(text(issue, "/updated_on")),
    );

    let custom_fields = items(issue, "/custom_fields");
    if !custom_fields.is_empty() {
        rendered.push_str("\nCustom fields:");
        for field in custom_fields {
            let value = match field.get("value") {
                Some(Value::Array(values)) => values
                    .iter()
                    .map(|value| scalar(value, ""))
                    .collect::<Vec<_>>()
                    .join(", "),
                Some(_) => scalar(field, "/value"),
                None => String::new(),
            };
            rendered.push_str(&format!(
                "\n  {} ({}): {}",
                text(field, "/name"),
                scalar(field, "/id"),
                one_line(&value, 300)
            ));
        }
    }

    match issue.get("allowed_statuses").and_then(Value::as_array) {
        Some(allowed) => {
            let allowed: Vec<String> = allowed
                .iter()
                .map(|status| format!("{} ({})", text(status, "/name"), scalar(status, "/id")))
                .collect();
            rendered.push_str(&format!("\nAllowed next statuses: {}", allowed.join(", ")));
        }
        None => rendered.push_str("\nAllowed next statuses: not reported by this Redmine"),
    }

    let attachments = items(issue, "/attachments");
    if !attachments.is_empty() {
        rendered.push_str("\nAttachments:");
        for attachment in attachments {
            rendered.push_str(&format!(
                "\n  {} ({} bytes)",
                text(attachment, "/filename"),
                scalar(attachment, "/filesize")
            ));
        }
    }

    rendered.push_str(&format!(
        "\n\nDescription:\n{}",
        text(issue, "/description").trim()
    ));

    let journals = items(issue, "/journals");
    if !journals.is_empty() {
        rendered.push_str("\n\nJournal (oldest first):");
        for journal in journals {
            let changes: Vec<String> = items(journal, "/details")
                .iter()
                .map(|detail| {
                    format!(
                        "{} {}→{}",
                        text(detail, "/name"),
                        scalar(detail, "/old_value"),
                        scalar(detail, "/new_value")
                    )
                })
                .collect();
            let changes = if changes.is_empty() {
                String::new()
            } else {
                format!(" [{}]", changes.join("; "))
            };
            rendered.push_str(&format!(
                "\n#{} {} {}{changes}: {}",
                scalar(journal, "/id"),
                text(journal, "/user/name"),
                day(text(journal, "/created_on")),
                one_line(text(journal, "/notes"), 2_000)
            ));
        }
    }
    Ok(output::cap_head(rendered))
}

async fn issues(http: &ConnectorHttp, auth: &Auth, params: &Params, page: u32) -> Result<String> {
    let status = match &params.status {
        Some(status) => status_filter(status)?,
        None => "open".to_owned(),
    };
    let mut query = vec![
        ("status_id", status.clone()),
        ("sort", "updated_on:desc".to_owned()),
    ];
    if let Some(project) = &params.project {
        query.push((
            "project_id",
            http::plain_key("project", project, &['-', '_'])?,
        ));
    }
    if params.mine.unwrap_or(true) {
        query.push(("assigned_to_id", "me".to_owned()));
    }
    query.extend(offset(page));
    let url = http.url(&["issues.json"], &query)?;
    let document = http.get(url, auth).await?.json(http.label())?;
    let lines: Vec<String> = items(&document, "/issues")
        .iter()
        .map(|issue| {
            format!(
                "#{} [{}] {} {} \"{}\" {} assignee {} updated {}",
                scalar(issue, "/id"),
                text(issue, "/tracker/name"),
                text(issue, "/status/name"),
                text(issue, "/priority/name"),
                one_line(text(issue, "/subject"), 150),
                text(issue, "/project/name"),
                text(issue, "/assigned_to/name"),
                day(text(issue, "/updated_on")),
            )
        })
        .collect();
    Ok(render_list(
        &format!("Issues (status {status}), page {page}:"),
        &lines,
        footer(&document, page),
    ))
}

async fn statuses(http: &ConnectorHttp, auth: &Auth) -> Result<String> {
    let url = http.url(&["issue_statuses.json"], &[])?;
    let document = http.get(url, auth).await?.json(http.label())?;
    let lines: Vec<String> = items(&document, "/issue_statuses")
        .iter()
        .map(|status| {
            let closed = if status.get("is_closed").and_then(Value::as_bool) == Some(true) {
                " [closed]"
            } else {
                ""
            };
            format!(
                "{} {}{closed}",
                scalar(status, "/id"),
                text(status, "/name")
            )
        })
        .collect();
    Ok(render_list("Issue statuses (id name):", &lines, None))
}

async fn activities(http: &ConnectorHttp, auth: &Auth) -> Result<String> {
    let url = http.url(&["enumerations", "time_entry_activities.json"], &[])?;
    let document = http.get(url, auth).await?.json(http.label())?;
    let lines: Vec<String> = items(&document, "/time_entry_activities")
        .iter()
        .map(|activity| {
            let default = if activity.get("is_default").and_then(Value::as_bool) == Some(true) {
                " [default]"
            } else {
                ""
            };
            format!(
                "{} {}{default}",
                scalar(activity, "/id"),
                text(activity, "/name")
            )
        })
        .collect();
    Ok(render_list(
        "Time-entry activities (id name):",
        &lines,
        None,
    ))
}

async fn projects(http: &ConnectorHttp, auth: &Auth, page: u32) -> Result<String> {
    let url = http.url(&["projects.json"], &offset(page))?;
    let document = http.get(url, auth).await?.json(http.label())?;
    let lines: Vec<String> = items(&document, "/projects")
        .iter()
        .map(|project| {
            format!(
                "{} {} \"{}\"",
                scalar(project, "/id"),
                text(project, "/identifier"),
                one_line(text(project, "/name"), 120)
            )
        })
        .collect();
    Ok(render_list(
        &format!("Projects (id identifier name), page {page}:"),
        &lines,
        footer(&document, page),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_schema_property_is_a_field() {
        let example = json!({
            "op": "issues", "id": "#14136", "project": "eos-v2", "status": "7",
            "mine": false, "page": 2
        });
        let properties = schema()["properties"].as_object().unwrap().len();
        assert_eq!(properties, example.as_object().unwrap().len());
        let params: Params = serde_json::from_value(example).unwrap();
        assert_eq!(params.id, Some(14136));
    }

    #[test]
    fn every_op_deserialises() {
        for op in ["issue", "issues", "statuses", "activities", "projects"] {
            let params: Params = serde_json::from_value(json!({"op": op})).unwrap();
            assert_eq!(params.op.name(), op);
        }
    }

    #[test]
    fn a_status_filter_is_a_keyword_or_an_id() {
        assert!(status_filter("open").is_ok());
        assert!(status_filter("11").is_ok());
        assert!(status_filter("open&x=1").is_err());
    }
}
