//! A team file that locks only the provider: a session saved, or asked for,
//! on another provider never sends its model to the locked one. It takes the
//! model a new session would run, with a notice naming both. The
//! process-wide config is read once, so this target holds one test.

kaji_test_support::isolated_home!();

use std::sync::Arc;

use kaji::agents::{Agent, AgentConfig, KajiPlatform};
use kaji::config::permission::PermissionManager;
use kaji::config::{Config, KajiMode, ModelLock};
use kaji::conversation::message::MessageContent;
use kaji::model_config::locked_session_choice;
use kaji::session::session_manager::SessionType;
use kaji::session::SessionManager;
use kaji_providers::model::ModelConfig;

const LOCKED_PROVIDER: &str = "anthropic";
const NEW_SESSION_MODEL: &str = "claude-sonnet-4-5";

#[tokio::test]
async fn a_model_of_another_provider_never_reaches_the_locked_provider() {
    let root = tempfile::tempdir().unwrap();
    let team_file = root.path().join("team.yaml");
    std::fs::write(
        &team_file,
        format!("locked:\n  KAJI_PROVIDER: {LOCKED_PROVIDER}\n"),
    )
    .unwrap();
    let team_file = team_file.display().to_string();
    let _env = env_lock::lock_env([
        ("KAJI_TEAM_CONFIG", Some(team_file.as_str())),
        ("KAJI_PROVIDER", Some("openai")),
        ("KAJI_MODEL", Some(NEW_SESSION_MODEL)),
        ("ANTHROPIC_API_KEY", Some("not-a-key")),
    ]);
    let lock = ModelLock::of(Config::global());
    assert_eq!(
        lock.as_ref().and_then(|lock| lock.provider.as_deref()),
        Some(LOCKED_PROVIDER)
    );

    let (provider, model) =
        locked_session_choice(lock.as_ref(), "openai", &ModelConfig::new("gpt-4o"))
            .unwrap()
            .expect("the saved provider is not the locked one");
    assert_eq!(
        (provider.as_str(), model.model_name.as_str()),
        (LOCKED_PROVIDER, NEW_SESSION_MODEL),
        "the model a new session runs, not the saved one"
    );
    assert!(
        locked_session_choice(
            lock.as_ref(),
            LOCKED_PROVIDER,
            &ModelConfig::new("claude-opus-4-1")
        )
        .unwrap()
        .is_none(),
        "a saved model of the locked provider stays"
    );

    let sessions = Arc::new(SessionManager::new(root.path().join("sessions")));
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let session = sessions
        .create_session(workspace, "saved".into(), SessionType::User, KajiMode::Auto)
        .await
        .unwrap();
    sessions
        .update(&session.id)
        .provider_name("openai")
        .model_config(ModelConfig::new("gpt-4o"))
        .apply()
        .await
        .unwrap();
    let session = sessions.get_session(&session.id, false).await.unwrap();
    let config = AgentConfig::new(
        sessions.clone(),
        Arc::new(PermissionManager::new(root.path().join("permissions"))),
        None,
        KajiMode::Auto,
        true,
        KajiPlatform::KajiCli,
    )
    .with_model_lock(lock);
    let agent = Agent::with_config(config);
    agent.restore_provider_from_session(&session).await.unwrap();
    let notice = agent
        .pending_session_notice()
        .expect("a visible notice at the next reply");
    let text = notice.content.iter().find_map(|content| match content {
        MessageContent::SystemNotification(notification) => Some(notification.msg.clone()),
        _ => None,
    });
    assert_eq!(
        text.as_deref(),
        Some(
            "This session was saved on openai/gpt-4o, which your team settings do not allow: it continues on anthropic/claude-sonnet-4-5."
        )
    );
}
