//! Keeps a delegated agent's mode no more permissive than its parent's mode
//! as it is now, before every step of the machine.

use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use tokio::sync::Mutex;

use crate::agents::state_machine::operation::{
    not_applicable, Emitter, Operation, OperationResult,
};
use crate::agents::subagent_approval::follow_parent_mode;
use crate::config::KajiMode;
use crate::conversation::Conversation;
use crate::session::{Session, SessionManager};

pub struct ParentModeOperation<'a> {
    session_manager: Arc<SessionManager>,
    own: &'a Mutex<KajiMode>,
    current: &'a Mutex<KajiMode>,
}

impl<'a> ParentModeOperation<'a> {
    pub fn new(
        session_manager: Arc<SessionManager>,
        own: &'a Mutex<KajiMode>,
        current: &'a Mutex<KajiMode>,
    ) -> Self {
        Self {
            session_manager,
            own,
            current,
        }
    }
}

#[async_trait]
impl Operation for ParentModeOperation<'_> {
    fn name(&self) -> &'static str {
        "parent_mode"
    }

    async fn run(
        &self,
        session: &Session,
        _conversation: &Conversation,
        _emit: &Emitter,
    ) -> Result<OperationResult> {
        follow_parent_mode(&self.session_manager, session, self.own, self.current).await;
        not_applicable()
    }
}
