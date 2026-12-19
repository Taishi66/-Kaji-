//! Compacts conversation history when it is too large for the configured context window.

use std::sync::Arc;

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use tracing_futures::Instrument;

use crate::agents::state_machine::operation::{
    applied, last_effective_role, messages_since_kickoff, not_applicable, trailing_error, yielded,
    yielded_with, Emitter, Operation, OperationResult, SlashCommand, StateEffect,
};
use crate::agents::state_machine::ops_llm::{chat_span, record_chat_usage};
use crate::context_mgmt::{
    compact_messages, compactions_this_turn, CONTEXT_STILL_TOO_LONG, MAX_COMPACTIONS_PER_TURN,
};
use crate::conversation::message::{Message, MessageErrorKind, SystemNotificationType};
use crate::conversation::{Conversation, EffectiveRole};
use crate::providers::base::Provider;
use crate::replay::record::TurnRecorder;
use crate::session::Session;
use kaji_providers::model::ModelConfig;

const COMPACTION_THINKING_TEXT: &str = "kaji is compacting the conversation...";

pub(super) const MAX_CONTEXT_ERROR_COMPACTIONS: usize = 2;

fn compaction_part(
    total_tokens: Option<i32>,
    context_limit: usize,
    threshold: f64,
) -> Option<String> {
    let total_tokens = total_tokens?;
    if total_tokens <= 0 || context_limit == 0 || threshold <= 0.0 || threshold >= 1.0 {
        return None;
    }

    let compaction_at = (context_limit as f64 * threshold) as i32;
    if compaction_at <= 0 || (total_tokens as f64 / compaction_at as f64) < 0.5 {
        return None;
    }

    Some(format!(
        "<compaction>~{}k tokens remaining</compaction>",
        compaction_at.saturating_sub(total_tokens) / 1000
    ))
}

pub struct CompactionOperation {
    provider: Arc<dyn Provider>,
    model_config: ModelConfig,
    context_limit: usize,
    threshold: f64,
    manages_own_context: bool,
    turn_recorder: Option<Arc<TurnRecorder>>,
    replay_source: Option<crate::replay::source::ReplaySource>,
}

impl CompactionOperation {
    pub fn new(
        provider: Arc<dyn Provider>,
        model_config: ModelConfig,
        context_limit: usize,
        threshold: f64,
    ) -> Self {
        let manages_own_context = provider.manages_own_context();
        Self {
            provider,
            model_config,
            context_limit,
            threshold,
            manages_own_context,
            turn_recorder: None,
            replay_source: None,
        }
    }

    pub fn with_turn_recorder(mut self, turn_recorder: Option<Arc<TurnRecorder>>) -> Self {
        self.turn_recorder = turn_recorder;
        self
    }

    pub fn with_replay_source(
        mut self,
        replay_source: Option<crate::replay::source::ReplaySource>,
    ) -> Self {
        self.replay_source = replay_source;
        self
    }

    fn record_compaction(&self, succeeded: bool) {
        if self.replay_source.is_none() {
            crate::telemetry_metrics::record_compaction(
                crate::telemetry_metrics::AgentLoop::StateMachine,
                succeeded,
            );
        }
    }

    fn over_threshold(&self, tokens: usize) -> bool {
        if self.threshold <= 0.0 || self.threshold >= 1.0 {
            return false;
        }
        (tokens as f64 / self.context_limit as f64) > self.threshold
    }

    async fn command_error(
        conversation: &Conversation,
        message: String,
        emit: &Emitter,
    ) -> Result<OperationResult> {
        let command = messages_since_kickoff(conversation)?
            .first()
            .cloned()
            .ok_or_else(|| anyhow!("compact command conversation has no kickoff message"))?;
        let message_id = command
            .id
            .clone()
            .ok_or_else(|| anyhow!("Persisted slash command message has no id"))?;
        let command = command.with_visibility(true, false);
        let response = Message::assistant()
            .with_text(message)
            .with_visibility(true, false);
        emit.message(command).await;
        let response = emit.message(response).await;
        yielded_with([
            StateEffect::SetMessageVisibility {
                message_id,
                user_visible: true,
                agent_visible: false,
            },
            response.into(),
        ])
    }

    async fn clear(conversation: &Conversation, emit: &Emitter) -> Result<OperationResult> {
        let command = messages_since_kickoff(conversation)?
            .first()
            .cloned()
            .ok_or_else(|| anyhow!("clear command conversation has no kickoff message"))?
            .with_visibility(true, false);
        let response = Message::assistant()
            .with_text("Conversation cleared")
            .with_visibility(true, false);
        let command = emit.message(command).await;
        let response = emit.message(response).await;
        yielded_with([
            Conversation::default().into(),
            command.into(),
            response.into(),
        ])
    }
}

#[async_trait]
impl Operation for CompactionOperation {
    fn name(&self) -> &'static str {
        "compaction"
    }

    async fn run_command(
        &self,
        command: &SlashCommand<'_>,
        session: &Session,
        conversation: &Conversation,
        emit: &Emitter,
    ) -> Result<OperationResult> {
        match command.command {
            "clear" => return Self::clear(conversation, emit).await,
            "compact" => {}
            _ => return not_applicable(),
        }

        let span = chat_span(
            self.provider.as_ref(),
            &self.model_config,
            &session.id,
            "compaction",
        );
        let result = match compact_messages(
            self.provider.as_ref(),
            &self.model_config,
            &session.id,
            conversation,
            true,
            self.turn_recorder.as_ref(),
            self.replay_source.as_ref(),
        )
        .instrument(span.clone())
        .await
        {
            Ok(result) => {
                self.record_compaction(true);
                result
            }
            Err(error) => {
                self.record_compaction(false);
                span.record("error.type", "compaction_error");
                return Self::command_error(conversation, error.to_string(), emit).await;
            }
        };
        let compacted = result.conversation;
        let usage = result.usage;
        record_chat_usage(&span, &usage);

        let command = messages_since_kickoff(conversation)?
            .first()
            .cloned()
            .ok_or_else(|| anyhow!("compact command conversation has no kickoff message"))?
            .with_visibility(true, false);
        let response = Message::assistant()
            .with_text("Compaction complete")
            .with_visibility(true, false);
        emit.message(command).await;
        let response = emit.message(response).await;
        yielded_with([
            StateEffect::ReplaceConversation {
                conversation: compacted,
                usage: Some(usage),
            },
            response.into(),
        ])
    }

    async fn moim_parts(
        &self,
        session: &Session,
        _conversation: &Conversation,
    ) -> Result<Vec<String>> {
        if self.manages_own_context {
            return Ok(Vec::new());
        }
        Ok(compaction_part(
            session.usage.total_tokens,
            self.context_limit,
            self.threshold,
        )
        .into_iter()
        .collect())
    }

    async fn run(
        &self,
        session: &Session,
        conversation: &Conversation,
        emit: &Emitter,
    ) -> Result<OperationResult> {
        if self.manages_own_context {
            return not_applicable();
        }

        let messages = messages_since_kickoff(conversation)?;
        let reactive_context_error = matches!(
            trailing_error(conversation),
            Some(MessageErrorKind::ContextLengthExceeded)
        );

        if reactive_context_error {
            if compactions_this_turn(conversation.messages()) >= MAX_COMPACTIONS_PER_TURN {
                emit.message(Message::assistant().with_system_notification(
                    SystemNotificationType::InlineMessage,
                    CONTEXT_STILL_TOO_LONG,
                ))
                .await;
                return yielded();
            }
            let context_errors = messages
                .iter()
                .filter(|message| {
                    message.error_kind() == Some(MessageErrorKind::ContextLengthExceeded)
                        && !message.is_agent_visible()
                })
                .count();
            if context_errors > MAX_CONTEXT_ERROR_COMPACTIONS {
                return not_applicable();
            }
        } else {
            if last_effective_role(messages)? != EffectiveRole::User {
                return not_applicable();
            }
            let over_threshold = matches!(
                session.usage.total_tokens,
                Some(tokens) if tokens > 0 && self.over_threshold(tokens as usize)
            );
            if !crate::replay::source::condense_decision(
                self.replay_source.as_ref(),
                over_threshold,
            ) {
                return not_applicable();
            }
        }

        let conversation_with_hidden_error;
        let conversation = if reactive_context_error {
            let mut messages = conversation.messages().to_vec();
            let Some(last) = messages.last_mut() else {
                return not_applicable();
            };
            last.metadata.agent_visible = false;
            conversation_with_hidden_error = Conversation::new_unvalidated(messages);
            &conversation_with_hidden_error
        } else {
            conversation
        };

        // Only the threshold decision is journaled: the reactive branch follows
        // a provider error the log already replays, so a replay reaches it on
        // its own. Parity with `Agent::reply_impl`, which journals the same one.
        crate::replay::record::record_condense_triggered(
            self.turn_recorder.as_ref(),
            (!reactive_context_error).then_some("auto_compact_threshold"),
        )
        .await;

        let threshold_percentage = (self.threshold * 100.0) as u32;
        emit.message(Message::assistant().with_system_notification(
            SystemNotificationType::InlineMessage,
            format!(
                "Exceeded auto-compact threshold of {threshold_percentage}%. \
                     Performing auto-compaction..."
            ),
        ))
        .await;
        emit.message(Message::assistant().with_system_notification(
            SystemNotificationType::ThinkingMessage,
            COMPACTION_THINKING_TEXT,
        ))
        .await;

        let span = chat_span(
            self.provider.as_ref(),
            &self.model_config,
            &session.id,
            "compaction",
        );
        match compact_messages(
            self.provider.as_ref(),
            &self.model_config,
            &session.id,
            conversation,
            false,
            self.turn_recorder.as_ref(),
            self.replay_source.as_ref(),
        )
        .instrument(span.clone())
        .await
        {
            Ok(result) => {
                self.record_compaction(true);
                let compacted = result.conversation;
                let usage = result.usage;
                record_chat_usage(&span, &usage);
                emit.message(Message::assistant().with_system_notification(
                    SystemNotificationType::InlineMessage,
                    "Compaction complete",
                ))
                .await;
                applied([StateEffect::ReplaceConversation {
                    conversation: compacted,
                    usage: Some(usage),
                }])
            }
            Err(e) => {
                self.record_compaction(false);
                span.record("error.type", "compaction_error");
                emit.message(Message::assistant().with_text(format!(
                    "Ran into this error trying to compact: {e}.\n\n\
                     Please try again or create a new session"
                )))
                .await;
                yielded()
            }
        }
    }
}
