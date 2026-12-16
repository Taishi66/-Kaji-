//! Shared fixtures of the model cascade suites: a provider that answers by
//! a script and records the model, system prompt, messages and tools of
//! every call, and an agent with the developer extension that talks to it.
//! Only APIs that predate the cascade are used here, so the off-path suite
//! also runs on the commit before it.

#![allow(dead_code)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::StreamExt;
use kaji::agents::{Agent, AgentConfig, AgentEvent, ExtensionConfig, KajiPlatform, SessionConfig};
use kaji::config::permission::PermissionManager;
use kaji::config::KajiMode;
use kaji::conversation::message::{Message, MessageContent};
use kaji::providers::base::{stream_from_single_message, MessageStream, Provider};
use kaji::session::session_manager::SessionType;
use kaji::session::SessionManager;
use kaji_providers::conversation::token_usage::{ProviderUsage, Usage};
use kaji_providers::errors::ProviderError;
use kaji_providers::model::ModelConfig;
use rmcp::model::{CallToolRequestParams, Tool};
use rmcp::object;
use tempfile::TempDir;

pub const PROVIDER: &str = "cascade-fixture";
pub const STRONG: &str = "strong-model";
pub const FAST: &str = "fast-model";

#[derive(Clone, Copy, Debug)]
pub enum Step {
    /// A `shell` call.
    Shell(&'static str),
    /// A `shell` call after a reasoning block.
    ThinkShell(&'static str),
    /// A plain answer: ends the turn.
    Done,
    /// The request does not fit the model's context window.
    Overflow,
    /// A call of the recipe's final output tool.
    FinalOutput,
}

/// What one model call received.
#[derive(Clone, Debug)]
pub struct Call {
    pub model: String,
    pub config: serde_json::Value,
    pub system: String,
    pub messages: Vec<Message>,
    pub tools: Vec<Tool>,
}

impl Call {
    /// The request as the provider received it, model aside: system prompt,
    /// messages (role and content) and a digest of the tools.
    pub fn request_text(&self) -> String {
        let messages: Vec<_> = self
            .messages
            .iter()
            .map(|message| serde_json::json!({ "role": message.role, "content": message.content }))
            .collect();
        format!(
            "system: {}\nmessages: {}\ntools: {}\n",
            self.system,
            serde_json::to_string(&messages).unwrap(),
            kaji::replay::hashing::request_hash("", &[], &self.tools),
        )
    }
}

/// Answers its n-th call with the n-th step, then with plain text. Reports
/// usage under the model it was called with, as real providers do, with
/// token counts that grow with the request.
pub struct CascadeScriptedProvider {
    steps: Vec<Step>,
    calls: AtomicUsize,
    pub seen: Arc<Mutex<Vec<Call>>>,
    rejects: Option<Rejection>,
    windows: Option<Windows>,
}

/// The context window the provider reports for a model; `None` when it
/// cannot tell.
pub type Windows = fn(&str) -> Option<usize>;

/// A model the provider refuses, and the error it answers with. A refused
/// call is recorded and uses no step of the script.
pub type Rejection = (&'static str, fn() -> ProviderError);

impl CascadeScriptedProvider {
    pub fn new(steps: Vec<Step>) -> Self {
        Self {
            steps,
            calls: AtomicUsize::new(0),
            seen: Arc::default(),
            rejects: None,
            windows: None,
        }
    }

    pub fn with_windows(mut self, windows: Option<Windows>) -> Self {
        self.windows = windows;
        self
    }

    pub fn rejecting(mut self, rejection: Option<Rejection>) -> Self {
        self.rejects = rejection;
        self
    }
}

fn request_tokens(system: &str, messages: &[Message]) -> i32 {
    let text: usize = system.len()
        + messages
            .iter()
            .map(|message| serde_json::to_string(&message.content).unwrap().len())
            .sum::<usize>();
    i32::try_from(text / 4).unwrap()
}

#[async_trait::async_trait]
impl Provider for CascadeScriptedProvider {
    fn get_name(&self) -> &str {
        PROVIDER
    }

    async fn get_context_limit(&self, model: &ModelConfig) -> Result<usize, ProviderError> {
        match self.windows {
            None => Ok(model.context_limit()),
            Some(windows) => windows(&model.model_name)
                .ok_or_else(|| ProviderError::ExecutionError("window not known".into())),
        }
    }

    async fn stream(
        &self,
        model: &ModelConfig,
        system: &str,
        messages: &[Message],
        tools: &[Tool],
    ) -> Result<MessageStream, ProviderError> {
        if tools.is_empty() {
            return Ok(stream_from_single_message(
                Message::assistant().with_text("cascade"),
                ProviderUsage::new("naming".into(), Usage::new(Some(1), Some(1), Some(2))),
            ));
        }
        self.seen.lock().unwrap().push(Call {
            model: model.model_name.clone(),
            config: serde_json::to_value(model).unwrap(),
            system: system.to_string(),
            messages: messages.to_vec(),
            tools: tools.to_vec(),
        });
        if let Some((rejected, error)) = self.rejects {
            if model.model_name == rejected {
                return Err(error());
            }
        }
        let index = self.calls.fetch_add(1, Ordering::SeqCst);
        let input = request_tokens(system, messages);
        let usage = ProviderUsage::new(
            model.model_name.clone(),
            Usage::new(Some(input), Some(20), Some(input + 20)),
        );
        let shell = |command: &str| {
            Ok(CallToolRequestParams::new("shell")
                .with_arguments(object!({ "command": command.to_string() })))
        };
        let message = match self.steps.get(index).copied().unwrap_or(Step::Done) {
            Step::Done => Message::assistant().with_text("done"),
            Step::Shell(command) => {
                Message::assistant().with_tool_request(format!("call-{index}"), shell(command))
            }
            Step::ThinkShell(command) => Message::assistant()
                .with_thinking(format!("thinking on {}", model.model_name), "sig-{index}")
                .with_tool_request(format!("call-{index}"), shell(command)),
            Step::FinalOutput => Message::assistant().with_tool_request(
                format!("call-{index}"),
                Ok(CallToolRequestParams::new("recipe__final_output")
                    .with_arguments(object!({ "result": "done" }))),
            ),
            Step::Overflow => {
                return Err(ProviderError::ContextLengthExceeded(
                    "prompt is too long".to_string(),
                ))
            }
        };
        Ok(stream_from_single_message(message, usage))
    }
}

pub fn developer() -> ExtensionConfig {
    ExtensionConfig::Platform {
        name: "developer".into(),
        description: String::new(),
        display_name: None,
        bundled: None,
        available_tools: Vec::new(),
    }
}

pub struct Harness {
    pub root: TempDir,
    pub sessions: Arc<SessionManager>,
    pub session_id: String,
    pub agent: Agent,
    pub seen: Arc<Mutex<Vec<Call>>>,
}

pub struct HarnessOptions {
    pub session_type: SessionType,
    pub configure: Box<dyn FnOnce(&PermissionManager)>,
    pub agent_config: Box<dyn FnOnce(AgentConfig) -> AgentConfig>,
    pub rejects: Option<Rejection>,
    pub windows: Option<Windows>,
}

impl Default for HarnessOptions {
    fn default() -> Self {
        Self {
            session_type: SessionType::User,
            configure: Box::new(|_| {}),
            agent_config: Box::new(|config| config),
            rejects: None,
            windows: None,
        }
    }
}

impl Harness {
    pub async fn new(steps: Vec<Step>) -> Self {
        Self::with(steps, HarnessOptions::default()).await
    }

    pub async fn with(steps: Vec<Step>, options: HarnessOptions) -> Self {
        let root = TempDir::new().unwrap();
        let sessions = Arc::new(SessionManager::new(root.path().join("sessions")));
        let workspace = root.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let session = sessions
            .create_session(
                workspace,
                "cascade".into(),
                options.session_type,
                KajiMode::Auto,
            )
            .await
            .unwrap();
        let permissions = Arc::new(PermissionManager::new(root.path().join("permissions")));
        (options.configure)(&permissions);
        let mut config = AgentConfig::new(
            sessions.clone(),
            permissions,
            None,
            KajiMode::Auto,
            true,
            KajiPlatform::KajiCli,
        );
        config.use_login_shell_path = Some(false);
        let agent = Agent::with_config((options.agent_config)(config));
        let provider = Arc::new(
            CascadeScriptedProvider::new(steps)
                .rejecting(options.rejects)
                .with_windows(options.windows),
        );
        let seen = Arc::clone(&provider.seen);
        agent
            .update_provider(provider, ModelConfig::new(STRONG), &session.id)
            .await
            .unwrap();
        agent.add_extension(developer(), &session.id).await.unwrap();
        Self {
            root,
            sessions,
            session_id: session.id,
            agent,
            seen,
        }
    }

    /// `text` without what differs from one run to the next: the temporary
    /// root, the session id and dates.
    pub fn normalize(&self, text: &str) -> String {
        let root = self.root.path().to_string_lossy().to_string();
        let text = text
            .replace(&root, "<root>")
            .replace(&self.session_id, "<session>");
        let dates = regex::Regex::new(
            r"\d{4}-\d{2}-\d{2}([ T]\d{2}:\d{2}(:\d{2}(\.\d+)?)?( ?([+-]\d{2}:?\d{2}|Z))?)?",
        )
        .unwrap();
        dates.replace_all(&text, "<date>").to_string()
    }

    /// Every request, normalized, model aside.
    pub fn requests(&self) -> Vec<String> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .map(|call| self.normalize(&call.request_text()))
            .collect()
    }

    pub fn workspace(&self) -> std::path::PathBuf {
        self.root.path().join("workspace")
    }

    /// Runs one user turn and returns the events' messages.
    pub async fn turn(&self, text: &str) -> Vec<Message> {
        let stream = self
            .agent
            .reply(
                Message::user().with_text(text),
                SessionConfig {
                    id: self.session_id.clone(),
                    schedule_id: None,
                    max_turns: Some(20),
                    retry_config: None,
                },
                None,
            )
            .await
            .unwrap();
        tokio::pin!(stream);
        let mut messages = Vec::new();
        tokio::time::timeout(Duration::from_secs(60), async {
            while let Some(event) = stream.next().await {
                if let AgentEvent::Message(message) = event.unwrap() {
                    messages.push(message);
                }
            }
        })
        .await
        .expect("the turn finishes");
        messages
    }

    pub fn models(&self) -> Vec<String> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .map(|call| call.model.clone())
            .collect()
    }

    pub async fn event_kinds(&self) -> Vec<String> {
        self.sessions
            .session_events(&self.session_id)
            .await
            .unwrap()
            .into_iter()
            .map(|event| event.kind)
            .collect()
    }

    /// `(model, request_hash)` of every recorded `llm_request`.
    pub async fn llm_requests(&self) -> Vec<(String, String)> {
        self.sessions
            .session_events(&self.session_id)
            .await
            .unwrap()
            .into_iter()
            .filter(|event| event.kind == "llm_request")
            .map(|event| {
                let payload: serde_json::Value = serde_json::from_str(&event.payload_json).unwrap();
                (
                    payload["model"].as_str().unwrap_or_default().to_string(),
                    payload["request_hash"].as_str().unwrap().to_string(),
                )
            })
            .collect()
    }

    /// Tool response texts of the session, in conversation order.
    pub async fn tool_texts(&self) -> Vec<String> {
        let session = self
            .sessions
            .get_session(&self.session_id, true)
            .await
            .unwrap();
        session
            .conversation
            .unwrap()
            .messages()
            .iter()
            .flat_map(|message| message.content.iter())
            .filter_map(|content| match content {
                MessageContent::ToolResponse(response) => Some(match &response.tool_result {
                    Ok(result) => result
                        .content
                        .iter()
                        .filter_map(|content| content.as_text().map(|text| text.text.clone()))
                        .collect::<Vec<_>>()
                        .join("\n"),
                    Err(error) => error.to_string(),
                }),
                _ => None,
            })
            .collect()
    }

    /// The model each persisted assistant message says it was asked of.
    pub async fn requested_models(&self, session_id: &str) -> Vec<Option<String>> {
        let session = self.sessions.get_session(session_id, true).await.unwrap();
        session
            .conversation
            .unwrap()
            .messages()
            .iter()
            .filter(|message| message.role == rmcp::model::Role::Assistant)
            .map(|message| {
                message
                    .metadata
                    .inference
                    .as_ref()
                    .map(|inference| inference.requested_model.clone())
            })
            .collect()
    }
}

/// Locks the environment the suites depend on, for one engine.
pub fn cascade_env<'a>(
    engine: Option<&'a str>,
    cascade: Option<&'a str>,
    memory: &'a TempDir,
) -> env_lock::EnvGuard<'a> {
    cascade_env_with(engine, cascade, memory, &[])
}

/// [`cascade_env`] with more variables set or cleared.
pub fn cascade_env_with<'a>(
    engine: Option<&'a str>,
    cascade: Option<&'a str>,
    memory: &'a TempDir,
    more: &[(&'a str, Option<&'a str>)],
) -> env_lock::EnvGuard<'a> {
    let mut variables = vec![
        ("KAJI_STATE_MACHINE", engine),
        ("KAJI_CASCADE", cascade),
        ("KAJI_CASCADE_FAST_MODEL", Some(FAST)),
        ("KAJI_FAST_MODEL", None),
        ("KAJI_TOOLSHIM", None),
        ("KAJI_MEMORY_DIR", Some(memory.path().to_str().unwrap())),
        ("KAJI_SHELL_SANDBOX", None),
        ("KAJI_THINKING_EFFORT", None),
    ];
    variables.retain(|(name, _)| more.iter().all(|(other, _)| other != name));
    variables.extend_from_slice(more);
    env_lock::lock_env(variables)
}
