//! Behaviours both agent loops must share, run on the same scripted provider
//! with and without `KAJI_STATE_MACHINE`.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use futures::StreamExt;
use rmcp::model::{CallToolRequestParams, Tool};
use tokio_util::sync::CancellationToken;

use super::calculator_extension::{value, CalculatorExtension, ADD};
use crate::agents::final_output_tool::{FINAL_OUTPUT_CONTINUATION_MESSAGE, FINAL_OUTPUT_TOOL_NAME};
use crate::agents::mcp_client::McpClientTrait;
use crate::agents::state_machine::ops_retry::{EMPTY_RESPONSE_MESSAGE, MAX_EMPTY_RESPONSE_RETRIES};
use crate::agents::state_machine::MAX_TURNS_MESSAGE;
use crate::agents::types::{RetryConfig, SuccessCheck};
use crate::agents::{Agent, AgentConfig, AgentEvent, ExtensionConfig, KajiPlatform, SessionConfig};
use crate::config::permission::PermissionManager;
use crate::config::KajiMode;
use crate::conversation::message::{
    Message, MessageContent, SystemNotificationContent, SystemNotificationType,
};
use crate::providers::base::{stream_from_single_message, MessageStream, Provider};
use crate::recipe::{Recipe, Response};
use crate::session::{SessionManager, SessionType};
use kaji_providers::conversation::token_usage::{ProviderUsage, Usage};
use kaji_providers::errors::ProviderError;
use kaji_providers::model::ModelConfig;

const TOP_UP_URL: &str = "https://example.com/top-up";
const GOAL_NUDGE: &str = "Before finishing, check whether the following goal has been fully met";

#[derive(Clone)]
enum Answer {
    Empty,
    OutputLimit,
    FinalOutput,
    Text(&'static str),
    Add(i64),
    Multiply(i64),
    Unknown,
    CreditsExhausted,
}

/// Answers each call with the next scripted answer, then `then` forever.
/// Background memory curation is answered aside so it never shifts the script.
struct ScriptedProvider {
    script: Mutex<VecDeque<Answer>>,
    then: Answer,
    calls: AtomicUsize,
}

impl ScriptedProvider {
    fn new(script: impl IntoIterator<Item = Answer>, then: Answer) -> Arc<Self> {
        Arc::new(Self {
            script: Mutex::new(script.into_iter().collect()),
            then,
            calls: AtomicUsize::new(0),
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

fn usage() -> ProviderUsage {
    ProviderUsage::new(
        "mock-model".to_string(),
        Usage::new(Some(10), Some(5), Some(15)),
    )
}

#[async_trait::async_trait]
impl Provider for ScriptedProvider {
    fn get_name(&self) -> &str {
        "scripted"
    }

    async fn stream(
        &self,
        _model_config: &ModelConfig,
        system_prompt: &str,
        _messages: &[Message],
        _tools: &[Tool],
    ) -> Result<MessageStream, ProviderError> {
        if system_prompt.contains("memory curator") {
            return Ok(stream_from_single_message(
                Message::assistant().with_text("[]"),
                usage(),
            ));
        }
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        let answer = self
            .script
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| self.then.clone());
        match answer {
            Answer::Empty => Ok(stream_from_single_message(Message::assistant(), usage())),
            Answer::OutputLimit => {
                let mut marker = Message::assistant();
                marker.metadata.output_token_limit_reached = true;
                Ok(stream_from_single_message(marker, usage()))
            }
            Answer::FinalOutput => {
                let arguments = serde_json::json!({ "result": "Final answer" })
                    .as_object()
                    .cloned()
                    .unwrap_or_default();
                Ok(stream_from_single_message(
                    Message::assistant().with_tool_request(
                        "final-output-call",
                        Ok(CallToolRequestParams::new(FINAL_OUTPUT_TOOL_NAME)
                            .with_arguments(arguments)),
                    ),
                    usage(),
                ))
            }
            Answer::Text(text) => Ok(stream_from_single_message(
                Message::assistant().with_text(text),
                usage(),
            )),
            Answer::Add(amount) => {
                let arguments = value(amount).as_object().cloned().unwrap_or_default();
                Ok(stream_from_single_message(
                    Message::assistant().with_tool_request(
                        format!("add-{call}"),
                        Ok(CallToolRequestParams::new(ADD).with_arguments(arguments)),
                    ),
                    usage(),
                ))
            }
            Answer::Multiply(factor) => {
                let arguments = value(factor).as_object().cloned().unwrap_or_default();
                Ok(stream_from_single_message(
                    Message::assistant().with_tool_request(
                        format!("multiply-{call}"),
                        Ok(CallToolRequestParams::new("calculator__multiply")
                            .with_arguments(arguments)),
                    ),
                    usage(),
                ))
            }
            Answer::Unknown => Ok(stream_from_single_message(
                Message::assistant().with_tool_request(
                    format!("unknown-{call}"),
                    Ok(CallToolRequestParams::new("nowhere__nothing")),
                ),
                usage(),
            )),
            Answer::CreditsExhausted => Err(ProviderError::CreditsExhausted {
                details: "no credits left".to_string(),
                top_up_url: Some(TOP_UP_URL.to_string()),
            }),
        }
    }
}

async fn agent_with_provider(
    provider: Arc<dyn Provider>,
) -> Result<(Agent, String, tempfile::TempDir)> {
    crate::kaji::isolate_test_memory_dir();
    let temp_dir = tempfile::tempdir()?;
    let session_manager = Arc::new(SessionManager::new(temp_dir.path().to_path_buf()));
    let session = session_manager
        .create_session(
            temp_dir.path().to_path_buf(),
            "loop-parity".to_string(),
            SessionType::Hidden,
            KajiMode::Auto,
        )
        .await?;
    let agent = Agent::with_config(AgentConfig::new(
        session_manager,
        Arc::new(PermissionManager::new(temp_dir.path().join("permissions"))),
        None,
        KajiMode::Auto,
        true,
        KajiPlatform::KajiCli,
    ));
    agent
        .update_provider(provider, ModelConfig::new("mock-model"), &session.id)
        .await?;
    Ok((agent, session.id, temp_dir))
}

async fn add_calculator(agent: &Agent) -> Arc<CalculatorExtension> {
    let calculator = Arc::new(CalculatorExtension::new(
        agent.config.session_manager.action_required(),
    ));
    agent
        .extension_manager
        .add_client(
            "calculator".into(),
            ExtensionConfig::Platform {
                name: "calculator".into(),
                description: "Fixture calculator".into(),
                display_name: None,
                bundled: None,
                available_tools: vec![],
            },
            calculator.clone(),
            calculator.get_info().cloned(),
            None,
        )
        .await;
    calculator
}

struct Turn {
    emitted: Vec<Message>,
    persisted: Vec<Message>,
}

impl Turn {
    fn notifications(&self, kind: SystemNotificationType) -> Vec<&SystemNotificationContent> {
        self.emitted
            .iter()
            .flat_map(|message| &message.content)
            .filter_map(|content| match content {
                MessageContent::SystemNotification(notification)
                    if notification.notification_type == kind =>
                {
                    Some(notification)
                }
                _ => None,
            })
            .collect()
    }

    fn emitted_text(&self) -> String {
        self.emitted
            .iter()
            .map(Message::as_concat_text)
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// A content-less assistant message the provider would be sent: strict
    /// providers reject an empty assistant turn.
    fn persisted_a_visible_empty_reply(&self) -> bool {
        self.persisted.iter().any(|message| {
            message.role == rmcp::model::Role::Assistant
                && message.content.is_empty()
                && message.is_agent_visible()
        })
    }

    fn persisted_containing(&self, needle: &str) -> usize {
        self.persisted
            .iter()
            .filter(|message| message.as_concat_text().contains(needle))
            .count()
    }
}

async fn run_turn(agent: &Agent, session_id: &str, max_turns: u32) -> Result<Turn> {
    run_turn_with_retry(agent, session_id, max_turns, None).await
}

async fn run_turn_with_retry(
    agent: &Agent,
    session_id: &str,
    max_turns: u32,
    retry_config: Option<RetryConfig>,
) -> Result<Turn> {
    let config = SessionConfig {
        id: session_id.to_string(),
        schedule_id: None,
        max_turns: Some(max_turns),
        retry_config,
    };
    let mut stream = agent
        .reply(
            Message::user().with_text("Hi"),
            config,
            Some(CancellationToken::new()),
        )
        .await?;
    let mut emitted = Vec::new();
    tokio::time::timeout(Duration::from_secs(30), async {
        while let Some(event) = stream.next().await {
            if let AgentEvent::Message(message) = event? {
                emitted.push(message);
            }
        }
        anyhow::Ok(())
    })
    .await??;
    drop(stream);
    let persisted = agent
        .config
        .session_manager
        .get_session(session_id, true)
        .await?
        .conversation
        .map(|conversation| conversation.messages().to_vec())
        .unwrap_or_default();
    Ok(Turn { emitted, persisted })
}

/// Exhausted credits end the turn on the notification the CLI and ACP render
/// with its top-up link, never on a generic provider error.
#[tokio::test]
async fn exhausted_credits_show_the_top_up_notification_in_both_engines() -> Result<()> {
    for state_machine in [None, Some("1")] {
        let _guard = env_lock::lock_env([("KAJI_STATE_MACHINE", state_machine)]);
        let engine = format!("engine={state_machine:?}");
        let provider = ScriptedProvider::new([], Answer::CreditsExhausted);
        let (agent, session_id, _root) = agent_with_provider(provider.clone()).await?;

        let turn = run_turn(&agent, &session_id, 10).await?;

        assert_eq!(provider.calls(), 1, "{engine}");
        let notifications = turn.notifications(SystemNotificationType::CreditsExhausted);
        let [notification] = notifications.as_slice() else {
            panic!("{engine}: {:?}", turn.emitted);
        };
        assert_eq!(
            notification.msg,
            "Please add credits to your account, then resend your message to continue.",
            "{engine}"
        );
        assert_eq!(
            notification
                .data
                .as_ref()
                .and_then(|data| data.get("top_up_url"))
                .and_then(serde_json::Value::as_str),
            Some(TOP_UP_URL),
            "{engine}"
        );
        assert!(
            turn.emitted
                .iter()
                .all(|message| message.error_kind().is_none()),
            "{engine}: {:?}",
            turn.emitted
        );
        assert!(
            turn.persisted
                .iter()
                .all(|message| message.error_kind().is_none()),
            "{engine}: {:?}",
            turn.persisted
        );
    }
    Ok(())
}

/// An agent that goes back to work after the goal check is checked again the
/// next time it stops; one that stops right after a check finishes.
#[tokio::test]
async fn the_goal_is_checked_again_after_tool_work_in_both_engines() -> Result<()> {
    for state_machine in [None, Some("1")] {
        let _guard = env_lock::lock_env([("KAJI_STATE_MACHINE", state_machine)]);
        let engine = format!("engine={state_machine:?}");
        let provider = ScriptedProvider::new(
            [
                Answer::Add(1),
                Answer::Text("first stop"),
                Answer::Add(10),
                Answer::Text("second stop"),
            ],
            Answer::Text("second stop"),
        );
        let (agent, session_id, _root) = agent_with_provider(provider.clone()).await?;
        let calculator = add_calculator(&agent).await;
        agent.set_goal(Some("finish the task".to_string())).await;

        let turn = run_turn(&agent, &session_id, 10).await?;

        assert_eq!(provider.calls(), 5, "{engine}");
        assert_eq!(calculator.total(), 11, "{engine}");
        assert_eq!(turn.persisted_containing(GOAL_NUDGE), 2, "{engine}");
        let goal_notices = turn.notifications(SystemNotificationType::InlineMessage);
        assert_eq!(
            goal_notices
                .iter()
                .filter(|notification| notification.msg == "Goal: finish the task")
                .count(),
            2,
            "{engine}: {:?}",
            turn.emitted
        );
        assert!(agent.get_goal().await.is_none(), "{engine}");
    }
    Ok(())
}

/// An agent that answers every goal check with more tool work is stopped by
/// the turn budget, after the same number of calls and checks in both engines.
#[tokio::test]
async fn goal_checks_after_tool_work_are_bounded_by_max_turns_in_both_engines() -> Result<()> {
    const MAX: u32 = 6;
    let mut outcomes = Vec::new();
    for state_machine in [None, Some("1")] {
        let _guard = env_lock::lock_env([("KAJI_STATE_MACHINE", state_machine)]);
        let engine = format!("engine={state_machine:?}");
        let provider = ScriptedProvider::new(
            std::iter::repeat([Answer::Text("stopping"), Answer::Add(1)])
                .flatten()
                .take(4 * MAX as usize),
            Answer::Text("stopping"),
        );
        let (agent, session_id, _root) = agent_with_provider(provider.clone()).await?;
        add_calculator(&agent).await;
        agent.set_goal(Some("never done".to_string())).await;

        let turn = run_turn(&agent, &session_id, MAX).await?;

        assert!(
            provider.calls() <= MAX as usize,
            "{engine}: {}",
            provider.calls()
        );
        assert_eq!(
            turn.emitted.last().map(Message::as_concat_text).as_deref(),
            Some(MAX_TURNS_MESSAGE),
            "{engine}: {:?}",
            turn.emitted
        );
        let nudges = turn.persisted_containing(GOAL_NUDGE);
        assert!(nudges >= 2, "{engine}: {nudges}");
        outcomes.push((provider.calls(), nudges));
    }
    assert_eq!(
        outcomes[0], outcomes[1],
        "both engines stop at the same point"
    );
    Ok(())
}

/// A transient empty response is sent again, silently, and the reply that
/// follows reaches the user as if nothing happened.
#[tokio::test]
async fn empty_responses_are_retried_then_the_reply_arrives_in_both_engines() -> Result<()> {
    for state_machine in [None, Some("1")] {
        let _guard = env_lock::lock_env([("KAJI_STATE_MACHINE", state_machine)]);
        let engine = format!("engine={state_machine:?}");
        let provider = ScriptedProvider::new(
            [Answer::Empty, Answer::Empty, Answer::Empty],
            Answer::Text("All done."),
        );
        let (agent, session_id, _root) = agent_with_provider(provider.clone()).await?;

        let turn = run_turn(&agent, &session_id, 10).await?;

        assert_eq!(provider.calls(), 4, "{engine}");
        let text = turn.emitted_text();
        assert!(text.contains("All done."), "{engine}: {text:?}");
        assert!(!text.contains("empty response"), "{engine}: {text:?}");
        assert!(!turn.persisted_a_visible_empty_reply(), "{engine}");
    }
    Ok(())
}

/// A provider that keeps answering nothing ends the turn on the same visible
/// message in both engines once the retries are spent.
#[tokio::test]
async fn persistent_empty_responses_end_on_the_same_message_in_both_engines() -> Result<()> {
    for state_machine in [None, Some("1")] {
        let _guard = env_lock::lock_env([("KAJI_STATE_MACHINE", state_machine)]);
        let engine = format!("engine={state_machine:?}");
        let provider = ScriptedProvider::new([], Answer::Empty);
        let (agent, session_id, _root) = agent_with_provider(provider.clone()).await?;

        let turn = run_turn(&agent, &session_id, 10).await?;

        assert_eq!(provider.calls(), 1 + MAX_EMPTY_RESPONSE_RETRIES, "{engine}");
        let last = turn.emitted.last().expect("a visible message");
        assert_eq!(last.as_concat_text(), EMPTY_RESPONSE_MESSAGE, "{engine}");
        let stored: Vec<_> = turn
            .persisted
            .iter()
            .filter(|message| message.as_concat_text() == EMPTY_RESPONSE_MESSAGE)
            .collect();
        let [stored] = stored.as_slice() else {
            panic!("{engine}: {:?}", turn.persisted);
        };
        assert!(last.id.is_some(), "{engine}");
        assert_eq!(stored.id, last.id, "{engine}");
        assert!(!turn.persisted_a_visible_empty_reply(), "{engine}");
    }
    Ok(())
}

/// With a final-output recipe, an empty response is answered with the nudge
/// to call the final-output tool, not with the empty-response fallback.
#[tokio::test]
async fn an_empty_response_gets_the_final_output_nudge_in_both_engines() -> Result<()> {
    for state_machine in [None, Some("1")] {
        let _guard = env_lock::lock_env([("KAJI_STATE_MACHINE", state_machine)]);
        let engine = format!("engine={state_machine:?}");
        let provider = ScriptedProvider::new(
            [Answer::Empty, Answer::FinalOutput],
            Answer::Text("unexpected extra call"),
        );
        let (agent, session_id, _root) = agent_with_provider(provider.clone()).await?;
        let response = Response {
            json_schema: Some(serde_json::json!({
                "type": "object",
                "properties": { "result": { "type": "string" } },
                "required": ["result"]
            })),
        };
        agent.add_final_output_tool(response.clone()).await;
        let recipe = Recipe::builder()
            .title("Structured output")
            .description("Return structured output")
            .instructions("Return the result")
            .response(response)
            .build()
            .expect("valid recipe");
        agent
            .config
            .session_manager
            .update(&session_id)
            .recipe(Some(recipe))
            .apply()
            .await?;

        let turn = run_turn(&agent, &session_id, 10).await?;

        assert_eq!(provider.calls(), 2, "{engine}");
        let nudges = turn
            .emitted
            .iter()
            .filter(|message| {
                message.role == rmcp::model::Role::User
                    && message
                        .as_concat_text()
                        .contains(FINAL_OUTPUT_CONTINUATION_MESSAGE)
            })
            .count();
        assert_eq!(nudges, 1, "{engine}: {:?}", turn.emitted);
        let text = turn.emitted_text();
        assert!(text.contains("Final answer"), "{engine}: {text:?}");
        assert!(!text.contains("empty response"), "{engine}: {text:?}");
        assert!(!turn.persisted_a_visible_empty_reply(), "{engine}");
    }
    Ok(())
}

/// A recipe retry owns an empty final turn: when its checks pass, the turn
/// ends there, without retrying the provider or the empty-response fallback.
#[tokio::test]
async fn a_recipe_retry_owns_an_empty_response_in_both_engines() -> Result<()> {
    for state_machine in [None, Some("1")] {
        let _guard = env_lock::lock_env([("KAJI_STATE_MACHINE", state_machine)]);
        let engine = format!("engine={state_machine:?}");
        let provider = ScriptedProvider::new([], Answer::Empty);
        let (agent, session_id, _root) = agent_with_provider(provider.clone()).await?;
        let retry_config = RetryConfig {
            max_retries: 2,
            checks: vec![SuccessCheck::Shell {
                command: "true".to_string(),
            }],
            on_failure: None,
            timeout_seconds: Some(30),
            on_failure_timeout_seconds: None,
        };
        let recipe = Recipe::builder()
            .title("retry")
            .description("retry")
            .prompt("Hi")
            .retry(retry_config.clone())
            .build()
            .expect("valid recipe");
        agent
            .config
            .session_manager
            .update(&session_id)
            .recipe(Some(recipe))
            .apply()
            .await?;

        let turn = run_turn_with_retry(&agent, &session_id, 10, Some(retry_config)).await?;

        assert_eq!(provider.calls(), 1, "{engine}");
        let text = turn.emitted_text();
        assert!(!text.contains("empty response"), "{engine}: {text:?}");
        assert!(!turn.persisted_a_visible_empty_reply(), "{engine}");
    }
    Ok(())
}

/// A response cut by the output limit is no empty response, even without
/// content: it is kept and never retried.
#[tokio::test]
async fn an_output_limit_without_content_is_not_retried_in_both_engines() -> Result<()> {
    for state_machine in [None, Some("1")] {
        let _guard = env_lock::lock_env([("KAJI_STATE_MACHINE", state_machine)]);
        let engine = format!("engine={state_machine:?}");
        let provider =
            ScriptedProvider::new([Answer::OutputLimit], Answer::Text("unexpected extra call"));
        let (agent, session_id, _root) = agent_with_provider(provider.clone()).await?;

        let turn = run_turn(&agent, &session_id, 10).await?;

        assert_eq!(provider.calls(), 1, "{engine}");
        assert!(
            turn.persisted
                .iter()
                .any(|message| message.metadata.output_token_limit_reached),
            "{engine}: {:?}",
            turn.persisted
        );
        let text = turn.emitted_text();
        assert!(!text.contains("empty response"), "{engine}: {text:?}");
    }
    Ok(())
}

/// An empty response with a queued steer hands the turn to the steer, and the
/// empty response never reaches the conversation the provider sees.
#[tokio::test]
async fn an_empty_response_gives_way_to_a_queued_steer_in_both_engines() -> Result<()> {
    for state_machine in [None, Some("1")] {
        let _guard = env_lock::lock_env([("KAJI_STATE_MACHINE", state_machine)]);
        let engine = format!("engine={state_machine:?}");
        let provider = ScriptedProvider::new([Answer::Empty], Answer::Text("All done."));
        let (agent, session_id, _root) = agent_with_provider(provider.clone()).await?;
        agent
            .steer(&session_id, Message::user().with_text("keep going"))
            .await;

        let turn = run_turn(&agent, &session_id, 10).await?;

        assert_eq!(provider.calls(), 2, "{engine}");
        assert_eq!(turn.persisted_containing("keep going"), 1, "{engine}");
        let text = turn.emitted_text();
        assert!(text.contains("All done."), "{engine}: {text:?}");
        assert!(!text.contains("empty response"), "{engine}: {text:?}");
        assert!(!turn.persisted_a_visible_empty_reply(), "{engine}");
    }
    Ok(())
}

/// A model that never calls the final-output tool is nudged after each reply
/// until the turn budget runs out: the nudge gives the agent no fresh budget.
#[tokio::test]
async fn final_output_nudges_are_bounded_by_max_turns_in_both_engines() -> Result<()> {
    const MAX: u32 = 4;
    for state_machine in [None, Some("1")] {
        let _guard = env_lock::lock_env([("KAJI_STATE_MACHINE", state_machine)]);
        let engine = format!("engine={state_machine:?}");
        let provider = ScriptedProvider::new([], Answer::Text("no structured output"));
        let (agent, session_id, _root) = agent_with_provider(provider.clone()).await?;
        let response = Response {
            json_schema: Some(serde_json::json!({
                "type": "object",
                "properties": { "result": { "type": "string" } },
                "required": ["result"]
            })),
        };
        agent.add_final_output_tool(response.clone()).await;
        let recipe = Recipe::builder()
            .title("Structured output")
            .description("Return structured output")
            .instructions("Return the result")
            .response(response)
            .build()
            .expect("valid recipe");
        agent
            .config
            .session_manager
            .update(&session_id)
            .recipe(Some(recipe))
            .apply()
            .await?;

        let turn = run_turn(&agent, &session_id, MAX).await?;

        assert_eq!(provider.calls(), MAX as usize, "{engine}");
        assert_eq!(
            turn.emitted.last().map(Message::as_concat_text).as_deref(),
            Some(MAX_TURNS_MESSAGE),
            "{engine}: {:?}",
            turn.emitted
        );
    }
    Ok(())
}

fn repetition_warnings(turn: &Turn) -> usize {
    turn.persisted
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|content| match content {
            MessageContent::ToolResponse(response) => response.tool_result.as_ref().ok(),
            _ => None,
        })
        .flat_map(|result| &result.content)
        .filter(|content| {
            content
                .as_text()
                .is_some_and(|text| text.text.starts_with("Repeated call:"))
        })
        .count()
}

/// A model that keeps making the same call and getting the same result is
/// warned from the third call and stopped at the sixth, in both engines.
#[tokio::test]
async fn identical_tool_calls_are_warned_then_stopped_in_both_engines() -> Result<()> {
    for state_machine in [None, Some("1")] {
        let _guard = env_lock::lock_env([
            ("KAJI_STATE_MACHINE", state_machine),
            (crate::agents::repetition::MAX_TOOL_REPETITIONS_KEY, None),
        ]);
        let engine = format!("engine={state_machine:?}");
        let provider = ScriptedProvider::new([], Answer::Add(0));
        let (agent, session_id, _root) = agent_with_provider(provider.clone()).await?;
        add_calculator(&agent).await;

        let turn = run_turn(&agent, &session_id, 20).await?;

        assert_eq!(provider.calls(), 6, "{engine}");
        assert_eq!(repetition_warnings(&turn), 4, "{engine}");
        assert_eq!(
            turn.emitted.last().map(Message::as_concat_text).as_deref(),
            Some(crate::agents::repetition::REPEATED_TOOL_CALLS_MESSAGE),
            "{engine}: {:?}",
            turn.emitted
        );
    }
    Ok(())
}

/// The same call giving a new result each time is progress, not a loop.
#[tokio::test]
async fn identical_calls_with_changing_results_are_not_stopped_in_both_engines() -> Result<()> {
    for state_machine in [None, Some("1")] {
        let _guard = env_lock::lock_env([
            ("KAJI_STATE_MACHINE", state_machine),
            (crate::agents::repetition::MAX_TOOL_REPETITIONS_KEY, None),
        ]);
        let engine = format!("engine={state_machine:?}");
        let provider = ScriptedProvider::new(
            std::iter::repeat_n(Answer::Add(1), 8).chain([Answer::Text("done")]),
            Answer::Text("done"),
        );
        let (agent, session_id, _root) = agent_with_provider(provider.clone()).await?;
        let calculator = add_calculator(&agent).await;

        let turn = run_turn(&agent, &session_id, 20).await?;

        assert_eq!(provider.calls(), 9, "{engine}");
        assert_eq!(calculator.total(), 8, "{engine}");
        assert_eq!(repetition_warnings(&turn), 0, "{engine}");
        assert_eq!(
            turn.emitted.last().map(Message::as_concat_text).as_deref(),
            Some("done"),
            "{engine}"
        );
    }
    Ok(())
}

/// A tool that does not exist answers the same error each time: the model is
/// warned and stopped the same way in both engines.
#[tokio::test]
async fn identical_calls_to_a_missing_tool_are_warned_then_stopped_in_both_engines() -> Result<()> {
    for state_machine in [None, Some("1")] {
        let _guard = env_lock::lock_env([
            ("KAJI_STATE_MACHINE", state_machine),
            (crate::agents::repetition::MAX_TOOL_REPETITIONS_KEY, None),
        ]);
        let engine = format!("engine={state_machine:?}");
        let provider = ScriptedProvider::new([], Answer::Unknown);
        let (agent, session_id, _root) = agent_with_provider(provider.clone()).await?;

        let turn = run_turn(&agent, &session_id, 20).await?;

        assert_eq!(provider.calls(), 6, "{engine}");
        assert_eq!(repetition_warnings(&turn), 4, "{engine}");
        assert_eq!(
            turn.emitted.last().map(Message::as_concat_text).as_deref(),
            Some(crate::agents::repetition::REPEATED_TOOL_CALLS_MESSAGE),
            "{engine}"
        );
    }
    Ok(())
}

/// A model alternating two calls that keep giving the same results is as
/// stuck as one repeating a single call: warned from the third round and
/// stopped at the sixth, in both engines.
#[tokio::test]
async fn alternating_identical_calls_are_warned_then_stopped_in_both_engines() -> Result<()> {
    for state_machine in [None, Some("1")] {
        let _guard = env_lock::lock_env([
            ("KAJI_STATE_MACHINE", state_machine),
            (crate::agents::repetition::MAX_TOOL_REPETITIONS_KEY, None),
        ]);
        let engine = format!("engine={state_machine:?}");
        let provider = ScriptedProvider::new(
            [Answer::Add(0), Answer::Multiply(1)]
                .into_iter()
                .cycle()
                .take(40),
            Answer::Text("done"),
        );
        let (agent, session_id, _root) = agent_with_provider(provider.clone()).await?;
        let calculator = add_calculator(&agent).await;

        let turn = run_turn(&agent, &session_id, 40).await?;

        assert_eq!(provider.calls(), 12, "{engine}");
        assert_eq!(calculator.total(), 0, "{engine}");
        assert_eq!(repetition_warnings(&turn), 7, "{engine}");
        assert_eq!(
            turn.emitted.last().map(Message::as_concat_text).as_deref(),
            Some(crate::agents::repetition::REPEATED_TOOL_CALLS_MESSAGE),
            "{engine}: {:?}",
            turn.emitted
        );
    }
    Ok(())
}
