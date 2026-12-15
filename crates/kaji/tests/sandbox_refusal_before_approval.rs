//! Under `KAJI_SHELL_SANDBOX=workspace` a tool call the sandbox refuses is
//! refused before anyone is asked to approve it, in both agent loops: an
//! approval would ask a person for a decision that cannot change the outcome.
//! Own test binary: it sets the process environment.

kaji_test_support::isolated_home!();

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use futures::StreamExt;
use kaji::agents::{Agent, AgentConfig, AgentEvent, ExtensionConfig, KajiPlatform, SessionConfig};
use kaji::config::{permission::PermissionManager, KajiMode};
use kaji::conversation::message::{ActionRequiredData, Message, MessageContent};
use kaji::session::{session_manager::SessionType, SessionManager};
use rmcp::model::CallToolRequestParams;

struct WriteProvider {
    calls: AtomicUsize,
    target: String,
}

#[async_trait::async_trait]
impl kaji::providers::base::Provider for WriteProvider {
    fn get_name(&self) -> &str {
        "sandbox-approval-fixture"
    }

    async fn stream(
        &self,
        _model: &kaji_providers::model::ModelConfig,
        _system: &str,
        _messages: &[Message],
        _tools: &[rmcp::model::Tool],
    ) -> Result<kaji::providers::base::MessageStream, kaji_providers::errors::ProviderError> {
        let message = if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            Message::assistant().with_tool_request(
                "sandbox-write",
                Ok(
                    CallToolRequestParams::new("write").with_arguments(rmcp::object!({
                        "path": self.target,
                        "content": "written",
                    })),
                ),
            )
        } else {
            Message::assistant().with_text("done")
        };
        Ok(kaji::providers::base::stream_from_single_message(
            message,
            kaji_providers::conversation::token_usage::ProviderUsage::new(
                "fixture".into(),
                Default::default(),
            ),
        ))
    }
}

enum Turn {
    AskedForApproval,
    Finished { tool_result: String },
}

async fn approve_mode_turn(state: &Path, workspace: &Path, target: &Path) -> Turn {
    let sessions = Arc::new(SessionManager::new(state.join("sessions")));
    let session = sessions
        .create_session(
            workspace.to_path_buf(),
            "sandbox approval".into(),
            SessionType::User,
            KajiMode::Approve,
        )
        .await
        .unwrap();
    let permissions = Arc::new(PermissionManager::new(state.join("permissions")));
    let agent = Agent::with_config(AgentConfig::new(
        sessions.clone(),
        permissions,
        None,
        KajiMode::Approve,
        true,
        KajiPlatform::KajiCli,
    ));
    agent
        .update_provider(
            Arc::new(WriteProvider {
                calls: AtomicUsize::new(0),
                target: target.to_str().unwrap().to_string(),
            }),
            kaji_providers::model::ModelConfig::new("fixture"),
            &session.id,
        )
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
    let stream = agent
        .reply(
            Message::user().with_text("write the file"),
            SessionConfig {
                id: session.id.clone(),
                schedule_id: None,
                max_turns: Some(3),
                retry_config: None,
            },
            None,
        )
        .await
        .unwrap();
    tokio::pin!(stream);
    let mut tool_result = None;
    let turn = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while let Some(event) = stream.next().await {
            let AgentEvent::Message(message) = event.unwrap() else {
                continue;
            };
            for content in &message.content {
                match content {
                    MessageContent::ActionRequired(action)
                        if matches!(action.data, ActionRequiredData::ToolConfirmation { .. }) =>
                    {
                        return Turn::AskedForApproval;
                    }
                    MessageContent::ToolResponse(response) => {
                        tool_result = Some(match &response.tool_result {
                            Ok(result) => format!("ran: {result:?}"),
                            Err(error) => error.message.to_string(),
                        });
                    }
                    _ => {}
                }
            }
        }
        Turn::Finished {
            tool_result: tool_result
                .take()
                .expect("the turn ended without a tool result"),
        }
    })
    .await
    .expect("the turn did not finish");
    turn
}

#[tokio::test]
async fn a_refused_write_is_never_offered_for_approval_in_either_loop() {
    let _env = env_lock::lock_env([
        ("KAJI_SHELL_SANDBOX", Some("workspace")),
        ("KAJI_STATE_MACHINE", None),
    ]);
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    let outside = root.path().join("outside");
    std::fs::create_dir_all(workspace.join(".git")).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    let workspace = workspace.canonicalize().unwrap();
    let outside = outside.canonicalize().unwrap();

    for state_machine in ["0", "1"] {
        std::env::set_var("KAJI_STATE_MACHINE", state_machine);
        let state = tempfile::tempdir_in(root.path()).unwrap();

        let target = outside.join(format!("escaped-{state_machine}.txt"));
        match approve_mode_turn(state.path(), &workspace, &target).await {
            Turn::AskedForApproval => panic!(
                "KAJI_STATE_MACHINE={state_machine}: asked to approve a write the sandbox refuses"
            ),
            Turn::Finished { tool_result } => {
                assert!(
                    tool_result.starts_with("Refused by the shell sandbox (workspace): "),
                    "KAJI_STATE_MACHINE={state_machine}: {tool_result}"
                );
                assert!(
                    tool_result.contains("outside the workspace"),
                    "KAJI_STATE_MACHINE={state_machine}: {tool_result}"
                );
            }
        }
        assert!(!target.exists(), "KAJI_STATE_MACHINE={state_machine}");

        let state = tempfile::tempdir_in(root.path()).unwrap();
        let inside = workspace.join(format!("allowed-{state_machine}.txt"));
        assert!(
            matches!(
                approve_mode_turn(state.path(), &workspace, &inside).await,
                Turn::AskedForApproval
            ),
            "KAJI_STATE_MACHINE={state_machine}: a write the sandbox allows still asks for approval"
        );
    }
}
