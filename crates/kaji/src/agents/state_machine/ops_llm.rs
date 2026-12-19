//! Builds a provider request and streams the next assistant response.

use std::sync::Arc;

use crate::agents::state_machine::operation::{
    applied, messages_since_kickoff, not_applicable, trailing_error, yielded_with, Emitter,
    Inference, InferenceInput, Operation, OperationResult, SlashCommand, StateEffect,
};
use crate::agents::state_machine::ops_unknown_tool::UNCLAIMED_TOOL_ERROR;
use crate::agents::{ExtensionManager, PromptManager};
use crate::config::KajiMode;
use crate::conversation::message::{InferenceMetadata, Message, MessageContent};
use crate::conversation::{effective_role, Conversation, EffectiveRole};
use crate::providers::base::{Provider, ProviderUsage};
use crate::replay::idgen::{default_idgen, IdGen};
use crate::replay::manifest::{ToolManifest, TurnModelConfig};
use crate::replay::record::{next_llm_call, TurnRecorder};
use crate::replay::source::ReplaySource;
use crate::session::Session;
use crate::tool_inspection::ToolInspectionManager;
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use futures::StreamExt;
use kaji_providers::errors::ProviderError;
use kaji_providers::model::ModelConfig;
use tokio::sync::Mutex;
use tracing_futures::Instrument;

const NAME: &str = "llm";
const EMPTY_RESPONSE: &str = "empty_response";
const CANCELLED_TOOL_RESPONSE: &str = "Tool call was cancelled before execution";

/// Whether `message` stands in for a response that carried nothing. The
/// stand-in is invisible to the agent and the user; it ends the turn like a
/// reply would, so the operations that act on a finished turn (final-output
/// nudge, steers, goal, recipe retry) decide what follows, as in the legacy
/// loop, which drops the empty response and runs the same checks.
pub(super) fn is_empty_response(message: &Message) -> bool {
    message
        .metadata
        .operation_note(NAME, EMPTY_RESPONSE)
        .is_some()
}

fn is_thinking(content: &MessageContent) -> bool {
    matches!(
        content,
        MessageContent::Thinking(_) | MessageContent::RedactedThinking(_)
    )
}

fn normalize_tool_call_thinking(accumulator: &mut Conversation, chunk: &mut Message) {
    if !chunk
        .content
        .iter()
        .any(|content| matches!(content, MessageContent::ToolRequest(_)))
    {
        return;
    }

    let has_direct_thinking = chunk.content.iter().any(is_thinking);
    let mut prior_thinking = Vec::new();
    for message in accumulator.messages_mut() {
        if message.role != chunk.role
            || message
                .content
                .iter()
                .any(|content| matches!(content, MessageContent::ToolRequest(_)))
        {
            continue;
        }
        prior_thinking.extend(
            message
                .content
                .iter()
                .filter(|content| is_thinking(content))
                .cloned(),
        );
        message.content.retain(|content| !is_thinking(content));
    }
    accumulator
        .messages_mut()
        .retain(|message| !message.content.is_empty());

    if !has_direct_thinking && !prior_thinking.is_empty() {
        if let Some(tool_request) = chunk
            .content
            .iter()
            .position(|content| matches!(content, MessageContent::ToolRequest(_)))
        {
            chunk
                .content
                .splice(tool_request..tool_request, prior_thinking);
        }
    }
}

pub(super) fn chat_span(
    provider: &dyn Provider,
    model_config: &ModelConfig,
    session_id: &str,
    purpose: &'static str,
) -> tracing::Span {
    tracing::info_span!(
        target: "kaji::state_machine",
        "chat",
        "gen_ai.operation.name" = "chat",
        "gen_ai.provider.name" = %provider.get_name(),
        "gen_ai.request.model" = %model_config.model_name,
        "gen_ai.response.model" = tracing::field::Empty,
        "gen_ai.usage.input_tokens" = tracing::field::Empty,
        "gen_ai.usage.output_tokens" = tracing::field::Empty,
        "kaji.chat.purpose" = purpose,
        "error.type" = tracing::field::Empty,
        session.id = %session_id,
    )
}

/// Wraps one inference step of the state machine. The model call inside it
/// has its own `chat` span, shared with the legacy loop, which carries the
/// usage: this one carries none, so the call is counted once.
fn inference_span(session_id: &str) -> tracing::Span {
    tracing::info_span!(
        target: "kaji::state_machine",
        "inference",
        "kaji.chat.purpose" = "inference",
        "error.type" = tracing::field::Empty,
        session.id = %session_id,
    )
}

pub(super) fn record_chat_usage(span: &tracing::Span, usage: &ProviderUsage) {
    span.record("gen_ai.response.model", usage.model.as_str());
    if let Some(tokens) = usage.usage.input_tokens {
        span.record("gen_ai.usage.input_tokens", tokens);
    }
    if let Some(tokens) = usage.usage.output_tokens {
        span.record("gen_ai.usage.output_tokens", tokens);
    }
}

pub struct InferenceRunner<'a> {
    provider: Arc<dyn Provider>,
    model_config: ModelConfig,
    #[cfg(feature = "code-mode")]
    extension_manager: Arc<ExtensionManager>,
    kaji_mode: &'a Mutex<KajiMode>,
    prompt_manager: &'a Mutex<PromptManager>,
    tool_inspection_manager: &'a ToolInspectionManager,
    frontend_instructions: &'a Mutex<Option<String>>,
    idgen: Arc<dyn IdGen>,
    turn_recorder: Option<Arc<TurnRecorder>>,
    replay: bool,
    replay_source: Option<ReplaySource>,
    model_lock: Option<crate::config::ModelLock>,
    cascade_switch: crate::agents::cascade::SessionSwitch,
    /// Resolved at the reply's first call, as the legacy loop does.
    cascade_policy: tokio::sync::OnceCell<Option<crate::agents::cascade::CascadePolicy>>,
    keeps_unattributed_reasoning: bool,
}

/// The agent-visible conversation as the provider sees it: tool requests left
/// unanswered by an earlier turn are dropped, since nothing will answer them now.
fn messages_for_provider(conversation: &Conversation, turn: &[Message]) -> Vec<Message> {
    let answered: std::collections::HashSet<&str> = conversation
        .messages()
        .iter()
        .flat_map(|message| message.get_tool_response_ids())
        .collect();
    let start = conversation.len() - turn.len();
    conversation
        .messages()
        .iter()
        .enumerate()
        .filter(|(_, message)| message.is_agent_visible())
        .map(|(index, message)| {
            let mut message = message.agent_visible_content();
            if index < start {
                message.content.retain(|content| match content {
                    MessageContent::ToolRequest(request) => answered.contains(request.id.as_str()),
                    _ => true,
                });
            }
            message
        })
        .filter(|message| !message.content.is_empty())
        .collect()
}

fn ends_with_provider_turn(messages: &[Message]) -> bool {
    messages.last().is_some_and(|message| {
        matches!(
            effective_role(message),
            EffectiveRole::User | EffectiveRole::Tool
        )
    })
}

impl<'a> InferenceRunner<'a> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        provider: Arc<dyn Provider>,
        model_config: ModelConfig,
        #[cfg(feature = "code-mode")] extension_manager: Arc<ExtensionManager>,
        #[cfg(not(feature = "code-mode"))] _extension_manager: Arc<ExtensionManager>,
        kaji_mode: &'a Mutex<KajiMode>,
        prompt_manager: &'a Mutex<PromptManager>,
        tool_inspection_manager: &'a ToolInspectionManager,
        frontend_instructions: &'a Mutex<Option<String>>,
    ) -> Self {
        Self {
            provider,
            model_config,
            #[cfg(feature = "code-mode")]
            extension_manager,
            kaji_mode,
            prompt_manager,
            tool_inspection_manager,
            frontend_instructions,
            idgen: default_idgen(),
            turn_recorder: None,
            replay: false,
            replay_source: None,
            model_lock: crate::config::ModelLock::of(crate::config::Config::global()),
            cascade_switch: Default::default(),
            cascade_policy: Default::default(),
            keeps_unattributed_reasoning: true,
        }
    }

    /// Whether signed reasoning recorded without provenance may go out:
    /// only while the session never moved to another provider.
    pub fn with_unattributed_reasoning(mut self, keeps: bool) -> Self {
        self.keeps_unattributed_reasoning = keeps;
        self
    }

    pub fn with_cascade_switch(mut self, switch: crate::agents::cascade::SessionSwitch) -> Self {
        self.cascade_switch = switch;
        self
    }

    pub fn with_model_lock(mut self, model_lock: Option<crate::config::ModelLock>) -> Self {
        self.model_lock = model_lock;
        self
    }

    pub fn with_idgen(mut self, idgen: Arc<dyn IdGen>) -> Self {
        self.idgen = idgen;
        self
    }

    pub fn with_turn_recorder(mut self, turn_recorder: Option<Arc<TurnRecorder>>) -> Self {
        self.turn_recorder = turn_recorder;
        self
    }

    /// Le pendant boucle SM de `Agent::is_replay()` : un tour rejoué ne
    /// nourrit ni la mémoire P1 ni le curateur (spec
    /// `docs/superpowers/specs/2026-08-27-event-log-v2-replay-exact-design.md`, S3).
    pub fn with_replay(mut self, replay: bool) -> Self {
        self.replay = replay;
        self
    }

    /// Le journal que le tour rejoué relit. `None` en exécution normale.
    pub fn with_replay_source(mut self, replay_source: Option<ReplaySource>) -> Self {
        self.replay_source = replay_source;
        self
    }

    fn turn_recorder(&self) -> Option<Arc<TurnRecorder>> {
        self.turn_recorder.clone()
    }

    async fn error_outcome(
        &self,
        err: &ProviderError,
        mut effects: Vec<StateEffect>,
        emit: &Emitter,
    ) -> Result<OperationResult> {
        #[cfg(feature = "telemetry")]
        crate::posthog::emit_error(err.telemetry_type(), &err.to_string());
        tracing::Span::current().record("error.type", err.telemetry_type());
        tracing::error!("LLM provider error: {err}");
        if let ProviderError::CreditsExhausted { top_up_url, .. } = err {
            emit.message(crate::agents::reply_parts::credits_exhausted_notification(
                top_up_url.as_deref(),
            ))
            .await;
            return yielded_with(effects);
        }
        let message =
            crate::agents::reply_parts::provider_error_message(self.provider.get_name(), err).await;
        let message = emit.message(message).await;
        effects.push(message.into());
        applied(effects)
    }
}

#[async_trait]
impl Operation for InferenceRunner<'_> {
    fn name(&self) -> &'static str {
        NAME
    }

    async fn cancel(
        &self,
        _session: &Session,
        conversation: &Conversation,
        result: OperationResult,
        emit: &Emitter,
    ) -> Result<OperationResult> {
        let mut answered = conversation
            .messages()
            .iter()
            .flat_map(Message::get_tool_response_ids)
            .map(str::to_string)
            .collect::<std::collections::HashSet<_>>();
        let mut requests = Vec::new();
        let mut request_ids = std::collections::HashSet::new();

        let mut collect = |message: &Message| {
            for content in &message.content {
                match content {
                    MessageContent::ToolRequest(request) => {
                        if request_ids.insert(request.id.clone()) {
                            requests.push(request.clone());
                        }
                    }
                    MessageContent::ToolResponse(response) => {
                        answered.insert(response.id.clone());
                    }
                    _ => {}
                }
            }
        };
        for message in messages_since_kickoff(conversation)? {
            collect(message);
        }
        if let OperationResult::Applied(step) = &result {
            for effect in &step.effects {
                if let StateEffect::AppendMessage(message) = effect {
                    collect(message);
                }
            }
        }

        let mut response = Message::user();
        for request in requests {
            if !answered.contains(&request.id) {
                response.add_tool_response_with_metadata(
                    request.id,
                    Ok(rmcp::model::CallToolResult::error(vec![
                        rmcp::model::ContentBlock::text(CANCELLED_TOOL_RESPONSE),
                    ])),
                    request.metadata.as_ref(),
                );
            }
        }
        if response.get_tool_response_ids().is_empty() {
            return Ok(result);
        }

        let response = emit.message(response).await;
        match result {
            OperationResult::NotApplicable => applied([response.into()]),
            OperationResult::Applied(mut step) => {
                step.effects.push(response.into());
                Ok(OperationResult::Applied(step))
            }
        }
    }

    async fn run_command(
        &self,
        command: &SlashCommand<'_>,
        session: &Session,
        conversation: &Conversation,
        emit: &Emitter,
    ) -> Result<OperationResult> {
        match command.command {
            "status" => self.run_status_command(session, conversation, emit).await,
            "cascade" => {
                let text = crate::agents::cascade::run_command(
                    command.params_str,
                    self.provider.as_ref(),
                    &self.model_config,
                    session,
                    &self.cascade_switch,
                    self.model_lock.as_ref(),
                )
                .await;
                let response = Message::assistant()
                    .with_text(text)
                    .with_visibility(true, false);
                command_reply(response, conversation, emit).await
            }
            "remember" => {
                self.run_remember_command(command.params_str, session, conversation, emit)
                    .await
            }
            _ => not_applicable(),
        }
    }
}

impl InferenceRunner<'_> {
    async fn run_status_command(
        &self,
        session: &Session,
        conversation: &Conversation,
        emit: &Emitter,
    ) -> Result<OperationResult> {
        let context_limit = self
            .provider
            .get_context_limit(&self.model_config)
            .await
            .unwrap_or_else(|_| self.model_config.context_limit());
        let context_tokens = session.usage.total_tokens.unwrap_or(0).max(0) as usize;
        let lifetime_tokens = session.accumulated_usage.total_tokens.unwrap_or(0).max(0) as usize;
        let context_pct = if context_limit > 0 {
            let pct = ((context_tokens as f64 / context_limit as f64) * 100.0).round() as usize;
            format!("{}%", pct.min(100))
        } else {
            "N/A".to_string()
        };
        let response = Message::assistant()
            .with_text(format!(
                "**Session status**\n\n\
                 - Model: {}\n\
                 - Provider: {}\n\
                 - Mode: {}\n\
                 - Tokens (lifetime): {}\n\
                 - Context: {} / {} tokens ({})",
                self.model_config.model_name,
                self.provider.get_name(),
                session.kaji_mode,
                lifetime_tokens,
                context_tokens,
                context_limit,
                context_pct,
            ))
            .with_visibility(true, false);
        command_reply(response, conversation, emit).await
    }

    /// `/remember` writes the note to disk and answers from the command layer,
    /// so the turn never reaches the provider — the same contract as the legacy
    /// loop's handler, curation trigger included.
    async fn run_remember_command(
        &self,
        params_str: &str,
        session: &Session,
        conversation: &Conversation,
        emit: &Emitter,
    ) -> Result<OperationResult> {
        let fact = crate::agents::execute_commands::write_remembered_note(
            params_str,
            &session.id,
            &session.working_dir,
        )?;

        if fact.is_some() {
            crate::kaji::maybe_spawn_curation(
                self.provider.clone(),
                self.provider.get_name().to_string(),
                self.model_config.clone(),
                session.id.clone(),
                session.working_dir.clone(),
            );
        }

        let response = crate::agents::execute_commands::remember_reply(fact.as_ref());
        command_reply(response, conversation, emit).await
    }
}

/// Persist a slash command and its answer as user-visible only, then hand the
/// turn back to the client without ever reaching the provider.
async fn command_reply(
    response: Message,
    conversation: &Conversation,
    emit: &Emitter,
) -> Result<OperationResult> {
    let command_message = messages_since_kickoff(conversation)?
        .first()
        .cloned()
        .ok_or_else(|| anyhow!("slash command conversation has no kickoff message"))?;
    let message_id = command_message
        .id
        .clone()
        .ok_or_else(|| anyhow!("Persisted slash command message has no id"))?;
    emit.message(command_message.with_visibility(true, false))
        .await;
    let response = emit.message(response.with_visibility(true, false)).await;
    yielded_with([
        StateEffect::SetMessageVisibility {
            message_id,
            user_visible: true,
            agent_visible: false,
        },
        response.into(),
    ])
}

#[async_trait]
impl Inference for InferenceRunner<'_> {
    fn applies(&self, conversation: &Conversation) -> bool {
        let Ok(turn) = messages_since_kickoff(conversation) else {
            return false;
        };
        trailing_error(conversation).is_none()
            && ends_with_provider_turn(&messages_for_provider(conversation, turn))
    }

    async fn infer(
        &self,
        session: &Session,
        conversation: &Conversation,
        mut input: InferenceInput,
        emit: &Emitter,
    ) -> Result<OperationResult> {
        let messages = messages_since_kickoff(conversation)?;
        if trailing_error(conversation).is_some() {
            return not_applicable();
        }

        let mut messages_for_provider = messages_for_provider(conversation, messages);
        if !ends_with_provider_turn(&messages_for_provider) {
            return not_applicable();
        }

        let span = inference_span(&session.id);

        async {
            #[cfg(feature = "code-mode")]
            let code_execution_mode = self
                .extension_manager
                .is_extension_enabled(
                    crate::agents::platform_extensions::code_execution::EXTENSION_NAME,
                )
                .await;
            #[cfg(not(feature = "code-mode"))]
            let code_execution_mode = false;

            let kaji_mode = *self.kaji_mode.lock().await;
            // Un tour rejoué assemble sans effet de bord : la rétrogradation
            // SmartApprove réécrit `permission.yaml`, l'environnement de
            // l'utilisateur.
            if kaji_mode == KajiMode::SmartApprove && !self.replay {
                self.tool_inspection_manager
                    .apply_tool_annotations(&input.tools);
            }
            let tools = crate::agents::reply_parts::prepare_inference_tools(
                input.tools,
                code_execution_mode,
            );
            if let Some(frontend_instructions) = self.frontend_instructions.lock().await.clone() {
                input
                    .prompt_parts
                    .push(("frontend".to_string(), frontend_instructions));
            }
            let manifest = crate::replay::manifest::turn_tool_manifest(
                self.turn_recorder().as_ref(),
                self.replay_source.as_ref(),
                ToolManifest {
                    tools,
                    prompt_parts: input.prompt_parts,
                    hints: crate::agents::prompt_manager::hints_block(&session.working_dir),
                    model_config: Some(TurnModelConfig::of(&self.model_config)),
                    kaji_mode: Some(kaji_mode),
                    ..ToolManifest::default()
                },
            )
            .await;
            let kaji_mode = manifest.kaji_mode.unwrap_or(kaji_mode);
            if self.replay {
                *self.kaji_mode.lock().await = kaji_mode;
            }
            let model_config = manifest.model_config_over(&self.model_config);
            let (tools, prompt_parts, hints) =
                (manifest.tools, manifest.prompt_parts, manifest.hints);
            let system_prompt = self
                .prompt_manager
                .lock()
                .await
                .build_system_prompt(prompt_parts, kaji_mode, hints);
            // KAJI : splice recalled inter-session facts (parity with the legacy
            // `prepare_reply_context` path, which reads memory off the repaired
            // conversation — merged user messages change the recall query).
            let mut system_prompt = system_prompt;
            let (fixed_conversation, _) =
                crate::conversation::fix_conversation(conversation.clone());
            if !self.replay {
                crate::kaji::journal_turn(
                    &session.id,
                    &session.working_dir,
                    fixed_conversation.messages(),
                );
            }
            let context_limit = self
                .provider
                .get_context_limit(&model_config)
                .await
                .unwrap_or_else(|_| model_config.context_limit());
            system_prompt = crate::kaji::apply_memory_block(
                system_prompt,
                fixed_conversation.messages(),
                &session.id,
                &session.working_dir,
                context_limit,
                self.turn_recorder().as_ref(),
                self.replay_source.as_ref(),
            )
            .await;
            if !self.replay {
                crate::kaji::maybe_spawn_curation(
                    self.provider.clone(),
                    self.provider.get_name().to_string(),
                    self.model_config.clone(),
                    session.id.clone(),
                    session.working_dir.clone(),
                );
            }
            let (tools, toolshim_tools, system_prompt) =
                crate::agents::reply_parts::prepare_tools_for_provider(
                    tools,
                    system_prompt,
                    &model_config,
                );
            let mut available_tools = tools
                .iter()
                .chain(toolshim_tools.iter())
                .map(|tool| tool.name.as_ref())
                .collect::<Vec<_>>();
            available_tools.sort_unstable();
            available_tools.dedup();
            let available_tools = available_tools.join(", ");
            for message in &mut messages_for_provider {
                for content in &mut message.content {
                    let MessageContent::ToolResponse(response) = content else {
                        continue;
                    };
                    let Some(metadata) = &mut response.metadata else {
                        continue;
                    };
                    if metadata.remove(UNCLAIMED_TOOL_ERROR).is_none() {
                        continue;
                    }
                    let Ok(result) = &mut response.tool_result else {
                        continue;
                    };
                    result.content.push(rmcp::model::ContentBlock::text(format!(
                        "Available tools: [{}].",
                        available_tools
                    )));
                }
            }

            let turn = messages_since_kickoff(conversation)?;
            let turn_start = turn
                .first()
                .and_then(|message| chrono::DateTime::from_timestamp(message.created, 0))
                .map(|timestamp| timestamp.with_timezone(&chrono::Local))
                .unwrap_or_else(chrono::Local::now);
            // Persist a fresh turn-context event only when its bytes changed
            // (e.g. the turn budget ticked); earlier events stay in place.
            let last_turn_context = turn
                .iter()
                .rev()
                .find(|message| message.is_turn_context())
                .map(Message::as_concat_text);
            let turn_context = crate::agents::moim::journaled_turn_context(
                self.turn_recorder().as_ref(),
                self.replay_source.as_ref(),
                crate::agents::moim::turn_context_event(
                    &session.working_dir,
                    Some(context_limit),
                    input.moim_parts,
                    turn_start,
                ),
            )
            .await
            .filter(|event| Some(event.as_concat_text()) != last_turn_context);
            if let Some(event) = &turn_context {
                messages_for_provider.push(event.clone());
            }
            let conversation_for_provider = Conversation::new_unvalidated(messages_for_provider);
            let mut usage_effects: Vec<StateEffect> =
                turn_context.into_iter().map(StateEffect::from).collect();

            let cascade_policy = self
                .cascade_policy
                .get_or_init(|| {
                    crate::agents::cascade::reply_policy(
                        self.provider.as_ref(),
                        &model_config,
                        session,
                        &self.cascade_switch,
                        self.model_lock.as_ref(),
                        self.replay,
                    )
                })
                .await;
            let (record, call_ctx) = next_llm_call(self.turn_recorder().as_ref());
            let routed = crate::agents::cascade::call_route(
                cascade_policy.as_ref(),
                self.replay_source.as_ref(),
                &self.cascade_switch,
                &model_config,
                conversation_for_provider.messages(),
            );
            if let Some(notice) = routed.as_ref().and_then(|call| {
                crate::agents::cascade::escalation_notice(conversation_for_provider.messages(), call)
            }) {
                emit.message(notice).await;
            }
            let stream = crate::agents::reply_parts::stream_routed_response(
                self.provider.clone(),
                routed
                    .as_ref()
                    .map_or_else(|| model_config.clone(), |call| call.model_config.clone()),
                &session.id,
                &system_prompt,
                conversation_for_provider.messages(),
                &tools,
                &toolshim_tools,
                self.idgen.clone(),
                record.as_ref(),
                self.replay_source.as_ref(),
                call_ctx,
                crate::telemetry_metrics::AgentLoop::StateMachine,
                routed.as_ref(),
                self.keeps_unattributed_reasoning,
            )
            .await;

            let mut stream = match stream {
                Ok(stream) => stream,
                Err(err) => {
                    if let Some(notice) =
                        crate::agents::cascade::fall_back(&self.cascade_switch, routed.as_ref(), &err)
                    {
                        emit.message(notice).await;
                        return applied(usage_effects);
                    }
                    return self.error_outcome(&err, usage_effects, emit).await;
                }
            };

            let requested_model = model_config.model_name.clone();
            let inference = self
                .provider
                .fetch_model_info(&requested_model)
                .await
                .ok()
                .and_then(|model_info| model_info.resolved_model)
                .map(|resolved_model| InferenceMetadata {
                    provider: self.provider.get_name().to_string(),
                    requested_model,
                    resolved_model: Some(resolved_model),
                });
            let inference = routed
                .as_ref()
                .map(|call| {
                    crate::agents::cascade::inference(
                        self.provider.get_name(),
                        call,
                        inference.as_ref(),
                    )
                })
                .or(inference);

            let mut accumulator = Conversation::empty();
            let mut tool_request_ids = std::collections::HashSet::new();
            loop {
                tokio::select! {
                    biased;
                    _ = emit.cancelled() => {
                        if let Some(usage) =
                            crate::agents::reply_parts::usage_after_cancel(&mut stream).await
                        {
                            usage_effects.push(StateEffect::RecordUsage(usage));
                        }
                        break;
                    }
                    next = stream.next() => {
                        let Some(result) = next else { break };
                        let (msg_opt, usage_opt) = match result {
                            Ok(chunk) => chunk,
                            Err(err) => {
                                if accumulator.is_empty() {
                                    if let Some(notice) = crate::agents::cascade::fall_back(
                                        &self.cascade_switch,
                                        routed.as_ref(),
                                        &err,
                                    ) {
                                        emit.message(notice).await;
                                        return applied(usage_effects);
                                    }
                                }
                                usage_effects.extend(accumulator.into_iter().map(StateEffect::from));
                                return self.error_outcome(&err, usage_effects, emit).await;
                            }
                        };
                        if let Some(usage) = usage_opt {
                            usage_effects.push(StateEffect::RecordUsage(usage));
                        }
                        if let Some(mut chunk) = msg_opt {
                            if let Some(inference) = &inference {
                                chunk = chunk.with_inference_if_assistant(inference.clone());
                            }
                            chunk.content.retain(|content| match content {
                                MessageContent::ToolRequest(request) => {
                                    tool_request_ids.insert(request.id.clone())
                                }
                                _ => true,
                            });
                            normalize_tool_call_thinking(&mut accumulator, &mut chunk);
                            if chunk.content.is_empty() {
                                if chunk.metadata.output_token_limit_reached {
                                    chunk = emit.message(chunk).await;
                                }
                                accumulator.push(chunk);
                                continue;
                            }
                            let chunk = emit.message(chunk).await;
                            accumulator.push(chunk);
                        }
                    }
                }
            }

            let empty_response = !accumulator
                .iter()
                .any(|message| message.metadata.output_token_limit_reached)
                && accumulator.iter().all(|message| {
                    message.content.iter().all(|content| match content {
                        MessageContent::Text(text) => text.text.trim().is_empty(),
                        MessageContent::Thinking(thinking) => thinking.thinking.trim().is_empty(),
                        _ => false,
                    })
                });
            if empty_response {
                let mut marker = Message::assistant().with_visibility(false, false);
                self.set_message_meta(&mut marker, EMPTY_RESPONSE, serde_json::json!(true));
                usage_effects.push(marker.into());
                return applied(usage_effects);
            }

            let has_recorded_usage = usage_effects
                .iter()
                .any(|effect| matches!(effect, StateEffect::RecordUsage(_)));
            if !has_recorded_usage {
                if let Some(response) = accumulator.last() {
                    // Known imprecision: counts `conversation_for_provider` pre-condense,
                    // while the wire request condense.rs builds inside
                    // `stream_response_from_provider` may have sent fewer bytes —
                    // overstates the estimate for providers reporting no usage.
                    let usage = crate::agents::reply_parts::estimated_usage(
                        routed.as_ref().map_or(self.model_config.model_name.as_str(), |call| call.model()),
                        &system_prompt,
                        conversation_for_provider.messages(),
                        response,
                        &tools,
                    )
                    .await?;
                    usage_effects.push(StateEffect::RecordUsage(usage));
                }
            }

            usage_effects.extend(accumulator.into_iter().map(Into::into));
            applied(usage_effects)
        }
        .instrument(span)
        .await
    }
}
