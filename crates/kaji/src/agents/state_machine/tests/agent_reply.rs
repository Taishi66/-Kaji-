//! Covers `Agent::reply_with_state_machine`, the entry point the CLI and desktop
//! reach when the state machine is enabled.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use futures::StreamExt;
use tokio_util::sync::CancellationToken;

use super::calculator_extension::{value, CalculatorExtension, ADD};
use super::dummy_api::{DummyApi, ProviderFeatures};
use crate::agents::mcp_client::McpClientTrait;
use crate::agents::ExtensionConfig;
use crate::agents::{Agent, AgentConfig, AgentEvent, KajiPlatform, SessionConfig};
use crate::config::permission::PermissionManager;
use crate::config::KajiMode;
use crate::conversation::message::{ActionRequiredData, Message, MessageContent};
use crate::permission::permission_confirmation::PrincipalType;
use crate::permission::{Permission, PermissionConfirmation};
use crate::providers::base::Provider;
use crate::session::{SessionManager, SessionType};
use kaji_providers::model::ModelConfig;

pub(super) async fn agent_with_dummy_api(
) -> Result<(Agent, Arc<DummyApi>, String, tempfile::TempDir)> {
    crate::kaji::isolate_test_memory_dir();
    let api = Arc::new(DummyApi::start(ProviderFeatures::default()).await);
    let api_client = kaji_providers::api_client::ApiClient::new_with_tls(
        api.uri(),
        kaji_providers::api_client::AuthMethod::NoAuth,
        None,
    )?;
    let provider: Arc<dyn Provider> = Arc::new(
        kaji_providers::openai::OpenAiProviderBuilder::new(api_client)
            .name("openai")
            .build(),
    );

    let temp_dir = tempfile::tempdir()?;
    let session_manager = Arc::new(SessionManager::new(temp_dir.path().to_path_buf()));
    let session = session_manager
        .create_session(
            temp_dir.path().to_path_buf(),
            "state-machine-reply".to_string(),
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
        .update_provider(
            provider,
            ModelConfig::new(kaji_providers::openai::OPEN_AI_DEFAULT_MODEL)
                .with_canonical_limits("openai"),
            &session.id,
        )
        .await?;

    Ok((agent, api, session.id, temp_dir))
}

pub(super) async fn live_approval_agent() -> Result<(
    Agent,
    Arc<DummyApi>,
    String,
    tempfile::TempDir,
    Arc<CalculatorExtension>,
)> {
    let (agent, api, session_id, root) = agent_with_dummy_api().await?;
    agent
        .update_kaji_mode(KajiMode::Approve, &session_id)
        .await?;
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
    Ok((agent, api, session_id, root, calculator))
}

pub(super) async fn next_confirmation(
    stream: &mut futures::stream::BoxStream<'_, Result<AgentEvent>>,
) -> Result<String> {
    while let Some(event) = stream.next().await {
        if let AgentEvent::Message(message) = event? {
            for content in message.content {
                if let MessageContent::ActionRequired(action) = content {
                    if let ActionRequiredData::ToolConfirmation { id, .. } = action.data {
                        return Ok(id);
                    }
                }
            }
        }
    }
    anyhow::bail!("reply ended before tool confirmation")
}

#[tokio::test]
async fn live_confirmations_allow_deny_and_batch_in_both_engines() -> Result<()> {
    for state_machine in [None, Some("1")] {
        let _guard = env_lock::lock_env([("KAJI_STATE_MACHINE", state_machine)]);
        for decisions in [
            vec![Permission::AllowOnce],
            vec![Permission::DenyOnce],
            vec![Permission::AllowOnce, Permission::DenyOnce],
        ] {
            let (agent, api, session_id, _root, calculator) = live_approval_agent().await?;
            if decisions.len() == 1 {
                api.on("run live confirmation")
                    .calls([("first", ADD, value(1))]);
            } else {
                api.on("run live confirmation")
                    .calls([("first", ADD, value(1)), ("second", ADD, value(10))]);
            }
            api.on("result: 1").reply("live confirmation done");
            api.on(crate::agents::tool_execution::DECLINED_RESPONSE)
                .reply("live confirmation done");
            api.on_system("You are the memory curator").reply("[]");
            let config = SessionConfig {
                id: session_id.clone(),
                schedule_id: None,
                max_turns: Some(3),
                retry_config: None,
            };
            let mut stream = agent
                .reply(
                    Message::user().with_text("run live confirmation"),
                    config,
                    Some(CancellationToken::new()),
                )
                .await?;
            for permission in &decisions {
                let id =
                    tokio::time::timeout(Duration::from_secs(10), next_confirmation(&mut stream))
                        .await??;
                assert_eq!(
                    calculator.total(),
                    0,
                    "batch must not execute before all approvals"
                );
                assert!(
                    tokio::time::timeout(Duration::from_millis(50), stream.next())
                        .await
                        .is_err(),
                    "reply must stay open awaiting a decision"
                );
                agent
                    .handle_confirmation(
                        id,
                        PermissionConfirmation {
                            principal_type: PrincipalType::Tool,
                            permission: permission.clone(),
                        },
                    )
                    .await;
            }
            let replies = tokio::time::timeout(Duration::from_secs(10), async {
                let mut replies = Vec::new();
                while let Some(event) = stream.next().await {
                    if let AgentEvent::Message(message) = event? {
                        replies.push(message.as_concat_text());
                    }
                }
                anyhow::Ok(replies)
            })
            .await??;
            assert_eq!(
                calculator.total(),
                i64::from(decisions[0] == Permission::AllowOnce)
            );
            assert!(
                replies.join("").contains("live confirmation done"),
                "engine={state_machine:?}, decisions={decisions:?}, replies={replies:?}"
            );
            assert_eq!(
                api.calls()
                    .iter()
                    .filter(|call| call.tool_schema(ADD).is_some())
                    .count(),
                2
            );
            if state_machine.is_some() {
                let session = agent
                    .config
                    .session_manager
                    .get_session(&session_id, true)
                    .await?;
                let responses: Vec<_> = session
                    .conversation
                    .as_ref()
                    .unwrap()
                    .messages()
                    .iter()
                    .flat_map(|message| &message.content)
                    .filter_map(|content| match content {
                        MessageContent::ActionRequired(action) => match &action.data {
                            ActionRequiredData::ToolConfirmationResponse { permission, .. } => {
                                Some(permission.clone())
                            }
                            _ => None,
                        },
                        _ => None,
                    })
                    .collect();
                assert_eq!(responses, decisions);
            }
        }
    }
    Ok(())
}

/// The reason typed after "No, and tell the model why…" reaches the model with
/// the declined call's result, and the approval row of the event log keeps it.
#[tokio::test]
async fn a_denial_reason_reaches_the_model_in_both_engines() -> Result<()> {
    use crate::agents::tool_execution::{user_reason_note, DECLINED_RESPONSE};
    for state_machine in [None, Some("1")] {
        let _guard = env_lock::lock_env([("KAJI_STATE_MACHINE", state_machine)]);
        let (agent, api, session_id, _root, calculator) = live_approval_agent().await?;
        api.on("deny with a reason")
            .calls([("first", ADD, value(1))]);
        api.on(DECLINED_RESPONSE)
            .reply("declined without its reason");
        api.on("the cache already holds it")
            .reply("reason received");
        api.on_system("You are the memory curator").reply("[]");
        let config = SessionConfig {
            id: session_id.clone(),
            schedule_id: None,
            max_turns: Some(3),
            retry_config: None,
        };
        let mut stream = agent
            .reply(
                Message::user().with_text("deny with a reason"),
                config,
                Some(CancellationToken::new()),
            )
            .await?;
        let id =
            tokio::time::timeout(Duration::from_secs(10), next_confirmation(&mut stream)).await??;
        agent
            .handle_confirmation_with_note(
                id,
                PermissionConfirmation {
                    principal_type: PrincipalType::Tool,
                    permission: Permission::DenyOnce,
                },
                Some(user_reason_note("the cache already holds it")),
            )
            .await;
        let replies = tokio::time::timeout(Duration::from_secs(10), async {
            let mut replies = Vec::new();
            while let Some(event) = stream.next().await {
                if let AgentEvent::Message(message) = event? {
                    replies.push(message.as_concat_text());
                }
            }
            anyhow::Ok(replies)
        })
        .await??;
        assert_eq!(calculator.total(), 0, "engine={state_machine:?}");
        assert!(
            replies.join("").contains("reason received"),
            "engine={state_machine:?}: the model saw the reason, replies={replies:?}"
        );
        let approval = agent
            .config
            .session_manager
            .events_for_session(&session_id)
            .await?
            .into_iter()
            .find(|event| event.kind == "approval")
            .expect("the denial is journaled");
        assert!(
            approval.payload_json.contains("the cache already holds it"),
            "engine={state_machine:?}: {}",
            approval.payload_json
        );
    }
    Ok(())
}

#[tokio::test]
async fn live_confirmations_cancel_waiting_in_both_engines() -> Result<()> {
    for state_machine in [None, Some("1")] {
        let _guard = env_lock::lock_env([("KAJI_STATE_MACHINE", state_machine)]);
        let (agent, api, session_id, _root, calculator) = live_approval_agent().await?;
        api.on("wait for decision")
            .calls([("pending", ADD, value(1))]);
        api.on_system("You are the memory curator").reply("[]");
        let cancel = CancellationToken::new();
        let config = SessionConfig {
            id: session_id,
            schedule_id: None,
            max_turns: Some(2),
            retry_config: None,
        };
        let mut stream = agent
            .reply(
                Message::user().with_text("wait for decision"),
                config,
                Some(cancel.clone()),
            )
            .await?;
        let id =
            tokio::time::timeout(Duration::from_secs(10), next_confirmation(&mut stream)).await??;
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(event) = stream.next().await {
                event?;
            }
            anyhow::Ok(())
        })
        .await??;
        assert_eq!(calculator.total(), 0);
        assert_eq!(
            api.calls()
                .iter()
                .filter(|call| call.tool_schema(ADD).is_some())
                .count(),
            1
        );
        assert!(
            !agent
                .tool_confirmation_router
                .deliver(
                    id,
                    PermissionConfirmation {
                        principal_type: PrincipalType::Tool,
                        permission: Permission::AllowOnce
                    }
                )
                .await
        );
    }
    Ok(())
}

/// A turn the user cancels ends its log with a `turn_end` that says so: the
/// report counts it as interrupted, not as a turn that went well.
#[tokio::test]
async fn a_cancelled_turn_is_logged_as_cancelled_in_both_engines() -> Result<()> {
    for state_machine in [None, Some("1")] {
        let _guard = env_lock::lock_env([("KAJI_STATE_MACHINE", state_machine)]);
        let (agent, api, session_id, _root, _calculator) = live_approval_agent().await?;
        api.on("wait for decision")
            .calls([("pending", ADD, value(1))]);
        api.on_system("You are the memory curator").reply("[]");
        let cancel = CancellationToken::new();
        let config = SessionConfig {
            id: session_id.clone(),
            schedule_id: None,
            max_turns: Some(2),
            retry_config: None,
        };
        let mut stream = agent
            .reply(
                Message::user().with_text("wait for decision"),
                config,
                Some(cancel.clone()),
            )
            .await?;
        tokio::time::timeout(Duration::from_secs(10), next_confirmation(&mut stream)).await??;
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(event) = stream.next().await {
                event?;
            }
            anyhow::Ok(())
        })
        .await??;
        drop(stream);

        let events = agent
            .config
            .session_manager
            .events_for_session(&session_id)
            .await?;
        let end = events
            .iter()
            .rfind(|event| event.kind == "turn_end")
            .unwrap_or_else(|| panic!("engine={state_machine:?}: no turn_end"));
        let payload: serde_json::Value = serde_json::from_str(&end.payload_json)?;
        assert_eq!(
            payload["outcome"], "cancelled",
            "engine={state_machine:?}: {payload}"
        );
        let measures = crate::error_journal::report::measure_events(&events);
        assert_eq!(measures.turns_interrupted, 1, "engine={state_machine:?}");
    }
    Ok(())
}

#[tokio::test]
async fn live_confirmations_drop_waiting_stream_in_both_engines() -> Result<()> {
    for state_machine in [None, Some("1")] {
        let _guard = env_lock::lock_env([("KAJI_STATE_MACHINE", state_machine)]);
        let (agent, api, session_id, _root, calculator) = live_approval_agent().await?;
        api.on("wait for decision")
            .calls([("pending", ADD, value(1))]);
        api.on_system("You are the memory curator").reply("[]");
        let config = SessionConfig {
            id: session_id,
            schedule_id: None,
            max_turns: Some(2),
            retry_config: None,
        };
        let mut stream = agent
            .reply(
                Message::user().with_text("wait for decision"),
                config,
                Some(CancellationToken::new()),
            )
            .await?;
        let id =
            tokio::time::timeout(Duration::from_secs(10), next_confirmation(&mut stream)).await??;
        drop(stream);
        assert_eq!(calculator.total(), 0);
        assert!(
            !agent
                .tool_confirmation_router
                .deliver(
                    id,
                    PermissionConfirmation {
                        principal_type: PrincipalType::Tool,
                        permission: Permission::AllowOnce
                    }
                )
                .await
        );
    }
    Ok(())
}

#[tokio::test]
async fn reply_streams_the_turn_and_ends() -> Result<()> {
    let (agent, api, session_id, _temp_dir) = agent_with_dummy_api().await?;
    api.on("are you there?").reply("still here");

    let session_config = SessionConfig {
        id: session_id.clone(),
        schedule_id: None,
        max_turns: Some(2),
        retry_config: None,
    };
    let stream = agent
        .reply_with_state_machine(
            Message::user().with_text("are you there?"),
            session_config,
            Some(CancellationToken::new()),
        )
        .await?;

    let replies = tokio::time::timeout(Duration::from_secs(30), async move {
        tokio::pin!(stream);
        let mut replies = Vec::new();
        while let Some(event) = stream.next().await {
            if let AgentEvent::Message(message) = event? {
                replies.push(message.as_concat_text());
            }
        }
        anyhow::Ok(replies)
    })
    .await??;

    assert!(
        replies.iter().any(|reply| reply == "still here"),
        "expected the scripted reply, got {replies:?}"
    );
    assert_eq!(api.call_count(), 1);

    Ok(())
}

#[tokio::test]
async fn bang_shell_uses_the_state_machine_when_the_flag_is_disabled() -> Result<()> {
    let _guard = env_lock::lock_env([("KAJI_STATE_MACHINE", None::<&str>)]);
    let (agent, api, session_id, _temp_dir) = agent_with_dummy_api().await?;
    let session_config = SessionConfig {
        id: session_id,
        schedule_id: None,
        max_turns: Some(2),
        retry_config: None,
    };
    let stream = agent
        .reply(
            Message::user().with_text("!echo hello"),
            session_config,
            Some(CancellationToken::new()),
        )
        .await?;
    tokio::pin!(stream);
    let mut requested_shell = false;
    while let Some(event) = stream.next().await {
        if let AgentEvent::Message(message) = event? {
            requested_shell |= message.content.iter().any(|content| {
                matches!(
                    content,
                    crate::conversation::message::MessageContent::ToolRequest(request)
                        if request.tool_call.as_ref().is_ok_and(|call| call.name == "shell")
                )
            });
        }
    }

    assert!(requested_shell);
    assert_eq!(api.call_count(), 0);

    Ok(())
}
