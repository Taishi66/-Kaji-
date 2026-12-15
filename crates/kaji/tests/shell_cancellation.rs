#![cfg(unix)]

kaji_test_support::isolated_home!();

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
use kaji_providers::conversation::token_usage::ProviderUsage;
use kaji_providers::errors::ProviderError;
use kaji_providers::model::ModelConfig;
use rmcp::model::{CallToolRequestParams, Tool};
use rmcp::object;
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

const CALL_ID: &str = "slow-shell";
const SLOW_COMMAND: &str = "echo $$ > slow.pid; echo started; exec sleep 30";

struct SlowShellProvider {
    calls: AtomicUsize,
    seen: Mutex<Vec<Message>>,
}

#[async_trait::async_trait]
impl Provider for SlowShellProvider {
    fn get_name(&self) -> &str {
        "shell-cancellation-fixture"
    }

    async fn stream(
        &self,
        _model: &ModelConfig,
        _system: &str,
        messages: &[Message],
        _tools: &[Tool],
    ) -> Result<MessageStream, ProviderError> {
        let message = if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            Message::assistant().with_tool_request(
                CALL_ID,
                Ok(CallToolRequestParams::new("shell")
                    .with_arguments(object!({ "command": SLOW_COMMAND }))),
            )
        } else {
            *self.seen.lock().unwrap() = messages.to_vec();
            Message::assistant().with_text("done")
        };
        Ok(stream_from_single_message(
            message,
            ProviderUsage::new("fixture".into(), Default::default()),
        ))
    }
}

fn tool_response_text(messages: &[Message]) -> Option<String> {
    messages.iter().find_map(|message| {
        message.content.iter().find_map(|content| {
            let MessageContent::ToolResponse(response) = content else {
                return None;
            };
            if response.id != CALL_ID {
                return None;
            }
            let result = match &response.tool_result {
                Ok(result) => result,
                Err(error) => return Some(error.to_string()),
            };
            Some(
                result
                    .content
                    .iter()
                    .filter_map(|content| content.as_text().map(|text| text.text.clone()))
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
        })
    })
}

async fn drain(agent: &Agent, session_id: &str, text: &str, cancel: Option<CancellationToken>) {
    let cancel_on_output = cancel.clone();
    let stream = agent
        .reply(
            Message::user().with_text(text),
            SessionConfig {
                id: session_id.to_string(),
                schedule_id: None,
                max_turns: Some(3),
                retry_config: None,
            },
            cancel,
        )
        .await
        .unwrap();
    tokio::pin!(stream);
    tokio::time::timeout(Duration::from_secs(20), async {
        while let Some(event) = stream.next().await {
            if let (AgentEvent::McpNotification((id, _)), Some(cancel)) =
                (event.unwrap(), &cancel_on_output)
            {
                if id == CALL_ID {
                    cancel.cancel();
                }
            }
        }
    })
    .await
    .expect("the cancelled shell must not run to completion");
}

async fn assert_cancelled_shell_is_reported_as_interrupted(engine: Option<&str>) {
    let root = TempDir::new().unwrap();
    let memory = root.path().join("memory");
    let _guard = env_lock::lock_env([
        ("KAJI_STATE_MACHINE", engine),
        ("KAJI_MEMORY_DIR", Some(memory.to_str().unwrap())),
        ("KAJI_SHELL_SANDBOX", None),
    ]);
    let sessions = Arc::new(SessionManager::new(root.path().join("sessions")));
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let session = sessions
        .create_session(
            workspace.clone(),
            "shell cancellation".into(),
            SessionType::User,
            KajiMode::Auto,
        )
        .await
        .unwrap();
    let mut config = AgentConfig::new(
        sessions.clone(),
        Arc::new(PermissionManager::new(root.path().join("permissions"))),
        None,
        KajiMode::Auto,
        true,
        KajiPlatform::KajiCli,
    );
    config.use_login_shell_path = Some(false);
    let agent = Agent::with_config(config);
    let provider = Arc::new(SlowShellProvider {
        calls: AtomicUsize::new(0),
        seen: Mutex::new(Vec::new()),
    });
    agent
        .update_provider(provider.clone(), ModelConfig::new("fixture"), &session.id)
        .await
        .unwrap();
    agent
        .add_extension(
            ExtensionConfig::Platform {
                name: "developer".into(),
                description: String::new(),
                display_name: None,
                bundled: None,
                available_tools: Vec::new(),
            },
            &session.id,
        )
        .await
        .unwrap();

    let cancel = CancellationToken::new();
    drain(
        &agent,
        &session.id,
        "run the slow command",
        Some(cancel.clone()),
    )
    .await;
    assert!(
        cancel.is_cancelled(),
        "engine {engine:?}: the command never streamed its first line"
    );
    let pid = std::fs::read_to_string(workspace.join("slow.pid")).unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while std::process::Command::new("kill")
            .args(["-0", pid.trim()])
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success()
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("engine {engine:?}: the cancelled command is still running"));
    drain(&agent, &session.id, "what happened?", None).await;

    let text = tool_response_text(&provider.seen.lock().unwrap())
        .unwrap_or_else(|| panic!("engine {engine:?}: no tool response for the cancelled shell"));
    assert!(
        text.contains("interrupted before completing"),
        "engine {engine:?}: {text:?}"
    );
    assert!(!text.contains("(no output)"), "engine {engine:?}: {text:?}");
}

#[tokio::test]
async fn legacy_engine_reports_a_cancelled_shell_as_interrupted() {
    assert_cancelled_shell_is_reported_as_interrupted(None).await;
}

#[tokio::test]
async fn state_machine_reports_a_cancelled_shell_as_interrupted() {
    assert_cancelled_shell_is_reported_as_interrupted(Some("1")).await;
}
