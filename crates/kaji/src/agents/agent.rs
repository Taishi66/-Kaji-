use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{anyhow, Context, Result};
use futures::stream::BoxStream;
use futures::{stream, FutureExt, StreamExt, TryStreamExt};
use tracing_futures::Instrument;

use super::container::Container;
use super::final_output_tool::FinalOutputTool;
use super::gen_ai_telemetry;
use super::mcp_client::{KajiMcpHostInfo, SubagentTaskSnapshot};
use super::platform_extensions::developer::process::{ProcessOutput, ProcessSnapshot};
use super::tool_confirmation_router::ToolConfirmationRouter;
use super::tool_execution::{
    interrupted_tool_result, tool_results_cut_off, tool_stream, ToolCallResult, ToolStream,
    ToolStreamItem, CHAT_MODE_TOOL_SKIPPED_RESPONSE, DECLINED_RESPONSE,
};
use crate::action_required_manager::ElicitationOutcome;
use crate::agents::extension::{ExtensionConfig, ExtensionResult, ToolInfo};
use crate::agents::extension_manager::{
    get_parameter_names, names_an_offered_tool, unknown_tool_error, ExtensionManager,
    ExtensionManagerCapabilities, UNKNOWN_TOOL_ERROR_CLASS,
};
use crate::agents::final_output_tool::{FINAL_OUTPUT_CONTINUATION_MESSAGE, FINAL_OUTPUT_TOOL_NAME};
use crate::agents::platform_extensions::developer::sandbox::inspector::{
    sandbox_refusal_of, SandboxInspector,
};
use crate::agents::platform_extensions::MANAGE_EXTENSIONS_TOOL_NAME_COMPLETE;
use crate::agents::prompt_manager::PromptManager;
use crate::agents::reply_parts::named_by;
use crate::agents::retry::{RetryManager, RetryResult};
use crate::agents::state_machine::{
    event_stream, BangShellOperation, CompactionOperation, DoctorOperation, ExitOnErrorOperation,
    InferenceRunner, MaxTurnsOperation, Operation, ParentModeOperation, ProjectOperation,
    RecipeOperation, RepetitionOperation, RetryOperation, SkillOperation, SlashCommandOperation,
    StateMachine, SteerOperation, SteerQueue, Step, StopHookOperation, ToolApprovalOperation,
    ToolExecutionOperation, ToolPairCompactionOperation, UnknownToolOperation, MAX_TURNS_MESSAGE,
};
use crate::agents::types::{
    FrontendTool, SessionConfig, SharedProvider, ToolResultReceiver,
    DEFAULT_ON_FAILURE_TIMEOUT_SECONDS, DEFAULT_RETRY_TIMEOUT_SECONDS,
};
use crate::checkpoint::{CheckpointId, CheckpointStore};
use crate::config::extensions::name_to_key;
use crate::config::permission::PermissionManager;
use crate::config::{get_enabled_extensions, Config, KajiMode};
use crate::context_mgmt::{
    check_if_compaction_needed, compact_messages, DEFAULT_COMPACTION_THRESHOLD,
};
use crate::conversation::message::{
    ActionRequiredData, InferenceMetadata, Message, MessageContent, MessageUsage, ProviderMetadata,
    SystemNotificationType, ToolRequest,
};
use crate::conversation::{
    debug_conversation_fix, fix_conversation, merge_consecutive_messages_for_request, Conversation,
};
use crate::mcp_utils::ToolResult;
use crate::permission::permission_inspector::PermissionInspector;
use crate::permission::permission_judge::PermissionCheckResult;
use crate::permission::PermissionConfirmation;
use crate::providers::base::{PermissionRouting, Provider};
use crate::recipe::{Author, Recipe, Response, Settings};
use crate::replay::idgen::{default_idgen, IdGen};
use crate::replay::mode::ReplayMode;
use crate::replay::record::{next_llm_call, TurnRecorder};
use crate::replay::source::ReplaySource;
use crate::scheduler_trait::SchedulerTrait;
use crate::security::adversary_inspector::AdversaryInspector;
use crate::security::egress_inspector::EgressInspector;
use crate::security::security_inspector::SecurityInspector;
use crate::session::extension_data::{EnabledExtensionsState, ExtensionState};
use crate::session::{Session, SessionManager, SessionNameUpdate};
use crate::tool_inspection::ToolInspectionManager;
use crate::tool_monitor::RepetitionInspector;
use crate::utils::is_token_cancelled;
use kaji_providers::conversation::token_usage::{ProviderUsage, Usage};
use kaji_providers::errors::ProviderError;
use kaji_providers::thinking::ThinkingEffort;
use regex::Regex;
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ContentBlock, ElicitationAction, ErrorCode, ErrorData,
    GetPromptResult, Prompt, ServerNotification, Tool,
};
use serde_json::Value;
use tokio::sync::{mpsc, Mutex};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, instrument, warn};

pub(crate) const DEFAULT_MAX_TURNS: u32 = 1000;
const DEFAULT_STOP_HOOK_BLOCK_CAP: u32 = 8;
const COMPACTION_PROGRESS_TEXT: &str = "kaji is compacting the conversation...";
const MAX_EMPTY_TURN_RETRIES: u32 = 3;
const EMPTY_TURN_MESSAGE: &str =
    "The model returned an empty response. Please resend your message to continue.";
const DEFAULT_FRONTEND_INSTRUCTIONS: &str = "The following tools are provided directly by the frontend and will be executed by the frontend when called.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolCategory {
    Shell,
    Read,
    Write,
    Other,
}

fn categorize_tool(tool_name: &str) -> ToolCategory {
    let local = tool_name.rsplit("__").next().unwrap_or(tool_name);
    match local {
        "shell" | "bash" | "exec" | "run" => ToolCategory::Shell,
        "read" | "view" | "cat" | "read_file" => ToolCategory::Read,
        "write" | "edit" | "patch" | "write_file" | "edit_file" => ToolCategory::Write,
        _ => ToolCategory::Other,
    }
}

fn extract_string_arg(input: &Value, keys: &[&str]) -> Option<String> {
    let obj = input.as_object()?;
    for k in keys {
        if let Some(s) = obj.get(*k).and_then(|v| v.as_str()) {
            if !s.is_empty() {
                return Some(s.to_string());
            }
        }
    }
    None
}

pub(crate) fn stop_hook_denial_context_message(plugin: &str, reason: &str) -> Message {
    let nudge = format!(
        "Stop hook `{plugin}` blocked ending this turn:

{reason}

Address this policy hook denial before trying to stop again."
    );
    Message::user()
        .with_text(nudge)
        .with_visibility(false, true)
}

pub(crate) fn stop_hook_denial_notification(plugin: &str) -> Message {
    Message::assistant().with_system_notification(
        SystemNotificationType::InlineMessage,
        format!("Stop hook `{plugin}` blocked ending this turn."),
    )
}

pub(crate) fn stop_hook_block_cap_warning(plugin: &str, cap: u32) -> Message {
    Message::assistant().with_system_notification(
        SystemNotificationType::InlineMessage,
        format!(
            "Stop hook `{plugin}` blocked the turn from ending more than {cap} consecutive times — overriding and ending turn to avoid an infinite loop. Set KAJI_STOP_HOOK_BLOCK_CAP to raise this limit."
        ),
    )
}

/// Context needed for the reply function
pub struct ReplyContext {
    pub conversation: Conversation,
    pub tools: Vec<Tool>,
    pub toolshim_tools: Vec<Tool>,
    pub system_prompt: String,
    pub tool_call_cut_off: usize,
    pub model_config: kaji_providers::model::ModelConfig,
}

pub struct ToolCategorizeResult {
    pub frontend_requests: Vec<ToolRequest>,
    pub remaining_requests: Vec<ToolRequest>,
    pub filtered_response: Message,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ExtensionLoadResult {
    pub name: String,
    pub success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Debug)]
pub enum KajiPlatform {
    KajiDesktop,
    KajiCli,
}

impl fmt::Display for KajiPlatform {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            KajiPlatform::KajiCli => write!(f, "kaji-cli"),
            KajiPlatform::KajiDesktop => write!(f, "kaji-desktop"),
        }
    }
}

#[derive(Clone)]
pub struct AgentConfig {
    pub session_manager: Arc<SessionManager>,
    pub permission_manager: Arc<PermissionManager>,
    pub scheduler_service: Option<Arc<dyn SchedulerTrait>>,
    pub kaji_mode: KajiMode,
    pub disable_session_naming: bool,
    pub kaji_platform: KajiPlatform,
    pub mcp_host_info: Option<KajiMcpHostInfo>,
    pub session_name_update_tx: Option<mpsc::UnboundedSender<SessionNameUpdate>>,
    pub use_login_shell_path: Option<bool>,
    pub mode_lock: Option<crate::config::ModeLock>,
    pub model_lock: Option<crate::config::ModelLock>,
}

impl AgentConfig {
    pub fn new(
        session_manager: Arc<SessionManager>,
        permission_manager: Arc<PermissionManager>,
        scheduler_service: Option<Arc<dyn SchedulerTrait>>,
        kaji_mode: KajiMode,
        disable_session_naming: bool,
        kaji_platform: KajiPlatform,
    ) -> Self {
        Self {
            session_manager,
            permission_manager,
            scheduler_service,
            kaji_mode,
            disable_session_naming,
            kaji_platform,
            mcp_host_info: None,
            session_name_update_tx: None,
            use_login_shell_path: None,
            mode_lock: crate::config::ModeLock::of(Config::global()),
            model_lock: crate::config::ModelLock::of(Config::global()),
        }
    }

    pub fn with_model_lock(mut self, model_lock: Option<crate::config::ModelLock>) -> Self {
        self.model_lock = model_lock;
        self
    }

    pub fn with_mode_lock(mut self, mode_lock: Option<crate::config::ModeLock>) -> Self {
        self.mode_lock = mode_lock;
        self
    }

    /// The mode an agent of this configuration may run under when asked for
    /// `mode`: never more permissive than the team's locked mode.
    pub fn allowed_mode(&self, mode: KajiMode) -> KajiMode {
        match &self.mode_lock {
            Some(lock) => lock.allowed(mode),
            None => mode,
        }
    }

    pub fn with_mcp_host_info(mut self, mcp_host_info: Option<KajiMcpHostInfo>) -> Self {
        self.mcp_host_info = mcp_host_info;
        self
    }

    pub fn with_session_name_update_tx(
        mut self,
        tx: Option<mpsc::UnboundedSender<SessionNameUpdate>>,
    ) -> Self {
        self.session_name_update_tx = tx;
        self
    }

    pub fn with_use_login_shell_path(mut self, use_login_shell_path: bool) -> Self {
        self.use_login_shell_path = Some(use_login_shell_path);
        self
    }

    fn resolve_use_login_shell_path(&self) -> bool {
        resolve_use_login_shell_path(self.use_login_shell_path, &self.kaji_platform)
    }
}

fn resolve_use_login_shell_path(explicit: Option<bool>, platform: &KajiPlatform) -> bool {
    explicit.unwrap_or(matches!(platform, KajiPlatform::KajiDesktop))
}

/// The main kaji Agent
pub struct Agent {
    pub(super) provider: SharedProvider,
    pub config: AgentConfig,
    pub(super) current_kaji_mode: Mutex<KajiMode>,
    /// The mode this agent was set to; `current_kaji_mode` is it, tightened
    /// to the parent's current mode when the agent is a delegated one.
    own_kaji_mode: Mutex<KajiMode>,
    pub(crate) cascade_switch: crate::agents::cascade::SessionSwitch,
    /// Shown at the start of the next reply: the session resumed on another
    /// model than the one it was saved on.
    session_notice: std::sync::Mutex<Option<Message>>,

    pub extension_manager: Arc<ExtensionManager>,
    pub(super) final_output_tool: Arc<Mutex<Option<FinalOutputTool>>>,
    pub(super) frontend_extensions: Mutex<HashMap<String, ExtensionConfig>>,
    pub(super) frontend_tools: Mutex<HashMap<String, FrontendTool>>,
    pub(super) frontend_instructions: Mutex<Option<String>>,
    pub(super) prompt_manager: Mutex<PromptManager>,
    pub tool_confirmation_router: ToolConfirmationRouter,
    pub(super) tool_result_tx: mpsc::Sender<(String, ToolResult<CallToolResult>)>,
    pub(super) tool_result_rx: ToolResultReceiver,

    pub(super) retry_manager: RetryManager,
    _session_lifetime: crate::telemetry_metrics::SessionLifetime,
    pub(super) idgen: Arc<dyn IdGen>,
    pub(super) tool_inspection_manager: ToolInspectionManager,
    pub(super) hook_manager: crate::hooks::HookManager,
    #[cfg(test)]
    pub(super) stop_hook_block_cap_override: Option<u32>,
    container: Mutex<Option<Container>>,
    pub(super) goal: Mutex<Option<String>>,
    pub(super) grind: Mutex<Option<String>>,
    steer_queues: Mutex<HashMap<String, SteerQueue>>,
    /// `turn_seq` of the most recently started turn, for the append-only
    /// event log (`docs/superpowers/specs/2026-08-12-event-log-design.md`).
    /// Set once per `reply()` call, read by `handle_confirmation` to tag
    /// `approval` events with the turn they belong to.
    current_turn_seq: std::sync::atomic::AtomicI64,
    /// Session id of the most recently started turn — best-effort context
    /// for `handle_confirmation`, which has no `session_id` parameter of its
    /// own. Correct as long as this `Agent` serves one session at a time
    /// (true for its current callers); a future multi-session-per-`Agent`
    /// caller could race this alongside `current_turn_seq`.
    current_session_id: Mutex<Option<String>>,
    /// Capture v2 du tour courant (`llm_request`/`llm_response`), créée par
    /// `reply()` avec le `turn_seq` du tour et `None` quand le journal est
    /// indisponible. Les deux boucles la lisent via `turn_recorder()` : le
    /// compteur `call_idx` vit ici, pas dans les fichiers de boucle
    /// (`docs/superpowers/specs/2026-08-27-event-log-v2-replay-exact-design.md`).
    current_turn_recorder: std::sync::Mutex<Option<Arc<TurnRecorder>>>,
    /// Checkpoint store for automatic pre-turn snapshots
    /// (`docs/superpowers/specs/2026-08-12-checkpoints-design.md`). `None`
    /// when checkpointing isn't wired up for this `Agent` — most unit-test
    /// call sites (and any caller with no real project directory to
    /// snapshot) construct an `Agent` without one, and `reply()` treats that
    /// as "checkpointing disabled", not an error. Production callers wire
    /// this via `wire_checkpoint_store`, called once the session (and
    /// therefore its `working_dir`) is known — see that method's doc
    /// comment for why this can't happen inside `with_config` itself.
    checkpoint_store: Option<Arc<CheckpointStore>>,
    /// Why `wire_checkpoint_store` refused to wire a store, when it did.
    /// `None` covers both "checkpointing works" and "nothing tried to wire
    /// it" — the TUI only surfaces a reason it actually has.
    checkpoint_disabled_reason: Option<&'static str>,
    /// Mode replay du tour courant, `None` en exécution normale. Sa seule
    /// présence rend l'enveloppe et les deux boucles hermétiques : rien
    /// n'est journalisé, capturé, ingéré en mémoire P1, facturé ni
    /// snapshotté (`is_replay`, spec
    /// `docs/superpowers/specs/2026-08-27-event-log-v2-replay-exact-design.md`, S3).
    replay_mode: Option<ReplayMode>,
    /// Le journal que le tour rejoué relit, ouvert sur le tour courant.
    /// `replay_mode` interdit d'écrire, `replay_source` dit quoi servir :
    /// résultats d'outils, bloc mémoire, horloge, compaction, approbations.
    replay_source: Option<ReplaySource>,
    /// Test-only override of the directory `checkpoint_project` resolves —
    /// lets tests inject a project path without a real session lookup or
    /// mutating the real process `current_dir` (unsafe to do per-test under
    /// a shared test binary). See `checkpoint_project`.
    #[cfg(test)]
    checkpoint_project_override: Option<PathBuf>,
}

#[derive(Clone, Debug)]
pub enum AgentEvent {
    Message(Message),
    Usage(crate::providers::base::ProviderUsage),
    MessageUsage {
        message_id: Option<String>,
        usage: MessageUsage,
    },
    McpNotification((String, ServerNotification)),
    HistoryReplaced(Conversation),
}

/// L'`IdGen` du tour plutôt qu'un UUID libre : c'est ici que passent les
/// messages qu'aucune boucle n'a nommés (réponses d'outils, notifications), et
/// un id tiré du hasard à ce point rendrait deux rejeux du même journal
/// différents (`crate::replay::idgen`).
fn ensure_message_event_id(event: AgentEvent, idgen: &Arc<dyn IdGen>) -> AgentEvent {
    match event {
        AgentEvent::Message(message) if message.id.is_none() => {
            AgentEvent::Message(message.with_id(idgen.next_message_id()))
        }
        other => other,
    }
}

/// Le message qui a ouvert le tour, rendu une seconde fois par la boucle. Les
/// deux boucles réémettent le message de commande sur le chemin des
/// slash-commands (`reply_impl` en legacy, `Emitter::message` côté machine à
/// états) alors que l'enveloppe l'a déjà journalisé : sans ce contrôle le
/// journal porterait deux lignes `message` pour un seul message user.
fn is_opening_message(event: &AgentEvent, opening_message_id: Option<&str>) -> bool {
    match (event, opening_message_id) {
        (AgentEvent::Message(message), Some(id)) => message.id.as_deref() == Some(id),
        _ => false,
    }
}

/// `kind` column for a `session_events` row logging this event — see the
/// `kind` enum in `docs/superpowers/specs/2026-08-12-event-log-design.md`.
fn agent_event_kind(event: &AgentEvent) -> &'static str {
    match event {
        AgentEvent::Message(_) => "message",
        AgentEvent::Usage(_) => "usage",
        AgentEvent::MessageUsage { .. } => "message_usage",
        AgentEvent::McpNotification(_) => "mcp_notification",
        AgentEvent::HistoryReplaced(_) => "history_replaced",
    }
}

/// `payload_json` column for a `session_events` row logging this event.
fn agent_event_payload(event: &AgentEvent) -> String {
    match event {
        AgentEvent::Message(message) => serialize_event_payload(message),
        AgentEvent::Usage(usage) => serialize_event_payload(usage),
        AgentEvent::MessageUsage { message_id, usage } => {
            serialize_event_payload(&serde_json::json!({
                "message_id": message_id,
                "usage": usage,
            }))
        }
        AgentEvent::McpNotification((request_id, notification)) => {
            serialize_event_payload(&serde_json::json!({
                "request_id": request_id,
                "notification": notification,
            }))
        }
        AgentEvent::HistoryReplaced(conversation) => serialize_event_payload(conversation),
    }
}

/// How long `Agent::reply` holds the turn back while one of its events is being
/// written to the session log. Past it the turn runs ahead of its consumer.
const JOURNAL_STALL: std::time::Duration = std::time::Duration::from_millis(200);

/// Writes a turn's events to the session log, in order, from its own task.
///
/// The turn that produced an event may be suspended inside a store
/// transaction (a tool call writing to the session store, for instance) until
/// it is polled again. Waiting on that write without polling the turn would
/// wait on the transaction's lock for the whole busy timeout, then lose the
/// event: past [`JOURNAL_STALL`], the envelope of `Agent::reply` polls the turn
/// again while the write waits.
struct EventJournal {
    writes: mpsc::UnboundedSender<(&'static str, String, tokio::sync::oneshot::Sender<()>)>,
    writer: tokio::task::JoinHandle<()>,
}

impl EventJournal {
    fn spawn(session_manager: Arc<SessionManager>, session_id: String, turn_seq: i64) -> Self {
        let (writes, mut queue) =
            mpsc::unbounded_channel::<(&'static str, String, tokio::sync::oneshot::Sender<()>)>();
        let writer = tokio::spawn(async move {
            while let Some((kind, payload, written)) = queue.recv().await {
                if let Err(error) = session_manager
                    .append_event(&session_id, turn_seq, kind, &payload)
                    .await
                {
                    warn!(?error, kind = %kind, "event log append failed");
                }
                let _ = written.send(());
            }
        });
        Self { writes, writer }
    }

    /// Resolves once the event is in the log, or its write has failed.
    fn append(&self, event: &AgentEvent) -> tokio::sync::oneshot::Receiver<()> {
        let (written, receipt) = tokio::sync::oneshot::channel();
        let _ = self
            .writes
            .send((agent_event_kind(event), agent_event_payload(event), written));
        receipt
    }

    fn skipped() -> tokio::sync::oneshot::Receiver<()> {
        let (written, receipt) = tokio::sync::oneshot::channel();
        let _ = written.send(());
        receipt
    }

    async fn close(self) {
        drop(self.writes);
        let _ = self.writer.await;
    }
}

enum JournalStep {
    Written,
    Stalled,
    Next(Box<Option<Result<AgentEvent>>>),
}

/// The loop `reply_impl` dispatches `user_message` to.
fn turn_loop(user_message: &Message) -> crate::telemetry_metrics::AgentLoop {
    if super::state_machine::enabled() || is_bang_command(&agent_visible_message_text(user_message))
    {
        crate::telemetry_metrics::AgentLoop::StateMachine
    } else {
        crate::telemetry_metrics::AgentLoop::Legacy
    }
}

/// Journals a turn that ends cancelled, or whose stream is dropped before
/// it ends — the envelope of `reply()` sees both for the two loops.
struct TurnWatch {
    agent_loop: crate::telemetry_metrics::AgentLoop,
    session_id: String,
    cancel: Option<CancellationToken>,
    ended: bool,
}

impl TurnWatch {
    fn cancelled(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
    }

    fn ended(mut self) {
        self.ended = true;
        if self.cancelled() {
            crate::error_journal::cancelled_turn(self.agent_loop, &self.session_id, "cancelled");
        }
    }
}

impl Drop for TurnWatch {
    fn drop(&mut self) {
        if self.ended {
            return;
        }
        let reason = if self.cancelled() {
            "cancelled"
        } else {
            "dropped"
        };
        crate::error_journal::cancelled_turn(self.agent_loop, &self.session_id, reason);
    }
}

/// `payload_json` column for the `turn_end` row of a turn that ended on a
/// stream error. `kind` is the provider taxonomy when the failure came from
/// a provider, `"internal"` for everything else (agent/session plumbing).
fn turn_end_error_payload(error: &anyhow::Error) -> String {
    let kind = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<ProviderError>())
        .map(|provider_error| provider_error.kind().as_str())
        .unwrap_or("internal");
    serialize_event_payload(&serde_json::json!({
        "error": error.to_string(),
        "kind": kind,
    }))
}

/// Serializes an event log payload, falling back to a truncated `Debug`
/// rendering under a `{"debug": ...}` wrapper if `Serialize` fails at
/// runtime (e.g. a `NaN`/`Infinity` float, which JSON cannot represent).
/// The event log is observability, not a critical path — never panics.
fn serialize_event_payload<T: serde::Serialize + fmt::Debug>(value: &T) -> String {
    match serde_json::to_string(value) {
        Ok(json) => json,
        Err(error) => {
            warn!(
                ?error,
                "event log payload serialization failed, using debug fallback"
            );
            let debug: String = format!("{value:?}").chars().take(2000).collect();
            serde_json::json!({ "debug": debug }).to_string()
        }
    }
}

/// Bounds a query preview to `max_chars`, splitting on char boundaries.
fn truncate_query_preview(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_string()
    } else {
        text.chars().take(max_chars).collect()
    }
}

fn push_message_with_id(
    messages: &mut Conversation,
    message: Message,
    idgen: &Arc<dyn IdGen>,
) -> Message {
    let message = named_by(message, idgen);
    messages.push(message.clone());
    message
}

async fn persist_message_with_id(
    session_manager: &SessionManager,
    session_id: &str,
    message: Message,
    idgen: &Arc<dyn IdGen>,
) -> Result<Message> {
    let message = named_by(message, idgen);
    session_manager.add_message(session_id, &message).await?;
    Ok(message)
}

async fn persist_and_push_message_with_id(
    session_manager: &SessionManager,
    session_id: &str,
    conversation: &mut Conversation,
    message: Message,
    idgen: &Arc<dyn IdGen>,
) -> Result<Message> {
    let message = persist_message_with_id(session_manager, session_id, message, idgen).await?;
    conversation.push(message.clone());
    Ok(message)
}

fn project_message_for_user_event(message: &Message) -> Message {
    message.user_visible_content()
}

fn agent_visible_message_text(message: &Message) -> String {
    message.agent_visible_content().as_concat_text()
}

/// Met la sortie des hooks devant le message de l'utilisateur, en tête de
/// contenu. Un bloc par hook, dans l'ordre où ils ont tourné : la réécriture
/// reste lisible côté journal, et le message original n'est jamais amputé.
fn prepend_hook_output(mut message: Message, prelude: &[String]) -> Message {
    for (index, block) in prelude.iter().enumerate() {
        message.content.insert(index, MessageContent::text(block));
    }
    message
}

/// La racine du projet courant : le premier ancêtre du répertoire de travail
/// qui porte un `.git`, sinon le répertoire lui-même. `.kaji/hooks.yaml` vit à
/// la racine du dépôt ; le chercher dans le seul `current_dir` le rendrait
/// invisible dès qu'on lance `kaji` depuis un sous-répertoire, ce qui n'est pas
/// ce que « racine du projet » veut dire.
fn project_root_from_cwd() -> Option<PathBuf> {
    Some(project_root(
        &std::env::current_dir().ok()?,
        dirs::home_dir().as_deref(),
    ))
}

/// La remontée s'arrête sous `home` : un `$HOME` versionné — des dotfiles, un
/// répertoire de repos lui-même sous git — ferait sinon passer son
/// `.kaji/hooks.yaml` pour celui du projet courant, depuis n'importe quel
/// répertoire de la machine.
fn project_root(cwd: &Path, home: Option<&Path>) -> PathBuf {
    cwd.ancestors()
        .take_while(|ancestor| home != Some(ancestor))
        .find(|ancestor| ancestor.join(".git").exists())
        .unwrap_or(cwd)
        .to_path_buf()
}

/// Le tour est-il un `!…`, que les deux boucles routent au shell plutôt qu'au
/// modèle ? Même prédicat qu'elles — `execute_commands` côté legacy,
/// `ops_bang_shell` côté machine à états.
fn is_bang_command(prompt: &str) -> bool {
    super::state_machine::bang_shell_command(prompt).is_some()
}

/// Le tour est-il une commande que kaji sait exécuter ? `parse_slash_command`
/// ne suffirait pas : il rend `Some` pour tout texte commençant par `/`, y
/// compris un chemin absolu ou un collage, que les deux boucles finissent par
/// envoyer au modèle tel quel. Les hooks de prompt doivent voir ces entrées-là
/// — seule une commande réellement montée (interne, recette ou skill) leur
/// échappe. Le répertoire de travail de la session est ce qui découvre les
/// commandes de skill.
fn is_known_command(prompt: &str, working_dir: &Path) -> bool {
    crate::agents::execute_commands::is_known_slash_command(prompt, Some(working_dir))
}

/// Les hooks de prompt appartiennent à la session d'un utilisateur.
///
/// Un sous-agent — `summon`, recette, orchestrateur — tourne dans une session
/// neuve à chaque invocation : y tirer un hook préfixerait sa sortie au prompt
/// de tâche écrit par l'appelant, et multiplierait son coût en tokens par le
/// fan-out. Même raison pour une session `Hidden` ou planifiée, qu'aucun
/// utilisateur n'ouvre.
fn is_a_user_session(session: &Session) -> bool {
    use crate::session::session_manager::SessionType;

    matches!(
        session.session_type,
        SessionType::User | SessionType::Terminal | SessionType::Gateway | SessionType::Acp
    )
}

/// `session_start` ne tire qu'au premier tour agent-visible d'une telle
/// session : c'est l'ouverture qu'il accompagne, pas chaque prompt.
fn opens_a_user_session(session: &Session) -> bool {
    if !is_a_user_session(session) {
        return false;
    }
    session
        .conversation
        .as_ref()
        .map(|conversation| {
            conversation.messages().iter().all(|message| {
                !message.is_agent_visible() || message.agent_visible_content().content.is_empty()
            })
        })
        .unwrap_or(true)
}

fn attach_turn_usage(
    messages: &mut Conversation,
    usage: &ProviderUsage,
    preferred_message_id: Option<&str>,
) -> Option<(Option<String>, MessageUsage)> {
    let message_index = preferred_message_id
        .and_then(|preferred_message_id| {
            messages.messages().iter().rposition(|message| {
                message.role == rmcp::model::Role::Assistant
                    && message.id.as_deref() == Some(preferred_message_id)
            })
        })
        .or_else(|| {
            messages
                .messages()
                .iter()
                .rposition(|message| message.role == rmcp::model::Role::Assistant)
        })?;
    let message = &mut messages.messages_mut()[message_index];
    let has_user_visible_content = !message.user_visible_content().content.is_empty();
    let message_usage = MessageUsage::from_provider_usage(usage, false);
    message.metadata.usage = Some(Box::new(message_usage.clone()));
    has_user_visible_content.then(|| (message.id.clone(), message_usage))
}

impl Default for Agent {
    fn default() -> Self {
        Self::new()
    }
}

impl Agent {
    pub fn new() -> Self {
        let config = Config::global();
        Self::with_config(AgentConfig::new(
            Arc::new(SessionManager::instance()),
            PermissionManager::instance(),
            None,
            config.get_kaji_mode().unwrap_or_default(),
            config.get_kaji_disable_session_naming().unwrap_or(false),
            KajiPlatform::KajiCli,
        ))
    }

    pub fn with_config(mut config: AgentConfig) -> Self {
        config.kaji_mode = config.allowed_mode(config.kaji_mode);
        let (tool_tx, tool_rx) = mpsc::channel(32);
        let provider = Arc::new(Mutex::new(None));

        let kaji_platform = config.kaji_platform.clone();
        let initial_mode = config.kaji_mode;
        let explicit_mcp_host_info = config.mcp_host_info.clone();
        let mcpui = explicit_mcp_host_info
            .as_ref()
            .filter(|host_info| host_info.explicit_extensions)
            .map(KajiMcpHostInfo::mcpui_enabled)
            .unwrap_or_else(|| match config.kaji_platform {
                KajiPlatform::KajiDesktop => true,
                KajiPlatform::KajiCli => false,
            });
        let capabilities = ExtensionManagerCapabilities {
            mcpui,
            host_info: explicit_mcp_host_info.clone(),
        };
        let client_name = explicit_mcp_host_info
            .as_ref()
            .and_then(|host_info| host_info.client_name.clone())
            .unwrap_or_else(|| kaji_platform.to_string());
        let session_manager = Arc::clone(&config.session_manager);
        let scheduler = config.scheduler_service.clone();
        let inspection_session_manager = Arc::clone(&config.session_manager);
        let permission_manager = Arc::clone(&config.permission_manager);
        let use_login_shell_path = config.resolve_use_login_shell_path();
        let extension_manager = Arc::new(ExtensionManager::new(
            provider.clone(),
            session_manager,
            scheduler,
            client_name,
            capabilities,
            use_login_shell_path,
        ));
        Self {
            provider: provider.clone(),
            config,
            current_kaji_mode: Mutex::new(initial_mode),
            own_kaji_mode: Mutex::new(initial_mode),
            cascade_switch: Default::default(),
            session_notice: Default::default(),
            extension_manager: Arc::clone(&extension_manager),
            final_output_tool: Arc::new(Mutex::new(None)),
            frontend_extensions: Mutex::new(HashMap::new()),
            frontend_tools: Mutex::new(HashMap::new()),
            frontend_instructions: Mutex::new(None),
            prompt_manager: Mutex::new(PromptManager::new()),
            tool_confirmation_router: ToolConfirmationRouter::new(),
            tool_result_tx: tool_tx,
            tool_result_rx: Arc::new(Mutex::new(tool_rx)),
            retry_manager: RetryManager::new(),
            _session_lifetime: crate::telemetry_metrics::SessionLifetime::open(),
            idgen: default_idgen(),
            tool_inspection_manager: Self::create_tool_inspection_manager(
                permission_manager,
                provider.clone(),
                inspection_session_manager,
                extension_manager,
            ),
            hook_manager: crate::hooks::HookManager::load(
                project_root_from_cwd().as_deref(),
                use_login_shell_path,
            ),
            #[cfg(test)]
            stop_hook_block_cap_override: None,
            container: Mutex::new(None),
            goal: Mutex::new(None),
            grind: Mutex::new(None),
            steer_queues: Mutex::new(HashMap::new()),
            current_turn_seq: std::sync::atomic::AtomicI64::new(0),
            current_session_id: Mutex::new(None),
            current_turn_recorder: std::sync::Mutex::new(None),
            checkpoint_store: None,
            checkpoint_disabled_reason: None,
            replay_mode: None,
            replay_source: None,
            #[cfg(test)]
            checkpoint_project_override: None,
        }
    }

    /// Swaps in a deterministic `IdGen` for exact replay (see
    /// `crate::replay::idgen`). Production `Agent`s otherwise generate
    /// random message ids via `default_idgen()`.
    pub fn set_idgen(&mut self, idgen: Arc<dyn IdGen>) {
        self.idgen = idgen;
    }

    /// Bascule cet `Agent` en replay : à partir de là ses tours relisent une
    /// trace au lieu d'en produire une. Irréversible par construction — un
    /// `Agent` de replay est monté pour ça et jeté ensuite.
    /// Le mode de la session enregistrée remplace celui de la machine : le
    /// prompt système en dépend, donc la requête hachée. `Agent::new()` prend le
    /// mode de la config globale, et le rejeu court-circuite
    /// `recreate_provider_for_session`, seul autre site qui recopiait le mode
    /// d'une session.
    pub fn set_replay_mode(&mut self, replay_mode: ReplayMode) {
        *self.current_kaji_mode.get_mut() = replay_mode.kaji_mode;
        *self.own_kaji_mode.get_mut() = replay_mode.kaji_mode;
        self.replay_mode = Some(replay_mode);
        self.tool_inspection_manager.drop_inspectors_for_replay();
    }

    /// Branche le journal que les tours rejoués liront. Le routeur de
    /// confirmation et le gestionnaire de hooks le reçoivent du même coup : en
    /// rejeu, aucune approbation n'est redemandée à l'utilisateur et aucun hook
    /// n'est exécuté — leurs sorties viennent du journal.
    pub fn set_replay_source(&mut self, replay_source: ReplaySource) {
        self.tool_confirmation_router
            .set_replay_source(replay_source.clone());
        self.hook_manager =
            std::mem::take(&mut self.hook_manager).with_replay(replay_source.clone());
        self.replay_source = Some(replay_source);
    }

    /// Le journal du tour rejoué, ouvert sur le tour courant. `None` en
    /// exécution normale — les intercepteurs retombent alors sur le vivant.
    pub(crate) fn replay_source(&self) -> Option<ReplaySource> {
        self.replay_source.clone()
    }

    pub(crate) fn replay_cursor(&self) -> Option<Arc<crate::replay::cursor::EventCursor>> {
        Some(self.replay_source.as_ref()?.cursor())
    }

    /// Le tour courant rejoue-t-il une trace ? Unique lecture du mode : les
    /// gates de l'enveloppe et des deux boucles passent toutes par ici.
    pub(crate) fn is_replay(&self) -> bool {
        self.replay_mode.is_some()
    }

    /// Emit a lifecycle hook event with no extra context. Useful for events
    /// that have no matcher (e.g. `SessionStart`, `SessionEnd`).
    /// Remplace les hooks montés au démarrage. Le journal de rejeu déjà branché
    /// est reporté sur le nouveau manager : brancher des hooks après
    /// `set_replay_source` ne doit pas rouvrir la porte au shell.
    pub fn set_hook_manager(&mut self, hook_manager: crate::hooks::HookManager) {
        self.hook_manager = match self.replay_source.clone() {
            Some(replay_source) => hook_manager.with_replay(replay_source),
            None => hook_manager,
        };
    }

    #[cfg(test)]
    pub(crate) fn set_hook_manager_for_test(&mut self, hook_manager: crate::hooks::HookManager) {
        self.hook_manager = hook_manager;
    }

    #[cfg(test)]
    pub(crate) fn set_stop_hook_block_cap_for_test(&mut self, cap: u32) {
        self.stop_hook_block_cap_override = Some(cap);
    }

    /// Wires a real `CheckpointStore` (and the project directory it should
    /// snapshot) into this `Agent`, for tests that exercise the pre-turn
    /// snapshot end-to-end via `reply()`. See `checkpoint_project`.
    #[cfg(test)]
    pub(crate) fn set_checkpoint_store_for_test(
        &mut self,
        store: Arc<CheckpointStore>,
        project: PathBuf,
    ) {
        self.checkpoint_store = Some(store);
        self.checkpoint_project_override = Some(project);
    }

    /// Wires a real `CheckpointStore` into this `Agent`, resolved from
    /// `session_id`'s own persisted `working_dir` (`Session::working_dir`)
    /// — never `std::env::current_dir()`. See `checkpoint_project`, which
    /// resolves the per-turn gate the same way and for the same reason: a
    /// resumed session's process cwd can legitimately diverge from the
    /// directory its conversation is actually about (the interactive
    /// resume prompt in `crates/kaji-cli/src/session/builder.rs` lets a
    /// user decline switching back to it).
    ///
    /// Called once, after the session id — and therefore its `working_dir`
    /// — is known; `with_config` runs before that, so it can't do this
    /// itself. Production's only caller today is the TUI entry point
    /// (`crates/kaji-cli/src/commands/tui.rs`), the sole surface that
    /// exposes `/checkpoints` and `/restore`: other `build_session` callers
    /// (`kaji run`, `doctor`, `review`, ...) have no command to act on a
    /// checkpoint even if one existed, so leaving their `checkpoint_store`
    /// `None` skips the per-turn `git add -A` cost for no loss of
    /// functionality.
    ///
    /// Best-effort like `resolve_checkpoint_snapshot`: a missing session or
    /// an unusable project directory disables checkpointing for this
    /// `Agent` (`warn!`) rather than failing session construction —
    /// checkpoints are a recoverability nicety, never a hard requirement to
    /// start kaji.
    ///
    /// The same reasoning gates `checkpoint::eligibility` first: a working
    /// directory whose per-turn `git add -A` would cost seconds (no repo, so
    /// no `.gitignore`; or `~`/`/`) gets no store at all, and
    /// `checkpoint_disabled_reason` carries the why to the TUI.
    pub async fn wire_checkpoint_store(&mut self, session_id: &str) {
        let session = match self
            .config
            .session_manager
            .get_session(session_id, false)
            .await
        {
            Ok(session) => session,
            Err(error) => {
                warn!(
                    ?error,
                    session_id = %session_id,
                    "checkpoint: could not read session, checkpointing disabled"
                );
                return;
            }
        };
        if let Err(ineligible) =
            crate::checkpoint::eligibility(&session.working_dir, dirs::home_dir().as_deref())
        {
            warn!(
                path = %session.working_dir.display(),
                reason = ineligible.reason(),
                "checkpoint: directory not eligible, checkpointing disabled"
            );
            self.checkpoint_disabled_reason = Some(ineligible.reason());
            return;
        }
        match CheckpointStore::for_project(&session.working_dir) {
            Ok(store) => self.checkpoint_store = Some(Arc::new(store)),
            Err(error) => {
                warn!(
                    ?error,
                    path = %session.working_dir.display(),
                    "checkpoint: could not initialize store, checkpointing disabled"
                );
            }
        }
    }

    /// The store this agent's snapshots are written to, `None` when
    /// checkpointing is disabled for this session.
    ///
    /// `/restore` must restore through *this* store rather than deriving one
    /// from the process's current directory: `wire_checkpoint_store` pins it
    /// to `session.working_dir`, and a resumed session is allowed to run
    /// from a different directory (see `handle_resumed_session_workdir` in
    /// kaji-cli, which lets the user decline switching back). Deriving a
    /// second store from the cwd would key a *different* on-disk store than
    /// the one holding this session's snapshots — restoring the session's
    /// own checkpoints would be impossible, and the pre-restore snapshot
    /// would `git add -A` an unrelated directory.
    pub fn checkpoint_store(&self) -> Option<Arc<CheckpointStore>> {
        self.checkpoint_store.clone()
    }

    /// Short French wording explaining why this session has no checkpoint
    /// store, when `wire_checkpoint_store` deliberately declined to wire one
    /// (see `checkpoint::eligibility`). The TUI shows it at boot and in place
    /// of `/checkpoints` and `/restore` output.
    pub fn checkpoint_disabled_reason(&self) -> Option<&'static str> {
        self.checkpoint_disabled_reason
    }

    pub(crate) fn stop_hook_block_cap(&self) -> u32 {
        #[cfg(test)]
        if let Some(cap) = self.stop_hook_block_cap_override {
            return cap;
        }

        Config::global()
            .get_param::<u32>("KAJI_STOP_HOOK_BLOCK_CAP")
            .unwrap_or(DEFAULT_STOP_HOOK_BLOCK_CAP)
    }

    pub async fn emit_hook(&self, event: crate::hooks::HookEvent, session_id: &str) {
        if !self.hook_manager.has_hooks(event) {
            return;
        }
        self.hook_manager
            .emit(event, crate::hooks::HookContext::new(event, session_id))
            .await;
    }

    /// Applique les hooks qui écrivent devant le prompt : `session_start` au
    /// premier tour d'une session que l'utilisateur ouvre lui-même, puis
    /// `user_prompt_submit`. Leur sortie standard est préfixée au message de
    /// l'utilisateur, dans cet ordre.
    ///
    /// **Le contrat, côté entrées** : un hook de prompt voit tout ce qui part au
    /// modèle, et rien d'autre. Ce qui lui échappe :
    ///
    /// - **le rejeu** : le message du journal est canonique, il porte déjà la
    ///   réécriture. Réappliquer le prélude servi depuis `hook_output` le
    ///   dupliquerait et ferait diverger `request_hash` ;
    /// - **les commandes réellement montées** — une commande interne, une
    ///   recette, un skill, un `!…` : le préfixe pousserait le `/` ou le `!`
    ///   hors de tête du texte concaténé, sur lequel les deux boucles détectent
    ///   la commande par préfixe strict. Elles partiraient au modèle comme de la
    ///   prose, et un `/goal` ne déclencherait jamais son kickoff. Un `/` qui ne
    ///   nomme aucune commande — chemin absolu, collage, faute de frappe — part
    ///   au modèle : il traverse donc les hooks comme le prompt qu'il est
    ///   (voir [`is_known_command`]) ;
    /// - **les sessions qui ne sont pas celles d'un utilisateur** (voir
    ///   [`is_a_user_session`]), et pour `session_start` seul, les tours qui
    ///   n'ouvrent pas la session (voir [`opens_a_user_session`]).
    ///
    /// Angle mort connu : une commande qui démarre un tour — `/goal x` — échappe
    /// aux hooks puis rend la session non-ouvrante ; `session_start` ne tirera
    /// plus jamais pour cette session-là.
    async fn apply_prompt_hooks(&self, session_id: &str, user_message: Message) -> Message {
        use crate::hooks::{HookContext, HookEvent};

        if self.is_replay() {
            if let Some(replay) = self.replay_source() {
                for event in [HookEvent::SessionStart, HookEvent::UserPromptSubmit] {
                    if let Some(output) = replay.hook_output(event.config_name(), "") {
                        debug!(
                            %event,
                            bytes = output.len(),
                            "replay: hook output journaled — already carried by the replayed message",
                        );
                    }
                }
            }
            return user_message;
        }

        let prompt = agent_visible_message_text(&user_message);
        if prompt.is_empty() || is_bang_command(&prompt) {
            return user_message;
        }

        let wants_session_start = self.hook_manager.has_hooks(HookEvent::SessionStart);
        let wants_prompt_submit = self.hook_manager.has_hooks(HookEvent::UserPromptSubmit);
        if !wants_session_start && !wants_prompt_submit {
            return user_message;
        }

        let session = match self
            .config
            .session_manager
            .get_session(session_id, wants_session_start)
            .await
        {
            Ok(session) => session,
            Err(error) => {
                warn!(
                    ?error,
                    session_id, "hooks: unreadable session — prompt hooks not emitted"
                );
                return user_message;
            }
        };
        if !is_a_user_session(&session) || is_known_command(&prompt, &session.working_dir) {
            return user_message;
        }

        let working_dir = session.working_dir.to_string_lossy().to_string();
        let recorder = self.turn_recorder();
        let mut prelude: Vec<String> = Vec::new();

        if wants_session_start && opens_a_user_session(&session) {
            let context = HookContext::new(HookEvent::SessionStart, session_id)
                .with_working_dir(working_dir.clone());
            if let Some(output) = self
                .hook_manager
                .emit_capturing(HookEvent::SessionStart, context, recorder.as_ref(), "")
                .await
            {
                prelude.push(output);
            }
        }

        if wants_prompt_submit {
            let context = HookContext::new(HookEvent::UserPromptSubmit, session_id)
                .with_message(prompt)
                .with_working_dir(working_dir);
            if let Some(output) = self
                .hook_manager
                .emit_capturing(HookEvent::UserPromptSubmit, context, recorder.as_ref(), "")
                .await
            {
                prelude.push(output);
            }
        }

        prepend_hook_output(user_message, &prelude)
    }

    /// Le hook de fin de tour, au même endroit que la borne qu'il accompagne :
    /// un seul site pour les deux boucles. Sa sortie n'entre nulle part — rien
    /// à journaliser, rien à servir au rejeu, et le manager de rejeu ne
    /// l'exécute pas.
    async fn emit_turn_end_hook(
        hooks: &crate::hooks::HookManager,
        session_id: &str,
        working_dir: &str,
    ) {
        hooks
            .emit(
                crate::hooks::HookEvent::TurnEnd,
                crate::hooks::HookContext::new(crate::hooks::HookEvent::TurnEnd, session_id)
                    .with_working_dir(working_dir.to_string()),
            )
            .await;
    }

    fn stop_hook_context(
        session_id: &str,
        last_assistant_message: &str,
        working_dir: &str,
    ) -> crate::hooks::HookContext {
        crate::hooks::HookContext::new(crate::hooks::HookEvent::Stop, session_id)
            .with_last_assistant_message(last_assistant_message.to_string())
            .with_working_dir(working_dir.to_string())
    }

    pub(crate) async fn emit_stop_hook(
        &self,
        session_id: &str,
        last_assistant_message: &str,
        working_dir: &str,
    ) {
        if !self.hook_manager.has_hooks(crate::hooks::HookEvent::Stop) {
            return;
        }
        self.hook_manager
            .emit(
                crate::hooks::HookEvent::Stop,
                Self::stop_hook_context(session_id, last_assistant_message, working_dir),
            )
            .await;
    }

    /// `prior_blocks` adresse la décision au journal : un hook `stop` peut
    /// refuser plusieurs fois dans le même tour, et chaque évaluation sauf la
    /// dernière est un refus — le nombre de refus déjà rendus identifie donc
    /// l'évaluation en cours, à l'enregistrement comme au rejeu, sans compteur
    /// à tenir. Sans cette clé la décision ne serait pas servie, le rejeu
    /// s'arrêterait un tour plus tôt et rien ne le signalerait.
    pub(crate) async fn emit_stop_hook_blocking(
        &self,
        session_id: &str,
        last_assistant_message: &str,
        working_dir: &str,
        prior_blocks: u32,
    ) -> crate::hooks::HookDecision {
        self.hook_manager
            .emit_blocking(
                crate::hooks::HookEvent::Stop,
                Self::stop_hook_context(session_id, last_assistant_message, working_dir),
                self.turn_recorder().as_ref(),
                &prior_blocks.to_string(),
            )
            .await
    }

    pub async fn steer(&self, session_id: &str, message: Message) {
        self.steer_queue(session_id)
            .await
            .lock()
            .await
            .push_back(message);
    }

    pub async fn discard_pending_steers(&self, session_id: &str) {
        self.steer_queues.lock().await.remove(session_id);
    }

    pub(crate) async fn has_pending_steers(&self, session_id: &str) -> bool {
        let queue = self.steer_queues.lock().await.get(session_id).cloned();
        match queue {
            Some(queue) => !queue.lock().await.is_empty(),
            None => false,
        }
    }

    pub(crate) async fn drain_pending_steers(&self, session_id: &str) -> Vec<Message> {
        let queue = self.steer_queues.lock().await.get(session_id).cloned();
        match queue {
            Some(queue) => queue
                .lock()
                .await
                .drain(..)
                .map(Message::with_steer)
                .collect(),
            None => Vec::new(),
        }
    }

    async fn steer_queue(&self, session_id: &str) -> SteerQueue {
        self.steer_queues
            .lock()
            .await
            .entry(session_id.to_string())
            .or_default()
            .clone()
    }

    async fn emit_pre_tool_extended_hooks(
        &self,
        tool_name: &str,
        tool_input: Option<&Value>,
        session: &Session,
    ) {
        let working_dir = session.working_dir.to_string_lossy().to_string();
        match categorize_tool(tool_name) {
            ToolCategory::Shell => {
                if let Some(cmd) = tool_input.and_then(|v| extract_string_arg(v, &["command"])) {
                    self.emit_with_matcher(
                        crate::hooks::HookEvent::BeforeShellExecution,
                        &session.id,
                        &cmd,
                        tool_name,
                        tool_input.cloned(),
                        &working_dir,
                    )
                    .await;
                }
            }
            ToolCategory::Read => {
                if let Some(path) =
                    tool_input.and_then(|v| extract_string_arg(v, &["path", "file", "file_path"]))
                {
                    self.emit_with_matcher(
                        crate::hooks::HookEvent::BeforeReadFile,
                        &session.id,
                        &path,
                        tool_name,
                        tool_input.cloned(),
                        &working_dir,
                    )
                    .await;
                }
            }
            ToolCategory::Write | ToolCategory::Other => {}
        }
    }

    async fn emit_with_matcher(
        &self,
        event: crate::hooks::HookEvent,
        session_id: &str,
        matcher_context: &str,
        tool_name: &str,
        tool_input: Option<Value>,
        working_dir: &str,
    ) {
        if !self.hook_manager.has_hooks(event) {
            return;
        }
        let mut ctx = crate::hooks::HookContext::new(event, session_id)
            .with_tool(tool_name.to_string(), tool_input)
            .with_working_dir(working_dir.to_string());
        ctx.matcher_context = Some(matcher_context.to_string());
        self.hook_manager.emit(event, ctx).await;
    }

    fn with_post_tool_hook(
        &self,
        result: ToolCallResult,
        tool_call: &CallToolRequestParams,
        session: &Session,
        tool_call_id: String,
        mut tool_timer: Option<crate::telemetry_metrics::ToolCall>,
    ) -> ToolCallResult {
        let hook_manager = self.hook_manager.clone();
        let recorder = self.turn_recorder();
        let session_id = session.id.clone();
        let working_dir = session.working_dir.to_string_lossy().to_string();
        let tool_name = tool_call.name.to_string();
        let tool_input = tool_call
            .arguments
            .as_ref()
            .map(|a| serde_json::Value::Object(a.clone()));
        let category = categorize_tool(&tool_name);
        let span = tracing::Span::current();
        let capture_message_content = gen_ai_telemetry::capture_message_content();

        let fut = async move {
            if let Some(tool_timer) = tool_timer.as_mut() {
                tool_timer.runs_now();
            }
            let processed_result =
                super::large_response_handler::process_tool_response(result.result.await);
            if let Some(tool_timer) = tool_timer {
                tool_timer.finish(&processed_result);
            }
            match &processed_result {
                Ok(call_result) if call_result.is_error == Some(true) => {
                    span.record("error.type", "tool_error");
                }
                Err(_) => {
                    span.record("error.type", "tool_execution_error");
                }
                Ok(_) => {}
            }
            if capture_message_content {
                let output = gen_ai_telemetry::tool_result_json(&processed_result);
                span.record("output", output.as_str());
                if let Some(result) =
                    gen_ai_telemetry::successful_tool_result_json(&processed_result)
                {
                    span.record("gen_ai.tool.call.result", result.as_str());
                }
            }
            let event = match &processed_result {
                Ok(call_result) if call_result.is_error != Some(true) => {
                    crate::hooks::HookEvent::PostToolUse
                }
                _ => crate::hooks::HookEvent::PostToolUseFailure,
            };

            // `post_tool_use` a le droit de parler au modèle : sa sortie
            // standard est jointe au résultat d'outil, journalisée sous
            // `hook_output` et servie au rejeu. Les autres événements de cette
            // fonction restent muets.
            let mut processed_result = processed_result;
            if event == crate::hooks::HookEvent::PostToolUse {
                let ctx = crate::hooks::HookContext::new(event, &session_id)
                    .with_tool(tool_name.clone(), tool_input.clone())
                    .with_working_dir(working_dir.clone());
                if let Some(feedback) = hook_manager
                    .emit_capturing(event, ctx, recorder.as_ref(), &tool_call_id)
                    .await
                {
                    processed_result =
                        crate::hooks::append_tool_feedback(processed_result, &feedback);
                }
            } else if hook_manager.has_hooks(event) {
                let ctx = crate::hooks::HookContext::new(event, &session_id)
                    .with_tool(tool_name.clone(), tool_input.clone())
                    .with_working_dir(working_dir.clone());
                hook_manager.emit(event, ctx).await;
            }

            if event == crate::hooks::HookEvent::PostToolUse {
                let extended = match category {
                    ToolCategory::Shell => Some((
                        crate::hooks::HookEvent::AfterShellExecution,
                        tool_input
                            .as_ref()
                            .and_then(|v| extract_string_arg(v, &["command"])),
                    )),
                    ToolCategory::Write => Some((
                        crate::hooks::HookEvent::AfterFileEdit,
                        tool_input
                            .as_ref()
                            .and_then(|v| extract_string_arg(v, &["path", "file", "file_path"])),
                    )),
                    _ => None,
                };
                if let Some((ext_event, Some(matcher))) = extended {
                    if hook_manager.has_hooks(ext_event) {
                        let mut ctx = crate::hooks::HookContext::new(ext_event, &session_id)
                            .with_tool(tool_name, tool_input)
                            .with_working_dir(working_dir);
                        ctx.matcher_context = Some(matcher);
                        hook_manager.emit(ext_event, ctx).await;
                    }
                }
            }

            processed_result
        };

        ToolCallResult {
            notification_stream: result.notification_stream,
            action_required_stream: result.action_required_stream,
            result: Box::new(fut.boxed()),
        }
    }

    /// Create a tool inspection manager with default inspectors
    fn create_tool_inspection_manager(
        permission_manager: Arc<PermissionManager>,
        provider: SharedProvider,
        session_manager: Arc<SessionManager>,
        extension_manager: Arc<ExtensionManager>,
    ) -> ToolInspectionManager {
        let mut tool_inspection_manager = ToolInspectionManager::new();

        // A call the workspace sandbox refuses is refused before any approval is asked
        tool_inspection_manager.add_inspector(Box::new(SandboxInspector::new(
            extension_manager,
            session_manager.clone(),
        )));

        // Add security inspector (highest priority - runs first)
        tool_inspection_manager.add_inspector(Box::new(SecurityInspector::new()));
        tool_inspection_manager.add_inspector(Box::new(EgressInspector::new()));

        // Add adversary inspector (LLM-based review, enabled by ~/.config/kaji/adversary.md)
        tool_inspection_manager.add_inspector(Box::new(AdversaryInspector::new(
            provider.clone(),
            session_manager.clone(),
        )));

        // Add permission inspector (medium-high priority)
        tool_inspection_manager.add_inspector(Box::new(PermissionInspector::new(
            permission_manager,
            provider,
            session_manager,
        )));

        // Add repetition inspector (lower priority - basic repetition checking)
        tool_inspection_manager.add_inspector(Box::new(RepetitionInspector::new(None)));

        tool_inspection_manager
    }

    /// Reset the retry attempts counter to 0
    pub async fn reset_retry_attempts(&self) {
        self.retry_manager.reset_attempts().await;
    }

    /// Increment the retry attempts counter and return the new value
    pub async fn increment_retry_attempts(&self) -> u32 {
        self.retry_manager.increment_attempts().await
    }

    /// Get the current retry attempts count
    pub async fn get_retry_attempts(&self) -> u32 {
        self.retry_manager.get_attempts().await
    }

    async fn handle_retry_logic(
        &self,
        messages: &mut Conversation,
        session_config: &SessionConfig,
        initial_messages: &[Message],
        working_dir: &std::path::Path,
    ) -> Result<RetryResult> {
        let result = self
            .retry_manager
            .handle_retry_logic(messages, session_config, initial_messages, working_dir)
            .await?;
        if matches!(result, RetryResult::Retried) {
            if let Some(tool) = self.final_output_tool.lock().await.as_mut() {
                tool.final_output = None;
            }
        }
        Ok(result)
    }
    async fn load_project_instructions(&self, session: &Session) -> Option<String> {
        let project_id = session.project_id.as_deref()?;
        let entry = crate::sources::read_project(project_id).ok()?;
        let mut parts = Vec::new();
        parts.push(format!("# Project: {}", entry.name));
        if !entry.description.is_empty() {
            parts.push(entry.description.clone());
        }
        if !entry.content.is_empty() {
            parts.push(entry.content.clone());
        }
        Some(parts.join("\n\n"))
    }

    async fn prepare_reply_context(
        &self,
        session_id: &str,
        unfixed_conversation: Conversation,
        working_dir: &std::path::Path,
    ) -> Result<ReplyContext> {
        let unfixed_messages = unfixed_conversation.messages().clone();
        let (conversation, issues) = fix_conversation(unfixed_conversation.clone());
        if !issues.is_empty() {
            debug!(
                "Conversation issue fixed: {}",
                debug_conversation_fix(
                    unfixed_messages.as_slice(),
                    conversation.messages(),
                    &issues
                )
            );
        }
        let (tools, toolshim_tools, mut system_prompt, model_config) = self
            .prepare_tools_and_prompt(session_id, working_dir)
            .await?;

        // KAJI : splice recalled inter-session facts into the system prompt
        // (zero-token, anchored context). Both agent-loop paths do this so the
        // memory behavior stays in parity.
        if !self.is_replay() {
            crate::kaji::journal_turn(session_id, working_dir, conversation.messages());
        }
        let context_limit = match self.provider().await {
            Ok(provider) => provider
                .get_context_limit(&model_config)
                .await
                .unwrap_or_else(|_| model_config.context_limit()),
            Err(_) => kaji_providers::model::DEFAULT_CONTEXT_LIMIT,
        };
        system_prompt = crate::kaji::apply_memory_block(
            system_prompt,
            conversation.messages(),
            session_id,
            working_dir,
            context_limit,
            self.turn_recorder().as_ref(),
            self.replay_source().as_ref(),
        )
        .await;
        if !self.is_replay() {
            if let Ok(provider) = self.provider().await {
                crate::kaji::maybe_spawn_curation(
                    provider.clone(),
                    provider.get_name().to_string(),
                    model_config.clone(),
                    session_id.to_string(),
                    working_dir.to_path_buf(),
                );
            }
        }

        let tool_call_cut_off = match Config::global().get_param::<usize>("KAJI_TOOL_CALL_CUTOFF") {
            Ok(v) => v,
            Err(_) => {
                let compaction_threshold = Config::global()
                    .get_param::<f64>("KAJI_AUTO_COMPACT_THRESHOLD")
                    .unwrap_or(crate::context_mgmt::DEFAULT_COMPACTION_THRESHOLD);
                crate::context_mgmt::compute_tool_call_cutoff(context_limit, compaction_threshold)
            }
        };

        Ok(ReplyContext {
            conversation,
            tools,
            toolshim_tools,
            system_prompt,
            tool_call_cut_off,
            model_config,
        })
    }

    async fn categorize_tools(
        &self,
        response: &Message,
        tools: &[rmcp::model::Tool],
        suppress_replayed_thinking: bool,
    ) -> ToolCategorizeResult {
        // Categorize tool requests
        let (frontend_requests, remaining_requests, filtered_response) = self
            .categorize_tool_requests(response, tools, suppress_replayed_thinking)
            .await;

        ToolCategorizeResult {
            frontend_requests,
            remaining_requests,
            filtered_response,
        }
    }

    async fn handle_approved_and_denied_tools(
        &self,
        permission_check_result: &PermissionCheckResult,
        inspection_results: &[crate::tool_inspection::InspectionResult],
        request_to_response_map: &mut HashMap<String, Message>,
        cancel_token: Option<tokio_util::sync::CancellationToken>,
        session: &Session,
    ) -> Result<Vec<(String, ToolStream)>> {
        let mut tool_futures: Vec<(String, ToolStream)> = Vec::new();

        // Handle pre-approved and read-only tools
        for request in &permission_check_result.approved {
            if let Ok(tool_call) = request.tool_call.clone() {
                let (req_id, tool_result) = self
                    .dispatch_tool_call(
                        tool_call,
                        request.id.clone(),
                        cancel_token.clone(),
                        session,
                    )
                    .await;

                tool_futures.push((
                    req_id,
                    match tool_result {
                        Ok(result) => tool_stream(
                            result
                                .notification_stream
                                .unwrap_or_else(|| Box::new(stream::empty())),
                            result
                                .action_required_stream
                                .unwrap_or_else(|| Box::new(stream::empty())),
                            result.result,
                        ),
                        Err(e) => tool_stream(
                            Box::new(stream::empty()),
                            Box::new(stream::empty()),
                            futures::future::ready(Err(e)),
                        ),
                    },
                ));
            }
        }

        Self::handle_denied_tools(
            permission_check_result,
            inspection_results,
            request_to_response_map,
        );
        Ok(tool_futures)
    }

    fn handle_denied_tools(
        permission_check_result: &PermissionCheckResult,
        inspection_results: &[crate::tool_inspection::InspectionResult],
        request_to_response_map: &mut HashMap<String, Message>,
    ) {
        for request in &permission_check_result.denied {
            if let Some(response) = request_to_response_map.get_mut(&request.id) {
                let result = match sandbox_refusal_of(&request.id, inspection_results) {
                    Some(refusal) => Err(ErrorData::new(
                        ErrorCode::INVALID_REQUEST,
                        refusal.to_string(),
                        None,
                    )),
                    None => Ok(CallToolResult::error(vec![
                        rmcp::model::ContentBlock::text(
                            crate::permission::policy_refusal::policy_refusal_of(
                                &request.id,
                                inspection_results,
                            )
                            .map_or_else(
                                || DECLINED_RESPONSE.to_string(),
                                |refusal| refusal.model_text(),
                            ),
                        ),
                    ])),
                };
                response.add_tool_response_with_metadata(
                    request.id.clone(),
                    result,
                    request.metadata.as_ref(),
                );
            }
        }
    }

    /// Get a reference count clone to the provider
    pub async fn provider(&self) -> Result<Arc<dyn Provider>, anyhow::Error> {
        match &*self.provider.lock().await {
            Some(provider) => Ok(Arc::clone(provider)),
            None => Err(anyhow!("Provider not set")),
        }
    }

    /// Resolve the active model config for a session.
    ///
    /// The session is the source of truth for the selected model and its
    /// settings. When the session has no stored config (e.g. before the
    /// provider has been persisted), fall back to the configured provider
    /// defaults.
    pub async fn model_config_for_session(
        &self,
        session_id: &str,
    ) -> Result<kaji_providers::model::ModelConfig> {
        // Un tour rejoué assemble sous le `ModelConfig` de la session
        // enregistrée : la session dérivée du rejeu ne porte que le placeholder
        // du CLI, et `toolshim`/`context_limit` entrent dans la requête hachée.
        // Les appels d'un tour recouvrent ensuite ces champs avec ceux de leur
        // manifeste — la session n'en garde qu'un exemplaire, le dernier.
        if let Some(model_config) = self
            .replay_mode
            .as_ref()
            .and_then(|replay_mode| replay_mode.model_config.clone())
        {
            return Ok(model_config);
        }

        if let Ok(session) = self
            .config
            .session_manager
            .get_session(session_id, false)
            .await
        {
            if let Some(model_config) = session.model_config {
                return Ok(model_config);
            }
        }

        let config = Config::global();
        let provider_name = config
            .get_kaji_provider()
            .map_err(|_| anyhow!("Could not resolve model config: missing provider"))?;
        let model_name = config
            .get_kaji_model()
            .map_err(|_| anyhow!("Could not resolve model config: missing model"))?;
        crate::model_config::model_config_from_user_config(&provider_name, &model_name)
            .map_err(|e| anyhow!("Could not resolve model config: {e}"))
    }

    /// When set, all stdio extensions will be started via `docker exec` in the specified container.
    pub async fn set_container(&self, container: Option<Container>) {
        *self.container.lock().await = container.clone();
    }

    pub async fn container(&self) -> Option<Container> {
        self.container.lock().await.clone()
    }

    /// Check if a tool is a frontend tool
    pub async fn is_frontend_tool(&self, name: &str) -> bool {
        self.frontend_tools.lock().await.contains_key(name)
    }

    /// Get a reference to a frontend tool
    pub async fn get_frontend_tool(&self, name: &str) -> Option<FrontendTool> {
        self.frontend_tools.lock().await.get(name).cloned()
    }

    async fn frontend_extension_configs(&self) -> Vec<ExtensionConfig> {
        let mut configs = self
            .frontend_extensions
            .lock()
            .await
            .values()
            .cloned()
            .collect::<Vec<_>>();
        configs.sort_by_key(|config| config.key());
        configs
    }

    async fn frontend_tools_for_extension(&self, extension_name: Option<&str>) -> Vec<Tool> {
        let requested_extension = extension_name.map(name_to_key);

        self.frontend_extension_configs()
            .await
            .into_iter()
            .filter_map(|config| {
                let include = requested_extension
                    .as_ref()
                    .is_none_or(|name| *name == config.key());

                match config {
                    ExtensionConfig::Frontend { tools, .. } if include => Some(tools),
                    _ => None,
                }
            })
            .flatten()
            .collect()
    }

    async fn rebuild_frontend_derived_state(&self, extensions: &HashMap<String, ExtensionConfig>) {
        let multiple = extensions.len() > 1;
        let mut tools = HashMap::new();
        let mut instructions = Vec::new();

        for config in extensions.values() {
            if let ExtensionConfig::Frontend {
                name,
                tools: ext_tools,
                instructions: ext_instructions,
                ..
            } = config
            {
                for tool in ext_tools {
                    let tool_name = tool.name.to_string();
                    tools.insert(
                        tool_name.clone(),
                        FrontendTool {
                            name: tool_name,
                            tool: tool.clone(),
                        },
                    );
                }

                let text = ext_instructions
                    .clone()
                    .unwrap_or_else(|| DEFAULT_FRONTEND_INSTRUCTIONS.to_string());
                instructions.push(if multiple {
                    format!("{name}: {text}")
                } else {
                    text
                });
            }
        }

        *self.frontend_tools.lock().await = tools;
        *self.frontend_instructions.lock().await = if instructions.is_empty() {
            None
        } else {
            Some(instructions.join("\n\n"))
        };
    }

    async fn insert_frontend_extension(&self, extension: ExtensionConfig) {
        let mut extensions = self.frontend_extensions.lock().await;
        extensions.insert(extension.key(), extension);
        self.rebuild_frontend_derived_state(&extensions).await;
    }

    async fn remove_frontend_extension(&self, name: &str) {
        let mut extensions = self.frontend_extensions.lock().await;
        extensions.remove(&name_to_key(name));
        self.rebuild_frontend_derived_state(&extensions).await;
    }

    async fn extension_configs_for_persistence(&self) -> Vec<ExtensionConfig> {
        let mut extension_configs = self.extension_manager.get_extension_configs().await;
        extension_configs.extend(self.frontend_extension_configs().await);
        extension_configs
    }

    pub(crate) async fn total_extension_and_tool_counts(&self, session_id: &str) -> (usize, usize) {
        let (extension_count, tool_count) = self
            .extension_manager
            .get_extension_and_tool_counts(session_id)
            .await;

        (
            extension_count + self.frontend_extensions.lock().await.len(),
            tool_count + self.frontend_tools.lock().await.len(),
        )
    }

    pub async fn add_final_output_tool(&self, response: Response) {
        let mut final_output_tool = self.final_output_tool.lock().await;
        let created_final_output_tool = FinalOutputTool::new(response);
        let final_output_system_prompt = created_final_output_tool.system_prompt();
        *final_output_tool = Some(created_final_output_tool);
        self.extend_system_prompt("final_output".to_string(), final_output_system_prompt)
            .await;
    }

    pub async fn apply_recipe_components(
        &self,
        response: Option<Response>,
        include_final_output: bool,
    ) {
        if include_final_output {
            if let Some(response) = response {
                self.add_final_output_tool(response).await;
            }
        }
    }

    /// Dispatch a single tool call to the appropriate client
    #[instrument(
        skip(self, tool_call, request_id, cancellation_token, session),
        fields(
            otel.name = "execute_tool",
            input,
            output,
            session.id = %session.id,
            gen_ai.conversation.id = %session.id,
            gen_ai.operation.name = "execute_tool",
            gen_ai.tool.name = %tool_call.name,
            gen_ai.tool.call.id = %request_id,
            gen_ai.tool.call.arguments = tracing::field::Empty,
            gen_ai.tool.call.result = tracing::field::Empty,
            error.type = tracing::field::Empty,
        )
    )]
    /// Runs a call the permission inspector already let through: the context
    /// it builds is marked as permission-checked.
    pub async fn dispatch_tool_call(
        &self,
        tool_call: CallToolRequestParams,
        request_id: String,
        cancellation_token: Option<CancellationToken>,
        session: &Session,
    ) -> (String, Result<ToolCallResult, ErrorData>) {
        let tool_timer = (!self.is_replay()).then(|| {
            crate::telemetry_metrics::ToolCall::start(
                crate::telemetry_metrics::AgentLoop::Legacy,
                &tool_call.name,
                cancellation_token.clone(),
            )
        });
        let input_summary = serde_json::json!({
            "tool": tool_call.name,
            "arguments": tool_call.arguments,
        });
        tracing::Span::current().record("input", tracing::field::display(&input_summary));
        if gen_ai_telemetry::capture_message_content() {
            let arguments = tool_call
                .arguments
                .as_ref()
                .map(|arguments| Value::Object(arguments.clone()))
                .unwrap_or_else(|| Value::Object(serde_json::Map::new()));
            tracing::Span::current().record(
                "gen_ai.tool.call.arguments",
                tracing::field::display(arguments),
            );
        }

        self.prompt_manager
            .lock()
            .await
            .record_tool_arguments(&tool_call.arguments, &session.working_dir);

        // L'id de corrélation de l'appel : la clé sous laquelle le journal range
        // ce que les hooks d'outil ont produit pour lui.
        let tool_call_id = request_id.clone();

        // Pas de garde `has_hooks` : en rejeu le manager sert la décision
        // journalisée, y compris sur une machine dépourvue du hook qui avait
        // bloqué. Le gate d'exécution vit dans `emit_blocking`, une seule fois
        // pour les deux boucles.
        {
            let ctx =
                crate::hooks::HookContext::new(crate::hooks::HookEvent::PreToolUse, &session.id)
                    .with_tool(
                        tool_call.name.to_string(),
                        tool_call
                            .arguments
                            .as_ref()
                            .map(|a| serde_json::Value::Object(a.clone())),
                    )
                    .with_working_dir(session.working_dir.to_string_lossy().to_string());
            if let crate::hooks::HookDecision::Deny { reason, plugin } = self
                .hook_manager
                .emit_blocking(
                    crate::hooks::HookEvent::PreToolUse,
                    ctx,
                    self.turn_recorder().as_ref(),
                    &request_id,
                )
                .await
            {
                tracing::Span::current().record("error.type", "hook_denied");
                if let Some(tool_timer) = tool_timer {
                    tool_timer.deny();
                }
                return (
                    request_id,
                    Err(ErrorData::new(
                        ErrorCode::INTERNAL_ERROR,
                        format!(
                            "Tool call denied by policy hook `{plugin}`: {reason}. \
                             Do not retry; this is a policy denial, not a transient failure."
                        ),
                        None,
                    )),
                );
            }
        }

        let tool_input_for_extended = tool_call
            .arguments
            .as_ref()
            .map(|a| serde_json::Value::Object(a.clone()));
        self.emit_pre_tool_extended_hooks(
            &tool_call.name,
            tool_input_for_extended.as_ref(),
            session,
        )
        .await;

        if tool_call.name == FINAL_OUTPUT_TOOL_NAME {
            return if let Some(final_output_tool) = self.final_output_tool.lock().await.as_mut() {
                let result = final_output_tool.execute_tool_call(tool_call.clone()).await;
                (
                    request_id,
                    Ok(self.with_post_tool_hook(
                        result,
                        &tool_call,
                        session,
                        tool_call_id.clone(),
                        tool_timer,
                    )),
                )
            } else {
                tracing::Span::current().record("error.type", "tool_execution_error");
                if let Some(tool_timer) = tool_timer {
                    tool_timer.fail("internal_error");
                }
                (
                    request_id,
                    Err(ErrorData::new(
                        ErrorCode::INTERNAL_ERROR,
                        "Final output tool not defined".to_string(),
                        None,
                    )),
                )
            };
        }

        let ctx = super::tool_execution::ToolCallContext::new(
            session.id.clone(),
            Some(session.working_dir.clone()),
            Some(request_id.clone()),
        )
        .with_turn_recorder(self.turn_recorder())
        .with_replay_cursor(self.replay_cursor())
        .with_permission_checked(true);

        debug!("WAITING_TOOL_START: {}", tool_call.name);
        let result: ToolCallResult = if self.is_frontend_tool(&tool_call.name).await {
            ToolCallResult::from(Err(ErrorData::new(
                ErrorCode::INTERNAL_ERROR,
                "Frontend tool execution required".to_string(),
                None,
            )))
        } else {
            let result = self
                .extension_manager
                .dispatch_tool_call(
                    &ctx,
                    tool_call.clone(),
                    cancellation_token.unwrap_or_default(),
                )
                .await;
            result.unwrap_or_else(|error_data| {
                #[cfg(feature = "telemetry")]
                crate::posthog::emit_error(
                    "tool_execution_failed",
                    &format!("{}: {}", tool_call.name, error_data),
                );
                ToolCallResult::from(Err(error_data))
            })
        };

        debug!("WAITING_TOOL_END: {}", tool_call.name);

        (
            request_id,
            Ok(self.with_post_tool_hook(
                result,
                &tool_call,
                session,
                tool_call_id.clone(),
                tool_timer,
            )),
        )
    }

    /// Save current extension state to session metadata
    /// Should be called after any extension add/remove operation
    pub async fn save_extension_state(&self, session: &SessionConfig) -> Result<()> {
        let extensions_state =
            EnabledExtensionsState::new(self.extension_configs_for_persistence().await);

        let session_manager = self.config.session_manager.clone();
        let mut session_data = session_manager.get_session(&session.id, false).await?;

        if let Err(e) = extensions_state.to_extension_data(&mut session_data.extension_data) {
            warn!("Failed to serialize extension state: {}", e);
            return Err(anyhow!("Extension state serialization failed: {}", e));
        }

        session_manager
            .update(&session.id)
            .extension_data(session_data.extension_data)
            .apply()
            .await?;

        Ok(())
    }

    /// Save current extension state to session by session_id
    pub async fn persist_extension_state(&self, session_id: &str) -> Result<()> {
        let extensions_state =
            EnabledExtensionsState::new(self.extension_configs_for_persistence().await);

        let session_manager = self.config.session_manager.clone();
        let session = session_manager.get_session(session_id, false).await?;
        let mut extension_data = session.extension_data.clone();

        extensions_state
            .to_extension_data(&mut extension_data)
            .map_err(|e| anyhow!("Failed to serialize extension state: {}", e))?;

        session_manager
            .update(session_id)
            .extension_data(extension_data)
            .apply()
            .await?;

        Ok(())
    }

    /// Load extensions from session into the agent
    /// Skips extensions that are already loaded
    /// Uses the session's working_dir for extension initialization
    pub async fn load_extensions_from_session(
        self: &Arc<Self>,
        session: &Session,
    ) -> Vec<ExtensionLoadResult> {
        let session_extensions =
            EnabledExtensionsState::from_extension_data(&session.extension_data);
        let enabled_configs = match session_extensions {
            Some(state) => state.extensions,
            None => {
                tracing::warn!(
                    "No extensions found in session {}. This is unexpected.",
                    session.id
                );
                return vec![];
            }
        };

        let session_id = session.id.clone();

        let extension_futures = enabled_configs
            .into_iter()
            .map(|config| {
                let config_clone = config.clone();
                let agent_ref = self.clone();
                let session_id_clone = session_id.clone();

                async move {
                    let name = config_clone.name().to_string();

                    if agent_ref
                        .extension_manager
                        .is_extension_enabled(&name)
                        .await
                    {
                        tracing::debug!("Extension {} already loaded, skipping", name);
                        return ExtensionLoadResult {
                            name,
                            success: true,
                            error: None,
                        };
                    }

                    match agent_ref
                        .add_extension_inner(config_clone, &session_id_clone)
                        .await
                    {
                        Ok(_) => ExtensionLoadResult {
                            name,
                            success: true,
                            error: None,
                        },
                        Err(e) => {
                            let error_msg = e.to_string();
                            warn!("Failed to load extension {}: {}", name, error_msg);
                            ExtensionLoadResult {
                                name,
                                success: false,
                                error: Some(error_msg),
                            }
                        }
                    }
                }
            })
            .collect::<Vec<_>>();

        let results = futures::future::join_all(extension_futures).await;

        // Persist once after all extensions are loaded
        if results.iter().any(|r| r.success) {
            if let Err(e) = self.persist_extension_state(&session_id).await {
                warn!("Failed to persist extension state after bulk load: {}", e);
            }
        }

        results
    }

    pub async fn add_extension(
        &self,
        extension: ExtensionConfig,
        session_id: &str,
    ) -> ExtensionResult<()> {
        self.add_extension_inner(extension, session_id).await?;

        // Persist extension state after successful add
        self.persist_extension_state(session_id)
            .await
            .map_err(|e| {
                error!("Failed to persist extension state: {}", e);
                crate::agents::extension::ExtensionError::SetupError(format!(
                    "Failed to persist extension state: {}",
                    e
                ))
            })?;

        Ok(())
    }

    /// Load multiple extensions in parallel, persisting state once at the end.
    ///
    /// Unlike `add_extension`, this avoids per-extension persistence and acquires
    /// the container lock once upfront to prevent serialisation of the parallel futures.
    pub async fn add_extensions_bulk(
        self: &Arc<Self>,
        extensions: Vec<ExtensionConfig>,
        session_id: &str,
    ) -> anyhow::Result<Vec<ExtensionLoadResult>> {
        let working_dir = match self
            .config
            .session_manager
            .get_session(session_id, false)
            .await
        {
            Ok(session) => Some(session.working_dir),
            Err(e) => {
                warn!("Failed to get session for bulk load: {}", e);
                None
            }
        };
        let container = self.container.lock().await.clone();

        let extension_futures = extensions
            .into_iter()
            .map(|config| {
                let ext_manager = Arc::clone(&self.extension_manager);
                let working_dir = working_dir.clone();
                let container = container.clone();
                let sid = session_id.to_string();

                async move {
                    let name = config.name().to_string();
                    match ext_manager
                        .add_extension(config, working_dir, container.as_ref(), Some(&sid))
                        .await
                    {
                        Ok(_) => ExtensionLoadResult {
                            name,
                            success: true,
                            error: None,
                        },
                        Err(e) => {
                            let error_msg = e.to_string();
                            warn!("Failed to load extension {}: {}", name, error_msg);
                            ExtensionLoadResult {
                                name,
                                success: false,
                                error: Some(error_msg),
                            }
                        }
                    }
                }
            })
            .collect::<Vec<_>>();

        let results = futures::future::join_all(extension_futures).await;

        if results.iter().any(|r| r.success) {
            self.persist_extension_state(session_id).await?;
        }

        Ok(results)
    }

    async fn add_extension_inner(
        &self,
        extension: ExtensionConfig,
        session_id: &str,
    ) -> ExtensionResult<()> {
        let session = self
            .config
            .session_manager
            .get_session(session_id, false)
            .await
            .map_err(|e| {
                crate::agents::extension::ExtensionError::SetupError(format!(
                    "Failed to get session '{}': {}",
                    session_id, e
                ))
            })?;
        let working_dir = Some(session.working_dir);

        match &extension {
            ExtensionConfig::Frontend { .. } => {
                self.insert_frontend_extension(extension.clone()).await;
            }
            _ => {
                let container = self.container.lock().await;
                self.extension_manager
                    .add_extension(
                        extension.clone(),
                        working_dir,
                        container.as_ref(),
                        Some(session_id),
                    )
                    .await?;
            }
        }

        Ok(())
    }

    pub async fn list_tools(&self, session_id: &str, extension_name: Option<String>) -> Vec<Tool> {
        let mut prefixed_tools = self
            .extension_manager
            .get_prefixed_tools(session_id, extension_name.clone())
            .await
            .unwrap_or_default();

        prefixed_tools.extend(
            self.frontend_tools_for_extension(extension_name.as_deref())
                .await,
        );

        if extension_name.is_none() {
            if let Some(final_output_tool) = self.final_output_tool.lock().await.as_ref() {
                prefixed_tools.push(final_output_tool.tool());
            }
        }

        prefixed_tools
    }

    pub async fn remove_extension(&self, name: &str, session_id: &str) -> Result<()> {
        self.extension_manager.remove_extension(name).await?;
        self.remove_frontend_extension(name).await;

        // Persist extension state after successful removal
        self.persist_extension_state(session_id)
            .await
            .map_err(|e| {
                error!("Failed to persist extension state: {}", e);
                anyhow!("Failed to persist extension state: {}", e)
            })?;

        Ok(())
    }

    pub async fn list_extensions(&self) -> Vec<String> {
        let mut extensions = self
            .extension_manager
            .list_extensions()
            .await
            .expect("Failed to list extensions");
        extensions.extend(
            self.frontend_extension_configs()
                .await
                .into_iter()
                .map(|config| config.name()),
        );
        extensions
    }

    pub async fn get_extension_configs(&self) -> Vec<ExtensionConfig> {
        self.extension_configs_for_persistence().await
    }

    pub async fn subagent_snapshot(&self) -> Vec<SubagentTaskSnapshot> {
        self.extension_manager.subagent_snapshot().await
    }

    pub async fn cancel_subagent(&self, task_id: &str) -> bool {
        self.extension_manager.cancel_subagent(task_id).await
    }

    /// Stops the background processes started through this agent's shell
    /// tool; returns their ids. Called where a session ends.
    pub async fn shutdown_processes(&self) -> Vec<String> {
        self.extension_manager.shutdown_processes().await
    }

    pub async fn process_snapshot(&self, session_id: &str) -> Vec<ProcessSnapshot> {
        self.extension_manager.process_snapshot(session_id).await
    }

    /// Output for the developer's view; the model's read cursor stays put.
    pub async fn process_output(
        &self,
        session_id: &str,
        id: &str,
        since: u64,
        max_lines: usize,
    ) -> Option<ProcessOutput> {
        self.extension_manager
            .process_output(session_id, id, since, max_lines)
            .await
    }

    /// The developer stops a background process. No tool call is made, so
    /// nothing is journaled or judged as the model's; the model reads
    /// "stopped by the user" in the process state.
    pub async fn stop_process(&self, session_id: &str, id: &str) -> bool {
        self.extension_manager.stop_process(session_id, id).await
    }

    /// Handle a confirmation response for a tool request
    pub async fn handle_confirmation(
        &self,
        request_id: String,
        confirmation: PermissionConfirmation,
    ) {
        self.handle_confirmation_with_note(request_id, confirmation, None)
            .await
    }

    /// A confirmation whose denial carries `note` to the model as part of the
    /// call's result, in both loops and in a replay of the session.
    pub async fn handle_confirmation_with_note(
        &self,
        request_id: String,
        confirmation: PermissionConfirmation,
        note: Option<String>,
    ) {
        let note = note.filter(|_| !confirmation.permission.allows_execution());
        let note = match note {
            Some(note) if self.denial_notes_reach_model().await => Some(note),
            _ => None,
        };
        self.log_approval_event(&request_id, &confirmation, note.as_deref())
            .await;
        if let Some(note) = note {
            self.tool_confirmation_router
                .set_denial_note(&request_id, note);
        }

        let provider = self.provider.lock().await.clone();
        if let Some(provider) = provider.as_ref() {
            if provider.permission_routing() == PermissionRouting::ActionRequired
                && provider
                    .handle_permission_confirmation(&request_id, &confirmation)
                    .await
            {
                self.tool_confirmation_router.take_denial_note(&request_id);
                return;
            }
        }
        if !self
            .tool_confirmation_router
            .deliver(request_id.clone(), confirmation)
            .await
        {
            self.tool_confirmation_router.take_denial_note(&request_id);
            error!("Failed to deliver confirmation");
        }
    }

    /// Whether the reason given with a denial reaches the model. A provider
    /// that takes the confirmation itself (`claude_code`, ACP) has no field
    /// for it: the reason is dropped there, and a front end must say so.
    pub async fn denial_notes_reach_model(&self) -> bool {
        self.provider.lock().await.as_ref().is_none_or(|provider| {
            provider.permission_routing() != PermissionRouting::ActionRequired
        })
    }

    /// Appends an `approval` event to the log for the session/turn most
    /// recently opened by `reply()` — the only place `handle_confirmation`
    /// (no `session_id` parameter of its own) can find one. `tool_name` is
    /// omitted: it isn't resolvable from `PermissionConfirmation` or
    /// `ToolConfirmationRouter` at this layer without plumbing it in from
    /// `tool_execution.rs`, out of scope here. Never fails the confirmation.
    async fn log_approval_event(
        &self,
        request_id: &str,
        confirmation: &PermissionConfirmation,
        denial_note: Option<&str>,
    ) {
        if self.is_replay() {
            return;
        }
        let Some(session_id) = self.current_session_id.lock().await.clone() else {
            warn!(
                %request_id,
                "event log: no active session for approval, skipping"
            );
            return;
        };
        let turn_seq = self
            .current_turn_seq
            .load(std::sync::atomic::Ordering::SeqCst);
        if turn_seq < 0 {
            // `resolve_turn_seq` returned `None` for the active turn (its
            // `next_turn_seq` lookup failed) — there is no journaled turn to
            // attach this approval to, so skip rather than write a stray row
            // under the `-1` sentinel.
            warn!(
                %request_id,
                "event log: no journaled turn for approval, skipping"
            );
            return;
        }
        let mut payload = serde_json::json!({
            "request_id": request_id,
            "permission": confirmation.permission,
        });
        if let Some(note) = denial_note {
            payload["denial_note"] = serde_json::Value::String(note.to_string());
        }
        let payload = payload.to_string();
        if let Err(error) = self
            .config
            .session_manager
            .append_event(&session_id, turn_seq, "approval", &payload)
            .await
        {
            warn!(?error, "event log append failed for approval");
        }
    }

    pub async fn supports_action_required_permissions(&self) -> bool {
        if let Some(provider) = self.provider.lock().await.as_ref() {
            return provider.permission_routing() == PermissionRouting::ActionRequired;
        }
        false
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn create_state_machine(
        &self,
        provider: Arc<dyn Provider>,
        model_config: kaji_providers::model::ModelConfig,
        context_limit: usize,
        max_turns: Option<u32>,
        cancel: CancellationToken,
        steer_queue: SteerQueue,
        keeps_unattributed_reasoning: bool,
    ) -> StateMachine<'_> {
        let max_turns = max_turns.unwrap_or_else(|| {
            Config::global()
                .get_param::<u32>("KAJI_MAX_TURNS")
                .unwrap_or(DEFAULT_MAX_TURNS)
        });
        let retry_timeout = Config::global()
            .get_param::<u64>("KAJI_RECIPE_RETRY_TIMEOUT_SECONDS")
            .unwrap_or(DEFAULT_RETRY_TIMEOUT_SECONDS);
        let on_failure_timeout = Config::global()
            .get_param::<u64>("KAJI_RECIPE_ON_FAILURE_TIMEOUT_SECONDS")
            .unwrap_or(DEFAULT_ON_FAILURE_TIMEOUT_SECONDS);
        #[cfg(test)]
        let stop_hook_block_cap = self.stop_hook_block_cap_override.unwrap_or_else(|| {
            Config::global()
                .get_param::<u32>("KAJI_STOP_HOOK_BLOCK_CAP")
                .unwrap_or(DEFAULT_STOP_HOOK_BLOCK_CAP)
        });
        #[cfg(not(test))]
        let stop_hook_block_cap = Config::global()
            .get_param::<u32>("KAJI_STOP_HOOK_BLOCK_CAP")
            .unwrap_or(DEFAULT_STOP_HOOK_BLOCK_CAP);
        let compaction_threshold = Config::global()
            .get_param::<f64>("KAJI_AUTO_COMPACT_THRESHOLD")
            .unwrap_or(DEFAULT_COMPACTION_THRESHOLD);
        let tool_call_cutoff = Config::global()
            .get_param::<usize>("KAJI_TOOL_CALL_CUTOFF")
            .unwrap_or_else(|_| {
                crate::context_mgmt::compute_tool_call_cutoff(context_limit, compaction_threshold)
            });
        let tool_pair_compaction_enabled = (crate::context_mgmt::tool_pair_summarization_enabled()
            || self.is_replay())
            && !provider.manages_own_context();

        let operations: Vec<Arc<dyn Operation + '_>> = vec![
            Arc::new(SteerOperation::new(steer_queue, self.hook_manager.clone())),
            Arc::new(MaxTurnsOperation::new(max_turns)),
            Arc::new(RepetitionOperation::new(
                super::repetition::max_tool_repetitions(),
            )),
            Arc::new(BangShellOperation::new()),
            Arc::new(
                CompactionOperation::new(
                    provider.clone(),
                    model_config.clone(),
                    context_limit,
                    compaction_threshold,
                )
                .with_turn_recorder(self.turn_recorder())
                .with_replay_source(self.replay_source()),
            ),
            Arc::new(
                ToolPairCompactionOperation::new(
                    provider.clone(),
                    model_config.clone(),
                    tool_call_cutoff,
                    tool_pair_compaction_enabled,
                )
                .with_turn_recorder(self.turn_recorder())
                .with_replay_source(self.replay_source()),
            ),
            Arc::new(
                ToolApprovalOperation::new(&self.current_kaji_mode, &self.tool_inspection_manager)
                    .with_extension_manager(self.extension_manager.clone())
                    .with_confirmation_router(&self.tool_confirmation_router)
                    .with_turn_recorder(self.turn_recorder())
                    .with_replay_source(self.replay_source()),
            ),
            Arc::new(DoctorOperation),
            Arc::new(ProjectOperation),
            Arc::new(SkillOperation),
            Arc::new(RecipeOperation),
            Arc::new(
                ToolExecutionOperation::new(
                    &self.current_kaji_mode,
                    self.extension_manager.clone(),
                    self.hook_manager.clone(),
                )
                .with_turn_recorder(self.turn_recorder())
                .with_replay_source(self.replay_source()),
            ),
            Arc::new(UnknownToolOperation),
            Arc::new(RetryOperation::new(
                &self.goal,
                &self.grind,
                std::time::Duration::from_secs(retry_timeout),
                std::time::Duration::from_secs(on_failure_timeout),
            )),
            Arc::new(
                StopHookOperation::new(self.hook_manager.clone(), stop_hook_block_cap)
                    .with_turn_recorder(self.turn_recorder()),
            ),
            Arc::new(ExitOnErrorOperation),
        ];
        let inference = Arc::new(
            InferenceRunner::new(
                provider,
                model_config,
                self.extension_manager.clone(),
                &self.current_kaji_mode,
                &self.prompt_manager,
                &self.tool_inspection_manager,
                &self.frontend_instructions,
            )
            .with_idgen(self.idgen.clone())
            .with_turn_recorder(self.turn_recorder())
            .with_replay(self.is_replay())
            .with_replay_source(self.replay_source())
            .with_model_lock(self.config.model_lock.clone())
            .with_cascade_switch(self.cascade_switch.clone())
            .with_unattributed_reasoning(keeps_unattributed_reasoning),
        );
        let mut command_handlers = operations.clone();
        command_handlers.push(inference.clone());
        let command_operation: Arc<dyn Operation + '_> =
            Arc::new(SlashCommandOperation::new(command_handlers));
        let parent_mode: Option<Arc<dyn Operation + '_>> = (!self.is_replay()).then(|| {
            Arc::new(ParentModeOperation::new(
                self.config.session_manager.clone(),
                &self.own_kaji_mode,
                &self.current_kaji_mode,
            )) as Arc<dyn Operation + '_>
        });
        let operations: Vec<_> = parent_mode
            .into_iter()
            .chain(std::iter::once(command_operation))
            .chain(operations)
            .collect();

        let steps = operations
            .into_iter()
            .map(Step::Operation)
            .chain(std::iter::once(Step::Inference(inference)))
            .collect();

        StateMachine::new(steps, cancel)
            .with_hook_manager(self.hook_manager.clone())
            .with_idgen(self.idgen.clone())
            .with_replay(self.is_replay())
    }

    pub(crate) async fn reply_with_state_machine(
        &self,
        user_message: Message,
        session_config: SessionConfig,
        cancel_token: Option<CancellationToken>,
    ) -> Result<BoxStream<'_, Result<AgentEvent>>> {
        let session_manager = self.config.session_manager.clone();
        let cancel = cancel_token.unwrap_or_default();
        let session_id = session_config.id.clone();

        // La session doit exister avant que le tour ne s'ouvre : son absence
        // remonte ici plutôt qu'au milieu de la boucle.
        session_manager.get_session(&session_id, false).await?;
        if let Some(schedule_id) = session_config.schedule_id.clone() {
            session_manager
                .update(&session_id)
                .schedule_id(Some(schedule_id))
                .apply()
                .await?;
        }
        session_manager
            .add_message(&session_config.id, &user_message)
            .await?;

        let provider = self
            .provider
            .lock()
            .await
            .clone()
            .ok_or_else(|| anyhow!("Provider not set"))?;

        // Le nommage part dans un `tokio::spawn` : au rejeu il courrait avec
        // la boucle pour le même journal, deux rejeux pouvant diverger selon
        // qui gagne. Il ne produit qu'un titre de session — rien à rejouer.
        if !self.config.disable_session_naming && !self.is_replay() {
            let manager = session_manager.clone();
            let tx = self.config.session_name_update_tx.clone();
            let id = session_id.clone();
            let provider = provider.clone();
            tokio::spawn(async move {
                match manager.maybe_update_name(&id, provider).await {
                    Ok(Some(update)) => {
                        if let Some(tx) = tx {
                            if tx.send(update).is_err() {
                                tracing::warn!("Failed to publish generated session name");
                            }
                        }
                    }
                    Ok(None) => {}
                    Err(e) => tracing::warn!("Failed to generate session description: {}", e),
                }
            });
        }

        let model_config = self.model_config_for_session(&session_id).await?;
        let model_config_name = model_config.model_name.clone();
        let provider_name = provider.get_name().to_string();

        let context_limit = provider
            .get_context_limit(&model_config)
            .await
            .unwrap_or_else(|_| model_config.context_limit());
        let steer_queue = self.steer_queue(&session_id).await;
        let keeps_unattributed_reasoning = !self.provider_switched(&session_id).await;
        let machine = self.create_state_machine(
            provider,
            model_config,
            context_limit,
            session_config.max_turns,
            cancel.clone(),
            steer_queue,
            keeps_unattributed_reasoning,
        );
        let reply_span = tracing::Span::current();
        reply_span.record("gen_ai.request.model", model_config_name.as_str());
        reply_span.record("gen_ai.provider.name", provider_name.as_str());

        Ok(Box::pin(
            event_stream(cancel, self.idgen.clone(), move |emit| async move {
                machine
                    .run(session_manager.as_ref(), &session_id, &emit)
                    .await
                    .map(drop)
            })
            .instrument(reply_span),
        ))
    }

    /// Resolves the event-log `turn_seq` for a reply from the raw
    /// `next_turn_seq(...).await` result. `Ok` means the counter query
    /// succeeded and the turn will be journaled; `Err` (SQLITE_BUSY, pool
    /// exhaustion, I/O) is downgraded to a warning and `None` — the event
    /// log is an observability feature, so a failed lookup here must never
    /// abort the turn (see docs/superpowers/specs/2026-08-12-event-log-design.md).
    /// Kept free of `self`/IO so the branch is directly unit-testable
    /// without fault-injecting the SQLite pool.
    fn resolve_turn_seq(next_turn_seq: Result<i64>) -> Option<i64> {
        match next_turn_seq {
            Ok(seq) => Some(seq),
            Err(error) => {
                warn!(
                    ?error,
                    "event log: next_turn_seq failed, turn not journaled"
                );
                None
            }
        }
    }

    /// Capture v2 du tour ouvert par le dernier `reply()`, telle que la boucle
    /// legacy la consomme. La boucle state machine reçoit la même valeur au
    /// montage de sa machine (`create_state_machine`).
    pub(crate) fn turn_recorder(&self) -> Option<Arc<TurnRecorder>> {
        self.current_turn_recorder.lock().unwrap().clone()
    }

    /// Gates whether the upcoming turn should be checkpointed: `None` skips
    /// it entirely. Sourced from `session_id`'s own persisted `working_dir`
    /// (`Session::working_dir`) — never `std::env::current_dir()`, which is
    /// process-wide, mutable state that can legitimately diverge from the
    /// directory a resumed session's conversation is actually about (see
    /// `wire_checkpoint_store`, which wires the store itself the same way).
    /// Falls back to `current_dir()` — with a `warn!` — only when the
    /// session lookup itself fails; best-effort like `resolve_turn_seq`,
    /// since a lookup failure here must never fail the turn. Tests inject a
    /// project via `set_checkpoint_store_for_test` instead of exercising
    /// the real session lookup.
    async fn checkpoint_project(&self, session_id: &str) -> Option<PathBuf> {
        #[cfg(test)]
        if let Some(project) = &self.checkpoint_project_override {
            return Some(project.clone());
        }

        match self
            .config
            .session_manager
            .get_session(session_id, false)
            .await
        {
            Ok(session) => Some(session.working_dir),
            Err(error) => {
                warn!(
                    ?error,
                    session_id = %session_id,
                    "checkpoint: could not read session working_dir, falling back to process cwd"
                );
                match std::env::current_dir() {
                    Ok(dir) => Some(dir),
                    Err(cwd_error) => {
                        warn!(
                            ?cwd_error,
                            "checkpoint: could not resolve current_dir either, skipping snapshot"
                        );
                        None
                    }
                }
            }
        }
    }

    /// Downgrades a checkpoint snapshot's `Result` to `Option`, exactly like
    /// `resolve_turn_seq` above downgrades the event log's turn counter — a
    /// checkpoint is a recoverability nicety, not a turn precondition. Never
    /// route `store.snapshot(...)` through `?`: a failed or slow `git add -A`
    /// (disk full, index lock, huge untracked tree) must warn and let the
    /// turn continue rather than abort it — the same mistake the Major
    /// `next_turn_seq` bug made and `resolve_turn_seq` fixed the same day
    /// (premortem PM4, `09 - Meta/premortems/kaji-checkpoints-2026-08-12.md`
    /// in the Shosoin vault; enforced by `a_failed_snapshot_does_not_abort_the_turn`).
    fn resolve_checkpoint_snapshot(
        snapshot: Result<(CheckpointId, String)>,
    ) -> Option<(CheckpointId, String)> {
        match snapshot {
            Ok(result) => Some(result),
            Err(error) => {
                warn!(
                    ?error,
                    "checkpoint: snapshot failed, turn continues without one"
                );
                None
            }
        }
    }

    /// Snapshots the working tree for `session_id`'s upcoming turn and
    /// journals it as a `checkpoint` event. Called once per turn, right
    /// after the `turn_start` event is appended in `reply()`'s envelope, so
    /// the tree it captures reflects state *before* the turn's own tool
    /// calls run: `captured: "pre_turn"` in the payload names that
    /// explicitly (premortem PM1 — moving this call to `turn_end` would
    /// silently invert what `/restore <turn>` undoes).
    ///
    /// `boundary_message_id` is `session_manager`'s last persisted message
    /// at this point, which already includes this turn's own user message
    /// (`reply_impl` persists it before this envelope ever runs, so it is
    /// always the most recent row by the time we get here). Restore's
    /// conversation truncation keys off that message id rather than a
    /// timestamp, so the mapping survives compaction rewriting `messages`
    /// (premortem PM3).
    ///
    /// `store.snapshot(...)` is synchronous `std::process::Command` I/O
    /// (`subprocess::git_command()`), so it runs inside `spawn_blocking` to
    /// avoid stalling the async executor. Entirely non-fatal end to end: see
    /// `resolve_checkpoint_snapshot`. Takes no `project` parameter: `store`
    /// already resolved and pinned its own work-tree once in
    /// `CheckpointStore::for_project` (see that type's doc comment), so
    /// every git operation it runs targets that path regardless of what
    /// caller invokes it — `checkpoint_project` only decides *whether* to
    /// call this at all, not where it writes.
    ///
    /// Deliberately fully awaited by the caller before `reply()`'s stream
    /// yields its first event, rather than detached into a background task
    /// (premortem PM4(b), `09 - Meta/premortems/kaji-checkpoints-2026-08-12.md`
    /// in the Shosoin vault). This is a considered trade-off, not an
    /// oversight: `captured: "pre_turn"` below is only true if the snapshot
    /// finishes staging the tree *before* this turn's own tool calls can
    /// mutate it — a detached snapshot would race the turn's tool
    /// execution and could capture a partially-mutated tree, silently
    /// corrupting what `/restore <turn>` undoes. `git add -A` respects
    /// `.gitignore`, so the common case (a normal repo with `target/`,
    /// `node_modules/`, etc. ignored — this repo included) stays fast; the
    /// worst-case multi-second scan only hits projects with large
    /// *non-gitignored* directories, which is a project misconfiguration
    /// this store can't fix for them. Correctness of the undo boundary
    /// outweighs that bounded, mitigable latency cost.
    async fn snapshot_checkpoint(
        session_manager: &SessionManager,
        store: Arc<CheckpointStore>,
        session_id: &str,
        turn_seq: i64,
    ) {
        let boundary_message_id = match session_manager.last_message_id(session_id).await {
            Ok(id) => id,
            Err(error) => {
                warn!(
                    ?error,
                    "checkpoint: last_message_id lookup failed, boundary will be null"
                );
                None
            }
        };

        let label = format!("turn-{turn_seq}");
        let snapshot = tokio::task::spawn_blocking(move || store.snapshot(&label))
            .await
            .unwrap_or_else(|join_error| {
                Err(anyhow!("checkpoint snapshot task panicked: {join_error}"))
            });

        let Some((checkpoint_id, tree_sha)) = Self::resolve_checkpoint_snapshot(snapshot) else {
            return;
        };

        let payload = serde_json::json!({
            "checkpoint_id": checkpoint_id.0,
            "tree_sha": tree_sha,
            "captured": "pre_turn",
            "boundary_message_id": boundary_message_id,
        })
        .to_string();

        if let Err(error) = session_manager
            .append_event(session_id, turn_seq, "checkpoint", &payload)
            .await
        {
            warn!(?error, "event log append failed for checkpoint");
        }
    }

    #[instrument(
        skip(self, user_message, session_config, cancel_token),
        fields(
            user_message,
            trace_input,
            trace_output = tracing::field::Empty,
            session.id = %session_config.id,
            session.user = %crate::telemetry_policy::user_hash(),
            session.host = %crate::session_context::session_host(),
            session.agent_type = "kaji",
            gen_ai.operation.name = "invoke_agent",
            gen_ai.conversation.id = %session_config.id,
            gen_ai.provider.name = tracing::field::Empty,
            gen_ai.request.model = tracing::field::Empty,
            gen_ai.input.messages = tracing::field::Empty,
            gen_ai.output.messages = tracing::field::Empty,
            gen_ai.usage.input_tokens = tracing::field::Empty,
            gen_ai.usage.output_tokens = tracing::field::Empty,
        )
    )]
    pub async fn reply(
        &self,
        user_message: Message,
        session_config: SessionConfig,
        cancel_token: Option<CancellationToken>,
    ) -> Result<BoxStream<'_, Result<AgentEvent>>> {
        let session_id = session_config.id.clone();
        crate::agents::cascade::start_turn(&self.cascade_switch);
        let query_preview = truncate_query_preview(&agent_visible_message_text(&user_message), 200);
        let kaji_mode = *self.current_kaji_mode.lock().await;

        // Single insertion point for the append-only event log: `reply()` is where the
        // legacy loop and the state-machine path (dispatched inside `reply_impl`) converge,
        // so wrapping here gives parity between both by construction — see
        // docs/superpowers/specs/2026-08-12-event-log-design.md. `turn_seq` is `None`
        // when the lookup itself failed (see `resolve_turn_seq`): the envelope below
        // then skips every append for this turn but still streams normally.
        let turn_seq =
            Self::resolve_turn_seq(self.config.session_manager.next_turn_seq(&session_id).await);
        self.current_turn_seq
            .store(turn_seq.unwrap_or(-1), std::sync::atomic::Ordering::SeqCst);
        *self.current_session_id.lock().await = Some(session_id.clone());
        // Le tour rejoué relit ce journal, il ne l'écrit pas : `journal_seq`
        // porte le `turn_seq` tant qu'on enregistre et vaut `None` en replay.
        // Capture v2 et appends de l'enveloppe y sont déjà conditionnés, donc
        // ce seul point ferme l'ensemble — aucun site d'écriture ne peut être
        // oublié (spec docs/superpowers/specs/2026-08-27-event-log-v2-replay-exact-design.md,
        // S3 « hermétique par construction »).
        let journal_seq = turn_seq.filter(|_| !self.is_replay());
        // Même point unique pour l'horloge : le tour rejoué porte l'estampille
        // enregistrée dans son prompt système, au lieu de relire le mur.
        if let Some(read) = self.replay_source().and_then(|source| source.clock_read()) {
            self.prompt_manager
                .lock()
                .await
                .set_clock(&crate::replay::clock::FixedClock::new(read));
        }
        *self.current_turn_recorder.lock().unwrap() = journal_seq.map(|turn_seq| {
            Arc::new(TurnRecorder::new(
                self.config.session_manager.clone(),
                session_id.clone(),
                turn_seq,
            ))
        });
        // Les hooks de cycle de vie qui écrivent dans le prompt tournent ici :
        // `reply()` est le point où les deux boucles convergent, et le seul
        // qui précède la persistance du message d'ouverture. Le prompt réécrit
        // est donc celui que la conversation garde, celui que le journal porte
        // sous `message`, et celui que le tour envoie au modèle — aucune des
        // deux boucles n'a de variante à appliquer (parité par construction).
        let user_message = self.apply_prompt_hooks(&session_id, user_message).await;

        // Les ids de message du tour, à l'enregistrement comme au rejeu.
        // L'enregistrement les dérive de sa propre session ; le rejeu tourne
        // dans une session dérivée mais sous la graine du journal source
        // (`log_meta.idgen_seed`, imposée par `set_idgen`) et sous le tour
        // qu'il rejoue — sans quoi le journal porterait des ids que le rejeu
        // ne peut pas redonner (spec S1).
        self.idgen.begin_turn(
            &session_id,
            self.replay_source()
                .map(|source| source.turn())
                .or(turn_seq)
                .unwrap_or(-1),
        );

        // Le message qui ouvre le tour. Hors chemin des slash-commands la
        // boucle ne le rend jamais en `AgentEvent`, donc le journal ne le
        // porterait pas — et le rejeu n'aurait rien à réinjecter pour
        // redérouler le tour (`kaji replay`, `user_turns`). Il est nommé ici,
        // avant d'être sérialisé : le journal porte son id, et l'enveloppe
        // reconnaît la seconde émission du chemin des slash-commands.
        //
        // Le tour consomme toujours son premier id, servi ou non : au rejeu le
        // message d'ouverture revient du journal avec le sien, et sauter la
        // consommation décalerait d'un rang tous les ids du tour.
        let opening_id = self.idgen.next_message_id();
        let user_message = match user_message.id {
            Some(_) => user_message,
            None => user_message.with_id(opening_id),
        };
        let opening_message_id = user_message.id.clone();
        let opening_message = journal_seq.map(|_| serialize_event_payload(&user_message));

        let agent_loop = turn_loop(&user_message);
        let turn_cancel = cancel_token.clone();
        let turn_end_cancel = cancel_token.clone();
        let events = self
            .reply_impl(user_message, session_config, cancel_token)
            .await?;
        let replay = self.is_replay();
        let events = crate::error_journal::scoped(
            crate::error_journal::Scope {
                session_id: Arc::from(session_id.as_str()),
                agent_loop,
                replay,
            },
            events,
        );

        // This is the single live-event identity boundary. Callers that intentionally stream
        // multiple events for one logical message must assign their shared ID before this point.
        let idgen = self.idgen.clone();
        let events = events.map_ok(move |event| ensure_message_event_id(event, &idgen));

        let session_manager = self.config.session_manager.clone();
        let turn_start_payload = serde_json::json!({
            "query_preview": query_preview,
            "kaji_mode": kaji_mode,
        })
        .to_string();
        // The stamp every system prompt of this turn carries. `PromptManager`
        // freezes it at construction, so the turn reads the clock once and the
        // log carries that one value.
        let turn_recorder = self.turn_recorder();
        let clock_reads = vec![self
            .prompt_manager
            .lock()
            .await
            .current_date_timestamp()
            .to_string()];
        let turn_end_hooks = self.hook_manager.clone();
        // Un hook de fin de tour a besoin de savoir où il tourne, comme tous
        // les autres. La lecture n'est payée que s'il en existe un.
        let turn_end_working_dir = if turn_end_hooks.has_hooks(crate::hooks::HookEvent::TurnEnd) {
            self.config
                .session_manager
                .get_session(&session_id, false)
                .await
                .map(|session| session.working_dir.to_string_lossy().to_string())
                .unwrap_or_default()
        } else {
            String::new()
        };
        let checkpoint_store = self.checkpoint_store.clone();
        // Skip the session lookup entirely when no store is wired — true for
        // every non-TUI `build_session` caller and most tests — rather than
        // paying a per-turn DB round trip whose result would be discarded
        // immediately below.
        let checkpoint_project = if checkpoint_store.is_some() {
            self.checkpoint_project(&session_id).await
        } else {
            None
        };

        let session_notice = self.session_notice.lock().unwrap().take();
        Ok(Box::pin(async_stream::try_stream! {
            let mut turn_watch = (!replay).then(|| TurnWatch {
                agent_loop,
                session_id: session_id.clone(),
                cancel: turn_cancel,
                ended: false,
            });
            if let Some(notice) = session_notice {
                yield AgentEvent::Message(notice);
            }
            if let Some(turn_seq) = journal_seq {
                if let Err(error) = session_manager.append_log_meta_if_absent(&session_id).await {
                    warn!(?error, "event log append failed for log_meta");
                }

                if let Err(error) = session_manager
                    .append_event(&session_id, turn_seq, "turn_start", &turn_start_payload)
                    .await
                {
                    warn!(?error, "event log append failed for turn_start");
                }

                if let Some(payload) = opening_message {
                    if let Err(error) = session_manager
                        .append_event(&session_id, turn_seq, "message", &payload)
                        .await
                    {
                        warn!(?error, "event log append failed for the opening message");
                    }
                }

                crate::replay::record::record_clock_reads(turn_recorder.as_ref(), &clock_reads)
                    .await;

                if let (Some(store), Some(_project)) = (checkpoint_store, checkpoint_project) {
                    Self::snapshot_checkpoint(&session_manager, store, &session_id, turn_seq)
                        .await;
                }
            }

            tokio::pin!(events);
            let journal = journal_seq.map(|turn_seq| {
                EventJournal::spawn(session_manager.clone(), session_id.clone(), turn_seq)
            });
            // Events wait here until the journal has them. A write that stalls
            // may wait on a lock the turn holds, so the turn is polled again.
            let mut pending = std::collections::VecDeque::new();
            let mut stall = None;
            let mut end = None;
            loop {
                let step = match pending.front_mut() {
                    Some((_, written)) => {
                        let stall = stall
                            .get_or_insert_with(|| Box::pin(tokio::time::sleep(JOURNAL_STALL)));
                        let stalled = stall.is_elapsed();
                        tokio::select! {
                            biased;
                            _ = written => JournalStep::Written,
                            _ = stall.as_mut(), if !stalled => JournalStep::Stalled,
                            next = events.next(), if stalled && end.is_none() => {
                                JournalStep::Next(Box::new(next))
                            }
                        }
                    }
                    None if end.is_none() => JournalStep::Next(Box::new(events.next().await)),
                    None => break,
                };
                match step {
                    JournalStep::Written => {
                        stall = None;
                        if let Some((event, _)) = pending.pop_front() {
                            yield event;
                        }
                    }
                    JournalStep::Stalled => {}
                    JournalStep::Next(next) => match *next {
                        Some(Ok(event)) => {
                            let written = match &journal {
                                Some(journal)
                                    if !is_opening_message(&event, opening_message_id.as_deref()) =>
                                {
                                    journal.append(&event)
                                }
                                _ => EventJournal::skipped(),
                            };
                            pending.push_back((event, written));
                        }
                        Some(Err(error)) => end = Some(Err(error)),
                        None => end = Some(Ok(())),
                    },
                }
            }
            if let Some(journal) = journal {
                journal.close().await;
            }
            if let Some(watch) = turn_watch.take() {
                watch.ended();
            }
            match end {
                Some(Err(error)) => {
                    // The turn errored rather than completing normally — that is
                    // still a terminal state (unlike a dropped stream, which never
                    // reaches this point: the generator is torn down instead of
                    // polled again). Log turn_end before propagating so
                    // `last_turn_is_interrupted` doesn't mistake an errored turn for
                    // a crashed/killed one.
                    if let Some(turn_seq) = journal_seq {
                        let payload = turn_end_error_payload(&error);
                        if let Err(append_error) = session_manager
                            .append_event(&session_id, turn_seq, "turn_end", &payload)
                            .await
                        {
                            warn!(?append_error, "event log append failed for turn_end");
                        }
                    }
                    // Le hook de fin de tour accompagne la borne, pas le
                    // succès : un tour en erreur est une fin de tour, et un
                    // hook qui compte les tours ou libère une ressource
                    // raterait sinon exactement les cas qui comptent.
                    Self::emit_turn_end_hook(&turn_end_hooks, &session_id, &turn_end_working_dir)
                        .await;
                    Err(error)?;
                }
                _ => {
                    // Only reached on a clean end of the underlying stream. A dropped
                    // stream (crash/kill/cancel) skips this — that absence is exactly
                    // the "turn interrupted" signal `last_turn_is_interrupted` detects.
                    if let Some(turn_seq) = journal_seq {
                        let payload = if turn_end_cancel
                            .as_ref()
                            .is_some_and(CancellationToken::is_cancelled)
                        {
                            r#"{"outcome":"cancelled"}"#
                        } else {
                            "{}"
                        };
                        if let Err(error) = session_manager
                            .append_event(&session_id, turn_seq, "turn_end", payload)
                            .await
                        {
                            warn!(?error, "event log append failed for turn_end");
                        }
                    }
                    Self::emit_turn_end_hook(&turn_end_hooks, &session_id, &turn_end_working_dir)
                        .await;
                }
            }
        }))
    }

    async fn reply_impl(
        &self,
        user_message: Message,
        session_config: SessionConfig,
        cancel_token: Option<CancellationToken>,
    ) -> Result<BoxStream<'_, Result<AgentEvent>>> {
        let session_manager = self.config.session_manager.clone();

        let message_text_for_trace = agent_visible_message_text(&user_message);
        tracing::Span::current().record("user_message", message_text_for_trace.as_str());
        tracing::Span::current().record("trace_input", message_text_for_trace.as_str());
        if gen_ai_telemetry::capture_message_content() {
            tracing::Span::current().record(
                "gen_ai.input.messages",
                gen_ai_telemetry::simple_input_json(&message_text_for_trace).as_str(),
            );
        }

        for content in &user_message.content {
            if let MessageContent::ActionRequired(action_required) = content {
                if let ActionRequiredData::ElicitationResponse {
                    id,
                    user_data,
                    action,
                } = &action_required.data
                {
                    // Surface stale/cancelled/timed-out elicitations as a hard
                    // error so callers (e.g. the HTTP handler) can propagate
                    // failure to the client instead of silently reporting
                    // success while the blocked tool call stays unblocked.
                    // The success path returns an empty stream after the MCP
                    // server receives the user's accept/decline/cancel action.
                    let response = match action {
                        ElicitationAction::Accept => ElicitationOutcome::Accept(user_data.clone()),
                        ElicitationAction::Decline => ElicitationOutcome::Decline,
                        ElicitationAction::Cancel => ElicitationOutcome::Cancel,
                        _ => ElicitationOutcome::Cancel,
                    };
                    crate::elicitation::complete_elicitation_with_message(
                        &session_manager,
                        &session_config.id,
                        id,
                        response,
                        &user_message,
                    )
                    .await
                    .map_err(|e| {
                        error!("Failed to submit elicitation response: {}", e);
                        anyhow!("Failed to submit elicitation response: {}", e)
                    })?;
                    return Ok(Box::pin(futures::stream::empty()));
                }
            }
        }

        if super::state_machine::enabled()
            || super::state_machine::bang_shell_command(&message_text_for_trace).is_some()
        {
            tracing::info!("dispatching reply via experimental state machine");
            return self
                .reply_with_state_machine(user_message, session_config, cancel_token)
                .await;
        }

        let message_text = message_text_for_trace;

        // La session doit exister avant que le tour ne s'ouvre — la charger ici
        // fait remonter son absence en tête de `reply_impl` plutôt qu'au milieu
        // de la boucle.
        session_manager
            .get_session(&session_config.id, true)
            .await?;
        if !user_message.is_agent_visible()
            || user_message.agent_visible_content().content.is_empty()
        {
            let user_visibility = user_message.is_user_visible();
            let user_message = user_message.with_visibility(user_visibility, false);
            session_manager
                .add_message(&session_config.id, &user_message)
                .await?;
            return Ok(Box::pin(futures::stream::empty()));
        }

        let command_result = self
            .execute_command(&message_text, &session_config.id)
            .await;

        let mut command_preamble: Vec<AgentEvent> = Vec::new();

        match command_result {
            Err(e) => {
                let error_message = Message::assistant()
                    .with_text(e.to_string())
                    .with_visibility(true, false);
                return Ok(Box::pin(stream::once(async move {
                    Ok(AgentEvent::Message(error_message))
                })));
            }
            Ok(Some(response))
                if response.role == rmcp::model::Role::Assistant
                    && crate::agents::execute_commands::command_starts_turn(&message_text) =>
            {
                let response = named_by(response, &self.idgen);

                // Setting a goal/grind should immediately start a turn so the
                // agent begins pursuing it, rather than waiting for the next
                // user prompt. Record the command and its confirmation as
                // user-visible only, then inject an agent-visible kickoff and
                // fall through into the reply loop.
                session_manager
                    .add_message(
                        &session_config.id,
                        &user_message.clone().with_visibility(true, false),
                    )
                    .await?;
                session_manager
                    .add_message(
                        &session_config.id,
                        &response.clone().with_visibility(true, false),
                    )
                    .await?;
                let goal_text = crate::agents::execute_commands::parse_slash_command(&message_text)
                    .map(|parsed| parsed.params_str.to_string())
                    .unwrap_or_default();
                let kickoff = Message::user()
                    .with_text(format!(
                        "Start working toward this goal now:\n\n**Goal:** {goal_text}"
                    ))
                    .with_visibility(false, true);
                session_manager
                    .add_message(&session_config.id, &kickoff)
                    .await?;

                command_preamble = vec![
                    AgentEvent::Message(user_message.clone()),
                    AgentEvent::Message(response.clone()),
                ];
            }
            Ok(Some(response)) if response.role == rmcp::model::Role::Assistant => {
                let response = named_by(response, &self.idgen);

                session_manager
                    .add_message(
                        &session_config.id,
                        &user_message.clone().with_visibility(true, false),
                    )
                    .await?;
                session_manager
                    .add_message(
                        &session_config.id,
                        &response.clone().with_visibility(true, false),
                    )
                    .await?;

                // Check if this was a command that modifies conversation history
                let modifies_history = crate::agents::execute_commands::COMPACT_TRIGGERS
                    .contains(&message_text.trim())
                    || message_text.trim() == "/clear";

                return Ok(Box::pin(async_stream::try_stream! {
                    yield AgentEvent::Message(user_message);
                    yield AgentEvent::Message(response);

                    // After commands that modify history, notify UI that history was replaced
                    if modifies_history {
                        let updated_session = session_manager.get_session(&session_config.id, true)
                            .await
                            .map_err(|e| anyhow!("Failed to fetch updated session: {}", e))?;
                        let updated_conversation = updated_session
                            .conversation
                            .ok_or_else(|| anyhow!("Session has no conversation after history modification"))?;
                        yield AgentEvent::HistoryReplaced(updated_conversation);
                    }
                }));
            }
            Ok(Some(resolved_message)) => {
                session_manager
                    .add_message(
                        &session_config.id,
                        &user_message.clone().with_visibility(true, false),
                    )
                    .await?;
                session_manager
                    .add_message(
                        &session_config.id,
                        &resolved_message.clone().with_visibility(false, true),
                    )
                    .await?;
            }
            Ok(None) => {
                session_manager
                    .add_message(&session_config.id, &user_message)
                    .await?;
            }
        }
        let session = session_manager
            .get_session(&session_config.id, true)
            .await?;
        let conversation = session
            .conversation
            .clone()
            .ok_or_else(|| anyhow::anyhow!("Session {} has no conversation", session_config.id))?;

        let needs_auto_compact = check_if_compaction_needed(
            self.provider().await?.as_ref(),
            &conversation,
            None,
            &session,
        )
        .await?;
        let needs_auto_compact = crate::replay::source::condense_decision(
            self.replay_source().as_ref(),
            needs_auto_compact,
        );

        let conversation_to_compact = conversation.clone();
        let reply_span = tracing::Span::current();

        Ok(Box::pin(async_stream::try_stream! {
            for event in command_preamble {
                yield event;
            }

            let final_conversation = if !needs_auto_compact {
                conversation
            } else {
                crate::replay::record::record_condense_triggered(
                    self.turn_recorder().as_ref(),
                    Some("auto_compact_threshold"),
                )
                .await;

                let config = Config::global();
                let threshold = config
                    .get_param::<f64>("KAJI_AUTO_COMPACT_THRESHOLD")
                    .unwrap_or(DEFAULT_COMPACTION_THRESHOLD);
                let threshold_percentage = (threshold * 100.0) as u32;

                let inline_msg = format!(
                    "Exceeded auto-compact threshold of {}%. Performing auto-compaction...",
                    threshold_percentage
                );

                yield AgentEvent::Message(
                    Message::assistant().with_system_notification(
                        SystemNotificationType::InlineMessage,
                        inline_msg,
                    )
                );

                yield AgentEvent::Message(
                    Message::assistant().with_system_notification(
                        SystemNotificationType::ProgressMessage,
                        COMPACTION_PROGRESS_TEXT,
                    )
                );

                let compact_model_config = self.model_config_for_session(&session_config.id).await?;
                match compact_messages(
                    self.provider().await?.as_ref(),
                    &compact_model_config,
                    &session_config.id,
                    &conversation_to_compact,
                    false,
                    self.turn_recorder().as_ref(),
                    self.replay_source().as_ref(),
                )
                .await
                {
                    Ok(compaction) => {
                        if !self.is_replay() {
                            crate::telemetry_metrics::record_compaction(crate::telemetry_metrics::AgentLoop::Legacy, true);
                        }
                        let compacted_conversation = compaction.conversation;
                        session_manager.replace_conversation(&session_config.id, &compacted_conversation).await?;
                        self.update_session_metrics(&session_config.id, session_config.schedule_id.clone(), &compaction.usage, Some(compaction.retained_context_tokens)).await?;

                        yield AgentEvent::HistoryReplaced(compacted_conversation.clone());

                        yield AgentEvent::Message(
                            Message::assistant().with_system_notification(
                                SystemNotificationType::InlineMessage,
                                "Compaction complete",
                            )
                        );

                        compacted_conversation
                    }
                    Err(e) => {
                        if !self.is_replay() {
                            crate::telemetry_metrics::record_compaction(crate::telemetry_metrics::AgentLoop::Legacy, false);
                        }
                        yield AgentEvent::Message(
                            Message::assistant().with_text(
                                format!("Ran into this error trying to compact: {e}.\n\nPlease try again or create a new session")
                            )
                        );
                        return;
                    }
                }
            };

            let mut reply_stream = self.reply_internal(final_conversation, session_config, session, cancel_token, reply_span.clone()).await?;
            while let Some(event) = reply_stream.next().await {
                yield event?;
            }
        }))
    }

    async fn reply_internal(
        &self,
        conversation: Conversation,
        session_config: SessionConfig,
        session: Session,
        cancel_token: Option<CancellationToken>,
        reply_span: tracing::Span,
    ) -> Result<BoxStream<'_, Result<AgentEvent>>> {
        let context = self
            .prepare_reply_context(&session.id, conversation, session.working_dir.as_path())
            .await?;
        let ReplyContext {
            mut conversation,
            mut tools,
            mut toolshim_tools,
            mut system_prompt,
            tool_call_cut_off,
            model_config,
        } = context;

        if let Some(project_addendum) = self.load_project_instructions(&session).await {
            system_prompt = format!("{system_prompt}\n\n{project_addendum}");
        }

        self.reset_retry_attempts().await;

        let provider = self.provider().await?;
        let provider_name = provider.get_name().to_string();
        let keeps_unattributed_reasoning = !self.provider_switched(&session_config.id).await;
        let requested_model = model_config.model_name.clone();
        let inference = provider
            .fetch_model_info(&requested_model)
            .await
            .ok()
            .and_then(|model_info| model_info.resolved_model)
            .map(|resolved_model| InferenceMetadata {
                provider: provider_name.clone(),
                requested_model,
                resolved_model: Some(resolved_model),
            });
        let cascade_policy = crate::agents::cascade::reply_policy(
            provider.as_ref(),
            &model_config,
            &session,
            &self.cascade_switch,
            self.config.model_lock.as_ref(),
            self.is_replay(),
        )
        .await;
        let session_manager = self.config.session_manager.clone();
        let session_id = session_config.id.clone();
        // Spawné, donc en course avec la boucle au rejeu — cf. la boucle
        // machine à états.
        if !self.config.disable_session_naming && !self.is_replay() {
            let provider = provider.clone();
            let manager_for_spawn = session_manager.clone();
            let session_name_update_tx = self.config.session_name_update_tx.clone();
            tokio::spawn(async move {
                match manager_for_spawn
                    .maybe_update_name(&session_id, provider)
                    .await
                {
                    Ok(Some(update)) => {
                        if let Some(tx) = session_name_update_tx {
                            if tx.send(update).is_err() {
                                warn!("Failed to publish generated session name");
                            }
                        }
                    }
                    Ok(None) => {}
                    Err(e) => warn!("Failed to generate session description: {}", e),
                }
            });
        }

        // Count tool calls present before this reply — everything added during
        // the reply loop is part of the current turn and should not be summarized.
        let pre_turn_tool_count = conversation
            .messages()
            .iter()
            .flat_map(|m| m.content.iter())
            .filter(|c| matches!(c, MessageContent::ToolRequest(_)))
            .count();

        let working_dir = session.working_dir.clone();
        let reply_stream_span = tracing::info_span!(
            parent: &reply_span,
            "reply_stream",
            trace_output = tracing::field::Empty,
            session.id = %session_config.id,
            session.user = %crate::telemetry_policy::user_hash(),
            session.host = %crate::session_context::session_host(),
            session.agent_type = "kaji",
            gen_ai.conversation.id = %session_config.id,
            gen_ai.request.model = %model_config.model_name,
            gen_ai.provider.name = %provider_name,
            gen_ai.input.messages = tracing::field::Empty,
            gen_ai.output.messages = tracing::field::Empty,
        );
        reply_span.record("gen_ai.request.model", model_config.model_name.as_str());
        reply_span.record("gen_ai.provider.name", provider_name.as_str());
        if gen_ai_telemetry::capture_message_content() {
            if let Some(last_user_msg) = conversation
                .messages()
                .iter()
                .rev()
                .find(|m| m.role == rmcp::model::Role::User)
            {
                reply_stream_span.record(
                    "gen_ai.input.messages",
                    gen_ai_telemetry::simple_input_json(&last_user_msg.as_concat_text()).as_str(),
                );
            }
        }
        let inner = Box::pin(async_stream::try_stream! {
            let mut turns_taken = 0u32;
            let max_turns = session_config.max_turns.unwrap_or_else(|| {
                Config::global()
                    .get_param::<u32>("KAJI_MAX_TURNS")
                    .unwrap_or(DEFAULT_MAX_TURNS)
            });
            let max_tool_repetitions = super::repetition::max_tool_repetitions();
            let mut compaction_attempts = 0;
            let mut empty_turn_retries = 0u32;
            let mut retrying_after_empty_turn = false;
            let mut last_assistant_text = String::new();
            let mut turn_total_usage = Usage::default();
            let mut goal_check_pending = false;
            let mut tool_pair_summarization_done = false;
            let mut stop_hook_handled_for_exit = false;
            let mut retrying_after_stop_hook_denial = false;
            let mut consecutive_stop_hook_blocks = 0u32;
            let stop_hook_block_cap = self.stop_hook_block_cap();
            let mut can_drain_pending_steers = false;
            let turn_start = chrono::Local::now();
            let turn_start_compaction_info =
                super::moim::compute_compaction_info(&session_config.id, &self.extension_manager)
                    .await;

            let composed_turn_context = super::moim::turn_context_message(
                &session_config.id,
                &self.extension_manager,
                turns_taken,
                max_turns,
                turn_start,
                turn_start_compaction_info,
            )
            .await;
            if let Some(turn_context) = super::moim::journaled_turn_context(
                self.turn_recorder().as_ref(),
                self.replay_source().as_ref(),
                composed_turn_context,
            )
            .await
            {
                persist_and_push_message_with_id(
                    &session_manager,
                    &session_config.id,
                    &mut conversation,
                    turn_context,
                    &self.idgen,
                )
                .await?;
            }
            // Snapshot after the turn-context append so a retry keeps the sent prefix.
            let initial_messages = conversation.messages().clone();

            loop {
                if is_token_cancelled(&cancel_token) {
                    break;
                }

                if can_drain_pending_steers {
                    for message in self.drain_pending_steers(&session_config.id).await {
                        let message_text = agent_visible_message_text(&message);
                        if self
                            .hook_manager
                            .has_hooks(crate::hooks::HookEvent::UserPromptSubmit)
                        {
                            let ctx = crate::hooks::HookContext::new(
                                crate::hooks::HookEvent::UserPromptSubmit,
                                &session_config.id,
                            )
                            .with_message(message_text);
                            self.hook_manager
                                .emit(crate::hooks::HookEvent::UserPromptSubmit, ctx)
                                .await;
                        }
                        let message = persist_and_push_message_with_id(
                            &session_manager,
                            &session_config.id,
                            &mut conversation,
                            message,
                            &self.idgen,
                        )
                        .await?;
                        yield AgentEvent::Message(message);
                    }
                }

                let final_output = {
                    let mut guard = self.final_output_tool.lock().await;
                    guard.as_mut().and_then(|fot| fot.final_output.take())
                };
                if let Some(output) = final_output {
                    last_assistant_text = output.clone();
                    let message = named_by(Message::assistant().with_text(output), &self.idgen);
                    yield AgentEvent::Message(message.clone());
                    session_manager.add_message(&session_config.id, &message).await?;
                    conversation.push(message);

                    match self
                        .emit_stop_hook_blocking(&session_config.id, &last_assistant_text, &session.working_dir.to_string_lossy(), consecutive_stop_hook_blocks)
                        .await
                    {
                        crate::hooks::HookDecision::Allow => {
                            stop_hook_handled_for_exit = true;
                            break;
                        }
                        crate::hooks::HookDecision::Deny { reason, plugin } => {
                            consecutive_stop_hook_blocks += 1;
                            if consecutive_stop_hook_blocks > stop_hook_block_cap {
                                let message = persist_message_with_id(
                                    &session_manager,
                                    &session_config.id,
                                    stop_hook_block_cap_warning(&plugin, stop_hook_block_cap),
                                    &self.idgen,
                                )
                                .await?;
                                yield AgentEvent::Message(message);
                                stop_hook_handled_for_exit = true;
                                break;
                            }
                            persist_and_push_message_with_id(
                                &session_manager,
                                &session_config.id,
                                &mut conversation,
                                stop_hook_denial_context_message(&plugin, &reason),
                                &self.idgen,
                            )
                            .await?;
                            yield AgentEvent::Message(stop_hook_denial_notification(&plugin));
                            retrying_after_stop_hook_denial = true;
                            continue;
                        }
                    }
                }

                if retrying_after_stop_hook_denial {
                    retrying_after_stop_hook_denial = false;
                } else if retrying_after_empty_turn {
                    retrying_after_empty_turn = false;
                } else {
                    turns_taken += 1;
                }
                if turns_taken > max_turns {
                    last_assistant_text = MAX_TURNS_MESSAGE.to_string();
                    yield AgentEvent::Message(Message::assistant().with_text(last_assistant_text.clone()));
                    break;
                }
                if super::repetition::exceeded(conversation.messages(), max_tool_repetitions) {
                    last_assistant_text = super::repetition::REPEATED_TOOL_CALLS_MESSAGE.to_string();
                    yield AgentEvent::Message(Message::assistant().with_text(last_assistant_text.clone()));
                    break;
                }

                let (record, call_ctx) = next_llm_call(self.turn_recorder().as_ref());
                let routed = crate::agents::cascade::call_route(
                    cascade_policy.as_ref(),
                    self.replay_source().as_ref(),
                    &self.cascade_switch,
                    &model_config,
                    conversation.messages(),
                );
                if let Some(notice) = routed.as_ref().and_then(|call| {
                    crate::agents::cascade::escalation_notice(conversation.messages(), call)
                }) {
                    yield AgentEvent::Message(notice);
                }
                let inference = routed
                    .as_ref()
                    .map(|call| {
                        crate::agents::cascade::inference(&provider_name, call, inference.as_ref())
                    })
                    .or_else(|| inference.clone());
                let mut stream = crate::agents::reply_parts::stream_routed_response(
                    provider.clone(),
                    routed
                        .as_ref()
                        .map_or_else(|| model_config.clone(), |call| call.model_config.clone()),
                    &session_config.id,
                    &system_prompt,
                    conversation.messages(),
                    &tools,
                    &toolshim_tools,
                    self.idgen.clone(),
                    record.as_ref(),
                    self.replay_source().as_ref(),
                    call_ctx,
                    crate::telemetry_metrics::AgentLoop::Legacy,
                    routed.as_ref(),
                    keeps_unattributed_reasoning,
                ).await?;
                last_assistant_text.clear();

                let current_turn_tool_count = conversation.messages().iter()
                    .flat_map(|m| m.content.iter())
                    .filter(|c| matches!(c, MessageContent::ToolRequest(_)))
                    .count()
                    .saturating_sub(pre_turn_tool_count);

                let tool_pair_summarization_task = if tool_pair_summarization_done {
                    None
                } else {
                    crate::context_mgmt::maybe_summarize_tool_pairs(
                        provider.clone(),
                        model_config.clone(),
                        session_config.id.clone(),
                        conversation.clone(),
                        tool_call_cut_off,
                        current_turn_tool_count,
                        self.turn_recorder(),
                        self.replay_source(),
                    )
                };

                let mut no_tools_called = true;
                let mut messages_to_add = Conversation::default();
                let mut tools_updated = false;
                let mut did_recovery_compact_this_iteration = false;
                let mut exit_chat = false;
                let mut provider_errored = false;
                let mut cascade_fell_back = false;
                let mut provider_produced_content = false;
                let mut provider_reached_output_token_limit = false;
                let mut pending_final_output: Option<String> = None;
                let mut pending_turn_usage: Option<ProviderUsage> = None;
                let mut preferred_turn_usage_message_id: Option<String> = None;

                // Track whether this provider turn has already emitted visible
                // thinking so a later tool-call chunk can suppress replayed
                // reasoning without hiding final-only non-streaming thoughts.
                let mut surfaced_thinking_in_turn = false;

                loop {
                    let next = match &cancel_token {
                        Some(token) => tokio::select! {
                            biased;
                            _ = token.cancelled() => None,
                            next = stream.next() => Some(next),
                        },
                        None => Some(stream.next().await),
                    };
                    let next = match next {
                        Some(Some(next)) => next,
                        Some(None) => break,
                        None => {
                            let usage = match crate::agents::reply_parts::usage_after_cancel(&mut stream).await {
                                Some(usage) => Some(usage),
                                None if pending_turn_usage.is_none() => {
                                    let response = messages_to_add
                                        .messages()
                                        .iter()
                                        .rev()
                                        .find(|message| message.role == rmcp::model::Role::Assistant);
                                    match response {
                                        Some(response) => Some(
                                            crate::agents::reply_parts::estimated_usage(
                                                routed.as_ref().map_or(model_config.model_name.as_str(), |call| call.model()),
                                                &system_prompt,
                                                conversation.messages(),
                                                response,
                                                &tools,
                                            )
                                            .await?,
                                        ),
                                        None => None,
                                    }
                                }
                                None => None,
                            };
                            if let Some(usage) = usage {
                                let enriched = self.update_session_metrics(&session_config.id, session_config.schedule_id.clone(), &usage, None).await?;
                                yield AgentEvent::Usage(enriched.clone());
                                turn_total_usage += enriched.usage;
                            }
                            break;
                        }
                    };
                    if exit_chat {
                        if let Ok((_, Some(usage))) = &next {
                            let enriched = self.update_session_metrics(&session_config.id, session_config.schedule_id.clone(), usage, None).await?;
                            yield AgentEvent::Usage(enriched.clone());
                            turn_total_usage += enriched.usage;
                        }
                        break;
                    }

                    match next {
                        Ok((response, usage)) => {
                            compaction_attempts = 0;

                            if let Some(ref usage) = usage {
                                let enriched = self.update_session_metrics(&session_config.id, session_config.schedule_id.clone(), usage, None).await?;
                                yield AgentEvent::Usage(enriched.clone());
                                turn_total_usage += enriched.usage;
                                pending_turn_usage = Some(enriched);
                            }

                            if let Some(response) = response {
                                provider_reached_output_token_limit |=
                                    response.metadata.output_token_limit_reached;

                                if !response.content.is_empty()
                                    && response.content.iter().all(|content| {
                                        matches!(content, MessageContent::SystemNotification(_))
                                    })
                                {
                                    yield AgentEvent::Message(response);
                                    tokio::task::yield_now().await;
                                    continue;
                                }

                                provider_produced_content |= response.content.iter().any(|content| {
                                    match content {
                                        MessageContent::Text(text) => !text.text.is_empty(),
                                        MessageContent::Image(image) => !image.data.is_empty(),
                                        MessageContent::Thinking(thinking) => {
                                            !thinking.thinking.is_empty()
                                                || !thinking.signature.is_empty()
                                        }
                                        MessageContent::RedactedThinking(thinking) => {
                                            !thinking.data.is_empty()
                                        }
                                        MessageContent::SystemNotification(notification) => {
                                            !notification.msg.is_empty()
                                        }
                                        _ => true,
                                    }
                                });

                                let ToolCategorizeResult {
                                    frontend_requests,
                                    remaining_requests,
                                    filtered_response,
                                } = self
                                    .categorize_tools(
                                        &response,
                                        &tools,
                                        surfaced_thinking_in_turn,
                                    )
                                    .await;

                                let filtered_response = if let Some(inference) = inference.as_ref() {
                                    filtered_response.with_inference(inference.clone())
                                } else {
                                    filtered_response
                                };
                                let response = if let Some(inference) = inference.as_ref() {
                                    response.with_inference(inference.clone())
                                } else {
                                    response
                                };

                                surfaced_thinking_in_turn |= filtered_response.content.iter().any(
                                    |content| {
                                        matches!(
                                            content,
                                            MessageContent::Thinking(_)
                                                | MessageContent::RedactedThinking(_)
                                        )
                                    },
                                );

                                if !filtered_response.content.is_empty()
                                    || filtered_response.metadata.output_token_limit_reached
                                {
                                    yield AgentEvent::Message(filtered_response.clone());
                                    tokio::task::yield_now().await;
                                }

                                let num_tool_requests = frontend_requests.len() + remaining_requests.len();
                                if num_tool_requests == 0 {
                                    let text = filtered_response.as_concat_text();
                                    if !text.is_empty() {
                                        last_assistant_text.push_str(&text);
                                    }
                                    messages_to_add.push(response);
                                    continue;
                                }

                                let mut request_to_response_map = HashMap::new();
                                let mut request_metadata: HashMap<String, Option<ProviderMetadata>> = HashMap::new();
                                for request in frontend_requests.iter().chain(remaining_requests.iter()) {
                                    request_to_response_map.insert(request.id.clone(), Message::user().with_id(self.idgen.next_message_id()));
                                    request_metadata.insert(request.id.clone(), request.metadata.clone());
                                }

                                for request in frontend_requests.iter() {
                                    let response_msg = request_to_response_map.get_mut(&request.id)
                                        .ok_or_else(|| anyhow::anyhow!("missing response entry for request {}", request.id))?;
                                    let mut frontend_tool_stream = self.handle_frontend_tool_request(
                                        request,
                                        response_msg,
                                    );

                                    while let Some(msg) = frontend_tool_stream.try_next().await? {
                                        yield AgentEvent::Message(msg);
                                    }
                                }
                                let kaji_mode = self.mode_for_tool_calls(&session_config.id).await;
                                if kaji_mode == KajiMode::Chat {
                                    for request in remaining_requests.iter() {
                                        // An unparseable tool call should surface the parse error
                                        // (added in the Err branch below), not a successful skip —
                                        // otherwise the model sees a malformed call as "skipped OK"
                                        // and can't correct the arguments.
                                        if request.tool_call.is_err() {
                                            continue;
                                        }
                                        if let Some(response) = request_to_response_map.get_mut(&request.id) {
                                            response.add_tool_response_with_metadata(
                                                request.id.clone(),
                                                Ok(CallToolResult::success(vec![ContentBlock::text(CHAT_MODE_TOOL_SKIPPED_RESPONSE)])),
                                                request.metadata.as_ref(),
                                            );
                                        }
                                    }
                                } else {
                                    // A tool the model was not offered is answered before any
                                    // inspector runs: nobody is asked to approve it, and no
                                    // grant can be saved for it.
                                    let offered: Vec<&str> = tools
                                        .iter()
                                        .chain(toolshim_tools.iter())
                                        .map(|tool| tool.name.as_ref())
                                        .collect();
                                    let (unknown_requests, remaining_requests): (Vec<ToolRequest>, Vec<ToolRequest>) =
                                        remaining_requests.iter().cloned().partition(|request| {
                                            request.tool_call.as_ref().is_ok_and(|call| {
                                                !names_an_offered_tool(&call.name, &offered)
                                            })
                                        });
                                    for request in &unknown_requests {
                                        let Ok(call) = &request.tool_call else { continue };
                                        crate::telemetry_metrics::ToolCall::start(
                                            crate::telemetry_metrics::AgentLoop::Legacy,
                                            &call.name,
                                            None,
                                        )
                                        .fail(UNKNOWN_TOOL_ERROR_CLASS);
                                        if let Some(response) = request_to_response_map.get_mut(&request.id) {
                                            response.add_tool_response_with_metadata(
                                                request.id.clone(),
                                                Err(unknown_tool_error(&call.name, &offered)),
                                                request.metadata.as_ref(),
                                            );
                                        }
                                    }

                                    // Run all tool inspectors
                                    let inspection_results = self.tool_inspection_manager
                                        .inspect_tools_for_turn(
                                            &session_config.id,
                                            &remaining_requests,
                                            conversation.messages(),
                                            kaji_mode,
                                            crate::tool_inspection::InspectionContext {
                                                recorder: self.turn_recorder().as_deref(),
                                                replay: self.replay_source().as_ref(),
                                            },
                                        )
                                        .await?;

                                    let permission_check_result = self.tool_inspection_manager
                                        .process_inspection_results_with_permission_inspector(
                                            &remaining_requests,
                                            &inspection_results,
                                        )
                                        .unwrap_or_else(|| {
                                            let mut result = PermissionCheckResult {
                                                approved: vec![],
                                                needs_approval: vec![],
                                                denied: vec![],
                                            };
                                            result.needs_approval.extend(remaining_requests.iter().cloned());
                                            result
                                        });
                                    if !self.is_replay() {
                                        crate::telemetry_metrics::record_permission_decisions(
                                            crate::telemetry_metrics::AgentLoop::Legacy,
                                            kaji_mode,
                                            permission_check_result.approved.len(),
                                            permission_check_result.denied.len(),
                                            permission_check_result.needs_approval.len(),
                                        );
                                    }

                                    // Track extension requests
                                    let mut enable_extension_request_ids = vec![];
                                    for request in &remaining_requests {
                                        if let Ok(tool_call) = &request.tool_call {
                                            if tool_call.name == MANAGE_EXTENSIONS_TOOL_NAME_COMPLETE {
                                                enable_extension_request_ids.push(request.id.clone());
                                            }
                                        }
                                    }

                                    let mut tool_futures = self.handle_approved_and_denied_tools(
                                        &permission_check_result,
                                        &inspection_results,
                                        &mut request_to_response_map,
                                        cancel_token.clone(),
                                        &session,
                                    ).await?;

                                    {
                                        let mut tool_approval_stream = self.handle_approval_tool_requests(
                                            &permission_check_result.needs_approval,
                                            &mut tool_futures,
                                            &mut request_to_response_map,
                                            cancel_token.clone(),
                                            &session,
                                            &inspection_results,
                                        );

                                        while let Some(msg) = tool_approval_stream.try_next().await? {
                                            yield AgentEvent::Message(msg);
                                        }
                                    }

                                    let dispatched: Vec<String> = tool_futures
                                        .iter()
                                        .map(|(request_id, _)| request_id.clone())
                                        .collect();
                                    let with_id = tool_futures
                                        .into_iter()
                                        .map(|(request_id, stream)| {
                                            stream.map(move |item| (request_id.clone(), item))
                                        })
                                        .collect::<Vec<_>>();

                                    let mut combined = stream::select_all(with_id);
                                    let mut all_install_successful = true;
                                    let cut_off = tool_results_cut_off(cancel_token.clone().unwrap_or_default());
                                    tokio::pin!(cut_off);

                                    loop {
                                        tokio::select! {
                                            biased;

                                            tool_item = combined.next() => {
                                                match tool_item {
                                                    Some((request_id, item)) => {
                                                        match item {
                                                            ToolStreamItem::ActionRequired(msg) => {
                                                                let msg = named_by(msg, &self.idgen);
                                                                if let Err(e) = session_manager.add_message(&session_config.id, &msg).await {
                                                                    warn!("Failed to save elicitation message to session: {}", e);
                                                                }
                                                                yield AgentEvent::Message(msg);
                                                            }
                                                            ToolStreamItem::Result(output) => {
                                                                if let Ok(ref call_result) = output {
                                                                    if let Some(ref meta) = call_result.meta {
                                                                        if let Some(notification_data) = meta.0.get("platform_notification") {
                                                                            if let Some(method) = notification_data.get("method").and_then(|v| v.as_str()) {
                                                                                let params = notification_data.get("params").cloned();
                                                                                let custom_notification = rmcp::model::CustomNotification::new(
                                                                                    method.to_string(),
                                                                                    params,
                                                                                );

                                                                                let server_notification = rmcp::model::ServerNotification::CustomNotification(custom_notification);
                                                                                yield AgentEvent::McpNotification((request_id.clone(), server_notification));
                                                                            }
                                                                        }
                                                                    }
                                                                }

                                                                if enable_extension_request_ids.contains(&request_id)
                                                                    && output.is_err()
                                                                {
                                                                    all_install_successful = false;
                                                                }
                                                                if let Some(response) = request_to_response_map.get_mut(&request_id) {
                                                                    let metadata = request_metadata.get(&request_id).and_then(|m| m.as_ref());
                                                                    response.add_tool_response_with_metadata(request_id, output, metadata);
                                                                }
                                                            }
                                                            ToolStreamItem::Message(msg) => {
                                                                yield AgentEvent::McpNotification((request_id, msg));
                                                            }
                                                        }
                                                    }
                                                    None => break,
                                                }
                                            }

                                            () = &mut cut_off => break,
                                        }
                                    }

                                    for request_id in dispatched {
                                        if let Some(response) = request_to_response_map.get_mut(&request_id) {
                                            let answered = response.content.iter().any(|content| {
                                                matches!(content, MessageContent::ToolResponse(r) if r.id == request_id)
                                            });
                                            if !answered {
                                                let metadata = request_metadata.get(&request_id).and_then(|m| m.as_ref());
                                                response.add_tool_response_with_metadata(request_id, interrupted_tool_result(), metadata);
                                            }
                                        }
                                    }

                                    if all_install_successful && !enable_extension_request_ids.is_empty() {
                                        if let Err(e) = self.save_extension_state(&session_config).await {
                                            warn!("Failed to save extension state after runtime changes: {}", e);
                                        }
                                        tools_updated = true;
                                    }
                                }

                                // Thinking/reasoning belongs on the tool-call messages, not also
                                // as a separate standalone message: Gemini and Kimi/DeepSeek
                                // require it echoed on each assistant tool-call message, and the
                                // provider formatters reconstruct per-provider shape from there.
                                // Storing it both standalone AND on the tool-call message
                                // duplicates it; once merge_consecutive_messages glues the adjacent
                                // standalone and tool-call messages together, the duplicate signed
                                // blocks make Anthropic reject the turn with a 400. So the thinking
                                // is carried onto the split request messages below and never kept
                                // as a redundant standalone message.
                                let direct_thinking: Vec<MessageContent> = response
                                    .content
                                    .iter()
                                    .filter(|c| {
                                        matches!(
                                            c,
                                            MessageContent::Thinking(_)
                                                | MessageContent::RedactedThinking(_)
                                        )
                                    })
                                    .cloned()
                                    .collect();
                                // When thinking arrived in earlier stream chunks it was stored as
                                // standalone thinking-only messages; reuse that thinking on the
                                // tool-call messages and drop the standalone messages so the
                                // thinking isn't duplicated.
                                // Always accumulate ALL prior thinking — even when
                                // direct_thinking is non-empty (reasoning arrived on the same
                                // chunk as tool_calls) — because otherwise only the last chunk's
                                // reasoning ends up on split tool-call messages.
                                // Also extract thinking from mixed (thinking+text) messages,
                                // not just pure-thinking-only ones.
                                let mut accumulated_prior: Vec<MessageContent> = Vec::new();
                                let mut indices_to_remove: Vec<usize> = Vec::new();
                                for (idx, m) in messages_to_add.messages_mut().iter_mut().enumerate()
                                {
                                    if m.role != response.role || m.content.is_empty() {
                                        continue;
                                    }
                                    let thinking_only = m.content.iter().all(|c| {
                                        matches!(
                                            c,
                                            MessageContent::Thinking(_)
                                                | MessageContent::RedactedThinking(_)
                                        )
                                    });
                                    let has_thinking = m.content.iter().any(|c| {
                                        matches!(
                                            c,
                                            MessageContent::Thinking(_)
                                                | MessageContent::RedactedThinking(_)
                                        )
                                    });
                                    if has_thinking {
                                        // Only accumulate thinking from messages that
                                        // have not already been split into tool-call
                                        // request_msg items — prior-split messages
                                        // already carry their own thinking copy.
                                        if !m.content.iter().any(|c| {
                                            matches!(c, MessageContent::ToolRequest(_))
                                        }) {
                                            for c in &m.content {
                                                if matches!(
                                                    c,
                                                    MessageContent::Thinking(_)
                                                        | MessageContent::RedactedThinking(_)
                                                ) {
                                                    accumulated_prior.push(c.clone());
                                                }
                                            }
                                        }
                                    }
                                    if thinking_only {
                                        indices_to_remove.push(idx);
                                    } else if has_thinking
                                        && !m.content.iter().any(|c| {
                                            matches!(c, MessageContent::ToolRequest(_))
                                        })
                                    {
                                        // Strip thinking blocks from mixed text+thinking
                                        // messages so the same signed/unsigned thinking is not
                                        // duplicated when carried onto the tool-call request
                                        // messages below. Messages that already contain tool
                                        // requests are prior-split request_msg items whose
                                        // thinking was already attached — stripping their
                                        // thinking would leave only the last split message
                                        // with reasoning, violating the signed-thinking
                                        // dedup expectation that the first split message
                                        // retains it.
                                        m.content.retain(|c| {
                                            !matches!(
                                                c,
                                                MessageContent::Thinking(_)
                                                    | MessageContent::RedactedThinking(_)
                                            )
                                        });
                                    }
                                }
                                // Remove in reverse order to preserve indices
                                for idx in indices_to_remove.into_iter().rev() {
                                    messages_to_add.remove(idx);
                                }
                                let response_thinking = if direct_thinking.is_empty() {
                                    accumulated_prior
                                } else if accumulated_prior.is_empty() {
                                    direct_thinking
                                } else {
                                    let mut merged = accumulated_prior;
                                    merged.extend(direct_thinking);
                                    merged
                                };

                                let response_message_id = response
                                    .id
                                    .as_deref()
                                    .expect("provider stream responses have IDs");
                                let has_existing_message_id_carrier = messages_to_add
                                    .iter()
                                    .any(|message| {
                                        message.id.as_deref() == Some(response_message_id)
                                    });
                                let carrier_tool_call_id = if has_existing_message_id_carrier {
                                    None
                                } else {
                                    remaining_requests
                                        .first()
                                        .or_else(|| frontend_requests.first())
                                        .map(|request| request.id.as_str())
                                };
                                preferred_turn_usage_message_id =
                                    Some(response_message_id.to_owned());

                                for request in frontend_requests.iter().chain(remaining_requests.iter()) {
                                    let mut request_msg =
                                        if carrier_tool_call_id == Some(request.id.as_str()) {
                                            Message::assistant().with_id(response_message_id)
                                        } else {
                                            Message::assistant()
                                                .with_id(self.idgen.next_message_id())
                                        };

                                    for thinking in &response_thinking {
                                        request_msg = request_msg.with_content(thinking.clone());
                                    }

                                    // For an unparseable tool call (Err), store a valid
                                    // placeholder Ok tool-call in history instead of the Err. This
                                    // keeps the conversation well-formed through EVERY provider
                                    // formatter's normal Ok path — so we don't have to special-case
                                    // each formatter's Err arm — and preserves provider metadata
                                    // (e.g. thought signatures), which is passed through below and
                                    // copied by the Ok path. The actual parse error rides on the
                                    // paired tool response.
                                    let history_tool_call = match &request.tool_call {
                                        Ok(_) => request.tool_call.clone(),
                                        Err(_) => Ok(CallToolRequestParams::new(
                                            "unparseable_tool_call",
                                        )
                                        .with_arguments(serde_json::Map::new())),
                                    };
                                    request_msg = request_msg
                                        .with_tool_request_with_metadata(
                                            request.id.clone(),
                                            history_tool_call,
                                            request.metadata.as_ref(),
                                            request.tool_meta.clone(),
                                        );

                                    let final_response = match &request.tool_call {
                                        Ok(_) => request_to_response_map
                                            .remove(&request.id)
                                            .unwrap_or_else(|| {
                                                Message::user().with_id(self.idgen.next_message_id())
                                            }),
                                        Err(error) => {
                                            error!("Tool call could not be parsed: {error}");
                                            let mut response = request_to_response_map
                                                .remove(&request.id)
                                                .unwrap_or_else(|| {
                                                    Message::user()
                                                        .with_id(self.idgen.next_message_id())
                                                });
                                            // Only feed the parse error back if this id isn't
                                            // already answered. In Chat mode the skip branch above
                                            // already added a tool response for it; adding another
                                            // here would duplicate the tool_call_id (which strict
                                            // providers reject).
                                            let already_answered = response.content.iter().any(|c| {
                                                matches!(c, MessageContent::ToolResponse(r) if r.id == request.id)
                                            });
                                            if !already_answered {
                                                response.add_tool_response_with_metadata(
                                                    request.id.clone(),
                                                    Err(error.clone()),
                                                    request.metadata.as_ref(),
                                                );
                                            }
                                            response
                                        }
                                    };

                                    // Response placeholder is created before tools run, so clamp request to avoid inverted ordering.
                                    if request_msg.created > final_response.created {
                                        request_msg.created = final_response.created;
                                    }
                                    messages_to_add.push(request_msg);
                                    yield AgentEvent::Message(project_message_for_user_event(&final_response));
                                    messages_to_add.push(final_response);
                                }

                                no_tools_called = false;
                                // Agent is actively working — re-check goal when it next finishes
                                goal_check_pending = false;
                            }
                        }
                        #[allow(unused_variables)]
                        Err(ref provider_err @ ProviderError::ContextLengthExceeded(_)) => {
                            provider_errored = true;
                            #[cfg(feature = "telemetry")]
                            crate::posthog::emit_error(provider_err.telemetry_type(), &provider_err.to_string());
                            compaction_attempts += 1;

                            if compaction_attempts >= 2
                                || crate::context_mgmt::compactions_this_turn(conversation.messages())
                                    >= crate::context_mgmt::MAX_COMPACTIONS_PER_TURN
                            {
                                error!("Context limit exceeded after compaction - prompt too large");
                                yield AgentEvent::Message(
                                    Message::assistant().with_system_notification(
                                        SystemNotificationType::InlineMessage,
                                        crate::context_mgmt::CONTEXT_STILL_TOO_LONG,
                                    )
                                );
                                break;
                            }

                            yield AgentEvent::Message(
                                Message::assistant().with_system_notification(
                                    SystemNotificationType::InlineMessage,
                                    "Context limit reached. Compacting to continue conversation...",
                                )
                            );
                            yield AgentEvent::Message(
                                Message::assistant().with_system_notification(
                                    SystemNotificationType::ProgressMessage,
                                    COMPACTION_PROGRESS_TEXT,
                                )
                            );

                            match compact_messages(
                                provider.as_ref(),
                                &model_config,
                                &session_config.id,
                                &conversation,
                                false,
                                self.turn_recorder().as_ref(),
                                self.replay_source().as_ref(),
                            )
                            .await
                            {
                                Ok(compaction) => {
                                    if !self.is_replay() {
                                        crate::telemetry_metrics::record_compaction(crate::telemetry_metrics::AgentLoop::Legacy, true);
                                    }
                                    session_manager.replace_conversation(&session_config.id, &compaction.conversation).await?;
                                    self.update_session_metrics(&session_config.id, session_config.schedule_id.clone(), &compaction.usage, Some(compaction.retained_context_tokens)).await?;
                                    conversation = compaction.conversation;
                                    did_recovery_compact_this_iteration = true;
                                    yield AgentEvent::HistoryReplaced(conversation.clone());
                                    break;
                                }
                                Err(e) => {
                                    if !self.is_replay() {
                                        crate::telemetry_metrics::record_compaction(crate::telemetry_metrics::AgentLoop::Legacy, false);
                                    }
                                    #[cfg(feature = "telemetry")]
                                    crate::posthog::emit_error("compaction_failed", &e.to_string());
                                    error!("Compaction failed: {}", e);
                                    yield AgentEvent::Message(
                                        Message::assistant().with_text(
                                            format!("Ran into this error trying to compact: {e}.\n\nPlease try again or create a new session")
                                        )
                                    );
                                    break;
                                }
                            }
                        }
                        Err(ref provider_err @ ProviderError::CreditsExhausted { details: _, ref top_up_url }) => {
                            provider_errored = true;
                            #[cfg(feature = "telemetry")]
                            crate::posthog::emit_error(provider_err.telemetry_type(), &provider_err.to_string());
                            error!("Error: {}", provider_err);

                            yield AgentEvent::Message(
                                crate::agents::reply_parts::credits_exhausted_notification(top_up_url.as_deref())
                            );
                            break;
                        }
                        Err(ref provider_err @ ProviderError::Refusal { .. }) => {
                            provider_errored = true;
                            #[cfg(feature = "telemetry")]
                            crate::posthog::emit_error(provider_err.telemetry_type(), &provider_err.to_string());
                            error!("Error: {}", provider_err);

                            yield AgentEvent::Message(Message::from_provider_error(provider_err));
                            // A refusal is terminal: skip goal/grind nudges and
                            // recipe retry_config, which would resend the same
                            // refused conversation.
                            exit_chat = true;
                            break;
                        }
                        Err(ref provider_err)
                            if !provider_produced_content
                                && no_tools_called
                                && crate::agents::cascade::falls_back(routed.as_ref(), provider_err) =>
                        {
                            if let Some(notice) = crate::agents::cascade::fall_back(
                                &self.cascade_switch,
                                routed.as_ref(),
                                provider_err,
                            ) {
                                yield AgentEvent::Message(notice);
                            }
                            cascade_fell_back = true;
                            retrying_after_empty_turn = true;
                            break;
                        }
                        Err(ref provider_err) => {
                            provider_errored = true;
                            #[cfg(feature = "telemetry")]
                            crate::posthog::emit_error(provider_err.telemetry_type(), &provider_err.to_string());
                            error!("Error: {}", provider_err);
                            yield AgentEvent::Message(
                                crate::agents::reply_parts::provider_error_message(provider.get_name(), provider_err).await
                            );
                            break;
                        }
                    }
                }
                can_drain_pending_steers = true;

                if tools_updated {
                    (tools, toolshim_tools, system_prompt, _) =
                        self.prepare_tools_and_prompt(&session_config.id, &session.working_dir).await?;
                }

                {
                    // Lire le disque ne servirait pas qu'à *remplir* les hints,
                    // il déciderait de la réassemblée elle-même : un fichier
                    // supprimé depuis l'enregistrement supprimerait l'appel qui
                    // les portait, un fichier ajouté en créerait un. Le rejeu
                    // suit donc le journal, qui porte un manifeste devant
                    // exactement les appels réassemblés.
                    let has_new_hints = match self.replay_source() {
                        Some(source) => source.reassembled_before_current_call(),
                        None => self
                            .prompt_manager
                            .lock()
                            .await
                            .load_subdirectory_hints(&working_dir),
                    };
                    if has_new_hints && !tools_updated {
                        (tools, toolshim_tools, system_prompt, _) =
                            self.prepare_tools_and_prompt(&session_config.id, &session.working_dir).await?;
                    }
                }

                // An empty provider response — no tool calls, no text, and no error
                // or recovery compaction that legitimately produces no assistant
                // output — must never be persisted: strict providers reject a
                // conversation that contains an empty assistant turn. Drop it here
                // regardless of what the match below decides to do about the turn
                // (final-output nudge, steer, goal/grind, retry, or fallback).
                let empty_response = no_tools_called
                    && !exit_chat
                    && !provider_errored
                    && !did_recovery_compact_this_iteration
                    && !provider_reached_output_token_limit
                    && !provider_produced_content
                    && last_assistant_text.is_empty();

                if empty_response {
                    messages_to_add = Conversation::default();
                } else {
                    empty_turn_retries = 0;
                }

                if no_tools_called && !exit_chat && !cascade_fell_back {
                    // Lock, extract state, drop guard before branching — handle_retry_logic
                    // also locks final_output_tool and tokio::sync::Mutex is not reentrant.
                    let final_output = {
                        let mut guard = self.final_output_tool.lock().await;
                        guard.as_mut().map(|fot| fot.final_output.take())
                    };

                    match final_output {
                        Some(None) => {
                            warn!("Final output tool has not been called yet. Continuing agent loop.");
                            let message = push_message_with_id(
                                &mut messages_to_add,
                                Message::user().with_text(FINAL_OUTPUT_CONTINUATION_MESSAGE),
                                &self.idgen,
                            );
                            yield AgentEvent::Message(message);
                        }
                        Some(Some(output)) => {
                            pending_final_output = Some(output);
                            exit_chat = true;
                        }
                        None if did_recovery_compact_this_iteration => {
                            // continue from last user message after recovery compact
                        }
                        None if self.has_pending_steers(&session_config.id).await => {}
                        None if self.goal.lock().await.is_some() && !goal_check_pending => {
                            goal_check_pending = true;
                            let goal = self.goal.lock().await.clone().unwrap();
                            let nudge = format!(
                                "Before finishing, check whether the following goal has been fully met:\n\n\
                                 **Goal:** {goal}\n\n\
                                 If not, continue working toward it."
                            );
                            let message = Message::user().with_text(&nudge)
                                .with_visibility(false, true);
                            push_message_with_id(&mut messages_to_add, message, &self.idgen);
                            yield AgentEvent::Message(
                                Message::assistant().with_system_notification(
                                    SystemNotificationType::InlineMessage,
                                    format!("Goal: {goal}"),
                                )
                            );
                        }

                        None if self.grind.lock().await.is_some() => {
                            let grind = self.grind.lock().await.clone().unwrap();
                            let nudge = format!(
                                "Keep working. The grind goal is not yet complete:\n\n\
                                 **Goal:** {grind}\n\n\
                                 Continue until it is fully done."
                            );
                            let message = Message::user().with_text(&nudge)
                                .with_visibility(false, true);
                            push_message_with_id(&mut messages_to_add, message, &self.idgen);
                            yield AgentEvent::Message(
                                Message::assistant().with_system_notification(
                                    SystemNotificationType::InlineMessage,
                                    format!("Grind: {grind}"),
                                )
                            );
                        }

                        None => {
                            self.set_goal(None).await;
                            self.set_grind(None).await;
                            // Recipe retry logic owns the turn whenever a
                            // retry_config is present: it runs success checks,
                            // on_failure, and max_retries. Only when no recipe
                            // retry is configured (Skipped) does the empty-turn
                            // fallback apply.
                            match self.handle_retry_logic(&mut conversation, &session_config, &initial_messages, &session.working_dir).await {
                                Ok(RetryResult::Retried) => {
                                    info!("Retry logic triggered, restarting agent loop");
                                    messages_to_add = Conversation::default();
                                    session_manager.replace_conversation(&session_config.id, &conversation).await?;
                                    yield AgentEvent::HistoryReplaced(conversation.clone());
                                }
                                Ok(RetryResult::Skipped) if empty_response => {
                                    // No recipe retry configured, and this empty
                                    // turn would otherwise fall through to a
                                    // silent exit. Retry a bounded number of
                                    // times, then surface a visible message so
                                    // the user is never left with no response.
                                    if empty_turn_retries < MAX_EMPTY_TURN_RETRIES {
                                        empty_turn_retries += 1;
                                        retrying_after_empty_turn = true;
                                        warn!(
                                            "Provider returned an empty response; retrying ({}/{})",
                                            empty_turn_retries, MAX_EMPTY_TURN_RETRIES
                                        );
                                    } else {
                                        warn!("Provider returned an empty response after retries; ending turn");
                                        last_assistant_text = EMPTY_TURN_MESSAGE.to_string();
                                        let message = push_message_with_id(
                                            &mut messages_to_add,
                                            Message::assistant().with_text(EMPTY_TURN_MESSAGE),
                                            &self.idgen,
                                        );
                                        yield AgentEvent::Message(message);
                                        exit_chat = true;
                                    }
                                }
                                Ok(RetryResult::MaxAttemptsReached(message)) => {
                                    // Surface and persist the failure message
                                    // through the normal path so recipes don't
                                    // exit silently when retries are exhausted.
                                    let message =
                                        push_message_with_id(&mut messages_to_add, message, &self.idgen);
                                    last_assistant_text = message.as_concat_text();
                                    yield AgentEvent::Message(message);
                                    exit_chat = true;
                                }
                                Ok(_) => {
                                    exit_chat = true;
                                }
                                Err(e) => {
                                    error!("Retry logic failed: {}", e);
                                    yield AgentEvent::Message(
                                        Message::assistant().with_text(
                                            format!("Retry logic encountered an error: {}", e)
                                        )
                                    );
                                    exit_chat = true;
                                }
                            }
                        }
                    }
                }

                if is_token_cancelled(&cancel_token) {
                    if let Some(ref task) = tool_pair_summarization_task {
                        task.abort();
                    }
                }

                if let Some(task) = tool_pair_summarization_task {
                    tool_pair_summarization_done = true;
                    if let Ok(summaries) = task.await {
                        for (summary_msg, tool_id) in summaries {
                            let matching_ids: Vec<String> = conversation.messages()
                                .iter()
                                .filter(|msg| {
                                    msg.id.is_some() && msg.content.iter().any(|c| match c {
                                        MessageContent::ToolRequest(req) => req.id == tool_id,
                                        MessageContent::ToolResponse(resp) => resp.id == tool_id,
                                        _ => false,
                                    })
                                })
                                .filter_map(|msg| msg.id.clone())
                                .collect();

                            if matching_ids.len() == 2 {
                                for id in &matching_ids {
                                    session_manager.update_message_metadata(&session_config.id, id, |metadata| {
                                        metadata.with_agent_invisible()
                                    }).await?;
                                }
                                session_manager.add_message(&session_config.id, &summary_msg).await?;
                            } else {
                                warn!("Expected a tool request/reply pair, but found {} matching messages",
                                    matching_ids.len());
                            }
                        }
                    }
                }

                if let Some(output) = pending_final_output.take() {
                    preferred_turn_usage_message_id = None;
                    last_assistant_text = output.clone();
                    let message = push_message_with_id(
                        &mut messages_to_add,
                        Message::assistant().with_text(output),
                        &self.idgen,
                    );
                    yield AgentEvent::Message(message);
                }

                let mut messages_to_add = if let Some(ref inference) = inference {
                    Conversation::new_unvalidated(
                        messages_to_add
                            .into_iter()
                            .map(|message| message.with_inference_if_assistant(inference.clone())),
                    )
                } else {
                    messages_to_add
                };

                if let Some(usage) = pending_turn_usage.take() {
                    if let Some((message_id, usage)) = attach_turn_usage(
                        &mut messages_to_add,
                        &usage,
                        preferred_turn_usage_message_id.as_deref(),
                    ) {
                        yield AgentEvent::MessageUsage { message_id, usage };
                    }
                }

                {
                    let added = messages_to_add.messages_mut();
                    for index in 0..added.len() {
                        let (earlier, rest) = added.split_at_mut(index);
                        super::repetition::annotate(
                            conversation.messages().iter().chain(earlier.iter()),
                            &mut rest[0],
                            max_tool_repetitions,
                        );
                    }
                }
                for msg in &messages_to_add {
                    session_manager.add_message(&session_config.id, msg).await?;
                }
                conversation.extend(messages_to_add);

                if exit_chat && self.has_pending_steers(&session_config.id).await {
                    exit_chat = false;
                }

                if exit_chat {
                    match self
                        .emit_stop_hook_blocking(&session_config.id, &last_assistant_text, &session.working_dir.to_string_lossy(), consecutive_stop_hook_blocks)
                        .await
                    {
                        crate::hooks::HookDecision::Allow => {
                            stop_hook_handled_for_exit = true;
                            break;
                        }
                        crate::hooks::HookDecision::Deny { reason, plugin } => {
                            consecutive_stop_hook_blocks += 1;
                            if consecutive_stop_hook_blocks > stop_hook_block_cap {
                                let message = persist_message_with_id(
                                    &session_manager,
                                    &session_config.id,
                                    stop_hook_block_cap_warning(&plugin, stop_hook_block_cap),
                                    &self.idgen,
                                )
                                .await?;
                                yield AgentEvent::Message(message);
                                stop_hook_handled_for_exit = true;
                                break;
                            }
                            persist_and_push_message_with_id(
                                &session_manager,
                                &session_config.id,
                                &mut conversation,
                                stop_hook_denial_context_message(&plugin, &reason),
                                &self.idgen,
                            )
                            .await?;
                            yield AgentEvent::Message(stop_hook_denial_notification(&plugin));
                            retrying_after_stop_hook_denial = true;
                        }
                    }
                }

                tokio::task::yield_now().await;
            }

            if !last_assistant_text.is_empty() {
                tracing::Span::current().record("trace_output", last_assistant_text.as_str());
                if gen_ai_telemetry::capture_message_content() {
                    let output_json =
                        gen_ai_telemetry::simple_output_json(&last_assistant_text);
                    tracing::Span::current().record(
                        "gen_ai.output.messages",
                        output_json.as_str(),
                    );
                    reply_span.record("gen_ai.output.messages", output_json.as_str());
                }
            }
            gen_ai_telemetry::record_usage(&reply_span, &turn_total_usage);

            if !stop_hook_handled_for_exit {
                self.emit_stop_hook(&session_config.id, &last_assistant_text, &session.working_dir.to_string_lossy()).await;
            }
        }.instrument(reply_stream_span));
        Ok(inner)
    }

    pub async fn extend_system_prompt(&self, key: String, instruction: String) {
        let mut prompt_manager = self.prompt_manager.lock().await;
        prompt_manager.add_system_prompt_extra(key, instruction);
    }

    pub async fn remove_system_prompt_extra(&self, key: &str) {
        let mut prompt_manager = self.prompt_manager.lock().await;
        prompt_manager.remove_system_prompt_extra(key);
    }

    pub async fn set_goal(&self, goal: Option<String>) {
        *self.goal.lock().await = goal;
    }

    pub async fn get_goal(&self) -> Option<String> {
        self.goal.lock().await.clone()
    }

    pub async fn set_grind(&self, goal: Option<String>) {
        *self.grind.lock().await = goal;
    }

    pub async fn get_grind(&self) -> Option<String> {
        self.grind.lock().await.clone()
    }

    /// Refuses a provider or model the team file locks to another value. A
    /// replay talks to no model, so nothing is refused there.
    pub fn check_model_switch(
        &self,
        provider: &str,
        model: &str,
    ) -> Result<(), crate::config::ModelLocked> {
        if self.is_replay() {
            return Ok(());
        }
        crate::config::check_model_switch(self.config.model_lock.as_ref(), provider, model)
    }

    /// Whether the session ever moved to another provider: signed reasoning
    /// recorded without provenance then stays home (`reasoning_scope`). An
    /// unreadable journal counts as a move.
    pub(crate) async fn provider_switched(&self, session_id: &str) -> bool {
        self.config
            .session_manager
            .has_event_kind(
                session_id,
                crate::agents::reasoning_scope::PROVIDER_SWITCH_EVENT,
            )
            .await
            .unwrap_or(true)
    }

    pub async fn update_provider(
        &self,
        provider: Arc<dyn Provider>,
        model_config: kaji_providers::model::ModelConfig,
        session_id: &str,
    ) -> Result<()> {
        let provider_name = provider.get_name().to_string();
        self.check_model_switch(&provider_name, &model_config.model_name)?;
        let session_manager = self.config.session_manager.clone();
        let session_name_update_tx = self.config.session_name_update_tx.clone();
        let session_id_for_title = session_id.to_string();
        let runtime = tokio::runtime::Handle::current();
        provider.set_session_title_callback(Arc::new(move |title| {
            let session_manager = session_manager.clone();
            let session_name_update_tx = session_name_update_tx.clone();
            let session_id = session_id_for_title.clone();
            runtime.spawn(async move {
                match session_manager
                    .update_name_from_provider(&session_id, title)
                    .await
                {
                    Ok(Some(update)) => {
                        if let Some(tx) = session_name_update_tx {
                            let _ = tx.send(update);
                        }
                    }
                    Ok(None) => {}
                    Err(error) => warn!(%error, "Failed to apply provider session title"),
                }
            });
        }));

        // Normalize against the provider entry so custom/declarative providers
        // backfill `context_limit` from their known models before the config is
        // persisted as the session source of truth; otherwise auto-compaction
        // would fall back to DEFAULT_CONTEXT_LIMIT.
        let model_config = match crate::providers::get_from_registry(&provider_name).await {
            Ok(entry) => entry
                .normalize_model_config(model_config.clone())
                .unwrap_or(model_config),
            Err(_) => model_config,
        };

        let previous_provider = self
            .config
            .session_manager
            .get_session(session_id, false)
            .await
            .ok()
            .and_then(|session| session.provider_name);
        if !self.is_replay()
            && previous_provider
                .as_ref()
                .is_some_and(|previous| *previous != provider_name)
        {
            let recorded = self
                .config
                .session_manager
                .append_event(
                    session_id,
                    0,
                    crate::agents::reasoning_scope::PROVIDER_SWITCH_EVENT,
                    &serde_json::json!({ "from": previous_provider, "to": provider_name })
                        .to_string(),
                )
                .await;
            if let Err(error) = recorded {
                warn!(%error, "Failed to record the provider switch");
            }
        }

        let mut current_provider = self.provider.lock().await;
        *current_provider = Some(provider);

        self.config
            .session_manager
            .clone()
            .update(session_id)
            .provider_name(&provider_name)
            .model_config(model_config)
            .apply()
            .await
            .context("Failed to persist provider config to session")
    }

    /// Switches the session to `mode`. Under a team lock on the mode, any
    /// switch to another mode than the locked one fails with
    /// [`crate::config::ModeLocked`]; every front end goes through here.
    pub async fn update_kaji_mode(&self, mode: KajiMode, session_id: &str) -> Result<()> {
        crate::config::check_mode_switch(
            self.config.mode_lock.as_ref(),
            *self.own_kaji_mode.lock().await,
            mode,
        )?;
        if let Some(provider) = self.provider.lock().await.as_ref() {
            provider
                .update_mode(session_id, mode)
                .await
                .map_err(|e| anyhow::anyhow!("Provider rejected mode update: {e}"))?;
        }
        *self.current_kaji_mode.lock().await = mode;
        *self.own_kaji_mode.lock().await = mode;
        self.config
            .session_manager
            .clone()
            .update(session_id)
            .kaji_mode(mode)
            .apply()
            .await
            .context("Failed to persist kaji_mode to session")
    }

    pub async fn kaji_mode(&self) -> KajiMode {
        *self.current_kaji_mode.lock().await
    }

    /// The mode the next batch of calls is inspected under: for a delegated
    /// agent, never more permissive than its parent's mode as it is now
    /// (`subagent_approval::follow_parent_mode`). A replay keeps the logged
    /// mode.
    pub(crate) async fn mode_for_tool_calls(&self, session_id: &str) -> KajiMode {
        if !self.is_replay() {
            if let Ok(session) = self
                .config
                .session_manager
                .get_session(session_id, false)
                .await
            {
                return crate::agents::subagent_approval::follow_parent_mode(
                    &self.config.session_manager,
                    &session,
                    &self.own_kaji_mode,
                    &self.current_kaji_mode,
                )
                .await;
            }
        }
        *self.current_kaji_mode.lock().await
    }

    pub async fn recreate_provider_for_session(
        &self,
        session_id: &str,
        provider_name: &str,
        model_config: kaji_providers::model::ModelConfig,
    ) -> Result<()> {
        self.check_model_switch(provider_name, &model_config.model_name)?;
        let provider = self
            .create_provider_for_session(session_id, provider_name)
            .await?;
        self.switch_to_provider(provider, model_config, session_id)
            .await
    }

    /// A provider created with the extensions and working directory of
    /// `session_id`. The session keeps its current provider.
    pub async fn create_provider_for_session(
        &self,
        session_id: &str,
        provider_name: &str,
    ) -> Result<Arc<dyn Provider>> {
        let session = self
            .config
            .session_manager
            .get_session(session_id, false)
            .await
            .context("Failed to get session")?;

        let extensions = EnabledExtensionsState::extensions_or_default(
            Some(&session.extension_data),
            Config::global(),
        );

        crate::providers::create_with_working_dir(
            provider_name,
            extensions,
            session.working_dir.clone(),
        )
        .await
        .map_err(|e| anyhow!("Could not create provider: {}", e))
    }

    /// Moves `session_id` to `provider`, keeping its mode.
    pub async fn switch_to_provider(
        &self,
        provider: Arc<dyn Provider>,
        model_config: kaji_providers::model::ModelConfig,
        session_id: &str,
    ) -> Result<()> {
        self.update_provider(provider, model_config, session_id)
            .await?;

        let mode = self.kaji_mode().await;
        self.update_kaji_mode(mode, session_id).await
    }

    pub async fn update_thinking_effort(
        &self,
        session_id: &str,
        effort: ThinkingEffort,
    ) -> Result<()> {
        let current_provider = self.provider().await?;
        let provider_name = current_provider.get_name().to_string();
        let model_config = self
            .model_config_for_session(session_id)
            .await?
            .with_thinking_effort(effort);

        self.recreate_provider_for_session(session_id, &provider_name, model_config)
            .await
    }

    /// Restore the provider from session data or fall back to global config
    /// This is used when resuming a session to restore the provider state
    /// Returns true if the session's provider was replaced with a fallback.
    /// The notice the next reply opens with, if any.
    pub fn pending_session_notice(&self) -> Option<Message> {
        self.session_notice.lock().unwrap().clone()
    }

    pub async fn restore_provider_from_session(&self, session: &Session) -> Result<bool> {
        let config = Config::global();

        let provider_name = session
            .provider_name
            .clone()
            .or_else(|| config.get_kaji_provider().ok())
            .ok_or_else(|| anyhow!("Could not configure agent: missing provider"))?;

        let mut model_config = match session.model_config.clone() {
            Some(saved_config) => saved_config,
            None => {
                let model_name = config
                    .get_kaji_model()
                    .ok()
                    .ok_or_else(|| anyhow!("Could not configure agent: missing model"))?;
                crate::model_config::model_config_from_user_config(&provider_name, &model_name)
                    .map_err(|e| anyhow!("Could not configure agent: invalid model {}", e))?
            }
        };

        // if the saved model is the ACP sentinel "current", only preserve this if the provider
        // uses this sentinel to indicate it's an ACP provider that manages its model
        if model_config.model_name == crate::acp::ACP_CURRENT_MODEL {
            if let Ok(entry) = crate::providers::get_from_registry(&provider_name).await {
                if entry.metadata().default_model != crate::acp::ACP_CURRENT_MODEL {
                    model_config = crate::model_config::model_config_from_user_config(
                        &provider_name,
                        &entry.metadata().default_model,
                    )
                    .map_err(|e| anyhow!("Could not resolve default model: {}", e))?;
                }
            }
        }

        let (provider_name, model_config) = match crate::model_config::locked_session_choice(
            self.config.model_lock.as_ref(),
            &provider_name,
            &model_config,
        )? {
            Some((locked_provider, locked_model_config)) => {
                tracing::warn!(
                    session_id = %session.id,
                    saved_model = %model_config.model_name,
                    model = %locked_model_config.model_name,
                    "session resumed on the model the team locks"
                );
                *self.session_notice.lock().unwrap() = Some(
                    Message::assistant().with_system_notification(
                        SystemNotificationType::InlineMessage,
                        format!(
                            "This session was saved on {provider_name}/{}, which your team settings do not allow: it continues on {locked_provider}/{}.",
                            model_config.model_name, locked_model_config.model_name
                        ),
                    ),
                );
                (locked_provider, locked_model_config)
            }
            None => (provider_name, model_config),
        };

        let extensions =
            EnabledExtensionsState::extensions_or_default(Some(&session.extension_data), config);

        let (provider, active_model_config, provider_changed) =
            if crate::providers::get_from_registry(&provider_name)
                .await
                .is_ok()
            {
                let p = crate::providers::create_with_working_dir(
                    &provider_name,
                    extensions,
                    session.working_dir.clone(),
                )
                .await
                .map_err(|e| anyhow!("Could not create provider: {}", e))?;
                (p, model_config, false)
            } else {
                let fallback_provider_name = config
                    .get_kaji_provider()
                    .ok()
                    .filter(|name| name != &provider_name)
                    .ok_or_else(|| {
                        anyhow!(
                            "Could not create provider: provider '{}' not found",
                            provider_name
                        )
                    })?;

                tracing::warn!(
                    "Session provider '{}' unavailable, falling back to '{}'",
                    provider_name,
                    fallback_provider_name
                );

                let fallback_model_name = config.get_kaji_model().ok().ok_or_else(|| {
                    anyhow!("Could not configure fallback provider: missing model")
                })?;
                let fallback_model_config = crate::model_config::model_config_from_user_config(
                    &fallback_provider_name,
                    &fallback_model_name,
                )
                .map_err(|e| {
                    anyhow!("Could not configure fallback provider: invalid model {}", e)
                })?;

                let fallback_provider = crate::providers::create_with_working_dir(
                    &fallback_provider_name,
                    extensions,
                    session.working_dir.clone(),
                )
                .await
                .map_err(|e| {
                    anyhow!(
                        "Could not create provider '{}' or fallback '{}': {}",
                        provider_name,
                        fallback_provider_name,
                        e
                    )
                })?;

                if let Err(e) = self
                    .config
                    .session_manager
                    .update(&session.id)
                    .provider_name(&fallback_provider_name)
                    .model_config(fallback_model_config.clone())
                    .apply()
                    .await
                {
                    tracing::warn!("Failed to update session provider: {}", e);
                }

                (fallback_provider, fallback_model_config, true)
            };

        self.update_provider(provider, active_model_config, &session.id)
            .await?;
        // Propagate session mode to the new provider
        if let Some(provider) = self.provider.lock().await.as_ref() {
            provider
                .update_mode(&session.id, session.kaji_mode)
                .await
                .map_err(|e| anyhow!("Failed to propagate mode to provider: {}", e))?;
        }
        *self.current_kaji_mode.lock().await = session.kaji_mode;
        *self.own_kaji_mode.lock().await = session.kaji_mode;
        Ok(provider_changed)
    }

    /// Override the system prompt with a custom template
    pub async fn override_system_prompt(&self, template: String) {
        let mut prompt_manager = self.prompt_manager.lock().await;
        prompt_manager.set_system_prompt_override(template);
    }

    pub async fn clear_system_prompt_override(&self) {
        let mut prompt_manager = self.prompt_manager.lock().await;
        prompt_manager.clear_system_prompt_override();
    }

    pub async fn list_extension_prompts(&self, session_id: &str) -> HashMap<String, Vec<Prompt>> {
        self.extension_manager
            .list_prompts(session_id, CancellationToken::default())
            .await
            .expect("Failed to list prompts")
    }

    pub async fn get_prompt(
        &self,
        session_id: &str,
        name: &str,
        arguments: Value,
    ) -> Result<GetPromptResult> {
        // First find which extension has this prompt
        let prompts = self
            .extension_manager
            .list_prompts(session_id, CancellationToken::default())
            .await
            .map_err(|e| anyhow!("Failed to list prompts: {}", e))?;

        if let Some(extension) = prompts
            .iter()
            .find(|(_, prompt_list)| prompt_list.iter().any(|p| p.name == name))
            .map(|(extension, _)| extension)
        {
            return self
                .extension_manager
                .get_prompt(
                    session_id,
                    extension,
                    name,
                    arguments,
                    CancellationToken::default(),
                )
                .await
                .map_err(|e| anyhow!("Failed to get prompt: {}", e));
        }

        Err(anyhow!("Prompt '{}' not found", name))
    }

    pub async fn get_plan_prompt(&self, session_id: &str) -> Result<String> {
        let tools = self
            .extension_manager
            .get_prefixed_tools(session_id, None)
            .await?;
        let tools_info = tools
            .into_iter()
            .map(|tool| {
                ToolInfo::new(
                    &tool.name,
                    tool.description
                        .as_ref()
                        .map(|d| d.as_ref())
                        .unwrap_or_default(),
                    get_parameter_names(&tool),
                    None,
                )
            })
            .collect();

        let plan_prompt = self.extension_manager.get_planning_prompt(tools_info).await;

        Ok(plan_prompt)
    }

    pub async fn handle_tool_result(&self, id: String, result: ToolResult<CallToolResult>) {
        if let Err(e) = self.tool_result_tx.send((id, result)).await {
            error!("Failed to send tool result: {}", e);
        }
    }

    pub async fn create_recipe(
        &self,
        session_id: &str,
        mut messages: Conversation,
    ) -> Result<Recipe> {
        tracing::info!("Starting recipe creation with {} messages", messages.len());

        let session = self
            .config
            .session_manager
            .get_session(session_id, false)
            .await?;
        let extensions_info = self
            .extension_manager
            .get_extensions_info(&session.working_dir)
            .await;
        tracing::debug!("Retrieved {} extensions info", extensions_info.len());
        let (extension_count, tool_count) = self.total_extension_and_tool_counts(session_id).await;

        let model_config = self.model_config_for_session(session_id).await?;
        let model_name = &model_config.model_name;
        tracing::debug!("Using model: {}", model_name);

        let kaji_mode = *self.current_kaji_mode.lock().await;
        let prompt_manager = self.prompt_manager.lock().await;
        let system_prompt = prompt_manager
            .builder()
            .with_extensions(extensions_info.into_iter())
            .with_frontend_instructions(self.frontend_instructions.lock().await.clone())
            .with_extension_and_tool_counts(extension_count, tool_count)
            .with_kaji_mode(kaji_mode)
            .build();

        let recipe_prompt = prompt_manager.get_recipe_prompt().await;
        let tools: Vec<_> = self
            .extension_manager
            .get_prefixed_tools(session_id, None)
            .await
            .map_err(|e| {
                tracing::error!("Failed to get tools for recipe creation: {}", e);
                e
            })?
            .into_iter()
            .filter(super::reply_parts::is_tool_visible_to_model)
            .collect();

        messages = Conversation::new_unvalidated(recipe_conversation_history(&messages));
        messages.push(Message::user().with_text(recipe_prompt));

        let (messages, issues) = fix_conversation(messages);
        if !issues.is_empty() {
            issues
                .iter()
                .for_each(|issue| tracing::warn!(recipe.conversation.issue = issue));
        }
        let messages = Conversation::new_unvalidated(merge_consecutive_messages_for_request(
            messages.messages().clone(),
        ));

        tracing::debug!(
            "Added recipe prompt to messages, total messages: {}",
            messages.len()
        );

        tracing::info!("Calling provider to generate recipe content");
        let provider = self.provider.lock().await;
        let provider = provider.as_ref().ok_or_else(|| {
            let error = anyhow!("Provider not available during recipe creation");
            tracing::error!("{}", error);
            error
        })?;
        let (result, _usage) = crate::session_context::with_session_id(
            Some(session_id.to_string()),
            provider.complete(&model_config, &system_prompt, messages.messages(), &tools),
        )
        .await
        .map_err(|e| {
            tracing::error!("Provider completion failed during recipe creation: {}", e);
            e
        })?;

        let content = result.as_concat_text();
        tracing::debug!(
            "Provider returned content with {} characters",
            content.len()
        );

        // the response may be contained in ```json ```, strip that before parsing json
        let re = Regex::new(r"(?s)```[^\n]*\n(.*?)\n```").unwrap();
        let clean_content = re
            .captures(&content)
            .and_then(|caps| caps.get(1).map(|m| m.as_str()))
            .unwrap_or(&content)
            .trim()
            .to_string();

        let (instructions, activities) =
            if let Ok(json_content) = serde_json::from_str::<Value>(&clean_content) {
                let instructions = json_content
                    .get("instructions")
                    .ok_or_else(|| anyhow!("Missing 'instructions' in json response"))?
                    .as_str()
                    .ok_or_else(|| anyhow!("instructions' is not a string"))?
                    .to_string();

                let activities = json_content
                    .get("activities")
                    .ok_or_else(|| anyhow!("Missing 'activities' in json response"))?
                    .as_array()
                    .ok_or_else(|| anyhow!("'activities' is not an array'"))?
                    .iter()
                    .map(|act| {
                        act.as_str()
                            .map(|s| s.to_string())
                            .ok_or(anyhow!("'activities' array element is not a string"))
                    })
                    .collect::<Result<_, _>>()?;

                (instructions, activities)
            } else {
                tracing::warn!("Failed to parse JSON, falling back to string parsing");
                // If we can't get valid JSON, try string parsing
                // Use split_once to get the content after "Instructions:".
                let after_instructions = content
                    .split_once("instructions:")
                    .map(|(_, rest)| rest)
                    .unwrap_or(&content);

                // Split once more to separate instructions from activities.
                let (instructions_part, activities_text) = after_instructions
                    .split_once("activities:")
                    .unwrap_or((after_instructions, ""));

                let instructions = instructions_part
                    .trim_end_matches(|c: char| c.is_whitespace() || c == '#')
                    .trim()
                    .to_string();
                let activities_text = activities_text.trim();

                // Regex to remove bullet markers or numbers with an optional dot.
                let bullet_re = Regex::new(r"^[•\-*\d]+\.?\s*").expect("Invalid regex");

                // Process each line in the activities section.
                let activities: Vec<String> = activities_text
                    .lines()
                    .map(|line| bullet_re.replace(line, "").to_string())
                    .map(|s| s.trim().to_string())
                    .filter(|line| !line.is_empty())
                    .collect();

                (instructions, activities)
            };

        let extension_configs = get_enabled_extensions();

        let author = Author {
            contact: std::env::var("USER")
                .or_else(|_| std::env::var("USERNAME"))
                .ok(),
            metadata: None,
        };

        // Ideally we'd get the name of the provider we are using from the provider itself,
        // but it doesn't know and the plumbing looks complicated.
        let config = Config::global();
        let provider_name: String = config
            .get_kaji_provider()
            .expect("No provider configured. Run 'kaji configure' first");

        let settings = Settings {
            kaji_provider: Some(provider_name.clone()),
            kaji_model: Some(model_name.clone()),
            temperature: Some(model_config.temperature.unwrap_or(0.0)),
            max_turns: None,
        };

        tracing::debug!(
            "Building recipe with {} activities and {} extensions",
            activities.len(),
            extension_configs.len()
        );

        let (title, description) =
            if let Ok(json_content) = serde_json::from_str::<Value>(&clean_content) {
                let title = json_content
                    .get("title")
                    .and_then(|t| t.as_str())
                    .unwrap_or("Custom recipe from chat")
                    .to_string();

                let description = json_content
                    .get("description")
                    .and_then(|d| d.as_str())
                    .unwrap_or("a custom recipe instance from this chat session")
                    .to_string();

                (title, description)
            } else {
                (
                    "Custom recipe from chat".to_string(),
                    "a custom recipe instance from this chat session".to_string(),
                )
            };

        let recipe = Recipe::builder()
            .title(title)
            .description(description)
            .instructions(instructions)
            .activities(activities)
            .extensions(extension_configs)
            .settings(settings)
            .author(author)
            .build()
            .map_err(|e| {
                tracing::error!("Failed to build recipe: {}", e);
                anyhow!("Recipe build failed: {}", e)
            })?;

        tracing::info!("Recipe creation completed successfully");
        Ok(recipe)
    }
}

fn recipe_conversation_history(messages: &Conversation) -> Vec<Message> {
    // The recipe prompt has no turn-context instructions; drop the blocks.
    messages
        .agent_visible_messages()
        .into_iter()
        .filter(|message| !message.is_turn_context())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::gen_ai_telemetry::{self, test_support::SpanFieldCapture};
    use crate::permission::permission_confirmation::PrincipalType;
    use crate::plugins::discovery::{DiscoveredPlugin, PluginScope};
    use crate::providers::base::{stream_from_single_message, MessageStream, PermissionRouting};
    use crate::recipe::Response;
    use crate::session::session_manager::SessionType;
    use kaji_providers::conversation::token_usage::{ProviderUsage, Usage};
    use rmcp::model::Tool;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tempfile::TempDir;

    /// Un `$HOME` versionné — des dotfiles sous git — ne doit pas devenir « le
    /// projet » de tout répertoire non versionné de la machine : son
    /// `.kaji/hooks.yaml` s'appliquerait partout.
    #[test]
    fn a_versioned_home_never_becomes_the_project_root() {
        let home = TempDir::new().unwrap();
        std::fs::create_dir_all(home.path().join(".git")).unwrap();
        let repo = home.path().join("workspace/repo");
        let deep = repo.join("crates/kaji");
        std::fs::create_dir_all(deep.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join(".git")).unwrap();

        assert_eq!(
            project_root(&repo.join("crates"), Some(home.path())),
            repo,
            "la racine reste le dépôt le plus proche sous le home"
        );
        let unversioned = home.path().join("scratch");
        std::fs::create_dir_all(&unversioned).unwrap();
        assert_eq!(
            project_root(&unversioned, Some(home.path())),
            unversioned,
            "sans dépôt sous le home, le répertoire courant est sa propre racine"
        );
    }

    #[test]
    fn recipe_history_excludes_turn_context_events() {
        use crate::conversation::message::MessageMetadata;

        let history = Conversation::new_unvalidated([
            Message::user().with_text("build me a recipe"),
            Message::user()
                .with_text("<turn-context>cwd /repo</turn-context>")
                .with_metadata(MessageMetadata::agent_only().with_turn_context()),
            Message::assistant().with_text("on it"),
        ]);

        let texts: Vec<String> = recipe_conversation_history(&history)
            .iter()
            .map(|message| message.as_concat_text())
            .collect();
        assert_eq!(texts, ["build me a recipe", "on it"]);
    }

    async fn tracing_test_agent_and_session() -> (Agent, Session, TempDir) {
        let data_dir = TempDir::new().unwrap();
        let data_path = data_dir.path().to_path_buf();
        let session_manager = Arc::new(SessionManager::new(data_path.clone()));
        let agent = Agent::with_config(AgentConfig::new(
            Arc::clone(&session_manager),
            Arc::new(PermissionManager::new(data_path)),
            None,
            KajiMode::default(),
            false,
            KajiPlatform::KajiCli,
        ));
        let session = session_manager
            .create_session(
                std::env::current_dir().unwrap(),
                "otel-tool-span".to_string(),
                SessionType::Hidden,
                KajiMode::default(),
            )
            .await
            .unwrap();
        (agent, session, data_dir)
    }

    #[tokio::test]
    async fn tool_dispatch_records_gen_ai_span_attributes() {
        use kaji_test_support::otel::clear_otel_env;
        use rmcp::object;

        let _env = clear_otel_env(&[(gen_ai_telemetry::CAPTURE_MESSAGE_CONTENT_ENV, "true")]);
        let capture = SpanFieldCapture::new("dispatch_tool_call");
        let _subscriber = capture.clone().set_default();
        let (agent, session, _data_dir) = tracing_test_agent_and_session().await;
        let tool_name =
            crate::agents::platform_extensions::scheduler::MANAGE_SCHEDULE_TOOL_NAME_COMPLETE;
        let tool_call =
            CallToolRequestParams::new(tool_name).with_arguments(object!({ "action": "list" }));

        let (request_id, result) = agent
            .dispatch_tool_call(
                tool_call,
                "call-42".to_string(),
                Some(CancellationToken::new()),
                &session,
            )
            .await;
        assert_eq!(request_id, "call-42");
        let result = result.unwrap();
        assert!(result.result.await.is_err());

        let fields = capture.fields();
        assert_eq!(fields["gen_ai.operation.name"], "execute_tool");
        assert_eq!(fields["gen_ai.tool.name"], tool_name);
        assert_eq!(fields["gen_ai.tool.call.id"], "call-42");
        assert_eq!(fields["gen_ai.conversation.id"], session.id);
        let arguments: Value =
            serde_json::from_str(fields["gen_ai.tool.call.arguments"].as_str().unwrap()).unwrap();
        assert_eq!(arguments["action"], "list");
        let output: Value = serde_json::from_str(fields["output"].as_str().unwrap()).unwrap();
        assert_eq!(output["status"], "error");
        assert!(!fields.contains_key("gen_ai.tool.call.result"));
    }

    #[tokio::test]
    async fn successful_tool_result_is_recorded_after_execution() {
        use kaji_test_support::otel::clear_otel_env;
        use rmcp::model::ContentBlock;

        let _env = clear_otel_env(&[(gen_ai_telemetry::CAPTURE_MESSAGE_CONTENT_ENV, "true")]);
        let capture = SpanFieldCapture::new("successful_tool");
        let _subscriber = capture.clone().set_default();
        let (agent, session, _data_dir) = tracing_test_agent_and_session().await;
        let tool_call = CallToolRequestParams::new("test_tool");
        let span = tracing::info_span!(
            "successful_tool",
            output = tracing::field::Empty,
            gen_ai.tool.call.result = tracing::field::Empty,
        );
        let entered = span.enter();
        let result = agent.with_post_tool_hook(
            ToolCallResult::from(Ok(CallToolResult::success(vec![ContentBlock::text(
                "done",
            )]))),
            &tool_call,
            &session,
            "test-call".to_string(),
            None,
        );
        drop(entered);
        drop(span);

        assert!(result.result.await.is_ok());
        let fields = capture.fields();
        let result: Value =
            serde_json::from_str(fields["gen_ai.tool.call.result"].as_str().unwrap()).unwrap();
        assert_eq!(result["content"][0]["text"], "done");
        let output: Value = serde_json::from_str(fields["output"].as_str().unwrap()).unwrap();
        assert_eq!(output["status"], "success");
    }

    #[test]
    fn ensure_message_event_id_assigns_missing_ids_and_preserves_existing_ids() {
        let idgen = default_idgen();
        let generated = ensure_message_event_id(
            AgentEvent::Message(Message::assistant().with_text("hello")),
            &idgen,
        );
        let AgentEvent::Message(generated_message) = generated else {
            panic!("expected message event");
        };
        let generated_id = generated_message
            .id
            .as_deref()
            .expect("generated message id");
        assert!(generated_id.starts_with("msg_"));

        let preserved = ensure_message_event_id(
            AgentEvent::Message(
                Message::assistant()
                    .with_id("provider-message-id")
                    .with_text("hello"),
            ),
            &idgen,
        );
        let AgentEvent::Message(preserved_message) = preserved else {
            panic!("expected message event");
        };
        assert_eq!(preserved_message.id.as_deref(), Some("provider-message-id"));

        let non_message =
            ensure_message_event_id(AgentEvent::HistoryReplaced(Conversation::empty()), &idgen);
        assert!(matches!(non_message, AgentEvent::HistoryReplaced(_)));
    }

    /// Deux `Agent`s montés sur la même graine nomment identiquement les
    /// messages qui arrivent sans id — la propriété dont dépend l'égalité de
    /// deux rejeux d'un même journal.
    #[test]
    fn the_identity_boundary_follows_the_agents_idgen() {
        let anonymous = || AgentEvent::Message(Message::assistant().with_text("hello"));
        let id_of = |event: AgentEvent| {
            let AgentEvent::Message(message) = event else {
                panic!("expected message event");
            };
            message.id.expect("generated message id")
        };

        let first: Arc<dyn IdGen> = Arc::new(crate::replay::idgen::SessionIdGen::new("seed"));
        let second: Arc<dyn IdGen> = Arc::new(crate::replay::idgen::SessionIdGen::new("seed"));
        assert_eq!(
            id_of(ensure_message_event_id(anonymous(), &first)),
            id_of(ensure_message_event_id(anonymous(), &second))
        );
        assert_ne!(
            id_of(ensure_message_event_id(anonymous(), &first)),
            id_of(ensure_message_event_id(anonymous(), &default_idgen()))
        );
    }

    #[test]
    fn resolve_use_login_shell_path_defaults_by_platform() {
        assert!(resolve_use_login_shell_path(
            None,
            &KajiPlatform::KajiDesktop
        ));
        assert!(!resolve_use_login_shell_path(None, &KajiPlatform::KajiCli));
    }

    #[test]
    fn resolve_use_login_shell_path_explicit_overrides_platform() {
        assert!(resolve_use_login_shell_path(
            Some(true),
            &KajiPlatform::KajiCli
        ));
        assert!(!resolve_use_login_shell_path(
            Some(false),
            &KajiPlatform::KajiDesktop
        ));
    }

    #[test]
    fn user_event_projection_preserves_hidden_tool_response_wrapper() {
        use rmcp::model::{Annotations, ContentBlock, Role, TextContent};

        let hidden_only = Message::user().with_tool_response(
            "tool-1",
            Ok(CallToolResult::success(vec![ContentBlock::Text(
                TextContent::new("provider-only")
                    .with_annotations(Annotations::default().with_audience(vec![Role::Assistant])),
            )])),
        );

        let projected = project_message_for_user_event(&hidden_only);
        let result = projected.content[0]
            .as_tool_response()
            .expect("hidden tool response wrapper")
            .tool_result
            .as_ref()
            .expect("successful hidden tool result");
        assert!(result.content.is_empty());
    }

    #[test]
    fn agent_visible_message_text_excludes_user_only_blocks() {
        use rmcp::model::{Annotations, Role, TextContent};

        let user_only = TextContent::new("SECRET_USER_ONLY")
            .with_annotations(Annotations::default().with_audience(vec![Role::User]));
        let message = Message::user()
            .with_text("/goal visible objective")
            .with_content(MessageContent::Text(user_only));

        assert_eq!(
            agent_visible_message_text(&message),
            "/goal visible objective"
        );
    }

    struct ActionRequiredProvider {
        handled: tokio::sync::Mutex<Vec<(String, PermissionConfirmation)>>,
    }

    impl ActionRequiredProvider {
        fn new() -> Self {
            Self {
                handled: tokio::sync::Mutex::new(Vec::new()),
            }
        }
    }

    impl std::fmt::Debug for ActionRequiredProvider {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("ActionRequiredProvider").finish()
        }
    }

    #[async_trait::async_trait]
    impl crate::providers::base::Provider for ActionRequiredProvider {
        fn get_name(&self) -> &str {
            "test-action-required"
        }
        async fn stream(
            &self,
            _: &kaji_providers::model::ModelConfig,
            _: &str,
            _: &[crate::conversation::message::Message],
            _: &[rmcp::model::Tool],
        ) -> Result<crate::providers::base::MessageStream, ProviderError> {
            unimplemented!()
        }
        fn permission_routing(&self) -> PermissionRouting {
            PermissionRouting::ActionRequired
        }
        async fn handle_permission_confirmation(
            &self,
            request_id: &str,
            confirmation: &PermissionConfirmation,
        ) -> bool {
            self.handled
                .lock()
                .await
                .push((request_id.to_string(), confirmation.clone()));
            request_id == "known"
        }
    }

    #[tokio::test]
    async fn test_handle_confirmation_routes_to_provider() {
        let agent = Agent::new();
        let provider = Arc::new(ActionRequiredProvider::new());
        *agent.provider.lock().await =
            Some(provider.clone() as Arc<dyn crate::providers::base::Provider>);

        // Known request_id → provider handles it, confirmation_router NOT called
        agent
            .handle_confirmation(
                "known".to_string(),
                PermissionConfirmation {
                    principal_type: PrincipalType::Tool,
                    permission: crate::permission::Permission::AllowOnce,
                },
            )
            .await;
        assert_eq!(provider.handled.lock().await.len(), 1);

        // Unknown request_id → provider returns false, falls through to confirmation_router
        // Register first so deliver() has somewhere to send
        let rx = agent
            .tool_confirmation_router
            .register("unknown".to_string())
            .await;
        agent
            .handle_confirmation(
                "unknown".to_string(),
                PermissionConfirmation {
                    principal_type: PrincipalType::Tool,
                    permission: crate::permission::Permission::DenyOnce,
                },
            )
            .await;
        assert_eq!(provider.handled.lock().await.len(), 2);
        // Verify the fallthrough went to confirmation_router
        let conf = rx.await.unwrap();
        assert_eq!(conf.permission, crate::permission::Permission::DenyOnce);
    }

    fn deny() -> PermissionConfirmation {
        PermissionConfirmation {
            principal_type: PrincipalType::Tool,
            permission: crate::permission::Permission::DenyOnce,
        }
    }

    /// A provider that takes the confirmation itself (`claude_code`, ACP)
    /// has no way to carry the user's reason: the reason is not kept for a
    /// later call that reuses the id.
    #[tokio::test]
    async fn a_reason_the_provider_cannot_carry_is_not_kept() {
        let agent = Agent::new();
        let provider = Arc::new(ActionRequiredProvider::new());
        *agent.provider.lock().await =
            Some(provider.clone() as Arc<dyn crate::providers::base::Provider>);
        agent
            .handle_confirmation_with_note("known".to_string(), deny(), Some("use make".into()))
            .await;
        assert_eq!(provider.handled.lock().await.len(), 1);
        assert!(!agent.denial_notes_reach_model().await);
        assert_eq!(
            agent.tool_confirmation_router.take_denial_note("known"),
            None,
            "the reason never reached the model; it must not wait for the next call named `known`"
        );
    }

    /// A denial no one waits for any more (the turn was cancelled) leaves no
    /// reason behind for a later call that reuses the id.
    #[tokio::test]
    async fn a_reason_for_a_call_no_one_waits_for_is_not_kept() {
        let agent = Agent::new();
        agent
            .handle_confirmation_with_note("call_0".to_string(), deny(), Some("use make".into()))
            .await;
        assert_eq!(
            agent.tool_confirmation_router.take_denial_note("call_0"),
            None
        );
        assert!(agent.denial_notes_reach_model().await);
    }

    #[tokio::test]
    async fn test_handle_confirmation_noop_provider() {
        let agent = Agent::new();
        // No provider set → Noop routing, goes straight to confirmation_router
        // Register first so deliver() has somewhere to send
        let rx = agent
            .tool_confirmation_router
            .register("any".to_string())
            .await;
        agent
            .handle_confirmation(
                "any".to_string(),
                PermissionConfirmation {
                    principal_type: PrincipalType::Tool,
                    permission: crate::permission::Permission::AllowOnce,
                },
            )
            .await;

        let conf = rx.await.unwrap();
        assert_eq!(conf.permission, crate::permission::Permission::AllowOnce);
    }

    const ALWAYS_BLOCK_SCRIPT: &str = r#"#!/bin/sh
echo blocked >> "$PLUGIN_ROOT/hook.log"
echo "always block" >&2
exit 2
"#;

    const ALTERNATE_BLOCK_ALLOW_SCRIPT: &str = r#"#!/bin/sh
count_file="$PLUGIN_ROOT/count"
count=0
if [ -f "$count_file" ]; then
  count=$(cat "$count_file")
fi
count=$((count + 1))
echo "$count" > "$count_file"
echo "$count" >> "$PLUGIN_ROOT/hook.log"
if [ $((count % 2)) -eq 1 ]; then
  echo "block $count" >&2
  exit 2
fi
exit 0
"#;

    const RECORD_PAYLOAD_SCRIPT: &str = r#"#!/bin/sh
cat > "$PLUGIN_ROOT/payload.json"
exit 0
"#;

    struct StopHookTestEnv {
        temp_dir: TempDir,
        hook_log: PathBuf,
        payload_path: PathBuf,
    }

    impl StopHookTestEnv {
        fn new(script: &str) -> Result<Self> {
            let temp_dir = tempfile::tempdir()?;
            let plugin_dir = temp_dir.path().join("stop-blocker");
            std::fs::create_dir_all(plugin_dir.join("hooks"))?;
            std::fs::write(
                plugin_dir.join("hooks/hooks.json"),
                r#"{
  "hooks": {
    "Stop": [
      {
        "hooks": [
          { "type": "command", "command": "sh ${PLUGIN_ROOT}/block.sh" }
        ]
      }
    ]
  }
}
"#,
            )?;
            std::fs::write(plugin_dir.join("block.sh"), script)?;

            Ok(Self {
                temp_dir,
                hook_log: plugin_dir.join("hook.log"),
                payload_path: plugin_dir.join("payload.json"),
            })
        }

        fn hook_manager(&self) -> crate::hooks::HookManager {
            crate::hooks::HookManager::from_plugins_for_test(vec![DiscoveredPlugin {
                name: "stop-blocker".into(),
                root: self.temp_dir.path().join("stop-blocker"),
                scope: PluginScope::Project,
            }])
        }

        fn data_dir(&self) -> PathBuf {
            self.temp_dir.path().join("data")
        }

        fn hook_invocations(&self) -> usize {
            std::fs::read_to_string(&self.hook_log)
                .unwrap_or_default()
                .lines()
                .count()
        }

        fn stop_payload(&self) -> Result<Value> {
            let payload = std::fs::read_to_string(&self.payload_path)?;
            Ok(serde_json::from_str(&payload)?)
        }
    }

    struct SessionStartHookTestEnv {
        temp_dir: TempDir,
        hook_log: PathBuf,
    }

    impl SessionStartHookTestEnv {
        fn new() -> Result<Self> {
            let temp_dir = tempfile::tempdir()?;
            let plugin_dir = temp_dir.path().join("session-start");
            std::fs::create_dir_all(plugin_dir.join("hooks"))?;
            std::fs::write(
                plugin_dir.join("hooks/hooks.json"),
                r#"{
  "hooks": {
    "SessionStart": [
      {
        "hooks": [
          { "type": "command", "command": "sh ${PLUGIN_ROOT}/start.sh" }
        ]
      }
    ]
  }
}
"#,
            )?;
            std::fs::write(
                plugin_dir.join("start.sh"),
                r#"#!/bin/sh
echo start >> "$PLUGIN_ROOT/hook.log"
"#,
            )?;

            Ok(Self {
                temp_dir,
                hook_log: plugin_dir.join("hook.log"),
            })
        }

        fn hook_manager(&self) -> crate::hooks::HookManager {
            crate::hooks::HookManager::from_plugins_for_test(vec![DiscoveredPlugin {
                name: "session-start".into(),
                root: self.temp_dir.path().join("session-start"),
                scope: PluginScope::Project,
            }])
        }

        fn data_dir(&self) -> PathBuf {
            self.temp_dir.path().join("data")
        }

        fn hook_invocations(&self) -> usize {
            std::fs::read_to_string(&self.hook_log)
                .unwrap_or_default()
                .lines()
                .count()
        }
    }

    struct CountingTextProvider {
        call_count: AtomicUsize,
    }

    impl CountingTextProvider {
        fn new() -> Self {
            Self {
                call_count: AtomicUsize::new(0),
            }
        }

        fn call_count(&self) -> usize {
            self.call_count.load(Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl crate::providers::base::Provider for CountingTextProvider {
        async fn stream(
            &self,
            _model_config: &kaji_providers::model::ModelConfig,
            _system_prompt: &str,
            _messages: &[Message],
            _tools: &[Tool],
        ) -> Result<MessageStream, ProviderError> {
            let call = self.call_count.fetch_add(1, Ordering::SeqCst);
            let message = Message::assistant().with_text(format!("provider response {call}"));
            let usage = ProviderUsage::new("mock-model".to_string(), Usage::default());
            Ok(stream_from_single_message(message, usage))
        }

        fn get_name(&self) -> &str {
            "counting-text"
        }
    }

    struct RateLimitedProvider;

    #[async_trait::async_trait]
    impl crate::providers::base::Provider for RateLimitedProvider {
        async fn stream(
            &self,
            _model_config: &kaji_providers::model::ModelConfig,
            _system_prompt: &str,
            _messages: &[Message],
            _tools: &[Tool],
        ) -> Result<MessageStream, ProviderError> {
            Err(ProviderError::RateLimitExceeded {
                details: "slow down".to_string(),
                retry_delay: None,
            })
        }

        fn get_name(&self) -> &str {
            "rate-limited"
        }
    }

    struct ChunkedTextProvider;

    #[async_trait::async_trait]
    impl crate::providers::base::Provider for ChunkedTextProvider {
        async fn stream(
            &self,
            _model_config: &kaji_providers::model::ModelConfig,
            _system_prompt: &str,
            _messages: &[Message],
            _tools: &[Tool],
        ) -> Result<MessageStream, ProviderError> {
            let usage = ProviderUsage::new("mock-model".to_string(), Usage::default());
            Ok(Box::pin(futures::stream::iter(vec![
                Ok((Some(Message::assistant().with_text("streamed ")), None)),
                Ok((
                    Some(Message::assistant().with_text("assistant reply")),
                    Some(usage),
                )),
            ])))
        }

        fn get_name(&self) -> &str {
            "chunked-text"
        }
    }

    struct OutputLimitMarkerProvider {
        include_content: bool,
        call_count: AtomicUsize,
    }

    impl OutputLimitMarkerProvider {
        fn new(include_content: bool) -> Self {
            Self {
                include_content,
                call_count: AtomicUsize::new(0),
            }
        }

        fn call_count(&self) -> usize {
            self.call_count.load(Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl crate::providers::base::Provider for OutputLimitMarkerProvider {
        async fn stream(
            &self,
            _model_config: &kaji_providers::model::ModelConfig,
            _system_prompt: &str,
            _messages: &[Message],
            _tools: &[Tool],
        ) -> Result<MessageStream, ProviderError> {
            self.call_count.fetch_add(1, Ordering::SeqCst);
            let message_id = "provider-output-limit";
            let content = Message::assistant()
                .with_text("Partial answer")
                .with_id(message_id);
            let mut marker = Message::assistant().with_id(message_id);
            marker.metadata.output_token_limit_reached = true;
            let usage = ProviderUsage::new("mock-model".to_string(), Usage::default());

            let mut events = Vec::new();
            if self.include_content {
                events.push(Ok((Some(content), None)));
            }
            events.push(Ok((Some(marker), Some(usage))));
            Ok(Box::pin(futures::stream::iter(events)))
        }

        fn get_name(&self) -> &str {
            "output-limit-marker"
        }
    }

    struct RefusingProvider {
        call_count: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl crate::providers::base::Provider for RefusingProvider {
        async fn stream(
            &self,
            _model_config: &kaji_providers::model::ModelConfig,
            _system_prompt: &str,
            _messages: &[Message],
            _tools: &[Tool],
        ) -> Result<MessageStream, ProviderError> {
            self.call_count.fetch_add(1, Ordering::SeqCst);
            Ok(Box::pin(futures::stream::once(async {
                Err(ProviderError::Refusal {
                    details: "This request was declined.".to_string(),
                    category: Some("cyber".to_string()),
                })
            })))
        }

        fn get_name(&self) -> &str {
            "refusing"
        }
    }

    #[tokio::test]
    async fn refusal_exits_turn_without_recipe_retry() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let provider = Arc::new(RefusingProvider {
            call_count: AtomicUsize::new(0),
        });
        let hook_manager = crate::hooks::HookManager::from_plugins_for_test(vec![]);
        let (agent, session_id) =
            create_test_agent(temp_dir.path().join("data"), hook_manager, provider.clone()).await?;

        let session_config = SessionConfig {
            id: session_id,
            schedule_id: None,
            max_turns: Some(10),
            retry_config: Some(crate::agents::types::RetryConfig {
                max_retries: 3,
                checks: vec![crate::agents::types::SuccessCheck::Shell {
                    command: "false".to_string(),
                }],
                on_failure: None,
                timeout_seconds: None,
                on_failure_timeout_seconds: None,
            }),
        };

        let reply_stream = agent
            .reply(Message::user().with_text("hi"), session_config, None)
            .await?;
        tokio::pin!(reply_stream);
        let mut emitted_refusal_id = None;
        while let Some(event) = reply_stream.next().await {
            if let AgentEvent::Message(message) = event? {
                if message.error_kind()
                    == Some(crate::conversation::message::MessageErrorKind::Refusal)
                {
                    emitted_refusal_id = message.id;
                }
            }
        }

        assert_eq!(
            provider.call_count.load(Ordering::SeqCst),
            1,
            "a refused request must not be resent"
        );
        let emitted_refusal_id =
            emitted_refusal_id.expect("refusal message should be emitted with an ID");
        assert!(emitted_refusal_id.starts_with("msg_"));
        Ok(())
    }

    async fn create_test_agent(
        data_dir: PathBuf,
        hook_manager: crate::hooks::HookManager,
        provider: Arc<dyn crate::providers::base::Provider>,
    ) -> Result<(Agent, String)> {
        create_test_agent_of_type(data_dir, hook_manager, provider, SessionType::Hidden).await
    }

    /// `session_start` ne tire que dans une session qu'un utilisateur ouvre
    /// lui-même : un test de ce hook doit donc en créer une (voir
    /// [`opens_a_user_session`]).
    async fn create_test_agent_of_type(
        data_dir: PathBuf,
        hook_manager: crate::hooks::HookManager,
        provider: Arc<dyn crate::providers::base::Provider>,
        session_type: SessionType,
    ) -> Result<(Agent, String)> {
        let session_manager = Arc::new(SessionManager::new(data_dir.clone()));
        let permission_manager = Arc::new(PermissionManager::new(data_dir));
        let config = AgentConfig::new(
            session_manager.clone(),
            permission_manager,
            None,
            KajiMode::Auto,
            true,
            KajiPlatform::KajiCli,
        );
        let mut agent = Agent::with_config(config);
        agent.set_hook_manager_for_test(hook_manager);
        let session = session_manager
            .create_session(
                PathBuf::default(),
                "test".to_string(),
                session_type,
                KajiMode::Auto,
            )
            .await?;
        agent
            .update_provider(
                provider,
                kaji_providers::model::ModelConfig::new("mock-model"),
                &session.id,
            )
            .await?;
        Ok((agent, session.id))
    }

    async fn create_stop_hook_test_agent(
        env: &StopHookTestEnv,
        stop_hook_block_cap: u32,
    ) -> Result<(Agent, String, Arc<CountingTextProvider>)> {
        let provider = Arc::new(CountingTextProvider::new());
        let (mut agent, session_id) =
            create_test_agent(env.data_dir(), env.hook_manager(), provider.clone()).await?;
        agent.set_stop_hook_block_cap_for_test(stop_hook_block_cap);
        Ok((agent, session_id, provider))
    }

    async fn run_stop_hook_test_turn(
        agent: &Agent,
        session_id: &str,
        text: &str,
    ) -> Result<Vec<Message>> {
        let session_config = SessionConfig {
            id: session_id.to_string(),
            schedule_id: None,
            max_turns: Some(10),
            retry_config: None,
        };
        let reply_stream = agent
            .reply(Message::user().with_text(text), session_config, None)
            .await?;
        tokio::pin!(reply_stream);

        let mut messages = Vec::new();
        while let Some(event) = reply_stream.next().await {
            match event? {
                AgentEvent::Message(message) => messages.push(message),
                AgentEvent::McpNotification(_)
                | AgentEvent::HistoryReplaced(_)
                | AgentEvent::Usage(_)
                | AgentEvent::MessageUsage { .. } => {}
            }
        }
        Ok(messages)
    }

    fn visible_texts(messages: &[Message]) -> Vec<String> {
        messages
            .iter()
            .map(Message::as_concat_text)
            .filter(|text| !text.is_empty())
            .collect()
    }

    #[tokio::test]
    async fn output_limit_marker_is_emitted_and_persisted() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let hook_manager = crate::hooks::HookManager::from_plugins_for_test(vec![]);
        let provider = Arc::new(OutputLimitMarkerProvider::new(true));
        let (agent, session_id) =
            create_test_agent(temp_dir.path().join("data"), hook_manager, provider).await?;

        let messages = run_stop_hook_test_turn(&agent, &session_id, "hello").await?;
        let marker = messages
            .iter()
            .find(|message| message.metadata.output_token_limit_reached)
            .expect("output-limit marker should be emitted");
        assert!(marker.content.is_empty());
        assert_eq!(marker.id.as_deref(), Some("provider-output-limit"));

        let session = agent
            .config
            .session_manager
            .get_session(&session_id, true)
            .await?;
        let conversation = session
            .conversation
            .expect("session should have a conversation");
        let persisted = conversation
            .messages()
            .iter()
            .find(|message| message.id.as_deref() == Some("provider-output-limit"))
            .expect("provider response should be persisted");
        assert_eq!(persisted.as_concat_text(), "Partial answer");
        assert!(persisted.metadata.output_token_limit_reached);
        assert!(persisted.metadata.usage.is_some());

        Ok(())
    }

    #[tokio::test]
    async fn zero_content_output_limit_is_persisted_without_empty_response_retry() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let hook_manager = crate::hooks::HookManager::from_plugins_for_test(vec![]);
        let provider = Arc::new(OutputLimitMarkerProvider::new(false));
        let (agent, session_id) =
            create_test_agent(temp_dir.path().join("data"), hook_manager, provider.clone()).await?;

        run_stop_hook_test_turn(&agent, &session_id, "hello").await?;

        assert_eq!(provider.call_count(), 1);
        let session = agent
            .config
            .session_manager
            .get_session(&session_id, true)
            .await?;
        let conversation = session
            .conversation
            .expect("session should have a conversation");
        let persisted = conversation
            .messages()
            .iter()
            .find(|message| message.id.as_deref() == Some("provider-output-limit"))
            .expect("zero-content output-limit marker should be persisted");
        assert!(persisted.content.is_empty());
        assert!(persisted.metadata.user_visible);
        assert!(!persisted.metadata.agent_visible);
        assert!(persisted.metadata.output_token_limit_reached);
        assert!(conversation
            .agent_visible_messages()
            .iter()
            .all(|message| message.id.as_deref() != Some("provider-output-limit")));

        Ok(())
    }

    #[tokio::test]
    async fn session_start_hook_emits_once_for_first_reply_turn() -> Result<()> {
        let env = SessionStartHookTestEnv::new()?;
        let provider = Arc::new(CountingTextProvider::new());
        let (agent, session_id) = create_test_agent_of_type(
            env.data_dir(),
            env.hook_manager(),
            provider.clone(),
            SessionType::User,
        )
        .await?;

        run_stop_hook_test_turn(&agent, &session_id, "first").await?;
        run_stop_hook_test_turn(&agent, &session_id, "second").await?;

        assert_eq!(env.hook_invocations(), 1);
        assert_eq!(provider.call_count(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn skipped_user_message_does_not_enter_empty_response_retry_loop() -> Result<()> {
        use rmcp::model::{Annotations, Role, TextContent};

        // Legacy only: under KAJI_STATE_MACHINE=1 the skipped message is
        // persisted agent-visible, a divergence this test does not cover.
        let _guard = env_lock::lock_env([("KAJI_STATE_MACHINE", None::<&str>)]);
        let env = SessionStartHookTestEnv::new()?;
        let provider = Arc::new(CountingTextProvider::new());
        let hook_manager = env.hook_manager();
        let (agent, session_id) = create_test_agent_of_type(
            env.data_dir(),
            hook_manager,
            provider.clone(),
            SessionType::User,
        )
        .await?;
        let session_config = SessionConfig {
            id: session_id.clone(),
            schedule_id: None,
            max_turns: Some(10),
            retry_config: None,
        };
        let user_only_content = MessageContent::Text(
            TextContent::new("user-only")
                .with_annotations(Annotations::default().with_audience(vec![Role::User])),
        );

        let mut stream = agent
            .reply(
                Message::user().with_content(user_only_content),
                session_config,
                None,
            )
            .await?;

        assert!(stream.next().await.is_none());
        assert_eq!(provider.call_count.load(Ordering::SeqCst), 0);
        assert_eq!(env.hook_invocations(), 0);
        let session = agent
            .config
            .session_manager
            .get_session(&session_id, true)
            .await?;
        let conversation = session.conversation.unwrap();
        assert_eq!(conversation.messages().len(), 1);
        assert!(!conversation.messages()[0].is_agent_visible());

        let visible_session_config = SessionConfig {
            id: session_id.clone(),
            schedule_id: None,
            max_turns: Some(10),
            retry_config: None,
        };
        let mut visible_stream = agent
            .reply(
                Message::user().with_text("agent-visible"),
                visible_session_config,
                None,
            )
            .await?;
        while let Some(event) = visible_stream.next().await {
            event?;
        }
        assert_eq!(provider.call_count.load(Ordering::SeqCst), 1);
        assert_eq!(env.hook_invocations(), 1);

        let final_session_config = SessionConfig {
            id: session_id,
            schedule_id: None,
            max_turns: Some(10),
            retry_config: None,
        };
        let mut final_stream = agent
            .reply(
                Message::user().with_text("second-agent-visible"),
                final_session_config,
                None,
            )
            .await?;
        while let Some(event) = final_stream.next().await {
            event?;
        }
        assert_eq!(provider.call_count.load(Ordering::SeqCst), 2);
        assert_eq!(env.hook_invocations(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn stop_hook_block_cap_allows_configured_consecutive_blocks_then_overrides() -> Result<()>
    {
        let env = StopHookTestEnv::new(ALWAYS_BLOCK_SCRIPT)?;
        let (agent, session_id, provider) = create_stop_hook_test_agent(&env, 2).await?;

        let messages = run_stop_hook_test_turn(&agent, &session_id, "hello").await?;
        let texts = visible_texts(&messages);

        assert_eq!(
            provider.call_count(),
            3,
            "cap=2 should allow two blocked retries, then override on the third block"
        );
        assert_eq!(
            env.hook_invocations(),
            3,
            "Stop hook should run for the initial response plus the two honored retries"
        );
        assert!(texts.iter().any(|text| text == "provider response 0"));
        assert!(texts.iter().any(|text| text == "provider response 1"));
        assert!(texts.iter().any(|text| text == "provider response 2"));
        assert!(messages.iter().any(|message| {
            message.content.iter().any(|content| {
                matches!(
                    content,
                    MessageContent::SystemNotification(notification)
                        if notification.msg.contains("more than 2 consecutive times")
                            && notification.msg.contains("KAJI_STOP_HOOK_BLOCK_CAP")
                )
            })
        }));

        let stored_session = agent
            .config
            .session_manager
            .get_session(&session_id, true)
            .await?;
        let stored_messages = stored_session
            .conversation
            .expect("session should have stored conversation");
        let stop_hook_context_messages = stored_messages
            .messages()
            .iter()
            .filter(|message| {
                message.role == rmcp::model::Role::User
                    && !message.is_user_visible()
                    && message.is_agent_visible()
                    && message
                        .as_concat_text()
                        .contains("Address this policy hook denial")
            })
            .collect::<Vec<_>>();
        assert_eq!(stop_hook_context_messages.len(), 2);
        assert!(stop_hook_context_messages.iter().all(|message| {
            message
                .id
                .as_deref()
                .is_some_and(|id| id.starts_with("msg_"))
        }));

        Ok(())
    }

    #[tokio::test]
    async fn stop_hook_block_cap_counts_only_consecutive_blocks() -> Result<()> {
        let env = StopHookTestEnv::new(ALTERNATE_BLOCK_ALLOW_SCRIPT)?;
        let (agent, session_id, provider) = create_stop_hook_test_agent(&env, 1).await?;

        let first_turn = run_stop_hook_test_turn(&agent, &session_id, "first").await?;
        let second_turn = run_stop_hook_test_turn(&agent, &session_id, "second").await?;
        let mut texts = visible_texts(&first_turn);
        texts.extend(visible_texts(&second_turn));

        assert_eq!(
            provider.call_count(),
            4,
            "each turn should honor one block, retry, then stop when the next Stop hook allows"
        );
        assert_eq!(env.hook_invocations(), 4);
        assert!(texts.iter().any(|text| text == "provider response 0"));
        assert!(texts.iter().any(|text| text == "provider response 1"));
        assert!(texts.iter().any(|text| text == "provider response 2"));
        assert!(texts.iter().any(|text| text == "provider response 3"));
        assert!(
            !texts
                .iter()
                .any(|text| text.contains("overriding and ending turn")),
            "non-consecutive Stop hook blocks should not trip the cap warning"
        );

        Ok(())
    }

    #[tokio::test]
    async fn stop_hook_payload_includes_streamed_assistant_reply_text() -> Result<()> {
        let env = StopHookTestEnv::new(RECORD_PAYLOAD_SCRIPT)?;
        let provider = Arc::new(ChunkedTextProvider);
        let (agent, session_id) =
            create_test_agent(env.data_dir(), env.hook_manager(), provider).await?;

        let messages = run_stop_hook_test_turn(&agent, &session_id, "hello").await?;
        let texts = visible_texts(&messages);
        assert_eq!(texts.join(""), "streamed assistant reply");

        let payload = env.stop_payload()?;
        assert_eq!(payload.get("event").and_then(Value::as_str), Some("Stop"));
        assert_eq!(
            payload.get("session_id").and_then(Value::as_str),
            Some(session_id.as_str())
        );
        assert_eq!(
            payload
                .get("last_assistant_message")
                .and_then(Value::as_str),
            Some("streamed assistant reply")
        );
        assert!(payload.get("message").is_none());

        Ok(())
    }

    #[tokio::test]
    async fn test_add_final_output_tool() -> Result<()> {
        let agent = Agent::new();

        let response = Response {
            json_schema: Some(serde_json::json!({
                "type": "object",
                "properties": {
                    "result": {"type": "string"}
                }
            })),
        };

        agent.add_final_output_tool(response).await;

        let tools = agent.list_tools("test-session-id", None).await;
        let final_output_tool = tools
            .iter()
            .find(|tool| tool.name == FINAL_OUTPUT_TOOL_NAME);

        assert!(
            final_output_tool.is_some(),
            "Final output tool should be present after adding"
        );

        let prompt_manager = agent.prompt_manager.lock().await;
        let system_prompt = prompt_manager
            .builder()
            .with_kaji_mode(KajiMode::default())
            .build();

        let final_output_tool_ref = agent.final_output_tool.lock().await;
        let final_output_tool_system_prompt =
            final_output_tool_ref.as_ref().unwrap().system_prompt();
        assert!(system_prompt.contains(&final_output_tool_system_prompt));
        Ok(())
    }

    #[tokio::test]
    async fn test_tool_inspection_manager_has_all_inspectors() -> Result<()> {
        let agent = Agent::new();

        // Verify that the tool inspection manager has all expected inspectors
        let inspector_names = agent.tool_inspection_manager.inspector_names();

        assert!(
            inspector_names.contains(&"repetition"),
            "Tool inspection manager should contain repetition inspector"
        );
        assert!(
            inspector_names.contains(&"permission"),
            "Tool inspection manager should contain permission inspector"
        );
        assert!(
            inspector_names.contains(&"security"),
            "Tool inspection manager should contain security inspector"
        );
        assert!(
            inspector_names.contains(&"adversary"),
            "Tool inspection manager should contain adversary inspector"
        );

        Ok(())
    }

    /// L'inspecteur adversaire s'active sur `~/.config/kaji/adversary.md` —
    /// l'état de la **machine de rejeu**, pas de la session enregistrée — et sa
    /// décision vient d'un appel LLM vivant que le journal ne porte pas. Un
    /// rejeu ne doit donc jamais l'exécuter, exactement comme le nommage de
    /// session.
    #[tokio::test]
    async fn replay_drops_the_inspectors_a_recorded_session_cannot_reproduce() -> Result<()> {
        let mut agent = Agent::new();
        agent.set_replay_mode(ReplayMode::new(
            "recorded-session".to_string(),
            KajiMode::Auto,
        ));

        let inspector_names = agent.tool_inspection_manager.inspector_names();
        assert!(
            !inspector_names.contains(&"adversary"),
            "un rejeu n'exécute pas l'inspecteur adversaire : {inspector_names:?}"
        );
        assert!(
            inspector_names.contains(&"permission") && inspector_names.contains(&"security"),
            "les inspecteurs déterministes restent en place : {inspector_names:?}"
        );

        Ok(())
    }

    #[tokio::test]
    async fn discard_pending_steers_clears_queued_messages() {
        let agent = Agent::new();
        let session_id = "session-discard";

        agent
            .steer(session_id, Message::user().with_text("queued steer"))
            .await;
        assert!(agent.has_pending_steers(session_id).await);

        agent.discard_pending_steers(session_id).await;

        assert!(
            !agent.has_pending_steers(session_id).await,
            "discarding must drop steers orphaned by a cancelled run so they cannot leak into a later prompt"
        );
        assert!(agent.drain_pending_steers(session_id).await.is_empty());
    }

    #[test]
    fn categorize_tool_recognizes_conventional_names() {
        assert_eq!(categorize_tool("developer__shell"), ToolCategory::Shell);
        assert_eq!(categorize_tool("filesystem__write"), ToolCategory::Write);
        assert_eq!(categorize_tool("filesystem__edit"), ToolCategory::Write);
        assert_eq!(categorize_tool("filesystem__read"), ToolCategory::Read);
        assert_eq!(categorize_tool("filesystem__view"), ToolCategory::Read);
        assert_eq!(categorize_tool("filesystem__cat"), ToolCategory::Read);
        assert_eq!(categorize_tool("scheduler__list"), ToolCategory::Other);
        assert_eq!(categorize_tool("shell"), ToolCategory::Shell);
    }

    #[test]
    fn extract_string_arg_picks_first_present_key() {
        let input = serde_json::json!({ "file_path": "/tmp/a.txt", "path": "/tmp/b.txt" });
        assert_eq!(
            extract_string_arg(&input, &["path", "file", "file_path"]).as_deref(),
            Some("/tmp/b.txt")
        );
        let input = serde_json::json!({ "file_path": "/tmp/a.txt" });
        assert_eq!(
            extract_string_arg(&input, &["path", "file", "file_path"]).as_deref(),
            Some("/tmp/a.txt")
        );
        let input = serde_json::json!({ "other": 1 });
        assert!(extract_string_arg(&input, &["path"]).is_none());
        let input = serde_json::json!({ "path": "" });
        assert!(extract_string_arg(&input, &["path"]).is_none());
    }

    #[test]
    fn attach_turn_usage_targets_last_assistant_message() {
        let usage = ProviderUsage::new(
            "test-model".to_string(),
            Usage::new(Some(1200), Some(340), None),
        );
        let mut conversation = Conversation::new_unvalidated([
            Message::user().with_text("hi"),
            Message::assistant().with_id("a1").with_text("first"),
            Message::user().with_text("again"),
            Message::assistant().with_id("a2").with_text("second"),
        ]);

        let (message_id, attached) =
            attach_turn_usage(&mut conversation, &usage, None).expect("usage should attach");

        assert_eq!(message_id.as_deref(), Some("a2"));
        assert_eq!(attached.input_tokens, Some(1200));
        assert_eq!(attached.output_tokens, Some(340));
        assert!(!attached.is_compaction, "turn usage is not a compaction");

        let messages = conversation.messages();
        let stored = messages[3]
            .metadata
            .usage
            .as_deref()
            .expect("usage must be stored on the last assistant message");
        assert_eq!(*stored, attached);
        assert!(
            messages[1].metadata.usage.is_none(),
            "earlier assistant message must not receive the usage"
        );
    }

    #[test]
    fn attach_turn_usage_returns_none_without_assistant_message() {
        let usage = ProviderUsage::new("test-model".to_string(), Usage::default());
        let mut conversation = Conversation::new_unvalidated([Message::user().with_text("hi")]);

        assert!(attach_turn_usage(&mut conversation, &usage, None).is_none());
        assert!(
            conversation.messages()[0].metadata.usage.is_none(),
            "user message must stay untouched"
        );
    }

    #[test]
    fn attach_turn_usage_suppresses_notification_for_assistant_only_message() {
        use rmcp::model::{Annotations, Role, TextContent};

        let usage = ProviderUsage::new(
            "test-model".to_string(),
            Usage::new(Some(1200), Some(340), None),
        );
        let assistant_only = TextContent::new("provider-only state")
            .with_annotations(Annotations::default().with_audience(vec![Role::Assistant]));
        let mut conversation = Conversation::new_unvalidated([
            Message::user().with_text("hi"),
            Message::assistant()
                .with_id("hidden")
                .with_content(MessageContent::Text(assistant_only)),
        ]);

        assert!(attach_turn_usage(&mut conversation, &usage, None).is_none());

        let stored = conversation.messages()[1]
            .metadata
            .usage
            .as_deref()
            .expect("usage must remain stored on the hidden assistant message");
        assert_eq!(stored.input_tokens, Some(1200));
        assert_eq!(stored.output_tokens, Some(340));
    }

    // Event log (docs/superpowers/specs/2026-08-12-event-log-design.md): a
    // turn drives session_events append-only via the single `reply()`
    // insertion point, wrapping both the legacy loop and the state-machine
    // path. Reuses the `create_test_agent`/`CountingTextProvider`/
    // `run_stop_hook_test_turn` harness above (stop-hook tests) rather than
    // inventing a new one.

    #[tokio::test]
    async fn a_completed_turn_logs_start_events_and_end_in_order() -> Result<()> {
        let _guard = env_lock::lock_env([("KAJI_STATE_MACHINE", None::<&str>)]);
        let temp_dir = tempfile::tempdir()?;
        let hook_manager = crate::hooks::HookManager::from_plugins_for_test(vec![]);
        let provider = Arc::new(CountingTextProvider::new());
        let (agent, session_id) =
            create_test_agent(temp_dir.path().join("data"), hook_manager, provider).await?;

        run_stop_hook_test_turn(&agent, &session_id, "hello").await?;

        let events = agent
            .config
            .session_manager
            .events_for_session(&session_id)
            .await?;
        let kinds: Vec<&str> = events.iter().map(|e| e.kind.as_str()).collect();
        assert_eq!(
            kinds.first(),
            Some(&"log_meta"),
            "log must open with the session's log_meta: {kinds:?}"
        );
        assert_eq!(
            kinds.get(1),
            Some(&"turn_start"),
            "the first turn must open right after log_meta: {kinds:?}"
        );
        assert_eq!(
            kinds.last(),
            Some(&"turn_end"),
            "a normally-completed turn must close with turn_end: {kinds:?}"
        );
        assert!(
            kinds.contains(&"message"),
            "the provider's reply must be logged as a message event: {kinds:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_dropped_stream_does_not_log_turn_end() -> Result<()> {
        let _guard = env_lock::lock_env([("KAJI_STATE_MACHINE", None::<&str>)]);
        let temp_dir = tempfile::tempdir()?;
        let hook_manager = crate::hooks::HookManager::from_plugins_for_test(vec![]);
        let provider = Arc::new(CountingTextProvider::new());
        let (agent, session_id) =
            create_test_agent(temp_dir.path().join("data"), hook_manager, provider).await?;

        let session_config = SessionConfig {
            id: session_id.clone(),
            schedule_id: None,
            max_turns: Some(10),
            retry_config: None,
        };
        let mut stream = agent
            .reply(Message::user().with_text("hello"), session_config, None)
            .await?;
        // Poll once so the async_stream body actually starts (append-only
        // writes happen lazily, on first poll) without draining it to
        // completion — simulates a crash/kill/Esc-cancel mid-turn.
        let first = stream.next().await;
        assert!(
            first.is_some(),
            "expected at least one event before dropping the stream"
        );
        drop(stream);

        let interrupted = agent
            .config
            .session_manager
            .last_turn_is_interrupted(&session_id)
            .await?;
        assert!(
            interrupted.is_some(),
            "dropping the stream before exhaustion must leave the turn without a turn_end"
        );
        Ok(())
    }

    // FIX A: `next_turn_seq` is an observability lookup, not part of the
    // turn's contract — a SQLITE_BUSY/pool-exhaustion failure there must
    // downgrade to "skip journaling this turn", never abort `reply()`.
    // Simulating that failure end-to-end would require fault-injecting the
    // SQLite pool, which `SessionManager` doesn't expose a seam for;
    // `Agent::resolve_turn_seq` is the testable decomposition point instead
    // — `reply()` only ever feeds it `next_turn_seq(...).await`'s `Result`,
    // so covering its `Err` branch here covers the branch in `reply()`
    // directly.
    #[test]
    fn a_failed_next_turn_seq_does_not_abort_the_turn() {
        assert_eq!(
            Agent::resolve_turn_seq(Err(anyhow!("SQLITE_BUSY"))),
            None,
            "a failed next_turn_seq lookup must downgrade to skip-journal, not propagate"
        );
        assert_eq!(
            Agent::resolve_turn_seq(Ok(3)),
            Some(3),
            "a successful lookup must still resolve to its turn_seq"
        );
    }

    /// Deterministically forces the reply stream to yield a raw `Err` mid-turn
    /// by dropping the `messages` table (never `sessions`/`session_events`, so
    /// the journal rows this test inspects survive) as a side effect of a
    /// successful `stream()` call. Every `ProviderError` variant is already
    /// caught by the match in the reply loop above (`Err(ref provider_err @
    /// ContextLengthExceeded(_))`, `CreditsExhausted`, `Refusal`,
    /// `NetworkError`, and the catch-all `Err(ref provider_err)`) and
    /// converted into a yielded message + clean loop exit — a provider error
    /// alone never reaches `reply()`'s wrapping envelope as a raw `Err`. What
    /// FIX B guards against is a genuine internal failure (a DB write here,
    /// but equally a hook or tool-inspection failure) surfacing via `?`
    /// mid-stream; this reproduces that class of failure without needing to
    /// fault-inject the pool driver itself.
    struct MessageTableDroppingProvider {
        session_manager: Arc<SessionManager>,
    }

    #[async_trait::async_trait]
    impl crate::providers::base::Provider for MessageTableDroppingProvider {
        async fn stream(
            &self,
            _model_config: &kaji_providers::model::ModelConfig,
            _system_prompt: &str,
            _messages: &[Message],
            _tools: &[Tool],
        ) -> Result<MessageStream, ProviderError> {
            let pool = self
                .session_manager
                .storage()
                .pool()
                .await
                .expect("test setup: pool must be reachable");
            sqlx::query("DROP TABLE messages")
                .execute(pool)
                .await
                .expect("test setup: drop messages table");
            let message = Message::assistant().with_text("about to fail");
            let usage = ProviderUsage::new("mock-model".to_string(), Usage::default());
            Ok(stream_from_single_message(message, usage))
        }

        fn get_name(&self) -> &str {
            "message-table-dropping"
        }
    }

    #[tokio::test]
    async fn an_errored_turn_logs_turn_end_and_is_not_flagged_interrupted() -> Result<()> {
        let _guard = env_lock::lock_env([("KAJI_STATE_MACHINE", None::<&str>)]);
        let temp_dir = tempfile::tempdir()?;
        let data_dir = temp_dir.path().join("data");
        let hook_manager = crate::hooks::HookManager::from_plugins_for_test(vec![]);
        let session_manager = Arc::new(SessionManager::new(data_dir.clone()));
        let permission_manager = Arc::new(PermissionManager::new(data_dir));
        let config = AgentConfig::new(
            session_manager.clone(),
            permission_manager,
            None,
            KajiMode::Auto,
            true,
            KajiPlatform::KajiCli,
        );
        let mut agent = Agent::with_config(config);
        agent.set_hook_manager_for_test(hook_manager);
        let session = session_manager
            .create_session(
                PathBuf::default(),
                "test".to_string(),
                SessionType::Hidden,
                KajiMode::Auto,
            )
            .await?;
        let session_id = session.id.clone();
        let provider = Arc::new(MessageTableDroppingProvider {
            session_manager: session_manager.clone(),
        });
        agent
            .update_provider(
                provider,
                kaji_providers::model::ModelConfig::new("mock-model"),
                &session_id,
            )
            .await?;

        let session_config = SessionConfig {
            id: session_id.clone(),
            schedule_id: None,
            max_turns: Some(10),
            retry_config: None,
        };
        let mut stream = agent
            .reply(Message::user().with_text("hello"), session_config, None)
            .await?;

        let mut saw_error = false;
        while let Some(event) = stream.next().await {
            if event.is_err() {
                saw_error = true;
                break;
            }
        }
        assert!(
            saw_error,
            "the internal failure must surface as a stream error"
        );

        let events = session_manager.events_for_session(&session_id).await?;
        let kinds: Vec<&str> = events.iter().map(|e| e.kind.as_str()).collect();
        assert_eq!(
            kinds.last(),
            Some(&"turn_end"),
            "an errored turn must still close with turn_end: {kinds:?}"
        );
        let payload: serde_json::Value =
            serde_json::from_str(&events.last().expect("turn_end event").payload_json)?;
        assert_eq!(
            payload["kind"], "internal",
            "a failure that is not a provider error is logged as internal: {payload}"
        );
        assert!(
            payload["error"]
                .as_str()
                .is_some_and(|error| !error.is_empty()),
            "the turn_end payload must carry the error text: {payload}"
        );
        assert!(
            session_manager
                .last_turn_is_interrupted(&session_id)
                .await?
                .is_none(),
            "an errored turn must not be flagged as interrupted"
        );
        Ok(())
    }

    #[test]
    fn turn_end_error_payload_carries_the_provider_error_kind() {
        let error = anyhow::Error::new(ProviderError::RateLimitExceeded {
            details: "slow down".to_string(),
            retry_delay: None,
        });

        let payload: serde_json::Value =
            serde_json::from_str(&turn_end_error_payload(&error)).expect("payload json");

        assert_eq!(
            payload["kind"], "rate_limited",
            "a provider failure is logged with its taxonomy kind: {payload}"
        );
        assert!(
            payload["error"]
                .as_str()
                .is_some_and(|error| error.contains("slow down")),
            "the turn_end payload must carry the error text: {payload}"
        );
    }

    #[tokio::test]
    async fn event_sequence_is_identical_across_legacy_and_state_machine() -> Result<()> {
        async fn run_scenario(state_machine: Option<&str>) -> Result<Vec<String>> {
            let _guard = env_lock::lock_env([("KAJI_STATE_MACHINE", state_machine)]);
            let temp_dir = tempfile::tempdir()?;
            let hook_manager = crate::hooks::HookManager::from_plugins_for_test(vec![]);
            let provider = Arc::new(CountingTextProvider::new());
            let (agent, session_id) =
                create_test_agent(temp_dir.path().join("data"), hook_manager, provider).await?;

            run_stop_hook_test_turn(&agent, &session_id, "hello").await?;

            let events = agent
                .config
                .session_manager
                .events_for_session(&session_id)
                .await?;
            Ok(events.into_iter().map(|e| e.kind).collect())
        }

        let legacy_kinds = run_scenario(None).await?;
        let state_machine_kinds = run_scenario(Some("1")).await?;

        // Both loops must open/close the turn identically...
        assert_eq!(legacy_kinds.first(), Some(&"log_meta".to_string()));
        assert_eq!(state_machine_kinds.first(), Some(&"log_meta".to_string()));
        assert_eq!(legacy_kinds.get(1), Some(&"turn_start".to_string()));
        assert_eq!(state_machine_kinds.get(1), Some(&"turn_start".to_string()));
        assert_eq!(legacy_kinds.last(), Some(&"turn_end".to_string()));
        assert_eq!(state_machine_kinds.last(), Some(&"turn_end".to_string()));

        // ...and log the same *set* of AgentEvent kinds, proving the envelope in
        // `reply()` is applied identically on both paths (nothing added or
        // dropped by the hook itself). This does NOT assert the same *order*:
        // for this scenario the legacy loop yields `usage` before `message`
        // while the state machine yields `message` before `usage` — a
        // pre-existing divergence between the two loops' emission order,
        // unrelated to the event log (the log only records whatever order
        // each loop already yields; reordering either loop is out of scope
        // for the append-only log and belongs to the agent-loop migration
        // itself, see AGENTS.md "Agent Loop Migration").
        let mut sorted_legacy = legacy_kinds.clone();
        let mut sorted_state_machine = state_machine_kinds.clone();
        sorted_legacy.sort();
        sorted_state_machine.sort();
        assert_eq!(
            sorted_legacy, sorted_state_machine,
            "legacy kinds {legacy_kinds:?} vs state-machine kinds {state_machine_kinds:?}: \
             the event log must see the same multiset of AgentEvent kinds regardless of \
             KAJI_STATE_MACHINE, since Agent::reply() is the single point where both loops \
             converge before the log wraps the stream"
        );
        Ok(())
    }

    /// Asks for a tool that does not exist and for one the user refused for
    /// good, then answers in text once the results come back.
    struct FailingToolsProvider {
        call_count: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl crate::providers::base::Provider for FailingToolsProvider {
        async fn stream(
            &self,
            _model_config: &kaji_providers::model::ModelConfig,
            _system_prompt: &str,
            _messages: &[Message],
            _tools: &[Tool],
        ) -> Result<MessageStream, ProviderError> {
            let call = self.call_count.fetch_add(1, Ordering::SeqCst);
            let message = if call == 0 {
                Message::assistant()
                    .with_tool_request(
                        "call-missing",
                        Ok(CallToolRequestParams::new("missing__tool")),
                    )
                    .with_tool_request(
                        "call-blocked",
                        Ok(CallToolRequestParams::new("blocked__tool")),
                    )
            } else {
                Message::assistant().with_text("done")
            };
            let usage = ProviderUsage::new("mock-model".to_string(), Usage::default());
            Ok(stream_from_single_message(message, usage))
        }

        fn get_name(&self) -> &str {
            "failing-tools"
        }
    }

    fn journaled_failures(session_id: &str) -> Vec<(String, String)> {
        let mut failures: Vec<(String, String)> =
            crate::error_journal::read_entries(&crate::error_journal::journal_path())
                .into_iter()
                .filter(|entry| entry.session_id.as_deref() == Some(session_id))
                .map(|entry| {
                    let subject = ["tool", "provider"]
                        .iter()
                        .find_map(|key| entry.context.get(*key).and_then(|v| v.as_str()))
                        .unwrap_or_default();
                    let subject = match entry.context.get("error_class").and_then(|v| v.as_str()) {
                        Some(class) => format!("{subject} {class}"),
                        None => subject.to_string(),
                    };
                    (entry.category.as_str().to_string(), subject)
                })
                .collect();
        failures.sort();
        failures
    }

    #[tokio::test]
    async fn both_loops_journal_the_same_failures() -> Result<()> {
        async fn run_scenario(
            state_machine: Option<&str>,
            provider: Arc<dyn crate::providers::base::Provider>,
        ) -> Result<(Vec<(String, String)>, Vec<String>)> {
            let _guard = env_lock::lock_env([("KAJI_STATE_MACHINE", state_machine)]);
            let temp_dir = tempfile::tempdir()?;
            let _journal =
                crate::error_journal::redirect_for_test(temp_dir.path().join("errors.jsonl"));
            let hook_manager = crate::hooks::HookManager::from_plugins_for_test(vec![]);
            let (agent, session_id) =
                create_test_agent(temp_dir.path().join("data"), hook_manager, provider).await?;
            crate::agents::offered_tools_fixture::offer_tools(&agent, "blocked", &["tool"]).await;
            agent.config.permission_manager.update_user_permission(
                "blocked__tool",
                crate::config::permission::PermissionLevel::NeverAllow,
            );

            let _ = run_stop_hook_test_turn(&agent, &session_id, "hello").await;

            let loops = crate::error_journal::read_entries(&crate::error_journal::journal_path())
                .into_iter()
                .filter(|entry| entry.session_id.as_deref() == Some(session_id.as_str()))
                .filter_map(|entry| entry.agent_loop)
                .collect();
            Ok((journaled_failures(&session_id), loops))
        }

        let tools = || -> Arc<dyn crate::providers::base::Provider> {
            Arc::new(FailingToolsProvider {
                call_count: AtomicUsize::new(0),
            })
        };
        let (legacy, legacy_loops) = run_scenario(None, tools()).await?;
        let (machine, machine_loops) = run_scenario(Some("1"), tools()).await?;
        assert_eq!(
            legacy,
            vec![
                (
                    "permission_refusal".to_string(),
                    "blocked__tool".to_string()
                ),
                (
                    "tool_failure".to_string(),
                    "missing__tool unknown_tool".to_string(),
                ),
            ],
            "legacy loop"
        );
        assert_eq!(machine, legacy, "state machine");
        assert!(
            legacy_loops.iter().all(|l| l == "legacy"),
            "{legacy_loops:?}"
        );
        assert!(
            machine_loops.iter().all(|l| l == "state_machine"),
            "{machine_loops:?}"
        );

        let (legacy, _) = run_scenario(None, Arc::new(RateLimitedProvider)).await?;
        let (machine, _) = run_scenario(Some("1"), Arc::new(RateLimitedProvider)).await?;
        assert_eq!(
            legacy,
            vec![("provider_error".to_string(), "rate-limited".to_string())],
            "legacy loop"
        );
        assert_eq!(machine, legacy, "state machine");
        Ok(())
    }

    #[tokio::test]
    async fn a_cancelled_turn_is_journaled_on_both_loops() -> Result<()> {
        async fn run_scenario(state_machine: Option<&str>) -> Result<Vec<(String, String)>> {
            let _guard = env_lock::lock_env([("KAJI_STATE_MACHINE", state_machine)]);
            let temp_dir = tempfile::tempdir()?;
            let _journal =
                crate::error_journal::redirect_for_test(temp_dir.path().join("errors.jsonl"));
            let hook_manager = crate::hooks::HookManager::from_plugins_for_test(vec![]);
            let provider = Arc::new(CountingTextProvider::new());
            let (agent, session_id) =
                create_test_agent(temp_dir.path().join("data"), hook_manager, provider).await?;
            let cancel = CancellationToken::new();
            cancel.cancel();
            let session_config = SessionConfig {
                id: session_id.clone(),
                schedule_id: None,
                max_turns: Some(10),
                retry_config: None,
            };
            let stream = agent
                .reply(
                    Message::user().with_text("hello"),
                    session_config,
                    Some(cancel),
                )
                .await?;
            let _: Vec<_> = stream.collect().await;
            Ok(journaled_failures(&session_id))
        }

        let expected = vec![("cancelled_turn".to_string(), String::new())];
        assert_eq!(run_scenario(None).await?, expected, "legacy loop");
        assert_eq!(run_scenario(Some("1")).await?, expected, "state machine");
        Ok(())
    }

    /// Taxonomy parity: the legacy loop hand-rolls the error message from
    /// its own match arm, the state machine goes through
    /// `Message::from_provider_error` — both must tag the same provider
    /// failure with the same machine-readable kind.
    #[tokio::test]
    async fn a_provider_error_is_tagged_with_the_same_kind_on_both_loops() -> Result<()> {
        async fn run_scenario(
            state_machine: Option<&str>,
        ) -> Result<Option<crate::conversation::message::MessageErrorKind>> {
            let _guard = env_lock::lock_env([("KAJI_STATE_MACHINE", state_machine)]);
            let temp_dir = tempfile::tempdir()?;
            let hook_manager = crate::hooks::HookManager::from_plugins_for_test(vec![]);
            let (agent, session_id) = create_test_agent(
                temp_dir.path().join("data"),
                hook_manager,
                Arc::new(RateLimitedProvider),
            )
            .await?;

            let messages = run_stop_hook_test_turn(&agent, &session_id, "hello").await?;
            Ok(messages.last().and_then(Message::error_kind))
        }

        let expected = Some(crate::conversation::message::MessageErrorKind::RateLimited);
        assert_eq!(run_scenario(None).await?, expected, "legacy loop");
        assert_eq!(run_scenario(Some("1")).await?, expected, "state machine");
        Ok(())
    }

    // Checkpoints (docs/superpowers/specs/2026-08-12-checkpoints-design.md):
    // a pre-turn snapshot is taken right after `turn_start` is journaled,
    // non-fatally, reusing the `create_test_agent`/`CountingTextProvider`/
    // `run_stop_hook_test_turn` harness above.

    /// Builds a real, on-disk `CheckpointStore` for `project`. The caller
    /// must already hold an `env_lock::lock_env` guard with `KAJI_PATH_ROOT`
    /// set (see the two tests below): `env_lock`'s mutex guards the *entire*
    /// process environment, not per-variable, so nesting a second
    /// `lock_env` call inside an already-held guard deadlocks — combine every
    /// override this test needs into one `lock_env` call instead.
    fn checkpoint_store_for_test(project: &std::path::Path) -> Arc<CheckpointStore> {
        Arc::new(CheckpointStore::for_project(project).expect("checkpoint store"))
    }

    #[tokio::test]
    async fn a_completed_turn_logs_a_checkpoint_event_with_pre_turn_boundary() -> Result<()> {
        let data_root = TempDir::new().unwrap();
        let project_dir = TempDir::new().unwrap();
        let _guard = env_lock::lock_env([
            ("KAJI_STATE_MACHINE", None::<&str>),
            (
                "KAJI_PATH_ROOT",
                Some(data_root.path().to_str().expect("utf8 temp path")),
            ),
        ]);
        let store = checkpoint_store_for_test(project_dir.path());

        let temp_dir = tempfile::tempdir()?;
        let hook_manager = crate::hooks::HookManager::from_plugins_for_test(vec![]);
        let provider = Arc::new(CountingTextProvider::new());
        let (mut agent, session_id) =
            create_test_agent(temp_dir.path().join("data"), hook_manager, provider).await?;
        agent.set_checkpoint_store_for_test(store, project_dir.path().to_path_buf());

        run_stop_hook_test_turn(&agent, &session_id, "hello").await?;

        let events = agent
            .config
            .session_manager
            .events_for_session(&session_id)
            .await?;
        let checkpoint_event = events
            .iter()
            .find(|event| event.kind == "checkpoint")
            .expect("a completed turn must log a checkpoint event");
        let payload: serde_json::Value = serde_json::from_str(&checkpoint_event.payload_json)?;
        assert_eq!(payload["captured"], "pre_turn");
        assert!(
            payload["checkpoint_id"].is_string(),
            "checkpoint_id must be recorded: {payload}"
        );
        assert!(
            payload["boundary_message_id"].is_string(),
            "boundary_message_id must point at the user message that opened this turn: {payload}"
        );
        Ok(())
    }

    /// ⛔ BARRIER premortem PM4 — a snapshot failure must never abort the
    /// turn (repeats `a_failed_next_turn_seq_does_not_abort_the_turn`'s
    /// lesson for checkpoints). The store's `git_dir` is made unwritable
    /// after construction, so `store.snapshot(...)`'s first `git add -A`
    /// fails with a permission error while the store itself remains valid —
    /// the turn must still complete and persist the user's message.
    #[tokio::test]
    #[cfg(unix)]
    async fn a_failed_snapshot_does_not_abort_the_turn() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let data_root = TempDir::new().unwrap();
        let project_dir = TempDir::new().unwrap();
        let _guard = env_lock::lock_env([
            ("KAJI_STATE_MACHINE", None::<&str>),
            (
                "KAJI_PATH_ROOT",
                Some(data_root.path().to_str().expect("utf8 temp path")),
            ),
        ]);
        let store = checkpoint_store_for_test(project_dir.path());

        let checkpoints_dir = crate::config::paths::Paths::in_data_dir("kaji/checkpoints");
        let store_git_dir = std::fs::read_dir(&checkpoints_dir)
            .expect("checkpoints dir must exist after for_project")
            .next()
            .expect("exactly one store dir")?
            .path();
        std::fs::set_permissions(&store_git_dir, std::fs::Permissions::from_mode(0o500))
            .expect("make store git_dir unwritable");

        let temp_dir = tempfile::tempdir()?;
        let hook_manager = crate::hooks::HookManager::from_plugins_for_test(vec![]);
        let provider = Arc::new(CountingTextProvider::new());
        let (mut agent, session_id) =
            create_test_agent(temp_dir.path().join("data"), hook_manager, provider).await?;
        agent.set_checkpoint_store_for_test(store, project_dir.path().to_path_buf());

        let result = run_stop_hook_test_turn(&agent, &session_id, "hello").await;

        // Restore permissions before any assertion can early-return, so the
        // TempDirs can always clean themselves up on drop regardless of
        // pass/fail below.
        std::fs::set_permissions(&store_git_dir, std::fs::Permissions::from_mode(0o700))
            .expect("restore permissions for TempDir cleanup");

        let messages = result?;
        assert!(
            !messages.is_empty(),
            "a turn with a broken checkpoint store must still complete normally"
        );

        let session = agent
            .config
            .session_manager
            .get_session(&session_id, true)
            .await?;
        let conversation = session.conversation.expect("conversation must be loaded");
        assert!(
            conversation
                .messages()
                .iter()
                .any(|message| message.role == rmcp::model::Role::User),
            "the user message must be persisted despite the failed snapshot"
        );

        let events = agent
            .config
            .session_manager
            .events_for_session(&session_id)
            .await?;
        assert!(
            !events.iter().any(|event| event.kind == "checkpoint"),
            "a failed snapshot must not produce a checkpoint event"
        );

        Ok(())
    }

    /// Builds an `Agent` and a session whose `working_dir` is `project_dir`,
    /// then runs the production wiring path on it. The caller must already
    /// hold an `env_lock::lock_env` guard with `KAJI_PATH_ROOT` set — see
    /// `checkpoint_store_for_test`.
    async fn wire_checkpoint_store_for(project_dir: &std::path::Path) -> Result<Agent> {
        let temp_dir = tempfile::tempdir()?;
        let session_manager = Arc::new(SessionManager::new(temp_dir.path().join("data")));
        let permission_manager = Arc::new(PermissionManager::new(temp_dir.path().join("data")));
        let config = AgentConfig::new(
            session_manager.clone(),
            permission_manager,
            None,
            KajiMode::Auto,
            true,
            KajiPlatform::KajiCli,
        );
        let mut agent = Agent::with_config(config);
        let session = session_manager
            .create_session(
                project_dir.to_path_buf(),
                "test".to_string(),
                SessionType::Hidden,
                KajiMode::Auto,
            )
            .await?;

        assert!(
            agent.checkpoint_store.is_none(),
            "a freshly constructed Agent must not auto-wire a checkpoint store"
        );

        agent.wire_checkpoint_store(&session.id).await;
        Ok(agent)
    }

    /// FIX B1 — production wiring: `wire_checkpoint_store` (not the
    /// `#[cfg(test)]`-only `set_checkpoint_store_for_test` setter every
    /// other checkpoint test above uses) must populate `checkpoint_store`
    /// from a session that has a real `working_dir`. This is the exact
    /// method the TUI entry point (`crates/kaji-cli/src/commands/tui.rs`)
    /// calls once `build_session` has resolved the session id — see
    /// `wire_checkpoint_store`'s doc comment.
    #[tokio::test]
    async fn checkpoint_store_is_wired_when_a_working_dir_is_available() -> Result<()> {
        let data_root = TempDir::new().unwrap();
        let project_dir = TempDir::new().unwrap();
        let _guard = env_lock::lock_env([
            ("KAJI_STATE_MACHINE", None::<&str>),
            (
                "KAJI_PATH_ROOT",
                Some(data_root.path().to_str().expect("utf8 temp path")),
            ),
        ]);
        let init = crate::subprocess::git_command()
            .arg("-C")
            .arg(project_dir.path())
            .args(["init", "-q"])
            .output()?;
        assert!(init.status.success(), "git init must succeed");

        let agent = wire_checkpoint_store_for(project_dir.path()).await?;

        assert!(
            agent.checkpoint_store.is_some(),
            "wire_checkpoint_store must populate checkpoint_store from the session's own \
             working_dir ({}) — the production construction path (kaji-cli's TUI entry \
             point), not the #[cfg(test)]-only set_checkpoint_store_for_test setter",
            project_dir.path().display()
        );
        assert_eq!(agent.checkpoint_disabled_reason(), None);
        Ok(())
    }

    /// ⛔ BARRIÈRE latence — le `git add -A` de chaque tour est awaité avant
    /// le premier token. Hors dépôt git rien ne l'élague (constat user
    /// 2026-08-18 : 58 s avant le 1er token depuis `~`), donc le store n'est
    /// pas câblé du tout et la raison remonte à la TUI.
    #[tokio::test]
    async fn checkpoint_store_is_not_wired_outside_a_git_repo() -> Result<()> {
        let data_root = TempDir::new().unwrap();
        let project_dir = TempDir::new().unwrap();
        let _guard = env_lock::lock_env([
            ("KAJI_STATE_MACHINE", None::<&str>),
            (
                "KAJI_PATH_ROOT",
                Some(data_root.path().to_str().expect("utf8 temp path")),
            ),
        ]);

        let agent = wire_checkpoint_store_for(project_dir.path()).await?;

        assert!(
            agent.checkpoint_store.is_none(),
            "un dossier hors dépôt git ne doit jamais être snapshotté ({})",
            project_dir.path().display()
        );
        assert_eq!(
            agent.checkpoint_disabled_reason(),
            Some("outside a git work tree")
        );
        Ok(())
    }

    /// FIX B4 — parity with `AGENTS.md`'s "implement and test in both
    /// paths" rule (see `event_sequence_is_identical_across_legacy_and_state_machine`
    /// above for the same principle applied to the event log generally):
    /// the two checkpoint tests above only ever force the legacy loop
    /// (`KAJI_STATE_MACHINE=None`). This drives the identical scenario
    /// through the state-machine path too and asserts both produce an
    /// equivalent `checkpoint` event — guarding the parity that today only
    /// a code comment on `reply()` asserts (both loops persist the turn's
    /// user message before `reply()`'s shared envelope ever runs
    /// `snapshot_checkpoint`, so `boundary_message_id` always includes it).
    #[tokio::test]
    async fn checkpoint_event_is_logged_under_state_machine_matching_legacy() -> Result<()> {
        async fn run_scenario(state_machine: Option<&str>) -> Result<serde_json::Value> {
            let data_root = TempDir::new().unwrap();
            let project_dir = TempDir::new().unwrap();
            let _guard = env_lock::lock_env([
                ("KAJI_STATE_MACHINE", state_machine),
                (
                    "KAJI_PATH_ROOT",
                    Some(data_root.path().to_str().expect("utf8 temp path")),
                ),
            ]);
            let store = checkpoint_store_for_test(project_dir.path());

            let temp_dir = tempfile::tempdir()?;
            let hook_manager = crate::hooks::HookManager::from_plugins_for_test(vec![]);
            let provider = Arc::new(CountingTextProvider::new());
            let (mut agent, session_id) =
                create_test_agent(temp_dir.path().join("data"), hook_manager, provider).await?;
            agent.set_checkpoint_store_for_test(store, project_dir.path().to_path_buf());

            run_stop_hook_test_turn(&agent, &session_id, "hello").await?;

            let events = agent
                .config
                .session_manager
                .events_for_session(&session_id)
                .await?;
            let checkpoint_event = events
                .iter()
                .find(|event| event.kind == "checkpoint")
                .unwrap_or_else(|| {
                    panic!("expected a checkpoint event under KAJI_STATE_MACHINE={state_machine:?}")
                });
            Ok(serde_json::from_str(&checkpoint_event.payload_json)?)
        }

        let legacy_payload = run_scenario(None).await?;
        let state_machine_payload = run_scenario(Some("1")).await?;

        for (label, payload) in [
            ("legacy", &legacy_payload),
            ("state machine", &state_machine_payload),
        ] {
            assert_eq!(
                payload["captured"], "pre_turn",
                "{label}: checkpoint must capture pre-turn state: {payload}"
            );
            assert!(
                payload["checkpoint_id"].is_string(),
                "{label}: checkpoint_id must be recorded: {payload}"
            );
            assert!(
                payload["boundary_message_id"].is_string(),
                "{label}: boundary_message_id must point at the user message that opened \
                 this turn: {payload}"
            );
        }

        Ok(())
    }
}
