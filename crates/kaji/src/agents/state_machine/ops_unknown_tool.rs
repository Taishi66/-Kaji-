//! Turns tool requests that no operation can handle into tool errors.

use anyhow::Result;
use async_trait::async_trait;
use rmcp::model::{CallToolResult, ContentBlock};

use crate::agents::state_machine::operation::{
    applied, messages_since_kickoff, not_applicable, Emitter, Operation, OperationResult,
};
use crate::agents::state_machine::ops_toolcalling::{
    pending_tool_requests, tool_span, ToolDisposition,
};
use crate::conversation::message::Message;
use crate::conversation::Conversation;
use crate::session::Session;

pub(super) const UNCLAIMED_TOOL_ERROR: &str = "kaji.unclaimed_tool";

pub struct UnknownToolOperation;

#[async_trait]
impl Operation for UnknownToolOperation {
    fn name(&self) -> &'static str {
        "unknown_tool"
    }

    async fn run(
        &self,
        session: &Session,
        conversation: &Conversation,
        emit: &Emitter,
    ) -> Result<OperationResult> {
        let pending = pending_tool_requests(messages_since_kickoff(conversation)?);
        if pending.is_empty() {
            return not_applicable();
        }

        let mut response = Message::user();
        for (request, disposition) in pending {
            let tool_name = request
                .tool_call
                .as_ref()
                .map(|tool_call| tool_call.name.as_ref())
                .unwrap_or("unknown");
            let span = tool_span(tool_name, &request.id, &session.id);
            span.record("error.type", "tool_not_available");
            if disposition == ToolDisposition::Execute && request.tool_call.is_ok() {
                crate::telemetry_metrics::ToolCall::start(
                    crate::telemetry_metrics::AgentLoop::StateMachine,
                    tool_name,
                    None,
                )
                .fail(crate::agents::extension_manager::UNKNOWN_TOOL_ERROR_CLASS);
            }
            let (result, unclaimed) = match disposition {
                ToolDisposition::ParseError(error) => (
                    Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                        "The tool call could not be parsed: {error}. Correct the arguments and try again."
                    ))])),
                    false,
                ),
                ToolDisposition::Execute
                | ToolDisposition::Decline
                | ToolDisposition::Blocked(_)
                | ToolDisposition::Refuse(_) => request
                    .tool_call
                    .as_ref()
                    .map(|tool_call| {
                        (
                            Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                                "Tool '{}' is not available.",
                                tool_call.name
                            ))])),
                            true,
                        )
                    })
                    .unwrap_or_else(|error| {
                        (
                            Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                                "The tool call could not be parsed: {error}."
                            ))])),
                            false,
                        )
                    }),
            };
            let mut metadata = request.metadata.clone();
            if unclaimed {
                metadata
                    .get_or_insert_default()
                    .insert(UNCLAIMED_TOOL_ERROR.to_string(), true.into());
            }
            response.add_tool_response_with_metadata(request.id, result, metadata.as_ref());
        }

        crate::agents::repetition::annotate(
            conversation.messages().iter(),
            &mut response,
            crate::agents::repetition::max_tool_repetitions(),
        );
        let response = emit.message(response).await;
        applied([response.into()])
    }
}
