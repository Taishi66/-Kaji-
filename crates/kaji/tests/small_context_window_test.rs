kaji_test_support::isolated_home!();

// A session on a model with a 16,384-token window, as a local server runs
// one: six requests with tool calls and compactions must all be answered,
// with a bounded number of model calls, a memory block that never exceeds its
// budget, no compaction summary written to memory, and `/clear` starting over
// from an empty conversation. Run on both agent loops.

use async_trait::async_trait;
use futures::StreamExt;
use kaji::agents::{Agent, AgentConfig, AgentEvent, ExtensionConfig, KajiPlatform, SessionConfig};
use kaji::config::permission::PermissionManager;
use kaji::config::KajiMode;
use kaji::context_mgmt::MAX_COMPACTIONS_PER_TURN;
use kaji::conversation::message::Message;
use kaji::kaji::{memory_budget_tokens, project_facts_dir, SessionMemory};
use kaji::providers::base::{stream_from_single_message, MessageStream, Provider};
use kaji::session::session_manager::SessionType;
use kaji::session::SessionManager;
use kaji::token_counter::count_tokens_sync;
use kaji_core::facts::{CreatedBy, Fact, FactStore, FactType};
use kaji_providers::conversation::token_usage::{ProviderUsage, Usage};
use kaji_providers::errors::ProviderError;
use kaji_providers::model::ModelConfig;
use rmcp::model::{CallToolRequestParams, Tool};
use std::sync::{Arc, Mutex};

const WINDOW: usize = 16_384;
const REQUESTS: usize = 6;
const SUMMARY: &str = "summary of the work so far: the pagination filter is in progress";
const MEMORY_HEADERS: [&str; 2] = ["\n\n## Memorized facts", "\n\n## KAJI memory"];

#[derive(Debug, Clone)]
struct Call {
    system: String,
    messages: Vec<Message>,
}

impl Call {
    fn is_summary(&self) -> bool {
        self.messages.last().is_some_and(|message| {
            message
                .as_concat_text()
                .starts_with("Please summarize the conversation history")
        })
    }

    fn is_title(&self) -> bool {
        self.system.contains("four words or less") || self.system.contains("4 words or less")
    }

    fn memory_block(&self) -> Option<&str> {
        MEMORY_HEADERS
            .iter()
            .filter_map(|header| self.system.find(header))
            .min()
            .and_then(|at| self.system.get(at..))
    }

    fn text(&self) -> String {
        self.messages
            .iter()
            .map(Message::as_concat_text)
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Stands in for a local model served with a 16,384-token window: it reports
/// the tokens each request takes, refuses a request that does not fit, and
/// answers every request with a tool call, then with a long reply.
#[derive(Default)]
struct SmallWindowProvider {
    calls: Mutex<Vec<Call>>,
}

impl SmallWindowProvider {
    fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }
}

fn request_number(messages: &[Message]) -> usize {
    messages
        .iter()
        .rev()
        .find_map(|message| {
            let text = message.as_concat_text();
            let rest = text.split("Request ").nth(1)?;
            rest.split(':').next()?.trim().parse().ok()
        })
        .unwrap_or(0)
}

#[async_trait]
impl Provider for SmallWindowProvider {
    fn get_name(&self) -> &str {
        "small-window"
    }

    async fn get_context_limit(&self, _model_config: &ModelConfig) -> Result<usize, ProviderError> {
        Ok(WINDOW)
    }

    async fn stream(
        &self,
        _model_config: &ModelConfig,
        system: &str,
        messages: &[Message],
        tools: &[Tool],
    ) -> Result<MessageStream, ProviderError> {
        let call = Call {
            system: system.to_string(),
            messages: messages.to_vec(),
        };
        self.calls.lock().unwrap().push(call.clone());

        let input = count_tokens_sync(system)
            + count_tokens_sync(&call.text())
            + tools
                .iter()
                .map(|tool| count_tokens_sync(&serde_json::to_string(tool).unwrap()))
                .sum::<usize>();
        if input > WINDOW {
            return Err(ProviderError::ContextLengthExceeded(format!(
                "the request takes {input} tokens, the window is {WINDOW}"
            )));
        }

        let answered_tool = messages
            .last()
            .is_some_and(|message| message.is_tool_response());
        let reply = if call.is_summary() {
            Message::assistant().with_text(SUMMARY)
        } else if answered_tool {
            let number = request_number(messages);
            Message::assistant().with_text(format!("done {number}:{}", " item".repeat(2_400)))
        } else {
            let tool_call = CallToolRequestParams::new("todo__todo_write").with_arguments(
                serde_json::json!({ "content": "- [ ] update the pagination filter" })
                    .as_object()
                    .unwrap()
                    .clone(),
            );
            Message::assistant()
                .with_tool_request(format!("call-{}", call_count(self)), Ok(tool_call))
        };
        let output = count_tokens_sync(&reply.as_concat_text()).max(1);
        Ok(stream_from_single_message(
            reply,
            ProviderUsage::new(
                "small-window-model".to_string(),
                Usage::new(
                    Some(input as i32),
                    Some(output as i32),
                    Some((input + output) as i32),
                ),
            ),
        ))
    }
}

fn call_count(provider: &SmallWindowProvider) -> usize {
    provider.calls.lock().unwrap().len()
}

fn fact(slug: &str, body: &str) -> Fact {
    Fact {
        fact_type: FactType::Decision,
        slug: slug.to_string(),
        description: format!("pagination decision {slug}"),
        date: "2026-12-19".to_string(),
        session: "earlier-session".to_string(),
        created_by: CreatedBy::User,
        body: body.to_string(),
    }
}

/// Fills the project's facts and journal with entries that all match the
/// requests: without a budget they would take several thousand tokens of
/// every system prompt.
fn seed_memory(working_dir: &std::path::Path) {
    let facts = FactStore::new(project_facts_dir(working_dir));
    for i in 0..5 {
        facts
            .write(&fact(
                &format!("pagination-{i}"),
                &format!(
                    "the pagination filter keeps page size {i} {}",
                    "x".repeat(280)
                ),
            ))
            .unwrap();
    }
    let mut journal = SessionMemory::for_project("earlier-session", working_dir);
    for i in 0..8 {
        journal.remember(
            &format!(
                "pagination handler note {i}: {}",
                "the pagination handler validates the page cursor ".repeat(70)
            ),
            &["pagination", "handler"],
            None,
        );
    }
}

struct Outcome {
    calls: Vec<Call>,
    replies: Vec<String>,
    compactions: usize,
    calls_per_request: Vec<usize>,
    journal: Vec<String>,
}

async fn run_session(state_machine: Option<&str>) -> Outcome {
    let tmp = tempfile::tempdir().unwrap();
    let _guard = env_lock::lock_env([
        ("KAJI_PATH_ROOT", Some(tmp.path().to_str().unwrap())),
        ("KAJI_MEMORY_DIR", None),
        ("KAJI_STATE_MACHINE", state_machine),
        ("KAJI_MEMORY_CURATION", Some("true")),
        ("KAJI_MODEL_SESSION_NAMING", None),
        ("KAJI_AUTO_COMPACT_THRESHOLD", None),
    ]);
    kaji::kaji::disable_background_curation();

    let working_dir = tmp.path().join("workspace");
    std::fs::create_dir_all(&working_dir).unwrap();
    seed_memory(&working_dir);

    let data_dir = tmp.path().join("agent");
    let session_manager = Arc::new(SessionManager::new(data_dir.clone()));
    let agent = Agent::with_config(AgentConfig::new(
        session_manager.clone(),
        Arc::new(PermissionManager::new(data_dir)),
        None,
        KajiMode::Auto,
        false,
        KajiPlatform::KajiCli,
    ));
    let session = session_manager
        .create_session(
            working_dir.clone(),
            "small-window".to_string(),
            SessionType::User,
            KajiMode::Auto,
        )
        .await
        .unwrap();
    let provider = Arc::new(SmallWindowProvider::default());
    agent
        .update_provider(
            provider.clone(),
            ModelConfig::new("small-window-model"),
            &session.id,
        )
        .await
        .unwrap();
    agent
        .add_extension(
            ExtensionConfig::Platform {
                name: "todo".to_string(),
                description: "todo list".to_string(),
                display_name: Some("Todo".to_string()),
                bundled: Some(true),
                available_tools: vec![],
            },
            &session.id,
        )
        .await
        .unwrap();

    let mut replies = Vec::new();
    let mut compactions = 0;
    let mut calls_per_request = Vec::new();
    let prompts = (1..=REQUESTS)
        .map(|n| {
            format!(
                "Request {n}: update the pagination handler and its tests.{}",
                " detail".repeat(300)
            )
        })
        .chain(["/clear".to_string(), "Request 7: say hello.".to_string()]);
    for prompt in prompts {
        let before = call_count(&provider);
        let stream = agent
            .reply(
                Message::user().with_text(&prompt),
                SessionConfig {
                    id: session.id.clone(),
                    schedule_id: None,
                    max_turns: Some(10),
                    retry_config: None,
                },
                None,
            )
            .await
            .unwrap();
        tokio::pin!(stream);
        let mut last_text = String::new();
        while let Some(event) = stream.next().await {
            match event.unwrap() {
                AgentEvent::HistoryReplaced(_) => compactions += 1,
                AgentEvent::Message(message) => {
                    let text = message.as_concat_text();
                    if !text.is_empty() {
                        last_text = text;
                    }
                }
                _ => {}
            }
        }
        replies.push(last_text);
        calls_per_request.push(call_count(&provider) - before);
    }

    let journal = SessionMemory::for_project(&session.id, &working_dir)
        .list()
        .into_iter()
        .map(|entry| entry.body)
        .collect();
    Outcome {
        calls: provider.calls(),
        replies,
        compactions,
        calls_per_request,
        journal,
    }
}

fn assert_small_window_session(label: &str, outcome: Outcome) {
    for n in 1..=REQUESTS {
        assert!(
            outcome.replies[n - 1].starts_with(&format!("done {n}:")),
            "{label}: request {n} must be answered, got {:?}",
            outcome.replies[n - 1].chars().take(200).collect::<String>()
        );
    }
    assert!(
        outcome.compactions >= 1,
        "{label}: six requests on a 16k window must compact at least once"
    );

    let per_request_bound = 2 + 2 * MAX_COMPACTIONS_PER_TURN;
    for (n, calls) in outcome.calls_per_request.iter().enumerate() {
        assert!(
            *calls <= per_request_bound,
            "{label}: request {} made {calls} model calls, more than {per_request_bound}",
            n + 1
        );
    }

    let budget = memory_budget_tokens(WINDOW);
    for call in outcome.calls.iter().filter(|call| !call.is_summary()) {
        if let Some(block) = call.memory_block() {
            let tokens = count_tokens_sync(block);
            assert!(
                tokens <= budget,
                "{label}: a memory block of {tokens} tokens exceeds the {budget}-token budget"
            );
        }
    }
    assert!(
        outcome
            .calls
            .iter()
            .any(|call| call.memory_block().is_some()),
        "{label}: the seeded memory must reach the model, under its budget"
    );

    assert!(
        outcome.calls.iter().all(|call| !call.is_title()),
        "{label}: the session title is derived locally, never asked of the model"
    );

    assert!(
        outcome
            .journal
            .iter()
            .all(|body| !body.contains(SUMMARY) && !body.starts_with("# Conversation Summary")),
        "{label}: a compaction summary must never be written to memory: {:?}",
        outcome.journal
    );

    let cleared = outcome
        .calls
        .iter()
        .find(|call| call.text().contains("Request 7"))
        .expect("the request after /clear reaches the model");
    let history = cleared.text();
    for n in 1..=REQUESTS {
        assert!(
            !history.contains(&format!("Request {n}:")) && !history.contains(&format!("done {n}:")),
            "{label}: /clear must leave none of the earlier conversation, found request {n}"
        );
    }
    assert!(
        !history.contains(SUMMARY),
        "{label}: /clear must drop the compaction summary too"
    );
}

#[tokio::test]
async fn a_16k_window_session_survives_six_requests_on_the_legacy_loop() {
    let outcome = run_session(None).await;
    assert_small_window_session("legacy", outcome);
}

#[tokio::test]
async fn a_16k_window_session_survives_six_requests_on_the_state_machine() {
    let outcome = run_session(Some("1")).await;
    assert_small_window_session("state machine", outcome);
}

/// A model whose window nothing fits in: every request is refused, whatever
/// the compactions leave of the conversation.
#[derive(Default)]
struct NeverFitsProvider {
    calls: Mutex<usize>,
}

#[async_trait]
impl Provider for NeverFitsProvider {
    fn get_name(&self) -> &str {
        "never-fits"
    }

    async fn get_context_limit(&self, _model_config: &ModelConfig) -> Result<usize, ProviderError> {
        Ok(WINDOW)
    }

    async fn stream(
        &self,
        _model_config: &ModelConfig,
        system: &str,
        messages: &[Message],
        _tools: &[Tool],
    ) -> Result<MessageStream, ProviderError> {
        *self.calls.lock().unwrap() += 1;
        let call = Call {
            system: system.to_string(),
            messages: messages.to_vec(),
        };
        if call.is_summary() {
            return Ok(stream_from_single_message(
                Message::assistant().with_text(SUMMARY),
                ProviderUsage::new("never-fits-model".to_string(), Usage::default()),
            ));
        }
        Err(ProviderError::ContextLengthExceeded(
            "the request does not fit".to_string(),
        ))
    }
}

async fn run_never_fitting_turn(state_machine: Option<&str>) -> (String, usize) {
    let tmp = tempfile::tempdir().unwrap();
    let _guard = env_lock::lock_env([
        ("KAJI_PATH_ROOT", Some(tmp.path().to_str().unwrap())),
        ("KAJI_MEMORY_DIR", None),
        ("KAJI_STATE_MACHINE", state_machine),
        ("KAJI_MODEL_SESSION_NAMING", None),
    ]);
    let working_dir = tmp.path().join("workspace");
    std::fs::create_dir_all(&working_dir).unwrap();
    let data_dir = tmp.path().join("agent");
    let session_manager = Arc::new(SessionManager::new(data_dir.clone()));
    let agent = Agent::with_config(AgentConfig::new(
        session_manager.clone(),
        Arc::new(PermissionManager::new(data_dir)),
        None,
        KajiMode::Auto,
        false,
        KajiPlatform::KajiCli,
    ));
    let session = session_manager
        .create_session(
            working_dir,
            "never-fits".to_string(),
            SessionType::User,
            KajiMode::Auto,
        )
        .await
        .unwrap();
    let provider = Arc::new(NeverFitsProvider::default());
    agent
        .update_provider(
            provider.clone(),
            ModelConfig::new("never-fits-model"),
            &session.id,
        )
        .await
        .unwrap();

    let stream = agent
        .reply(
            Message::user().with_text("Summarize the repository layout."),
            SessionConfig {
                id: session.id.clone(),
                schedule_id: None,
                max_turns: Some(10),
                retry_config: None,
            },
            None,
        )
        .await
        .unwrap();
    tokio::pin!(stream);
    let mut shown = String::new();
    while let Some(event) = stream.next().await {
        match event {
            Ok(AgentEvent::Message(message)) => {
                shown.push_str(&serde_json::to_string(&message).unwrap());
            }
            Ok(_) => {}
            Err(error) => shown.push_str(&error.to_string()),
        }
        shown.push('\n');
    }
    let calls = *provider.calls.lock().unwrap();
    (shown, calls)
}

fn assert_compaction_gives_up(label: &str, shown: &str, calls: usize) {
    let bound = 1 + 2 * MAX_COMPACTIONS_PER_TURN;
    assert!(
        calls <= bound,
        "{label}: a turn that never fits made {calls} model calls, more than {bound}"
    );
    assert!(
        shown.contains("/clear") && shown.contains("larger context window"),
        "{label}: the user is told what to do:\n{shown}"
    );
}

#[tokio::test]
async fn a_turn_that_never_fits_stops_compacting_on_the_legacy_loop() {
    let (shown, calls) = run_never_fitting_turn(None).await;
    assert_compaction_gives_up("legacy", &shown, calls);
}

#[tokio::test]
async fn a_turn_that_never_fits_stops_compacting_on_the_state_machine() {
    let (shown, calls) = run_never_fitting_turn(Some("1")).await;
    assert_compaction_gives_up("state machine", &shown, calls);
}
