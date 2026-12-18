use super::redact::{elide_quoted, Redactor};
use super::*;

fn planted_secrets() -> String {
    [
        "Authorization: Bearer abcdefghijklmnop0123",
        "PRIVATE-TOKEN: glpat-AbCdEf012345",
        "token glpat-ZZZZyyyyXXXX leaked",
        "key sk-proj-0123456789abcdefghij in text",
        "OPENAI_API_KEY=sk-live-secret-value-123456",
        "api_key: \"plainsecretvalue\"",
        "password=hunter2hunter2",
        "fetch https://alice:s3cr3tpass@gitlab.corp.example.com/api/v4/projects",
        "GET https://gitlab.corp.example.com/api/v4/projects/12 failed",
        "GET https://unrelated.example.org/x failed",
        "bare host gitlab.corp.example.com unreachable",
        "dial buildbox.tail0a1b2c.ts.net and 10.20.30.40",
        "open /Users/jdoe/project/secret.txt and /home/jdoe/.config/kaji",
        "jdoe ran it on jdoe-laptop",
        "mail jdoe@example.com",
    ]
    .join("\n")
}

fn redactor() -> Redactor {
    Redactor::for_test(
        "/Users/jdoe",
        "jdoe",
        "jdoe-laptop",
        &[("gitlab.corp.example.com", "gitlab")],
    )
}

#[test]
fn planted_secrets_and_identities_never_survive_the_scrub() {
    let out = redactor().apply(&planted_secrets());
    for forbidden in [
        "abcdefghijklmnop0123",
        "glpat-",
        "sk-proj",
        "sk-live",
        "plainsecretvalue",
        "hunter2",
        "alice",
        "s3cr3tpass",
        "gitlab.corp.example.com",
        "unrelated.example.org",
        "buildbox",
        "tail0a1b2c",
        "10.20.30.40",
        "/Users/jdoe",
        "/home/jdoe",
        "jdoe",
        "example.com",
    ] {
        assert!(!out.contains(forbidden), "{forbidden} survived in:\n{out}");
    }
    for kept in ["<gitlab>", "<url>", "~/project", "<user>", "<host>", "<ip>"] {
        assert!(out.contains(kept), "{kept} missing in:\n{out}");
    }
}

#[test]
fn a_user_name_that_is_a_common_word_is_left_alone() {
    let out = Redactor::for_test("/home/kaji", "kaji", "box", &[]).apply("run kaji report");
    assert_eq!(out, "run kaji report");
}

#[test]
fn benign_report_text_is_unchanged() {
    let text = "| Input tokens | 1,234 |\nprovider_error: openai answered 429 (rate_limited) after 2 retries\nkaji 1.2.3 on linux x86_64";
    assert_eq!(redactor().apply(text), text);
}

#[test]
fn a_panic_message_loses_the_value_it_quotes() {
    let out = elide_quoted(
        "byte index 3 is not a char boundary; it is inside 'é' of `my secret prompt text`",
    );
    assert!(!out.contains("my secret prompt"), "{out}");
    assert!(out.contains("char boundary"), "{out}");
}

#[test]
fn a_model_invented_tool_name_is_not_kept() {
    assert_eq!(tool_label("developer__shell"), "developer__shell");
    assert_eq!(tool_label("rm -rf / please"), "<invalid tool name>");
    assert_eq!(tool_label(&"x".repeat(200)), "<invalid tool name>");
}

#[test]
fn a_provider_error_carries_its_status_and_a_stall_is_its_own_category() {
    assert_eq!(
        http_status_of(&ProviderError::RequestFailed(
            "Bad request (status: 400 Bad Request)".to_string()
        )),
        Some(400)
    );
    assert_eq!(
        http_status_of(&ProviderError::RateLimitExceeded {
            details: String::new(),
            retry_delay: None,
        }),
        Some(429)
    );
    assert!(is_stall(&ProviderError::NetworkError(
        "ollama accepted the connection but sent no reply: 3 attempts".to_string()
    )));
    assert!(!is_stall(&ProviderError::ServerError("boom".to_string())));
}

#[test]
fn every_provider_answer_keeps_its_status_and_a_missing_model_is_named() {
    use kaji_providers::http_status::map_http_error_to_provider_error;
    use reqwest::StatusCode;
    let url = "http://127.0.0.1:1/v1/chat/completions";
    let answered = |status: StatusCode, payload: serde_json::Value| {
        let error = map_http_error_to_provider_error(status, Some(payload), url);
        (http_status_of(&error), error_kind_of(&error))
    };
    assert_eq!(
        answered(
            StatusCode::NOT_FOUND,
            serde_json::json!({"error": "model \"qwen9\" not found, try pulling it first"})
        ),
        (Some(404), "model_not_found")
    );
    assert_eq!(
        answered(
            StatusCode::BAD_REQUEST,
            serde_json::json!({"error": {"message": "The model `gpt-x` does not exist"}})
        ),
        (Some(400), "model_not_found")
    );
    assert_eq!(
        answered(
            StatusCode::NOT_FOUND,
            serde_json::json!({"error": "no route"})
        )
        .0,
        Some(404)
    );
    assert_eq!(
        answered(
            StatusCode::BAD_REQUEST,
            serde_json::json!({"error": {"message": "unknown field"}})
        ),
        (Some(400), "invalid_request")
    );
    assert_eq!(
        answered(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({"error": "boom"})
        )
        .0,
        Some(500)
    );
    assert_eq!(
        answered(
            StatusCode::PAYMENT_REQUIRED,
            serde_json::json!({"error": "x"})
        )
        .0,
        Some(402)
    );
    assert_eq!(
        status_in("Request failed: 3 tool calls (100 tokens) dropped"),
        None
    );
}

#[tokio::test]
async fn a_missing_model_is_journaled_with_its_status_and_kind() {
    let session_id = format!("journal-model-{}", uuid::Uuid::now_v7());
    let scope = Scope {
        session_id: Arc::from(session_id.as_str()),
        agent_loop: AgentLoop::Legacy,
        replay: false,
    };
    let error = kaji_providers::http_status::map_http_error_to_provider_error(
        reqwest::StatusCode::NOT_FOUND,
        Some(serde_json::json!({"error": "model \"qwen9\" not found"})),
        "http://127.0.0.1:1/api/chat",
    );
    let stream = scoped(
        scope,
        futures::stream::once(async move {
            provider_error(AgentLoop::Legacy, "ollama", "qwen9", &error, 0);
        }),
    );
    futures::StreamExt::collect::<Vec<_>>(stream).await;
    let entries = entries_of(&session_id);
    assert_eq!(entries.len(), 1, "{entries:?}");
    assert_eq!(entries[0].category, Category::ProviderError);
    assert_eq!(entries[0].context["http_status"], 404);
    assert_eq!(entries[0].context["error_kind"], "model_not_found");
}

fn entries_of(session_id: &str) -> Vec<Entry> {
    read_entries(&journal_path())
        .into_iter()
        .filter(|entry| entry.session_id.as_deref() == Some(session_id))
        .collect()
}

#[tokio::test]
async fn a_failure_inside_a_turn_is_journaled_under_its_session_and_loop() {
    let session_id = format!("journal-scope-{}", uuid::Uuid::now_v7());
    let scope = Scope {
        session_id: Arc::from(session_id.as_str()),
        agent_loop: AgentLoop::StateMachine,
        replay: false,
    };
    let stream = scoped(
        scope,
        futures::stream::once(async {
            tool_failure(
                AgentLoop::StateMachine,
                "developer__shell",
                "tool_error",
                Duration::from_millis(12),
            );
        }),
    );
    futures::StreamExt::collect::<Vec<_>>(stream).await;

    let entries = entries_of(&session_id);
    assert_eq!(entries.len(), 1, "{entries:?}");
    let entry = &entries[0];
    assert_eq!(entry.category, Category::ToolFailure);
    assert_eq!(entry.agent_loop.as_deref(), Some("state_machine"));
    assert_eq!(entry.version, env!("CARGO_PKG_VERSION"));
    assert_eq!(entry.os, std::env::consts::OS);
    assert_eq!(entry.arch, std::env::consts::ARCH);
    assert_eq!(entry.context["tool"], "developer__shell");
    assert_eq!(entry.context["duration_ms"], 12);
}

#[tokio::test]
async fn a_replayed_turn_journals_nothing() {
    let session_id = format!("journal-replay-{}", uuid::Uuid::now_v7());
    let scope = Scope {
        session_id: Arc::from(session_id.as_str()),
        agent_loop: AgentLoop::Legacy,
        replay: true,
    };
    let stream = scoped(
        scope,
        futures::stream::once(async {
            permission_refusal(None, "developer__shell", "user", None);
        }),
    );
    futures::StreamExt::collect::<Vec<_>>(stream).await;
    assert!(entries_of(&session_id).is_empty());
}

#[test]
#[allow(clippy::disallowed_methods)] // journal timestamps, outside the prompt
fn the_journal_rotates_and_both_files_are_read_back() {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("errors.jsonl");
    let mut filler = vec![b'x'; (MAX_JOURNAL_BYTES + 1) as usize];
    filler.push(b'\n');
    std::fs::write(&journal, filler).unwrap();
    let entry = Entry {
        ts: Utc::now(),
        version: "v".to_string(),
        commit: "c".to_string(),
        os: "linux".to_string(),
        arch: "x86_64".to_string(),
        session_id: None,
        agent_loop: None,
        category: Category::ConfigError,
        message: "m".to_string(),
        context: Map::new(),
    };
    append(&journal, &entry).unwrap();
    assert!(std::fs::metadata(&journal).unwrap().len() < 1024);
    assert!(rotated_path(&journal).exists());
    append(&rotated_path(&journal), &entry).unwrap();
    assert_eq!(read_entries(&journal).len(), 2);
}

#[test]
fn a_panic_is_journaled_with_its_location_and_without_the_value_it_quotes() {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("errors.jsonl");
    let _journal = redirect_for_test(journal.clone());
    let me = std::thread::current().id();
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if std::thread::current().id() == me {
            panic(info);
        }
    }));
    let _ = std::panic::catch_unwind(|| {
        std::panic::panic_any(
            "slicing failed inside `SECRET-pelican-90 text` at /home/jdoe/notes.md".to_string(),
        )
    });
    std::panic::set_hook(previous);

    let entries = read_entries(&journal);
    assert_eq!(entries.len(), 1, "{entries:?}");
    let entry = &entries[0];
    assert_eq!(entry.category, Category::Panic);
    assert!(
        entry.message.contains("slicing failed"),
        "{}",
        entry.message
    );
    let line = std::fs::read_to_string(&journal).unwrap();
    assert!(!line.contains("pelican"), "{line}");
    assert!(!line.contains("/home/jdoe"), "{line}");
    assert!(entry.context["location"]
        .as_str()
        .is_some_and(|location| location.contains("tests.rs")));
    assert!(entry.context.contains_key("backtrace"));
}
