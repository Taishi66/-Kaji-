//! The inference that requested a tool was paid for even when the user cancels
//! the tool: both agent loops must count its usage (AGENTS.md parity).

kaji_test_support::isolated_home!();

use async_trait::async_trait;
use futures::StreamExt;
use kaji::agents::{Agent, AgentConfig, AgentEvent, KajiPlatform, SessionConfig};
use kaji::config::permission::PermissionManager;
use kaji::config::KajiMode;
use kaji::conversation::message::{Message, MessageContent};
use kaji::providers::base::{MessageStream, Provider};
use kaji::session::session_manager::SessionType;
use kaji::session::SessionManager;
use kaji_providers::conversation::token_usage::{ProviderUsage, Usage};
use kaji_providers::errors::ProviderError;
use kaji_providers::model::ModelConfig;
use rmcp::model::{CallToolRequestParams, Tool};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const INPUT_TOKENS: i32 = 10_993;
const OUTPUT_TOKENS: i32 = 44;

#[derive(Clone, Copy)]
enum UsageTiming {
    Immediate,
    After(Duration),
    Never,
}

/// Streams a tool call, then the usage of that inference in a final chunk,
/// the way OpenAI-compatible providers report it.
struct ToolCallingProvider(UsageTiming);

#[async_trait]
impl Provider for ToolCallingProvider {
    fn get_name(&self) -> &str {
        "tool-calling"
    }

    async fn stream(
        &self,
        _model_config: &ModelConfig,
        _system: &str,
        _messages: &[Message],
        _tools: &[Tool],
    ) -> Result<MessageStream, ProviderError> {
        let call = Message::assistant()
            .with_tool_request("call-1", Ok(CallToolRequestParams::new("developer__shell")));
        let usage = ProviderUsage::new(
            "mock-model".to_string(),
            Usage::new(Some(INPUT_TOKENS), Some(OUTPUT_TOKENS), None),
        );
        let timing = self.0;
        let usage = futures::stream::once(async move {
            match timing {
                UsageTiming::Immediate => {}
                UsageTiming::After(delay) => tokio::time::sleep(delay).await,
                UsageTiming::Never => futures::future::pending::<()>().await,
            }
            Ok((None, Some(usage)))
        });
        Ok(Box::pin(
            futures::stream::iter([Ok((Some(call), None))]).chain(usage),
        ))
    }
}

async fn input_tokens_after_cancelling_the_tool(
    state_machine: Option<&str>,
    timing: UsageTiming,
) -> Option<i32> {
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
        KajiMode::Auto,
        true,
        KajiPlatform::KajiCli,
    ));
    let session = session_manager
        .create_session(
            working_dir,
            "cancelled-tool-usage".to_string(),
            SessionType::Hidden,
            KajiMode::Auto,
        )
        .await
        .unwrap();
    agent
        .update_provider(
            Arc::new(ToolCallingProvider(timing)),
            ModelConfig::new("mock-model"),
            &session.id,
        )
        .await
        .unwrap();

    let cancel = CancellationToken::new();
    let stream = agent
        .reply(
            Message::user().with_text("run the long command"),
            SessionConfig {
                id: session.id.clone(),
                schedule_id: None,
                max_turns: Some(3),
                retry_config: None,
            },
            Some(cancel.clone()),
        )
        .await
        .unwrap();
    tokio::pin!(stream);
    while let Some(event) = stream.next().await {
        if let Ok(AgentEvent::Message(message)) = event {
            if message
                .content
                .iter()
                .any(|content| matches!(content, MessageContent::ToolRequest(_)))
            {
                cancel.cancel();
            }
        }
    }

    session_manager
        .get_session(&session.id, false)
        .await
        .unwrap()
        .accumulated_usage
        .input_tokens
}

#[tokio::test]
async fn both_agent_loops_count_the_inference_before_a_cancelled_tool() {
    for timing in [
        UsageTiming::Immediate,
        UsageTiming::After(Duration::from_millis(200)),
    ] {
        assert_eq!(
            input_tokens_after_cancelling_the_tool(None, timing).await,
            Some(INPUT_TOKENS),
            "legacy loop"
        );
        assert_eq!(
            input_tokens_after_cancelling_the_tool(Some("1"), timing).await,
            Some(INPUT_TOKENS),
            "state machine"
        );
    }
}

/// A cancel does not wait on a usage chunk that never comes.
#[tokio::test]
async fn both_agent_loops_bound_the_wait_for_a_usage_that_never_comes() {
    for state_machine in [None, Some("1")] {
        let started = std::time::Instant::now();
        input_tokens_after_cancelling_the_tool(state_machine, UsageTiming::Never).await;
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{state_machine:?} waited {:?}",
            started.elapsed()
        );
    }
}

/// A provider that never reports the usage of a cancelled inference still
/// charged for it: both loops fall back to the estimate they use for any
/// inference without reported usage, rather than counting nothing.
#[tokio::test]
async fn both_agent_loops_estimate_a_cancelled_inference_whose_usage_never_comes() {
    for state_machine in [None, Some("1")] {
        let input_tokens =
            input_tokens_after_cancelling_the_tool(state_machine, UsageTiming::Never).await;
        assert!(
            input_tokens.is_some_and(|tokens| tokens > 0),
            "{state_machine:?} counted {input_tokens:?}"
        );
    }
}
