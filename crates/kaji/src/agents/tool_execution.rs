use async_stream::try_stream;
use futures::stream::{self, BoxStream};
use futures::{Stream, StreamExt};
use rmcp::model::CallToolResult;
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use std::path::PathBuf;
use std::sync::Arc;

use crate::conversation::message::Message;
use crate::mcp_utils::ToolResult;
use crate::permission::grant_decision::apply_grant_decision;
use crate::replay::cursor::EventCursor;
use crate::replay::record::{ToolCapture, TurnRecorder};
use rmcp::model::{ContentBlock, ServerNotification};

#[derive(Clone)]
pub(crate) struct ToolCallNotificationEmitter {
    sender: mpsc::Sender<ServerNotification>,
}

impl ToolCallNotificationEmitter {
    pub(crate) fn new(sender: mpsc::Sender<ServerNotification>) -> Self {
        Self { sender }
    }

    pub(crate) fn emit_best_effort(&self, notification: ServerNotification) {
        // Do not let a slow notification consumer delay tool execution.
        let _ = self.sender.try_send(notification);
    }
}

/// Context passed through the tool call dispatch chain.
#[derive(Clone)]
pub struct ToolCallContext {
    pub session_id: String,
    pub working_dir: Option<PathBuf>,
    pub tool_call_request_id: Option<String>,
    notification_emitter: Option<ToolCallNotificationEmitter>,
    turn_recorder: Option<Arc<TurnRecorder>>,
    replay_cursor: Option<Arc<EventCursor>>,
    permission_checked: bool,
}

impl ToolCallContext {
    pub fn new(
        session_id: String,
        working_dir: Option<PathBuf>,
        tool_call_request_id: Option<String>,
    ) -> Self {
        Self {
            session_id,
            working_dir,
            tool_call_request_id,
            notification_emitter: None,
            turn_recorder: None,
            replay_cursor: None,
            permission_checked: false,
        }
    }

    /// Set by the agent loops only, for a call the permission inspector let
    /// through (allowed, or confirmed by a person). Tools that must never run
    /// unconfirmed refuse a call without it, whatever path dispatched it.
    pub(crate) fn with_permission_checked(mut self, checked: bool) -> Self {
        self.permission_checked = checked;
        self
    }

    pub fn permission_checked(&self) -> bool {
        self.permission_checked
    }

    pub fn working_dir_str(&self) -> Option<&str> {
        self.working_dir.as_ref().and_then(|p| p.to_str())
    }

    pub(crate) fn with_notification_emitter(
        mut self,
        notification_emitter: ToolCallNotificationEmitter,
    ) -> Self {
        self.notification_emitter = Some(notification_emitter);
        self
    }

    pub(crate) fn notification_emitter(&self) -> Option<&ToolCallNotificationEmitter> {
        self.notification_emitter.as_ref()
    }

    pub(crate) fn with_turn_recorder(mut self, turn_recorder: Option<Arc<TurnRecorder>>) -> Self {
        self.turn_recorder = turn_recorder;
        self
    }

    /// Branche le journal d'un tour rejoué : sa présence seule fait servir le
    /// `tool_result` enregistré au lieu d'exécuter l'outil.
    pub(crate) fn with_replay_cursor(mut self, replay_cursor: Option<Arc<EventCursor>>) -> Self {
        self.replay_cursor = replay_cursor;
        self
    }

    pub(crate) fn replay_cursor(&self) -> Option<&Arc<EventCursor>> {
        self.replay_cursor.as_ref()
    }

    /// Present only for a dispatch that both belongs to a recorded turn and
    /// carries the correlation id the replay will address the result by.
    pub(crate) fn tool_capture(&self) -> Option<ToolCapture> {
        Some(
            self.turn_recorder
                .as_ref()?
                .tool_capture(self.tool_call_request_id.as_deref()?),
        )
    }
}

// ToolCallResult combines the result of a tool call with an optional notification stream that
// can be used to receive notifications from the tool.
pub struct ToolCallResult {
    pub result: Box<dyn Future<Output = ToolResult<rmcp::model::CallToolResult>> + Send + Unpin>,
    pub notification_stream: Option<Box<dyn Stream<Item = ServerNotification> + Send + Unpin>>,
    pub action_required_stream: Option<Box<dyn Stream<Item = Message> + Send + Unpin>>,
}

impl From<ToolResult<rmcp::model::CallToolResult>> for ToolCallResult {
    fn from(result: ToolResult<rmcp::model::CallToolResult>) -> Self {
        Self {
            result: Box::new(futures::future::ready(result)),
            notification_stream: None,
            action_required_stream: None,
        }
    }
}

use crate::agents::Agent;
use crate::conversation::message::ToolRequest;
use crate::session::Session;
use crate::tool_inspection::get_security_finding_id_from_results;

pub(super) enum ToolStreamItem<T> {
    ActionRequired(Message),
    Message(ServerNotification),
    Result(T),
}

pub(super) type ToolStream =
    Pin<Box<dyn Stream<Item = ToolStreamItem<ToolResult<CallToolResult>>> + Send>>;

pub(super) fn tool_stream<S, A, F>(rx: S, action_required_rx: A, done: F) -> ToolStream
where
    S: Stream<Item = ServerNotification> + Send + Unpin + 'static,
    A: Stream<Item = Message> + Send + Unpin + 'static,
    F: Future<Output = ToolResult<CallToolResult>> + Send + 'static,
{
    Box::pin(async_stream::stream! {
        tokio::pin!(done);
        let mut rx = rx;
        let mut action_required_rx = action_required_rx;

        loop {
            tokio::select! {
                Some(msg) = action_required_rx.next() => {
                    yield ToolStreamItem::ActionRequired(msg);
                }
                Some(msg) = rx.next() => {
                    yield ToolStreamItem::Message(msg);
                }
                r = &mut done => {
                    yield ToolStreamItem::Result(r);
                    break;
                }
            }
        }
    })
}

pub const INTERRUPTED_RESPONSE: &str = "Tool call was interrupted before completing";

/// A cancel reaches the running tools through their own token: they stop their
/// work (a shell kills its process group) and still report what they did before
/// the cut. Both agent loops keep driving the tool futures this long after the
/// cancel so that report and the cleanup are not dropped with the futures.
const TOOL_RESULTS_AFTER_CANCEL_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

pub(crate) async fn tool_results_cut_off(cancel: CancellationToken) {
    cancel.cancelled().await;
    tokio::time::sleep(TOOL_RESULTS_AFTER_CANCEL_WAIT).await;
}

pub(crate) fn interrupted_tool_result() -> ToolResult<CallToolResult> {
    Ok(CallToolResult::error(vec![ContentBlock::text(
        INTERRUPTED_RESPONSE,
    )]))
}

pub const DECLINED_RESPONSE: &str = "The user has declined to run this tool. \
    DO NOT attempt to call this tool again. \
    If there are no alternative methods to proceed, clearly explain the situation and STOP.";

/// The result a declined call returns: the refusal, then what the denial
/// adds, such as the reason the user typed.
pub fn declined_response(note: Option<&str>) -> String {
    match note {
        Some(note) => format!("{DECLINED_RESPONSE}\n{note}"),
        None => DECLINED_RESPONSE.to_string(),
    }
}

/// How the reason the user gave for a denial reaches the model.
pub fn user_reason_note(reason: &str) -> String {
    format!("The user's reason for declining: {reason}")
}

pub const CHAT_MODE_TOOL_SKIPPED_RESPONSE: &str = "Let the user know the tool call was skipped in kaji chat mode. \
                                        DO NOT apologize for skipping the tool call. DO NOT say sorry. \
                                        Provide an explanation of what the tool call would do, structured as a \
                                        plan for the user. Again, DO NOT apologize. \
                                        **Example Plan:**\n \
                                        1. **Identify Task Scope** - Determine the purpose and expected outcome.\n \
                                        2. **Outline Steps** - Break down the steps.\n \
                                        If needed, adjust the explanation based on user preferences or questions.";

impl Agent {
    pub(super) fn handle_approval_tool_requests<'a>(
        &'a self,
        tool_requests: &'a [ToolRequest],
        tool_futures: &'a mut Vec<(String, ToolStream)>,
        request_to_response_map: &'a mut HashMap<String, Message>,
        cancellation_token: Option<CancellationToken>,
        session: &'a Session,
        inspection_results: &'a [crate::tool_inspection::InspectionResult],
    ) -> BoxStream<'a, anyhow::Result<Message>> {
        try_stream! {
        let cancel = cancellation_token.clone().unwrap_or_default();
        for request in tool_requests.iter() {
            if cancel.is_cancelled() {
                break;
            }
            if let Ok(tool_call) = request.tool_call.clone() {
                let security_message = inspection_results.iter()
                    .find(|result| result.tool_request_id == request.id)
                    .and_then(|result| {
                        if let crate::tool_inspection::InspectionAction::RequireApproval(Some(message)) = &result.action {
                            Some(message.clone())
                        } else {
                            None
                        }
                    });

                let confirmation_rx = self.tool_confirmation_router.register(request.id.clone()).await;

                let action_required_msg = Message::assistant()
                    .with_action_required(
                        request.id.clone(),
                        tool_call.name.to_string().clone(),
                        tool_call.arguments.clone().unwrap_or_default(),
                        security_message,
                    )
                    .user_only();
                yield action_required_msg;

                let confirmation = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    answer = confirmation_rx => answer,
                }.map_err(|_| anyhow::anyhow!("Confirmation channel closed for request {}", request.id))?;
                crate::error_journal::user_answer(
                    crate::telemetry_metrics::AgentLoop::Legacy,
                    &tool_call.name,
                    &confirmation.permission,
                );

                if let Some(finding_id) = get_security_finding_id_from_results(&request.id, inspection_results) {
                    let action = if confirmation.permission.allows_execution() { "ALLOW" } else { "BLOCK" };
                    tracing::info!(
                        monotonic_counter.kaji.prompt_injection_user_decisions = 1,
                        kaji.permission.decision = if confirmation.permission.allows_execution() { "allowed" } else { "denied" },
                        security.event_type = "user_decision",
                        security.action = action,
                        user.decision = ?confirmation.permission,
                        "security finding: user decision counted"
                    );
                    tracing::info!(
                        security.event_type = "user_decision",
                        security.action = action,
                        security.finding_id = %finding_id,
                        tool.request_id = %request.id,
                        user.decision = ?confirmation.permission,
                        "security finding: user decision"
                    );
                }

                apply_grant_decision(
                    &self.tool_inspection_manager,
                    &tool_call.name,
                    tool_call.arguments.as_ref(),
                    &confirmation.permission,
                    &session.id,
                ).await;

                if confirmation.permission.allows_execution() {
                    let (req_id, tool_result) = self.dispatch_tool_call(tool_call.clone(), request.id.clone(), cancellation_token.clone(), session).await;

                    tool_futures.push((req_id, match tool_result {
                        Ok(result) => tool_stream(
                            result.notification_stream.unwrap_or_else(|| Box::new(stream::empty())),
                            result.action_required_stream.unwrap_or_else(|| Box::new(stream::empty())),
                            result.result,
                        ),
                        Err(e) => tool_stream(
                            Box::new(stream::empty()),
                            Box::new(stream::empty()),
                            futures::future::ready(Err(e)),
                        ),
                    }));
                } else {
                    if let Some(response) = request_to_response_map.get_mut(&request.id) {
                        response.add_tool_response_with_metadata(
                            request.id.clone(),
                            Ok(CallToolResult::error(vec![ContentBlock::text(declined_response(
                                self.tool_confirmation_router.take_denial_note(&request.id).as_deref(),
                            ))])),
                            request.metadata.as_ref(),
                        );
                    }
                }
            }
        }
    }.boxed()
    }

    pub(crate) fn handle_frontend_tool_request<'a>(
        &'a self,
        tool_request: &'a ToolRequest,
        message_tool_response: &'a mut Message,
    ) -> BoxStream<'a, anyhow::Result<Message>> {
        try_stream! {
                if let Ok(tool_call) = tool_request.tool_call.clone() {
                    if self.is_frontend_tool(&tool_call.name).await {
                        yield Message::assistant().with_frontend_tool_request(
                            tool_request.id.clone(),
                            Ok(tool_call.clone())
                        );

                        if let Some((id, result)) = self.tool_result_rx.lock().await.recv().await {
                            message_tool_response.add_tool_response_with_metadata(
                                id,
                                result,
                                tool_request.metadata.as_ref(),
                            );
                        }
                    }
            }
        }
        .boxed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::{AgentConfig, AgentEvent, KajiPlatform, SessionConfig};
    use crate::config::permission::PermissionManager;
    use crate::config::KajiMode;
    use crate::conversation::message::{ActionRequiredData, MessageContent};
    use crate::permission::permission_confirmation::PrincipalType;
    use crate::permission::{Permission, PermissionConfirmation};
    use crate::session::session_manager::SessionType;
    use crate::session::SessionManager;
    use futures::StreamExt;
    use kaji_providers::base::{stream_from_single_message, MessageStream, Provider};
    use kaji_providers::conversation::token_usage::{ProviderUsage, Usage};
    use kaji_providers::errors::ProviderError;
    use kaji_providers::model::ModelConfig;
    use rmcp::model::{CallToolRequestParams, Tool};
    use rmcp::object;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex as StdMutex};

    struct ScriptedProvider {
        responses: StdMutex<VecDeque<Message>>,
    }

    impl ScriptedProvider {
        fn new(responses: Vec<Message>) -> Self {
            Self {
                responses: StdMutex::new(responses.into()),
            }
        }
    }

    #[async_trait::async_trait]
    impl Provider for ScriptedProvider {
        fn get_name(&self) -> &str {
            "scripted"
        }

        async fn stream(
            &self,
            _: &ModelConfig,
            _: &str,
            _: &[Message],
            _: &[Tool],
        ) -> std::result::Result<MessageStream, ProviderError> {
            let message = self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Message::assistant().with_text("nothing left to do"));
            let usage = ProviderUsage::new("scripted".to_string(), Usage::default());
            Ok(stream_from_single_message(message, usage))
        }
    }

    struct Approval {
        agent: Agent,
        permission_manager: Arc<PermissionManager>,
        session_id: String,
    }

    async fn approve_shell_call(command: &str, permission: Permission) -> Approval {
        let permission_manager =
            Arc::new(PermissionManager::new(tempfile::tempdir().unwrap().keep()));
        let session_manager = Arc::new(SessionManager::new(tempfile::tempdir().unwrap().keep()));
        let agent = Agent::with_config(AgentConfig::new(
            Arc::clone(&session_manager),
            Arc::clone(&permission_manager),
            None,
            KajiMode::Approve,
            true,
            KajiPlatform::KajiCli,
        ));
        let session = session_manager
            .create_session(
                PathBuf::default(),
                "legacy-approval".to_string(),
                SessionType::Hidden,
                KajiMode::Approve,
            )
            .await
            .unwrap();

        crate::agents::offered_tools_fixture::offer_tools(&agent, "developer", &["shell"]).await;
        let tool_call =
            CallToolRequestParams::new("shell").with_arguments(object!({ "command": command }));
        let provider = Arc::new(ScriptedProvider::new(vec![
            Message::assistant().with_tool_request("call-1", Ok(tool_call))
        ]));
        agent
            .update_provider(provider, ModelConfig::new("scripted-model"), &session.id)
            .await
            .unwrap();

        {
            let stream = agent
                .reply(
                    Message::user().with_text("run it"),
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

            while let Some(event) = stream.next().await {
                if let Ok(AgentEvent::Message(message)) = event {
                    for content in &message.content {
                        if let MessageContent::ActionRequired(action) = content {
                            if let ActionRequiredData::ToolConfirmation { id, .. } = &action.data {
                                agent
                                    .handle_confirmation(
                                        id.clone(),
                                        PermissionConfirmation {
                                            principal_type: PrincipalType::Tool,
                                            permission: permission.clone(),
                                        },
                                    )
                                    .await;
                            }
                        }
                    }
                }
            }
        }

        Approval {
            agent,
            permission_manager,
            session_id: session.id,
        }
    }

    impl Approval {
        fn grants(&self) -> Vec<String> {
            self.permission_manager
                .get_user_grants()
                .iter()
                .map(ToString::to_string)
                .collect()
        }

        async fn inspect(&self, command: &str) -> crate::tool_inspection::InspectionAction {
            let request = ToolRequest {
                id: "req".into(),
                tool_call: Ok(CallToolRequestParams::new("shell")
                    .with_arguments(object!({ "command": command }))),
                metadata: None,
                tool_meta: None,
            };
            self.agent
                .tool_inspection_manager
                .inspect_tools(&self.session_id, &[request], &[], KajiMode::Approve)
                .await
                .unwrap()
                .remove(0)
                .action
        }
    }

    #[tokio::test]
    async fn always_allow_persists_a_command_prefix_rule() {
        let approval = approve_shell_call("cargo test -p kaji", Permission::AlwaysAllow).await;

        assert_eq!(approval.grants(), ["shell(cargo test *)"]);
        assert_eq!(
            approval.inspect("cargo test --all").await,
            crate::tool_inspection::InspectionAction::Allow
        );
        assert_eq!(
            approval.inspect("cargo build").await,
            crate::tool_inspection::InspectionAction::RequireApproval(None)
        );
    }

    #[tokio::test]
    async fn always_deny_still_denies_the_whole_tool() {
        let approval = approve_shell_call("cargo test -p kaji", Permission::AlwaysDeny).await;

        assert_eq!(
            approval.permission_manager.get_user_permission("shell"),
            Some(crate::config::permission::PermissionLevel::NeverAllow)
        );
    }

    #[tokio::test]
    async fn allow_session_grants_without_persisting() {
        let approval = approve_shell_call("cargo test -p kaji", Permission::AllowSession).await;

        assert!(approval.grants().is_empty());
        assert_eq!(
            approval.inspect("cargo test --all").await,
            crate::tool_inspection::InspectionAction::Allow
        );
        assert_eq!(
            approval.inspect("cargo build").await,
            crate::tool_inspection::InspectionAction::RequireApproval(None)
        );
    }

    const LOOPS: [Option<&str>; 2] = [None, Some("1")];

    /// One turn in approve mode on `loop_flag`'s loop: the model calls
    /// `calls` at once, `allowed` tools run without asking, `refused` ones
    /// are never allowed, and every prompt is answered with `answer` after
    /// `answer_after`. Returns what the turn journaled.
    async fn journaled_turn(
        loop_flag: Option<&str>,
        calls: &[&str],
        allowed: &[&str],
        refused: &[&str],
        answer: Permission,
        answer_after: std::time::Duration,
    ) -> Vec<crate::error_journal::Entry> {
        let _guard = env_lock::lock_env([("KAJI_STATE_MACHINE", loop_flag)]);
        let dir = tempfile::tempdir().unwrap();
        let journal = dir.path().join("errors.jsonl");
        let _journal = crate::error_journal::redirect_for_test(journal.clone());
        let permission_manager = Arc::new(PermissionManager::new(dir.path().join("permission")));
        let session_manager = Arc::new(SessionManager::new(dir.path().join("sessions")));
        let agent = Agent::with_config(AgentConfig::new(
            Arc::clone(&session_manager),
            Arc::clone(&permission_manager),
            None,
            KajiMode::Approve,
            true,
            KajiPlatform::KajiCli,
        ));
        let session = session_manager
            .create_session(
                PathBuf::default(),
                "journaled-approval".to_string(),
                SessionType::User,
                KajiMode::Approve,
            )
            .await
            .unwrap();
        crate::agents::offered_tools_fixture::offer_tools(&agent, "developer", calls).await;
        for tool in allowed {
            permission_manager.update_user_permission(
                tool,
                crate::config::permission::PermissionLevel::AlwaysAllow,
            );
        }
        for tool in refused {
            permission_manager.update_user_permission(
                tool,
                crate::config::permission::PermissionLevel::NeverAllow,
            );
        }
        let mut request = Message::assistant();
        for (index, tool) in calls.iter().enumerate() {
            request = request.with_tool_request(
                format!("call-{index}"),
                Ok(CallToolRequestParams::new(tool.to_string())
                    .with_arguments(object!({ "command": "fixture" }))),
            );
        }
        let provider = Arc::new(ScriptedProvider::new(vec![request]));
        agent
            .update_provider(provider, ModelConfig::new("scripted-model"), &session.id)
            .await
            .unwrap();

        let stream = agent
            .reply(
                Message::user().with_text("run them"),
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
        while let Some(event) = stream.next().await {
            let Ok(AgentEvent::Message(message)) = event else {
                continue;
            };
            for content in &message.content {
                if let MessageContent::ActionRequired(action) = content {
                    if let ActionRequiredData::ToolConfirmation { id, .. } = &action.data {
                        tokio::time::sleep(answer_after).await;
                        agent
                            .handle_confirmation(
                                id.clone(),
                                PermissionConfirmation {
                                    principal_type: PrincipalType::Tool,
                                    permission: answer.clone(),
                                },
                            )
                            .await;
                    }
                }
            }
        }
        crate::error_journal::read_entries(&journal)
    }

    fn journaled(
        entries: &[crate::error_journal::Entry],
        category: crate::error_journal::Category,
    ) -> Vec<String> {
        entries
            .iter()
            .filter(|entry| entry.category == category)
            .filter_map(|entry| entry.context.get("tool").and_then(|tool| tool.as_str()))
            .map(str::to_string)
            .collect()
    }

    /// A call that runs at once waits, unpolled, while the user answers the
    /// prompt of another call of the same turn: that wait is not its duration.
    #[tokio::test]
    async fn a_tool_duration_leaves_out_the_wait_for_another_calls_approval() {
        let wait = std::time::Duration::from_millis(600);
        for loop_flag in LOOPS {
            let entries = journaled_turn(
                loop_flag,
                &["failing_probe", "shell"],
                &["failing_probe"],
                &[],
                Permission::AllowOnce,
                wait,
            )
            .await;
            let failure = entries
                .iter()
                .find(|entry| entry.category == crate::error_journal::Category::ToolFailure)
                .unwrap_or_else(|| panic!("{loop_flag:?}: no tool failure in {entries:?}"));
            assert_eq!(failure.context["tool"], "failing_probe", "{loop_flag:?}");
            let duration_ms = failure.context["duration_ms"].as_u64().unwrap();
            assert!(
                duration_ms < wait.as_millis() as u64,
                "{loop_flag:?}: {duration_ms} ms includes the approval wait"
            );
        }
    }

    /// The user declining a prompt is a `user_denial`; a rule refusing a
    /// connector write is a `permission_refusal`, never a user's refusal.
    #[tokio::test]
    async fn a_declined_prompt_and_a_rule_refusal_are_journaled_apart() {
        use crate::error_journal::Category;
        for loop_flag in LOOPS {
            let declined = journaled_turn(
                loop_flag,
                &["gitlab_write"],
                &[],
                &[],
                Permission::DenyOnce,
                std::time::Duration::ZERO,
            )
            .await;
            assert_eq!(
                journaled(&declined, Category::UserDenial),
                ["gitlab_write"],
                "{loop_flag:?}: {declined:?}"
            );
            assert!(
                journaled(&declined, Category::PermissionRefusal).is_empty(),
                "{loop_flag:?}: {declined:?}"
            );

            let refused = journaled_turn(
                loop_flag,
                &["gitlab_write"],
                &[],
                &["gitlab_write"],
                Permission::DenyOnce,
                std::time::Duration::ZERO,
            )
            .await;
            assert_eq!(
                journaled(&refused, Category::PermissionRefusal),
                ["gitlab_write"],
                "{loop_flag:?}: {refused:?}"
            );
            assert!(
                journaled(&refused, Category::UserDenial).is_empty(),
                "{loop_flag:?}: {refused:?}"
            );
        }
    }
}
