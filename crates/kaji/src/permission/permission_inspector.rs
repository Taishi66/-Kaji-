use crate::agents::extension_manager::canonical_tool_name;
use crate::agents::platform_extensions::MANAGE_EXTENSIONS_TOOL_NAME_COMPLETE;
use crate::agents::types::SharedProvider;
use crate::config::permission::PermissionLevel;
use crate::config::{KajiMode, PermissionManager};
use crate::conversation::message::{Message, ToolRequest};
use crate::permission::grants::{call_allowed_by_any, without_cd_prefix, GrantRule, Spec};
use crate::permission::permission_judge::{detect_read_only_requests, PermissionCheckResult};
use crate::permission::policy_refusal::{PolicyRefusal, RuleKind};
use crate::permission::read_only_commands::{is_read_only_command_line, path_reads_freely};
use crate::tool_inspection::{InspectionAction, InspectionResult, ToolInspector};
use anyhow::Result;
use async_trait::async_trait;
use rmcp::model::{JsonObject, Tool};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, RwLock};

/// Permission Inspector that handles tool permission checking
pub struct PermissionInspector {
    pub permission_manager: Arc<PermissionManager>,
    provider: SharedProvider,
    session_manager: Arc<crate::session::SessionManager>,
    readonly_tools: RwLock<HashSet<String>>,
    session_grants: RwLock<HashMap<String, HashSet<GrantRule>>>,
}

const BACKGROUND_SHELL_PROMPT: &str =
    "This command starts in the background and keeps running after the call returns.";

fn argument<'a>(arguments: Option<&'a JsonObject>, name: &str) -> Option<&'a serde_json::Value> {
    arguments.and_then(|arguments| arguments.get(name))
}

/// `process` reading, waiting on or stopping a process the session started under an
/// already judged `shell` command: no new command runs.
fn is_process_control(tool_name: &str, arguments: Option<&JsonObject>) -> bool {
    canonical_tool_name(tool_name) == "process"
        && argument(arguments, "action")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|action| matches!(action, "read" | "wait" | "list" | "stop"))
}

/// Tools that only change the session's own bookkeeping, never a file or the
/// outside world.
const SESSION_STATE_TOOLS: [&str; 1] = ["todo__todo_write"];

fn is_session_state_tool(tool_name: &str) -> bool {
    SESSION_STATE_TOOLS.contains(&canonical_tool_name(tool_name).as_str())
}

fn is_read_tool(tool_name: &str) -> bool {
    canonical_tool_name(tool_name) == "read"
}

/// A `read` of a file inside the working directory, links followed, that is
/// no credential file.
fn reads_inside(arguments: Option<&JsonObject>, working_dir: Option<&Path>) -> bool {
    let path = argument(arguments, "path").and_then(serde_json::Value::as_str);
    match (path, working_dir) {
        (Some(path), Some(working_dir)) => path_reads_freely(path, working_dir),
        _ => false,
    }
}

/// A foreground `shell` call whose whole command line only reads inside the
/// working directory.
fn is_read_only_shell_call(
    tool_name: &str,
    arguments: Option<&JsonObject>,
    working_dir: Option<&Path>,
) -> bool {
    let foreground = ["background", "stdin"].iter().all(|flag| {
        argument(arguments, flag)
            .and_then(serde_json::Value::as_bool)
            .is_none_or(|set| !set)
    });
    let command = argument(arguments, "command").and_then(serde_json::Value::as_str);
    match (command, working_dir) {
        (Some(command), Some(working_dir)) => {
            canonical_tool_name(tool_name) == "shell"
                && foreground
                && is_read_only_command_line(command, working_dir)
        }
        _ => false,
    }
}

fn is_background_shell(tool_name: &str, arguments: Option<&JsonObject>) -> bool {
    canonical_tool_name(tool_name) == "shell"
        && argument(arguments, "background").and_then(serde_json::Value::as_bool) == Some(true)
}

fn cache_non_readonly_decision(
    permission_manager: &PermissionManager,
    candidate: &ToolRequest,
    is_readonly: bool,
) {
    if is_readonly {
        return;
    }
    if let Ok(tool_call) = &candidate.tool_call {
        permission_manager
            .update_smart_approve_permission(&tool_call.name, PermissionLevel::AskBefore);
    }
}

impl PermissionInspector {
    pub fn new(
        permission_manager: Arc<PermissionManager>,
        provider: SharedProvider,
        session_manager: Arc<crate::session::SessionManager>,
    ) -> Self {
        Self {
            permission_manager,
            provider,
            session_manager,
            readonly_tools: RwLock::new(HashSet::new()),
            session_grants: RwLock::new(HashMap::new()),
        }
    }

    /// Grants a call for the lifetime of the process, scoped to one session. Never persisted.
    pub fn grant_for_session(&self, session_id: &str, tool_name: &str, spec: Option<&Spec>) {
        self.session_grants
            .write()
            .unwrap()
            .entry(session_id.to_string())
            .or_default()
            .insert(GrantRule::new(tool_name, spec.cloned()));
    }

    fn session_allows(
        &self,
        session_id: &str,
        tool_name: &str,
        arguments: Option<&JsonObject>,
    ) -> bool {
        let session_grants = self.session_grants.read().unwrap();
        let Some(rules) = session_grants.get(session_id) else {
            return false;
        };
        let rules: Vec<GrantRule> = rules.iter().cloned().collect();
        call_allowed_by_any(&rules, tool_name, arguments)
    }

    /// Session grants, then persisted grants, on the call as made and on the
    /// call without a redundant `cd <working dir> &&` prefix.
    fn granted(
        &self,
        session_id: &str,
        tool_name: &str,
        arguments: Option<&JsonObject>,
        working_dir: Option<&Path>,
    ) -> bool {
        let allows = |arguments: Option<&JsonObject>| {
            self.session_allows(session_id, tool_name, arguments)
                || self
                    .permission_manager
                    .is_call_allowed(tool_name, arguments)
        };
        allows(arguments)
            || without_cd_prefix(tool_name, arguments, working_dir)
                .is_some_and(|stripped| allows(Some(&stripped)))
    }

    pub async fn session_working_dir(&self, session_id: &str) -> Option<std::path::PathBuf> {
        self.session_manager
            .get_session(session_id, false)
            .await
            .ok()
            .map(|session| session.working_dir)
    }

    // readonly_tools is per-agent to avoid concurrent session clobbering; write-annotated
    // tools are cached globally via PermissionManager.
    pub fn apply_tool_annotations(&self, tools: &[Tool]) {
        let mut readonly_annotated = HashSet::new();
        for tool in tools {
            let Some(anns) = &tool.annotations else {
                continue;
            };
            if anns.read_only_hint == Some(true) {
                readonly_annotated.insert(tool.name.to_string());
            }
        }
        *self.readonly_tools.write().unwrap() = readonly_annotated;
        self.permission_manager.apply_tool_annotations(tools);
    }

    /// Whether a person can answer a confirmation in this session. An unknown
    /// session counts as no.
    async fn session_can_confirm(&self, session_id: &str) -> bool {
        use crate::session::session_manager::SessionType;

        match self.session_manager.get_session(session_id, false).await {
            Ok(session) => !matches!(
                session.session_type,
                SessionType::SubAgent | SessionType::Scheduled | SessionType::Hidden
            ),
            Err(_) => false,
        }
    }

    pub fn is_readonly_annotated_tool(&self, tool_name: &str) -> bool {
        self.readonly_tools.read().unwrap().contains(tool_name)
    }

    /// Process inspection results into permission decisions
    /// This method takes all inspection results and converts them into a PermissionCheckResult
    /// that can be used by the agent to determine which tools to approve, deny, or ask for approval
    pub fn process_inspection_results(
        &self,
        remaining_requests: &[ToolRequest],
        inspection_results: &[InspectionResult],
    ) -> PermissionCheckResult {
        use crate::tool_inspection::apply_inspection_results_to_permissions;

        // Start with permission inspector's decisions as the baseline
        let mut permission_check_result = PermissionCheckResult {
            approved: vec![],
            needs_approval: vec![],
            denied: vec![],
        };

        // Apply permission inspector results first (baseline behavior)
        let permission_results: Vec<_> = inspection_results
            .iter()
            .filter(|result| result.inspector_name == "permission")
            .collect();

        for request in remaining_requests {
            // Find the permission decision for this request
            if let Some(permission_result) = permission_results
                .iter()
                .find(|result| result.tool_request_id == request.id)
            {
                match permission_result.action {
                    InspectionAction::Allow => {
                        permission_check_result.approved.push(request.clone());
                    }
                    InspectionAction::Deny => {
                        permission_check_result.denied.push(request.clone());
                    }
                    InspectionAction::RequireApproval(_) => {
                        permission_check_result.needs_approval.push(request.clone());
                    }
                }
            } else {
                // If no permission result found, default to needs approval for safety
                permission_check_result.needs_approval.push(request.clone());
            }
        }

        // Apply security and other inspector results as overrides
        let non_permission_results: Vec<_> = inspection_results
            .iter()
            .filter(|result| result.inspector_name != "permission")
            .cloned()
            .collect();

        if !non_permission_results.is_empty() {
            permission_check_result = apply_inspection_results_to_permissions(
                permission_check_result,
                &non_permission_results,
            );
        }

        permission_check_result
    }
}

#[async_trait]
impl ToolInspector for PermissionInspector {
    fn name(&self) -> &'static str {
        "permission"
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    async fn inspect(
        &self,
        session_id: &str,
        tool_requests: &[ToolRequest],
        _messages: &[Message],
        kaji_mode: KajiMode,
    ) -> Result<Vec<InspectionResult>> {
        let mut results = Vec::new();
        let permission_manager = &self.permission_manager;
        let mut llm_detect_candidates: Vec<&ToolRequest> = Vec::new();

        let path_requests: Vec<_> = tool_requests
            .iter()
            .filter_map(|request| {
                let call = request.tool_call.as_ref().ok()?;
                permission_manager
                    .has_path_denials(&call.name)
                    .then(|| (request.id.clone(), call.clone()))
            })
            .collect();
        let checked_paths: HashSet<_> = path_requests.iter().map(|(id, _)| id.clone()).collect();
        let session_working_dir = if kaji_mode == KajiMode::Chat {
            None
        } else {
            self.session_working_dir(session_id).await
        };
        let path_denials = if kaji_mode != KajiMode::Chat && !path_requests.is_empty() {
            let working_dir = session_working_dir.clone();
            let manager = Arc::clone(permission_manager);
            let fallback: HashMap<_, _> = path_requests
                .iter()
                .map(|(id, _)| {
                    (
                        id.clone(),
                        PolicyRefusal {
                            kind: RuleKind::NeverAllow,
                            pattern: None,
                        },
                    )
                })
                .collect();
            tokio::task::spawn_blocking(move || {
                path_requests
                    .into_iter()
                    .filter_map(|(id, call)| {
                        manager
                            .denying_rule(
                                &call.name,
                                call.arguments.as_ref(),
                                working_dir.as_deref(),
                            )
                            .map(|refusal| (id, refusal))
                    })
                    .collect::<HashMap<_, _>>()
            })
            .await
            .unwrap_or(fallback)
        } else {
            HashMap::new()
        };

        for request in tool_requests {
            if let Ok(tool_call) = &request.tool_call {
                let tool_name = &tool_call.name;
                let arguments = tool_call.arguments.as_ref();

                let refusal = match path_denials.get(&request.id) {
                    Some(refusal) => Some(refusal.clone()),
                    None if !checked_paths.contains(&request.id)
                        || !permission_manager.has_path_denials(tool_name) =>
                    {
                        permission_manager.denying_rule(tool_name, arguments, None)
                    }
                    None => None,
                };
                let denied = refusal.is_some();
                // A connector write is confirmed by a person in every mode,
                // grants and the SmartApprove judge included; where nobody can
                // answer (sub-agent, scheduled, hidden), it is refused.
                if kaji_mode != KajiMode::Chat && !denied {
                    if let Some(prompt) =
                        crate::config::connectors::confirmation_prompt(tool_name, arguments)
                    {
                        let (action, reason) = if self.session_can_confirm(session_id).await {
                            (
                                InspectionAction::RequireApproval(Some(prompt)),
                                "Connector writes are confirmed in every mode".to_string(),
                            )
                        } else {
                            (
                                InspectionAction::Deny,
                                "connector writes need a person to confirm them".to_string(),
                            )
                        };
                        results.push(InspectionResult {
                            tool_request_id: request.id.clone(),
                            action,
                            reason,
                            confidence: 1.0,
                            inspector_name: self.name().to_string(),
                            finding_id: None,
                        });
                        continue;
                    }
                }

                let action = match kaji_mode {
                    KajiMode::Chat => continue,
                    // An explicit never_allow rule outranks every mode, Auto included.
                    _ if denied => InspectionAction::Deny,
                    KajiMode::Auto => InspectionAction::Allow,
                    KajiMode::Approve | KajiMode::SmartApprove => {
                        // 1. Session grants, then persisted grants
                        if self.granted(
                            session_id,
                            tool_name,
                            arguments,
                            session_working_dir.as_deref(),
                        ) {
                            InspectionAction::Allow
                        } else if permission_manager.asks_before(tool_name) {
                            InspectionAction::RequireApproval(None)
                        // 2. In SmartApprove, reads stay unasked only inside the working directory
                        } else if kaji_mode == KajiMode::SmartApprove && is_read_tool(tool_name) {
                            if reads_inside(arguments, session_working_dir.as_deref()) {
                                InspectionAction::Allow
                            } else {
                                InspectionAction::RequireApproval(None)
                            }
                        // 3. Read-only annotations and local read-only verdicts in SmartApprove mode
                        } else if kaji_mode == KajiMode::SmartApprove
                            && (self.is_readonly_annotated_tool(tool_name)
                                || is_process_control(tool_name, arguments)
                                || is_session_state_tool(tool_name)
                                || is_read_only_shell_call(
                                    tool_name,
                                    arguments,
                                    session_working_dir.as_deref(),
                                ))
                        {
                            InspectionAction::Allow
                        // 4. Special case for extension management
                        } else if tool_name == MANAGE_EXTENSIONS_TOOL_NAME_COMPLETE {
                            InspectionAction::RequireApproval(Some(
                                "Extension management requires approval for security".to_string(),
                            ))
                        // 5. Defer to LLM detection (SmartApprove, uncached or legacy cached allow)
                        } else if kaji_mode == KajiMode::SmartApprove
                            && matches!(
                                permission_manager.get_smart_approve_permission(tool_name),
                                None | Some(PermissionLevel::AlwaysAllow)
                            )
                        {
                            llm_detect_candidates.push(request);
                            continue;
                        // 6. Default: require approval for unknown tools
                        } else if is_background_shell(tool_name, arguments) {
                            InspectionAction::RequireApproval(Some(
                                BACKGROUND_SHELL_PROMPT.to_string(),
                            ))
                        } else {
                            InspectionAction::RequireApproval(None)
                        }
                    }
                };

                let reason = match &action {
                    InspectionAction::Allow => {
                        if kaji_mode == KajiMode::Auto {
                            "Auto mode - all tools approved".to_string()
                        } else if self.is_readonly_annotated_tool(tool_name) {
                            "Tool annotated as read-only".to_string()
                        } else if kaji_mode == KajiMode::SmartApprove
                            && is_process_control(tool_name, arguments)
                        {
                            "Reads or stops a process the session started".to_string()
                        } else if kaji_mode == KajiMode::SmartApprove
                            && is_session_state_tool(tool_name)
                        {
                            "Changes only the session's own state".to_string()
                        } else if kaji_mode == KajiMode::SmartApprove
                            && is_read_only_shell_call(
                                tool_name,
                                arguments,
                                session_working_dir.as_deref(),
                            )
                        {
                            "Command only reads inside the working directory".to_string()
                        } else {
                            "User permission allows this tool".to_string()
                        }
                    }
                    InspectionAction::Deny => refusal.as_ref().map_or_else(
                        || "User permission denies this tool".to_string(),
                        PolicyRefusal::reason,
                    ),
                    InspectionAction::RequireApproval(_) => {
                        if tool_name == MANAGE_EXTENSIONS_TOOL_NAME_COMPLETE {
                            "Extension management requires user approval".to_string()
                        } else {
                            "Tool requires user approval".to_string()
                        }
                    }
                };

                results.push(InspectionResult {
                    tool_request_id: request.id.clone(),
                    action,
                    reason,
                    confidence: 1.0, // Permission decisions are definitive
                    inspector_name: self.name().to_string(),
                    finding_id: None,
                });
            }
        }

        // LLM-based read-only detection for deferred SmartApprove candidates
        if !llm_detect_candidates.is_empty() {
            let detected_request_ids: HashSet<String> = match self.provider.lock().await.clone() {
                Some(provider) => detect_read_only_requests(
                    provider,
                    &self.session_manager,
                    session_id,
                    llm_detect_candidates.to_vec(),
                )
                .await
                .into_iter()
                .collect(),
                None => Default::default(),
            };

            for candidate in &llm_detect_candidates {
                let is_readonly = detected_request_ids.contains(&candidate.id);

                cache_non_readonly_decision(permission_manager, candidate, is_readonly);

                results.push(InspectionResult {
                    tool_request_id: candidate.id.clone(),
                    action: if is_readonly {
                        InspectionAction::Allow
                    } else {
                        InspectionAction::RequireApproval(None)
                    },
                    reason: if is_readonly {
                        "LLM detected as read-only".to_string()
                    } else {
                        "Tool requires user approval".to_string()
                    },
                    confidence: 1.0, // Permission decisions are definitive
                    inspector_name: self.name().to_string(),
                    finding_id: None,
                });
            }
        }

        Ok(results)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::model::CallToolRequestParams;
    use rmcp::object;
    use std::sync::Arc;
    use test_case::test_case;
    use tokio::sync::Mutex;

    async fn inspect_tool(
        mode: KajiMode,
        smart_approved: bool,
        user_permission: Option<PermissionLevel>,
        smart_approve_cache: Option<PermissionLevel>,
    ) -> (InspectionAction, Option<PermissionLevel>) {
        let pm = Arc::new(PermissionManager::new(tempfile::tempdir().unwrap().keep()));
        if let Some(level) = user_permission {
            pm.update_user_permission("tool", level);
        }
        if let Some(level) = smart_approve_cache {
            pm.update_smart_approve_permission("tool", level);
        }
        let session_manager = Arc::new(crate::session::SessionManager::new(
            tempfile::tempdir().unwrap().keep(),
        ));
        let inspector =
            PermissionInspector::new(Arc::clone(&pm), Arc::new(Mutex::new(None)), session_manager);
        if smart_approved {
            *inspector.readonly_tools.write().unwrap() = ["tool".to_string()].into_iter().collect();
        }
        let req = ToolRequest {
            id: "req".into(),
            tool_call: Ok(CallToolRequestParams::new("tool").with_arguments(object!({}))),
            metadata: None,
            tool_meta: None,
        };
        let mut results = inspector
            .inspect(kaji_test_support::TEST_SESSION_ID, &[req], &[], mode)
            .await
            .unwrap();

        (
            results.remove(0).action,
            pm.get_smart_approve_permission("tool"),
        )
    }

    #[test_case(KajiMode::Auto, false, None, InspectionAction::Allow; "auto_allows")]
    #[test_case(KajiMode::SmartApprove, true, None, InspectionAction::Allow; "smart_approve_annotation_allows")]
    #[test_case(KajiMode::SmartApprove, false, Some(PermissionLevel::AlwaysAllow), InspectionAction::RequireApproval(None); "smart_approve_ignores_legacy_cached_allow")]
    #[test_case(KajiMode::SmartApprove, false, Some(PermissionLevel::AskBefore), InspectionAction::RequireApproval(None); "smart_approve_cached_ask")]
    #[test_case(KajiMode::SmartApprove, false, None, InspectionAction::RequireApproval(None); "smart_approve_unknown_defers")]
    #[test_case(KajiMode::Approve, false, None, InspectionAction::RequireApproval(None); "approve_requires_approval")]
    #[test_case(KajiMode::Approve, false, Some(PermissionLevel::AlwaysAllow), InspectionAction::RequireApproval(None); "approve_ignores_cache")]
    #[test_case(KajiMode::Approve, true, None, InspectionAction::RequireApproval(None); "approve_ignores_annotation")]
    #[tokio::test]
    async fn test_inspect_action(
        mode: KajiMode,
        smart_approved: bool,
        cache: Option<PermissionLevel>,
        expected: InspectionAction,
    ) {
        let (action, _) = inspect_tool(mode, smart_approved, None, cache).await;
        assert_eq!(action, expected);
    }

    #[test_case(PermissionLevel::AlwaysAllow, InspectionAction::Allow; "explicit_allow")]
    #[test_case(PermissionLevel::AskBefore, InspectionAction::RequireApproval(None); "explicit_ask")]
    #[test_case(PermissionLevel::NeverAllow, InspectionAction::Deny; "explicit_deny")]
    #[tokio::test]
    async fn smart_approve_preserves_user_permission_over_legacy_cache(
        user_permission: PermissionLevel,
        expected: InspectionAction,
    ) {
        let (action, cache) = inspect_tool(
            KajiMode::SmartApprove,
            false,
            Some(user_permission),
            Some(PermissionLevel::AlwaysAllow),
        )
        .await;

        assert_eq!(action, expected);
        assert_eq!(cache, Some(PermissionLevel::AlwaysAllow));
    }

    #[tokio::test]
    async fn smart_approve_rejudges_legacy_cached_allow() {
        let (action, cache) = inspect_tool(
            KajiMode::SmartApprove,
            false,
            None,
            Some(PermissionLevel::AlwaysAllow),
        )
        .await;

        assert_eq!(action, InspectionAction::RequireApproval(None));
        assert_eq!(cache, Some(PermissionLevel::AskBefore));
    }

    const SHELL: &str = "shell";
    const SESSION: &str = "session-1";

    fn shell_inspector() -> PermissionInspector {
        let permission_manager =
            Arc::new(PermissionManager::new(tempfile::tempdir().unwrap().keep()));
        let session_manager = Arc::new(crate::session::SessionManager::new(
            tempfile::tempdir().unwrap().keep(),
        ));
        PermissionInspector::new(
            permission_manager,
            Arc::new(Mutex::new(None)),
            session_manager,
        )
    }

    async fn inspect_shell(
        inspector: &PermissionInspector,
        session_id: &str,
        command: &str,
    ) -> InspectionAction {
        inspect_shell_in_mode(inspector, session_id, command, KajiMode::Approve).await
    }

    async fn inspect_shell_in_mode(
        inspector: &PermissionInspector,
        session_id: &str,
        command: &str,
        mode: KajiMode,
    ) -> InspectionAction {
        let request = ToolRequest {
            id: "req".into(),
            tool_call: Ok(
                CallToolRequestParams::new(SHELL).with_arguments(object!({ "command": command }))
            ),
            metadata: None,
            tool_meta: None,
        };
        inspector
            .inspect(session_id, &[request], &[], mode)
            .await
            .unwrap()
            .remove(0)
            .action
    }

    /// Same precedence as the file-level case below, but through the store's
    /// own writer: approving one call must never widen into the tool-wide
    /// `ask_before` the user set with `kaji configure`.
    #[tokio::test]
    async fn a_grant_recorded_over_an_ask_before_still_asks_for_the_rest() {
        let inspector = shell_inspector();
        inspector
            .permission_manager
            .update_user_permission(SHELL, PermissionLevel::AskBefore);
        inspector
            .permission_manager
            .add_grant(SHELL, Some(&Spec::prefix("cargo test")));

        *inspector.readonly_tools.write().unwrap() = [SHELL.to_string()].into_iter().collect();

        assert_eq!(
            inspect_shell_in_mode(
                &inspector,
                SESSION,
                "cargo test --all",
                KajiMode::SmartApprove
            )
            .await,
            InspectionAction::Allow
        );
        assert_eq!(
            inspect_shell_in_mode(&inspector, SESSION, "cargo build", KajiMode::SmartApprove).await,
            InspectionAction::RequireApproval(None)
        );
    }

    #[tokio::test]
    async fn a_narrow_grant_does_not_cancel_a_name_level_ask_before() {
        let config_dir = tempfile::tempdir().unwrap().keep();
        std::fs::write(
            config_dir.join("permission.yaml"),
            "user:\n  always_allow:\n  - shell(cargo test *)\n  ask_before:\n  - shell\n  never_allow: []\n",
        )
        .unwrap();
        let session_manager = Arc::new(crate::session::SessionManager::new(
            tempfile::tempdir().unwrap().keep(),
        ));
        let inspector = PermissionInspector::new(
            Arc::new(PermissionManager::new(config_dir)),
            Arc::new(Mutex::new(None)),
            session_manager,
        );
        *inspector.readonly_tools.write().unwrap() = [SHELL.to_string()].into_iter().collect();

        assert_eq!(
            inspect_shell_in_mode(&inspector, SESSION, "cargo build", KajiMode::SmartApprove).await,
            InspectionAction::RequireApproval(None)
        );
        assert_eq!(
            inspect_shell_in_mode(
                &inspector,
                SESSION,
                "cargo test --all",
                KajiMode::SmartApprove
            )
            .await,
            InspectionAction::Allow
        );
    }

    #[tokio::test]
    async fn a_prefix_grant_does_not_cover_a_line_broken_command() {
        let inspector = shell_inspector();
        inspector
            .permission_manager
            .add_grant(SHELL, Some(&Spec::prefix("cargo test")));

        assert_eq!(
            inspect_shell(&inspector, SESSION, "cargo test\nrm -rf /").await,
            InspectionAction::RequireApproval(None)
        );
    }

    #[tokio::test]
    async fn a_denial_beats_a_session_grant() {
        let inspector = shell_inspector();
        inspector.grant_for_session(SESSION, SHELL, Some(&Spec::prefix("cargo test")));
        inspector
            .permission_manager
            .update_user_permission(SHELL, PermissionLevel::NeverAllow);

        assert_eq!(
            inspect_shell(&inspector, SESSION, "cargo test --all").await,
            InspectionAction::Deny
        );
    }

    #[tokio::test]
    async fn a_session_grant_beats_ask_before() {
        let inspector = shell_inspector();
        inspector
            .permission_manager
            .update_user_permission(SHELL, PermissionLevel::AskBefore);
        inspector.grant_for_session(SESSION, SHELL, Some(&Spec::prefix("cargo test")));

        assert_eq!(
            inspect_shell(&inspector, SESSION, "cargo test --all").await,
            InspectionAction::Allow
        );
        assert_eq!(
            inspect_shell(&inspector, "other-session", "cargo test --all").await,
            InspectionAction::RequireApproval(None)
        );
    }

    #[tokio::test]
    async fn a_persisted_rule_covers_only_matching_stages() {
        let inspector = shell_inspector();
        inspector
            .permission_manager
            .add_grant(SHELL, Some(&Spec::prefix("cargo test")));

        assert_eq!(
            inspect_shell(&inspector, SESSION, "cargo test --all").await,
            InspectionAction::Allow
        );
        assert_eq!(
            inspect_shell(&inspector, SESSION, "cargo test && rm -rf /").await,
            InspectionAction::RequireApproval(None)
        );
    }

    #[tokio::test]
    async fn a_legacy_tool_name_grant_covers_every_call() {
        let inspector = shell_inspector();
        inspector
            .permission_manager
            .update_user_permission(SHELL, PermissionLevel::AlwaysAllow);

        assert_eq!(
            inspect_shell(&inspector, SESSION, "rm -rf /").await,
            InspectionAction::Allow
        );
    }

    #[test]
    fn smart_approve_only_caches_negative_name_wide_decisions() {
        let pm = PermissionManager::new(tempfile::tempdir().unwrap().keep());
        let req = ToolRequest {
            id: "read-request".into(),
            tool_call: Ok(
                CallToolRequestParams::new("multipurpose").with_arguments(object!({
                    "command": "view status",
                })),
            ),
            metadata: None,
            tool_meta: None,
        };

        cache_non_readonly_decision(&pm, &req, true);
        assert_eq!(pm.get_smart_approve_permission("multipurpose"), None);

        cache_non_readonly_decision(&pm, &req, false);
        assert_eq!(
            pm.get_smart_approve_permission("multipurpose"),
            Some(PermissionLevel::AskBefore)
        );
    }
}

#[cfg(test)]
mod connector_write_tests {
    use super::*;
    use crate::session::session_manager::SessionType;
    use rmcp::model::CallToolRequestParams;
    use rmcp::object;
    use tokio::sync::Mutex;

    struct Fixture {
        permission_manager: Arc<PermissionManager>,
        session_manager: Arc<crate::session::SessionManager>,
        inspector: PermissionInspector,
    }

    fn fixture() -> Fixture {
        let permission_manager =
            Arc::new(PermissionManager::new(tempfile::tempdir().unwrap().keep()));
        let session_manager = Arc::new(crate::session::SessionManager::new(
            tempfile::tempdir().unwrap().keep(),
        ));
        let inspector = PermissionInspector::new(
            Arc::clone(&permission_manager),
            Arc::new(Mutex::new(None)),
            Arc::clone(&session_manager),
        );
        Fixture {
            permission_manager,
            session_manager,
            inspector,
        }
    }

    impl Fixture {
        async fn session(&self, session_type: SessionType) -> String {
            self.session_manager
                .create_session(
                    tempfile::tempdir().unwrap().keep(),
                    "connector writes".to_owned(),
                    session_type,
                    KajiMode::Auto,
                )
                .await
                .unwrap()
                .id
        }

        async fn inspect(&self, session_id: &str, tool: &str, mode: KajiMode) -> InspectionAction {
            let request = ToolRequest {
                id: "write".into(),
                tool_call: Ok(CallToolRequestParams::new(tool.to_owned())
                    .with_arguments(object!({ "op": "resolve", "project": "g/p", "iid": 4 }))),
                metadata: None,
                tool_meta: None,
            };
            self.inspector
                .inspect(session_id, &[request], &[], mode)
                .await
                .unwrap()
                .remove(0)
                .action
        }
    }

    #[tokio::test]
    async fn a_connector_write_needs_a_confirmation_in_every_mode() {
        let fixture = fixture();
        let session = fixture.session(SessionType::User).await;
        for mode in [KajiMode::Auto, KajiMode::Approve, KajiMode::SmartApprove] {
            for tool in [
                "gitlab_write",
                "connectors__gitlab_write",
                "functions.gitlab_write",
            ] {
                assert!(
                    matches!(
                        fixture.inspect(&session, tool, mode).await,
                        InspectionAction::RequireApproval(Some(_))
                    ),
                    "{tool} in {mode:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn grants_and_the_read_only_annotation_cannot_skip_it() {
        let fixture = fixture();
        let session = fixture.session(SessionType::User).await;
        fixture
            .inspector
            .grant_for_session(&session, "redmine_write", None);
        fixture
            .permission_manager
            .update_user_permission("redmine_write", PermissionLevel::AlwaysAllow);
        *fixture.inspector.readonly_tools.write().unwrap() =
            ["redmine_write".to_string()].into_iter().collect();

        for mode in [KajiMode::Approve, KajiMode::SmartApprove] {
            assert!(matches!(
                fixture.inspect(&session, "redmine_write", mode).await,
                InspectionAction::RequireApproval(Some(_))
            ));
        }
    }

    #[tokio::test]
    async fn sessions_nobody_answers_refuse_it() {
        let fixture = fixture();
        for session_type in [
            SessionType::SubAgent,
            SessionType::Scheduled,
            SessionType::Hidden,
        ] {
            let session = fixture.session(session_type).await;
            assert_eq!(
                fixture
                    .inspect(&session, "gitlab_write", KajiMode::Auto)
                    .await,
                InspectionAction::Deny
            );
        }
        assert_eq!(
            fixture
                .inspect("no-such-session", "gitlab_write", KajiMode::Auto)
                .await,
            InspectionAction::Deny
        );
    }

    #[tokio::test]
    async fn never_allow_still_wins_and_reads_keep_the_mode_rules() {
        let fixture = fixture();
        let session = fixture.session(SessionType::User).await;
        assert_eq!(
            fixture.inspect(&session, "gitlab", KajiMode::Auto).await,
            InspectionAction::Allow
        );
        fixture
            .permission_manager
            .update_user_permission("gitlab_write", PermissionLevel::NeverAllow);
        assert_eq!(
            fixture
                .inspect(&session, "gitlab_write", KajiMode::Auto)
                .await,
            InspectionAction::Deny
        );
    }
}

#[cfg(all(test, unix))]
mod smart_approve_reads_tests {
    use super::*;
    use crate::session::session_manager::SessionType;
    use rmcp::model::CallToolRequestParams;
    use rmcp::object;
    use tokio::sync::Mutex;

    struct Fixture {
        _root: tempfile::TempDir,
        working_dir: std::path::PathBuf,
        session: String,
        inspector: PermissionInspector,
    }

    async fn fixture() -> Fixture {
        let root = tempfile::tempdir().unwrap();
        let working_dir = root.path().join("project");
        std::fs::create_dir_all(working_dir.join("app")).unwrap();
        std::fs::write(working_dir.join("README.md"), "readme").unwrap();
        std::fs::write(root.path().join("secret"), "outside").unwrap();
        std::fs::create_dir_all(working_dir.join("config")).unwrap();
        std::fs::write(working_dir.join(".env"), "TOKEN=x").unwrap();
        std::fs::write(working_dir.join("config/secrets.yaml"), "token: x").unwrap();
        std::os::unix::fs::symlink(working_dir.join(".env"), working_dir.join("notes.txt"))
            .unwrap();
        let working_dir = working_dir.canonicalize().unwrap();
        let permission_manager = Arc::new(PermissionManager::new(root.path().join("config")));
        let session_manager = Arc::new(crate::session::SessionManager::new(
            root.path().join("sessions"),
        ));
        let session = session_manager
            .create_session(
                working_dir.clone(),
                "smart reads".to_owned(),
                SessionType::User,
                KajiMode::SmartApprove,
            )
            .await
            .unwrap()
            .id;
        let inspector = PermissionInspector::new(
            permission_manager,
            Arc::new(Mutex::new(None)),
            session_manager,
        );
        inspector.apply_tool_annotations(
            &crate::agents::platform_extensions::developer::DeveloperClient::get_tools(),
        );
        Fixture {
            _root: root,
            working_dir,
            session,
            inspector,
        }
    }

    impl Fixture {
        async fn inspect(
            &self,
            tool: &str,
            arguments: JsonObject,
            mode: KajiMode,
        ) -> InspectionAction {
            let request = ToolRequest {
                id: "req".into(),
                tool_call: Ok(CallToolRequestParams::new(tool.to_owned()).with_arguments(arguments)),
                metadata: None,
                tool_meta: None,
            };
            self.inspector
                .inspect(&self.session, &[request], &[], mode)
                .await
                .unwrap()
                .remove(0)
                .action
        }

        async fn shell(&self, command: &str, mode: KajiMode) -> InspectionAction {
            let command = command.replace("{wd}", self.working_dir.to_str().unwrap());
            self.inspect("shell", object!({ "command": command }), mode)
                .await
        }
    }

    const READS: [&str; 10] = [
        "ls",
        "ls -la app",
        "cat README.md",
        "head -n 5 README.md",
        "grep -rn TOKEN .",
        "find . -name '*.md'",
        "grep -rn readme . | head -5",
        "cd {wd} && cat README.md",
        "cd app && ls",
        "wc -l README.md; pwd",
    ];

    const STILL_ASKED: [&str; 31] = [
        "git status",
        "git diff",
        "git log --oneline -3",
        "git show HEAD",
        "git branch --list",
        "git rev-parse --show-toplevel",
        "cat .env",
        "cat .ENV",
        "cat README.md .env",
        "cat notes.txt",
        "grep TOKEN config/secrets.yaml",
        "head -n 1 config/SECRETS.yaml",
        "cd config && cat secrets.yaml",
        "cat README.md > copy.md",
        "find . -delete",
        "git status; rm -rf .",
        "ls $(rm x)",
        "cat /etc/shadow",
        "cd / && ls",
        "grep -r x . | xargs rm",
        "cat ../secret",
        "ls | tee out.txt",
        "sudo ls",
        "FOO=1 ls",
        "git branch topic",
        "cat ~/.ssh/id_rsa",
        "ls && rm -rf app",
        "find . -exec rm -rf x ;",
        "tail -f README.md",
        "cat *",
        "rm README.md",
    ];

    #[tokio::test]
    async fn smart_approve_runs_reads_inside_the_working_directory_without_asking() {
        let fixture = fixture().await;
        for command in READS {
            assert_eq!(
                fixture.shell(command, KajiMode::SmartApprove).await,
                InspectionAction::Allow,
                "{command}"
            );
        }
    }

    #[tokio::test]
    async fn smart_approve_still_asks_for_everything_else() {
        let fixture = fixture().await;
        for command in STILL_ASKED {
            assert_eq!(
                fixture.shell(command, KajiMode::SmartApprove).await,
                InspectionAction::RequireApproval(None),
                "{command}"
            );
        }
    }

    #[tokio::test]
    async fn approve_mode_still_asks_for_every_read() {
        let fixture = fixture().await;
        for command in READS {
            assert_eq!(
                fixture.shell(command, KajiMode::Approve).await,
                InspectionAction::RequireApproval(None),
                "{command}"
            );
        }
        assert_eq!(
            fixture
                .inspect("read", object!({ "path": "README.md" }), KajiMode::Approve)
                .await,
            InspectionAction::RequireApproval(None)
        );
        assert_eq!(
            fixture
                .inspect(
                    "todo__todo_write",
                    object!({ "content": "- step" }),
                    KajiMode::Approve
                )
                .await,
            InspectionAction::RequireApproval(None)
        );
    }

    #[tokio::test]
    async fn a_background_read_still_asks() {
        let fixture = fixture().await;
        for flag in ["background", "stdin"] {
            let mut arguments = object!({ "command": "ls" });
            arguments.insert(flag.to_string(), true.into());
            assert!(
                matches!(
                    fixture
                        .inspect("shell", arguments, KajiMode::SmartApprove)
                        .await,
                    InspectionAction::RequireApproval(_)
                ),
                "{flag}"
            );
        }
    }

    #[tokio::test]
    async fn a_never_allow_rule_outranks_the_read_only_list() {
        let fixture = fixture().await;
        fixture
            .inspector
            .permission_manager
            .update_user_permission("shell(cat README.md)", PermissionLevel::NeverAllow);
        fixture
            .inspector
            .permission_manager
            .update_user_permission("read(README.md)", PermissionLevel::NeverAllow);
        assert_eq!(
            fixture.shell("cat README.md", KajiMode::SmartApprove).await,
            InspectionAction::Deny
        );
        assert_eq!(
            fixture
                .inspect(
                    "read",
                    object!({ "path": "README.md" }),
                    KajiMode::SmartApprove
                )
                .await,
            InspectionAction::Deny
        );
    }

    #[tokio::test]
    async fn an_ask_before_set_by_the_user_outranks_the_read_only_list() {
        let fixture = fixture().await;
        fixture
            .inspector
            .permission_manager
            .update_user_permission("shell", PermissionLevel::AskBefore);
        assert_eq!(
            fixture.shell("ls", KajiMode::SmartApprove).await,
            InspectionAction::RequireApproval(None)
        );
    }

    #[tokio::test]
    async fn smart_approve_reads_and_tracks_todos_without_asking() {
        let fixture = fixture().await;
        assert_eq!(
            fixture
                .inspect(
                    "read",
                    object!({ "path": "README.md" }),
                    KajiMode::SmartApprove
                )
                .await,
            InspectionAction::Allow
        );
        assert_eq!(
            fixture
                .inspect(
                    "todo__todo_write",
                    object!({ "content": "- step" }),
                    KajiMode::SmartApprove
                )
                .await,
            InspectionAction::Allow
        );
        for outside in ["../secret", "/etc/hosts"] {
            assert_eq!(
                fixture
                    .inspect("read", object!({ "path": outside }), KajiMode::SmartApprove)
                    .await,
                InspectionAction::RequireApproval(None),
                "{outside}"
            );
        }
    }

    /// A credential file asks in SmartApprove whatever reads it, the read tool
    /// included, through a link or another case alike; Approve asks as before.
    #[tokio::test]
    async fn credential_files_are_never_read_without_asking() {
        let fixture = fixture().await;
        for path in [".env", ".Env", "notes.txt", "config/secrets.yaml"] {
            for mode in [KajiMode::SmartApprove, KajiMode::Approve] {
                assert_eq!(
                    fixture
                        .inspect("read", object!({ "path": path }), mode)
                        .await,
                    InspectionAction::RequireApproval(None),
                    "{path} in {mode:?}"
                );
            }
        }
    }

    /// A session grant holds whether the model writes `cd <working dir> &&`
    /// before the command or not, and only for that directory.
    #[tokio::test]
    async fn session_grants_ignore_a_cd_into_the_working_directory() {
        let fixture = fixture().await;
        fixture.inspector.grant_for_session(
            &fixture.session,
            "shell",
            Some(&Spec::prefix("cargo test")),
        );
        for (command, expected) in [
            ("cd {wd} && cargo test --all", InspectionAction::Allow),
            ("cd {wd}  &&  cargo   test", InspectionAction::Allow),
            (
                "cd {wd}/app && cargo test",
                InspectionAction::RequireApproval(None),
            ),
            (
                "cd / && cargo test",
                InspectionAction::RequireApproval(None),
            ),
            (
                "cd {wd} && cargo test && cargo publish",
                InspectionAction::RequireApproval(None),
            ),
        ] {
            assert_eq!(
                fixture.shell(command, KajiMode::Approve).await,
                expected,
                "{command}"
            );
        }
    }
}
