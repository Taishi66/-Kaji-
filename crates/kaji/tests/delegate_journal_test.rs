//! A synchronous delegation runs its subagent inside the parent's tool call.
//! The subagent writes to the same session store while the parent journals the
//! notifications it forwards: neither may wait on a transaction the other left
//! open (AGENTS.md parity, both agent loops).

kaji_test_support::isolated_home!();

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::StreamExt;
use kaji::agents::{Agent, AgentConfig, ExtensionConfig, KajiPlatform, SessionConfig};
use kaji::config::permission::PermissionManager;
use kaji::config::KajiMode;
use kaji::conversation::message::{Message, MessageContent};
use kaji::providers::base::{stream_from_single_message, MessageStream, Provider};
use kaji::session::session_manager::SessionType;
use kaji::session::SessionManager;
use kaji_providers::conversation::token_usage::ProviderUsage;
use kaji_providers::errors::ProviderError;
use kaji_providers::model::ModelConfig;
use rmcp::model::{CallToolRequestParams, Tool};
use rmcp::object;

const PROVIDER: &str = "delegating-fixture";
const CHILD_TASK: &str = "child task: call the missing tool";

/// Plays both sides of the delegation, keyed on the last message it is sent.
struct DelegatingProvider;

#[async_trait]
impl Provider for DelegatingProvider {
    fn get_name(&self) -> &str {
        PROVIDER
    }

    async fn stream(
        &self,
        _model: &ModelConfig,
        _system: &str,
        messages: &[Message],
        _tools: &[Tool],
    ) -> Result<MessageStream, ProviderError> {
        let answered = messages
            .last()
            .into_iter()
            .flat_map(|message| &message.content)
            .find_map(|content| match content {
                MessageContent::ToolResponse(response) => Some(response.id.as_str()),
                _ => None,
            });
        let asked = |text: &str| {
            messages
                .iter()
                .any(|message| message.as_concat_text().contains(text))
        };
        let message = match answered {
            Some("child-call") => Message::assistant().with_text("child done"),
            Some(_) => Message::assistant().with_text("parent done"),
            None if asked(CHILD_TASK) => Message::assistant()
                .with_tool_request("child-call", Ok(CallToolRequestParams::new("missing_tool"))),
            None => Message::assistant().with_tool_request(
                "delegate-call",
                Ok(CallToolRequestParams::new("delegate")
                    .with_arguments(object!({ "instructions": CHILD_TASK }))),
            ),
        };
        Ok(stream_from_single_message(
            message,
            ProviderUsage::new("fixture".into(), Default::default()),
        ))
    }
}

async fn delegate_once(state_machine: Option<&str>) -> Duration {
    let tmp = tempfile::tempdir().unwrap();
    let _guard = env_lock::lock_env([
        ("KAJI_PATH_ROOT", Some(tmp.path().to_str().unwrap())),
        (
            "KAJI_MEMORY_DIR",
            Some(tmp.path().join("memory").to_str().unwrap()),
        ),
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
            "delegate-journal".to_string(),
            SessionType::User,
            KajiMode::Auto,
        )
        .await
        .unwrap();
    agent
        .update_provider(
            Arc::new(DelegatingProvider),
            ModelConfig::new("fixture"),
            &session.id,
        )
        .await
        .unwrap();
    agent
        .add_extension(
            ExtensionConfig::Platform {
                name: "summon".into(),
                description: String::new(),
                display_name: None,
                bundled: None,
                available_tools: Vec::new(),
            },
            &session.id,
        )
        .await
        .unwrap();

    let started = Instant::now();
    let stream = agent
        .reply(
            Message::user().with_text("delegate the work"),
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
    let mut texts = Vec::new();
    while let Some(event) = stream.next().await {
        if let kaji::agents::AgentEvent::Message(message) = event.unwrap() {
            texts.push(message.as_concat_text());
        }
    }
    let elapsed = started.elapsed();
    assert!(
        texts.iter().any(|text| text.contains("parent done")),
        "{state_machine:?}: the parent never finished: {texts:?}"
    );
    let notifications = session_manager
        .session_events(&session.id)
        .await
        .unwrap()
        .into_iter()
        .filter(|event| {
            event.kind == "mcp_notification" && event.payload_json.contains("missing_tool")
        })
        .count();
    assert!(
        notifications > 0,
        "{state_machine:?}: the forwarded subagent tool call is missing from the journal"
    );
    elapsed
}

/// A nested agent turn runs on the stack of its parent's: the CLI gives its
/// runtime 8 MiB, the default test thread overflows in debug builds.
fn on_cli_sized_stack<Test: std::future::Future<Output = ()> + 'static>(test: fn() -> Test) {
    let handle = std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn(move || {
            tokio::runtime::Builder::new_multi_thread()
                .thread_stack_size(8 * 1024 * 1024)
                .enable_all()
                .build()
                .unwrap()
                .block_on(test())
        })
        .unwrap();
    if let Err(panic) = handle.join() {
        std::panic::resume_unwind(panic);
    }
}

#[test]
fn a_synchronous_delegation_never_waits_on_the_session_store() {
    on_cli_sized_stack(|| async {
        for state_machine in [None, Some("1")] {
            for _ in 0..5 {
                let elapsed = delegate_once(state_machine).await;
                assert!(
                    elapsed < Duration::from_secs(10),
                    "{state_machine:?}: the turn froze for {elapsed:?}"
                );
            }
        }
    });
}
