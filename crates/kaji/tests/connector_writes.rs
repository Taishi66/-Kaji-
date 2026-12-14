//! The connector write tools against a local mock server: each op writes
//! once and reports success only when a re-read shows the change; a server
//! that accepts a write without applying it is reported as NOT APPLIED. No
//! real instance, no real credential.

#![cfg(feature = "connectors")]

kaji_test_support::isolated_home!();

use kaji::agents::platform_extensions::connectors::{
    ConnectorsClient, ConnectorsSettings, SecretSource,
};
use serde_json::{json, Value};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{body_partial_json, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const TOKEN: &str = "fake-connector-token-1234";
const PROJECT: &str = "/api/v4/projects/g%2Fp";
const DO_NOT_REPORT: &str = "Do not report this change as done.";

struct FixedSecret;

impl SecretSource for FixedSecret {
    fn secret(&self, _key: &str) -> Option<String> {
        Some(TOKEN.to_owned())
    }
}

fn client(kind: &str, server: &MockServer) -> ConnectorsClient {
    let settings: ConnectorsSettings =
        serde_yaml::from_str(&format!("{kind}: {{url: '{}'}}", server.uri())).unwrap();
    ConnectorsClient::new(settings, None, Arc::new(FixedSecret)).unwrap()
}

async fn call(client: &ConnectorsClient, tool: &str, arguments: Value) -> (bool, String) {
    let result = client
        .call(
            tool,
            arguments.as_object().cloned(),
            CancellationToken::new(),
        )
        .await;
    let text = result
        .content
        .iter()
        .filter_map(|content| content.as_text().map(|text| text.text.clone()))
        .collect::<Vec<_>>()
        .join("\n");
    (result.is_error == Some(true), text)
}

async fn writes(server: &MockServer) -> usize {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|request| request.method.as_str() != "GET")
        .count()
}

async fn reply_json(server: &MockServer, verb: &str, at: &str, body: Value) {
    Mock::given(method(verb))
        .and(path(at))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(server)
        .await;
}

/// The first GET on `at` answers `before`; every later one answers `after`.
async fn before_and_after(server: &MockServer, at: &str, before: Value, after: Value) {
    Mock::given(method("GET"))
        .and(path(at))
        .respond_with(ResponseTemplate::new(200).set_body_json(before))
        .up_to_n_times(1)
        .mount(server)
        .await;
    reply_json(server, "GET", at, after).await;
}

async fn gitlab_user(server: &MockServer) {
    reply_json(
        server,
        "GET",
        "/api/v4/user",
        json!({"id": 7, "username": "me"}),
    )
    .await;
}

fn thread(resolvable: bool, resolved: bool) -> Value {
    json!({"id": "abc1", "notes": [
        {"id": 1, "body": "question", "resolvable": resolvable, "resolved": resolved},
        {"id": 2, "body": "follow-up", "resolvable": resolvable, "resolved": resolved}
    ]})
}

#[tokio::test]
async fn a_resolution_that_did_not_happen_is_not_applied() {
    let server = MockServer::start().await;
    let discussion = format!("{PROJECT}/merge_requests/4/discussions/abc1");
    reply_json(&server, "GET", &discussion, thread(true, false)).await;
    Mock::given(method("PUT"))
        .and(path(discussion.as_str()))
        .and(query_param("resolved", "true"))
        .respond_with(ResponseTemplate::new(200).set_body_json(thread(true, false)))
        .expect(1)
        .mount(&server)
        .await;

    let (failed, text) = call(
        &client("gitlab", &server),
        "gitlab_write",
        json!({"op": "resolve", "project": "g/p", "iid": 4, "discussion_id": "abc1"}),
    )
    .await;

    assert!(failed, "{text}");
    assert!(
        text.starts_with("NOT APPLIED: resolve discussion abc1 on g/p!4"),
        "{text}"
    );
    assert!(
        text.contains("- resolved: not applied: requested \"every resolvable note resolved\", remote \"0 of 2 resolvable notes resolved\""),
        "{text}"
    );
    assert!(text.ends_with(DO_NOT_REPORT), "{text}");
}

#[tokio::test]
async fn a_thread_that_cannot_be_resolved_gets_no_write() {
    let server = MockServer::start().await;
    let discussion = format!("{PROJECT}/merge_requests/4/discussions/abc1");
    reply_json(&server, "GET", &discussion, thread(false, false)).await;

    let (failed, text) = call(
        &client("gitlab", &server),
        "gitlab_write",
        json!({"op": "resolve", "project": "g/p", "iid": 4, "discussion_id": "abc1"}),
    )
    .await;

    assert!(failed, "{text}");
    assert!(
        text.starts_with("NOT APPLIED: the discussion is not resolvable. Nothing was sent."),
        "{text}"
    );
    assert_eq!(writes(&server).await, 0);
}

#[tokio::test]
async fn a_resolution_is_verified_on_every_resolvable_note() {
    let server = MockServer::start().await;
    let discussion = format!("{PROJECT}/merge_requests/4/discussions/abc1");
    before_and_after(
        &server,
        &discussion,
        thread(true, false),
        thread(true, true),
    )
    .await;
    Mock::given(method("PUT"))
        .and(path(discussion.as_str()))
        .respond_with(ResponseTemplate::new(200).set_body_json(thread(true, true)))
        .expect(1)
        .mount(&server)
        .await;

    let (failed, text) = call(
        &client("gitlab", &server),
        "gitlab_write",
        json!({"op": "resolve", "project": "g/p", "iid": "!4", "discussion_id": "abc1"}),
    )
    .await;

    assert!(!failed, "{text}");
    assert!(
        text.starts_with("resolve discussion abc1 on g/p!4: verified on the remote"),
        "{text}"
    );
}

#[tokio::test]
async fn a_tag_is_created_on_the_resolved_commit() {
    let server = MockServer::start().await;
    let sha = "abc123def4567890";
    reply_json(
        &server,
        "GET",
        &format!("{PROJECT}/repository/commits/main"),
        json!({"id": sha}),
    )
    .await;
    let tag = format!("{PROJECT}/repository/tags/v1.2");
    Mock::given(method("GET"))
        .and(path(tag.as_str()))
        .respond_with(
            ResponseTemplate::new(404).set_body_json(json!({"message": "404 Tag Not Found"})),
        )
        .up_to_n_times(1)
        .mount(&server)
        .await;
    reply_json(
        &server,
        "GET",
        &tag,
        json!({"name": "v1.2", "commit": {"id": sha}, "message": "release\r\n"}),
    )
    .await;
    Mock::given(method("POST"))
        .and(path(format!("{PROJECT}/repository/tags")))
        .and(body_partial_json(
            json!({"tag_name": "v1.2", "ref": sha, "message": "release"}),
        ))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({"name": "v1.2"})))
        .expect(1)
        .mount(&server)
        .await;

    let (failed, text) = call(
        &client("gitlab", &server),
        "gitlab_write",
        json!({"op": "tag", "project": "g/p", "tag": "v1.2", "ref": "main", "body": "release"}),
    )
    .await;

    assert!(!failed, "{text}");
    assert!(text.contains("verified on the remote"), "{text}");
    assert!(text.contains("- message: applied"), "{text}");
}

#[tokio::test]
async fn a_merge_request_is_opened_assigned_and_squashed() {
    let server = MockServer::start().await;
    gitlab_user(&server).await;
    let list = format!("{PROJECT}/merge_requests");
    Mock::given(method("GET"))
        .and(path(list.as_str()))
        .and(query_param("state", "opened"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(list.as_str()))
        .and(body_partial_json(json!({"assignee_id": 7, "squash": true})))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({"iid": 12})))
        .expect(1)
        .mount(&server)
        .await;
    reply_json(
        &server,
        "GET",
        &format!("{PROJECT}/merge_requests/12"),
        json!({
            "state": "opened", "source_branch": "feat/x", "target_branch": "develop",
            "title": "Add login", "description": "Closes #1",
            "assignees": [{"id": 7}], "squash": true
        }),
    )
    .await;

    let (failed, text) = call(
        &client("gitlab", &server),
        "gitlab_write",
        json!({"op": "mr_create", "project": "g/p", "source_branch": "feat/x",
               "target_branch": "develop", "title": "Add login", "body": "Closes #1"}),
    )
    .await;

    assert!(!failed, "{text}");
    assert!(
        text.starts_with("create MR g/p!12: verified on the remote"),
        "{text}"
    );
}

#[tokio::test]
async fn a_comment_is_read_back_with_its_author() {
    let server = MockServer::start().await;
    gitlab_user(&server).await;
    Mock::given(method("POST"))
        .and(path(format!("{PROJECT}/merge_requests/4/notes")))
        .and(body_partial_json(json!({"body": "Looks good"})))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({"id": 55})))
        .expect(1)
        .mount(&server)
        .await;
    reply_json(
        &server,
        "GET",
        &format!("{PROJECT}/merge_requests/4/notes/55"),
        json!({"id": 55, "body": "Looks good  \r\n", "author": {"username": "me"}}),
    )
    .await;

    let (failed, text) = call(
        &client("gitlab", &server),
        "gitlab_write",
        json!({"op": "comment", "project": "g/p", "iid": 4, "body": "Looks good"}),
    )
    .await;

    assert!(!failed, "{text}");
    assert!(text.contains("- author: applied"), "{text}");
}

#[tokio::test]
async fn a_reply_is_found_in_its_discussion() {
    let server = MockServer::start().await;
    let discussion = format!("{PROJECT}/merge_requests/4/discussions/d1");
    before_and_after(
        &server,
        &discussion,
        json!({"notes": [{"id": 1, "body": "why?"}]}),
        json!({"notes": [{"id": 1, "body": "why?"}, {"id": 56, "body": "because"}]}),
    )
    .await;
    Mock::given(method("POST"))
        .and(path(format!("{discussion}/notes")))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({"id": 56})))
        .expect(1)
        .mount(&server)
        .await;

    let (failed, text) = call(
        &client("gitlab", &server),
        "gitlab_write",
        json!({"op": "reply", "project": "g/p", "iid": 4, "discussion_id": "d1", "body": "because"}),
    )
    .await;

    assert!(!failed, "{text}");
    assert!(text.contains("- body: applied"), "{text}");
}

#[tokio::test]
async fn only_your_own_note_is_edited() {
    let server = MockServer::start().await;
    gitlab_user(&server).await;
    let note = format!("{PROJECT}/merge_requests/4/notes/9");
    before_and_after(
        &server,
        &note,
        json!({"id": 9, "body": "old", "author": {"id": 7, "username": "me"}}),
        json!({"id": 9, "body": "new", "author": {"id": 7, "username": "me"}}),
    )
    .await;
    Mock::given(method("PUT"))
        .and(path(note.as_str()))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": 9})))
        .expect(1)
        .mount(&server)
        .await;
    let client = client("gitlab", &server);

    let (failed, text) = call(
        &client,
        "gitlab_write",
        json!({"op": "edit_note", "project": "g/p", "iid": 4, "note_id": 9, "body": "new"}),
    )
    .await;
    assert!(!failed, "{text}");

    let other = MockServer::start().await;
    gitlab_user(&other).await;
    reply_json(
        &other,
        "GET",
        &note,
        json!({"id": 9, "body": "old", "author": {"id": 8, "username": "someone"}}),
    )
    .await;
    let (failed, text) = call(
        &client_for_server(&other),
        "gitlab_write",
        json!({"op": "edit_note", "project": "g/p", "iid": 4, "note_id": 9, "body": "new"}),
    )
    .await;
    assert!(failed, "{text}");
    assert!(text.contains("written by @someone, not by you"), "{text}");
    assert_eq!(writes(&other).await, 0);
}

fn client_for_server(server: &MockServer) -> ConnectorsClient {
    client("gitlab", server)
}

#[tokio::test]
async fn a_refused_write_quotes_the_server_and_a_lost_one_is_unknown() {
    let server = MockServer::start().await;
    gitlab_user(&server).await;
    Mock::given(method("POST"))
        .and(path(format!("{PROJECT}/merge_requests/4/notes")))
        .respond_with(ResponseTemplate::new(403).set_body_json(json!({"message": "403 Forbidden"})))
        .expect(1)
        .mount(&server)
        .await;
    let (failed, text) = call(
        &client("gitlab", &server),
        "gitlab_write",
        json!({"op": "comment", "project": "g/p", "iid": 4, "body": "hi"}),
    )
    .await;
    assert!(failed, "{text}");
    assert!(
        text.starts_with("NOT APPLIED: GitLab answered 403 for POST"),
        "{text}"
    );
    assert!(text.contains("403 Forbidden"), "{text}");
    assert!(!text.contains(TOKEN));

    let lost = MockServer::start().await;
    gitlab_user(&lost).await;
    Mock::given(method("POST"))
        .and(path(format!("{PROJECT}/merge_requests/4/notes")))
        .respond_with(ResponseTemplate::new(502))
        .expect(1)
        .mount(&lost)
        .await;
    let (failed, text) = call(
        &client("gitlab", &lost),
        "gitlab_write",
        json!({"op": "comment", "project": "g/p", "iid": 4, "body": "hi"}),
    )
    .await;
    assert!(failed, "{text}");
    assert!(
        text.starts_with("OUTCOME UNKNOWN: comment on g/p!4"),
        "{text}"
    );
    assert!(text.contains("answered 502"), "{text}");
}

async fn redmine_lists(server: &MockServer) {
    reply_json(
        server,
        "GET",
        "/issue_statuses.json",
        json!({"issue_statuses": [
            {"id": 2, "name": "In progress"},
            {"id": 7, "name": "Code review"}
        ]}),
    )
    .await;
    reply_json(
        server,
        "GET",
        "/users/current.json",
        json!({"user": {"id": 5}}),
    )
    .await;
}

#[tokio::test]
async fn a_204_that_ignores_the_status_is_not_applied() {
    let server = MockServer::start().await;
    redmine_lists(&server).await;
    reply_json(
        &server,
        "GET",
        "/issues/14136.json",
        json!({"issue": {"id": 14136, "status": {"id": 2, "name": "In progress"}, "journals": []}}),
    )
    .await;
    Mock::given(method("PUT"))
        .and(path("/issues/14136.json"))
        .and(body_partial_json(json!({"issue": {"status_id": 7}})))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;

    let (failed, text) = call(
        &client("redmine", &server),
        "redmine_write",
        json!({"op": "update", "id": 14136, "status": "code review"}),
    )
    .await;

    assert!(failed, "{text}");
    assert!(
        text.starts_with("NOT APPLIED: update issue #14136"),
        "{text}"
    );
    assert!(
        text.contains(
            "- status: not applied: requested \"Code review (7)\", remote \"In progress (2)\""
        ),
        "{text}"
    );
    assert!(text.ends_with(DO_NOT_REPORT), "{text}");
}

#[tokio::test]
async fn a_transition_the_workflow_forbids_gets_no_write() {
    let server = MockServer::start().await;
    redmine_lists(&server).await;
    reply_json(
        &server,
        "GET",
        "/issues/14136.json",
        json!({"issue": {
            "id": 14136,
            "status": {"id": 2, "name": "In progress"},
            "allowed_statuses": [{"id": 3, "name": "Resolved"}],
            "journals": []
        }}),
    )
    .await;

    let (failed, text) = call(
        &client("redmine", &server),
        "redmine_write",
        json!({"op": "update", "id": 14136, "status": "Code review"}),
    )
    .await;

    assert!(failed, "{text}");
    assert!(
        text.starts_with(
            "NOT APPLIED: transition In progress → Code review not allowed; allowed: Resolved (3)"
        ),
        "{text}"
    );
    assert_eq!(writes(&server).await, 0);
}

#[tokio::test]
async fn an_update_is_verified_field_by_field() {
    let server = MockServer::start().await;
    redmine_lists(&server).await;
    before_and_after(
        &server,
        "/issues/14136.json",
        json!({"issue": {
            "id": 14136,
            "status": {"id": 2, "name": "In progress"},
            "allowed_statuses": [{"id": 7, "name": "Code review"}],
            "done_ratio": 50,
            "journals": [{"id": 10, "user": {"id": 5}, "notes": ""}]
        }}),
        json!({"issue": {
            "id": 14136,
            "status": {"id": 7, "name": "Code review"},
            "done_ratio": 90,
            "journals": [
                {"id": 10, "user": {"id": 5}, "notes": ""},
                {"id": 11, "user": {"id": 5}, "notes": "MR !412\r\n"}
            ],
            "custom_fields": [{"id": 33, "value": "front"}]
        }}),
    )
    .await;
    Mock::given(method("PUT"))
        .and(path("/issues/14136.json"))
        .and(body_partial_json(json!({"issue": {
            "status_id": 7, "done_ratio": 90, "notes": "MR !412",
            "custom_fields": [{"id": 33, "value": "front"}]
        }})))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;

    let (failed, text) = call(
        &client("redmine", &server),
        "redmine_write",
        json!({"op": "update", "id": "#14136", "status": 7, "done_ratio": 90,
               "notes": "MR !412", "custom_fields": {"33": "front"}}),
    )
    .await;

    assert!(!failed, "{text}");
    assert!(
        text.starts_with("update issue #14136: verified on the remote"),
        "{text}"
    );
    assert!(text.contains("- custom field 33: applied"), "{text}");
}

#[tokio::test]
async fn logged_time_is_read_back() {
    let server = MockServer::start().await;
    redmine_lists(&server).await;
    reply_json(
        &server,
        "GET",
        "/enumerations/time_entry_activities.json",
        json!({"time_entry_activities": [{"id": 9, "name": "Dev"}]}),
    )
    .await;
    Mock::given(method("POST"))
        .and(path("/time_entries.json"))
        .and(body_partial_json(
            json!({"time_entry": {"issue_id": 14136, "activity_id": 9}}),
        ))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({"time_entry": {"id": 300}})))
        .expect(1)
        .mount(&server)
        .await;
    reply_json(
        &server,
        "GET",
        "/time_entries.json",
        json!({"time_entries": [], "total_count": 0}),
    )
    .await;
    reply_json(
        &server,
        "GET",
        "/time_entries/300.json",
        json!({"time_entry": {
            "id": 300, "issue": {"id": 14136}, "hours": 1.5, "activity": {"id": 9},
            "spent_on": "2026-12-14", "comments": "MR !412"
        }}),
    )
    .await;

    let (failed, text) = call(
        &client("redmine", &server),
        "redmine_write",
        json!({"op": "log_time", "id": 14136, "hours": "1,5", "activity": "dev",
               "spent_on": "2026-12-14", "comments": "MR !412"}),
    )
    .await;

    assert!(!failed, "{text}");
    assert!(
        text.starts_with("log 1.5 h (Dev) on #14136, time entry 300: verified on the remote"),
        "{text}"
    );
}

#[tokio::test]
async fn a_lost_time_entry_without_a_match_is_unknown() {
    let server = MockServer::start().await;
    redmine_lists(&server).await;
    reply_json(
        &server,
        "GET",
        "/enumerations/time_entry_activities.json",
        json!({"time_entry_activities": [{"id": 9, "name": "Dev"}]}),
    )
    .await;
    Mock::given(method("POST"))
        .and(path("/time_entries.json"))
        .respond_with(ResponseTemplate::new(503))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/time_entries.json"))
        .and(query_param("user_id", "5"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"time_entries": []})))
        .mount(&server)
        .await;

    let (failed, text) = call(
        &client("redmine", &server),
        "redmine_write",
        json!({"op": "log_time", "id": 14136, "hours": 2, "activity": 9, "spent_on": "2026-12-14"}),
    )
    .await;

    assert!(failed, "{text}");
    assert!(
        text.starts_with("OUTCOME UNKNOWN: log 2 h (Dev) on #14136"),
        "{text}"
    );
    assert!(text.contains("- time entry: not applied"), "{text}");
}

/// GitLab runs a line starting with `/` as a quick action (merge, approve,
/// close…), an action the confirmation would not have shown: refused locally.
#[tokio::test]
async fn a_quick_action_line_is_refused_before_any_request() {
    let server = MockServer::start().await;
    gitlab_user(&server).await;
    let client = client("gitlab", &server);
    for arguments in [
        json!({"op": "comment", "project": "g/p", "iid": 4, "body": "LGTM\n/merge"}),
        json!({"op": "reply", "project": "g/p", "iid": 4, "discussion_id": "d1", "body": "  /approve"}),
        json!({"op": "edit_note", "project": "g/p", "iid": 4, "note_id": 9, "body": "ok\r\n/close"}),
        json!({"op": "mr_create", "project": "g/p", "source_branch": "a", "target_branch": "b",
               "title": "t", "body": "Closes #1\n/assign @someone"}),
    ] {
        let (failed, text) = call(&client, "gitlab_write", arguments.clone()).await;
        assert!(failed, "{arguments}: {text}");
        assert!(text.starts_with("NOT APPLIED:"), "{text}");
        assert!(text.contains("quick action"), "{text}");
    }
    assert!(
        server
            .received_requests()
            .await
            .unwrap_or_default()
            .is_empty(),
        "nothing may reach GitLab"
    );
}

/// The morning's identical entry must not pass for the one this call lost.
#[tokio::test]
async fn an_identical_earlier_entry_does_not_verify_a_lost_one() {
    let server = MockServer::start().await;
    redmine_lists(&server).await;
    reply_json(
        &server,
        "GET",
        "/enumerations/time_entry_activities.json",
        json!({"time_entry_activities": [{"id": 9, "name": "Dev"}]}),
    )
    .await;
    Mock::given(method("POST"))
        .and(path("/time_entries.json"))
        .respond_with(ResponseTemplate::new(503))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/time_entries.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "time_entries": [{
                "id": 250, "issue": {"id": 14136}, "hours": 1.0, "activity": {"id": 9},
                "spent_on": "2026-12-14", "comments": ""
            }],
            "total_count": 1
        })))
        .mount(&server)
        .await;

    let (failed, text) = call(
        &client("redmine", &server),
        "redmine_write",
        json!({"op": "log_time", "id": 14136, "hours": 1, "activity": "Dev", "spent_on": "2026-12-14"}),
    )
    .await;

    assert!(failed, "{text}");
    assert!(
        text.starts_with("OUTCOME UNKNOWN: log 1 h (Dev) on #14136"),
        "{text}"
    );
    assert!(text.contains("may or may not have been applied"), "{text}");
    assert_eq!(writes(&server).await, 1, "no automatic retry");
}

#[tokio::test]
async fn an_issue_is_created_with_its_custom_fields() {
    let server = MockServer::start().await;
    reply_json(
        &server,
        "GET",
        "/trackers.json",
        json!({"trackers": [{"id": 2, "name": "Bug"}]}),
    )
    .await;
    Mock::given(method("POST"))
        .and(path("/issues.json"))
        .and(body_partial_json(
            json!({"issue": {"project_id": "3", "tracker_id": 2}}),
        ))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({"issue": {"id": 500}})))
        .expect(1)
        .mount(&server)
        .await;
    reply_json(
        &server,
        "GET",
        "/issues/500.json",
        json!({"issue": {
            "id": 500, "project": {"id": 3}, "tracker": {"id": 2}, "subject": "Login fails",
            "description": "Steps", "custom_fields": [{"id": 33, "value": "front"}]
        }}),
    )
    .await;

    let (failed, text) = call(
        &client("redmine", &server),
        "redmine_write",
        json!({"op": "create", "project": 3, "subject": "Login fails", "tracker": "bug",
               "description": "Steps", "custom_fields": {"33": "front"}}),
    )
    .await;

    assert!(!failed, "{text}");
    assert!(
        text.starts_with("create issue #500 in 3: verified on the remote"),
        "{text}"
    );
}

#[tokio::test]
async fn a_422_on_create_is_quoted_and_nothing_is_reported_done() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/issues.json"))
        .respond_with(
            ResponseTemplate::new(422)
                .set_body_json(json!({"errors": ["Environnement cannot be blank"]})),
        )
        .expect(1)
        .mount(&server)
        .await;

    let (failed, text) = call(
        &client("redmine", &server),
        "redmine_write",
        json!({"op": "create", "project": "eos", "subject": "Login fails"}),
    )
    .await;

    assert!(failed, "{text}");
    assert!(
        text.starts_with("NOT APPLIED: Redmine answered 422 for POST /issues.json"),
        "{text}"
    );
    assert!(text.contains("Environnement cannot be blank"), "{text}");
    assert!(text.ends_with(DO_NOT_REPORT), "{text}");
}
