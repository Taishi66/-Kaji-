//! Under the team's lock on the provider or the model, every switch of a
//! session's model goes through `Agent::update_provider`, which refuses a
//! provider or model other than the locked one with a typed error. A replay
//! talks to no model and is not refused.

kaji_test_support::isolated_home!();

use std::sync::Arc;

use kaji::agents::{Agent, AgentConfig, KajiPlatform};
use kaji::config::permission::PermissionManager;
use kaji::config::{KajiMode, ModelLock, ModelLocked};
use kaji::conversation::message::Message;
use kaji::providers::base::{MessageStream, Provider};
use kaji::session::session_manager::SessionType;
use kaji::session::SessionManager;
use kaji_providers::errors::ProviderError;
use kaji_providers::model::ModelConfig;
use rmcp::model::Tool;
use tempfile::TempDir;

const TEAM_FILE: &str = "/etc/kaji/team.yaml";

struct Named(&'static str);

#[async_trait::async_trait]
impl Provider for Named {
    fn get_name(&self) -> &str {
        self.0
    }

    async fn stream(
        &self,
        _model: &ModelConfig,
        _system: &str,
        _messages: &[Message],
        _tools: &[Tool],
    ) -> Result<MessageStream, ProviderError> {
        Err(ProviderError::ExecutionError(
            "no model in this test".into(),
        ))
    }
}

async fn locked_agent(root: &TempDir, lock: ModelLock) -> (Agent, String) {
    let sessions = Arc::new(SessionManager::new(root.path().join("sessions")));
    let session = sessions
        .create_session(
            root.path().to_path_buf(),
            "locked".into(),
            SessionType::Hidden,
            KajiMode::Approve,
        )
        .await
        .unwrap();
    let agent = Agent::with_config(
        AgentConfig::new(
            sessions,
            Arc::new(PermissionManager::new(root.path().join("permissions"))),
            None,
            KajiMode::Approve,
            true,
            KajiPlatform::KajiCli,
        )
        .with_model_lock(Some(lock)),
    );
    (agent, session.id)
}

fn locked_error(error: anyhow::Error) -> String {
    error
        .downcast_ref::<ModelLocked>()
        .unwrap_or_else(|| panic!("a ModelLocked error, got {error:#}"))
        .to_string()
}

#[tokio::test]
async fn a_session_never_switches_to_a_model_the_team_locks_to_another() {
    let root = TempDir::new().unwrap();
    let (agent, session_id) = locked_agent(
        &root,
        ModelLock::new(Some("fixture"), Some("locked-model"), TEAM_FILE),
    )
    .await;

    agent
        .update_provider(
            Arc::new(Named("fixture")),
            ModelConfig::new("locked-model"),
            &session_id,
        )
        .await
        .unwrap();

    let refused = agent
        .update_provider(
            Arc::new(Named("fixture")),
            ModelConfig::new("other-model"),
            &session_id,
        )
        .await
        .unwrap_err();
    assert_eq!(
        locked_error(refused),
        "Model is locked to locked-model by your team settings (/etc/kaji/team.yaml)."
    );

    let refused = agent
        .update_provider(
            Arc::new(Named("other-provider")),
            ModelConfig::new("locked-model"),
            &session_id,
        )
        .await
        .unwrap_err();
    assert_eq!(
        locked_error(refused),
        "Provider is locked to fixture by your team settings (/etc/kaji/team.yaml)."
    );

    assert_eq!(
        agent
            .model_config_for_session(&session_id)
            .await
            .unwrap()
            .model_name,
        "locked-model",
        "the session keeps the model it had"
    );
    assert_eq!(agent.provider().await.unwrap().get_name(), "fixture");
}

#[tokio::test]
async fn a_delegated_session_may_run_the_subagent_model_the_team_locks() {
    let root = TempDir::new().unwrap();
    let lock = ModelLock::new(None, Some("locked-model"), TEAM_FILE)
        .with_locked_role(kaji::config::ModelRole::Subagent, "locked-subagent-model");
    let (main, main_session) = locked_agent(&root, lock.clone()).await;
    let refused = main
        .update_provider(
            Arc::new(Named("fixture")),
            ModelConfig::new("locked-subagent-model"),
            &main_session,
        )
        .await
        .unwrap_err();
    assert_eq!(
        locked_error(refused),
        "Model is locked to locked-model by your team settings (/etc/kaji/team.yaml).",
        "the subagent model is not the main session's"
    );

    let (delegate, delegate_session) = locked_agent(&root, lock.for_delegate()).await;
    delegate
        .update_provider(
            Arc::new(Named("fixture")),
            ModelConfig::new("locked-subagent-model"),
            &delegate_session,
        )
        .await
        .unwrap();
}
