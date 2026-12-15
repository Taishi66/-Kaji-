//! Shared fixtures of the `background_process_*` suites: an agent with the
//! developer extension, driven by a provider that plays a fixed list of tool
//! calls, and process-group probes.

#![allow(dead_code)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::StreamExt;
use kaji::agents::{Agent, AgentConfig, ExtensionConfig, KajiPlatform, SessionConfig};
use kaji::config::permission::PermissionManager;
use kaji::config::KajiMode;
use kaji::conversation::message::{Message, MessageContent};
use kaji::providers::base::{stream_from_single_message, MessageStream, Provider};
use kaji::session::session_manager::SessionType;
use kaji::session::SessionManager;
use kaji_providers::conversation::token_usage::{ProviderUsage, Usage};
use kaji_providers::errors::ProviderError;
use kaji_providers::model::ModelConfig;
use rmcp::model::{CallToolRequestParams, CallToolResult, JsonObject, Tool};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

pub struct Step {
    pub tool: &'static str,
    pub arguments: JsonObject,
    /// Slept before the call is handed to the model, so a running process
    /// produces output in between.
    pub delay: Duration,
}

pub fn step(tool: &'static str, arguments: JsonObject) -> Step {
    Step {
        tool,
        arguments,
        delay: Duration::ZERO,
    }
}

/// Ends the current turn with a plain answer; the next turn resumes the list.
pub fn done() -> Step {
    step("", JsonObject::new())
}

pub fn delayed(tool: &'static str, arguments: JsonObject, delay: Duration) -> Step {
    Step {
        tool,
        arguments,
        delay,
    }
}

/// Answers its n-th call with the n-th step, then with plain text. Keeps
/// the turn-context block each call received.
pub struct ScriptedProvider {
    steps: Vec<Step>,
    calls: AtomicUsize,
    pub seen: Arc<Mutex<Vec<String>>>,
}

impl ScriptedProvider {
    pub fn new(steps: Vec<Step>) -> Self {
        Self {
            steps,
            calls: AtomicUsize::new(0),
            seen: Arc::default(),
        }
    }
}

/// The newest turn-context block among `messages`, empty when there is none.
/// Matched on its tag: the block may be merged into a neighbouring message
/// on its way to the provider.
pub fn latest_turn_context(messages: &[Message]) -> String {
    let text = messages
        .iter()
        .map(Message::as_concat_text)
        .collect::<Vec<_>>()
        .join("\n");
    let Some(start) = text.rfind("<turn-context>") else {
        return String::new();
    };
    let block = text.get(start..).unwrap_or_default();
    let end = block
        .find("</turn-context>")
        .map_or(block.len(), |end| end + "</turn-context>".len());
    block.get(..end).unwrap_or_default().to_string()
}

#[async_trait::async_trait]
impl Provider for ScriptedProvider {
    fn get_name(&self) -> &str {
        "background-process-fixture"
    }

    async fn stream(
        &self,
        _model: &ModelConfig,
        _system: &str,
        messages: &[Message],
        tools: &[Tool],
    ) -> Result<MessageStream, ProviderError> {
        let usage = ProviderUsage::new("fixture".into(), Usage::new(Some(10), Some(5), Some(15)));
        // Session naming calls without tools, concurrently with the loop:
        // it must not take one of the loop's steps.
        if tools.is_empty() {
            return Ok(stream_from_single_message(
                Message::assistant().with_text("background processes"),
                usage,
            ));
        }
        let index = self.calls.fetch_add(1, Ordering::SeqCst);
        self.seen
            .lock()
            .unwrap()
            .push(latest_turn_context(messages));
        let message = match self.steps.get(index) {
            Some(step) if step.tool.is_empty() => Message::assistant().with_text("done"),
            Some(step) => {
                tokio::time::sleep(step.delay).await;
                Message::assistant().with_tool_request(
                    format!("call-{index}"),
                    Ok(CallToolRequestParams::new(step.tool)
                        .with_arguments(step.arguments.clone())),
                )
            }
            None => Message::assistant().with_text("done"),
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
    pub permissions: Arc<PermissionManager>,
    pub workspace: PathBuf,
    pub session_id: String,
    pub agent: Agent,
    /// Turn-context block each model call received, in call order.
    pub seen: Arc<Mutex<Vec<String>>>,
}

impl Harness {
    pub async fn new(mode: KajiMode, steps: Vec<Step>) -> Self {
        Self::with_permissions(mode, steps, |_| {}).await
    }

    pub async fn with_permissions(
        mode: KajiMode,
        steps: Vec<Step>,
        configure: impl FnOnce(&PermissionManager),
    ) -> Self {
        let root = TempDir::new().unwrap();
        let sessions = Arc::new(SessionManager::new(root.path().join("sessions")));
        let workspace = root.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let session = sessions
            .create_session(
                workspace.clone(),
                "background processes".into(),
                SessionType::User,
                mode,
            )
            .await
            .unwrap();
        let permissions = Arc::new(PermissionManager::new(root.path().join("permissions")));
        configure(&permissions);
        let mut config = AgentConfig::new(
            sessions.clone(),
            permissions.clone(),
            None,
            mode,
            true,
            KajiPlatform::KajiCli,
        );
        config.use_login_shell_path = Some(false);
        let agent = Agent::with_config(config);
        let provider = Arc::new(ScriptedProvider::new(steps));
        let seen = Arc::clone(&provider.seen);
        agent
            .update_provider(provider, ModelConfig::new("fixture"), &session.id)
            .await
            .unwrap();
        agent.add_extension(developer(), &session.id).await.unwrap();
        Self {
            root,
            sessions,
            permissions,
            workspace,
            session_id: session.id,
            agent,
            seen,
        }
    }

    pub async fn turn(&self, text: &str, cancel: Option<CancellationToken>) {
        let stream = self
            .agent
            .reply(
                Message::user().with_text(text),
                SessionConfig {
                    id: self.session_id.clone(),
                    schedule_id: None,
                    max_turns: Some(10),
                    retry_config: None,
                },
                cancel,
            )
            .await
            .unwrap();
        tokio::pin!(stream);
        tokio::time::timeout(Duration::from_secs(60), async {
            while let Some(event) = stream.next().await {
                event.unwrap();
            }
        })
        .await
        .expect("the turn finishes");
    }

    /// Tool response texts of the session, in conversation order.
    pub async fn tool_texts(&self) -> Vec<String> {
        conversation_tool_texts(&self.sessions, &self.session_id).await
    }
}

pub async fn conversation_tool_texts(sessions: &SessionManager, session_id: &str) -> Vec<String> {
    let session = sessions.get_session(session_id, true).await.unwrap();
    let conversation = session
        .conversation
        .expect("the session has a conversation");
    conversation
        .messages()
        .iter()
        .flat_map(|message| message.content.iter())
        .filter_map(|content| match content {
            MessageContent::ToolResponse(response) => Some(match &response.tool_result {
                Ok(result) => result_text(result),
                Err(error) => error.to_string(),
            }),
            _ => None,
        })
        .collect()
}

pub fn result_text(result: &CallToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|content| content.as_text().map(|text| text.text.clone()))
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn engine_env<'a>(engine: Option<&'a str>, memory: &'a TempDir) -> env_lock::EnvGuard<'a> {
    env_lock::lock_env([
        ("KAJI_STATE_MACHINE", engine),
        ("KAJI_MEMORY_DIR", Some(memory.path().to_str().unwrap())),
        ("KAJI_SHELL_SANDBOX", None),
        ("KAJI_MAX_BACKGROUND_PROCESSES", None),
    ])
}

/// The process group id, read from a `[pN state · pid N · …]` header.
pub fn pid_in(text: &str) -> u32 {
    let start = text.find("pid ").expect("a pid in the header") + 4;
    text.get(start..)
        .unwrap()
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>()
        .parse()
        .unwrap()
}

pub fn group_alive(pgid: u32) -> bool {
    let pgid = i32::try_from(pgid).unwrap();
    if unsafe { libc::kill(-pgid, 0) } == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

pub async fn group_gone_within(pgid: u32, timeout: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline {
        if !group_alive(pgid) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    !group_alive(pgid)
}

/// Processes in the group, leader included.
pub fn group_members(pgid: u32) -> usize {
    let output = std::process::Command::new("pgrep")
        .args(["-g", &pgid.to_string()])
        .output()
        .expect("pgrep runs");
    String::from_utf8_lossy(&output.stdout).lines().count()
}

pub fn kill_group(pgid: u32) {
    if let Ok(pgid) = i32::try_from(pgid) {
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
        }
    }
}

/// Calls the developer `shell` tool with JSON arguments, as a model would.
pub async fn shell_call(
    tool: &kaji::agents::platform_extensions::developer::shell::ShellTool,
    arguments: serde_json::Value,
    working_dir: Option<&std::path::Path>,
) -> CallToolResult {
    tool.shell_with_cwd(
        serde_json::from_value(arguments).unwrap(),
        working_dir,
        Some("session"),
        CancellationToken::new(),
    )
    .await
}

/// Calls the developer `process` tool with JSON arguments, as a model would.
pub async fn process_call(
    tool: &kaji::agents::platform_extensions::developer::shell::ShellTool,
    arguments: serde_json::Value,
) -> CallToolResult {
    let params = serde_json::from_value(arguments).expect("process arguments the tool accepts");
    tool.process(params, Some("session")).await
}

/// Pids of the lifeline guard watching process group `pgid`.
pub fn guard_pids(pgid: u32) -> Vec<u32> {
    let output = std::process::Command::new("pgrep")
        .args(["-f", &format!("kaji-process-guard {pgid}$")])
        .output()
        .expect("pgrep runs");
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.trim().parse().ok())
        .collect()
}

pub async fn guard_gone_within(pgid: u32, timeout: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline {
        if guard_pids(pgid).is_empty() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    guard_pids(pgid).is_empty()
}

/// Payloads of the session's events of one kind, with their turn.
pub async fn events_of(
    sessions: &SessionManager,
    session_id: &str,
    kind: &str,
) -> Vec<(i64, String)> {
    sessions
        .session_events(session_id)
        .await
        .unwrap()
        .into_iter()
        .filter(|event| event.kind == kind)
        .map(|event| (event.turn_seq, event.payload_json))
        .collect()
}
