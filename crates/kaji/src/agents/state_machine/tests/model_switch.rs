//! A session that changes model or provider halfway: the history recorded
//! under the first provider reaches the second as a request its wire format
//! accepts, a smaller window compacts instead of failing, a switch that cannot
//! happen leaves the session on its model, and a switch made while a turn is
//! running applies from the next turn. Every scenario runs in both loops.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use futures::StreamExt;
use rmcp::model::{CallToolRequestParams, Tool};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::agent_reply::next_confirmation;
use super::calculator_extension::{value, CalculatorExtension, ADD};
use crate::agents::mcp_client::McpClientTrait;
use crate::agents::{Agent, AgentConfig, AgentEvent, ExtensionConfig, KajiPlatform, SessionConfig};
use crate::config::permission::PermissionManager;
use crate::config::KajiMode;
use crate::conversation::message::Message;
use crate::permission::permission_confirmation::PrincipalType;
use crate::permission::{Permission, PermissionConfirmation};
use crate::providers::base::{stream_from_single_message, MessageStream, Provider};
use crate::session::{SessionManager, SessionType};
use kaji_providers::conversation::token_usage::{ProviderUsage, Usage};
use kaji_providers::errors::ProviderError;
use kaji_providers::formats::{anthropic, openai};
use kaji_providers::images::ImageFormat;
use kaji_providers::model::ModelConfig;

const ANTHROPIC_SIGNATURE: &str = "anthropic-signature";
const COMPACTION_MARKER: &str = "Distill the conversation";

#[derive(Clone, Copy, Debug)]
enum Wire {
    Anthropic,
    OpenAiChat,
}

#[derive(Clone)]
enum Answer {
    Message(Message),
    ContextTooLong,
}

struct Request {
    model: String,
    compaction: bool,
}

/// A provider that answers from a script and, when it speaks a wire format,
/// first refuses any request a strict server of that format would refuse.
struct SwitchProvider {
    name: &'static str,
    wire: Option<Wire>,
    script: Mutex<VecDeque<Answer>>,
    then: Answer,
    total_tokens: i32,
    requests: Mutex<Vec<Request>>,
    violations: Mutex<Vec<String>>,
}

impl SwitchProvider {
    fn new(
        name: &'static str,
        wire: Option<Wire>,
        script: impl IntoIterator<Item = Answer>,
        then: Answer,
    ) -> Arc<Self> {
        Self::with_usage(name, wire, script, then, 15)
    }

    fn with_usage(
        name: &'static str,
        wire: Option<Wire>,
        script: impl IntoIterator<Item = Answer>,
        then: Answer,
        total_tokens: i32,
    ) -> Arc<Self> {
        Arc::new(Self {
            name,
            wire,
            script: Mutex::new(script.into_iter().collect()),
            then,
            total_tokens,
            requests: Mutex::new(Vec::new()),
            violations: Mutex::new(Vec::new()),
        })
    }

    fn models(&self) -> Vec<String> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| !request.compaction)
            .map(|request| request.model.clone())
            .collect()
    }

    fn compactions(&self) -> usize {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request.compaction)
            .count()
    }

    fn calls(&self) -> usize {
        self.requests.lock().unwrap().len()
    }

    fn violations(&self) -> Vec<String> {
        self.violations.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl Provider for SwitchProvider {
    fn get_name(&self) -> &str {
        self.name
    }

    async fn stream(
        &self,
        model_config: &ModelConfig,
        system_prompt: &str,
        messages: &[Message],
        tools: &[Tool],
    ) -> Result<MessageStream, ProviderError> {
        let usage = ProviderUsage::new(
            model_config.model_name.clone(),
            Usage::new(Some(10), Some(5), Some(self.total_tokens)),
        );
        if system_prompt.contains("memory curator") {
            return Ok(stream_from_single_message(
                Message::assistant().with_text("[]"),
                usage,
            ));
        }
        let compaction = system_prompt.contains(COMPACTION_MARKER);
        self.requests.lock().unwrap().push(Request {
            model: model_config.model_name.clone(),
            compaction,
        });
        if let Some(wire) = self.wire {
            let violations = wire_violations(wire, model_config, messages, tools);
            if !violations.is_empty() {
                self.violations
                    .lock()
                    .unwrap()
                    .extend(violations.iter().cloned());
                return Err(ProviderError::RequestFailed(violations.join("; ")));
            }
        }
        let answer = match &self.then {
            Answer::Message(_) if compaction => {
                Answer::Message(Message::assistant().with_text("summary of the session"))
            }
            _ => self
                .script
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| self.then.clone()),
        };
        match answer {
            Answer::Message(message) => Ok(stream_from_single_message(message, usage)),
            Answer::ContextTooLong => Err(ProviderError::ContextLengthExceeded(
                "prompt is too long for this model".to_string(),
            )),
        }
    }
}

/// What a strict server of `wire` refuses in the request built from
/// `messages`, as kaji's own formatter for that wire builds it.
fn wire_violations(
    wire: Wire,
    model_config: &ModelConfig,
    messages: &[Message],
    tools: &[Tool],
) -> Vec<String> {
    match wire {
        Wire::Anthropic => match anthropic::create_request(
            anthropic::ANTHROPIC_PROVIDER_NAME,
            model_config,
            "system",
            messages,
            tools,
            anthropic::AnthropicFormatOptions::default(),
        ) {
            Ok(request) => anthropic_violations(&request),
            Err(error) => vec![format!("request not built: {error}")],
        },
        Wire::OpenAiChat => match openai::create_request(
            model_config,
            "system",
            messages,
            tools,
            &ImageFormat::OpenAi,
            true,
        ) {
            Ok(request) => openai_violations(&request),
            Err(error) => vec![format!("request not built: {error}")],
        },
    }
}

fn array(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn anthropic_tool_id_accepted(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Roles, block types, tool id syntax, each `tool_use` answered by the next
/// message and each `tool_result` answering the previous one, and thinking
/// signatures this server issued itself.
fn anthropic_violations(request: &Value) -> Vec<String> {
    const BLOCKS: [&str; 7] = [
        "text",
        "image",
        "document",
        "tool_use",
        "tool_result",
        "thinking",
        "redacted_thinking",
    ];
    let messages = array(&request["messages"]);
    let mut violations = Vec::new();
    let ids_of = |message: &Value, block: &str, field: &str| -> Vec<String> {
        array(&message["content"])
            .iter()
            .filter(|content| content["type"] == block)
            .map(|content| content[field].as_str().unwrap_or_default().to_string())
            .collect()
    };
    for (index, message) in messages.iter().enumerate() {
        let role = message["role"].as_str().unwrap_or_default();
        if role != "user" && role != "assistant" {
            violations.push(format!("message {index}: role {role:?}"));
        }
        for content in array(&message["content"]) {
            let kind = content["type"].as_str().unwrap_or_default();
            if !BLOCKS.contains(&kind) {
                violations.push(format!("message {index}: block {kind:?}"));
            }
            if kind == "thinking" && content["signature"].as_str() != Some(ANTHROPIC_SIGNATURE) {
                violations.push(format!(
                    "message {index}: thinking signature {} not issued by this server",
                    content["signature"]
                ));
            }
        }
        let uses = ids_of(message, "tool_use", "id");
        let results = ids_of(message, "tool_result", "tool_use_id");
        for id in uses.iter().chain(&results) {
            if !anthropic_tool_id_accepted(id) {
                violations.push(format!("message {index}: tool id {id:?}"));
            }
        }
        if !uses.is_empty() {
            let answered = messages
                .get(index + 1)
                .map(|next| ids_of(next, "tool_result", "tool_use_id"))
                .unwrap_or_default();
            for id in uses.iter().filter(|id| !answered.contains(id)) {
                violations.push(format!("message {index}: tool_use {id:?} unanswered"));
            }
        }
        if !results.is_empty() {
            let asked = index
                .checked_sub(1)
                .and_then(|previous| messages.get(previous))
                .map(|previous| ids_of(previous, "tool_use", "id"))
                .unwrap_or_default();
            for id in results.iter().filter(|id| !asked.contains(id)) {
                violations.push(format!(
                    "message {index}: tool_result {id:?} answers nothing"
                ));
            }
        }
    }
    violations
}

/// Roles, content part types, and each assistant `tool_calls` answered by
/// the `tool` messages right after it, none of them left over.
fn openai_violations(request: &Value) -> Vec<String> {
    let messages = array(&request["messages"]);
    let mut violations = Vec::new();
    let mut open_calls: HashSet<String> = HashSet::new();
    for (index, message) in messages.iter().enumerate() {
        let role = message["role"].as_str().unwrap_or_default();
        if !["system", "user", "assistant", "tool"].contains(&role) {
            violations.push(format!("message {index}: role {role:?}"));
        }
        for part in array(&message["content"]) {
            let kind = part["type"].as_str().unwrap_or_default();
            if kind != "text" && kind != "image_url" {
                violations.push(format!("message {index}: content part {kind:?}"));
            }
        }
        if role == "tool" {
            let id = message["tool_call_id"].as_str().unwrap_or_default();
            if !open_calls.remove(id) {
                violations.push(format!("message {index}: tool {id:?} answers nothing"));
            }
            continue;
        }
        for id in open_calls.drain() {
            violations.push(format!("message {index}: tool call {id:?} unanswered"));
        }
        if role == "assistant" {
            if message.get("content").is_none() && message.get("tool_calls").is_none() {
                violations.push(format!("message {index}: empty assistant message"));
            }
            for call in array(&message["tool_calls"]) {
                open_calls.insert(call["id"].as_str().unwrap_or_default().to_string());
            }
        }
    }
    for id in open_calls {
        violations.push(format!("last message: tool call {id:?} unanswered"));
    }
    violations
}

fn add_call(id: &str, amount: i64) -> Message {
    Message::assistant().with_tool_request(
        id,
        Ok(CallToolRequestParams::new(ADD)
            .with_arguments(value(amount).as_object().cloned().unwrap_or_default())),
    )
}

fn text(text: &str) -> Answer {
    Answer::Message(Message::assistant().with_text(text))
}

struct Session {
    agent: Agent,
    session_id: String,
    calculator: Arc<CalculatorExtension>,
    root: Arc<tempfile::TempDir>,
}

async fn agent_on(
    root: Arc<tempfile::TempDir>,
    session_id: Option<String>,
    mode: KajiMode,
    provider: Arc<dyn Provider>,
    model: ModelConfig,
) -> Result<Session> {
    let session_manager = Arc::new(SessionManager::new(root.path().to_path_buf()));
    let session_id = match session_id {
        Some(id) => id,
        None => {
            session_manager
                .create_session(
                    root.path().to_path_buf(),
                    "model-switch".to_string(),
                    SessionType::Hidden,
                    mode,
                )
                .await?
                .id
        }
    };
    let agent = Agent::with_config(AgentConfig::new(
        session_manager,
        Arc::new(PermissionManager::new(root.path().join("permissions"))),
        None,
        mode,
        true,
        KajiPlatform::KajiCli,
    ));
    agent.update_provider(provider, model, &session_id).await?;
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
    Ok(Session {
        agent,
        session_id,
        calculator,
        root,
    })
}

async fn new_session(mode: KajiMode, provider: Arc<dyn Provider>, model: &str) -> Result<Session> {
    crate::kaji::isolate_test_memory_dir();
    agent_on(
        Arc::new(tempfile::tempdir()?),
        None,
        mode,
        provider,
        ModelConfig::new(model),
    )
    .await
}

fn session_config(session: &Session) -> SessionConfig {
    SessionConfig {
        id: session.session_id.clone(),
        schedule_id: None,
        max_turns: Some(10),
        retry_config: None,
    }
}

/// Runs one turn to its end and returns the text it showed.
async fn turn(session: &Session, prompt: &str) -> Result<String> {
    let mut stream = session
        .agent
        .reply(
            Message::user().with_text(prompt),
            session_config(session),
            Some(CancellationToken::new()),
        )
        .await?;
    drain(&mut stream).await
}

async fn drain(stream: &mut futures::stream::BoxStream<'_, Result<AgentEvent>>) -> Result<String> {
    let mut shown = Vec::new();
    tokio::time::timeout(Duration::from_secs(30), async {
        while let Some(event) = stream.next().await {
            if let AgentEvent::Message(message) = event? {
                shown.push(message.as_concat_text());
            }
        }
        anyhow::Ok(())
    })
    .await??;
    Ok(shown.join("\n"))
}

/// An OpenAI-compatible model names its calls `functions.<tool>:<n>` and
/// streams unsigned reasoning; the next turn goes to an Anthropic model.
#[tokio::test]
async fn openai_compatible_history_reaches_an_anthropic_model_in_both_engines() -> Result<()> {
    for state_machine in [None, Some("1")] {
        let _guard = env_lock::lock_env([("KAJI_STATE_MACHINE", state_machine)]);
        let engine = format!("engine={state_machine:?}");
        let first = SwitchProvider::new(
            "scripted-openai-compatible",
            None,
            [
                Answer::Message(
                    add_call("functions.calculator__add:0", 2).with_thinking("add two", ""),
                ),
                text("two added"),
            ],
            text("unexpected"),
        );
        let second = SwitchProvider::new(
            "scripted-anthropic",
            Some(Wire::Anthropic),
            [],
            text("answered by the second model"),
        );
        let session = new_session(KajiMode::Auto, first.clone(), "first-model").await?;

        turn(&session, "add two").await?;
        assert_eq!(session.calculator.total(), 2, "{engine}");
        session
            .agent
            .update_provider(
                second.clone(),
                ModelConfig::new("second-model"),
                &session.session_id,
            )
            .await?;
        let shown = turn(&session, "and now?").await?;

        assert_eq!(second.violations(), Vec::<String>::new(), "{engine}");
        assert!(
            shown.contains("answered by the second model"),
            "{engine}: {shown}"
        );
        assert_eq!(second.models(), vec!["second-model"], "{engine}");
    }
    Ok(())
}

/// An Anthropic model leaves signed and redacted thinking and `toolu_` ids;
/// the session is resumed on an OpenAI-compatible model.
#[tokio::test]
async fn anthropic_history_reaches_an_openai_model_after_resume_in_both_engines() -> Result<()> {
    for state_machine in [None, Some("1")] {
        let _guard = env_lock::lock_env([("KAJI_STATE_MACHINE", state_machine)]);
        let engine = format!("engine={state_machine:?}");
        let first = SwitchProvider::new(
            "scripted-anthropic",
            Some(Wire::Anthropic),
            [
                Answer::Message(
                    Message::assistant()
                        .with_thinking("plan the addition", ANTHROPIC_SIGNATURE)
                        .with_redacted_thinking("opaque")
                        .with_text("adding")
                        .with_content(
                            add_call("toolu_01AbC", 3)
                                .content
                                .into_iter()
                                .next()
                                .unwrap(),
                        ),
                ),
                text("three added"),
            ],
            text("unexpected"),
        );
        let second = SwitchProvider::new(
            "scripted-openai",
            Some(Wire::OpenAiChat),
            [],
            text("answered after resume"),
        );
        let session = new_session(KajiMode::Auto, first.clone(), "first-model").await?;
        turn(&session, "add three").await?;
        assert_eq!(first.violations(), Vec::<String>::new(), "{engine}");
        assert_eq!(session.calculator.total(), 3, "{engine}");

        let resumed = agent_on(
            session.root.clone(),
            Some(session.session_id.clone()),
            KajiMode::Auto,
            second.clone(),
            ModelConfig::new("second-model"),
        )
        .await?;
        let shown = turn(&resumed, "and now?").await?;

        assert_eq!(second.violations(), Vec::<String>::new(), "{engine}");
        assert!(shown.contains("answered after resume"), "{engine}: {shown}");
    }
    Ok(())
}

/// A Gemini thought signature rides on the thinking block exactly as an
/// Anthropic signature does, and nothing records which provider issued it:
/// after a switch it is sent to Anthropic, which cannot verify it.
#[tokio::test]
#[ignore = "design: thinking blocks carry no provenance; a foreign signature reaches Anthropic"]
async fn a_foreign_thinking_signature_never_reaches_anthropic_in_both_engines() -> Result<()> {
    for state_machine in [None, Some("1")] {
        let _guard = env_lock::lock_env([("KAJI_STATE_MACHINE", state_machine)]);
        let engine = format!("engine={state_machine:?}");
        let first = SwitchProvider::new(
            "scripted-google",
            None,
            [Answer::Message(
                Message::assistant()
                    .with_thinking("gemini reasoning", "gemini-thought-signature")
                    .with_text("done on gemini"),
            )],
            text("unexpected"),
        );
        let second = SwitchProvider::new(
            "scripted-anthropic",
            Some(Wire::Anthropic),
            [],
            text("answered by anthropic"),
        );
        let session = new_session(KajiMode::Auto, first, "gemini-model").await?;
        turn(&session, "think").await?;
        session
            .agent
            .update_provider(
                second.clone(),
                ModelConfig::new("anthropic-model"),
                &session.session_id,
            )
            .await?;
        turn(&session, "and now?").await?;

        assert_eq!(second.violations(), Vec::<String>::new(), "{engine}");
    }
    Ok(())
}

/// The first model reported a 50k-token context; the second only holds 16k.
/// The next turn compacts on the second model first, then answers.
#[tokio::test]
async fn a_smaller_window_compacts_before_the_next_call_in_both_engines() -> Result<()> {
    for state_machine in [None, Some("1")] {
        let _guard = env_lock::lock_env([("KAJI_STATE_MACHINE", state_machine)]);
        let engine = format!("engine={state_machine:?}");
        let large = SwitchProvider::with_usage(
            "large",
            None,
            [text("long answer")],
            text("unexpected"),
            50_000,
        );
        let small = SwitchProvider::new("small", None, [], text("answered in a small window"));
        let session = new_session(KajiMode::Auto, large, "large-model").await?;
        turn(&session, "a long exchange").await?;
        session
            .agent
            .update_provider(
                small.clone(),
                ModelConfig::new("small-model").with_context_limit(Some(16_000)),
                &session.session_id,
            )
            .await?;

        let shown = turn(&session, "go on").await?;

        assert_eq!(small.compactions(), 1, "{engine}");
        assert!(
            shown.contains("answered in a small window"),
            "{engine}: {shown}"
        );
    }
    Ok(())
}

/// A second model that refuses every request as too long: the turn ends on
/// an explanation within a bounded number of calls, and switching back
/// leaves a working session.
#[tokio::test]
async fn a_window_too_small_even_for_compaction_ends_the_turn_in_both_engines() -> Result<()> {
    for state_machine in [None, Some("1")] {
        let _guard = env_lock::lock_env([("KAJI_STATE_MACHINE", state_machine)]);
        let engine = format!("engine={state_machine:?}");
        let large = SwitchProvider::with_usage(
            "large",
            None,
            [text("long answer")],
            text("back on the large model"),
            50_000,
        );
        let tiny = SwitchProvider::new("tiny", None, [], Answer::ContextTooLong);
        let session = new_session(KajiMode::Auto, large.clone(), "large-model").await?;
        turn(&session, "a long exchange").await?;
        session
            .agent
            .update_provider(
                tiny.clone(),
                ModelConfig::new("tiny-model").with_context_limit(Some(1_000)),
                &session.session_id,
            )
            .await?;

        let shown = turn(&session, "go on").await?;

        assert!(
            tiny.calls() > 0 && tiny.calls() <= 12,
            "{engine}: {} calls",
            tiny.calls()
        );
        assert!(
            !shown.trim().is_empty(),
            "{engine}: the turn says why it stopped"
        );
        session
            .agent
            .update_provider(
                large.clone(),
                ModelConfig::new("large-model"),
                &session.session_id,
            )
            .await?;
        let shown = turn(&session, "again").await?;
        assert!(
            shown.contains("back on the large model"),
            "{engine}: {shown}"
        );
    }
    Ok(())
}

/// A provider kaji does not know: the switch fails, the agent and the saved
/// session stay on the current model, and the next turn uses it.
#[tokio::test]
async fn a_switch_to_an_unknown_provider_keeps_the_session_working_in_both_engines() -> Result<()> {
    for state_machine in [None, Some("1")] {
        let _guard = env_lock::lock_env([("KAJI_STATE_MACHINE", state_machine)]);
        let engine = format!("engine={state_machine:?}");
        let current = SwitchProvider::new("current", None, [], text("still the current model"));
        let session = new_session(KajiMode::Auto, current.clone(), "current-model").await?;

        let switched = session
            .agent
            .recreate_provider_for_session(
                &session.session_id,
                "no-such-provider",
                ModelConfig::new("no-such-model"),
            )
            .await;

        assert!(switched.is_err(), "{engine}");
        assert_eq!(
            session.agent.provider().await?.get_name(),
            "current",
            "{engine}"
        );
        let saved = session
            .agent
            .config
            .session_manager
            .get_session(&session.session_id, false)
            .await?;
        assert_eq!(saved.provider_name.as_deref(), Some("current"), "{engine}");
        assert_eq!(
            saved.model_config.map(|config| config.model_name),
            Some("current-model".to_string()),
            "{engine}"
        );
        let shown = turn(&session, "hello").await?;
        assert!(
            shown.contains("still the current model"),
            "{engine}: {shown}"
        );
        assert_eq!(current.models(), vec!["current-model"], "{engine}");
    }
    Ok(())
}

/// A switch (from ACP, which accepts it while a prompt runs) made while a tool
/// call waits for approval: the running turn finishes on the model it started
/// with, and the next turn uses the new one. Never the new provider with the
/// old model's settings.
#[tokio::test]
async fn a_switch_during_a_pending_approval_applies_from_the_next_turn_in_both_engines(
) -> Result<()> {
    for state_machine in [None, Some("1")] {
        let _guard = env_lock::lock_env([("KAJI_STATE_MACHINE", state_machine)]);
        let engine = format!("engine={state_machine:?}");
        let first = SwitchProvider::new(
            "first",
            None,
            [
                Answer::Message(add_call("first-call", 4)),
                text("turn finished on first"),
            ],
            text("unexpected"),
        );
        let second = SwitchProvider::new("second", None, [], text("next turn on second"));
        let session = new_session(KajiMode::Approve, first.clone(), "first-model").await?;

        let mut stream = session
            .agent
            .reply(
                Message::user().with_text("add four"),
                session_config(&session),
                Some(CancellationToken::new()),
            )
            .await?;
        let id =
            tokio::time::timeout(Duration::from_secs(10), next_confirmation(&mut stream)).await??;
        session
            .agent
            .update_provider(
                second.clone(),
                ModelConfig::new("second-model"),
                &session.session_id,
            )
            .await?;
        session
            .agent
            .handle_confirmation(
                id,
                PermissionConfirmation {
                    principal_type: PrincipalType::Tool,
                    permission: Permission::AllowOnce,
                },
            )
            .await;
        let shown = drain(&mut stream).await?;
        drop(stream);

        assert_eq!(session.calculator.total(), 4, "{engine}");
        assert!(
            shown.contains("turn finished on first"),
            "{engine}: {shown}"
        );
        assert_eq!(
            first.models(),
            vec!["first-model", "first-model"],
            "{engine}"
        );
        assert_eq!(second.models(), Vec::<String>::new(), "{engine}");

        let shown = turn(&session, "next").await?;
        assert!(shown.contains("next turn on second"), "{engine}: {shown}");
        assert_eq!(second.models(), vec!["second-model"], "{engine}");
    }
    Ok(())
}

/// The anthropic wire's own checks, on the shapes a switch produces, so a
/// regression in the formatter shows here and not only through a loop.
#[test]
fn foreign_tool_ids_are_accepted_by_the_anthropic_wire() {
    let ids = ["functions.calculator__add:0", "", "call_abc", "toolu_01AbC"];
    let mut history = vec![Message::user().with_text("start")];
    for id in ids {
        history.push(add_call(id, 1));
        history.push(Message::user().with_tool_response(
            id,
            Ok(rmcp::model::CallToolResult::success(vec![
                rmcp::model::ContentBlock::text("1"),
            ])),
        ));
    }
    history.push(Message::user().with_text("end"));

    let violations = wire_violations(Wire::Anthropic, &ModelConfig::new("m"), &history, &[]);

    assert_eq!(violations, Vec::<String>::new());
    let request = anthropic::create_request(
        anthropic::ANTHROPIC_PROVIDER_NAME,
        &ModelConfig::new("m"),
        "system",
        &history,
        &[],
        anthropic::AnthropicFormatOptions::default(),
    )
    .unwrap();
    let ids: HashMap<String, usize> = array(&request["messages"])
        .iter()
        .flat_map(|message| array(&message["content"]))
        .filter(|content| content["type"] == "tool_use")
        .map(|content| (content["id"].as_str().unwrap_or_default().to_string(), 1))
        .collect();
    assert_eq!(ids.len(), 4, "every call keeps an id of its own: {ids:?}");
    assert!(ids.contains_key("toolu_01AbC") && ids.contains_key("call_abc"));
}
