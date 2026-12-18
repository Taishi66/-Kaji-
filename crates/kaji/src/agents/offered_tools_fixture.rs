//! An extension that offers tools by name and runs nothing: a test that
//! needs a call to reach a real, offered tool registers it.

use std::sync::Arc;

use rmcp::model::{
    CallToolResult, ContentBlock, Implementation, InitializeResult, JsonObject, ListToolsResult,
    ServerCapabilities, Tool,
};
use tokio_util::sync::CancellationToken;

use crate::agents::extension::ExtensionConfig;
use crate::agents::mcp_client::{Error, McpClientTrait};
use crate::agents::tool_execution::ToolCallContext;
use crate::agents::Agent;

pub(crate) struct OfferedTools {
    info: InitializeResult,
    tools: Vec<String>,
}

#[async_trait::async_trait]
impl McpClientTrait for OfferedTools {
    async fn list_tools(
        &self,
        _session_id: &str,
        _next_cursor: Option<String>,
        _cancellation_token: CancellationToken,
    ) -> Result<ListToolsResult, Error> {
        Ok(ListToolsResult {
            tools: self
                .tools
                .iter()
                .map(|name| {
                    let schema = serde_json::json!({
                        "type": "object",
                        "properties": { "command": { "type": "string" } },
                    });
                    Tool::new(
                        name.clone(),
                        "Fixture tool taking a command".to_string(),
                        Arc::new(schema.as_object().cloned().unwrap_or_default()),
                    )
                })
                .collect(),
            ..Default::default()
        })
    }

    async fn call_tool(
        &self,
        _ctx: &ToolCallContext,
        name: &str,
        _arguments: Option<JsonObject>,
        _cancellation_token: CancellationToken,
    ) -> Result<CallToolResult, Error> {
        if name.starts_with("failing") {
            return Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                "{name} failed"
            ))]));
        }
        Ok(CallToolResult::success(vec![ContentBlock::text(format!(
            "{name} ran"
        ))]))
    }

    fn get_info(&self) -> Option<&InitializeResult> {
        Some(&self.info)
    }
}

/// Registers `extension` on `agent`, offering `tools` under their plain names.
pub(crate) async fn offer_tools(agent: &Agent, extension: &str, tools: &[&str]) {
    let client = OfferedTools {
        info: InitializeResult::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(
                extension.to_string(),
                "test".to_string(),
            )),
        tools: tools.iter().map(|tool| tool.to_string()).collect(),
    };
    let info = client.info.clone();
    agent
        .extension_manager
        .add_client(
            extension.into(),
            ExtensionConfig::Platform {
                name: extension.into(),
                description: "Fixture tools".into(),
                display_name: None,
                bundled: None,
                available_tools: vec![],
            },
            Arc::new(client),
            Some(info),
            None,
        )
        .await;
}
