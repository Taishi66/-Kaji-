//! What a strict server of each wire format refuses in a request kaji built.
//! Shared by the model-switch tests of both loops and by the switch matrix.
//! Each rule is either read in this repository (the formatter's own comments
//! and the provider documentation it cites) or assumed from the public API
//! documentation; the assumed ones are marked as such.

use std::collections::HashSet;

use serde_json::Value;

pub(crate) fn array(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn restricted_id_accepted(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

pub(crate) fn anthropic_tool_id_accepted(id: &str) -> bool {
    restricted_id_accepted(id)
}

/// Roles, block types, tool id syntax, non-blank text, each `tool_use`
/// answered by the next message and each `tool_result` answering the
/// previous one, and thinking signatures this server issued itself
/// (`own_signature`).
pub(crate) fn anthropic_violations(request: &Value, own_signature: &str) -> Vec<String> {
    const BLOCKS: [&str; 7] = [
        "text",
        "image",
        "document",
        "tool_use",
        "tool_result",
        "thinking",
        "redacted_thinking",
    ];
    let messages = array(&request["messages"]);
    let mut violations = Vec::new();
    let ids_of = |message: &Value, block: &str, field: &str| -> Vec<String> {
        array(&message["content"])
            .iter()
            .filter(|content| content["type"] == block)
            .map(|content| content[field].as_str().unwrap_or_default().to_string())
            .collect()
    };
    if messages.is_empty() {
        violations.push("no message".to_string());
    }
    for (index, message) in messages.iter().enumerate() {
        let role = message["role"].as_str().unwrap_or_default();
        if role != "user" && role != "assistant" {
            violations.push(format!("message {index}: role {role:?}"));
        }
        if array(&message["content"]).is_empty() && message["content"].as_str().is_none() {
            violations.push(format!("message {index}: empty content"));
        }
        for content in array(&message["content"]) {
            let kind = content["type"].as_str().unwrap_or_default();
            if !BLOCKS.contains(&kind) {
                violations.push(format!("message {index}: block {kind:?}"));
            }
            if kind == "text"
                && content["text"]
                    .as_str()
                    .unwrap_or_default()
                    .trim()
                    .is_empty()
            {
                violations.push(format!("message {index}: blank text block"));
            }
            if kind == "thinking" && content["signature"].as_str() != Some(own_signature) {
                violations.push(format!(
                    "message {index}: thinking signature {} not issued by this server",
                    content["signature"]
                ));
            }
        }
        let uses = ids_of(message, "tool_use", "id");
        let results = ids_of(message, "tool_result", "tool_use_id");
        for id in uses.iter().chain(&results) {
            if !anthropic_tool_id_accepted(id) {
                violations.push(format!("message {index}: tool id {id:?}"));
            }
        }
        if !uses.is_empty() {
            let answered = messages
                .get(index + 1)
                .map(|next| ids_of(next, "tool_result", "tool_use_id"))
                .unwrap_or_default();
            for id in uses.iter().filter(|id| !answered.contains(id)) {
                violations.push(format!("message {index}: tool_use {id:?} unanswered"));
            }
        }
        if !results.is_empty() {
            let asked = index
                .checked_sub(1)
                .and_then(|previous| messages.get(previous))
                .map(|previous| ids_of(previous, "tool_use", "id"))
                .unwrap_or_default();
            for id in results.iter().filter(|id| !asked.contains(id)) {
                violations.push(format!(
                    "message {index}: tool_result {id:?} answers nothing"
                ));
            }
        }
    }
    violations
}

/// Assumed from the public documentation: a chat completions tool call id
/// holds at most 40 characters and is never empty.
const OPENAI_TOOL_ID_MAX_LEN: usize = 40;

/// Roles, content part types (`extra_parts` widens them for an
/// OpenAI-compatible dialect), ids, and each assistant `tool_calls` answered
/// by the `tool` messages right after it, none of them left over.
pub(crate) fn openai_violations(request: &Value) -> Vec<String> {
    openai_dialect_violations(request, &[])
}

pub(crate) fn openai_dialect_violations(request: &Value, extra_parts: &[&str]) -> Vec<String> {
    let messages = array(&request["messages"]);
    let mut violations = Vec::new();
    let mut open_calls: HashSet<String> = HashSet::new();
    let check_id = |index: usize, id: &str, violations: &mut Vec<String>| {
        if id.is_empty() || id.chars().count() > OPENAI_TOOL_ID_MAX_LEN {
            violations.push(format!("message {index}: tool call id {id:?}"));
        }
    };
    for (index, message) in messages.iter().enumerate() {
        let role = message["role"].as_str().unwrap_or_default();
        if !["system", "developer", "user", "assistant", "tool"].contains(&role) {
            violations.push(format!("message {index}: role {role:?}"));
        }
        for part in array(&message["content"]) {
            let kind = part["type"].as_str().unwrap_or_default();
            if kind != "text" && kind != "image_url" && !extra_parts.contains(&kind) {
                violations.push(format!("message {index}: content part {kind:?}"));
            }
        }
        if role == "tool" {
            let id = message["tool_call_id"].as_str().unwrap_or_default();
            check_id(index, id, &mut violations);
            if !open_calls.remove(id) {
                violations.push(format!("message {index}: tool {id:?} answers nothing"));
            }
            continue;
        }
        for id in open_calls.drain() {
            violations.push(format!("message {index}: tool call {id:?} unanswered"));
        }
        if role == "assistant" {
            if message.get("content").is_none() && message.get("tool_calls").is_none() {
                violations.push(format!("message {index}: empty assistant message"));
            }
            for call in array(&message["tool_calls"]) {
                let id = call["id"].as_str().unwrap_or_default();
                check_id(index, id, &mut violations);
                if !open_calls.insert(id.to_string()) {
                    violations.push(format!("message {index}: tool call {id:?} repeated"));
                }
            }
        }
        if role == "user" && message["content"].is_null() {
            violations.push(format!("message {index}: user message without content"));
        }
    }
    for id in open_calls {
        violations.push(format!("last message: tool call {id:?} unanswered"));
    }
    violations
}

/// A model without native tools: the request must carry neither tool calls
/// nor tool messages, on top of the chat completions rules.
pub(crate) fn toolless_violations(request: &Value) -> Vec<String> {
    let mut violations = openai_violations(request);
    for (index, message) in array(&request["messages"]).iter().enumerate() {
        if message["role"] == "tool" || message.get("tool_calls").is_some() {
            violations.push(format!(
                "message {index}: tool exchange sent to a toolless model"
            ));
        }
    }
    violations
}

/// Responses API input items (assumed from the public documentation): every
/// `function_call` answered by exactly one `function_call_output` with its
/// `call_id`, every output answering an earlier call, no call id repeated, and
/// content part types matching the message role.
pub(crate) fn responses_violations(request: &Value) -> Vec<String> {
    let items = array(&request["input"]);
    let mut violations = Vec::new();
    let mut calls: HashSet<String> = HashSet::new();
    let mut answered: HashSet<String> = HashSet::new();
    for (index, item) in items.iter().enumerate() {
        match item["type"].as_str().unwrap_or_default() {
            "message" => {
                let role = item["role"].as_str().unwrap_or_default();
                let parts: &[&str] = match role {
                    "system" | "developer" | "user" => &["input_text", "input_image"],
                    "assistant" => &["output_text", "refusal"],
                    _ => {
                        violations.push(format!("item {index}: role {role:?}"));
                        &[]
                    }
                };
                let content = array(&item["content"]);
                if content.is_empty() {
                    violations.push(format!("item {index}: empty message"));
                }
                for part in content {
                    let kind = part["type"].as_str().unwrap_or_default();
                    if !parts.contains(&kind) {
                        violations.push(format!("item {index}: {role} part {kind:?}"));
                    }
                }
            }
            "function_call" => {
                let id = item["call_id"].as_str().unwrap_or_default().to_string();
                if id.is_empty() {
                    violations.push(format!("item {index}: empty call_id"));
                }
                if !calls.insert(id.clone()) {
                    violations.push(format!("item {index}: function_call {id:?} repeated"));
                }
            }
            "function_call_output" => {
                let id = item["call_id"].as_str().unwrap_or_default().to_string();
                if !calls.contains(&id) {
                    violations.push(format!(
                        "item {index}: function_call_output {id:?} answers nothing"
                    ));
                }
                if !answered.insert(id.clone()) {
                    violations.push(format!(
                        "item {index}: function_call_output {id:?} repeated"
                    ));
                }
            }
            other => violations.push(format!("item {index}: type {other:?}")),
        }
    }
    for id in calls.difference(&answered) {
        violations.push(format!("function_call {id:?} unanswered"));
    }
    violations
}

/// Gemini `contents` (assumed from the public documentation and the error
/// messages it returns): roles `user` and `model`, no empty turn, a function
/// call turn only after a user or function response turn, and the turn right
/// after it answering each of its calls by name, nothing more.
pub(crate) fn google_violations(request: &Value) -> Vec<String> {
    const PARTS: [&str; 5] = [
        "text",
        "functionCall",
        "functionResponse",
        "inline_data",
        "inlineData",
    ];
    let contents = array(&request["contents"]);
    let mut violations = Vec::new();
    let names_of = |content: &Value, part: &str| -> Vec<String> {
        let mut names: Vec<String> = array(&content["parts"])
            .iter()
            .filter_map(|p| p.get(part))
            .map(|call| call["name"].as_str().unwrap_or_default().to_string())
            .collect();
        names.sort();
        names
    };
    if contents.is_empty() {
        violations.push("no content".to_string());
    }
    for (index, content) in contents.iter().enumerate() {
        let role = content["role"].as_str().unwrap_or_default();
        if role != "user" && role != "model" {
            violations.push(format!("content {index}: role {role:?}"));
        }
        let parts = array(&content["parts"]);
        if parts.is_empty() {
            violations.push(format!("content {index}: no part"));
        }
        for part in parts {
            let known = part
                .as_object()
                .map(|object| {
                    object
                        .keys()
                        .filter(|key| key.as_str() != "thoughtSignature")
                        .all(|key| PARTS.contains(&key.as_str()))
                })
                .unwrap_or(false);
            if !known {
                violations.push(format!("content {index}: part {part}"));
            }
        }
        let calls = names_of(content, "functionCall");
        let responses = names_of(content, "functionResponse");
        if !calls.is_empty() {
            if role != "model" {
                violations.push(format!("content {index}: function call in a {role} turn"));
            }
            let previous_ok = index
                .checked_sub(1)
                .and_then(|i| contents.get(i))
                .is_none_or(|previous| previous["role"] == "user");
            if !previous_ok {
                violations.push(format!(
                    "content {index}: function call turn not after a user or function response turn"
                ));
            }
            let answers = contents
                .get(index + 1)
                .map(|next| names_of(next, "functionResponse"))
                .unwrap_or_default();
            if answers != calls {
                violations.push(format!(
                    "content {index}: calls {calls:?} answered by {answers:?}"
                ));
            }
        }
        if !responses.is_empty() {
            let asked = index
                .checked_sub(1)
                .and_then(|i| contents.get(i))
                .map(|previous| names_of(previous, "functionCall"))
                .unwrap_or_default();
            if asked != responses {
                violations.push(format!(
                    "content {index}: responses {responses:?} answer calls {asked:?}"
                ));
            }
        }
    }
    violations
}

/// Snowflake Cortex messages after the system one (assumed): known roles and
/// non-empty string content.
pub(crate) fn snowflake_violations(request: &Value) -> Vec<String> {
    let mut violations = Vec::new();
    for (index, message) in array(&request["messages"]).iter().enumerate() {
        let role = message["role"].as_str().unwrap_or_default();
        if !["system", "user", "assistant"].contains(&role) {
            violations.push(format!("message {index}: role {role:?}"));
        }
        if message["content"].as_str().is_none_or(str::is_empty) {
            violations.push(format!("message {index}: empty content"));
        }
    }
    violations
}

/// Databricks serves models of several vendors behind a chat completions
/// dialect that also carries `reasoning` parts; a signed reasoning summary is
/// checked by the vendor that issued it (assumed).
pub(crate) fn databricks_violations(request: &Value, own_signature: &str) -> Vec<String> {
    let mut violations = openai_dialect_violations(request, &["reasoning"]);
    for (index, message) in array(&request["messages"]).iter().enumerate() {
        for part in array(&message["content"]) {
            for summary in array(&part["summary"]) {
                let signature = summary["signature"].as_str().unwrap_or_default();
                if !signature.is_empty() && signature != own_signature {
                    violations.push(format!(
                        "message {index}: reasoning signature {signature:?} not issued by this server"
                    ));
                }
            }
        }
    }
    violations
}

/// The Bedrock Converse rules, on the request as a list of `(role, blocks)`
/// already read out of the SDK types: alternating roles starting with the
/// user, `toolUseId` matching `^[a-zA-Z0-9_-]+$` within 64 characters, no
/// blank text block, every tool use answered by the next message and every
/// tool result answering the previous one, and reasoning signed by this
/// server only (all assumed from the public API reference).
#[cfg(feature = "aws-providers")]
pub(crate) fn converse_violations(
    messages: &[(String, Vec<ConverseBlock>)],
    own_signature: &str,
) -> Vec<String> {
    let mut violations = Vec::new();
    let ids = |blocks: &[ConverseBlock], want_use: bool| -> Vec<String> {
        blocks
            .iter()
            .filter_map(|block| match block {
                ConverseBlock::ToolUse(id) if want_use => Some(id.clone()),
                ConverseBlock::ToolResult(id) if !want_use => Some(id.clone()),
                _ => None,
            })
            .collect()
    };
    if messages.first().is_none_or(|(role, _)| role != "user") {
        violations.push("first message is not from the user".to_string());
    }
    for (index, (role, blocks)) in messages.iter().enumerate() {
        if index > 0 && messages[index - 1].0 == *role {
            violations.push(format!("message {index}: second {role} message in a row"));
        }
        if blocks.is_empty() {
            violations.push(format!("message {index}: no content"));
        }
        for block in blocks {
            match block {
                ConverseBlock::Text(text) if text.trim().is_empty() => {
                    violations.push(format!("message {index}: blank text"));
                }
                ConverseBlock::Reasoning(Some(signature)) if signature != own_signature => {
                    violations.push(format!(
                        "message {index}: reasoning signature {signature:?} not issued by this server"
                    ));
                }
                ConverseBlock::ToolUse(id) | ConverseBlock::ToolResult(id)
                    if !restricted_id_accepted(id) || id.chars().count() > 64 =>
                {
                    violations.push(format!("message {index}: toolUseId {id:?}"));
                }
                _ => {}
            }
        }
        let uses = ids(blocks, true);
        if !uses.is_empty() {
            let answered = messages
                .get(index + 1)
                .map(|(_, next)| ids(next, false))
                .unwrap_or_default();
            for id in uses.iter().filter(|id| !answered.contains(id)) {
                violations.push(format!("message {index}: toolUse {id:?} unanswered"));
            }
        }
        let results = ids(blocks, false);
        if !results.is_empty() {
            let asked = index
                .checked_sub(1)
                .map(|previous| ids(&messages[previous].1, true))
                .unwrap_or_default();
            for id in results.iter().filter(|id| !asked.contains(id)) {
                violations.push(format!(
                    "message {index}: toolResult {id:?} answers nothing"
                ));
            }
        }
    }
    violations
}

#[cfg(feature = "aws-providers")]
#[derive(Debug, Clone)]
pub(crate) enum ConverseBlock {
    Text(String),
    ToolUse(String),
    ToolResult(String),
    Reasoning(Option<String>),
    Other,
}
