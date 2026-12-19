//! What each agent loop asks the user before running a developer tool call:
//! an edit that would change nothing is answered without a dialog, and in
//! SmartApprove a read inside the working directory runs unasked while
//! anything else still asks. Own test binary: it sets the process environment.

kaji_test_support::isolated_home!();

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use futures::StreamExt;
use kaji::agents::{Agent, AgentConfig, AgentEvent, ExtensionConfig, KajiPlatform, SessionConfig};
use kaji::config::{permission::PermissionManager, KajiMode};
use kaji::conversation::message::{ActionRequiredData, Message, MessageContent};
use kaji::session::{session_manager::SessionType, SessionManager};
use rmcp::model::{CallToolRequestParams, JsonObject};

struct OneCallProvider {
    calls: AtomicUsize,
    tool: String,
    arguments: JsonObject,
}

#[async_trait::async_trait]
impl kaji::providers::base::Provider for OneCallProvider {
    fn get_name(&self) -> &str {
        "approval-noise-fixture"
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
                "the-call",
                Ok(CallToolRequestParams::new(self.tool.clone())
                    .with_arguments(self.arguments.clone())),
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

#[derive(Debug)]
enum Turn {
    AskedForApproval,
    Finished { tool_result: String },
}

async fn turn(mode: KajiMode, workspace: &Path, tool: &str, arguments: JsonObject) -> Turn {
    let state = tempfile::tempdir().unwrap();
    let sessions = Arc::new(SessionManager::new(state.path().join("sessions")));
    let session = sessions
        .create_session(
            workspace.to_path_buf(),
            "approval noise".into(),
            SessionType::User,
            mode,
        )
        .await
        .unwrap();
    let agent = Agent::with_config(AgentConfig::new(
        sessions.clone(),
        Arc::new(PermissionManager::new(state.path().join("permissions"))),
        None,
        mode,
        true,
        KajiPlatform::KajiCli,
    ));
    agent
        .update_provider(
            Arc::new(OneCallProvider {
                calls: AtomicUsize::new(0),
                tool: tool.to_string(),
                arguments,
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
            Message::user().with_text("go"),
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
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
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
                            Ok(result) => result
                                .content
                                .iter()
                                .filter_map(|content| content.as_text())
                                .map(|text| text.text.clone())
                                .collect::<Vec<_>>()
                                .join("\n"),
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
    .expect("the turn did not finish")
}

fn shell(command: &str) -> JsonObject {
    rmcp::object!({ "command": command })
}

fn workspace() -> (tempfile::TempDir, std::path::PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("project");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("README.md"), "hello from the readme\n").unwrap();
    let workspace = workspace.canonicalize().unwrap();
    (root, workspace)
}

/// Runs `check` once per loop, the legacy one first.
async fn in_both_loops<F, Fut>(check: F)
where
    F: Fn(&'static str) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let _env = env_lock::lock_env([
        ("KAJI_STATE_MACHINE", None::<&str>),
        ("KAJI_SHELL", None),
        ("KAJI_SHELL_SANDBOX", None),
    ]);
    for state_machine in ["0", "1"] {
        std::env::set_var("KAJI_STATE_MACHINE", state_machine);
        check(state_machine).await;
    }
}

#[tokio::test]
async fn an_edit_that_changes_nothing_is_refused_before_any_dialog() {
    in_both_loops(|engine| async move {
        let (_root, workspace) = workspace();
        let arguments = rmcp::object!({
            "path": "README.md",
            "before": "hello",
            "after": "hello",
        });
        match turn(KajiMode::Approve, &workspace, "edit", arguments).await {
            Turn::AskedForApproval => {
                panic!("KAJI_STATE_MACHINE={engine}: a no-op edit was put to the user")
            }
            Turn::Finished { tool_result } => assert!(
                tool_result.starts_with("The file was not changed"),
                "KAJI_STATE_MACHINE={engine}: {tool_result}"
            ),
        }

        let arguments = rmcp::object!({
            "path": "README.md",
            "before": "hello",
            "after": "goodbye",
        });
        assert!(
            matches!(
                turn(KajiMode::Approve, &workspace, "edit", arguments).await,
                Turn::AskedForApproval
            ),
            "KAJI_STATE_MACHINE={engine}: a real edit still asks"
        );
    })
    .await;
}

#[cfg(unix)]
#[tokio::test]
async fn smart_approve_runs_reads_unasked_and_asks_for_the_rest() {
    in_both_loops(|engine| async move {
        let (_root, workspace) = workspace();
        let cd_then_cat = format!("cd {} && cat README.md", workspace.display());
        for command in ["cat README.md", "ls", cd_then_cat.as_str()] {
            match turn(KajiMode::SmartApprove, &workspace, "shell", shell(command)).await {
                Turn::AskedForApproval => {
                    panic!("KAJI_STATE_MACHINE={engine}: `{command}` was put to the user")
                }
                Turn::Finished { tool_result } => assert!(
                    command == "ls" || tool_result.contains("hello from the readme"),
                    "KAJI_STATE_MACHINE={engine}: {command}: {tool_result}"
                ),
            }
        }
        match turn(
            KajiMode::SmartApprove,
            &workspace,
            "read",
            rmcp::object!({ "path": "README.md" }),
        )
        .await
        {
            Turn::AskedForApproval => {
                panic!("KAJI_STATE_MACHINE={engine}: a read was put to the user")
            }
            Turn::Finished { tool_result } => assert_eq!(
                tool_result, "1\thello from the readme\n",
                "KAJI_STATE_MACHINE={engine}"
            ),
        }

        for command in ["cat README.md > copy.md", "cat README.md; touch x"] {
            assert!(
                matches!(
                    turn(KajiMode::SmartApprove, &workspace, "shell", shell(command)).await,
                    Turn::AskedForApproval
                ),
                "KAJI_STATE_MACHINE={engine}: `{command}` must still ask"
            );
        }
        assert!(!workspace.join("copy.md").exists());
        assert!(!workspace.join("x").exists());

        assert!(
            matches!(
                turn(KajiMode::Approve, &workspace, "shell", shell("ls")).await,
                Turn::AskedForApproval
            ),
            "KAJI_STATE_MACHINE={engine}: approve mode still asks for a read"
        );
    })
    .await;
}
