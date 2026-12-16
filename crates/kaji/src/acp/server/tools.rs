use super::*;
use crate::agents::extension_manager::get_parameter_names;
use crate::agents::reply_parts::is_tool_visible_to_app;
use crate::config::permission::PermissionLevel;
use kaji_sdk_types::custom_requests::{ToolListItem, ToolPermissionLevel};
use rmcp::model::CallToolRequestParams;

impl KajiAcpAgent {
    pub(super) async fn on_get_tools(
        &self,
        req: GetToolsRequest,
    ) -> Result<GetToolsResponse, agent_client_protocol::Error> {
        let session_id = &req.session_id;
        let agent = self.get_session_agent(&req.session_id).await?;
        let kaji_mode = agent.kaji_mode().await;
        let permission_manager = self.permission_manager();

        let mut tools: Vec<ToolListItem> = agent
            .list_tools(session_id, req.extension_name)
            .await
            .into_iter()
            .map(|tool| {
                let permission = permission_manager
                    .get_tool_wide_permission(&tool.name)
                    .or_else(|| {
                        if kaji_mode == KajiMode::SmartApprove {
                            permission_manager.get_smart_approve_permission(&tool.name)
                        } else if kaji_mode == KajiMode::Approve {
                            Some(PermissionLevel::AskBefore)
                        } else {
                            None
                        }
                    })
                    .map(|p| match p {
                        PermissionLevel::AlwaysAllow => ToolPermissionLevel::AlwaysAllow,
                        PermissionLevel::AskBefore => ToolPermissionLevel::AskBefore,
                        PermissionLevel::NeverAllow => ToolPermissionLevel::NeverAllow,
                    });
                ToolListItem {
                    name: tool.name.to_string(),
                    description: tool
                        .description
                        .as_ref()
                        .map(|d| d.as_ref().to_string())
                        .unwrap_or_default(),
                    parameters: get_parameter_names(&tool),
                    permission,
                    input_schema: serde_json::Value::Object(tool.input_schema.as_ref().clone()),
                    output_schema: tool
                        .output_schema
                        .as_ref()
                        .map(|s| serde_json::to_value(s).unwrap_or(serde_json::Value::Null)),
                }
            })
            .collect();
        tools.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(GetToolsResponse { tools })
    }

    pub(super) async fn on_call_tool(
        &self,
        req: KajiToolCallRequest,
    ) -> Result<KajiToolCallResponse, agent_client_protocol::Error> {
        let session_id = &req.session_id;
        let agent = self.get_session_agent(&req.session_id).await?;
        let tools = agent.list_tools(session_id, None).await;

        let Some(tool) = tools.iter().find(|t| *t.name == req.name) else {
            return Err(agent_client_protocol::Error::invalid_params().data("tool not found"));
        };

        if !is_tool_visible_to_app(tool) {
            return Err(agent_client_protocol::Error::invalid_params()
                .data("tool is not visible to app clients"));
        }

        let arguments = match req.arguments {
            serde_json::Value::Object(map) => Some(map),
            serde_json::Value::Null => None,
            _ => {
                return Err(agent_client_protocol::Error::invalid_params()
                    .data("tool arguments must be an object"));
            }
        };

        let session = self
            .session_manager
            .get_session(session_id, false)
            .await
            .map_err(|_| {
                agent_client_protocol::Error::resource_not_found(Some(session_id.to_string()))
                    .data(format!("Session not found: {}", session_id))
            })?;

        if let Some(refusal) = app_call_refusal(
            &self.permission_manager(),
            &req.name,
            arguments.as_ref(),
            &session.working_dir,
        ) {
            return Err(agent_client_protocol::Error::invalid_params().data(refusal));
        }

        let tool_call = {
            let mut params = CallToolRequestParams::new(req.name);
            if let Some(args) = arguments {
                params = params.with_arguments(args);
            }
            params
        };
        if let Some(refusal) = agent
            .extension_manager
            .sandbox_refusal(session_id, &tool_call, Some(&session.working_dir))
            .await
        {
            return Err(agent_client_protocol::Error::invalid_params().data(refusal));
        }

        let ctx = crate::agents::ToolCallContext::new(
            session_id.clone(),
            Some(session.working_dir),
            None,
        );
        let tool_result = agent
            .extension_manager
            .dispatch_tool_call(&ctx, tool_call, CancellationToken::new())
            .await
            .map_err(|e| agent_client_protocol::Error::internal_error().data(e.to_string()))?;

        let result = tool_result
            .result
            .await
            .map_err(|e| agent_client_protocol::Error::internal_error().data(e.to_string()))?;

        let content = result
            .content
            .into_iter()
            .map(serde_json::to_value)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| agent_client_protocol::Error::internal_error().data(e.to_string()))?;

        Ok(KajiToolCallResponse {
            content,
            structured_content: result.structured_content,
            is_error: result.is_error.unwrap_or(false),
            meta: result.meta.and_then(|m| serde_json::to_value(m).ok()),
        })
    }

    pub(super) async fn on_set_tool_permissions(
        &self,
        req: SetToolPermissionsRequest,
    ) -> Result<SetToolPermissionsResponse, agent_client_protocol::Error> {
        let permission_manager = self.permission_manager();
        for entry in &req.tool_permissions {
            let level = match entry.permission {
                ToolPermissionLevel::AlwaysAllow => PermissionLevel::AlwaysAllow,
                ToolPermissionLevel::AskBefore => PermissionLevel::AskBefore,
                ToolPermissionLevel::NeverAllow => PermissionLevel::NeverAllow,
            };
            permission_manager.update_user_permission(&entry.tool_name, level);
        }
        Ok(SetToolPermissionsResponse {})
    }
}

/// Why an app client may not run this call directly. This path has no
/// confirmation step, so a connector write is always refused, and the user's
/// `never_allow` rules hold here as they do in the agent loops.
fn app_call_refusal(
    permission_manager: &PermissionManager,
    name: &str,
    arguments: Option<&rmcp::model::JsonObject>,
    working_dir: &std::path::Path,
) -> Option<String> {
    if crate::config::connectors::is_confirmed_write(name) {
        return Some(format!(
            "{name} needs a person to confirm each call; an app cannot call it directly"
        ));
    }
    if permission_manager.is_call_denied(name, arguments, Some(working_dir)) {
        return Some(format!("{name} is denied by a never_allow rule"));
    }
    None
}

#[cfg(test)]
mod app_call_tests {
    use super::*;

    #[test]
    fn an_app_cannot_write_through_a_connector_or_pass_never_allow() {
        let dir = tempfile::tempdir().unwrap();
        let manager = PermissionManager::new(dir.path().to_path_buf());
        for name in ["gitlab_write", "connectors__redmine_write"] {
            assert!(
                app_call_refusal(&manager, name, None, dir.path()).is_some(),
                "{name}"
            );
        }
        assert_eq!(app_call_refusal(&manager, "okd", None, dir.path()), None);
        manager.update_user_permission("okd", PermissionLevel::NeverAllow);
        assert!(app_call_refusal(&manager, "okd", None, dir.path()).is_some());
    }
}
