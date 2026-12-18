use anyhow::{anyhow, Result};
use async_trait::async_trait;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::agents::state_machine::ops_recipe::is_final_output_nudge;
use crate::agents::state_machine::ops_retry::is_empty_response_retry;
use crate::agents::AgentEvent;
use crate::conversation::message::{Message, MessageContent, MessageErrorKind};
use crate::conversation::{effective_role, Conversation, EffectiveRole};
use crate::providers::base::ProviderUsage;
use crate::recipe::Recipe;
use crate::replay::idgen::IdGen;
use crate::session::{ExtensionData, Session};
use rmcp::model::Tool;

pub type OperationFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub struct SlashCommand<'a> {
    pub command: &'a str,
    pub params_str: &'a str,
}

pub fn messages_since_kickoff(conversation: &Conversation) -> Result<&[Message]> {
    let messages = conversation.messages();
    let start = messages
        .iter()
        .rposition(|message| {
            message.role == rmcp::model::Role::User
                && message.is_user_visible()
                && !message.is_tool_response()
        })
        .ok_or_else(|| anyhow!("state machine conversation has no kickoff message"))?;
    Ok(&messages[start..])
}

/// The messages of the autonomous run under way, from the user message that
/// started it. Steers and final-output nudges join a run already under way and
/// do not start one: the turn budget spans the whole run, as in the legacy loop.
pub fn messages_since_run_start(conversation: &Conversation) -> Result<&[Message]> {
    let since_kickoff = messages_since_kickoff(conversation)?;
    let messages = conversation.messages();
    let start = messages
        .iter()
        .rposition(|message| {
            message.role == rmcp::model::Role::User
                && message.is_user_visible()
                && !message.is_tool_response()
                && !message.metadata.steer
                && !is_final_output_nudge(message)
        })
        .unwrap_or(messages.len() - since_kickoff.len());
    Ok(&messages[start..])
}

pub fn trailing_error(conversation: &Conversation) -> Option<MessageErrorKind> {
    conversation.last().and_then(Message::error_kind)
}

pub fn last_effective_role(messages: &[Message]) -> Result<EffectiveRole> {
    messages
        .last()
        .map(effective_role)
        .ok_or_else(|| anyhow!("cannot determine the role of an empty conversation"))
}

pub fn assistant_turn_count(messages: &[Message]) -> u32 {
    let mut turns = 0;
    let mut in_assistant_block = false;
    let mut retried = false;
    for message in messages.iter().rev() {
        if message.role == rmcp::model::Role::Assistant {
            if !in_assistant_block {
                if !retried {
                    turns += 1;
                }
                in_assistant_block = true;
            }
        } else {
            in_assistant_block = false;
            retried = is_empty_response_retry(message);
        }
    }
    turns
}

pub fn ends_turn(messages: &[Message]) -> bool {
    messages.last().is_some_and(|last| {
        last.role == rmcp::model::Role::Assistant
            && last.error_kind().is_none()
            && !last.content.iter().any(|content| {
                matches!(
                    content,
                    MessageContent::ToolRequest(_)
                        | MessageContent::FrontendToolRequest(_)
                        | MessageContent::ActionRequired(_)
                )
            })
    })
}

#[async_trait]
pub trait Operation: Send + Sync {
    fn name(&self) -> &'static str;

    /// Note on a message something this operation did, so that a pipeline rebuilt
    /// from the persisted conversation reaches the same conclusion. Notes record
    /// past actions only — anything an operation would have to compute again does
    /// not belong here.
    fn set_message_meta(&self, message: &mut Message, key: &str, value: serde_json::Value) {
        message.metadata.set_operation_note(self.name(), key, value);
    }

    fn message_meta<'a>(&self, message: &'a Message, key: &str) -> Option<&'a serde_json::Value> {
        message.metadata.operation_note(self.name(), key)
    }

    async fn cancel(
        &self,
        _session: &Session,
        _conversation: &Conversation,
        result: OperationResult,
        _emit: &Emitter,
    ) -> Result<OperationResult> {
        Ok(result)
    }

    async fn run_command(
        &self,
        _command: &SlashCommand<'_>,
        _session: &Session,
        _conversation: &Conversation,
        _emit: &Emitter,
    ) -> Result<OperationResult> {
        not_applicable()
    }

    async fn inference_tools(&self, _session: &Session) -> Result<Vec<Tool>> {
        Ok(Vec::new())
    }

    async fn prompt_parts(
        &self,
        _session: &Session,
        _conversation: &Conversation,
    ) -> Result<Vec<(String, String)>> {
        Ok(Vec::new())
    }

    async fn moim_parts(
        &self,
        _session: &Session,
        _conversation: &Conversation,
    ) -> Result<Vec<String>> {
        Ok(Vec::new())
    }

    async fn run(
        &self,
        _session: &Session,
        _conversation: &Conversation,
        _emit: &Emitter,
    ) -> Result<OperationResult> {
        not_applicable()
    }
}

#[derive(Default)]
pub struct InferenceInput {
    pub tools: Vec<Tool>,
    pub prompt_parts: Vec<(String, String)>,
    pub moim_parts: Vec<String>,
}

#[async_trait]
pub trait Inference: Operation {
    /// Whether the next step would reach the provider. The machine asks before
    /// firing the hooks that mark the start of a turn.
    fn applies(&self, conversation: &Conversation) -> bool;

    async fn infer(
        &self,
        session: &Session,
        conversation: &Conversation,
        input: InferenceInput,
        emit: &Emitter,
    ) -> Result<OperationResult>;
}

pub struct StepResult {
    pub effects: Vec<StateEffect>,
    pub yield_to_client: bool,
}

impl StepResult {
    pub(super) fn ensure_message_ids(&mut self, idgen: &Arc<dyn IdGen>) {
        for effect in &mut self.effects {
            effect.ensure_message_ids(idgen);
        }
    }
}

pub enum OperationResult {
    NotApplicable,
    Applied(StepResult),
}

pub fn not_applicable() -> Result<OperationResult> {
    Ok(OperationResult::NotApplicable)
}

pub fn applied(effects: impl IntoIterator<Item = StateEffect>) -> Result<OperationResult> {
    Ok(OperationResult::Applied(StepResult {
        effects: effects.into_iter().collect(),
        yield_to_client: false,
    }))
}

pub fn yielded() -> Result<OperationResult> {
    Ok(OperationResult::Applied(StepResult {
        effects: Vec::new(),
        yield_to_client: true,
    }))
}

pub fn yielded_with(effects: impl IntoIterator<Item = StateEffect>) -> Result<OperationResult> {
    Ok(OperationResult::Applied(StepResult {
        effects: effects.into_iter().collect(),
        yield_to_client: true,
    }))
}

pub enum StateEffect {
    AppendMessage(Message),
    ReplaceConversation {
        conversation: Conversation,
        usage: Option<ProviderUsage>,
    },
    PatchToolRequestMeta {
        tool_call_id: String,
        patch: serde_json::Value,
    },
    SetMessageVisibility {
        message_id: String,
        user_visible: bool,
        agent_visible: bool,
    },
    SetRecipe(Box<Option<Recipe>>),
    SetExtensionData(ExtensionData),
    RecordUsage(ProviderUsage),
}

impl StateEffect {
    pub(super) fn ensure_message_ids(&mut self, idgen: &Arc<dyn IdGen>) {
        let messages = match self {
            StateEffect::AppendMessage(message) => std::slice::from_mut(message),
            StateEffect::ReplaceConversation { conversation, .. } => {
                conversation.messages_mut().as_mut_slice()
            }
            _ => return,
        };
        for message in messages {
            if message.id.is_none() {
                message.id = Some(idgen.next_message_id());
            }
        }
    }
}

impl From<Message> for StateEffect {
    fn from(message: Message) -> Self {
        StateEffect::AppendMessage(message)
    }
}

impl From<Conversation> for StateEffect {
    fn from(conversation: Conversation) -> Self {
        StateEffect::ReplaceConversation {
            conversation,
            usage: None,
        }
    }
}

pub struct Emitter {
    tx: mpsc::Sender<AgentEvent>,
    cancel: CancellationToken,
    idgen: Arc<dyn IdGen>,
    await_receipt: bool,
}

impl Emitter {
    pub fn new(
        tx: mpsc::Sender<AgentEvent>,
        cancel: CancellationToken,
        idgen: Arc<dyn IdGen>,
    ) -> Self {
        Self {
            tx,
            cancel,
            idgen,
            await_receipt: false,
        }
    }

    /// An emitter whose `emit` returns only once the receiver has taken the
    /// event: the channel holds a single event, so a free slot is the receipt.
    pub(crate) fn awaiting_receipt(
        cancel: CancellationToken,
        idgen: Arc<dyn IdGen>,
    ) -> (Self, mpsc::Receiver<AgentEvent>) {
        let (tx, rx) = mpsc::channel(1);
        let emitter = Self {
            await_receipt: true,
            ..Self::new(tx, cancel, idgen)
        };
        (emitter, rx)
    }

    pub async fn emit(&self, event: AgentEvent) {
        if self.tx.send(event).await.is_ok() && self.await_receipt {
            let _ = self.tx.reserve().await;
        }
    }

    /// Nomme le message avec l'`IdGen` du tour, comme
    /// `StateEffect::ensure_message_ids` : un UUID libre ici rendrait deux
    /// rejeux d'un même journal différents (`crate::replay::idgen`).
    pub async fn message(&self, message: Message) -> Message {
        let message = match message.id {
            Some(_) => message,
            None => message.with_id(self.idgen.next_message_id()),
        };
        self.emit(AgentEvent::Message(message.clone())).await;
        message
    }

    pub fn cancel_token(&self) -> &CancellationToken {
        &self.cancel
    }

    pub async fn cancelled(&self) {
        self.cancel.cancelled().await
    }
}
