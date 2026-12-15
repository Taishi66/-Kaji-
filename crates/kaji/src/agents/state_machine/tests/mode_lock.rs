//! Under the team's lock on the mode, a session runs under the locked mode
//! whatever mode it was saved with, and no front end switches it to another.
//! Covers both agent loops.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use futures::StreamExt;
use tokio_util::sync::CancellationToken;

use super::agent_reply::next_confirmation;
use super::calculator_extension::{value, CalculatorExtension, ADD};
use super::dummy_api::{DummyApi, ProviderFeatures};
use crate::agents::mcp_client::McpClientTrait;
use crate::agents::tool_execution::DECLINED_RESPONSE;
use crate::agents::{Agent, AgentConfig, AgentEvent, ExtensionConfig, KajiPlatform, SessionConfig};
use crate::config::permission::PermissionManager;
use crate::config::{KajiMode, ModeLock, ModeLocked};
use crate::conversation::message::Message;
use crate::permission::permission_confirmation::PrincipalType;
use crate::permission::{Permission, PermissionConfirmation};
use crate::providers::base::Provider;
use crate::session::{SessionManager, SessionType};
use kaji_providers::model::ModelConfig;

const TEAM_FILE: &str = "/etc/kaji/team.yaml";

fn approve_lock() -> ModeLock {
    ModeLock {
        mode: KajiMode::Approve,
        path: TEAM_FILE.into(),
    }
}

struct Locked {
    agent: Agent,
    api: Arc<DummyApi>,
    session_id: String,
    calculator: Arc<CalculatorExtension>,
    _drive: Option<crate::agents::subagent_approval::DriveGuard>,
    _root: tempfile::TempDir,
}

/// An agent for a session saved under `saved`, built the way a resumed
/// session's agent is (from the saved mode), under a team lock to approve.
async fn locked_agent(saved: KajiMode) -> Result<Locked> {
    agent_for(saved, Some(approve_lock())).await
}

async fn agent_for(saved: KajiMode, lock: Option<ModeLock>) -> Result<Locked> {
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
    let root = tempfile::tempdir()?;
    let session_manager = Arc::new(SessionManager::new(root.path().to_path_buf()));
    let session = session_manager
        .create_session(
            root.path().to_path_buf(),
            "saved before the lock".to_string(),
            SessionType::Hidden,
            saved,
        )
        .await?;
    let agent = Agent::with_config(
        AgentConfig::new(
            session_manager,
            Arc::new(PermissionManager::new(root.path().join("permissions"))),
            None,
            saved,
            true,
            KajiPlatform::KajiCli,
        )
        .with_mode_lock(lock),
    );
    agent
        .update_provider(
            provider,
            ModelConfig::new(kaji_providers::openai::OPEN_AI_DEFAULT_MODEL)
                .with_canonical_limits("openai"),
            &session.id,
        )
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
    Ok(Locked {
        agent,
        api,
        session_id: session.id,
        calculator,
        _drive: None,
        _root: root,
    })
}

#[tokio::test]
async fn a_session_saved_in_auto_resumes_under_the_locked_mode_in_both_engines() -> Result<()> {
    for state_machine in [None, Some("1")] {
        let _guard = env_lock::lock_env([("KAJI_STATE_MACHINE", state_machine)]);
        let locked = locked_agent(KajiMode::Auto).await?;
        assert_eq!(
            locked.agent.kaji_mode().await,
            KajiMode::Approve,
            "engine={state_machine:?}"
        );
        asks_and_is_denied(&locked, state_machine).await?;
    }
    Ok(())
}

/// The orchestrator's `send_message`: an agent in auto driven by a session
/// in approve asks first, in both engines.
#[tokio::test]
async fn an_agent_driven_by_a_stricter_session_asks_first_in_both_engines() -> Result<()> {
    for state_machine in [None, Some("1")] {
        let _guard = env_lock::lock_env([("KAJI_STATE_MACHINE", state_machine)]);
        let mut driven = agent_for(KajiMode::Auto, None).await?;
        let driver = driven
            .agent
            .config
            .session_manager
            .create_session(
                std::path::PathBuf::from("/work"),
                "driver".to_string(),
                SessionType::User,
                KajiMode::Approve,
            )
            .await?;
        driven._drive = Some(crate::agents::subagent_approval::drive(
            &driven.session_id,
            &driver.id,
        ));
        asks_and_is_denied(&driven, state_machine).await?;
    }
    Ok(())
}

/// One call that must ask first; the test denies it and checks it never ran.
async fn asks_and_is_denied(locked: &Locked, state_machine: Option<&str>) -> Result<()> {
    {
        locked
            .api
            .on("add under the lock")
            .calls([("first", ADD, value(1))]);
        locked.api.on(DECLINED_RESPONSE).reply("denied, done");
        locked
            .api
            .on_system("You are the memory curator")
            .reply("[]");

        let mut stream = locked
            .agent
            .reply(
                Message::user().with_text("add under the lock"),
                SessionConfig {
                    id: locked.session_id.clone(),
                    schedule_id: None,
                    max_turns: Some(3),
                    retry_config: None,
                },
                Some(CancellationToken::new()),
            )
            .await?;
        let id = tokio::time::timeout(Duration::from_secs(10), next_confirmation(&mut stream))
            .await?
            .map_err(|error| {
                anyhow::anyhow!("engine={state_machine:?}: the call must ask first: {error}")
            })?;
        locked
            .agent
            .handle_confirmation(
                id,
                PermissionConfirmation {
                    principal_type: PrincipalType::Tool,
                    permission: Permission::DenyOnce,
                },
            )
            .await;
        tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(event) = stream.next().await {
                if let AgentEvent::Message(_) = event? {}
            }
            anyhow::Ok(())
        })
        .await??;
        assert_eq!(
            locked.calculator.total(),
            0,
            "engine={state_machine:?}: a denied call never runs"
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_switch_away_from_the_locked_mode_is_refused() -> Result<()> {
    let locked = locked_agent(KajiMode::Approve).await?;
    for mode in [KajiMode::Auto, KajiMode::SmartApprove, KajiMode::Chat] {
        let error = locked
            .agent
            .update_kaji_mode(mode, &locked.session_id)
            .await
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<ModeLocked>().map(ToString::to_string),
            Some(format!(
                "Mode is locked to approve by your team settings ({TEAM_FILE})."
            )),
            "{mode}"
        );
        assert_eq!(locked.agent.kaji_mode().await, KajiMode::Approve, "{mode}");
        let saved = locked
            .agent
            .config
            .session_manager
            .get_session(&locked.session_id, false)
            .await?;
        assert_eq!(saved.kaji_mode, KajiMode::Approve, "{mode}");
    }
    locked
        .agent
        .update_kaji_mode(KajiMode::Approve, &locked.session_id)
        .await?;
    Ok(())
}
