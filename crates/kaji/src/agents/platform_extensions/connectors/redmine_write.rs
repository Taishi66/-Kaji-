//! `redmine_write`: update an issue, log time, create an issue. Each op
//! follows the verified-write protocol of [`super::verify`]: pre-read, one
//! write, re-read, compare.

use super::args::{self, lenient_string, lenient_u64, required};
use super::http::{self, Auth, ConnectorHttp, WriteMethod};
use super::output::{items, scalar, text};
use super::verify::{self, Check};
use anyhow::{anyhow, bail, Result};
use rmcp::model::JsonObject;
use serde::Deserialize;
use serde_json::{json, Map, Value};

pub const TOOL: &str = "redmine_write";

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Op {
    Update,
    LogTime,
    Create,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Params {
    pub op: Op,
    #[serde(default, deserialize_with = "lenient_u64")]
    pub id: Option<u64>,
    #[serde(default, deserialize_with = "lenient_string")]
    pub status: Option<String>,
    #[serde(default, deserialize_with = "lenient_u64")]
    pub done_ratio: Option<u64>,
    #[serde(default)]
    pub notes: Option<String>,
    #[serde(default)]
    pub custom_fields: Option<Map<String, Value>>,
    #[serde(default)]
    pub hours: Option<Value>,
    #[serde(default, deserialize_with = "lenient_string")]
    pub activity: Option<String>,
    #[serde(default)]
    pub spent_on: Option<String>,
    #[serde(default)]
    pub comments: Option<String>,
    #[serde(default, deserialize_with = "lenient_string")]
    pub project: Option<String>,
    #[serde(default)]
    pub subject: Option<String>,
    #[serde(default, deserialize_with = "lenient_string")]
    pub tracker: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
}

pub fn description() -> String {
    "Write to Redmine. Every call is confirmed by the user and verified by re-reading; a result \
     starting NOT APPLIED, PARTIALLY APPLIED or OUTCOME UNKNOWN means the change is not done. \
     op (* = required): update(id*, status = name or id, done_ratio, notes, custom_fields) · \
     log_time(id*, hours*, activity* = name or id, spent_on = YYYY-MM-DD, default today; \
     comments) · create(project*, subject*, tracker = name or id, description, custom_fields). \
     custom_fields is an object {\"<field id>\": value}."
        .to_owned()
}

pub fn schema() -> JsonObject {
    let schema = json!({
        "type": "object",
        "properties": {
            "op": {"type": "string", "enum": ["update", "log_time", "create"]},
            "id": {"type": "integer", "description": "Issue number"},
            "status": {"type": "string", "description": "Status name or id"},
            "done_ratio": {"type": "integer", "description": "0 to 100"},
            "notes": {"type": "string"},
            "custom_fields": {"type": "object", "description": "{\"<field id>\": value}"},
            "hours": {"type": "number"},
            "activity": {"type": "string", "description": "Activity name or id"},
            "spent_on": {"type": "string", "description": "YYYY-MM-DD"},
            "comments": {"type": "string"},
            "project": {"type": "string", "description": "Project identifier or id"},
            "subject": {"type": "string"},
            "tracker": {"type": "string", "description": "Tracker name or id"},
            "description": {"type": "string"}
        },
        "required": ["op"]
    });
    match schema {
        Value::Object(object) => object,
        _ => unreachable!("the redmine_write schema is a JSON object"),
    }
}

pub async fn call(
    http: &ConnectorHttp,
    auth: &Auth,
    arguments: Option<JsonObject>,
) -> Result<String> {
    let params: Params = args::parse(TOOL, arguments)?;
    let target = Target { http, auth };
    match params.op {
        Op::Update => update(&target, &params).await,
        Op::LogTime => log_time(&target, &params).await,
        Op::Create => create(&target, &params).await,
    }
}

struct Target<'a> {
    http: &'a ConnectorHttp,
    auth: &'a Auth,
}

impl Target<'_> {
    async fn read(&self, segments: &[&str], query: &[(&str, String)]) -> Result<Value> {
        let url = self.http.url(segments, query)?;
        self.http.get(url, self.auth).await?.json(self.http.label())
    }

    async fn my_id(&self) -> Result<String> {
        let me = self.read(&["users", "current.json"], &[]).await?;
        let id = scalar(&me, "/user/id");
        if id.is_empty() {
            bail!("Redmine did not say who the API key belongs to");
        }
        Ok(id)
    }

    async fn send(
        &self,
        method: WriteMethod,
        segments: &[&str],
        body: &Value,
    ) -> Result<(Option<Value>, Option<String>)> {
        let url = self.http.url(segments, &[])?;
        let sent = self.http.send(method, url, self.auth, body).await?;
        let (reply, transport) = verify::after_send(sent)?;
        Ok((
            reply.map(|reply| reply.json(self.http.label()).unwrap_or(Value::Null)),
            transport,
        ))
    }
}

/// Resolves a name or an id against a Redmine list (`/issue_statuses.json`
/// and the like): an exact match ignoring case, never a guess.
fn resolve_named(
    list: &Value,
    pointer: &str,
    kind: &str,
    wanted: &str,
) -> Result<(String, String)> {
    let wanted = wanted.trim();
    let entries = items(list, pointer);
    let found: Vec<&Value> = if wanted.chars().all(|ch| ch.is_ascii_digit()) && !wanted.is_empty() {
        entries
            .iter()
            .filter(|entry| scalar(entry, "/id") == wanted)
            .collect()
    } else {
        entries
            .iter()
            .filter(|entry| text(entry, "/name").eq_ignore_ascii_case(wanted))
            .collect()
    };
    match found.as_slice() {
        [entry] => Ok((scalar(entry, "/id"), text(entry, "/name").to_owned())),
        [] => {
            let known: Vec<String> = entries
                .iter()
                .map(|entry| format!("{} ({})", text(entry, "/name"), scalar(entry, "/id")))
                .collect();
            Err(verify::not_applied(format!(
                "unknown {kind} {wanted:?}; known: {}",
                known.join(", ")
            )))
        }
        _ => Err(verify::not_applied(format!(
            "{kind} {wanted:?} is ambiguous; give its id"
        ))),
    }
}

fn value_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn custom_field_payload(fields: &Map<String, Value>) -> Result<Vec<Value>> {
    fields
        .iter()
        .map(|(id, value)| {
            let id: u64 = id
                .trim()
                .parse()
                .map_err(|_| anyhow!("custom_fields keys are field ids, got {id:?}"))?;
            Ok(json!({"id": id, "value": value}))
        })
        .collect()
}

fn custom_field_checks(issue: &Value, fields: &Map<String, Value>) -> Vec<Check> {
    fields
        .iter()
        .map(|(id, requested)| {
            let remote = items(issue, "/custom_fields")
                .iter()
                .find(|field| scalar(field, "/id") == id.trim())
                .map(|field| value_text(field.get("value").unwrap_or(&Value::Null)))
                .unwrap_or_else(|| "(no such field on this issue)".to_owned());
            Check::text(
                &format!("custom field {id}"),
                &value_text(requested),
                &remote,
            )
        })
        .collect()
}

fn max_journal_id(issue: &Value) -> u64 {
    items(issue, "/journals")
        .iter()
        .filter_map(|journal| journal.get("id").and_then(Value::as_u64))
        .max()
        .unwrap_or(0)
}

struct UpdateRequest<'a> {
    file: &'a str,
    status: Option<(String, String)>,
    done_ratio: Option<u64>,
    notes: Option<&'a str>,
    custom_fields: Option<&'a Map<String, Value>>,
    previous_journal: u64,
    my_id: &'a str,
}

async fn update(target: &Target<'_>, params: &Params) -> Result<String> {
    let op = "update";
    let id = *required(&params.id, TOOL, op, "id")?;
    let notes = params
        .notes
        .as_deref()
        .filter(|notes| !notes.trim().is_empty());
    if params.status.is_none()
        && params.done_ratio.is_none()
        && notes.is_none()
        && params.custom_fields.as_ref().is_none_or(Map::is_empty)
    {
        bail!("{TOOL} update: nothing to change; give status, done_ratio, notes or custom_fields");
    }
    if params.done_ratio.is_some_and(|ratio| ratio > 100) {
        bail!("{TOOL} update: `done_ratio` is a percentage, 0 to 100");
    }
    let file = format!("{id}.json");
    let issue_doc = target
        .read(
            &["issues", file.as_str()],
            &[("include", "journals,allowed_statuses".to_owned())],
        )
        .await?;
    let issue = issue_doc.get("issue").cloned().unwrap_or(Value::Null);

    let status = match params.status.as_deref() {
        Some(wanted) => {
            let statuses = target.read(&["issue_statuses.json"], &[]).await?;
            Some(resolve_named(
                &statuses,
                "/issue_statuses",
                "status",
                wanted,
            )?)
        }
        None => None,
    };
    if let (Some((status_id, status_name)), Some(allowed)) = (
        &status,
        issue.get("allowed_statuses").and_then(Value::as_array),
    ) {
        let current = scalar(&issue, "/status/id");
        if *status_id != current
            && !allowed
                .iter()
                .any(|entry| scalar(entry, "/id") == *status_id)
        {
            let names: Vec<String> = allowed
                .iter()
                .map(|entry| format!("{} ({})", text(entry, "/name"), scalar(entry, "/id")))
                .collect();
            return Err(verify::not_applied(format!(
                "transition {} → {status_name} not allowed; allowed: {}",
                text(&issue, "/status/name"),
                names.join(", ")
            )));
        }
    }
    let my_id = target.my_id().await?;

    let mut change = Map::new();
    if let Some((status_id, _)) = &status {
        change.insert("status_id".to_owned(), json!(status_id.parse::<u64>().ok()));
    }
    if let Some(ratio) = params.done_ratio {
        change.insert("done_ratio".to_owned(), json!(ratio));
    }
    if let Some(notes) = notes {
        change.insert("notes".to_owned(), json!(notes));
    }
    if let Some(fields) = &params.custom_fields {
        change.insert(
            "custom_fields".to_owned(),
            Value::Array(custom_field_payload(fields)?),
        );
    }
    let (_, transport) = target
        .send(
            WriteMethod::Put,
            &["issues", file.as_str()],
            &json!({"issue": change}),
        )
        .await?;

    let request = UpdateRequest {
        file: &file,
        status,
        done_ratio: params.done_ratio,
        notes,
        custom_fields: params.custom_fields.as_ref(),
        previous_journal: max_journal_id(&issue),
        my_id: &my_id,
    };
    let what = format!("update issue #{id}");
    let request = &request;
    verify::settle(&what, transport, move || reread_update(target, request)).await
}

async fn reread_update(target: &Target<'_>, request: &UpdateRequest<'_>) -> Result<Vec<Check>> {
    let document = target
        .read(
            &["issues", request.file],
            &[("include", "journals".to_owned())],
        )
        .await?;
    let missing = Value::Null;
    let issue = document.get("issue").unwrap_or(&missing);
    let mut checks = Vec::new();
    if let Some((status_id, status_name)) = &request.status {
        let remote_id = scalar(issue, "/status/id");
        checks.push(Check::flag(
            "status",
            remote_id == *status_id,
            &format!("{status_name} ({status_id})"),
            &format!("{} ({remote_id})", text(issue, "/status/name")),
        ));
    }
    if let Some(ratio) = request.done_ratio {
        checks.push(Check::new(
            "done_ratio",
            ratio.to_string(),
            scalar(issue, "/done_ratio"),
        ));
    }
    if let Some(notes) = request.notes {
        let added = items(issue, "/journals").iter().any(|journal| {
            journal.get("id").and_then(Value::as_u64).unwrap_or(0) > request.previous_journal
                && scalar(journal, "/user/id") == request.my_id
                && Check::text("notes", notes, text(journal, "/notes")).applied
        });
        checks.push(Check::flag(
            "notes",
            added,
            &format!("a new journal by you ({} chars)", notes.chars().count()),
            if added { "present" } else { "no such journal" },
        ));
    }
    if let Some(fields) = request.custom_fields {
        checks.extend(custom_field_checks(issue, fields));
    }
    Ok(checks)
}

fn hours_of(params: &Params) -> Result<f64> {
    let hours = match required(&params.hours, TOOL, "log_time", "hours")? {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().replace(',', ".").parse().ok(),
        _ => None,
    };
    match hours {
        Some(hours) if hours > 0.0 && hours <= 24.0 => Ok(hours),
        _ => bail!("{TOOL} log_time: `hours` must be a number above 0 and at most 24"),
    }
}

fn spent_on_of(params: &Params) -> Result<String> {
    match params.spent_on.as_deref().map(str::trim) {
        Some(day) => {
            chrono::NaiveDate::parse_from_str(day, "%Y-%m-%d").map_err(|_| {
                anyhow!("{TOOL} log_time: `spent_on` must be YYYY-MM-DD, got {day:?}")
            })?;
            Ok(day.to_owned())
        }
        None => Ok(chrono::Local::now().format("%Y-%m-%d").to_string()),
    }
}

/// Redmine's largest page: with more entries than this on one issue and day,
/// the earlier ids are not all known.
const SAME_DAY_LIMIT: u32 = 100;

/// The ids of a same-day listing, or `None` when the page does not hold them all.
fn listed_ids(list: &Value) -> Option<Vec<String>> {
    let entries = items(list, "/time_entries");
    let total = list
        .get("total_count")
        .and_then(Value::as_u64)
        .unwrap_or(entries.len() as u64);
    (total <= entries.len() as u64)
        .then(|| entries.iter().map(|entry| scalar(entry, "/id")).collect())
}

struct TimeRequest<'a> {
    issue: &'a str,
    hours: f64,
    activity_id: &'a str,
    spent_on: &'a str,
    comments: &'a str,
    my_id: &'a str,
    /// Ids of this user's entries on that issue and day before the write;
    /// `None` when they could not all be listed.
    earlier: Option<Vec<String>>,
}

impl TimeRequest<'_> {
    fn same_day_query(&self) -> Vec<(&'static str, String)> {
        vec![
            ("issue_id", self.issue.to_owned()),
            ("user_id", self.my_id.to_owned()),
            ("from", self.spent_on.to_owned()),
            ("to", self.spent_on.to_owned()),
            ("limit", SAME_DAY_LIMIT.to_string()),
        ]
    }

    fn checks(&self, entry: &Value) -> Vec<Check> {
        let hours = entry.get("hours").and_then(Value::as_f64);
        vec![
            Check::new("issue", self.issue, scalar(entry, "/issue/id")),
            Check::flag(
                "hours",
                hours.is_some_and(|hours| (hours - self.hours).abs() <= 0.01),
                &self.hours.to_string(),
                &scalar(entry, "/hours"),
            ),
            Check::new("activity", self.activity_id, scalar(entry, "/activity/id")),
            Check::new("spent_on", self.spent_on, text(entry, "/spent_on")),
            Check::text("comments", self.comments, text(entry, "/comments")),
        ]
    }

    fn matches(&self, entry: &Value) -> bool {
        self.checks(entry).iter().all(|check| check.applied)
    }
}

async fn log_time(target: &Target<'_>, params: &Params) -> Result<String> {
    let op = "log_time";
    let id = *required(&params.id, TOOL, op, "id")?;
    let hours = hours_of(params)?;
    let spent_on = spent_on_of(params)?;
    let comments = params.comments.as_deref().unwrap_or("").trim().to_owned();
    if comments.chars().count() > 255 {
        bail!("{TOOL} log_time: `comments` is limited to 255 characters");
    }
    let activities = target
        .read(&["enumerations", "time_entry_activities.json"], &[])
        .await?;
    let (activity_id, activity_name) = resolve_named(
        &activities,
        "/time_entry_activities",
        "activity",
        required(&params.activity, TOOL, op, "activity")?,
    )?;
    let my_id = target.my_id().await?;
    let issue = id.to_string();
    let mut request = TimeRequest {
        issue: &issue,
        hours,
        activity_id: &activity_id,
        spent_on: &spent_on,
        comments: &comments,
        my_id: &my_id,
        earlier: None,
    };
    let earlier = target
        .read(&["time_entries.json"], &request.same_day_query())
        .await?;
    request.earlier = listed_ids(&earlier);

    let body = json!({"time_entry": {
        "issue_id": id,
        "hours": hours,
        "activity_id": activity_id.parse::<u64>().ok(),
        "spent_on": spent_on,
        "comments": comments,
    }});
    let (reply, transport) = target
        .send(WriteMethod::Post, &["time_entries.json"], &body)
        .await?;
    let entry_id = reply
        .as_ref()
        .map(|reply| scalar(reply, "/time_entry/id"))
        .filter(|id| !id.is_empty());

    let what = match &entry_id {
        Some(entry) => format!("log {hours} h ({activity_name}) on #{id}, time entry {entry}"),
        None => format!("log {hours} h ({activity_name}) on #{id}"),
    };
    let (request, entry_id) = (&request, entry_id.as_deref());
    verify::settle(&what, transport, move || {
        reread_time(target, entry_id, request)
    })
    .await
}

/// Re-reads the new entry. When its id was lost with the answer, only an exact
/// match that did not exist before the write counts: an identical earlier
/// entry proves nothing.
async fn reread_time(
    target: &Target<'_>,
    entry_id: Option<&str>,
    request: &TimeRequest<'_>,
) -> Result<Vec<Check>> {
    if let Some(entry_id) = entry_id {
        let file = format!("{entry_id}.json");
        let document = target.read(&["time_entries", file.as_str()], &[]).await?;
        return Ok(request.checks(document.get("time_entry").unwrap_or(&Value::Null)));
    }
    let Some(earlier) = &request.earlier else {
        return Ok(vec![Check::new(
            "time entry",
            "logged",
            "cannot tell: too many entries that day to list the earlier ones",
        )]);
    };
    let list = target
        .read(&["time_entries.json"], &request.same_day_query())
        .await?;
    Ok(
        match items(&list, "/time_entries")
            .iter()
            .find(|entry| !earlier.contains(&scalar(entry, "/id")) && request.matches(entry))
        {
            Some(entry) => request.checks(entry),
            None => vec![Check::new("time entry", "logged", "no new entry found")],
        },
    )
}

struct CreateRequest<'a> {
    project: &'a str,
    subject: &'a str,
    tracker_id: Option<&'a str>,
    description: Option<&'a str>,
    custom_fields: Option<&'a Map<String, Value>>,
}

async fn create(target: &Target<'_>, params: &Params) -> Result<String> {
    let op = "create";
    let project = http::plain_key(
        "project",
        required(&params.project, TOOL, op, "project")?,
        &['-', '_'],
    )?;
    let subject = required(&params.subject, TOOL, op, "subject")?
        .trim()
        .to_owned();
    if subject.is_empty() {
        bail!("{TOOL} create: `subject` is empty");
    }
    let tracker = match params.tracker.as_deref() {
        Some(wanted) => {
            let trackers = target.read(&["trackers.json"], &[]).await?;
            Some(resolve_named(&trackers, "/trackers", "tracker", wanted)?)
        }
        None => None,
    };

    let mut issue = Map::new();
    issue.insert("project_id".to_owned(), json!(project));
    issue.insert("subject".to_owned(), json!(subject));
    if let Some((tracker_id, _)) = &tracker {
        issue.insert(
            "tracker_id".to_owned(),
            json!(tracker_id.parse::<u64>().ok()),
        );
    }
    if let Some(description) = &params.description {
        issue.insert("description".to_owned(), json!(description));
    }
    if let Some(fields) = &params.custom_fields {
        issue.insert(
            "custom_fields".to_owned(),
            Value::Array(custom_field_payload(fields)?),
        );
    }
    let (reply, transport) = target
        .send(
            WriteMethod::Post,
            &["issues.json"],
            &json!({"issue": issue}),
        )
        .await?;
    let new_id = reply
        .as_ref()
        .map(|reply| scalar(reply, "/issue/id"))
        .filter(|id| !id.is_empty());

    let request = CreateRequest {
        project: &project,
        subject: &subject,
        tracker_id: tracker.as_ref().map(|(id, _)| id.as_str()),
        description: params.description.as_deref(),
        custom_fields: params.custom_fields.as_ref(),
    };
    let what = match &new_id {
        Some(new_id) => format!("create issue #{new_id} in {project}"),
        None => format!("create an issue in {project}"),
    };
    let (request, new_id) = (&request, new_id.as_deref());
    verify::settle(&what, transport, move || {
        reread_created(target, new_id, request)
    })
    .await
}

async fn reread_created(
    target: &Target<'_>,
    new_id: Option<&str>,
    request: &CreateRequest<'_>,
) -> Result<Vec<Check>> {
    let Some(new_id) = new_id else {
        bail!("the new issue's id is unknown");
    };
    let file = format!("{new_id}.json");
    let document = target.read(&["issues", file.as_str()], &[]).await?;
    let missing = Value::Null;
    let issue = document.get("issue").unwrap_or(&missing);
    let mut checks = Vec::new();
    if request.project.chars().all(|ch| ch.is_ascii_digit()) {
        checks.push(Check::new(
            "project",
            request.project,
            scalar(issue, "/project/id"),
        ));
    }
    checks.push(Check::text(
        "subject",
        request.subject,
        text(issue, "/subject"),
    ));
    if let Some(tracker_id) = request.tracker_id {
        checks.push(Check::new(
            "tracker",
            tracker_id,
            scalar(issue, "/tracker/id"),
        ));
    }
    if let Some(description) = request.description {
        checks.push(Check::text(
            "description",
            description,
            text(issue, "/description"),
        ));
    }
    if let Some(fields) = request.custom_fields {
        checks.extend(custom_field_checks(issue, fields));
    }
    Ok(checks)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_field_the_issue_does_not_have_is_never_applied() {
        let issue = json!({"custom_fields": [{"id": 12, "value": ""}]});
        let applied = |field: &str| {
            let requested: Map<String, Value> = serde_json::from_value(json!({field: ""})).unwrap();
            custom_field_checks(&issue, &requested)[0].applied
        };
        assert!(applied("12"));
        assert!(!applied("33"));
    }

    #[test]
    fn every_op_deserialises() {
        for arguments in [
            json!({"op": "update", "id": "#14136", "status": "Code review", "done_ratio": 90, "notes": "n", "custom_fields": {"33": "x"}}),
            json!({"op": "log_time", "id": 14136, "hours": "1.5", "activity": "Dev", "spent_on": "2026-12-14", "comments": "c"}),
            json!({"op": "create", "project": "eos", "subject": "s", "tracker": 2, "description": "d", "custom_fields": {"33": 1}}),
        ] {
            let parsed: Result<Params> = args::parse(TOOL, arguments.as_object().cloned());
            assert!(parsed.is_ok(), "{arguments}: {parsed:?}");
        }
    }

    #[test]
    fn every_schema_property_is_a_field() {
        let properties = schema()["properties"].as_object().unwrap().clone();
        for name in properties.keys() {
            let mut arguments = Map::new();
            arguments.insert("op".to_owned(), json!("update"));
            if name != "op" {
                let value = match properties[name]["type"].as_str() {
                    Some("integer") | Some("number") => json!(1),
                    Some("object") => json!({}),
                    _ => json!("x"),
                };
                arguments.insert(name.clone(), value);
            }
            let parsed: Result<Params> = args::parse(TOOL, Some(arguments));
            assert!(parsed.is_ok(), "{name}: {parsed:?}");
        }
    }

    #[test]
    fn a_name_resolves_exactly_or_not_at_all() {
        let list = json!({"issue_statuses": [
            {"id": 2, "name": "In progress"},
            {"id": 7, "name": "Code review"},
        ]});
        assert_eq!(
            resolve_named(&list, "/issue_statuses", "status", "code REVIEW").unwrap(),
            ("7".to_owned(), "Code review".to_owned())
        );
        assert_eq!(
            resolve_named(&list, "/issue_statuses", "status", "2")
                .unwrap()
                .1,
            "In progress"
        );
        let error = resolve_named(&list, "/issue_statuses", "status", "review")
            .unwrap_err()
            .to_string();
        assert!(error.starts_with("NOT APPLIED: unknown status"), "{error}");
    }
}
