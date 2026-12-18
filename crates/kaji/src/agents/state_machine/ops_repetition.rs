//! Ends the turn when the model keeps making the same tool call and getting
//! the same result.

use crate::agents::repetition::{exceeded, REPEATED_TOOL_CALLS_MESSAGE};
use crate::agents::state_machine::operation::{
    not_applicable, yielded_with, Emitter, Operation, OperationResult,
};
use crate::conversation::message::Message;
use crate::conversation::Conversation;
use crate::session::Session;
use anyhow::Result;
use async_trait::async_trait;

pub struct RepetitionOperation {
    limit: u32,
}

impl RepetitionOperation {
    pub fn new(limit: u32) -> Self {
        Self { limit }
    }
}

#[async_trait]
impl Operation for RepetitionOperation {
    fn name(&self) -> &'static str {
        "repetition"
    }

    async fn run(
        &self,
        _session: &Session,
        conversation: &Conversation,
        emit: &Emitter,
    ) -> Result<OperationResult> {
        if !exceeded(conversation.messages(), self.limit) {
            return not_applicable();
        }
        let message = Message::assistant().with_text(REPEATED_TOOL_CALLS_MESSAGE);
        let message = emit.message(message).await;
        yielded_with([message.into()])
    }
}
