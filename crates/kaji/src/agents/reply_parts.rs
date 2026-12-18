use anyhow::Result;
use kaji_providers::errors::ProviderError;
use regex::Regex;
use std::sync::Arc;

use async_stream::try_stream;
use futures::stream::StreamExt;
use serde_json::{json, Value};
use tracing::debug;

use super::super::agents::Agent;
use super::gen_ai_telemetry;
#[cfg(feature = "code-mode")]
use crate::agents::platform_extensions::code_execution;
use crate::agents::reasoning_scope::ReasoningScope;
use crate::config::{Config, KajiMode};
use crate::conversation::message::{
    Message, MessageContent, MessageUsage, SystemNotificationType, ToolRequest,
};
use crate::conversation::{fix_conversation, merge_consecutive_messages_for_request, Conversation};
#[cfg(test)]
use crate::providers::base::stream_from_single_message;
use crate::providers::base::{MessageStream, Provider};
use crate::providers::toolshim::{
    augment_message_with_selected_tool_interpreter, convert_tool_messages_to_text,
    modify_system_prompt_for_tool_json, sanitize_residual_markers,
};
#[cfg(test)]
use crate::replay::idgen::default_idgen;
use crate::replay::idgen::IdGen;
use crate::replay::manifest::{ToolManifest, TurnModelConfig};
use crate::replay::record::RecordSink;
use crate::replay::source::ReplaySource;
use kaji_providers::conversation::token_usage::{CostSource, ProviderStats, ProviderUsage, Usage};
use kaji_providers::model::ModelConfig;
use rmcp::model::Tool;
use tracing::warn;

async fn enhance_model_error(
    error: ProviderError,
    provider: &Arc<dyn Provider>,
    toolshim: bool,
) -> ProviderError {
    let ProviderError::RequestFailed(ref msg) = error else {
        return error;
    };

    let re = Regex::new(r"(?i)\b4\d{2}\b.*model|model.*\b4\d{2}\b").unwrap();
    if !re.is_match(msg) {
        return error;
    }

    let Ok(models) = provider.fetch_recommended_models(toolshim).await else {
        return error;
    };
    if models.is_empty() {
        return error;
    }

    ProviderError::RequestFailed(format!(
        "{}. Available models for this provider: {}",
        msg,
        models.join(", ")
    ))
}

fn coerce_value(s: &str, schema: &Value) -> Value {
    let type_str = schema.get("type");

    match type_str {
        Some(Value::String(t)) => match t.as_str() {
            "number" | "integer" => try_coerce_number(s),
            "boolean" => try_coerce_boolean(s),
            _ => Value::String(s.to_string()),
        },
        Some(Value::Array(types)) => {
            // Try each type in order
            for t in types {
                if let Value::String(type_name) = t {
                    match type_name.as_str() {
                        "number" | "integer" if s.parse::<f64>().is_ok() => {
                            return try_coerce_number(s)
                        }
                        "boolean" if matches!(s.to_lowercase().as_str(), "true" | "false") => {
                            return try_coerce_boolean(s)
                        }
                        _ => continue,
                    }
                }
            }
            Value::String(s.to_string())
        }
        _ => Value::String(s.to_string()),
    }
}

fn try_coerce_number(s: &str) -> Value {
    if let Ok(n) = s.parse::<f64>() {
        if n.fract() == 0.0 && n >= i64::MIN as f64 && n <= i64::MAX as f64 {
            json!(n as i64)
        } else {
            json!(n)
        }
    } else {
        Value::String(s.to_string())
    }
}

fn try_coerce_boolean(s: &str) -> Value {
    match s.to_lowercase().as_str() {
        "true" => json!(true),
        "false" => json!(false),
        _ => Value::String(s.to_string()),
    }
}

pub(crate) fn coerce_tool_arguments(
    arguments: Option<serde_json::Map<String, Value>>,
    tool_schema: &Value,
) -> Option<serde_json::Map<String, Value>> {
    let args = arguments?;

    let properties = tool_schema.get("properties").and_then(|p| p.as_object())?;

    let mut coerced = serde_json::Map::new();

    for (key, value) in args.iter() {
        let coerced_value =
            if let (Value::String(s), Some(prop_schema)) = (value, properties.get(key)) {
                coerce_value(s, prop_schema)
            } else {
                value.clone()
            };
        coerced.insert(key.clone(), coerced_value);
    }

    Some(coerced)
}

async fn toolshim_postprocess(
    response: Message,
    toolshim_tools: &[Tool],
) -> Result<Message, ProviderError> {
    match augment_message_with_selected_tool_interpreter(response.clone(), toolshim_tools).await {
        Ok(message) => Ok(message),
        Err(e) => {
            warn!(
                "Toolshim augmentation failed, skipping tool augmentation: {}",
                e
            );
            Ok(sanitize_residual_markers(response))
        }
    }
}

/// Fill `usage.stats` timing fields measured by the stream wrapper, keeping any
/// values the provider already reported (e.g. MLX's own `elapsed_ms`).
fn fill_stream_timing(
    usage: &mut ProviderUsage,
    request_started: std::time::Instant,
    first_content_at: Option<std::time::Instant>,
) {
    let stats = usage.stats.get_or_insert_with(ProviderStats::default);
    if stats.time_to_first_token_ms.is_none() {
        if let Some(first) = first_content_at {
            stats.time_to_first_token_ms = Some((first - request_started).as_millis() as u64);
        }
    }
    if stats.elapsed_ms.is_none() {
        stats.elapsed_ms = Some(request_started.elapsed().as_millis() as u64);
    }
}

fn message_has_timing_content(message: &Message) -> bool {
    message
        .content
        .iter()
        .any(|content| !matches!(content, MessageContent::SystemNotification(_)))
}

/// Nomme un message anonyme avec l'`IdGen` du tour — jamais un UUID libre :
/// deux rejeux d'un même journal doivent donner les mêmes ids
/// (`crate::replay::idgen`).
pub(super) fn named_by(message: Message, idgen: &Arc<dyn IdGen>) -> Message {
    match message.id {
        Some(_) => message,
        None => message.with_id(idgen.next_message_id()),
    }
}

fn is_mergeable_assistant_chunk(message: &Message) -> bool {
    message.role == rmcp::model::Role::Assistant
        && !message.content.is_empty()
        && message.content.iter().all(|content| {
            matches!(
                content,
                MessageContent::Text(_)
                    | MessageContent::Thinking(_)
                    | MessageContent::RedactedThinking(_)
            )
        })
}

impl Agent {
    /// Assembles what the next request would carry, then applies the
    /// SmartApprove tool annotations — which demote write-annotated tools to
    /// `ask_before` and rewrite `permission.yaml`. That write belongs to the
    /// send path of a live turn only: read-only callers must use
    /// [`Agent::assemble_tools_and_prompt`] instead, and a replayed turn takes
    /// the same pure path — it must not touch the user's `permission.yaml`.
    pub async fn prepare_tools_and_prompt(
        &self,
        session_id: &str,
        working_dir: &std::path::Path,
    ) -> Result<(Vec<Tool>, Vec<Tool>, String, ModelConfig)> {
        let (tools, toolshim_tools, system_prompt, model_config) = self
            .assemble_tools_and_prompt_recording(session_id, working_dir, self.turn_recorder())
            .await?;

        if !self.is_replay() && *self.current_kaji_mode.lock().await == KajiMode::SmartApprove {
            // Annotations replace the read-only set, so both lists go in one
            // call: toolshim routes the same tools through `toolshim_tools`, and
            // the empty list would otherwise wipe the set the other one built.
            let annotated: Vec<Tool> = tools.iter().chain(&toolshim_tools).cloned().collect();
            self.tool_inspection_manager
                .apply_tool_annotations(&annotated);
        }

        Ok((tools, toolshim_tools, system_prompt, model_config))
    }

    /// The pure half of [`Agent::prepare_tools_and_prompt`]: resolves the
    /// tools, the system prompt and the model config without touching any
    /// persisted state.
    pub(crate) async fn assemble_tools_and_prompt(
        &self,
        session_id: &str,
        working_dir: &std::path::Path,
    ) -> Result<(Vec<Tool>, Vec<Tool>, String, ModelConfig)> {
        self.assemble_tools_and_prompt_recording(session_id, working_dir, None)
            .await
    }

    /// L'assemblage, avec le `TurnRecorder` sous lequel journaliser le
    /// manifeste. Seul le chemin d'envoi d'un tour vivant en fournit un : un
    /// lecteur hors tour (`/context` entre deux tours) écrirait sinon une ligne
    /// `tool_manifest` sous un index d'appel qu'aucun appel n'a utilisé.
    async fn assemble_tools_and_prompt_recording(
        &self,
        session_id: &str,
        working_dir: &std::path::Path,
        recorder: Option<Arc<crate::replay::record::TurnRecorder>>,
    ) -> Result<(Vec<Tool>, Vec<Tool>, String, ModelConfig)> {
        let tools = self.list_tools(session_id, None).await;

        #[cfg(feature = "code-mode")]
        let code_execution_active = self
            .extension_manager
            .is_extension_enabled(code_execution::EXTENSION_NAME)
            .await;
        #[cfg(not(feature = "code-mode"))]
        let code_execution_active = false;

        let tools = prepare_inference_tools(tools, code_execution_active);

        // Prepare system prompt
        let extensions_info = self
            .extension_manager
            .get_extensions_info(working_dir)
            .await;
        let (extension_count, tool_count) = self.total_extension_and_tool_counts(session_id).await;

        // Les hints des sous-répertoires visités pendant le tour sont des
        // fichiers du disque au même titre que le bloc du working dir : le tour
        // les journalise dans son manifeste et les relit de là au rejeu, au lieu
        // de laisser le tracker du `PromptManager` réinjecter ceux d'aujourd'hui.
        let subdirectory_hints = self.prompt_manager.lock().await.subdirectory_hints();

        let session_model_config = self.model_config_for_session(session_id).await?;
        let live_kaji_mode = self.mode_for_tool_calls(session_id).await;

        let manifest = crate::replay::manifest::turn_tool_manifest(
            recorder.as_ref(),
            self.replay_source().as_ref(),
            ToolManifest {
                tools,
                prompt_parts: subdirectory_hints,
                extensions: extensions_info,
                extension_count,
                tool_count,
                code_execution_active,
                frontend_instructions: self.frontend_instructions.lock().await.clone(),
                hints: crate::agents::prompt_manager::hints_block(working_dir),
                model_config: Some(TurnModelConfig::of(&session_model_config)),
                kaji_mode: Some(live_kaji_mode),
            },
        )
        .await;
        let model_config = manifest.model_config_over(&session_model_config);
        let ToolManifest {
            tools,
            prompt_parts,
            extensions: extensions_info,
            extension_count,
            tool_count,
            code_execution_active,
            frontend_instructions,
            hints,
            model_config: _,
            kaji_mode,
        } = manifest;

        let kaji_mode = kaji_mode.unwrap_or(live_kaji_mode);
        if self.is_replay() {
            *self.current_kaji_mode.lock().await = kaji_mode;
        }

        let prompt_manager = self.prompt_manager.lock().await;
        let system_prompt = prompt_manager
            .builder()
            .with_extensions(extensions_info.into_iter())
            .with_frontend_instructions(frontend_instructions)
            .with_extension_and_tool_counts(extension_count, tool_count)
            .with_code_execution_mode(code_execution_active)
            .with_hints_block(hints)
            .with_kaji_mode(kaji_mode)
            .without_subdirectory_hints()
            .with_prompt_extras(prompt_parts)
            .build();

        let (tools, toolshim_tools, system_prompt) =
            prepare_tools_for_provider(tools, system_prompt, &model_config);

        Ok((tools, toolshim_tools, system_prompt, model_config))
    }
}

pub(crate) fn prepare_inference_tools(
    mut tools: Vec<Tool>,
    code_execution_active: bool,
) -> Vec<Tool> {
    #[cfg(feature = "code-mode")]
    if code_execution_active {
        let disclosure_style =
            crate::agents::platform_extensions::code_execution::get_tool_disclosure();

        tools = tools
            .into_iter()
            .filter_map(|mut tool| match disclosure_style {
                pctx_code_mode::config::ToolDisclosure::Catalog
                | pctx_code_mode::config::ToolDisclosure::Filesystem => {
                    // in catalog & filesystem styles, progressive search is handled
                    // by pctx, so we want to omit all non-first-class extensions
                    // from the standard tool list
                    if crate::agents::extension_manager::get_tool_owner(&tool).is_some_and(
                        |owner| crate::agents::extension_manager::is_first_class_extension(&owner),
                    ) || crate::agents::extension_manager::get_tool_resource_uri(&tool).is_some()
                    {
                        Some(tool)
                    } else {
                        None
                    }
                }
                pctx_code_mode::config::ToolDisclosure::Sidecar => {
                    // in sidecar style there is no progressive search, just a way to chain tools
                    // together with typescript
                    // add output schema to description since many model providers drop the
                    // output schema when presenting tools to the model
                    let output_schema = tool
                        .output_schema
                        .as_ref()
                        .map(|schema| serde_json::json!(schema).to_string())
                        .unwrap_or("unknown".to_string());
                    let description =
                        format!("The successful return schema of this tool is:\n{output_schema}");
                    tool.description = Some(
                        tool.description
                            .map(|current| format!("{current}\n{description}"))
                            .unwrap_or(description)
                            .into(),
                    );
                    Some(tool)
                }
            })
            .collect();
    }

    #[cfg(not(feature = "code-mode"))]
    let _ = code_execution_active;

    // Filter out tools not visible to the model per MCP Apps visibility spec.
    // Tools with `_meta.ui.visibility` that doesn't include "model" are app-only.
    tools.retain(is_tool_visible_to_model);

    // Stable tool ordering is important for multi session prompt caching.
    tools.sort_by(|a, b| a.name.cmp(&b.name));
    tools
}

pub(crate) fn prepare_tools_for_provider(
    tools: Vec<Tool>,
    system_prompt: String,
    model_config: &ModelConfig,
) -> (Vec<Tool>, Vec<Tool>, String) {
    let tools = maybe_shorten_tool_descriptions(tools);
    if model_config.toolshim {
        let system_prompt = modify_system_prompt_for_tool_json(&system_prompt, &tools);
        (Vec::new(), tools, system_prompt)
    } else {
        (tools, Vec::new(), system_prompt)
    }
}

/// Cap every tool description at SHORT_TOOL_DESCRIPTION_MAX_CHARS when
/// `KAJI_TOOL_SHORT_DESCRIPTIONS` is enabled, so small-context models get a
/// leaner tool surface. Truncation cuts at the last word boundary and appends
/// an ellipsis so the model still sees a coherent sentence.
fn maybe_shorten_tool_descriptions(mut tools: Vec<Tool>) -> Vec<Tool> {
    let enabled = Config::global()
        .get_kaji_tool_short_descriptions()
        .unwrap_or(false);
    if !enabled {
        return tools;
    }
    const SHORT_TOOL_DESCRIPTION_MAX_CHARS: usize = 120;
    for tool in &mut tools {
        if let Some(description) = tool.description.as_ref() {
            let trimmed = description.trim();
            if trimmed.chars().count() > SHORT_TOOL_DESCRIPTION_MAX_CHARS {
                let mut shortened: String = trimmed
                    .chars()
                    .take(SHORT_TOOL_DESCRIPTION_MAX_CHARS)
                    .collect();
                if let Some(space) = shortened.rfind([' ', '\n']) {
                    shortened.truncate(space);
                }
                shortened.push('…');
                tool.description = Some(shortened.into());
            }
        }
    }
    tools
}

/// The messages of one call as its provider receives them: the signed
/// reasoning that provider cannot verify left out, then
/// [`provider_view_messages`], then the toolshim's text form of tool exchanges.
pub(crate) fn outbound_messages(
    messages: &[Message],
    reasoning: &ReasoningScope,
    toolshim: bool,
) -> (Conversation, crate::context_mgmt::condense::CondenseStats) {
    let (view, stats) = provider_view_messages(&reasoning.retain(messages));
    if toolshim {
        (convert_tool_messages_to_text(view.messages()), stats)
    } else {
        (view, stats)
    }
}

/// The conversation exactly as it leaves for the provider: agent-visible
/// projection, conversation repair, condensed tool-results, then
/// consecutive-message merging. Shared by the send path below and
/// `Agent::context_report`, so the reported `messages` weight is the one
/// actually sent. The returned stats belong to the caller: only the send path
/// records them into the process-wide totals `/cost` reads.
pub(crate) fn provider_view_messages(
    messages: &[Message],
) -> (Conversation, crate::context_mgmt::condense::CondenseStats) {
    let projected =
        Conversation::new_unvalidated(messages.iter().cloned()).agent_visible_messages();
    let (filtered_messages, _) = fix_conversation(Conversation::new_unvalidated(projected));

    // Condense old tool-results on the outbound copy only; the stored session
    // conversation is never touched. Must run before
    // `merge_consecutive_messages_for_request` and the toolshim conversion,
    // both of which would otherwise erase the `ToolResponse` variants this
    // transform needs to see.
    let (filtered_messages, stats) = if crate::context_mgmt::condense::enabled() {
        let budget = crate::context_mgmt::condense::CondenseBudget {
            max_lines: crate::context_mgmt::condense::max_lines(),
        };
        let (condensed, stats) = crate::context_mgmt::condense::condense_history(
            filtered_messages.messages(),
            crate::context_mgmt::condense::keep_raw_turns(),
            &budget,
        );
        (Conversation::new_unvalidated(condensed), stats)
    } else {
        (
            filtered_messages,
            crate::context_mgmt::condense::CondenseStats::default(),
        )
    };

    let merged = Conversation::new_unvalidated(merge_consecutive_messages_for_request(
        filtered_messages.messages().clone(),
    ));
    (merged, stats)
}

async fn record_llm_chunks(
    record: &Option<RecordSink>,
    call_ctx: Option<(i64, u32)>,
    chunks: &[Value],
) {
    let (Some(record), Some((turn_seq, call_idx))) = (record.as_ref(), call_ctx) else {
        return;
    };
    let chunks_json = serde_json::to_string(chunks).unwrap_or_default();
    record
        .record_llm_response(turn_seq, call_idx, &chunks_json, "stop")
        .await;
}

/// Un appel LLM qui échoue est journalisé comme réponse `error`, variante
/// comprise : le rejeu la reconstruit pour prendre le même bras de `match` que
/// l'enregistrement, au lieu de retomber sur le bras générique.
/// La post-passe `toolshim` interroge un interpréteur vivant, et les chunks
/// journalisés sont ceux d'avant elle : son résultat est journalisé à part pour
/// que le rejeu le serve au lieu de relancer l'interpréteur.
async fn record_toolshim_message(
    record: &Option<RecordSink>,
    call_ctx: Option<(i64, u32)>,
    message: &Message,
) {
    let (Some(record), Some((turn_seq, call_idx))) = (record.as_ref(), call_ctx) else {
        return;
    };
    record
        .record_toolshim_message(turn_seq, call_idx, message)
        .await;
}

async fn record_llm_failure(
    record: &Option<RecordSink>,
    call_ctx: Option<(i64, u32)>,
    error: &ProviderError,
) {
    let (Some(record), Some((turn_seq, call_idx))) = (record.as_ref(), call_ctx) else {
        return;
    };
    record.record_llm_error(turn_seq, call_idx, error).await;
}

/// How long a cancelled inference may still take to deliver its usage.
pub(crate) const USAGE_AFTER_CANCEL_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

/// The usage carried by the next chunk of an inference cancelled mid-stream,
/// if that chunk arrives within [`USAGE_AFTER_CANCEL_WAIT`]. A cancel aimed at
/// a requested tool lands while the stream is still open, and the inference
/// that requested the tool was paid for. Both agent loops count it this way.
pub(crate) async fn usage_after_cancel<S, E>(stream: &mut S) -> Option<ProviderUsage>
where
    S: futures::Stream<Item = std::result::Result<(Option<Message>, Option<ProviderUsage>), E>>
        + Unpin,
{
    match tokio::time::timeout(USAGE_AFTER_CANCEL_WAIT, stream.next()).await {
        Ok(Some(Ok((_, usage)))) => usage,
        _ => None,
    }
}

/// The usage of an inference whose provider reported none, estimated from what
/// was sent and received, so the session never records a paid call as free.
/// Both agent loops count a cancelled inference this way.
pub(crate) async fn estimated_usage(
    model_name: &str,
    system_prompt: &str,
    request: &[Message],
    response: &Message,
    tools: &[Tool],
) -> Result<ProviderUsage> {
    let mut usage = ProviderUsage::new(model_name.to_string(), Usage::default());
    crate::providers::usage_estimator::ensure_usage_tokens(
        &mut usage,
        system_prompt,
        request,
        response,
        tools,
    )
    .await?;
    Ok(usage)
}

/// A provider error as both agent loops show it. A connection that failed
/// names the setting that holds the provider's address, so the user knows
/// what to fix rather than to resend.
pub(crate) async fn provider_error_message(provider_name: &str, err: &ProviderError) -> Message {
    if kaji_providers::retry::unreachable_address(err).is_some() {
        if let Some(named) = address_setting(provider_name)
            .await
            .and_then(|setting| kaji_providers::retry::unreachable_with_setting(err, &setting))
        {
            return Message::from_provider_error(&named);
        }
    }
    Message::from_provider_error(err)
}

/// The setting that holds a provider's address, such as `OLLAMA_HOST`.
async fn address_setting(provider_name: &str) -> Option<String> {
    let (metadata, _) = crate::providers::providers()
        .await
        .into_iter()
        .find(|(metadata, _)| metadata.name == provider_name)?;
    let addresses: Vec<_> = metadata
        .config_keys
        .into_iter()
        .filter(|key| {
            !key.secret
                && ["_HOST", "_BASE_URL", "_ENDPOINT"]
                    .iter()
                    .any(|suffix| key.name.ends_with(suffix))
        })
        .collect();
    addresses
        .iter()
        .find(|key| key.primary)
        .or(addresses.first())
        .map(|key| key.name.clone())
}

/// What both agent loops show when the provider reports exhausted credits:
/// the CLI and ACP render this notification, `top_up_url` included.
pub(crate) fn credits_exhausted_notification(top_up_url: Option<&str>) -> Message {
    let user_msg = if top_up_url.is_some() {
        "Please add credits to your account, then resend your message to continue."
    } else {
        "Please check your account with your provider to add more credits, then resend your message to continue."
    };
    Message::assistant().with_system_notification_with_data(
        SystemNotificationType::CreditsExhausted,
        user_msg,
        json!({ "top_up_url": top_up_url }),
    )
}

/// [`stream_routed_response`] outside the model cascade.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn stream_response_from_provider(
    provider: Arc<dyn Provider>,
    model_config: ModelConfig,
    session_id: &str,
    system_prompt: &str,
    messages: &[Message],
    tools: &[Tool],
    toolshim_tools: &[Tool],
    idgen: Arc<dyn IdGen>,
    record: Option<&RecordSink>,
    replay: Option<&ReplaySource>,
    call_ctx: Option<(i64, u32)>,
    agent_loop: crate::telemetry_metrics::AgentLoop,
) -> Result<MessageStream, ProviderError> {
    stream_routed_response(
        provider,
        model_config,
        session_id,
        system_prompt,
        messages,
        tools,
        toolshim_tools,
        idgen,
        record,
        replay,
        call_ctx,
        agent_loop,
        None,
        true,
    )
    .await
}

#[tracing::instrument(
    name = "stream_response_from_provider",
    skip(
        provider,
        model_config,
        session_id,
        system_prompt,
        messages,
        tools,
        toolshim_tools,
        idgen,
        record,
        replay,
        call_ctx,
        agent_loop,
        route,
        keeps_unattributed_reasoning
    ),
    fields(
        session.id = %session_id,
        gen_ai.conversation.id = %session_id,
        gen_ai.operation.name = "chat",
        gen_ai.provider.name = %provider.get_name(),
        gen_ai.request.model = %model_config.model_name,
        gen_ai.request.stream = true,
        gen_ai.response.model = tracing::field::Empty,
        gen_ai.usage.input_tokens = tracing::field::Empty,
        gen_ai.usage.output_tokens = tracing::field::Empty,
        gen_ai.usage.cache_read.input_tokens = tracing::field::Empty,
        gen_ai.usage.cache_creation.input_tokens = tracing::field::Empty,
        gen_ai.input.messages = tracing::field::Empty,
        gen_ai.output.messages = tracing::field::Empty,
        error.type = tracing::field::Empty,
        kaji.cascade.tier = tracing::field::Empty,
        kaji.cascade.reason = tracing::field::Empty,
    )
)]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn stream_routed_response(
    provider: Arc<dyn Provider>,
    model_config: ModelConfig,
    session_id: &str,
    system_prompt: &str,
    messages: &[Message],
    tools: &[Tool],
    toolshim_tools: &[Tool],
    idgen: Arc<dyn IdGen>,
    record: Option<&RecordSink>,
    replay: Option<&ReplaySource>,
    call_ctx: Option<(i64, u32)>,
    agent_loop: crate::telemetry_metrics::AgentLoop,
    route: Option<&crate::agents::cascade::RoutedCall>,
    keeps_unattributed_reasoning: bool,
) -> Result<MessageStream, ProviderError> {
    let config = model_config.clone();
    let reasoning = replay
        .and_then(ReplaySource::reasoning_scope)
        .unwrap_or_else(|| ReasoningScope {
            provider: provider.get_name().to_string(),
            keeps_unattributed: keeps_unattributed_reasoning,
        });

    if let Some(route) = route {
        let span = tracing::Span::current();
        span.record("kaji.cascade.tier", route.tier.word());
        span.record("kaji.cascade.reason", route.reason.as_str());
    }
    let (messages_for_provider, stats) = outbound_messages(messages, &reasoning, config.toolshim);
    if stats.results_touched > 0 {
        tracing::debug!(
            results = stats.results_touched,
            bytes_before = stats.bytes_before,
            bytes_after = stats.bytes_after,
            per_tool = ?stats.per_tool,
            "condense: history compressed"
        );
        crate::context_mgmt::condense::record_totals(&stats);
    }

    let span = tracing::Span::current();
    let capture_message_content = gen_ai_telemetry::capture_message_content();
    if capture_message_content {
        let input_messages =
            gen_ai_telemetry::input_messages_json(messages_for_provider.messages());
        span.record("gen_ai.input.messages", input_messages.as_str());
    }

    // Clone owned data to move into the async stream
    let system_prompt = system_prompt.to_owned();
    let tools = tools.to_owned();
    let toolshim_tools = toolshim_tools.to_owned();
    let provider = provider.clone();

    // Capture errors during stream creation and return them as part of the stream
    // so they can be handled by the existing error handling logic in the agent
    let model_config =
        model_config.with_default_thinking_effort(Config::global().get_kaji_thinking_effort());
    let request_started = std::time::Instant::now();
    let mut model_call = replay.is_none().then(|| {
        crate::telemetry_metrics::ModelCall::start(
            agent_loop,
            provider.get_name(),
            &model_config.model_name,
        )
    });

    if let (Some(record), Some((turn_seq, call_idx))) = (record, call_ctx) {
        if let Some(route) = route {
            record
                .record_model_route(turn_seq, call_idx, &route.into())
                .await;
        }
        let request_hash = crate::replay::hashing::request_hash(
            system_prompt.as_str(),
            messages_for_provider.messages(),
            &tools,
        );
        record
            .record_scoped_llm_request(
                turn_seq,
                call_idx,
                &request_hash,
                &model_config.model_name,
                &reasoning,
            )
            .await;
    }
    let record = record.cloned();
    // Lu avant `Provider::stream`, qui consomme l'index d'appel du rejeu.
    let replayed_toolshim_message = replay
        .filter(|_| config.toolshim)
        .and_then(ReplaySource::toolshim_message);

    debug!("WAITING_LLM_STREAM_START");
    let stream_result = crate::session_context::with_session_id(
        Some(session_id.to_string()),
        provider.stream(
            &model_config,
            system_prompt.as_str(),
            messages_for_provider.messages(),
            &tools,
        ),
    )
    .await;
    debug!("WAITING_LLM_STREAM_END");

    // If there was an error creating the stream, return a stream that yields that error
    let mut stream = match stream_result {
        Ok(s) => s,
        Err(e) => {
            let enhanced_error = enhance_model_error(e, &provider, config.toolshim).await;
            record_llm_failure(&record, call_ctx, &enhanced_error).await;
            span.record("error.type", enhanced_error.telemetry_type());
            if let Some(model_call) = model_call.take() {
                model_call.fail(&enhanced_error);
            }
            // Return a stream that immediately yields the error
            // This allows the error to be caught by existing error handling in agent.rs
            return Ok(Box::pin(try_stream! {
                yield Err(enhanced_error)?;
            }));
        }
    };

    Ok(Box::pin(try_stream! {
        let mut chunks: Vec<Value> = Vec::new();
        if config.toolshim {
            // Toolshim mode: accumulate the full response before processing
            // so that tool-use markers spanning multiple chunks are detected
            // and stripped before any output reaches the UI.
            let mut accumulated_message: Option<Message> = None;
            let mut final_usage: Option<ProviderUsage> = None;
            let mut first_content_at: Option<std::time::Instant> = None;

            while let Some(result) = stream.next().await {
                let (mut msg_opt, usage_opt) = match result {
                    Ok(chunk) => chunk,
                    Err(error) => {
                        record_llm_failure(&record, call_ctx, &error).await;
                        span.record("error.type", error.telemetry_type());
                        if let Some(model_call) = model_call.take() {
                            model_call.fail(&error);
                        }
                        Err(error)?
                    }
                };
                if let Some(msg) = msg_opt.as_mut() {
                    reasoning.stamp(msg);
                }
                if record.is_some() {
                    chunks.push(json!([&msg_opt, &usage_opt]));
                }

                if let Some(msg) = msg_opt {
                    if first_content_at.is_none() && message_has_timing_content(&msg) {
                        first_content_at = Some(std::time::Instant::now());
                    }
                    accumulated_message = Some(match accumulated_message {
                        Some(mut prev) => {
                            for new_content in msg.content {
                                match (&mut prev.content.last_mut(), &new_content) {
                                    (
                                        Some(MessageContent::Text(last_text)),
                                        MessageContent::Text(new_text),
                                    ) if last_text.annotations.as_ref().and_then(|a| a.audience.as_ref())
                                        == new_text.annotations.as_ref().and_then(|a| a.audience.as_ref()) => {
                                        last_text.text.push_str(&new_text.text);
                                    }
                                    _ => {
                                        prev.content.push(new_content);
                                    }
                                }
                            }
                            prev
                        }
                        None => msg,
                    });
                }

                if let Some(usage) = usage_opt {
                    final_usage = Some(usage);
                }

                // Yield empty item so the agent loop can check cancellation
                yield (None, None);
            }
            record_llm_chunks(&record, call_ctx, &chunks).await;

            // The toolshim interpreter call below must not count toward elapsed time.
            if let Some(usage) = final_usage.as_mut() {
                fill_stream_timing(usage, request_started, first_content_at);
                gen_ai_telemetry::record_provider_usage(&span, usage);
            }
            if let Some(model_call) = model_call.take() {
                model_call.succeed(final_usage.as_ref());
            }

            if let Some(msg) = accumulated_message {
                let processed = match replayed_toolshim_message {
                    Some(recorded) => recorded,
                    None => {
                        let processed = toolshim_postprocess(msg, &toolshim_tools).await?;
                        record_toolshim_message(&record, call_ctx, &processed).await;
                        processed
                    }
                };
                let mut processed = named_by(processed, &idgen);
                reasoning.stamp(&mut processed);
                if capture_message_content {
                    let output_messages = gen_ai_telemetry::output_message_json(&processed);
                    span.record("gen_ai.output.messages", output_messages.as_str());
                }
                yield (Some(processed), final_usage);
            } else if final_usage.is_some() {
                // Preserve usage-only responses (no message content)
                yield (None, final_usage);
            }
        } else {
            let mut first_content_at: Option<std::time::Instant> = None;
            let mut last_usage: Option<ProviderUsage> = None;
            let mut active_mergeable_assistant_id: Option<String> = None;
            let mut output_message: Option<Message> = None;
            while let Some(result) = stream.next().await {
                let (mut message, mut usage) = match result {
                    Ok(chunk) => chunk,
                    Err(error) => {
                        record_llm_failure(&record, call_ctx, &error).await;
                        span.record("error.type", error.telemetry_type());
                        if let Some(model_call) = model_call.take() {
                            model_call.fail(&error);
                        }
                        Err(error)?
                    }
                };
                if let Some(message) = message.as_mut() {
                    reasoning.stamp(message);
                }
                if record.is_some() {
                    chunks.push(json!([&message, &usage]));
                }

                if first_content_at.is_none()
                    && message.as_ref().is_some_and(message_has_timing_content)
                {
                    first_content_at = Some(std::time::Instant::now());
                }
                if let Some(usage) = usage.as_mut() {
                    fill_stream_timing(usage, request_started, first_content_at);
                    gen_ai_telemetry::record_provider_usage(&span, usage);
                    last_usage = Some(usage.clone());
                }
                if capture_message_content {
                    if let Some(message) = message.as_ref() {
                        gen_ai_telemetry::append_message(&mut output_message, message);
                    }
                }

                let message = message.map(|message| {
                    if message.id.is_some() {
                        active_mergeable_assistant_id = None;
                        message
                    } else if is_mergeable_assistant_chunk(&message) {
                        let id = active_mergeable_assistant_id
                            .get_or_insert_with(|| idgen.next_message_id())
                            .clone();
                        message.with_id(id)
                    } else {
                        active_mergeable_assistant_id = None;
                        message.with_id(idgen.next_message_id())
                    }
                });

                yield (message, usage);
            }
            record_llm_chunks(&record, call_ctx, &chunks).await;
            if let Some(model_call) = model_call.take() {
                model_call.succeed(last_usage.as_ref());
            }
            if let Some(output_message) = output_message {
                let output_messages = gen_ai_telemetry::output_message_json(&output_message);
                span.record("gen_ai.output.messages", output_messages.as_str());
            }
        }
    }))
}

impl Agent {
    /// Categorize tool requests from the response into different types
    /// Returns:
    /// - frontend_requests: Tool requests that should be handled by the frontend
    /// - other_requests: All other tool requests (including requests to enable extensions)
    /// - filtered_message: The original message with frontend tool requests removed
    pub(crate) async fn categorize_tool_requests(
        &self,
        response: &Message,
        tools: &[Tool],
        suppress_replayed_thinking: bool,
    ) -> (Vec<ToolRequest>, Vec<ToolRequest>, Message) {
        // First collect all tool requests with coercion applied
        let tool_requests: Vec<ToolRequest> = response
            .content
            .iter()
            .filter_map(|content| {
                if let MessageContent::ToolRequest(req) = content {
                    let mut coerced_req = req.clone();

                    if let Ok(ref mut tool_call) = coerced_req.tool_call {
                        if let Some(tool) = tools.iter().find(|t| t.name == tool_call.name) {
                            let schema_value = Value::Object(tool.input_schema.as_ref().clone());
                            tool_call.arguments =
                                coerce_tool_arguments(tool_call.arguments.clone(), &schema_value);

                            if let Some(ref meta) = tool.meta {
                                // Merge registry meta into existing tool_meta;
                                // existing keys win so provider markers (e.g.
                                // kaji.external_dispatch) survive coercion.
                                let new_meta = serde_json::to_value(meta).ok();
                                coerced_req.tool_meta =
                                    match (coerced_req.tool_meta.take(), new_meta) {
                                        (
                                            Some(Value::Object(mut existing)),
                                            Some(Value::Object(new)),
                                        ) => {
                                            for (k, v) in new {
                                                existing.entry(k).or_insert(v);
                                            }
                                            Some(Value::Object(existing))
                                        }
                                        (None, new) => new,
                                        (existing, _) => existing,
                                    };
                            }
                        }
                    }

                    Some(coerced_req)
                } else {
                    None
                }
            })
            .collect();

        // Providers should emit unique tool-call ids within a turn, but a
        // malformed or malicious provider can repeat one. Keep only the first
        // occurrence of each id, in the order the provider sent them, so tools
        // aren't executed twice and duplicate tool_results don't pollute the
        // conversation history.
        let mut seen_ids = std::collections::HashSet::new();
        let tool_requests: Vec<ToolRequest> = tool_requests
            .into_iter()
            .filter(|req| seen_ids.insert(req.id.clone()))
            .collect();

        let has_tool_requests = !tool_requests.is_empty();
        let should_suppress_replayed_thinking = suppress_replayed_thinking && has_tool_requests;

        // Create a filtered message with frontend tool requests removed.
        // When a response contains tool calls, keep reasoning in the original
        // message for provider/state purposes but only suppress it from the
        // user-visible filtered message if the caller already surfaced
        // thinking earlier in this provider turn. That avoids replaying full
        // accumulated reasoning after streamed thought chunks while still
        // preserving final-only non-streaming thoughts.
        let mut filtered_content = Vec::new();
        let mut deduped_requests = tool_requests.iter();
        let mut next_request = deduped_requests.next();

        for content in &response.content {
            match content {
                MessageContent::ToolRequest(req) => {
                    // Drop content for requests removed during dedup so duplicate
                    // ids don't survive into the filtered (history) message.
                    let Some(coerced_req) = next_request.filter(|r| r.id == req.id) else {
                        continue;
                    };
                    next_request = deduped_requests.next();

                    // Always keep externally-dispatched requests visible, even if
                    // their name happens to overlap a registered frontend tool —
                    // they're observation-only and must not be removed from history.
                    let should_include = if coerced_req.was_executed_externally() {
                        true
                    } else if let Ok(tool_call) = &coerced_req.tool_call {
                        !self.is_frontend_tool(&tool_call.name).await
                    } else {
                        true
                    };

                    if should_include {
                        filtered_content.push(MessageContent::ToolRequest(coerced_req.clone()));
                    }
                }
                MessageContent::Thinking(_) | MessageContent::RedactedThinking(_)
                    if should_suppress_replayed_thinking => {}
                _ => {
                    if let Some(content) = user_visible_provider_content(content) {
                        filtered_content.push(content);
                    }
                }
            }
        }

        let mut filtered_message =
            Message::new(response.role.clone(), response.created, filtered_content);
        filtered_message.metadata.output_token_limit_reached =
            response.metadata.output_token_limit_reached;

        // Preserve the ID if it exists
        if let Some(id) = response.id.clone() {
            filtered_message = filtered_message.with_id(id);
        }

        // Categorize tool requests
        let mut frontend_requests = Vec::new();
        let mut other_requests = Vec::new();

        for request in tool_requests {
            // Skip externally-dispatched requests (e.g. claude-acp); the
            // provider already executed the tool. Stays in filtered_message.
            if request.was_executed_externally() {
                continue;
            }
            if let Ok(tool_call) = &request.tool_call {
                if self.is_frontend_tool(&tool_call.name).await {
                    frontend_requests.push(request);
                } else {
                    other_requests.push(request);
                }
            } else {
                // If there's an error in the tool call, add it to other_requests
                other_requests.push(request);
            }
        }

        (frontend_requests, other_requests, filtered_message)
    }

    /// `post_compaction_context_tokens` is `Some` when this usage came from a
    /// compaction call: the value (the retained summary size, not the billable
    /// output) becomes the session's new context baseline.
    pub(crate) async fn update_session_metrics(
        &self,
        session_id: &str,
        schedule_id: Option<String>,
        usage: &ProviderUsage,
        post_compaction_context_tokens: Option<i32>,
    ) -> Result<ProviderUsage> {
        let manager = self.config.session_manager.clone();
        let session = manager.get_session(session_id, false).await?;

        let (chunk_cost, cost_source) =
            self.resolve_chunk_cost(usage, session.provider_name.as_deref());

        let mut enriched = usage.clone();
        enriched.cost = chunk_cost;
        enriched.cost_source = cost_source;
        let ledger =
            MessageUsage::from_provider_usage(&enriched, post_compaction_context_tokens.is_some());

        let current_usage = match post_compaction_context_tokens {
            Some(retained) => Usage::new(Some(retained), None, Some(retained)),
            None => usage.usage,
        };

        if !self.is_replay() {
            manager
                .record_usage_metrics(
                    session_id,
                    schedule_id,
                    current_usage,
                    &usage.model,
                    &ledger,
                )
                .await?;
            crate::telemetry_metrics::record_usage(
                crate::telemetry_metrics::AgentLoop::Legacy,
                session.provider_name.as_deref(),
                &enriched,
            );
        }

        Ok(enriched)
    }

    fn resolve_chunk_cost(
        &self,
        usage: &ProviderUsage,
        provider_name: Option<&str>,
    ) -> (Option<f64>, Option<CostSource>) {
        Self::resolve_chunk_cost_with_prices(
            usage,
            provider_name,
            &crate::metrics::pricing::ConfiguredPrices::load(Config::global()),
        )
    }

    fn resolve_chunk_cost_with_prices(
        usage: &ProviderUsage,
        provider_name: Option<&str>,
        prices: &dyn crate::metrics::PriceBook,
    ) -> (Option<f64>, Option<CostSource>) {
        crate::metrics::pricing::resolve_usage_cost(usage, provider_name, prices)
    }
}

fn user_visible_provider_content(content: &MessageContent) -> Option<MessageContent> {
    content.user_visible_content()
}

/// Check whether a tool should be callable by an app based on MCP Apps visibility metadata.
///
/// Per the MCP Apps spec (2026-01-26), if `_meta.ui.visibility` is present and does not
/// include `"app"`, the tool is model-only and must not be callable by app UIs.
/// If the field is absent, the tool defaults to visible to both model and app.
pub fn is_tool_visible_to_app(tool: &Tool) -> bool {
    let Some(meta) = &tool.meta else {
        return true;
    };
    let Some(ui) = meta.0.get("ui") else {
        return true;
    };
    let Some(visibility) = ui.get("visibility") else {
        return true;
    };
    let Some(arr) = visibility.as_array() else {
        return true;
    };
    arr.iter().any(|v| v.as_str() == Some("app"))
}

/// Check whether a tool should be visible to the model based on MCP Apps visibility metadata.
///
/// Per the MCP Apps spec (2026-01-26), tools may declare `_meta.ui.visibility` as an array
/// of `"model"` and/or `"app"`. If the field is absent, the tool defaults to visible to both.
/// If present and does not include `"model"`, the tool is app-only and must not be sent to the LLM.
pub fn is_tool_visible_to_model(tool: &Tool) -> bool {
    let Some(meta) = &tool.meta else {
        return true;
    };
    let Some(ui) = meta.0.get("ui") else {
        return true;
    };
    let Some(visibility) = ui.get("visibility") else {
        return true;
    };
    let Some(arr) = visibility.as_array() else {
        return true;
    };
    arr.iter().any(|v| v.as_str() == Some("model"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::gen_ai_telemetry::{self, test_support::SpanFieldCapture};
    use crate::agents::{AgentConfig, KajiPlatform};
    use crate::config::permission::PermissionLevel;
    use crate::config::{KajiMode, PermissionManager};
    use crate::conversation::message::{Message, SystemNotificationType};
    use crate::providers::base::Provider;
    use crate::session::{SessionManager, SessionType};
    use async_trait::async_trait;
    use kaji_providers::conversation::token_usage::{ProviderStats, ProviderUsage, Usage};
    use kaji_providers::model::ModelConfig;
    use rmcp::model::{Annotations, Role, TextContent, ToolAnnotations};
    use rmcp::object;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    fn custom_prices() -> crate::metrics::pricing::ConfiguredPrices {
        crate::metrics::pricing::ConfiguredPrices::new(
            crate::metrics::pricing::ModelPricingOverrides::new(std::collections::HashMap::from([
                (
                    "custom-priced".to_owned(),
                    crate::providers::canonical::Pricing {
                        input: Some(2.0),
                        output: Some(4.0),
                        cache_read: Some(0.5),
                        cache_write: Some(3.0),
                    },
                ),
            ])),
        )
    }

    #[test]
    fn legacy_usage_prices_custom_model_and_preserves_provider_cost() {
        let prices = custom_prices();
        let usage = ProviderUsage::new(
            "custom-priced".into(),
            Usage::new(Some(1000), Some(100), None).with_cache_tokens(Some(400), Some(100)),
        );
        let (cost, source) = Agent::resolve_chunk_cost_with_prices(&usage, Some("custom"), &prices);
        assert!((cost.unwrap() - 0.0019).abs() < 1e-12);
        assert_eq!(source, Some(CostSource::Estimated));
        let reported = usage.with_cost(0.25, CostSource::ProviderReported);
        assert_eq!(
            Agent::resolve_chunk_cost_with_prices(&reported, Some("custom"), &prices),
            (Some(0.25), Some(CostSource::ProviderReported))
        );
    }

    #[derive(Clone)]
    struct MockProvider;

    #[async_trait]
    impl Provider for MockProvider {
        fn get_name(&self) -> &str {
            "mock"
        }

        async fn stream(
            &self,
            _model_config: &ModelConfig,
            _system: &str,
            _messages: &[Message],
            _tools: &[Tool],
        ) -> Result<MessageStream, ProviderError> {
            let message = Message::assistant().with_text("ok");
            let usage = ProviderUsage::new("mock".to_string(), Usage::default());
            Ok(stream_from_single_message(message, usage))
        }
    }

    #[derive(Clone)]
    struct GenAiTracingProvider;

    #[async_trait]
    impl Provider for GenAiTracingProvider {
        fn get_name(&self) -> &str {
            "test-provider"
        }

        async fn stream(
            &self,
            _model_config: &ModelConfig,
            _system: &str,
            _messages: &[Message],
            _tools: &[Tool],
        ) -> Result<MessageStream, ProviderError> {
            let usage = ProviderUsage::new(
                "resolved-model".to_string(),
                Usage::new(Some(11), Some(7), Some(18)).with_cache_tokens(Some(3), Some(2)),
            );
            Ok(Box::pin(futures::stream::iter(vec![
                Ok((Some(Message::assistant().with_text("hello ")), None)),
                Ok((Some(Message::assistant().with_text("world")), Some(usage))),
            ])))
        }
    }

    #[derive(Clone)]
    struct CapturingProvider {
        messages: Arc<Mutex<Vec<Message>>>,
    }

    #[async_trait]
    impl Provider for CapturingProvider {
        fn get_name(&self) -> &str {
            "capturing"
        }

        async fn stream(
            &self,
            _model_config: &ModelConfig,
            _system: &str,
            messages: &[Message],
            _tools: &[Tool],
        ) -> Result<MessageStream, ProviderError> {
            *self.messages.lock().unwrap() = messages.to_vec();
            let message = Message::assistant().with_text("ok");
            let usage = ProviderUsage::new("capturing".to_string(), Usage::default());
            Ok(stream_from_single_message(message, usage))
        }
    }

    /// La post-passe `toolshim` interroge un interpréteur vivant (Ollama ou
    /// modèle local) et les chunks journalisés sont ceux d'avant elle. Au rejeu
    /// c'est son résultat enregistré qui est servi : le message rendu ne dépend
    /// ni du backend joignable ni de son verdict du jour.
    #[tokio::test]
    async fn a_replayed_toolshim_response_comes_from_the_log() {
        use crate::replay::cursor::{EventCursor, LogMeta};
        use crate::replay::provider::ReplayPosition;
        use crate::replay::source::ReplaySource;
        use futures::StreamExt;
        use std::collections::{HashMap, HashSet};

        const JOURNALED: &str = "réponse d'après post-passe, telle qu'enregistrée";

        let cursor = EventCursor {
            log_meta: LogMeta {
                kaji_version: "test".to_string(),
                schema_version: 2,
                idgen_seed: "seed".to_string(),
            },
            llm_responses: HashMap::new(),
            tool_inspections: HashMap::new(),
            tool_results: HashMap::new(),
            memory_blocks: HashMap::new(),
            turn_contexts: HashMap::new(),
            tool_manifests: HashMap::new(),
            toolshim_messages: HashMap::from([((1, 0), Message::assistant().with_text(JOURNALED))]),
            model_routes: Default::default(),
            reasoning_scopes: Default::default(),
            clock_reads: HashMap::new(),
            condense_turns: HashSet::new(),
            condense_summaries: HashMap::new(),
            tool_pair_summaries: HashMap::new(),
            approvals: HashMap::new(),
            denial_notes: HashMap::new(),
            gate_decisions: HashMap::new(),
            workflow_artifacts: HashMap::new(),
            workflow_agents: HashMap::new(),
            workflow_recipes: HashMap::new(),
            workflow: None,
            workflow_final: None,
            cancelled: false,
            hook_outputs: HashMap::new(),
        };
        let position = Arc::new(ReplayPosition::default());
        position.begin_turn(1);
        let replay = ReplaySource::new(Arc::new(cursor), position);

        let mut stream = stream_response_from_provider(
            Arc::new(MockProvider),
            ModelConfig {
                toolshim: true,
                ..ModelConfig::new("test-model")
            },
            "test-session",
            "system",
            &[Message::user().with_text("go")],
            &[],
            &[],
            default_idgen(),
            None,
            Some(&replay),
            None,
            crate::telemetry_metrics::AgentLoop::Legacy,
        )
        .await
        .unwrap();

        let mut rendered = Vec::new();
        while let Some(item) = stream.next().await {
            if let (Some(message), _) = item.unwrap() {
                rendered.push(message.as_concat_text());
            }
        }
        assert_eq!(rendered, vec![JOURNALED.to_string()]);
    }

    #[tokio::test]
    async fn provider_stream_records_gen_ai_span_attributes() {
        use futures::StreamExt;
        use kaji_test_support::otel::clear_otel_env;

        let _env = clear_otel_env(&[(gen_ai_telemetry::CAPTURE_MESSAGE_CONTENT_ENV, "true")]);
        let capture = SpanFieldCapture::new("stream_response_from_provider");
        let _subscriber = capture.clone().set_default();
        let messages = vec![Message::user().with_text("Say hello")];

        let mut stream = stream_response_from_provider(
            Arc::new(GenAiTracingProvider),
            ModelConfig::new("requested-model"),
            "test-session",
            "system",
            &messages,
            &[],
            &[],
            default_idgen(),
            None,
            None,
            None,
            crate::telemetry_metrics::AgentLoop::Legacy,
        )
        .await
        .unwrap();
        while let Some(item) = stream.next().await {
            item.unwrap();
        }
        drop(stream);

        let fields = capture.fields();
        assert_eq!(fields["gen_ai.operation.name"], "chat");
        assert_eq!(fields["gen_ai.provider.name"], "test-provider");
        assert_eq!(fields["gen_ai.request.model"], "requested-model");
        assert_eq!(fields["gen_ai.request.stream"], true);
        assert_eq!(fields["gen_ai.conversation.id"], "test-session");
        assert_eq!(fields["gen_ai.response.model"], "resolved-model");
        assert_eq!(fields["gen_ai.usage.input_tokens"], 11);
        assert_eq!(fields["gen_ai.usage.output_tokens"], 7);
        assert_eq!(fields["gen_ai.usage.cache_read.input_tokens"], 3);
        assert_eq!(fields["gen_ai.usage.cache_creation.input_tokens"], 2);

        let input: Value =
            serde_json::from_str(fields["gen_ai.input.messages"].as_str().unwrap()).unwrap();
        assert_eq!(input[0]["parts"][0]["content"], "Say hello");

        let output: Value =
            serde_json::from_str(fields["gen_ai.output.messages"].as_str().unwrap()).unwrap();
        assert_eq!(output[0]["finish_reason"], "stop");
        assert_eq!(output[0]["parts"][0]["content"], "hello world");
    }

    #[tokio::test]
    async fn provider_input_drops_rows_empty_after_agent_projection() {
        let user_only = TextContent::new("user-only ACP output")
            .with_annotations(Annotations::default().with_audience(vec![Role::User]));
        let messages = vec![
            Message::assistant().with_content(MessageContent::Text(user_only)),
            Message::user().with_text("current request"),
        ];
        let captured = Arc::new(Mutex::new(Vec::new()));
        let provider = Arc::new(CapturingProvider {
            messages: captured.clone(),
        });

        let _stream = stream_response_from_provider(
            provider,
            ModelConfig::new("test-model"),
            "test-session",
            "system",
            &messages,
            &[],
            &[],
            default_idgen(),
            None,
            None,
            None,
            crate::telemetry_metrics::AgentLoop::Legacy,
        )
        .await
        .unwrap();

        let captured = captured.lock().unwrap();
        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0].role, Role::User);
        assert_eq!(captured[0].as_concat_text(), "current request");
    }

    #[tokio::test]
    async fn provider_input_refixes_roles_after_agent_projection() {
        let user_only = TextContent::new("hidden separator")
            .with_annotations(Annotations::default().with_audience(vec![Role::User]));
        let messages = vec![
            Message::user().with_text("first request"),
            Message::assistant().with_content(MessageContent::Text(user_only)),
            Message::user().with_text("second request"),
        ];
        let captured = Arc::new(Mutex::new(Vec::new()));
        let provider = Arc::new(CapturingProvider {
            messages: captured.clone(),
        });

        let _stream = stream_response_from_provider(
            provider,
            ModelConfig::new("test-model"),
            "test-session",
            "system",
            &messages,
            &[],
            &[],
            default_idgen(),
            None,
            None,
            None,
            crate::telemetry_metrics::AgentLoop::Legacy,
        )
        .await
        .unwrap();

        let captured = captured.lock().unwrap();
        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0].role, Role::User);
        assert_eq!(
            captured[0].as_concat_text(),
            "first request\nsecond request"
        );
        assert!(!captured[0].as_concat_text().contains("hidden separator"));
    }

    #[tokio::test]
    async fn provider_input_refixes_tool_result_emptied_by_agent_projection() {
        let user_only_result = rmcp::model::ContentBlock::Text(
            TextContent::new("hidden result")
                .with_annotations(Annotations::default().with_audience(vec![Role::User])),
        );
        let messages = vec![
            Message::user().with_text("run the tool"),
            Message::assistant().with_tool_request(
                "tool-1",
                Ok(rmcp::model::CallToolRequestParams::new("test_tool")),
            ),
            Message::user().with_tool_response(
                "tool-1",
                Ok(rmcp::model::CallToolResult::success(vec![user_only_result])),
            ),
        ];
        let captured = Arc::new(Mutex::new(Vec::new()));
        let provider = Arc::new(CapturingProvider {
            messages: captured.clone(),
        });

        let _stream = stream_response_from_provider(
            provider,
            ModelConfig::new("test-model"),
            "test-session",
            "system",
            &messages,
            &[],
            &[],
            default_idgen(),
            None,
            None,
            None,
            crate::telemetry_metrics::AgentLoop::Legacy,
        )
        .await
        .unwrap();

        let captured = captured.lock().unwrap();
        let tool_response = captured
            .iter()
            .flat_map(|message| &message.content)
            .find_map(|content| match content {
                MessageContent::ToolResponse(response) => Some(response),
                _ => None,
            })
            .expect("projected tool response should remain paired");
        let result = tool_response
            .tool_result
            .as_ref()
            .expect("tool response should remain successful");
        assert_eq!(result.content.len(), 1);
        assert_eq!(
            result.content[0]
                .as_text()
                .expect("placeholder should be text")
                .text,
            "(empty result)"
        );
    }

    #[tokio::test]
    async fn prepare_tools_returns_sorted_tools_including_frontend() -> anyhow::Result<()> {
        let data_dir = tempfile::tempdir()?;
        let data_path = data_dir.path().to_path_buf();
        let session_manager = std::sync::Arc::new(SessionManager::new(data_path.clone()));
        let agent = Agent::with_config(AgentConfig::new(
            std::sync::Arc::clone(&session_manager),
            std::sync::Arc::new(PermissionManager::new(data_path)),
            None,
            KajiMode::default(),
            false,
            KajiPlatform::KajiCli,
        ));

        let session = session_manager
            .create_session(
                std::env::current_dir().unwrap(),
                "test-prepare-tools".to_string(),
                SessionType::Hidden,
                KajiMode::default(),
            )
            .await?;

        let model_config = ModelConfig::new("test-model");
        let provider = std::sync::Arc::new(MockProvider);
        agent
            .update_provider(provider, model_config, &session.id)
            .await?;

        // Add unsorted frontend tools
        let frontend_tools = vec![
            Tool::new(
                "frontend__z_tool".to_string(),
                "Z tool".to_string(),
                object!({ "type": "object", "properties": { } }),
            ),
            Tool::new(
                "frontend__a_tool".to_string(),
                "A tool".to_string(),
                object!({ "type": "object", "properties": { } }),
            ),
        ];

        agent
            .add_extension(
                crate::agents::extension::ExtensionConfig::Frontend {
                    name: "frontend".to_string(),
                    description: "desc".to_string(),
                    tools: frontend_tools,
                    instructions: None,
                    bundled: None,
                    available_tools: vec![],
                },
                &session.id,
            )
            .await
            .unwrap();

        let (tools, _toolshim_tools, _system_prompt, _model_config) = agent
            .prepare_tools_and_prompt(&session.id, session.working_dir.as_path())
            .await?;

        let names: Vec<String> = tools.iter().map(|t| t.name.clone().into_owned()).collect();
        assert!(names.iter().any(|n| n == "frontend__a_tool"));
        assert!(names.iter().any(|n| n == "frontend__z_tool"));

        // Verify the names are sorted ascending
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(names, sorted);

        Ok(())
    }

    #[tokio::test]
    async fn prepare_toolshim_tools_applies_writable_annotations() -> anyhow::Result<()> {
        let data_dir = tempfile::tempdir()?;
        let data_path = data_dir.path().to_path_buf();
        let session_manager = Arc::new(SessionManager::new(data_path.clone()));
        let permission_manager = Arc::new(PermissionManager::new(data_path));
        permission_manager
            .update_smart_approve_permission("frontend__write_tool", PermissionLevel::AlwaysAllow);
        let agent = Agent::with_config(AgentConfig::new(
            Arc::clone(&session_manager),
            Arc::clone(&permission_manager),
            None,
            KajiMode::SmartApprove,
            false,
            KajiPlatform::KajiCli,
        ));
        let session = session_manager
            .create_session(
                std::env::current_dir()?,
                "test-toolshim-annotations".to_string(),
                SessionType::Hidden,
                KajiMode::SmartApprove,
            )
            .await?;
        let model_config = ModelConfig::new("test-model").with_toolshim(true);
        agent
            .update_provider(Arc::new(MockProvider), model_config, &session.id)
            .await?;
        agent
            .add_extension(
                crate::agents::extension::ExtensionConfig::Frontend {
                    name: "frontend".to_string(),
                    description: "desc".to_string(),
                    tools: vec![Tool::new(
                        "frontend__write_tool",
                        "Write tool",
                        object!({ "type": "object", "properties": { } }),
                    )
                    .annotate(ToolAnnotations::new().read_only(false))],
                    instructions: None,
                    bundled: None,
                    available_tools: vec![],
                },
                &session.id,
            )
            .await?;

        let (tools, toolshim_tools, _, _) = agent
            .prepare_tools_and_prompt(&session.id, session.working_dir.as_path())
            .await?;

        assert!(tools.is_empty());
        assert!(toolshim_tools
            .iter()
            .any(|tool| tool.name == "frontend__write_tool"));
        assert_eq!(
            permission_manager.get_smart_approve_permission("frontend__write_tool"),
            Some(PermissionLevel::AskBefore)
        );

        Ok(())
    }

    #[tokio::test]
    async fn smart_approve_keeps_read_only_tools_without_toolshim() -> anyhow::Result<()> {
        let data_dir = tempfile::tempdir()?;
        let data_path = data_dir.path().to_path_buf();
        let session_manager = Arc::new(SessionManager::new(data_path.clone()));
        let agent = Agent::with_config(AgentConfig::new(
            Arc::clone(&session_manager),
            Arc::new(PermissionManager::new(data_path)),
            None,
            KajiMode::SmartApprove,
            false,
            KajiPlatform::KajiCli,
        ));
        let session = session_manager
            .create_session(
                std::env::current_dir()?,
                "test-readonly-annotations".to_string(),
                SessionType::Hidden,
                KajiMode::SmartApprove,
            )
            .await?;
        agent
            .update_provider(
                Arc::new(MockProvider),
                ModelConfig::new("test-model"),
                &session.id,
            )
            .await?;
        agent
            .add_extension(
                crate::agents::extension::ExtensionConfig::Frontend {
                    name: "frontend".to_string(),
                    description: "desc".to_string(),
                    tools: vec![Tool::new(
                        "frontend__read_tool",
                        "Read tool",
                        object!({ "type": "object", "properties": { } }),
                    )
                    .annotate(ToolAnnotations::new().read_only(true))],
                    instructions: None,
                    bundled: None,
                    available_tools: vec![],
                },
                &session.id,
            )
            .await?;

        let (_, toolshim_tools, _, _) = agent
            .prepare_tools_and_prompt(&session.id, session.working_dir.as_path())
            .await?;
        assert!(toolshim_tools.is_empty());

        let call = Message::assistant().with_tool_request(
            "read-1",
            Ok(rmcp::model::CallToolRequestParams::new(
                "frontend__read_tool",
            )),
        );
        let requests: Vec<_> = call
            .content
            .iter()
            .filter_map(|content| content.as_tool_request().cloned())
            .collect();
        let results = agent
            .tool_inspection_manager
            .inspect_tools(&session.id, &requests, &[], KajiMode::SmartApprove)
            .await?;
        assert!(
            results
                .iter()
                .any(|result| result.action == crate::tool_inspection::InspectionAction::Allow),
            "a read-only tool runs without approval in SmartApprove: {results:?}"
        );

        Ok(())
    }

    #[tokio::test]
    async fn test_stream_error_propagation() {
        use futures::StreamExt;

        type StreamItem = Result<(Option<Message>, Option<ProviderUsage>), ProviderError>;
        let stream = futures::stream::iter(vec![
            Ok((Some(Message::assistant().with_text("chunk1")), None)),
            Ok((Some(Message::assistant().with_text("chunk2")), None)),
            Err(ProviderError::RequestFailed(
                "simulated stream error".to_string(),
            )),
        ] as Vec<StreamItem>);

        let mut pinned = Box::pin(stream);
        let mut results = Vec::new();
        let mut error_seen = false;

        while let Some(result) = pinned.next().await {
            match result {
                Ok((message, _usage)) => {
                    if let Some(msg) = message {
                        results.push(msg.as_concat_text());
                    }
                }
                Err(_e) => {
                    error_seen = true;
                    break;
                }
            }
        }

        assert_eq!(results.len(), 2);
        assert_eq!(results[0], "chunk1");
        assert_eq!(results[1], "chunk2");
        assert!(
            error_seen,
            "Error should have been propagated, not silently ignored"
        );
    }

    struct MixedMessageIdStreamProvider;

    #[async_trait]
    impl Provider for MixedMessageIdStreamProvider {
        fn get_name(&self) -> &str {
            "mixed-message-id-stream"
        }

        async fn stream(
            &self,
            _model_config: &ModelConfig,
            _system: &str,
            _messages: &[Message],
            _tools: &[Tool],
        ) -> Result<MessageStream, ProviderError> {
            type StreamItem = Result<(Option<Message>, Option<ProviderUsage>), ProviderError>;
            Ok(Box::pin(futures::stream::iter(vec![
                Ok((Some(Message::assistant().with_text("Hel")), None)),
                Ok((Some(Message::assistant().with_text("lo")), None)),
                Ok((
                    Some(Message::assistant().with_action_required(
                        "permission-a",
                        "shell".to_string(),
                        object!({}),
                        Some("Approve A?".to_string()),
                    )),
                    None,
                )),
                Ok((
                    Some(Message::assistant().with_action_required(
                        "permission-b",
                        "shell".to_string(),
                        object!({}),
                        Some("Approve B?".to_string()),
                    )),
                    None,
                )),
                Ok((
                    Some(
                        Message::assistant()
                            .with_id("provider-id")
                            .with_text("done"),
                    ),
                    None,
                )),
                Ok((Some(Message::assistant().with_text("next")), None)),
                Ok((Some(Message::assistant().with_text("a")), None)),
                Ok((
                    Some(Message::assistant().with_tool_request(
                        "tool-t",
                        Ok(rmcp::model::CallToolRequestParams::new("test_tool")),
                    )),
                    None,
                )),
                Ok((Some(Message::assistant().with_text("b")), None)),
            ]
                as Vec<StreamItem>)))
        }
    }

    #[tokio::test]
    async fn normal_provider_stream_groups_only_contiguous_mergeable_chunks() -> anyhow::Result<()>
    {
        let provider = Arc::new(MixedMessageIdStreamProvider);
        let mut stream = stream_response_from_provider(
            provider,
            ModelConfig::new("test-model"),
            "test-session",
            "system",
            &[Message::user().with_text("hi")],
            &[],
            &[],
            default_idgen(),
            None,
            None,
            None,
            crate::telemetry_metrics::AgentLoop::Legacy,
        )
        .await?;

        let mut messages = Vec::new();
        while let Some(item) = stream.next().await {
            let (message, usage) = item?;
            assert!(usage.is_none());
            if let Some(message) = message {
                messages.push(message);
            }
        }

        assert_eq!(messages.len(), 9);

        let ids = messages
            .iter()
            .map(|message| {
                message
                    .id
                    .as_deref()
                    .expect("streamed provider message should have an ID")
            })
            .collect::<Vec<_>>();

        assert_eq!(messages[0].as_concat_text(), "Hel");
        assert_eq!(messages[1].as_concat_text(), "lo");
        assert_eq!(ids[0], ids[1]);
        assert!(ids[0].starts_with("msg_"));

        assert!(matches!(
            messages[2].content.first(),
            Some(MessageContent::ActionRequired(_))
        ));
        assert!(matches!(
            messages[3].content.first(),
            Some(MessageContent::ActionRequired(_))
        ));
        assert_ne!(ids[2], ids[3]);
        assert_ne!(ids[2], ids[0]);
        assert_ne!(ids[3], ids[0]);

        assert_eq!(messages[4].as_concat_text(), "done");
        assert_eq!(ids[4], "provider-id");

        assert_eq!(messages[5].as_concat_text(), "next");
        assert_eq!(messages[6].as_concat_text(), "a");
        assert_ne!(ids[5], ids[0]);
        assert_eq!(ids[5], ids[6]);

        assert!(matches!(
            messages[7].content.first(),
            Some(MessageContent::ToolRequest(_))
        ));
        assert_ne!(ids[7], ids[5]);

        assert_eq!(messages[8].as_concat_text(), "b");
        assert_ne!(ids[8], ids[5]);
        assert_ne!(ids[8], ids[7]);

        Ok(())
    }

    struct ToolshimMessageIdProvider {
        messages: Vec<Message>,
    }

    #[async_trait]
    impl Provider for ToolshimMessageIdProvider {
        fn get_name(&self) -> &str {
            "toolshim-message-id"
        }

        async fn stream(
            &self,
            _model_config: &ModelConfig,
            _system: &str,
            _messages: &[Message],
            _tools: &[Tool],
        ) -> Result<MessageStream, ProviderError> {
            type StreamItem = Result<(Option<Message>, Option<ProviderUsage>), ProviderError>;
            let items = self
                .messages
                .iter()
                .cloned()
                .map(|message| Ok((Some(message), None)))
                .collect::<Vec<StreamItem>>();
            Ok(Box::pin(futures::stream::iter(items)))
        }
    }

    #[tokio::test]
    async fn toolshim_provider_stream_assigns_missing_message_id() -> anyhow::Result<()> {
        let provider = Arc::new(ToolshimMessageIdProvider {
            messages: vec![
                Message::assistant().with_text("Hel"),
                Message::assistant().with_text("lo"),
            ],
        });
        let mut stream = stream_response_from_provider(
            provider,
            ModelConfig::new("test-model").with_toolshim(true),
            "test-session",
            "system",
            &[Message::user().with_text("hi")],
            &[],
            &[],
            default_idgen(),
            None,
            None,
            None,
            crate::telemetry_metrics::AgentLoop::Legacy,
        )
        .await?;

        let mut messages = Vec::new();
        while let Some(item) = stream.next().await {
            let (message, usage) = item?;
            assert!(usage.is_none());
            if let Some(message) = message {
                messages.push(message);
            }
        }

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].as_concat_text(), "Hello");
        let id = messages[0]
            .id
            .as_deref()
            .expect("toolshim provider message should have an ID");
        assert!(id.starts_with("msg_"));

        Ok(())
    }

    #[tokio::test]
    async fn toolshim_provider_stream_preserves_provider_message_id() -> anyhow::Result<()> {
        let provider = Arc::new(ToolshimMessageIdProvider {
            messages: vec![Message::assistant()
                .with_id("provider-toolshim-id")
                .with_text("hello")],
        });
        let mut stream = stream_response_from_provider(
            provider,
            ModelConfig::new("test-model").with_toolshim(true),
            "test-session",
            "system",
            &[Message::user().with_text("hi")],
            &[],
            &[],
            default_idgen(),
            None,
            None,
            None,
            crate::telemetry_metrics::AgentLoop::Legacy,
        )
        .await?;

        let mut messages = Vec::new();
        while let Some(item) = stream.next().await {
            let (message, usage) = item?;
            assert!(usage.is_none());
            if let Some(message) = message {
                messages.push(message);
            }
        }

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].as_concat_text(), "hello");
        assert_eq!(messages[0].id.as_deref(), Some("provider-toolshim-id"));

        Ok(())
    }

    #[tokio::test]
    async fn categorize_tool_requests_keeps_thinking_when_not_previously_streamed() {
        let agent = crate::agents::Agent::new();
        let mut response = Message::assistant()
            .with_thinking("final-only reasoning", "")
            .with_tool_request(
                "tool-1",
                Ok(rmcp::model::CallToolRequestParams::new("test_tool")),
            );
        response.metadata.output_token_limit_reached = true;

        let (_frontend_requests, other_requests, filtered_message) =
            agent.categorize_tool_requests(&response, &[], false).await;

        assert_eq!(other_requests.len(), 1);
        assert!(filtered_message.metadata.output_token_limit_reached);
        assert_eq!(filtered_message.content.len(), 2);
        assert!(matches!(
            filtered_message.content[0],
            MessageContent::Thinking(_)
        ));
        assert!(matches!(
            filtered_message.content[1],
            MessageContent::ToolRequest(_)
        ));
    }

    #[tokio::test]
    async fn categorize_tool_requests_drops_replayed_thinking_after_streaming() {
        let agent = crate::agents::Agent::new();
        let response = Message::assistant()
            .with_thinking("replayed reasoning", "")
            .with_tool_request(
                "tool-1",
                Ok(rmcp::model::CallToolRequestParams::new("test_tool")),
            );

        let (_frontend_requests, other_requests, filtered_message) =
            agent.categorize_tool_requests(&response, &[], true).await;

        assert_eq!(other_requests.len(), 1);
        assert_eq!(filtered_message.content.len(), 1);
        assert!(matches!(
            filtered_message.content[0],
            MessageContent::ToolRequest(_)
        ));
    }

    #[tokio::test]
    async fn categorize_tool_requests_excludes_assistant_only_text_from_user_events() {
        let agent = crate::agents::Agent::new();
        let assistant_only = TextContent::new("assistant-only")
            .with_annotations(Annotations::default().with_audience(vec![Role::Assistant]));
        let response = Message::assistant()
            .with_content(MessageContent::Text(assistant_only))
            .with_text("user-visible")
            .with_thinking("visible reasoning", "");

        let (_frontend_requests, _other_requests, filtered_message) =
            agent.categorize_tool_requests(&response, &[], false).await;

        assert_eq!(response.as_concat_text(), "assistant-only\nuser-visible");
        assert_eq!(filtered_message.as_concat_text(), "user-visible");
        assert!(filtered_message
            .content
            .iter()
            .any(|content| matches!(content, MessageContent::Thinking(_))));
    }

    #[tokio::test]
    async fn categorize_tool_requests_skips_externally_dispatched_and_preserves_marker() {
        // External requests must (1) survive coercion with kaji.external_dispatch
        // intact, (2) be excluded from both dispatch buckets, (3) stay in
        // filtered_message.
        use crate::conversation::message::TOOL_META_EXTERNAL_DISPATCH_KEY;

        let agent = crate::agents::Agent::new();

        let registry_tool = Tool::new("test_tool", "a test tool", object!({ "type": "object" }))
            .with_meta(rmcp::model::MetaObject(
                serde_json::json!({ "ui": { "visibility": ["model"] } })
                    .as_object()
                    .unwrap()
                    .clone(),
            ));

        let response = Message::assistant().with_tool_request_with_metadata(
            "tool-1",
            Ok(rmcp::model::CallToolRequestParams::new("test_tool")),
            None,
            Some(serde_json::json!({ TOOL_META_EXTERNAL_DISPATCH_KEY: true })),
        );

        let (frontend_requests, other_requests, filtered_message) = agent
            .categorize_tool_requests(&response, &[registry_tool], false)
            .await;

        assert!(
            frontend_requests.is_empty(),
            "external request leaked into frontend_requests: {frontend_requests:?}"
        );
        assert!(
            other_requests.is_empty(),
            "external request leaked into other_requests: {other_requests:?}"
        );
        assert_eq!(filtered_message.content.len(), 1);
        let tool_req = match &filtered_message.content[0] {
            MessageContent::ToolRequest(req) => req,
            other => panic!("expected ToolRequest, got {other:?}"),
        };
        assert!(
            tool_req.was_executed_externally(),
            "kaji.external_dispatch marker was clobbered by coercion; merged tool_meta = {:?}",
            tool_req.tool_meta
        );
        let merged = tool_req
            .tool_meta
            .as_ref()
            .and_then(|v| v.as_object())
            .expect("tool_meta should be an object after merge");
        assert!(
            merged.contains_key("ui"),
            "registry tool meta keys were dropped; merged tool_meta = {merged:?}"
        );
    }

    #[tokio::test]
    async fn categorize_tool_requests_dedups_duplicate_ids_in_provider_order() {
        // A malformed provider repeats id "dup". The first occurrence wins, the
        // later duplicate is dropped from both the dispatch bucket and the
        // filtered (history) message, and unique ids are kept.
        let agent = crate::agents::Agent::new();

        let response = Message::assistant()
            .with_tool_request(
                "dup",
                Ok(rmcp::model::CallToolRequestParams::new("first_tool")),
            )
            .with_tool_request(
                "dup",
                Ok(rmcp::model::CallToolRequestParams::new("second_tool")),
            )
            .with_tool_request(
                "unique",
                Ok(rmcp::model::CallToolRequestParams::new("third_tool")),
            );

        let (_frontend_requests, other_requests, filtered_message) =
            agent.categorize_tool_requests(&response, &[], false).await;

        let kept: Vec<(&str, &str)> = other_requests
            .iter()
            .map(|r| (r.id.as_str(), r.tool_call.as_ref().unwrap().name.as_ref()))
            .collect();
        assert_eq!(kept, vec![("dup", "first_tool"), ("unique", "third_tool")]);

        let filtered_ids: Vec<&str> = filtered_message
            .content
            .iter()
            .filter_map(|c| match c {
                MessageContent::ToolRequest(req) => Some(req.id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(filtered_ids, vec!["dup", "unique"]);
    }

    fn make_tool_with_meta(meta_json: Option<serde_json::Value>) -> Tool {
        let mut tool = Tool::new("test_tool", "a test tool", object!({ "type": "object" }));
        if let Some(v) = meta_json {
            let obj = v.as_object().unwrap().clone();
            tool = tool.with_meta(rmcp::model::MetaObject(obj));
        }
        tool
    }

    #[test]
    fn test_tool_visible_when_no_meta() {
        let tool = make_tool_with_meta(None);
        assert!(is_tool_visible_to_model(&tool));
    }

    #[test]
    fn test_tool_visible_when_meta_has_no_ui() {
        let tool = make_tool_with_meta(Some(serde_json::json!({"other": "stuff"})));
        assert!(is_tool_visible_to_model(&tool));
    }

    #[test]
    fn test_tool_visible_when_ui_has_no_visibility() {
        let tool = make_tool_with_meta(Some(
            serde_json::json!({"ui": {"resourceUri": "ui://foo/bar"}}),
        ));
        assert!(is_tool_visible_to_model(&tool));
    }

    #[test]
    fn test_tool_visible_when_visibility_includes_model() {
        let tool = make_tool_with_meta(Some(
            serde_json::json!({"ui": {"visibility": ["model", "app"]}}),
        ));
        assert!(is_tool_visible_to_model(&tool));
    }

    #[test]
    fn test_tool_visible_when_visibility_is_model_only() {
        let tool = make_tool_with_meta(Some(serde_json::json!({"ui": {"visibility": ["model"]}})));
        assert!(is_tool_visible_to_model(&tool));
    }

    #[test]
    fn test_tool_hidden_when_visibility_is_app_only() {
        let tool = make_tool_with_meta(Some(serde_json::json!({"ui": {"visibility": ["app"]}})));
        assert!(!is_tool_visible_to_model(&tool));
    }

    #[test]
    fn test_tool_hidden_when_visibility_is_empty() {
        let tool = make_tool_with_meta(Some(serde_json::json!({"ui": {"visibility": []}})));
        assert!(!is_tool_visible_to_model(&tool));
    }

    #[test]
    fn test_tool_visible_when_visibility_is_not_array() {
        let tool = make_tool_with_meta(Some(serde_json::json!({"ui": {"visibility": "model"}})));
        assert!(is_tool_visible_to_model(&tool));
    }

    #[test]
    fn test_app_visible_when_no_meta() {
        let tool = make_tool_with_meta(None);
        assert!(is_tool_visible_to_app(&tool));
    }

    #[test]
    fn test_app_visible_when_visibility_includes_app() {
        let tool = make_tool_with_meta(Some(
            serde_json::json!({"ui": {"visibility": ["model", "app"]}}),
        ));
        assert!(is_tool_visible_to_app(&tool));
    }

    #[test]
    fn test_app_visible_when_visibility_is_app_only() {
        let tool = make_tool_with_meta(Some(serde_json::json!({"ui": {"visibility": ["app"]}})));
        assert!(is_tool_visible_to_app(&tool));
    }

    #[test]
    fn test_app_hidden_when_visibility_is_model_only() {
        let tool = make_tool_with_meta(Some(serde_json::json!({"ui": {"visibility": ["model"]}})));
        assert!(!is_tool_visible_to_app(&tool));
    }

    #[test]
    fn test_app_hidden_when_visibility_is_empty() {
        let tool = make_tool_with_meta(Some(serde_json::json!({"ui": {"visibility": []}})));
        assert!(!is_tool_visible_to_app(&tool));
    }

    fn usage_with_stats(stats: Option<ProviderStats>) -> ProviderUsage {
        let mut usage = ProviderUsage::new("mock".to_string(), Usage::default());
        usage.stats = stats;
        usage
    }

    #[test]
    fn message_has_timing_content_ignores_system_notification_only_messages() {
        let message = Message::assistant().with_system_notification(
            SystemNotificationType::ProgressMessage,
            "Loading local model test-model...",
        );

        assert!(!message_has_timing_content(&message));
    }

    #[test]
    fn message_has_timing_content_counts_user_visible_messages() {
        let text_message = Message::assistant().with_text("hello");
        let mixed_message = Message::assistant()
            .with_system_notification(SystemNotificationType::ProgressMessage, "Loading...")
            .with_text("ready");

        assert!(message_has_timing_content(&text_message));
        assert!(message_has_timing_content(&mixed_message));
    }

    #[test]
    fn fill_stream_timing_fills_both_fields_when_stats_absent() {
        let request_started = Instant::now() - Duration::from_millis(100);
        let first_content_at = Some(request_started + Duration::from_millis(40));
        let mut usage = usage_with_stats(None);

        fill_stream_timing(&mut usage, request_started, first_content_at);

        let stats = usage.stats.expect("stats must be created when absent");
        assert_eq!(stats.time_to_first_token_ms, Some(40));
        let elapsed = stats.elapsed_ms.expect("elapsed_ms must be filled");
        assert!(
            elapsed >= 100,
            "elapsed_ms ({elapsed}) must cover the full request duration"
        );
        assert!(stats.time_to_first_token_ms.unwrap() <= elapsed);
    }

    #[test]
    fn fill_stream_timing_preserves_provider_reported_values() {
        let request_started = Instant::now() - Duration::from_millis(100);
        let first_content_at = Some(request_started + Duration::from_millis(25));
        let mut usage = usage_with_stats(Some(ProviderStats {
            elapsed_ms: Some(7),
            time_to_first_token_ms: Some(3),
            output_tokens: Some(42),
            ..Default::default()
        }));

        fill_stream_timing(&mut usage, request_started, first_content_at);

        let stats = usage.stats.expect("stats must survive");
        assert_eq!(
            stats.elapsed_ms,
            Some(7),
            "provider-reported elapsed_ms (e.g. MLX) must not be overwritten"
        );
        assert_eq!(
            stats.time_to_first_token_ms,
            Some(3),
            "provider-reported TTFT must not be overwritten"
        );
        assert_eq!(
            stats.output_tokens,
            Some(42),
            "unrelated provider stats must survive the fill"
        );
    }

    #[test]
    fn fill_stream_timing_without_first_content_leaves_ttft_unset() {
        let request_started = Instant::now() - Duration::from_millis(100);
        let mut usage = usage_with_stats(None);

        fill_stream_timing(&mut usage, request_started, None);

        let stats = usage.stats.expect("stats must be created when absent");
        assert_eq!(
            stats.time_to_first_token_ms, None,
            "no content chunk observed means no TTFT"
        );
        assert!(stats.elapsed_ms.expect("elapsed_ms must be filled") >= 100);
    }

    #[test]
    fn maybe_shorten_tool_descriptions_sticks_to_word_boundary() {
        let long_description = "Performs a detailed multi-step analysis of the given codebase including dependency resolution, test discovery, and historical trend computation.".repeat(3);
        let description: &'static str = Box::leak(long_description.clone().into_boxed_str());
        let tools = vec![Tool::new(
            "analyze",
            description,
            object!({"type": "object"}),
        )];

        let config = Config::global();
        // Write the flag so the function reads it back through the real path.
        config
            .set_kaji_tool_short_descriptions(true)
            .expect("flag must be settable");
        let shortened = maybe_shorten_tool_descriptions(tools);
        config
            .set_kaji_tool_short_descriptions(false)
            .expect("flag must be resettable");

        let text = shortened[0].description.as_ref().expect("description kept");
        assert!(text.chars().count() < long_description.chars().count());
        assert!(text.ends_with('…'), "truncated text keeps an ellipsis");
        assert!(
            !text.ends_with(' '),
            "truncation must not leave a trailing space"
        );
    }
}
