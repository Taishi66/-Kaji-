//! A tool call can hold a session-store transaction across its own awaits (a
//! synchronous delegation does: the subagent persists its messages inside the
//! parent's tool call) while the agent loop journals the notification that
//! same call sent. Both loops must let the call commit on its own.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use async_trait::async_trait;
use futures::StreamExt;
use rmcp::model::{
    CallToolResult, ContentBlock, CustomNotification, Implementation, InitializeResult, JsonObject,
    ListToolsResult, ServerCapabilities, ServerNotification, Tool,
};
use serde_json::json;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::agent_reply::agent_with_dummy_api;
use crate::agents::mcp_client::{Error as McpError, McpClientTrait};
use crate::agents::tool_execution::ToolCallContext;
use crate::agents::{Agent, AgentEvent, ExtensionConfig, LiveTurn, SessionConfig};
use crate::config::KajiMode;
use crate::session::SessionManager;

const HOLD: &str = "locker__hold";
const RELEASED: &str = "transaction committed";

struct Locker {
    info: InitializeResult,
    sessions: Arc<SessionManager>,
    subscribers: Mutex<Vec<mpsc::Sender<ServerNotification>>>,
    opened: Arc<tokio::sync::Notify>,
    hold: Duration,
}

#[async_trait]
impl McpClientTrait for Locker {
    async fn list_tools(
        &self,
        _session_id: &str,
        _next_cursor: Option<String>,
        _cancel_token: CancellationToken,
    ) -> Result<ListToolsResult, McpError> {
        Ok(ListToolsResult::with_all_items(vec![Tool::new(
            "hold",
            "Notify, then write to the session store in a transaction",
            Arc::new(json!({ "type": "object" }).as_object().unwrap().clone()),
        )]))
    }

    async fn call_tool(
        &self,
        _ctx: &ToolCallContext,
        _name: &str,
        _arguments: Option<JsonObject>,
        _cancel_token: CancellationToken,
    ) -> Result<CallToolResult, McpError> {
        let pool = self.sessions.storage().pool().await.unwrap();
        let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
        self.opened.notify_one();
        let notification = ServerNotification::CustomNotification(CustomNotification::new(
            "locker/writing".to_string(),
            None,
        ));
        let subscribers = self.subscribers.lock().unwrap().clone();
        for subscriber in subscribers {
            subscriber.try_send(notification.clone()).unwrap();
        }
        sqlx::query("SELECT COUNT(*) FROM sessions")
            .execute(&mut *transaction)
            .await
            .unwrap();
        tokio::task::yield_now().await;
        tokio::time::sleep(self.hold).await;
        transaction.commit().await.unwrap();
        Ok(CallToolResult::success(vec![ContentBlock::text(RELEASED)]))
    }

    fn get_info(&self) -> Option<&InitializeResult> {
        Some(&self.info)
    }

    async fn subscribe(&self) -> mpsc::Receiver<ServerNotification> {
        let (tx, rx) = mpsc::channel(8);
        self.subscribers.lock().unwrap().push(tx);
        rx
    }
}

async fn add_locker(agent: &Agent, hold: Duration) -> Arc<tokio::sync::Notify> {
    let opened = Arc::new(tokio::sync::Notify::new());
    let locker = Arc::new(Locker {
        info: InitializeResult::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(
                "locker".to_string(),
                "test".to_string(),
            )),
        sessions: agent.config.session_manager.clone(),
        subscribers: Mutex::new(Vec::new()),
        opened: opened.clone(),
        hold,
    });
    agent
        .extension_manager
        .add_client(
            "locker".into(),
            ExtensionConfig::Platform {
                name: "locker".into(),
                description: "Fixture holding a store transaction".into(),
                display_name: None,
                bundled: None,
                available_tools: vec![],
            },
            locker.clone(),
            locker.get_info().cloned(),
            None,
        )
        .await;
    opened
}

#[tokio::test]
async fn a_tool_call_commits_while_the_loop_journals_its_notification() -> Result<()> {
    for state_machine in [None, Some("1")] {
        let _guard = env_lock::lock_env([("KAJI_STATE_MACHINE", state_machine)]);
        let (agent, api, session_id, _root) = agent_with_dummy_api().await?;
        add_locker(&agent, Duration::ZERO).await;
        api.on("write under a lock").call(HOLD, json!({}));
        api.on(RELEASED).reply("lock released");
        api.on_system("You are the memory curator").reply("[]");

        let started = Instant::now();
        let stream = agent
            .reply(
                crate::conversation::message::Message::user().with_text("write under a lock"),
                SessionConfig {
                    id: session_id.clone(),
                    schedule_id: None,
                    max_turns: Some(3),
                    retry_config: None,
                },
                None,
            )
            .await?;
        let events: Vec<_> = tokio::time::timeout(Duration::from_secs(60), stream.collect())
            .await
            .expect("the turn must end");
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(10),
            "{state_machine:?}: the turn waited {elapsed:?} on the session store"
        );
        assert!(events.iter().any(|event| matches!(
            event,
            Ok(AgentEvent::Message(message)) if message.as_concat_text().contains("lock released")
        )));
        let journaled = agent
            .config
            .session_manager
            .session_events(&session_id)
            .await?
            .into_iter()
            .filter(|event| event.kind == "mcp_notification")
            .count();
        assert_eq!(journaled, 1, "{state_machine:?}");
    }
    Ok(())
}

/// A consumer that writes to the store while the turn is suspended inside a
/// tool's transaction (the TUI switching modes mid-turn, for instance) must
/// not wait out the busy timeout: the turn keeps running while it writes.
#[tokio::test]
async fn a_consumer_writes_while_the_turn_holds_a_transaction() -> Result<()> {
    for state_machine in [None, Some("1")] {
        let _guard = env_lock::lock_env([("KAJI_STATE_MACHINE", state_machine)]);
        let (agent, api, session_id, _root) = agent_with_dummy_api().await?;
        let opened = add_locker(&agent, Duration::from_millis(200)).await;
        api.on("write under a lock").call(HOLD, json!({}));
        api.on(RELEASED).reply("lock released");
        api.on_system("You are the memory curator").reply("[]");

        let stream = agent
            .reply(
                crate::conversation::message::Message::user().with_text("write under a lock"),
                SessionConfig {
                    id: session_id.clone(),
                    schedule_id: None,
                    max_turns: Some(3),
                    retry_config: None,
                },
                None,
            )
            .await?;
        let mut turn = LiveTurn::new(stream);
        let mut events = Vec::new();
        let opened = opened.notified();
        tokio::pin!(opened);
        loop {
            tokio::select! {
                biased;
                _ = &mut opened => break,
                event = turn.next() => events.push(event.expect("the turn ends after the tool")),
            }
        }

        let started = Instant::now();
        tokio::time::timeout(
            Duration::from_secs(10),
            turn.alongside(agent.update_kaji_mode(KajiMode::Approve, &session_id)),
        )
        .await
        .unwrap_or_else(|_| panic!("{state_machine:?}: the write waited on the turn"))?;
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{state_machine:?}: the write took {:?}",
            started.elapsed()
        );

        while let Some(event) = tokio::time::timeout(Duration::from_secs(60), turn.next()).await? {
            events.push(event);
        }
        assert!(events.iter().any(|event| matches!(
            event,
            Ok(AgentEvent::Message(message)) if message.as_concat_text().contains("lock released")
        )));
        assert_eq!(
            agent
                .config
                .session_manager
                .get_session(&session_id, false)
                .await?
                .kaji_mode,
            KajiMode::Approve,
            "{state_machine:?}"
        );
    }
    Ok(())
}
