//! Resolves approval requirements for pending tool requests.

use std::collections::{HashMap, HashSet};

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use rmcp::model::JsonObject;

use crate::agents::extension_manager::ExtensionManager;
use crate::agents::final_output_tool::FINAL_OUTPUT_TOOL_NAME;
use crate::agents::platform_extensions::developer::sandbox::inspector::sandbox_refusal_of;
use crate::agents::state_machine::operation::{
    applied, messages_since_kickoff, not_applicable, Emitter, Operation, OperationResult,
    StateEffect,
};
use crate::agents::state_machine::ops_skills::LOAD_SKILL_TOOL_NAME;
use crate::agents::state_machine::ops_toolcalling::executable_tool_names;
use crate::agents::tool_confirmation_router::ToolConfirmationRouter;
use crate::config::KajiMode;
use crate::conversation::message::{ActionRequiredData, Message, MessageContent, ToolRequest};
use crate::conversation::Conversation;
use crate::permission::grant_decision::apply_grant_decision;
use crate::permission::policy_refusal::policy_refusal_of;
use crate::permission::Permission;
use crate::session::Session;
use crate::tool_inspection::{
    get_security_finding_id_from_results, InspectionAction, ToolInspectionManager,
};
use tokio::sync::Mutex;

pub const TOOL_EXECUTABLE_KEY: &str = "kaji.executable";
/// The workspace sandbox's refusal of a request, returned as its result.
pub const TOOL_SANDBOX_REFUSAL_KEY: &str = "kaji.sandbox_refusal";
/// A permission rule's refusal of a request, returned as its result.
pub const TOOL_POLICY_REFUSAL_KEY: &str = "kaji.policy_refusal";
/// What a denial tells the model besides the refusal, such as the user's
/// reason; returned with the declined call's result.
pub const TOOL_DENIAL_NOTE_KEY: &str = "kaji.denial_note";

pub struct ToolApprovalOperation<'a> {
    kaji_mode: &'a Mutex<KajiMode>,
    tool_inspection_manager: &'a ToolInspectionManager,
    replay_source: Option<crate::replay::source::ReplaySource>,
    turn_recorder: Option<std::sync::Arc<crate::replay::record::TurnRecorder>>,
    confirmation_router: Option<&'a ToolConfirmationRouter>,
    extension_manager: Option<std::sync::Arc<ExtensionManager>>,
}

impl<'a> ToolApprovalOperation<'a> {
    pub fn new(
        kaji_mode: &'a Mutex<KajiMode>,
        tool_inspection_manager: &'a ToolInspectionManager,
    ) -> Self {
        Self {
            kaji_mode,
            tool_inspection_manager,
            replay_source: None,
            turn_recorder: None,
            confirmation_router: None,
            extension_manager: None,
        }
    }

    /// Lets the operation tell which requests name a tool that no operation
    /// runs: those are left to [`super::UnknownToolOperation`], never put
    /// to the user for approval.
    pub fn with_extension_manager(
        mut self,
        extension_manager: std::sync::Arc<ExtensionManager>,
    ) -> Self {
        self.extension_manager = Some(extension_manager);
        self
    }

    async fn requests_for_known_tools(
        &self,
        session: &Session,
        requests: Vec<ToolRequest>,
    ) -> Vec<ToolRequest> {
        let Some(extension_manager) = &self.extension_manager else {
            return requests;
        };
        if requests.is_empty() {
            return requests;
        }
        let executable =
            executable_tool_names(extension_manager, self.replay_source.as_ref(), &session.id)
                .await;
        requests
            .into_iter()
            .filter(|request| {
                request.tool_call.as_ref().is_ok_and(|call| {
                    let name = call.name.as_ref();
                    executable.contains(name)
                        || name == LOAD_SKILL_TOOL_NAME
                        || name == FINAL_OUTPUT_TOOL_NAME
                })
            })
            .collect()
    }

    /// Standalone machines consume persisted responses; live Agent clients
    /// deliver their decisions through the router instead.
    pub fn with_confirmation_router(mut self, router: &'a ToolConfirmationRouter) -> Self {
        self.confirmation_router = Some(router);
        self
    }

    pub fn with_turn_recorder(
        mut self,
        recorder: Option<std::sync::Arc<crate::replay::record::TurnRecorder>>,
    ) -> Self {
        self.turn_recorder = recorder;
        self
    }

    /// En rejeu, la réponse d'approbation vient du journal : la boucle machine
    /// à états n'attend jamais un client pour la lui donner.
    pub fn with_replay_source(
        mut self,
        replay_source: Option<crate::replay::source::ReplaySource>,
    ) -> Self {
        self.replay_source = replay_source;
        self
    }
}

#[async_trait]
impl Operation for ToolApprovalOperation<'_> {
    fn name(&self) -> &'static str {
        "tool_approval"
    }

    async fn run(
        &self,
        session: &Session,
        conversation: &Conversation,
        emit: &Emitter,
    ) -> Result<OperationResult> {
        let kaji_mode = *self.kaji_mode.lock().await;
        if kaji_mode == KajiMode::Chat {
            return not_applicable();
        }

        let state = ApprovalState::from_messages(messages_since_kickoff(conversation)?);
        let mut effects = Vec::new();

        for pending in state.responses() {
            let executable = pending.permission.allows_execution();

            // An already-executable request has had its grant applied on a previous pass.
            if let Some(tool_name) = &pending.tool_name {
                if pending.executable != Some(true) {
                    apply_grant_decision(
                        self.tool_inspection_manager,
                        tool_name,
                        pending.arguments.as_ref(),
                        &pending.permission,
                        &session.id,
                    )
                    .await;
                }
            }

            if pending.executable != Some(executable) {
                effects.push(mark_executable(&pending.tool_call_id, executable));
            }
        }

        let record_decisions = self.replay_source.is_none();
        let mut allowed = 0;
        let pending_requests = self
            .requests_for_known_tools(session, state.pending_requests())
            .await;
        if !pending_requests.is_empty() {
            let inspection_results = self
                .tool_inspection_manager
                .inspect_tools_for_turn(
                    &session.id,
                    &pending_requests,
                    conversation.messages(),
                    kaji_mode,
                    crate::tool_inspection::InspectionContext {
                        recorder: self.turn_recorder.as_deref(),
                        replay: self.replay_source.as_ref(),
                    },
                )
                .await?;
            let permission_check_result = self
                .tool_inspection_manager
                .process_inspection_results_with_permission_inspector(
                    &pending_requests,
                    &inspection_results,
                )
                .unwrap_or_else(
                    || crate::permission::permission_judge::PermissionCheckResult {
                        approved: Vec::new(),
                        needs_approval: Vec::new(),
                        denied: Vec::new(),
                    },
                );

            // Requests allowed now stay pending until no other request needs
            // a change: they are counted on that last pass only.
            allowed = permission_check_result.approved.len();
            if record_decisions {
                crate::telemetry_metrics::record_permission_decisions(
                    crate::telemetry_metrics::AgentLoop::StateMachine,
                    kaji_mode,
                    0,
                    permission_check_result.denied.len(),
                    permission_check_result.needs_approval.len(),
                );
            }

            for request in permission_check_result.denied {
                let policy = policy_refusal_of(&request.id, &inspection_results);
                effects.push(
                    match (sandbox_refusal_of(&request.id, &inspection_results), policy) {
                        (Some(refusal), _) => StateEffect::PatchToolRequestMeta {
                            tool_call_id: request.id.clone(),
                            patch: serde_json::json!({
                                TOOL_EXECUTABLE_KEY: false,
                                TOOL_SANDBOX_REFUSAL_KEY: refusal,
                            }),
                        },
                        (None, Some(policy)) => StateEffect::PatchToolRequestMeta {
                            tool_call_id: request.id.clone(),
                            patch: serde_json::json!({
                                TOOL_EXECUTABLE_KEY: false,
                                TOOL_POLICY_REFUSAL_KEY: policy.model_text(),
                            }),
                        },
                        (None, None) => mark_executable(&request.id, false),
                    },
                );
            }

            for request in permission_check_result.needs_approval {
                let tool_call = request.tool_call.clone()?;
                effects.push(mark_executable(&request.id, false));
                let replayed_answer = crate::replay::source::replayed_confirmation(
                    self.replay_source.as_ref(),
                    &request.id,
                );
                let confirmation_rx = match (replayed_answer.is_none(), self.confirmation_router) {
                    (true, Some(router)) => Some(router.register(request.id.clone()).await),
                    _ => None,
                };

                let security_message = inspection_results
                    .iter()
                    .find(|result| result.tool_request_id == request.id)
                    .and_then(|result| match &result.action {
                        InspectionAction::RequireApproval(Some(message)) => Some(message.clone()),
                        _ => None,
                    });

                let action_required = Message::assistant()
                    .with_action_required(
                        request.id.clone(),
                        tool_call.name.to_string(),
                        tool_call.arguments.clone().unwrap_or_default(),
                        security_message,
                    )
                    .user_only();
                let action_required = emit.message(action_required).await;
                effects.push(action_required.into());

                let mut live_answer = None;
                let mut denial_note = None;
                if let Some(answer) = replayed_answer {
                    denial_note = self
                        .replay_source
                        .as_ref()
                        .and_then(|replay| replay.denial_note(&request.id));
                    effects.push(emit.message(answer).await.into());
                } else if let Some(confirmation_rx) = confirmation_rx {
                    let confirmation = tokio::select! {
                        biased;
                        _ = emit.cancelled() => return applied(effects),
                        answer = confirmation_rx => answer.map_err(|_| anyhow!(
                            "Confirmation channel closed for request {}", request.id
                        ))?,
                    };
                    crate::error_journal::user_answer(
                        crate::telemetry_metrics::AgentLoop::StateMachine,
                        &tool_call.name,
                        &confirmation.permission,
                    );
                    live_answer = Some(confirmation.permission.clone());
                    denial_note = self
                        .confirmation_router
                        .and_then(|router| router.take_denial_note(&request.id));
                    let answer = Message::user()
                        .with_content(MessageContent::action_required_tool_confirmation_response(
                            request.id.clone(),
                            confirmation.permission,
                        ))
                        .with_visibility(false, false);
                    effects.push(emit.message(answer).await.into());
                }

                if let Some(note) = denial_note {
                    effects.push(StateEffect::PatchToolRequestMeta {
                        tool_call_id: request.id.clone(),
                        patch: serde_json::json!({ TOOL_DENIAL_NOTE_KEY: note }),
                    });
                }

                if let (Some(finding_id), Some(permission)) = (
                    get_security_finding_id_from_results(&request.id, &inspection_results),
                    live_answer,
                ) {
                    let action = if permission.allows_execution() {
                        "ALLOW"
                    } else {
                        "BLOCK"
                    };
                    tracing::info!(
                        monotonic_counter.kaji.prompt_injection_user_decisions = 1,
                        kaji.permission.decision = if permission.allows_execution() { "allowed" } else { "denied" },
                        security.event_type = "user_decision",
                        security.action = action,
                        user.decision = ?permission,
                        "security finding: user decision counted"
                    );
                    tracing::info!(
                        security.event_type = "user_decision",
                        security.action = action,
                        security.finding_id = %finding_id,
                        tool.request_id = %request.id,
                        user.decision = ?permission,
                        "security finding: user decision"
                    );
                }
            }
        }

        if effects.is_empty() {
            if record_decisions {
                crate::telemetry_metrics::record_permission_decisions(
                    crate::telemetry_metrics::AgentLoop::StateMachine,
                    kaji_mode,
                    allowed,
                    0,
                    0,
                );
            }
            not_applicable()
        } else {
            applied(effects)
        }
    }
}

struct PendingResponse {
    tool_call_id: String,
    tool_name: Option<String>,
    arguments: Option<JsonObject>,
    permission: Permission,
    executable: Option<bool>,
}

struct ApprovalState {
    answered: HashSet<String>,
    approval_requests: HashSet<String>,
    approval_responses: HashMap<String, Permission>,
    tool_requests: Vec<ToolRequest>,
}

impl ApprovalState {
    fn from_messages(messages: &[Message]) -> Self {
        let mut answered = HashSet::new();
        let mut approval_requests = HashSet::new();
        let mut approval_responses = HashMap::new();
        let mut tool_requests = Vec::new();

        for message in messages {
            for content in &message.content {
                match content {
                    MessageContent::ToolResponse(response) => {
                        answered.insert(response.id.clone());
                    }
                    MessageContent::ToolRequest(request) => {
                        tool_requests.push(request.clone());
                    }
                    MessageContent::ActionRequired(action) => match &action.data {
                        ActionRequiredData::ToolConfirmation { id, .. } => {
                            approval_requests.insert(id.clone());
                        }
                        ActionRequiredData::ToolConfirmationResponse { id, permission } => {
                            approval_responses.insert(id.clone(), permission.clone());
                        }
                        _ => {}
                    },
                    _ => {}
                }
            }
        }

        Self {
            answered,
            approval_requests,
            approval_responses,
            tool_requests,
        }
    }

    fn responses(&self) -> Vec<PendingResponse> {
        self.tool_requests
            .iter()
            .filter_map(|request| {
                if self.answered.contains(&request.id) {
                    return None;
                }
                let permission = self.approval_responses.get(&request.id)?.clone();
                let tool_call = request.tool_call.as_ref().ok();
                Some(PendingResponse {
                    tool_call_id: request.id.clone(),
                    tool_name: tool_call.map(|tool_call| tool_call.name.to_string()),
                    arguments: tool_call.and_then(|tool_call| tool_call.arguments.clone()),
                    permission,
                    executable: request_executable(request),
                })
            })
            .collect()
    }

    fn pending_requests(&self) -> Vec<ToolRequest> {
        self.tool_requests
            .iter()
            .filter_map(|request| {
                if self.answered.contains(&request.id)
                    || self.approval_requests.contains(&request.id)
                    || self.approval_responses.contains_key(&request.id)
                    || request_executable(request) == Some(false)
                    || request.tool_call.is_err()
                {
                    return None;
                }
                Some(request.clone())
            })
            .collect()
    }
}

pub fn request_sandbox_refusal(request: &ToolRequest) -> Option<String> {
    request
        .tool_meta
        .as_ref()
        .and_then(|meta| meta.get(TOOL_SANDBOX_REFUSAL_KEY))
        .and_then(|value| value.as_str())
        .map(str::to_string)
}

pub fn request_policy_refusal(request: &ToolRequest) -> Option<String> {
    request
        .tool_meta
        .as_ref()
        .and_then(|meta| meta.get(TOOL_POLICY_REFUSAL_KEY))
        .and_then(|value| value.as_str())
        .map(str::to_string)
}

pub fn request_denial_note(request: &ToolRequest) -> Option<String> {
    request
        .tool_meta
        .as_ref()
        .and_then(|meta| meta.get(TOOL_DENIAL_NOTE_KEY))
        .and_then(|value| value.as_str())
        .map(str::to_string)
}

pub fn request_executable(request: &ToolRequest) -> Option<bool> {
    request
        .tool_meta
        .as_ref()
        .and_then(|meta| meta.get(TOOL_EXECUTABLE_KEY))
        .and_then(|value| value.as_bool())
}

fn mark_executable(tool_call_id: &str, executable: bool) -> StateEffect {
    StateEffect::PatchToolRequestMeta {
        tool_call_id: tool_call_id.to_string(),
        patch: serde_json::json!({ TOOL_EXECUTABLE_KEY: executable }),
    }
}
