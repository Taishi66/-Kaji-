//! A team file that locks the model bounds every model a session uses
//! besides its own: the fast model of side tasks and the memory curator run
//! the value the team file locks for them, or else the locked model. Neither
//! the environment nor the user's file gets past the lock. The process-wide
//! config is read once, so this target holds one test.

kaji_test_support::isolated_home!();

use std::sync::Arc;

use kaji::agents::{Agent, AgentConfig, KajiPlatform};
use kaji::config::permission::PermissionManager;
use kaji::config::{Config, KajiMode, ModelLocked};
use kaji::conversation::message::Message;
use kaji::providers::base::{MessageStream, Provider};
use kaji::session::session_manager::SessionType;
use kaji::session::SessionManager;
use kaji_providers::errors::ProviderError;
use kaji_providers::model::ModelConfig;
use rmcp::model::Tool;

const LOCKED_MODEL: &str = "claude-sonnet-4-5";
const LOCKED_FAST_MODEL: &str = "claude-haiku-4-5";

struct Anthropic;

#[async_trait::async_trait]
impl Provider for Anthropic {
    fn get_name(&self) -> &str {
        "anthropic"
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

#[tokio::test]
async fn a_locked_model_bounds_every_role_and_no_variable_gets_past_it() {
    let root = tempfile::tempdir().unwrap();
    let team_file = root.path().join("team.yaml");
    std::fs::write(
        &team_file,
        format!(
            "locked:\n  KAJI_PROVIDER: anthropic\n  KAJI_MODEL: {LOCKED_MODEL}\n  KAJI_FAST_MODEL: {LOCKED_FAST_MODEL}\n"
        ),
    )
    .unwrap();
    let team_file = team_file.display().to_string();
    let _env = env_lock::lock_env([
        ("KAJI_TEAM_CONFIG", Some(team_file.as_str())),
        ("KAJI_PROVIDER", Some("openai")),
        ("KAJI_MODEL", Some("env-model")),
        ("KAJI_FAST_MODEL", Some("env-fast-model")),
        ("KAJI_SUBAGENT_MODEL", Some("env-subagent-model")),
        ("KAJI_MEMORY_CURATOR_MODEL", Some("env-curator-model")),
    ]);

    let config = Config::global();
    assert!(config.team().is_some(), "{:?}", config.team_error());
    assert_eq!(config.get_kaji_model().unwrap(), LOCKED_MODEL);

    let main = ModelConfig::new(LOCKED_MODEL);
    let fast = kaji::model_config::get_fast_model("anthropic", &main)
        .await
        .unwrap();
    assert_eq!(
        fast.model_name, LOCKED_FAST_MODEL,
        "the fast model the team locks, not KAJI_FAST_MODEL from the environment"
    );
    let curator = kaji::memory_curator::curator_model("anthropic", &main)
        .await
        .unwrap();
    assert_eq!(
        curator.model_name, LOCKED_FAST_MODEL,
        "no curator model is locked: the curator falls back to the locked fast model"
    );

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
    let agent = Agent::with_config(AgentConfig::new(
        sessions,
        Arc::new(PermissionManager::new(root.path().join("permissions"))),
        None,
        KajiMode::Approve,
        true,
        KajiPlatform::KajiCli,
    ));
    agent
        .update_provider(Arc::new(Anthropic), main.clone(), &session.id)
        .await
        .unwrap();
    let refused = agent
        .update_provider(
            Arc::new(Anthropic),
            ModelConfig::new("env-model"),
            &session.id,
        )
        .await
        .unwrap_err();
    let refused = refused
        .downcast_ref::<ModelLocked>()
        .unwrap_or_else(|| panic!("a ModelLocked error, got {refused:#}"))
        .to_string();
    assert!(
        refused.starts_with(&format!(
            "Model is locked to {LOCKED_MODEL} by your team settings ("
        )),
        "{refused}"
    );
}
