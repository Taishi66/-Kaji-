use crate::{
    agents::{
        subagent_approval::{self, SubagentAnswer, SubagentApprovalRequest},
        subagent_task_config::TaskConfig,
        Agent, AgentConfig, AgentEvent, SessionConfig,
    },
    conversation::{
        message::{ActionRequiredData, Message, MessageContent},
        Conversation,
    },
    prompt_template::render_template,
    recipe::Recipe,
};
use anyhow::{anyhow, Result};
use futures::StreamExt;
use rmcp::model::{ErrorCode, ErrorData, Notification, ServerNotification};
#[expect(deprecated)]
use rmcp::model::{LoggingLevel, LoggingMessageNotificationParam};
use serde::Serialize;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info};

pub type OnMessageCallback = Arc<dyn Fn(&Message) + Send + Sync>;

#[derive(Serialize)]
pub struct SubagentPromptContext {
    pub max_turns: usize,
    pub subagent_id: String,
    pub task_instructions: String,
    pub tool_count: usize,
    pub available_tools: String,
}

type AgentMessagesFuture =
    Pin<Box<dyn Future<Output = Result<(Conversation, Option<String>)>> + Send>>;

pub struct SubagentRunParams {
    pub config: AgentConfig,
    pub recipe: Recipe,
    pub task_config: TaskConfig,
    pub return_last_only: bool,
    pub session_id: String,
    pub cancellation_token: Option<CancellationToken>,
    pub on_message: Option<OnMessageCallback>,
    pub notification_tx: Option<tokio::sync::mpsc::UnboundedSender<ServerNotification>>,
}

pub async fn run_subagent_task(params: SubagentRunParams) -> Result<String, anyhow::Error> {
    let return_last_only = params.return_last_only;
    let max_turns = params.task_config.max_turns;
    let cancellation_token = params.cancellation_token.clone();
    let (messages, final_output) = get_agent_messages(params).await.map_err(|e| {
        ErrorData::new(
            ErrorCode::INTERNAL_ERROR,
            format!("Failed to execute task: {}", e),
            None,
        )
    })?;

    if let Some(output) = final_output {
        return Ok(output);
    }

    let stop = if ends_at_max_turns(&messages) {
        Some(SubagentStop::MaxTurns(max_turns))
    } else if cancellation_token.is_some_and(|token| token.is_cancelled()) {
        Some(SubagentStop::Cancelled)
    } else {
        None
    };
    Ok(match stop {
        Some(stop) => stopped_output(&messages, return_last_only, stop),
        None => extract_response_text(&messages, return_last_only),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SubagentStop {
    MaxTurns(Option<usize>),
    Cancelled,
}

fn ends_at_max_turns(messages: &Conversation) -> bool {
    messages.messages().last().is_some_and(|message| {
        message.role == rmcp::model::Role::Assistant
            && message.as_concat_text() == crate::agents::state_machine::MAX_TURNS_MESSAGE
    })
}

/// What a delegate that did not finish hands back: its last text, which the
/// parent would otherwise lose, followed by why it stopped. The max-turns
/// question is addressed to a user the delegate does not have.
fn stopped_output(messages: &Conversation, return_last_only: bool, stop: SubagentStop) -> String {
    let produced: Vec<Message> = messages
        .messages()
        .iter()
        .filter(|message| {
            message.as_concat_text() != crate::agents::state_machine::MAX_TURNS_MESSAGE
        })
        .cloned()
        .collect();
    let partial = if return_last_only {
        produced
            .iter()
            .rev()
            .filter(|message| message.role == rmcp::model::Role::Assistant)
            .map(Message::as_concat_text)
            .find(|text| !text.trim().is_empty())
    } else {
        Some(extract_response_text(
            &Conversation::new_unvalidated(produced),
            false,
        ))
        .filter(|text| !text.trim().is_empty())
    };
    let reason = match stop {
        SubagentStop::MaxTurns(Some(limit)) => {
            format!("it reached its max_turns limit ({limit}) before finishing")
        }
        SubagentStop::MaxTurns(None) => {
            "it reached its max_turns limit before finishing".to_string()
        }
        SubagentStop::Cancelled => "it was cancelled before finishing".to_string(),
    };
    match partial {
        Some(partial) => {
            format!("{partial}\n\n[Subagent stopped: {reason}. The text above is its last output.]")
        }
        None => format!("[Subagent stopped: {reason}. It produced no text output.]"),
    }
}

fn extract_response_text(messages: &Conversation, return_last_only: bool) -> String {
    if return_last_only {
        messages
            .messages()
            .last()
            .and_then(|message| {
                message.content.iter().find_map(|content| match content {
                    crate::conversation::message::MessageContent::Text(text_content) => {
                        Some(text_content.text.clone())
                    }
                    _ => None,
                })
            })
            .unwrap_or_else(|| String::from("No text content in last message"))
    } else {
        let all_text_content: Vec<String> = messages
            .iter()
            .flat_map(|message| {
                message.content.iter().filter_map(|content| match content {
                    crate::conversation::message::MessageContent::Text(text_content) => {
                        Some(text_content.text.clone())
                    }
                    crate::conversation::message::MessageContent::ToolResponse(tool_response) => {
                        if let Ok(result) = &tool_response.tool_result {
                            let texts: Vec<String> = result
                                .content
                                .iter()
                                .filter_map(|content| {
                                    if let rmcp::model::ContentBlock::Text(raw_text_content) =
                                        content
                                    {
                                        Some(raw_text_content.text.clone())
                                    } else {
                                        None
                                    }
                                })
                                .collect();
                            if !texts.is_empty() {
                                Some(format!("Tool result: {}", texts.join("\n")))
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    }
                    _ => None,
                })
            })
            .collect();

        all_text_content.join("\n")
    }
}

pub const SUBAGENT_TOOL_REQUEST_TYPE: &str = "subagent_tool_request";

fn get_agent_messages(params: SubagentRunParams) -> AgentMessagesFuture {
    Box::pin(async move {
        let SubagentRunParams {
            config,
            recipe,
            task_config,
            session_id,
            cancellation_token,
            on_message,
            notification_tx,
            ..
        } = params;

        let system_instructions = recipe.instructions.clone().unwrap_or_default();
        let user_task = recipe
            .prompt
            .clone()
            .unwrap_or_else(|| "Begin.".to_string());
        let agent_label = subagent_label(&recipe, &session_id);

        let agent = Arc::new(Agent::with_config(config));

        agent
            .update_provider(
                task_config.provider.clone(),
                task_config.model_config.clone(),
                &session_id,
            )
            .await
            .map_err(|e| anyhow!("Failed to set provider on sub agent: {}", e))?;

        for extension in &task_config.extensions {
            if let Err(e) = agent.add_extension(extension.clone(), &session_id).await {
                debug!(
                    "Failed to add extension '{}' to subagent: {}",
                    extension.name(),
                    e
                );
            }
        }

        let has_response_schema = recipe.response.is_some();
        agent
            .apply_recipe_components(recipe.response.clone(), true)
            .await;

        let subagent_prompt =
            build_subagent_prompt(&agent, &task_config, &session_id, system_instructions).await?;
        agent.override_system_prompt(subagent_prompt).await;

        let user_message = Message::user().with_text(user_task);
        let mut conversation = Conversation::new_unvalidated(vec![user_message.clone()]);

        agent
            .config
            .session_manager
            .update(&session_id)
            .recipe(Some(recipe.clone()))
            .apply()
            .await?;

        if let Some(activities) = recipe.activities {
            for activity in activities {
                info!("Recipe activity: {}", activity);
            }
        }
        let approval_cancel = cancellation_token.clone();
        let session_config = SessionConfig {
            id: session_id.clone(),
            schedule_id: None,
            max_turns: task_config.max_turns.map(|v| v as u32),
            retry_config: recipe.retry,
        };

        let mut stream =
            crate::session_context::with_session_id(Some(session_id.to_string()), async {
                agent
                    .reply(user_message, session_config, cancellation_token)
                    .await
            })
            .await
            .map_err(|e| anyhow!("Failed to get reply from agent: {}", e))?;

        while let Some(message_result) = stream.next().await {
            match message_result {
                Ok(AgentEvent::Message(msg)) => {
                    if let Some(ref callback) = on_message {
                        callback(&msg);
                    }
                    let asking = Asking {
                        kaji_mode: agent.kaji_mode().await,
                        reason_reaches_model: agent.denial_notes_reach_model().await,
                    };
                    for (call_id, request) in
                        approval_requests(&msg, &session_id, &task_config, &agent_label, &asking)
                    {
                        let answer = match &approval_cancel {
                            Some(token) => tokio::select! {
                                biased;
                                _ = token.cancelled() => None,
                                answer = ask_parent(request) => Some(answer),
                            },
                            None => Some(ask_parent(request).await),
                        };
                        let answer = answer.unwrap_or(SubagentAnswer {
                            permission: crate::permission::Permission::Cancel,
                            note: None,
                        });
                        agent
                            .handle_confirmation_with_note(
                                call_id,
                                crate::permission::PermissionConfirmation {
                                    principal_type: crate::permission::permission_confirmation::PrincipalType::Tool,
                                    permission: answer.permission,
                                },
                                answer.note,
                            )
                            .await;
                    }
                    if let Some(ref tx) = notification_tx {
                        for content in &msg.content {
                            if let Some(notif) = create_tool_notification(content, &session_id) {
                                if tx.send(notif).is_err() {
                                    debug!(
                                        "Notification receiver dropped for subagent {}",
                                        session_id
                                    );
                                }
                            }
                        }
                    }
                    conversation.push(msg);
                }
                Ok(AgentEvent::Usage(_)) => {}
                Ok(AgentEvent::MessageUsage { .. }) => {}
                Ok(AgentEvent::McpNotification(_)) => {}
                Ok(AgentEvent::HistoryReplaced(updated_conversation)) => {
                    conversation = updated_conversation;
                }
                Err(e) => {
                    tracing::error!("Error receiving message from subagent: {}", e);
                    break;
                }
            }
        }

        let final_output = get_final_output(&agent, has_response_schema).await;

        Ok((conversation, final_output))
    })
}

/// The delegated agent as the user knows it: the agent or recipe it runs,
/// else the start of its task.
fn subagent_label(recipe: &Recipe, session_id: &str) -> String {
    const MAX_CHARS: usize = 40;
    let title = recipe.title.trim();
    let title = title.strip_prefix("Agent: ").unwrap_or(title);
    if !title.is_empty() && !title.eq_ignore_ascii_case("Delegated Task") {
        return title.to_string();
    }
    let task = recipe
        .prompt
        .as_deref()
        .or(recipe.instructions.as_deref())
        .unwrap_or_default()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if task.is_empty() {
        session_id.to_string()
    } else if task.chars().count() > MAX_CHARS {
        format!("{}…", task.chars().take(MAX_CHARS).collect::<String>())
    } else {
        task
    }
}

/// What the person answering needs to know about the delegated agent that
/// asks, beyond the call itself.
struct Asking {
    kaji_mode: crate::config::KajiMode,
    reason_reaches_model: bool,
}

/// The approvals a delegated agent's message asks for, by call id, addressed
/// to the session that started it.
fn approval_requests(
    message: &Message,
    session_id: &str,
    task_config: &TaskConfig,
    agent_label: &str,
    asking: &Asking,
) -> Vec<(String, SubagentApprovalRequest)> {
    message
        .content
        .iter()
        .filter_map(|content| match content {
            MessageContent::ActionRequired(action) => match &action.data {
                ActionRequiredData::ToolConfirmation {
                    id,
                    tool_name,
                    arguments,
                    prompt,
                } => Some((
                    id.clone(),
                    SubagentApprovalRequest {
                        id: format!("{session_id}:{id}"),
                        parent_session_id: task_config.parent_session_id.clone(),
                        agent: agent_label.to_string(),
                        tool_name: tool_name.clone(),
                        arguments: arguments.clone(),
                        prompt: prompt.clone(),
                        working_dir: task_config.parent_working_dir.clone(),
                        kaji_mode: asking.kaji_mode,
                        reason_reaches_model: asking.reason_reaches_model,
                    },
                )),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

/// The parent's answer to `request`, or a denial saying no one could be asked.
async fn ask_parent(request: SubagentApprovalRequest) -> SubagentAnswer {
    subagent_approval::ask(request)
        .await
        .unwrap_or_else(subagent_approval::no_approver_answer)
}

async fn build_subagent_prompt(
    agent: &Agent,
    task_config: &TaskConfig,
    session_id: &str,
    system_instructions: String,
) -> Result<String> {
    let tools: Vec<_> = agent
        .list_tools(session_id, None)
        .await
        .into_iter()
        .filter(super::reply_parts::is_tool_visible_to_model)
        .collect();
    render_template(
        "subagent_system.md",
        &SubagentPromptContext {
            max_turns: task_config
                .max_turns
                .expect("TaskConfig always sets max_turns"),
            subagent_id: session_id.to_string(),
            task_instructions: system_instructions,
            tool_count: tools.len(),
            available_tools: tools
                .iter()
                .map(|t| t.name.to_string())
                .collect::<Vec<_>>()
                .join(", "),
        },
    )
    .map_err(|e| anyhow!("Failed to render subagent system prompt: {}", e))
}

async fn get_final_output(agent: &Agent, has_response_schema: bool) -> Option<String> {
    if has_response_schema {
        agent
            .final_output_tool
            .lock()
            .await
            .as_ref()
            .and_then(|tool| tool.final_output.clone())
    } else {
        None
    }
}

#[expect(deprecated)]
pub fn create_tool_notification(
    content: &MessageContent,
    subagent_id: &str,
) -> Option<ServerNotification> {
    if let MessageContent::ToolRequest(req) = content {
        let tool_call = req.tool_call.as_ref().ok()?;

        Some(ServerNotification::LoggingMessageNotification(
            Notification::new(
                LoggingMessageNotificationParam::new(
                    LoggingLevel::Info,
                    serde_json::json!({
                        "type": SUBAGENT_TOOL_REQUEST_TYPE,
                        "subagent_id": subagent_id,
                        "tool_call": {
                            "name": tool_call.name,
                            "arguments": tool_call.arguments
                        }
                    }),
                )
                .with_logger(format!("subagent:{}", subagent_id)),
            ),
        ))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::{
        create_tool_notification, ends_at_max_turns, stopped_output, SubagentStop,
        SUBAGENT_TOOL_REQUEST_TYPE,
    };
    use crate::agents::state_machine::MAX_TURNS_MESSAGE;
    use crate::conversation::message::{Message, MessageContent};
    use crate::conversation::Conversation;
    use rmcp::model::{CallToolRequestParams, ServerNotification};
    use serde_json::json;

    #[test]
    #[expect(deprecated)]
    fn create_tool_notification_for_tool_request() {
        let tool_call = CallToolRequestParams::new("developer__shell".to_string())
            .with_arguments(json!({"command": "ls"}).as_object().unwrap().clone());
        let content = MessageContent::tool_request("req1", Ok(tool_call));
        let notification =
            create_tool_notification(&content, "session_1").expect("expected notification");

        let ServerNotification::LoggingMessageNotification(log_notif) = notification else {
            panic!("expected logging notification");
        };
        let data = log_notif
            .params
            .data
            .as_object()
            .expect("expected object data");
        assert_eq!(
            data.get("type").and_then(|v| v.as_str()),
            Some(SUBAGENT_TOOL_REQUEST_TYPE)
        );
        assert_eq!(
            data.get("subagent_id").and_then(|v| v.as_str()),
            Some("session_1")
        );
        let tool_call = data
            .get("tool_call")
            .and_then(|v| v.as_object())
            .expect("expected tool_call object");
        assert_eq!(
            tool_call.get("name").and_then(|v| v.as_str()),
            Some("developer__shell")
        );
    }

    fn delegate_run(texts: &[&str]) -> Conversation {
        let mut messages = vec![Message::user().with_text("find the line")];
        messages.extend(
            texts
                .iter()
                .map(|text| Message::assistant().with_text(*text)),
        );
        messages.push(Message::assistant().with_tool_request(
            "call",
            Ok(CallToolRequestParams::new("developer__shell".to_string())),
        ));
        Conversation::new_unvalidated(messages)
    }

    #[test]
    fn a_delegate_stopped_at_max_turns_hands_back_its_last_text_and_why() {
        let mut messages = delegate_run(&["PARTIAL_1"]);
        messages.push(Message::assistant().with_text(MAX_TURNS_MESSAGE));
        assert!(ends_at_max_turns(&messages));

        let output = stopped_output(&messages, true, SubagentStop::MaxTurns(Some(2)));

        assert_eq!(
            output,
            "PARTIAL_1\n\n[Subagent stopped: it reached its max_turns limit (2) before finishing. \
             The text above is its last output.]"
        );
    }

    #[test]
    fn a_cancelled_delegate_hands_back_its_last_text_and_why() {
        let output = stopped_output(
            &delegate_run(&["PARTIAL_0", "PARTIAL_1"]),
            true,
            SubagentStop::Cancelled,
        );

        assert!(output.starts_with("PARTIAL_1\n\n"), "{output}");
        assert!(
            output.contains("it was cancelled before finishing"),
            "{output}"
        );
    }

    #[test]
    fn a_stopped_delegate_without_text_says_so() {
        let mut messages = delegate_run(&[]);
        messages.push(Message::assistant().with_text(MAX_TURNS_MESSAGE));

        assert_eq!(
            stopped_output(&messages, true, SubagentStop::MaxTurns(Some(1))),
            "[Subagent stopped: it reached its max_turns limit (1) before finishing. \
             It produced no text output.]"
        );
    }

    #[test]
    fn create_tool_notification_ignores_non_tool_request() {
        let content = MessageContent::text("hello");
        assert!(create_tool_notification(&content, "session_1").is_none());
    }
}
