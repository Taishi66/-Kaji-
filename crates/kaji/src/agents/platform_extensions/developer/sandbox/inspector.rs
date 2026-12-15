//! Refuses, before anyone is asked to approve them, the tool calls the
//! workspace sandbox would refuse at dispatch: an approval for a call that
//! cannot run asks a person for a decision that changes nothing.

use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;

use crate::agents::extension_manager::ExtensionManager;
use crate::config::KajiMode;
use crate::conversation::message::{Message, ToolRequest};
use crate::session::SessionManager;
use crate::tool_inspection::{InspectionAction, InspectionResult, ToolInspector};

pub const SANDBOX_INSPECTOR: &str = "sandbox";

pub struct SandboxInspector {
    extension_manager: Arc<ExtensionManager>,
    session_manager: Arc<SessionManager>,
}

impl SandboxInspector {
    pub fn new(
        extension_manager: Arc<ExtensionManager>,
        session_manager: Arc<SessionManager>,
    ) -> Self {
        Self {
            extension_manager,
            session_manager,
        }
    }
}

#[async_trait]
impl ToolInspector for SandboxInspector {
    fn name(&self) -> &'static str {
        SANDBOX_INSPECTOR
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    /// The verdict depends on this machine's files and sandbox setting; a
    /// replayed turn uses the recorded one.
    fn runs_under_replay(&self) -> bool {
        false
    }

    async fn inspect(
        &self,
        session_id: &str,
        tool_requests: &[ToolRequest],
        _messages: &[Message],
        _kaji_mode: KajiMode,
    ) -> Result<Vec<InspectionResult>> {
        let working_dir = self
            .session_manager
            .get_session(session_id, false)
            .await
            .ok()
            .map(|session| session.working_dir);
        let mut results = Vec::new();
        for request in tool_requests {
            let Ok(tool_call) = &request.tool_call else {
                continue;
            };
            if let Some(reason) = self
                .extension_manager
                .sandbox_refusal(session_id, tool_call, working_dir.as_deref())
                .await
            {
                results.push(InspectionResult {
                    tool_request_id: request.id.clone(),
                    action: InspectionAction::Deny,
                    reason,
                    confidence: 1.0,
                    inspector_name: SANDBOX_INSPECTOR.to_string(),
                    finding_id: None,
                });
            }
        }
        Ok(results)
    }
}

/// The refusal a [`SandboxInspector`] gave `request_id`, which both agent
/// loops return as the call's result instead of the generic denial.
pub fn sandbox_refusal_of<'a>(
    request_id: &str,
    inspection_results: &'a [InspectionResult],
) -> Option<&'a str> {
    inspection_results
        .iter()
        .find(|result| {
            result.tool_request_id == request_id
                && result.inspector_name == SANDBOX_INSPECTOR
                && result.action == InspectionAction::Deny
        })
        .map(|result| result.reason.as_str())
}
