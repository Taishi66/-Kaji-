//! A delegate runs with its own system prompt override. Both agent loops must
//! send the provider that prompt alone: the parent's extension and skill
//! instructions are rendered by the default template, which the override
//! replaces (AGENTS.md parity requirement).

kaji_test_support::isolated_home!();

use async_trait::async_trait;
use futures::StreamExt;
use kaji::agents::extension::ExtensionConfig;
use kaji::agents::{Agent, AgentConfig, KajiPlatform, SessionConfig};
use kaji::config::permission::PermissionManager;
use kaji::config::KajiMode;
use kaji::conversation::message::Message;
use kaji::providers::base::{stream_from_single_message, MessageStream, Provider};
use kaji::session::session_manager::SessionType;
use kaji::session::SessionManager;
use kaji_providers::conversation::token_usage::{ProviderUsage, Usage};
use kaji_providers::errors::ProviderError;
use kaji_providers::model::ModelConfig;
use rmcp::model::Tool;
use std::sync::{Arc, Mutex};

const SUBAGENT_PROMPT: &str = "You are a delegate. Report the line number.";

#[derive(Default)]
struct RecordingProvider {
    system_prompts: Mutex<Vec<String>>,
}

#[async_trait]
impl Provider for RecordingProvider {
    fn get_name(&self) -> &str {
        "recording"
    }

    async fn stream(
        &self,
        _model_config: &ModelConfig,
        system: &str,
        _messages: &[Message],
        _tools: &[Tool],
    ) -> Result<MessageStream, ProviderError> {
        self.system_prompts.lock().unwrap().push(system.to_string());
        Ok(stream_from_single_message(
            Message::assistant().with_text("14"),
            ProviderUsage::new("recording".to_string(), Usage::default()),
        ))
    }
}

async fn system_prompt_seen_with_an_override(state_machine: Option<&str>) -> String {
    let tmp = tempfile::tempdir().unwrap();
    let _guard = env_lock::lock_env([
        ("KAJI_PATH_ROOT", Some(tmp.path().to_str().unwrap())),
        ("KAJI_MEMORY_DIR", None),
        ("KAJI_STATE_MACHINE", state_machine),
    ]);
    let working_dir = tmp.path().join("workspace");
    std::fs::create_dir_all(&working_dir).unwrap();

    let data_dir = tmp.path().join("agent");
    let session_manager = Arc::new(SessionManager::new(data_dir.clone()));
    let agent = Agent::with_config(AgentConfig::new(
        session_manager.clone(),
        Arc::new(PermissionManager::new(data_dir)),
        None,
        KajiMode::default(),
        true,
        KajiPlatform::KajiCli,
    ));
    let session = session_manager
        .create_session(
            working_dir,
            "subagent-prompt-parity".to_string(),
            SessionType::SubAgent,
            KajiMode::default(),
        )
        .await
        .unwrap();
    let provider = Arc::new(RecordingProvider::default());
    agent
        .update_provider(
            provider.clone(),
            ModelConfig::new("mock-model"),
            &session.id,
        )
        .await
        .unwrap();
    agent
        .add_extension(
            ExtensionConfig::Platform {
                name: "summon".to_string(),
                description: "Delegate work".to_string(),
                display_name: None,
                bundled: None,
                available_tools: vec![],
            },
            &session.id,
        )
        .await
        .unwrap();
    agent
        .override_system_prompt(SUBAGENT_PROMPT.to_string())
        .await;

    let stream = agent
        .reply(
            Message::user().with_text("Where is top_words defined?"),
            SessionConfig {
                id: session.id.clone(),
                schedule_id: None,
                max_turns: Some(2),
                retry_config: None,
            },
            None,
        )
        .await
        .unwrap();
    tokio::pin!(stream);
    while stream.next().await.is_some() {}

    let system = provider
        .system_prompts
        .lock()
        .unwrap()
        .first()
        .cloned()
        .expect("the turn must reach the provider");
    system
}

#[tokio::test]
async fn both_agent_loops_send_a_delegate_only_its_own_prompt() {
    let legacy = system_prompt_seen_with_an_override(None).await;
    let state_machine = system_prompt_seen_with_an_override(Some("1")).await;

    assert!(legacy.starts_with(SUBAGENT_PROMPT), "{legacy}");
    assert_eq!(
        legacy, state_machine,
        "the state machine must not append the parent's extension instructions"
    );
}
