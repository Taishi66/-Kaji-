//! Behaviours both agent loops must share, run on the same scripted provider
//! with and without `KAJI_STATE_MACHINE`.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use futures::StreamExt;
use rmcp::model::Tool;
use tokio_util::sync::CancellationToken;

use crate::agents::{Agent, AgentConfig, AgentEvent, KajiPlatform, SessionConfig};
use crate::config::permission::PermissionManager;
use crate::config::KajiMode;
use crate::conversation::message::{Message, MessageContent, SystemNotificationType};
use crate::providers::base::{stream_from_single_message, MessageStream, Provider};
use crate::session::{SessionManager, SessionType};
use kaji_providers::conversation::token_usage::{ProviderUsage, Usage};
use kaji_providers::errors::ProviderError;
use kaji_providers::model::ModelConfig;

const TOP_UP_URL: &str = "https://example.com/top-up";

#[derive(Clone)]
enum Answer {
    CreditsExhausted,
}

/// Answers each call with the next scripted answer, then `then` forever.
/// Background memory curation is answered aside so it never shifts the script.
struct ScriptedProvider {
    script: Mutex<VecDeque<Answer>>,
    then: Answer,
    calls: AtomicUsize,
}

impl ScriptedProvider {
    fn new(script: impl IntoIterator<Item = Answer>, then: Answer) -> Arc<Self> {
        Arc::new(Self {
            script: Mutex::new(script.into_iter().collect()),
            then,
            calls: AtomicUsize::new(0),
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

fn usage() -> ProviderUsage {
    ProviderUsage::new(
        "mock-model".to_string(),
        Usage::new(Some(10), Some(5), Some(15)),
    )
}

#[async_trait::async_trait]
impl Provider for ScriptedProvider {
    fn get_name(&self) -> &str {
        "scripted"
    }

    async fn stream(
        &self,
        _model_config: &ModelConfig,
        system_prompt: &str,
        _messages: &[Message],
        _tools: &[Tool],
    ) -> Result<MessageStream, ProviderError> {
        if system_prompt.contains("memory curator") {
            return Ok(stream_from_single_message(
                Message::assistant().with_text("[]"),
                usage(),
            ));
        }
        self.calls.fetch_add(1, Ordering::SeqCst);
        let answer = self
            .script
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| self.then.clone());
        match answer {
            Answer::CreditsExhausted => Err(ProviderError::CreditsExhausted {
                details: "no credits left".to_string(),
                top_up_url: Some(TOP_UP_URL.to_string()),
            }),
        }
    }
}

async fn agent_with_provider(
    provider: Arc<dyn Provider>,
) -> Result<(Agent, String, tempfile::TempDir)> {
    crate::kaji::isolate_test_memory_dir();
    let temp_dir = tempfile::tempdir()?;
    let session_manager = Arc::new(SessionManager::new(temp_dir.path().to_path_buf()));
    let session = session_manager
        .create_session(
            temp_dir.path().to_path_buf(),
            "loop-parity".to_string(),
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
        .update_provider(provider, ModelConfig::new("mock-model"), &session.id)
        .await?;
    Ok((agent, session.id, temp_dir))
}

struct Turn {
    emitted: Vec<Message>,
    persisted: Vec<Message>,
}

async fn run_turn(agent: &Agent, session_id: &str, max_turns: u32) -> Result<Turn> {
    let config = SessionConfig {
        id: session_id.to_string(),
        schedule_id: None,
        max_turns: Some(max_turns),
        retry_config: None,
    };
    let mut stream = agent
        .reply(
            Message::user().with_text("Hi"),
            config,
            Some(CancellationToken::new()),
        )
        .await?;
    let mut emitted = Vec::new();
    tokio::time::timeout(Duration::from_secs(30), async {
        while let Some(event) = stream.next().await {
            if let AgentEvent::Message(message) = event? {
                emitted.push(message);
            }
        }
        anyhow::Ok(())
    })
    .await??;
    drop(stream);
    let persisted = agent
        .config
        .session_manager
        .get_session(session_id, true)
        .await?
        .conversation
        .map(|conversation| conversation.messages().to_vec())
        .unwrap_or_default();
    Ok(Turn { emitted, persisted })
}

/// Exhausted credits end the turn on the notification the CLI and ACP render
/// with its top-up link, never on a generic provider error.
#[tokio::test]
async fn exhausted_credits_show_the_top_up_notification_in_both_engines() -> Result<()> {
    for state_machine in [None, Some("1")] {
        let _guard = env_lock::lock_env([("KAJI_STATE_MACHINE", state_machine)]);
        let engine = format!("engine={state_machine:?}");
        let provider = ScriptedProvider::new([], Answer::CreditsExhausted);
        let (agent, session_id, _root) = agent_with_provider(provider.clone()).await?;

        let turn = run_turn(&agent, &session_id, 10).await?;

        assert_eq!(provider.calls(), 1, "{engine}");
        let notifications: Vec<_> = turn
            .emitted
            .iter()
            .flat_map(|message| &message.content)
            .filter_map(|content| match content {
                MessageContent::SystemNotification(notification)
                    if notification.notification_type
                        == SystemNotificationType::CreditsExhausted =>
                {
                    Some(notification)
                }
                _ => None,
            })
            .collect();
        let [notification] = notifications.as_slice() else {
            panic!("{engine}: {:?}", turn.emitted);
        };
        assert_eq!(
            notification.msg,
            "Please add credits to your account, then resend your message to continue.",
            "{engine}"
        );
        assert_eq!(
            notification
                .data
                .as_ref()
                .and_then(|data| data.get("top_up_url"))
                .and_then(serde_json::Value::as_str),
            Some(TOP_UP_URL),
            "{engine}"
        );
        assert!(
            turn.emitted
                .iter()
                .all(|message| message.error_kind().is_none()),
            "{engine}: {:?}",
            turn.emitted
        );
        assert!(
            turn.persisted
                .iter()
                .all(|message| message.error_kind().is_none()),
            "{engine}: {:?}",
            turn.persisted
        );
    }
    Ok(())
}
