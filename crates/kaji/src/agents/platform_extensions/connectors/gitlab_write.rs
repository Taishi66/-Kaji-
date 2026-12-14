//! `gitlab_write`: tag, open a merge request, comment, reply, edit a note,
//! resolve a thread. Each op follows the verified-write protocol of
//! [`super::verify`]: pre-read, one write, re-read, compare.

use super::args::{self, lenient_string, lenient_u64, required};
use super::gitlab::api;
use super::http::{self, Auth, ConnectorHttp, WriteMethod};
use super::output::{items, scalar, text};
use super::verify::{self, Check};
use anyhow::{bail, Result};
use rmcp::model::JsonObject;
use serde::Deserialize;
use serde_json::{json, Value};

pub const TOOL: &str = "gitlab_write";

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Op {
    Tag,
    MrCreate,
    Comment,
    Reply,
    EditNote,
    Resolve,
}

impl Op {
    fn name(self) -> &'static str {
        match self {
            Op::Tag => "tag",
            Op::MrCreate => "mr_create",
            Op::Comment => "comment",
            Op::Reply => "reply",
            Op::EditNote => "edit_note",
            Op::Resolve => "resolve",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Params {
    pub op: Op,
    #[serde(default, deserialize_with = "lenient_string")]
    pub project: Option<String>,
    #[serde(default, deserialize_with = "lenient_u64")]
    pub iid: Option<u64>,
    #[serde(default)]
    pub tag: Option<String>,
    #[serde(default, rename = "ref")]
    pub git_ref: Option<String>,
    #[serde(default)]
    pub source_branch: Option<String>,
    #[serde(default)]
    pub target_branch: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub discussion_id: Option<String>,
    #[serde(default, deserialize_with = "lenient_u64")]
    pub note_id: Option<u64>,
    #[serde(default)]
    pub resolved: Option<bool>,
}

pub fn description() -> String {
    "Write to GitLab. Every call is confirmed by the user and verified by re-reading; a result \
     starting NOT APPLIED, PARTIALLY APPLIED or OUTCOME UNKNOWN means the change is not done. \
     op (* = required): tag(project*, tag*, ref*, body = message) · mr_create(project*, \
     source_branch*, target_branch*, title*, body = description; assigned to you, squash) · \
     comment(project*, iid*, body*) · reply(project*, iid*, discussion_id*, body*) · \
     edit_note(project*, iid*, note_id*, body*) · resolve(project*, iid*, discussion_id*, \
     resolved = true). A body line starting with / (a GitLab quick action) is refused."
        .to_owned()
}

pub fn schema() -> JsonObject {
    let schema = json!({
        "type": "object",
        "properties": {
            "op": {"type": "string", "enum": ["tag", "mr_create", "comment", "reply", "edit_note", "resolve"]},
            "project": {"type": "string", "description": "Numeric id or group/name path"},
            "iid": {"type": "integer", "description": "MR iid"},
            "tag": {"type": "string"},
            "ref": {"type": "string", "description": "Branch, tag or sha to tag"},
            "source_branch": {"type": "string"},
            "target_branch": {"type": "string"},
            "title": {"type": "string"},
            "body": {"type": "string", "description": "Note, MR description or tag message"},
            "discussion_id": {"type": "string"},
            "note_id": {"type": "integer"},
            "resolved": {"type": "boolean"}
        },
        "required": ["op"]
    });
    match schema {
        Value::Object(object) => object,
        _ => unreachable!("the gitlab_write schema is a JSON object"),
    }
}

pub async fn call(
    http: &ConnectorHttp,
    auth: &Auth,
    arguments: Option<JsonObject>,
) -> Result<String> {
    let params: Params = args::parse(TOOL, arguments)?;
    let op = params.op.name();
    let project = http::project_path(required(&params.project, TOOL, op, "project")?)?;
    let target = Target {
        http,
        auth,
        project: &project,
    };
    match params.op {
        Op::Tag => tag(&target, &params).await,
        Op::MrCreate => mr_create(&target, &params).await,
        Op::Comment => comment(&target, &params).await,
        Op::Reply => reply(&target, &params).await,
        Op::EditNote => edit_note(&target, &params).await,
        Op::Resolve => resolve(&target, &params).await,
    }
}

struct Target<'a> {
    http: &'a ConnectorHttp,
    auth: &'a Auth,
    project: &'a str,
}

impl Target<'_> {
    fn url(&self, rest: &[&str], query: &[(&str, String)]) -> Result<url::Url> {
        api(self.http, Some(self.project), rest, query)
    }

    async fn read(&self, rest: &[&str], query: &[(&str, String)]) -> Result<Value> {
        let url = self.url(rest, query)?;
        self.http.get(url, self.auth).await?.json(self.http.label())
    }

    async fn me(&self) -> Result<Value> {
        let url = api(self.http, None, &["user"], &[])?;
        self.http.get(url, self.auth).await?.json(self.http.label())
    }

    /// Sends the write; `Ok((reply, None))` when it was accepted, `Ok((None,
    /// Some(cause)))` when its fate is unknown.
    async fn send(
        &self,
        method: WriteMethod,
        rest: &[&str],
        query: &[(&str, String)],
        body: &Value,
    ) -> Result<(Option<Value>, Option<String>)> {
        let url = self.url(rest, query)?;
        let sent = self.http.send(method, url, self.auth, body).await?;
        let (reply, transport) = verify::after_send(sent)?;
        Ok((
            reply.map(|reply| reply.json(self.http.label()).unwrap_or(Value::Null)),
            transport,
        ))
    }

    fn mr(&self, iid: u64) -> String {
        format!("{}!{iid}", self.project)
    }
}

fn body_of<'a>(params: &'a Params, op: &str) -> Result<&'a str> {
    let body = required(&params.body, TOOL, op, "body")?;
    if body.trim().is_empty() {
        bail!("{TOOL} {op}: `body` is empty");
    }
    refuse_quick_actions(body)?;
    Ok(body)
}

/// GitLab runs a note or MR-description line that starts with `/` as a quick
/// action (`/merge`, `/approve`, `/close`, `/assign`…): an action far beyond
/// the text the person confirmed. Such a line is refused before any request.
fn refuse_quick_actions(text: &str) -> Result<()> {
    match text
        .lines()
        .enumerate()
        .find(|(_, line)| line.trim_start().starts_with('/'))
    {
        Some((index, line)) => Err(verify::not_applied(format!(
            "line {} of `body` starts with \"/\" ({}), which GitLab would run as a quick action; \
             rephrase it (a path can go in backticks)",
            index + 1,
            super::output::one_line(line.trim_start(), 40)
        ))),
        None => Ok(()),
    }
}

fn discussion_id(params: &Params, op: &str) -> Result<String> {
    http::plain_key(
        "discussion_id",
        required(&params.discussion_id, TOOL, op, "discussion_id")?,
        &[],
    )
}

async fn tag(target: &Target<'_>, params: &Params) -> Result<String> {
    let op = "tag";
    let name = http::git_ref("tag", required(&params.tag, TOOL, op, "tag")?)?;
    let git_ref = http::git_ref("ref", required(&params.git_ref, TOOL, op, "ref")?)?;
    let message = params
        .body
        .as_deref()
        .filter(|body| !body.trim().is_empty());

    let commit = target
        .read(&["repository", "commits", git_ref.as_str()], &[])
        .await?;
    let sha = text(&commit, "/id").to_owned();
    if sha.is_empty() {
        bail!("{TOOL} tag: GitLab gave no commit for {git_ref:?}");
    }
    let existing = target
        .http
        .get_any(
            target.url(&["repository", "tags", name.as_str()], &[])?,
            target.auth,
        )
        .await?;
    if existing.status != 404 {
        if (200..300).contains(&existing.status) {
            return Err(verify::not_applied(format!("tag {name} already exists")));
        }
        let path = format!("tags/{name}");
        return Err(target.http.status_error(&path, &existing));
    }

    let mut body = json!({"tag_name": name, "ref": sha});
    if let Some(message) = message {
        body["message"] = json!(message);
    }
    let (_, transport) = target
        .send(WriteMethod::Post, &["repository", "tags"], &[], &body)
        .await?;
    let what = format!("tag {name} at {} in {}", short(&sha), target.project);
    let (name, sha) = (name.as_str(), sha.as_str());
    verify::settle(&what, transport, move || {
        reread_tag(target, name, sha, message)
    })
    .await
}

async fn reread_tag(
    target: &Target<'_>,
    name: &str,
    sha: &str,
    message: Option<&str>,
) -> Result<Vec<Check>> {
    let reply = target
        .http
        .get_any(target.url(&["repository", "tags", name], &[])?, target.auth)
        .await?;
    if reply.status == 404 {
        return Ok(vec![Check::new("tag", name, "absent")]);
    }
    if !(200..300).contains(&reply.status) {
        return Err(target.http.status_error(&format!("tags/{name}"), &reply));
    }
    let tag = reply.json(target.http.label())?;
    let mut checks = vec![
        Check::new("tag", name, text(&tag, "/name")),
        Check::new("commit", sha, text(&tag, "/commit/id")),
    ];
    if let Some(message) = message {
        checks.push(Check::text("message", message, text(&tag, "/message")));
    }
    Ok(checks)
}

async fn mr_create(target: &Target<'_>, params: &Params) -> Result<String> {
    let op = "mr_create";
    let source = http::git_ref(
        "source_branch",
        required(&params.source_branch, TOOL, op, "source_branch")?,
    )?;
    let destination = http::git_ref(
        "target_branch",
        required(&params.target_branch, TOOL, op, "target_branch")?,
    )?;
    let title = required(&params.title, TOOL, op, "title")?
        .trim()
        .to_owned();
    if title.is_empty() {
        bail!("{TOOL} mr_create: `title` is empty");
    }
    let description = params.body.as_deref();
    if let Some(description) = description {
        refuse_quick_actions(description)?;
    }

    let me = target.me().await?;
    let my_id = scalar(&me, "/id");
    let open = open_mrs(target, &source, &destination).await?;
    if let Some(existing) = items(&open, "").first() {
        return Err(verify::not_applied(format!(
            "a merge request is already open: !{}",
            scalar(existing, "/iid")
        )));
    }

    let mut body = json!({
        "source_branch": source,
        "target_branch": destination,
        "title": title,
        "assignee_id": me.get("id").cloned().unwrap_or(Value::Null),
        "squash": true,
    });
    if let Some(description) = description {
        body["description"] = json!(description);
    }
    let (reply, transport) = target
        .send(WriteMethod::Post, &["merge_requests"], &[], &body)
        .await?;
    let iid = reply
        .as_ref()
        .and_then(|reply| reply.get("iid"))
        .and_then(Value::as_u64);
    let what = match iid {
        Some(iid) => format!("create MR {}", target.mr(iid)),
        None => format!("create MR {source} → {destination} in {}", target.project),
    };
    let request = MrRequest {
        source: &source,
        destination: &destination,
        title: &title,
        description,
        my_id: &my_id,
    };
    let request = &request;
    verify::settle(&what, transport, move || reread_mr(target, iid, request)).await
}

async fn open_mrs(target: &Target<'_>, source: &str, destination: &str) -> Result<Value> {
    target
        .read(
            &["merge_requests"],
            &[
                ("state", "opened".to_owned()),
                ("source_branch", source.to_owned()),
                ("target_branch", destination.to_owned()),
            ],
        )
        .await
}

struct MrRequest<'a> {
    source: &'a str,
    destination: &'a str,
    title: &'a str,
    description: Option<&'a str>,
    my_id: &'a str,
}

async fn reread_mr(
    target: &Target<'_>,
    iid: Option<u64>,
    request: &MrRequest<'_>,
) -> Result<Vec<Check>> {
    let mr = match iid {
        Some(iid) => {
            let iid = iid.to_string();
            target.read(&["merge_requests", iid.as_str()], &[]).await?
        }
        None => {
            let open = open_mrs(target, request.source, request.destination).await?;
            match items(&open, "").first() {
                Some(mr) => mr.clone(),
                None => return Ok(vec![Check::new("merge request", "open", "absent")]),
            }
        }
    };
    let assignees: Vec<String> = items(&mr, "/assignees")
        .iter()
        .map(|assignee| scalar(assignee, "/id"))
        .collect();
    let assigned = assignees.iter().any(|id| id == request.my_id);
    let mut checks = vec![
        Check::new("state", "opened", text(&mr, "/state")),
        Check::new("source_branch", request.source, text(&mr, "/source_branch")),
        Check::new(
            "target_branch",
            request.destination,
            text(&mr, "/target_branch"),
        ),
        Check::text("title", request.title, text(&mr, "/title")),
        Check::flag(
            "assignee",
            assigned,
            &format!("user {}", request.my_id),
            &assignees.join(", "),
        ),
        Check::new("squash", "true", scalar(&mr, "/squash")),
    ];
    if let Some(description) = request.description {
        checks.push(Check::text(
            "description",
            description,
            text(&mr, "/description"),
        ));
    }
    Ok(checks)
}

async fn comment(target: &Target<'_>, params: &Params) -> Result<String> {
    let op = "comment";
    let iid = *required(&params.iid, TOOL, op, "iid")?;
    let body = body_of(params, op)?;
    let me = target.me().await?;
    let iid_text = iid.to_string();
    let (reply, transport) = target
        .send(
            WriteMethod::Post,
            &["merge_requests", iid_text.as_str(), "notes"],
            &[],
            &json!({"body": body}),
        )
        .await?;
    let note_id = reply.as_ref().map(|reply| scalar(reply, "/id"));
    let what = format!("comment on {}", target.mr(iid));
    let my_name = text(&me, "/username").to_owned();
    let (iid_text, note_id, my_name) = (iid_text.as_str(), note_id.as_deref(), my_name.as_str());
    verify::settle(&what, transport, move || {
        reread_note(target, iid_text, note_id, body, Some(my_name))
    })
    .await
}

async fn reread_note(
    target: &Target<'_>,
    iid: &str,
    note_id: Option<&str>,
    body: &str,
    author: Option<&str>,
) -> Result<Vec<Check>> {
    let Some(note_id) = note_id.filter(|id| !id.is_empty()) else {
        bail!("the new note's id is unknown");
    };
    let note = target
        .read(&["merge_requests", iid, "notes", note_id], &[])
        .await?;
    let mut checks = vec![Check::text("body", body, text(&note, "/body"))];
    if let Some(author) = author {
        checks.push(Check::new(
            "author",
            author,
            text(&note, "/author/username"),
        ));
    }
    Ok(checks)
}

async fn reply(target: &Target<'_>, params: &Params) -> Result<String> {
    let op = "reply";
    let iid = *required(&params.iid, TOOL, op, "iid")?;
    let discussion = discussion_id(params, op)?;
    let body = body_of(params, op)?;
    let iid_text = iid.to_string();
    let path = [
        "merge_requests",
        iid_text.as_str(),
        "discussions",
        discussion.as_str(),
    ];
    target.read(&path, &[]).await?;

    let notes_path = [
        "merge_requests",
        iid_text.as_str(),
        "discussions",
        discussion.as_str(),
        "notes",
    ];
    let (reply, transport) = target
        .send(WriteMethod::Post, &notes_path, &[], &json!({"body": body}))
        .await?;
    let note_id = reply.as_ref().map(|reply| scalar(reply, "/id"));
    let what = format!("reply in discussion {discussion} on {}", target.mr(iid));
    let (path, note_id) = (&path, note_id.as_deref());
    verify::settle(&what, transport, move || async move {
        let Some(note_id) = note_id.filter(|id| !id.is_empty()) else {
            bail!("the new note's id is unknown");
        };
        let thread = target.read(path, &[]).await?;
        let note = items(&thread, "/notes")
            .iter()
            .find(|note| scalar(note, "/id") == note_id);
        Ok(vec![match note {
            Some(note) => Check::text("body", body, text(note, "/body")),
            None => Check::new("note", note_id, "absent from the discussion"),
        }])
    })
    .await
}

async fn edit_note(target: &Target<'_>, params: &Params) -> Result<String> {
    let op = "edit_note";
    let iid = *required(&params.iid, TOOL, op, "iid")?;
    let note_id = required(&params.note_id, TOOL, op, "note_id")?.to_string();
    let body = body_of(params, op)?;
    let iid_text = iid.to_string();
    let path = [
        "merge_requests",
        iid_text.as_str(),
        "notes",
        note_id.as_str(),
    ];

    let me = target.me().await?;
    let note = target.read(&path, &[]).await?;
    let (mine, author) = (scalar(&me, "/id"), scalar(&note, "/author/id"));
    if mine.is_empty() || mine != author {
        return Err(verify::not_applied(format!(
            "note {note_id} was written by @{}, not by you",
            text(&note, "/author/username")
        )));
    }

    let (_, transport) = target
        .send(WriteMethod::Put, &path, &[], &json!({"body": body}))
        .await?;
    let what = format!("edit note {note_id} on {}", target.mr(iid));
    let (iid_text, note_id) = (iid_text.as_str(), note_id.as_str());
    verify::settle(&what, transport, move || {
        reread_note(target, iid_text, Some(note_id), body, None)
    })
    .await
}

/// How many resolvable notes a thread has, and how many are in `requested`.
fn resolution(thread: &Value, requested: bool) -> (usize, usize) {
    let resolvable: Vec<&Value> = items(thread, "/notes")
        .iter()
        .filter(|note| note.get("resolvable").and_then(Value::as_bool) == Some(true))
        .collect();
    let matching = resolvable
        .iter()
        .filter(|note| note.get("resolved").and_then(Value::as_bool) == Some(requested))
        .count();
    (resolvable.len(), matching)
}

async fn resolve(target: &Target<'_>, params: &Params) -> Result<String> {
    let op = "resolve";
    let iid = *required(&params.iid, TOOL, op, "iid")?;
    let discussion = discussion_id(params, op)?;
    let requested = params.resolved.unwrap_or(true);
    let iid_text = iid.to_string();
    let path = [
        "merge_requests",
        iid_text.as_str(),
        "discussions",
        discussion.as_str(),
    ];
    let verb = if requested { "resolve" } else { "unresolve" };
    let what = format!("{verb} discussion {discussion} on {}", target.mr(iid));

    let thread = target.read(&path, &[]).await?;
    let (resolvable, matching) = resolution(&thread, requested);
    if resolvable == 0 {
        return Err(verify::not_applied("the discussion is not resolvable"));
    }
    if matching == resolvable {
        return Ok(format!(
            "{what}: already {verb}d on the remote, nothing was sent."
        ));
    }

    let (_, transport) = target
        .send(
            WriteMethod::Put,
            &path,
            &[("resolved", requested.to_string())],
            &json!({"resolved": requested}),
        )
        .await?;
    let path = &path;
    verify::settle(&what, transport, move || async move {
        let thread = target.read(path, &[]).await?;
        let (resolvable, matching) = resolution(&thread, requested);
        Ok(vec![Check::flag(
            "resolved",
            resolvable > 0 && matching == resolvable,
            &format!("every resolvable note {verb}d"),
            &format!("{matching} of {resolvable} resolvable notes {verb}d"),
        )])
    })
    .await
}

fn short(sha: &str) -> &str {
    super::output::short_sha(sha)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_op_deserialises() {
        for arguments in [
            json!({"op": "tag", "project": "g/p", "tag": "v1", "ref": "main", "body": "m"}),
            json!({"op": "mr_create", "project": 3, "source_branch": "a", "target_branch": "b", "title": "t", "body": "d"}),
            json!({"op": "comment", "project": "g/p", "iid": "!4", "body": "b"}),
            json!({"op": "reply", "project": "g/p", "iid": 4, "discussion_id": "3f2a", "body": "b"}),
            json!({"op": "edit_note", "project": "g/p", "iid": 4, "note_id": "9", "body": "b"}),
            json!({"op": "resolve", "project": "g/p", "iid": 4, "discussion_id": "3f2a", "resolved": false}),
        ] {
            let parsed: Result<Params> = args::parse(TOOL, arguments.as_object().cloned());
            assert!(parsed.is_ok(), "{arguments}: {parsed:?}");
        }
    }

    #[test]
    fn every_schema_property_is_a_field() {
        let properties = schema()["properties"].as_object().unwrap().clone();
        for name in properties.keys() {
            let mut arguments = serde_json::Map::new();
            arguments.insert("op".to_owned(), json!("tag"));
            if name != "op" {
                let value = match properties[name]["type"].as_str() {
                    Some("integer") => json!(1),
                    Some("boolean") => json!(true),
                    _ => json!("x"),
                };
                arguments.insert(name.clone(), value);
            }
            let parsed: Result<Params> = args::parse(TOOL, Some(arguments));
            assert!(parsed.is_ok(), "{name}: {parsed:?}");
        }
    }
}
