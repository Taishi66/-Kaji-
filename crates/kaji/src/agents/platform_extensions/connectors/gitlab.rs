//! `gitlab`: read tags, pipelines, merge requests, comparisons and review
//! threads through the REST API v4.

use super::args::{self, lenient_string, lenient_u64, required};
use super::http::{self, Auth, ConnectorHttp, Reply};
use super::output::{
    self, day, items, more_pages, one_line, render_list, scalar, short_sha, text, PAGE_SIZE,
};
use anyhow::Result;
use rmcp::model::JsonObject;
use serde::Deserialize;
use serde_json::{json, Value};

pub const TOOL: &str = "gitlab";
pub const AUTH_HEADER: &str = "private-token";

const ORIGIN: &str = "a GitLab instance";
const MR_STATES: &[&str] = &["opened", "closed", "merged", "locked", "all"];
const PIPELINE_STATES: &[&str] = &[
    "created",
    "waiting_for_resource",
    "preparing",
    "pending",
    "running",
    "success",
    "failed",
    "canceled",
    "skipped",
    "manual",
    "scheduled",
];

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Op {
    Tags,
    Pipelines,
    Pipeline,
    Mrs,
    Mr,
    Compare,
    Discussions,
}

impl Op {
    fn name(self) -> &'static str {
        match self {
            Op::Tags => "tags",
            Op::Pipelines => "pipelines",
            Op::Pipeline => "pipeline",
            Op::Mrs => "mrs",
            Op::Mr => "mr",
            Op::Compare => "compare",
            Op::Discussions => "discussions",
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
    pub id: Option<u64>,
    #[serde(default, rename = "ref")]
    pub git_ref: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub search: Option<String>,
    #[serde(default)]
    pub source_branch: Option<String>,
    #[serde(default)]
    pub mine: Option<bool>,
    #[serde(default)]
    pub from: Option<String>,
    #[serde(default)]
    pub to: Option<String>,
    #[serde(default, deserialize_with = "lenient_u64")]
    pub page: Option<u64>,
}

pub fn description() -> String {
    format!(
        "Read GitLab (read-only). op and its arguments (* = required): \
         tags(project*, search, page) · pipelines(project*, ref, state, page) · \
         pipeline(project*, id*) with its jobs · mrs(project, state, search, source_branch, mine, \
         page) · mr(project*, id* = iid) with commits · compare(project*, from*, to*) commits and \
         changed paths · discussions(project*, id* = MR iid, page). Lists show {PAGE_SIZE} items \
         per page."
    )
}

pub fn schema() -> JsonObject {
    let schema = json!({
        "type": "object",
        "properties": {
            "op": {"type": "string", "enum": ["tags", "pipelines", "pipeline", "mrs", "mr", "compare", "discussions"]},
            "project": {"type": "string", "description": "Numeric id or group/name path"},
            "id": {"type": "integer", "description": "Pipeline id, or MR iid"},
            "ref": {"type": "string", "description": "Branch or tag"},
            "state": {"type": "string", "description": "mrs: opened|closed|merged|all; pipelines: running|success|failed|…"},
            "search": {"type": "string", "description": "tags: name filter, ^ anchors the start; mrs: title or description"},
            "source_branch": {"type": "string"},
            "mine": {"type": "boolean", "description": "mrs: only MRs you authored"},
            "from": {"type": "string", "description": "compare: base ref"},
            "to": {"type": "string", "description": "compare: head ref"},
            "page": {"type": "integer", "description": "From 1"}
        },
        "required": ["op"]
    });
    match schema {
        Value::Object(object) => object,
        _ => unreachable!("the gitlab schema is a JSON object"),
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
        Op::Tags => {
            let project = project(&params, op)?;
            tags(http, auth, &project, params.search.as_deref(), page).await?
        }
        Op::Pipelines => {
            let project = project(&params, op)?;
            pipelines(http, auth, &project, &params, page).await?
        }
        Op::Pipeline => {
            let project = project(&params, op)?;
            let id = *required(&params.id, TOOL, op, "id")?;
            pipeline(http, auth, &project, id).await?
        }
        Op::Mrs => mrs(http, auth, &params, page).await?,
        Op::Mr => {
            let project = project(&params, op)?;
            let iid = *required(&params.id, TOOL, op, "id")?;
            merge_request(http, auth, &project, iid).await?
        }
        Op::Compare => {
            let project = project(&params, op)?;
            let from = http::git_ref("from", required(&params.from, TOOL, op, "from")?)?;
            let to = http::git_ref("to", required(&params.to, TOOL, op, "to")?)?;
            compare(http, auth, &project, &from, &to).await?
        }
        Op::Discussions => {
            let project = project(&params, op)?;
            let iid = *required(&params.id, TOOL, op, "id")?;
            discussions(http, auth, &project, iid, page).await?
        }
    };
    let source = format!("GitLab {} — {op}", http.host());
    Ok(super::untrusted_frame(ORIGIN, &source, &body))
}

fn project(params: &Params, op: &str) -> Result<String> {
    http::project_path(required(&params.project, TOOL, op, "project")?)
}

pub(super) fn api(
    http: &ConnectorHttp,
    project: Option<&str>,
    rest: &[&str],
    query: &[(&str, String)],
) -> Result<url::Url> {
    let mut segments = vec!["api", "v4"];
    if let Some(project) = project {
        segments.push("projects");
        segments.push(project);
    }
    segments.extend_from_slice(rest);
    http.url(&segments, query)
}

fn paging(page: u32) -> Vec<(&'static str, String)> {
    vec![
        ("per_page", PAGE_SIZE.to_string()),
        ("page", page.to_string()),
    ]
}

fn page_footer(reply: &Reply) -> Option<String> {
    let next = reply
        .header("x-next-page")
        .and_then(|value| value.parse().ok());
    let total = reply.header("x-total").and_then(|value| value.parse().ok());
    more_pages(next, total)
}

async fn tags(
    http: &ConnectorHttp,
    auth: &Auth,
    project: &str,
    search: Option<&str>,
    page: u32,
) -> Result<String> {
    let mut query = vec![
        ("order_by", "updated".to_owned()),
        ("sort", "desc".to_owned()),
    ];
    if let Some(search) = search {
        query.push(("search", http::query_text("search", search)?));
    }
    query.extend(paging(page));
    let url = api(http, Some(project), &["repository", "tags"], &query)?;
    let reply = http.get(url, auth).await?;
    let tags = reply.json(http.label())?;
    let lines: Vec<String> = items(&tags, "")
        .iter()
        .map(|tag| {
            format!(
                "{} {} {} \"{}\"",
                text(tag, "/name"),
                short_sha(text(tag, "/commit/id")),
                day(text(tag, "/commit/created_at")),
                one_line(text(tag, "/commit/title"), 120)
            )
        })
        .collect();
    Ok(render_list(
        &format!("Tags of {project} (newest first, page {page}):"),
        &lines,
        page_footer(&reply),
    ))
}

async fn pipelines(
    http: &ConnectorHttp,
    auth: &Auth,
    project: &str,
    params: &Params,
    page: u32,
) -> Result<String> {
    let mut query = vec![("order_by", "id".to_owned()), ("sort", "desc".to_owned())];
    if let Some(git_ref) = &params.git_ref {
        query.push(("ref", http::git_ref("ref", git_ref)?));
    }
    if let Some(state) = &params.state {
        query.push(("status", args::one_of("state", state, PIPELINE_STATES)?));
    }
    query.extend(paging(page));
    let url = api(http, Some(project), &["pipelines"], &query)?;
    let reply = http.get(url, auth).await?;
    let pipelines = reply.json(http.label())?;
    let lines: Vec<String> = items(&pipelines, "")
        .iter()
        .map(|pipeline| {
            format!(
                "#{} {} {} {} {} {}",
                scalar(pipeline, "/id"),
                text(pipeline, "/status"),
                text(pipeline, "/ref"),
                short_sha(text(pipeline, "/sha")),
                text(pipeline, "/source"),
                text(pipeline, "/created_at"),
            )
        })
        .collect();
    Ok(render_list(
        &format!("Pipelines of {project} (newest first, page {page}):"),
        &lines,
        page_footer(&reply),
    ))
}

async fn pipeline(http: &ConnectorHttp, auth: &Auth, project: &str, id: u64) -> Result<String> {
    let id = id.to_string();
    let url = api(http, Some(project), &["pipelines", id.as_str()], &[])?;
    let detail = http.get(url, auth).await?.json(http.label())?;

    let query = [("per_page", "100".to_owned())];
    let url = api(
        http,
        Some(project),
        &["pipelines", id.as_str(), "jobs"],
        &query,
    )?;
    let reply = http.get(url, auth).await?;
    let jobs = reply.json(http.label())?;

    let mut rendered = format!(
        "Pipeline #{} {} on {} ({})\nstarted {} · finished {} · duration {} s\n{}\nJobs (name stage status allow_failure):",
        scalar(&detail, "/id"),
        text(&detail, "/status"),
        text(&detail, "/ref"),
        short_sha(text(&detail, "/sha")),
        text(&detail, "/started_at"),
        text(&detail, "/finished_at"),
        scalar(&detail, "/duration"),
        text(&detail, "/web_url"),
    );
    for job in items(&jobs, "") {
        rendered.push_str(&format!(
            "\n{} {} {} {}",
            text(job, "/name"),
            text(job, "/stage"),
            text(job, "/status"),
            scalar(job, "/allow_failure"),
        ));
    }
    if reply.header("x-next-page").is_some() {
        rendered.push_str("\n… more than 100 jobs: only the first 100 are listed");
    }
    Ok(output::cap_head(rendered))
}

async fn mrs(http: &ConnectorHttp, auth: &Auth, params: &Params, page: u32) -> Result<String> {
    let mut query = vec![
        ("order_by", "updated_at".to_owned()),
        ("sort", "desc".to_owned()),
    ];
    let state = match &params.state {
        Some(state) => args::one_of("state", state, MR_STATES)?,
        None => "opened".to_owned(),
    };
    query.push(("state", state.clone()));
    if let Some(search) = &params.search {
        query.push(("search", http::query_text("search", search)?));
    }
    if let Some(branch) = &params.source_branch {
        query.push(("source_branch", http::git_ref("source_branch", branch)?));
    }
    let project = match &params.project {
        Some(project) => Some(http::project_path(project)?),
        None => None,
    };
    let scope = match (params.mine, project.is_some()) {
        (Some(true), _) => Some("created_by_me"),
        (None, false) => Some("created_by_me"),
        (Some(false), false) => Some("all"),
        _ => None,
    };
    if let Some(scope) = scope {
        query.push(("scope", scope.to_owned()));
    }
    query.extend(paging(page));
    let url = api(http, project.as_deref(), &["merge_requests"], &query)?;
    let reply = http.get(url, auth).await?;
    let merge_requests = reply.json(http.label())?;
    let lines: Vec<String> = items(&merge_requests, "")
        .iter()
        .map(|mr| {
            let reference = match text(mr, "/references/full") {
                "" => format!("!{}", scalar(mr, "/iid")),
                full => full.to_owned(),
            };
            format!(
                "{reference} {} {}→{} \"{}\" @{} updated {}",
                text(mr, "/state"),
                text(mr, "/source_branch"),
                text(mr, "/target_branch"),
                one_line(text(mr, "/title"), 120),
                text(mr, "/author/username"),
                day(text(mr, "/updated_at")),
            )
        })
        .collect();
    let scope_label = project.as_deref().unwrap_or("all projects");
    Ok(render_list(
        &format!("Merge requests ({state}) in {scope_label}, page {page}:"),
        &lines,
        page_footer(&reply),
    ))
}

async fn merge_request(
    http: &ConnectorHttp,
    auth: &Auth,
    project: &str,
    iid: u64,
) -> Result<String> {
    let iid = iid.to_string();
    let url = api(http, Some(project), &["merge_requests", iid.as_str()], &[])?;
    let mr = http.get(url, auth).await?.json(http.label())?;

    let query = [("per_page", "50".to_owned())];
    let url = api(
        http,
        Some(project),
        &["merge_requests", iid.as_str(), "commits"],
        &query,
    )?;
    let reply = http.get(url, auth).await?;
    let commits = reply.json(http.label())?;

    let mut rendered = format!(
        "!{} {} \"{}\"\n{} → {} · author @{} · assignees {}\nmerge status: {} · draft: {} · squash: {}\nsha {} · merge commit {} · squash commit {}\npipeline: {} {}\ncreated {} · updated {} · merged {}\n{}\n\nDescription:\n{}\n\nCommits (sha title author):",
        scalar(&mr, "/iid"),
        text(&mr, "/state"),
        one_line(text(&mr, "/title"), 200),
        text(&mr, "/source_branch"),
        text(&mr, "/target_branch"),
        text(&mr, "/author/username"),
        items(&mr, "/assignees")
            .iter()
            .map(|user| format!("@{}", text(user, "/username")))
            .collect::<Vec<_>>()
            .join(" "),
        match text(&mr, "/detailed_merge_status") {
            "" => text(&mr, "/merge_status"),
            detailed => detailed,
        },
        scalar(&mr, "/draft"),
        scalar(&mr, "/squash"),
        short_sha(text(&mr, "/sha")),
        short_sha(text(&mr, "/merge_commit_sha")),
        short_sha(text(&mr, "/squash_commit_sha")),
        scalar(&mr, "/head_pipeline/id"),
        text(&mr, "/head_pipeline/status"),
        day(text(&mr, "/created_at")),
        day(text(&mr, "/updated_at")),
        day(text(&mr, "/merged_at")),
        text(&mr, "/web_url"),
        text(&mr, "/description").trim(),
    );
    for commit in items(&commits, "") {
        rendered.push_str(&format!(
            "\n{} {} ({})",
            short_sha(text(commit, "/id")),
            one_line(text(commit, "/title"), 120),
            text(commit, "/author_name"),
        ));
    }
    if reply.header("x-next-page").is_some() {
        rendered.push_str("\n… more than 50 commits: only the first 50 are listed");
    }
    Ok(output::cap_head(rendered))
}

async fn compare(
    http: &ConnectorHttp,
    auth: &Auth,
    project: &str,
    from: &str,
    to: &str,
) -> Result<String> {
    let query = [("from", from.to_owned()), ("to", to.to_owned())];
    let url = api(http, Some(project), &["repository", "compare"], &query)?;
    let comparison = http.get(url, auth).await?.json(http.label())?;

    let commits = items(&comparison, "/commits");
    let mut lines: Vec<String> = vec![format!("Commits ({}):", commits.len())];
    lines.extend(commits.iter().map(|commit| {
        format!(
            "{} {} ({})",
            short_sha(text(commit, "/id")),
            one_line(text(commit, "/title"), 120),
            text(commit, "/author_name"),
        )
    }));
    let diffs = items(&comparison, "/diffs");
    lines.push(format!("Changed paths ({}):", diffs.len()));
    lines.extend(diffs.iter().map(|diff| {
        let new_path = text(diff, "/new_path");
        let flag = if diff.get("new_file").and_then(Value::as_bool) == Some(true) {
            "added "
        } else if diff.get("deleted_file").and_then(Value::as_bool) == Some(true) {
            "deleted "
        } else if diff.get("renamed_file").and_then(Value::as_bool) == Some(true) {
            "renamed "
        } else {
            ""
        };
        match flag {
            "renamed " => format!("{flag}{} → {new_path}", text(diff, "/old_path")),
            _ => format!("{flag}{new_path}"),
        }
    }));
    Ok(render_list(
        &format!("{from}...{to} in {project}"),
        &lines,
        None,
    ))
}

async fn discussions(
    http: &ConnectorHttp,
    auth: &Auth,
    project: &str,
    iid: u64,
    page: u32,
) -> Result<String> {
    let iid = iid.to_string();
    let url = api(
        http,
        Some(project),
        &["merge_requests", iid.as_str(), "discussions"],
        &paging(page),
    )?;
    let reply = http.get(url, auth).await?;
    let threads = reply.json(http.label())?;

    let mut lines = Vec::new();
    for thread in items(&threads, "") {
        let notes = items(thread, "/notes");
        let resolvable: Vec<&Value> = notes
            .iter()
            .filter(|note| note.get("resolvable").and_then(Value::as_bool) == Some(true))
            .collect();
        let state = if resolvable.is_empty() {
            "not resolvable".to_owned()
        } else if resolvable
            .iter()
            .all(|note| note.get("resolved").and_then(Value::as_bool) == Some(true))
        {
            "resolved".to_owned()
        } else {
            "unresolved".to_owned()
        };
        lines.push(format!("discussion {} ({state})", text(thread, "/id")));
        for note in notes {
            let position = match text(note, "/position/new_path") {
                "" => String::new(),
                path => format!(" {path}:{}", scalar(note, "/position/new_line")),
            };
            lines.push(format!(
                "  note {} @{} {}{position}: {}",
                scalar(note, "/id"),
                text(note, "/author/username"),
                day(text(note, "/created_at")),
                one_line(text(note, "/body"), 1_500),
            ));
        }
    }
    Ok(render_list(
        &format!("Discussions of !{iid} in {project}, page {page}:"),
        &lines,
        page_footer(&reply),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_schema_property_is_a_field() {
        let example = json!({
            "op": "mrs", "project": "group/front", "id": 412, "ref": "develop",
            "state": "opened", "search": "^rc-", "source_branch": "feat/x", "mine": true,
            "from": "rc-1", "to": "develop", "page": 2
        });
        let properties = schema()["properties"].as_object().unwrap().len();
        assert_eq!(properties, example.as_object().unwrap().len());
        let params: Params = serde_json::from_value(example).unwrap();
        assert!(matches!(params.op, Op::Mrs));
        assert_eq!(params.git_ref.as_deref(), Some("develop"));
    }

    #[test]
    fn every_op_deserialises() {
        for op in [
            "tags",
            "pipelines",
            "pipeline",
            "mrs",
            "mr",
            "compare",
            "discussions",
        ] {
            let params: Params = serde_json::from_value(json!({"op": op, "project": 371})).unwrap();
            assert_eq!(params.op.name(), op);
        }
    }

    #[test]
    fn an_unknown_argument_is_refused() {
        let error = serde_json::from_value::<Params>(json!({"op": "tags", "token": "x"}));
        assert!(error.is_err());
    }
}
