use anyhow::Result;
use async_trait::async_trait;
use std::collections::HashMap;

use crate::config::KajiMode;
use crate::conversation::message::{Message, ToolRequest};
use crate::permission::permission_inspector::PermissionInspector;
use crate::permission::permission_judge::PermissionCheckResult;

/// Result of inspecting a tool call
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct InspectionResult {
    pub tool_request_id: String,
    pub action: InspectionAction,
    pub reason: String,
    pub confidence: f32,
    pub inspector_name: String,
    pub finding_id: Option<String>,
}

/// Action to take based on inspection result
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum InspectionAction {
    /// Allow the tool to execute without user intervention
    Allow,
    /// Deny the tool execution completely
    Deny,
    /// Require user approval before execution (with optional warning message)
    RequireApproval(Option<String>),
}

/// Trait for all tool inspectors
#[async_trait]
pub trait ToolInspector: Send + Sync {
    /// Name of this inspector (for logging/debugging)
    fn name(&self) -> &'static str;

    /// Inspect tool requests and return results
    async fn inspect(
        &self,
        session_id: &str,
        tool_requests: &[ToolRequest],
        messages: &[Message],
        kaji_mode: KajiMode,
    ) -> Result<Vec<InspectionResult>>;

    /// Whether this inspector is enabled
    fn is_enabled(&self) -> bool {
        true
    }

    /// Whether a replayed turn may run this inspector. `false` for an inspector
    /// whose verdict comes from live machine state or a live LLM call: the
    /// replay machine is not the recording machine, and the journal carries the
    /// recorded verdict rather than the means to recompute it.
    fn runs_under_replay(&self) -> bool {
        true
    }

    /// Allow downcasting to concrete types
    fn as_any(&self) -> &dyn std::any::Any;
}

/// Manages all tool inspectors and coordinates their results
pub struct ToolInspectionManager {
    inspectors: Vec<Box<dyn ToolInspector>>,
}

impl ToolInspectionManager {
    pub fn new() -> Self {
        Self {
            inspectors: Vec::new(),
        }
    }

    /// Add an inspector to the manager
    /// Inspectors run in the order they are added
    pub fn add_inspector(&mut self, inspector: Box<dyn ToolInspector>) {
        self.inspectors.push(inspector);
    }

    /// Run all inspectors on the tool requests
    pub async fn inspect_tools(
        &self,
        session_id: &str,
        tool_requests: &[ToolRequest],
        messages: &[Message],
        kaji_mode: KajiMode,
    ) -> Result<Vec<InspectionResult>> {
        let mut all_results = Vec::new();

        for inspector in &self.inspectors {
            if !inspector.is_enabled() {
                continue;
            }

            tracing::debug!(
                inspector_name = inspector.name(),
                tool_count = tool_requests.len(),
                "Running tool inspector"
            );

            match inspector
                .inspect(session_id, tool_requests, messages, kaji_mode)
                .await
            {
                Ok(results) => {
                    tracing::debug!(
                        inspector_name = inspector.name(),
                        result_count = results.len(),
                        "Tool inspector completed"
                    );
                    all_results.extend(results);
                }
                Err(e) => {
                    tracing::error!(
                        inspector_name = inspector.name(),
                        error = %e,
                        "Tool inspector failed"
                    );
                    // Continue with other inspectors even if one fails
                }
            }
        }

        Ok(all_results)
    }

    pub async fn inspect_tools_for_turn(
        &self,
        session_id: &str,
        tool_requests: &[ToolRequest],
        messages: &[Message],
        kaji_mode: KajiMode,
        context: InspectionContext<'_>,
    ) -> Result<Vec<InspectionResult>> {
        if let Some(replay) = context.replay {
            let mut results = Vec::new();
            let mut historical = Vec::new();
            for request in tool_requests {
                if let Some(recorded) = replay.tool_inspection(&request.id) {
                    results.extend(recorded);
                } else if replay.has_tool_inspections()
                    || request.tool_call.as_ref().is_ok_and(|call| {
                        crate::permission::grants::is_path_tool(
                            &crate::agents::extension_manager::canonical_tool_name(&call.name),
                        ) && matches!(kaji_mode, KajiMode::Approve | KajiMode::SmartApprove)
                    })
                {
                    anyhow::bail!("replay: missing tool inspection for request {}", request.id);
                } else {
                    historical.push(request.clone());
                }
            }
            if !historical.is_empty() {
                let live = self
                    .inspect_tools(session_id, &historical, messages, kaji_mode)
                    .await?;
                results.extend(live.into_iter().map(|mut result| {
                    // Turns without snapshots predate never_allow in Auto mode, which
                    // then allowed every call; today's rules must not rewrite them.
                    if kaji_mode == KajiMode::Auto && result.inspector_name == "permission" {
                        result.action = InspectionAction::Allow;
                        result.reason = "Auto mode - all tools approved".to_string();
                    }
                    result
                }));
            }
            return Ok(results);
        }

        let results = self
            .inspect_tools(session_id, tool_requests, messages, kaji_mode)
            .await?;
        if let Some(recorder) = context.recorder {
            for request in tool_requests {
                let recorded: Vec<_> = results
                    .iter()
                    .filter(|result| result.tool_request_id == request.id)
                    .cloned()
                    .collect();
                recorder
                    .record_tool_inspection(&request.id, &recorded)
                    .await;
            }
        }
        Ok(results)
    }

    /// Drops the inspectors a replayed turn must not run. Called once when the
    /// agent enters replay, so both loops — which share this manager — see the
    /// same inspector list.
    pub fn drop_inspectors_for_replay(&mut self) {
        self.inspectors
            .retain(|inspector| inspector.runs_under_replay());
    }

    /// Get list of registered inspector names
    pub fn inspector_names(&self) -> Vec<&'static str> {
        self.inspectors.iter().map(|i| i.name()).collect()
    }

    fn get_permission_inspector(&self) -> Option<&PermissionInspector> {
        self.inspectors
            .iter()
            .find(|i| i.name() == "permission")
            .and_then(|i| i.as_any().downcast_ref::<PermissionInspector>())
    }

    pub fn apply_tool_annotations(&self, tools: &[rmcp::model::Tool]) {
        if let Some(inspector) = self.get_permission_inspector() {
            inspector.apply_tool_annotations(tools);
        }
    }

    pub async fn update_permission_manager(
        &self,
        tool_name: &str,
        permission_level: crate::config::permission::PermissionLevel,
    ) {
        if let Some(inspector) = self.get_permission_inspector() {
            inspector
                .permission_manager
                .update_user_permission(tool_name, permission_level);
        }
    }

    pub async fn add_user_grant(
        &self,
        tool_name: &str,
        spec: Option<&crate::permission::grants::Spec>,
    ) {
        if let Some(inspector) = self.get_permission_inspector() {
            inspector.permission_manager.add_grant(tool_name, spec);
        }
    }

    /// Where the session's calls run, as the permission inspector knows it.
    pub async fn session_working_dir(&self, session_id: &str) -> Option<std::path::PathBuf> {
        self.get_permission_inspector()?
            .session_working_dir(session_id)
            .await
    }

    pub fn grant_for_session(
        &self,
        session_id: &str,
        tool_name: &str,
        spec: Option<&crate::permission::grants::Spec>,
    ) {
        if let Some(inspector) = self.get_permission_inspector() {
            inspector.grant_for_session(session_id, tool_name, spec);
        }
    }

    pub fn process_inspection_results_with_permission_inspector(
        &self,
        remaining_requests: &[ToolRequest],
        inspection_results: &[InspectionResult],
    ) -> Option<PermissionCheckResult> {
        self.get_permission_inspector().map(|inspector| {
            let result =
                inspector.process_inspection_results(remaining_requests, inspection_results);
            journal_refusals(&result.denied, inspection_results);
            result
        })
    }
}

/// Both loops decide permissions here, so a refusal is journaled once and
/// the same way whatever loop runs the turn.
fn journal_refusals(denied: &[ToolRequest], inspection_results: &[InspectionResult]) {
    use crate::agents::platform_extensions::developer::sandbox::inspector::SANDBOX_INSPECTOR;
    use crate::agents::platform_extensions::developer::sandbox::REFUSAL_PREFIX as SANDBOX_REFUSAL_PREFIX;
    use crate::permission::policy_refusal::policy_refusal_of;
    for request in denied {
        let tool = request
            .tool_call
            .as_ref()
            .map(|call| call.name.to_string())
            .unwrap_or_default();
        let refuser = inspection_results
            .iter()
            .find(|result| {
                result.tool_request_id == request.id && result.action == InspectionAction::Deny
            })
            .map_or("permission", |result| result.inspector_name.as_str());
        if refuser == SANDBOX_INSPECTOR {
            let by_the_sandbox = inspection_results.iter().any(|result| {
                result.tool_request_id == request.id
                    && result.inspector_name == SANDBOX_INSPECTOR
                    && result.reason.starts_with(SANDBOX_REFUSAL_PREFIX)
            });
            if by_the_sandbox {
                crate::error_journal::sandbox_refusal(None, &tool);
            }
        } else if let Some(refusal) = policy_refusal_of(&request.id, inspection_results) {
            crate::error_journal::permission_refusal(
                None,
                &tool,
                refusal.kind.as_str(),
                refusal.pattern.as_deref(),
            );
        } else {
            crate::error_journal::permission_refusal(None, &tool, refuser, None);
        }
    }
}

#[derive(Default)]
pub struct InspectionContext<'a> {
    pub recorder: Option<&'a crate::replay::record::TurnRecorder>,
    pub replay: Option<&'a crate::replay::source::ReplaySource>,
}

impl Default for ToolInspectionManager {
    fn default() -> Self {
        Self::new()
    }
}

/// Apply inspection results to permission check results
/// This is the generic permission-mixing logic that works for all inspector types
pub fn apply_inspection_results_to_permissions(
    mut permission_result: PermissionCheckResult,
    inspection_results: &[InspectionResult],
) -> PermissionCheckResult {
    if inspection_results.is_empty() {
        return permission_result;
    }

    // Create a map of tool requests by ID for easy lookup
    let mut all_requests: HashMap<String, ToolRequest> = HashMap::new();

    // Collect all tool requests
    for req in &permission_result.approved {
        all_requests.insert(req.id.clone(), req.clone());
    }
    for req in &permission_result.needs_approval {
        all_requests.insert(req.id.clone(), req.clone());
    }
    for req in &permission_result.denied {
        all_requests.insert(req.id.clone(), req.clone());
    }

    // Process inspection results
    for result in inspection_results {
        let request_id = &result.tool_request_id;

        let action_str = match &result.action {
            InspectionAction::Deny => "BLOCK",
            InspectionAction::RequireApproval(_) => "ALERT",
            InspectionAction::Allow => "ALLOW",
        };

        tracing::info!(
            security.event_type = "inspection_result",
            security.action = action_str,
            security.confidence = result.confidence,
            security.finding_id = ?result.finding_id,
            tool.request_id = %request_id,
            inspector.name = result.inspector_name,
            inspector.reason = %result.reason,
            "inspection result applied"
        );

        match result.action {
            InspectionAction::Deny => {
                // Remove from approved and needs_approval, add to denied
                permission_result
                    .approved
                    .retain(|req| req.id != *request_id);
                permission_result
                    .needs_approval
                    .retain(|req| req.id != *request_id);

                if let Some(request) = all_requests.get(request_id) {
                    if !permission_result
                        .denied
                        .iter()
                        .any(|req| req.id == *request_id)
                    {
                        permission_result.denied.push(request.clone());
                    }
                }
            }
            InspectionAction::RequireApproval(_) => {
                // Remove from approved, add to needs_approval if not already there
                permission_result
                    .approved
                    .retain(|req| req.id != *request_id);

                if let Some(request) = all_requests.get(request_id) {
                    if !permission_result
                        .denied
                        .iter()
                        .any(|req| req.id == *request_id)
                        && !permission_result
                            .needs_approval
                            .iter()
                            .any(|req| req.id == *request_id)
                    {
                        permission_result.needs_approval.push(request.clone());
                    }
                }
            }
            InspectionAction::Allow => {
                // This inspector allows it, but don't override other inspectors' decisions
                // If it's already denied or needs approval, leave it that way
            }
        }
    }

    permission_result
}

pub fn get_security_finding_id_from_results(
    tool_request_id: &str,
    inspection_results: &[InspectionResult],
) -> Option<String> {
    inspection_results
        .iter()
        .find(|result| {
            result.tool_request_id == tool_request_id && result.inspector_name == "security"
        })
        .and_then(|result| result.finding_id.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation::message::ToolRequest;
    use rmcp::model::CallToolRequestParams;
    use rmcp::object;

    #[test]
    fn test_apply_inspection_results() {
        let tool_request = ToolRequest {
            id: "req_1".to_string(),
            tool_call: Ok(CallToolRequestParams::new("test_tool").with_arguments(object!({}))),
            metadata: None,
            tool_meta: None,
        };

        let permission_result = PermissionCheckResult {
            approved: vec![tool_request.clone()],
            needs_approval: vec![],
            denied: vec![],
        };

        let inspection_results = vec![InspectionResult {
            tool_request_id: "req_1".to_string(),
            action: InspectionAction::Deny,
            reason: "Test denial".to_string(),
            confidence: 0.9,
            inspector_name: "test_inspector".to_string(),
            finding_id: Some("TEST-001".to_string()),
        }];

        let updated_result =
            apply_inspection_results_to_permissions(permission_result, &inspection_results);

        assert_eq!(updated_result.approved.len(), 0);
        assert_eq!(updated_result.denied.len(), 1);
        assert_eq!(updated_result.denied[0].id, "req_1");
    }
}
