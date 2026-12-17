//! The model cascade: routine calls go to a fast model, a turn that starts
//! failing moves up to the session's model for the rest of the turn.
//!
//! The session's model (`KAJI_MODEL`, `/model`) is the ceiling: the cascade
//! never calls a model above it, never changes the provider, and never runs
//! a model the team file does not allow. [`route`] is the one decision point
//! both agent loops call before each model call; a replay serves the
//! recorded decision instead (`model_route` events).

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::{Arc, Mutex};

use kaji_providers::errors::ProviderError;
use kaji_providers::model::ModelConfig;
use kaji_providers::thinking::ThinkingEffort;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::team::{CASCADE_FAST_MODEL_KEY, CASCADE_KEY};
use crate::config::{Config, ModelLock, ModelRole};
use crate::conversation::message::{InferenceMetadata, Message, MessageContent};
use crate::providers::base::Provider;

/// Failed tool results in a row that move a turn up.
pub const FAILURES_IN_A_ROW: usize = 2;
/// Failed tool results in one turn that move it up.
pub const FAILURES_IN_TURN: usize = 3;
/// Requests of one tool with the same arguments that move a turn up.
pub const REPEATED_CALLS: usize = 3;

pub const MODEL_ROUTE_NOTICE: &str = "model_route";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CascadeSetting {
    Off,
    Auto,
}

impl CascadeSetting {
    /// Unset or `off` is off, `auto` turns the cascade on; anything else is
    /// refused, and the caller treats it as off.
    pub fn parse(raw: Option<&str>) -> Result<CascadeSetting, String> {
        match raw.map(str::trim) {
            None | Some("") => Ok(CascadeSetting::Off),
            Some(value) if value.eq_ignore_ascii_case("off") => Ok(CascadeSetting::Off),
            Some(value) if value.eq_ignore_ascii_case("auto") => Ok(CascadeSetting::Auto),
            Some(value) => Err(value.to_string()),
        }
    }
}

fn raw_setting(config: &Config) -> Option<String> {
    match config.get_param::<Value>(CASCADE_KEY).ok()? {
        Value::String(text) => Some(text),
        Value::Null => None,
        other => Some(other.to_string()),
    }
}

/// `KAJI_CASCADE` as configured, and the problem to report when its value
/// cannot be read.
pub fn configured_setting(config: &Config) -> (CascadeSetting, Option<String>) {
    match CascadeSetting::parse(raw_setting(config).as_deref()) {
        Ok(setting) => (setting, None),
        Err(value) => (CascadeSetting::Off, Some(setting_problem(&value))),
    }
}

pub fn setting_problem(value: &str) -> String {
    format!("{CASCADE_KEY} is `{value}`: use off or auto. The model cascade stays off.")
}

/// The problem with `KAJI_CASCADE`, shown when a session starts.
pub fn cascade_problem(config: &Config) -> Option<String> {
    configured_setting(config)
        .1
        .or_else(|| reasoning_problem(config))
}

/// `KAJI_CASCADE` is auto while extended reasoning is configured: the
/// cascade then stays off.
pub fn reasoning_problem(config: &Config) -> Option<String> {
    if configured_setting(config).0 != CascadeSetting::Auto {
        return None;
    }
    let effort = config
        .get_kaji_thinking_effort()
        .filter(|effort| *effort != ThinkingEffort::Off)?;
    Some(format!(
        "{CASCADE_KEY} is auto, but KAJI_THINKING_EFFORT is {effort}: the cascade never switches the model of a session with extended reasoning, so it stays off."
    ))
}

/// The cascade state of the session an agent runs. Held by the agent, so it
/// lasts as long as the session is open.
#[derive(Debug, Default)]
pub struct SessionCascade {
    /// `/cascade on|off`, over `KAJI_CASCADE`.
    switch: Option<bool>,
    /// Why kaji turned the cascade off for the rest of the session.
    disabled: Option<String>,
    /// The turn moved up: it stays on the strong tier until the developer's
    /// next message.
    held: bool,
}

pub type SessionSwitch = Arc<Mutex<SessionCascade>>;

/// A message the developer typed starts a turn on the fast tier again.
/// The relaunches kaji makes by itself (goal, grind, final output,
/// compaction) never come through here.
pub fn start_turn(switch: &SessionSwitch) {
    switch.lock().unwrap().held = false;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Tier {
    Fast,
    Strong,
}

impl Tier {
    pub fn word(self) -> &'static str {
        match self {
            Tier::Fast => "fast",
            Tier::Strong => "strong",
        }
    }
}

/// Why a turn moved up to the strong tier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Escalation {
    FailuresInARow(usize),
    FailuresInTurn(usize),
    RepeatedCall { tool: String, times: usize },
}

impl Escalation {
    pub fn code(&self) -> &'static str {
        match self {
            Escalation::FailuresInARow(_) => "tool_failures_in_a_row",
            Escalation::FailuresInTurn(_) => "tool_failures",
            Escalation::RepeatedCall { .. } => "repeated_call",
        }
    }
}

impl fmt::Display for Escalation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Escalation::FailuresInARow(count) => {
                write!(f, "{count} tool calls failed in a row")
            }
            Escalation::FailuresInTurn(count) => {
                write!(f, "{count} tool calls failed in this turn")
            }
            Escalation::RepeatedCall { tool, times } => {
                write!(
                    f,
                    "`{tool}` was called {times} times with the same arguments"
                )
            }
        }
    }
}

/// Why a call stays on a tier the turn's own signals would not choose.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hold {
    /// The turn moved up before a relaunch kaji made by itself.
    MovedUp,
    /// The turn holds reasoning a model wrote: no switch within it.
    Reasoning,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    pub tier: Tier,
    pub escalation: Option<Escalation>,
    pub hold: Option<Hold>,
}

impl Route {
    pub fn reason(&self) -> &'static str {
        match (&self.escalation, self.hold) {
            (Some(escalation), _) => escalation.code(),
            (None, Some(Hold::MovedUp)) => "held",
            (None, Some(Hold::Reasoning)) => "reasoning",
            (None, None) => "routine",
        }
    }
}

fn is_turn_boundary(message: &Message) -> bool {
    crate::context_mgmt::condense::is_turn_boundary(message)
}

/// The messages of the current turn: those after the last user message that
/// carries a new instruction (a prompt or a steer).
pub fn turn_messages(messages: &[Message]) -> &[Message] {
    let start = messages
        .iter()
        .rposition(is_turn_boundary)
        .map_or(0, |index| index + 1);
    &messages[start..]
}

/// The turn starts at a steer: a message the developer typed while the agent
/// was working.
fn turn_starts_at_steer(messages: &[Message]) -> bool {
    messages
        .iter()
        .rposition(is_turn_boundary)
        .is_some_and(|index| messages[index].metadata.steer)
}

fn canonical(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, value)| (key.clone(), canonical(value)))
                .collect::<BTreeMap<_, _>>()
                .into_iter()
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(canonical).collect()),
        other => other.clone(),
    }
}

fn is_failure(content: &MessageContent) -> Option<bool> {
    let MessageContent::ToolResponse(response) = content else {
        return None;
    };
    Some(match &response.tool_result {
        Err(_) => true,
        Ok(result) => result.is_error == Some(true),
    })
}

/// The tier of the next model call, from the messages of the conversation
/// alone: the fast tier until the current turn shows a signal, then the
/// strong tier for the rest of the turn. The counts only grow within a turn,
/// so the turn stays up once it moved up; the next user message starts on
/// the fast tier again.
pub fn route(messages: &[Message]) -> Route {
    let mut in_a_row = 0;
    let mut in_turn = 0;
    let mut requests: HashMap<(String, String), usize> = HashMap::new();
    for content in turn_messages(messages)
        .iter()
        .flat_map(|message| message.content.iter())
    {
        if let Some(failed) = is_failure(content) {
            if failed {
                in_a_row += 1;
                in_turn += 1;
            } else {
                in_a_row = 0;
            }
            if in_a_row >= FAILURES_IN_A_ROW {
                return escalate(Escalation::FailuresInARow(in_a_row));
            }
            if in_turn >= FAILURES_IN_TURN {
                return escalate(Escalation::FailuresInTurn(in_turn));
            }
        }
        if let MessageContent::ToolRequest(request) = content {
            if let Ok(call) = &request.tool_call {
                let arguments = call
                    .arguments
                    .clone()
                    .map(|arguments| canonical(&Value::Object(arguments)).to_string())
                    .unwrap_or_default();
                let times = requests
                    .entry((call.name.to_string(), arguments))
                    .or_default();
                *times += 1;
                if *times >= REPEATED_CALLS {
                    return escalate(Escalation::RepeatedCall {
                        tool: call.name.to_string(),
                        times: *times,
                    });
                }
            }
        }
    }
    Route {
        tier: Tier::Fast,
        escalation: None,
        hold: None,
    }
}

fn escalate(escalation: Escalation) -> Route {
    Route {
        tier: Tier::Strong,
        escalation: Some(escalation),
        hold: None,
    }
}

/// The tier of the next model call: [`route`] on the current turn, except
/// that a turn holding reasoning blocks stays on the tier it runs, and a turn
/// that moved up before a relaunch (`held`) stays on the strong tier.
pub fn decide(messages: &[Message], held: bool, fast_model: &str) -> Route {
    if let Some(tier) = reasoning_tier(turn_messages(messages), fast_model) {
        return Route {
            tier,
            escalation: None,
            hold: Some(Hold::Reasoning),
        };
    }
    let route = route(messages);
    if held && route.tier == Tier::Fast {
        return Route {
            tier: Tier::Strong,
            escalation: None,
            hold: Some(Hold::MovedUp),
        };
    }
    route
}

/// The tier of the turn's last model call once the turn holds reasoning
/// blocks. A provider may refuse reasoning another model wrote, and nothing
/// is dropped to allow a switch. An answer without provenance came from the
/// session's model.
fn reasoning_tier(turn: &[Message], fast_model: &str) -> Option<Tier> {
    let has_reasoning = turn
        .iter()
        .flat_map(|message| message.content.iter())
        .any(|content| {
            matches!(
                content,
                MessageContent::Thinking(_) | MessageContent::RedactedThinking(_)
            )
        });
    if !has_reasoning {
        return None;
    }
    let last = turn
        .iter()
        .rev()
        .find(|message| message.role == rmcp::model::Role::Assistant)?;
    let on_fast = last
        .metadata
        .inference
        .as_ref()
        .is_some_and(|inference| inference.requested_model == fast_model);
    Some(if on_fast { Tier::Fast } else { Tier::Strong })
}

/// Why the cascade does not run for a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Inactive {
    Off,
    Unreadable(String),
    TurnedOff,
    Toolshim,
    OwnContext(String),
    NoFastModel,
    FastIsSessionModel(String),
    SmallerWindow {
        fast: String,
        fast_limit: usize,
        strong_limit: usize,
    },
    Locked {
        path: std::path::PathBuf,
    },
    FastModelInvalid(String),
    Delegate,
    /// Extended reasoning is on for the session.
    Reasoning(String),
    /// A call to the fast model failed: off for the rest of the session.
    FastModelFailed(String),
}

impl fmt::Display for Inactive {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Inactive::Off => write!(f, "{CASCADE_KEY} is off"),
            Inactive::Unreadable(value) => f.write_str(&setting_problem(value)),
            Inactive::TurnedOff => write!(f, "turned off for this session with /cascade off"),
            Inactive::Toolshim => write!(f, "the session uses the toolshim"),
            Inactive::OwnContext(provider) => {
                write!(f, "provider {provider} manages its own context")
            }
            Inactive::NoFastModel => write!(
                f,
                "no fast model: set {CASCADE_FAST_MODEL_KEY} or KAJI_FAST_MODEL"
            ),
            Inactive::FastIsSessionModel(model) => {
                write!(f, "the fast model is the session's model ({model})")
            }
            Inactive::SmallerWindow {
                fast,
                fast_limit,
                strong_limit,
            } => write!(
                f,
                "the fast model {fast} has a smaller context window ({fast_limit} tokens) than the session's model ({strong_limit} tokens)"
            ),
            Inactive::Locked { path } => write!(
                f,
                "your team settings lock the model ({}) and lock no {CASCADE_FAST_MODEL_KEY}",
                path.display()
            ),
            Inactive::FastModelInvalid(error) => write!(f, "the fast model is unusable: {error}"),
            Inactive::Delegate => {
                write!(f, "a delegated agent runs without the cascade")
            }
            Inactive::Reasoning(why) => write!(
                f,
                "extended reasoning is on for this session ({why}), and the cascade never switches the model of a reasoning session"
            ),
            Inactive::FastModelFailed(cause) => f.write_str(cause),
        }
    }
}

/// The two tiers of an active cascade. The strong tier is the session's own
/// model, unchanged.
#[derive(Debug, Clone)]
pub struct CascadePolicy {
    pub fast: ModelConfig,
    pub strong: ModelConfig,
}

impl CascadePolicy {
    pub fn model(&self, tier: Tier) -> &ModelConfig {
        match tier {
            Tier::Fast => &self.fast,
            Tier::Strong => &self.strong,
        }
    }
}

/// What decides whether a session runs a cascade, read before each turn.
pub struct CascadeInputs<'a> {
    pub setting: Result<CascadeSetting, String>,
    pub session_override: Option<bool>,
    pub lock: Option<&'a ModelLock>,
    pub session: &'a ModelConfig,
    pub provider_name: &'a str,
    pub manages_own_context: bool,
    /// `KAJI_CASCADE_FAST_MODEL` as configured.
    pub cascade_fast_model: Option<String>,
    /// The side-task fast model (`KAJI_FAST_MODEL`, then the provider's).
    pub fast_model: Option<String>,
    /// A delegated agent: no cascade in this first slice.
    pub delegate: bool,
}

/// The fast tier's model, or why there is no cascade.
pub fn fast_tier(inputs: &CascadeInputs<'_>) -> Result<String, Inactive> {
    match inputs.session_override {
        Some(false) => return Err(Inactive::TurnedOff),
        Some(true) => {}
        None => match &inputs.setting {
            Ok(CascadeSetting::Auto) => {}
            Ok(CascadeSetting::Off) => return Err(Inactive::Off),
            Err(value) => return Err(Inactive::Unreadable(value.clone())),
        },
    }
    if inputs.delegate {
        return Err(Inactive::Delegate);
    }
    if inputs.session.toolshim {
        return Err(Inactive::Toolshim);
    }
    if inputs.manages_own_context || inputs.provider_name.ends_with("-acp") {
        return Err(Inactive::OwnContext(inputs.provider_name.to_string()));
    }
    let fast = match inputs.lock {
        Some(lock) if lock.model.is_some() => match lock.locked_role(ModelRole::CascadeFast) {
            Some(model) => model.to_string(),
            None => {
                return Err(Inactive::Locked {
                    path: lock.path.clone(),
                })
            }
        },
        _ => inputs
            .cascade_fast_model
            .clone()
            .or_else(|| inputs.fast_model.clone())
            .ok_or(Inactive::NoFastModel)?,
    };
    if fast == inputs.session.model_name {
        return Err(Inactive::FastIsSessionModel(fast));
    }
    Ok(fast)
}

fn configured_text(config: &Config, key: &str) -> Option<String> {
    config
        .get_param::<String>(key)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// The cascade of a session about to run a turn on `session` (its model, the
/// ceiling), or why it has none.
pub async fn resolve(
    provider: &dyn Provider,
    session: &ModelConfig,
    session_override: Option<bool>,
    lock: Option<&ModelLock>,
    delegate: bool,
) -> Result<CascadePolicy, Inactive> {
    let config = Config::global();
    let setting = CascadeSetting::parse(raw_setting(config).as_deref());
    match (session_override, &setting) {
        (Some(false), _) => return Err(Inactive::TurnedOff),
        (None, Ok(CascadeSetting::Off)) => return Err(Inactive::Off),
        (None, Err(value)) => return Err(Inactive::Unreadable(value.clone())),
        _ => {}
    }
    if let Some(why) = extended_reasoning(session, config) {
        return Err(Inactive::Reasoning(why));
    }
    let provider_name = provider.get_name().to_string();
    let fast_model = crate::model_config::get_fast_model(&provider_name, session)
        .await
        .ok()
        .map(|fast| fast.model_name)
        .filter(|fast| *fast != session.model_name);
    let inputs = CascadeInputs {
        setting,
        session_override,
        lock,
        session,
        provider_name: &provider_name,
        manages_own_context: provider.manages_own_context(),
        cascade_fast_model: configured_text(config, CASCADE_FAST_MODEL_KEY),
        fast_model,
        delegate,
    };
    let fast_name = fast_tier(&inputs)?;
    let fast = crate::model_config::model_config_from_user_config_with_session_settings(
        &provider_name,
        &fast_name,
        Some(session),
        None,
        None,
    )
    .map_err(|error| Inactive::FastModelInvalid(error.to_string()))?
    .with_request_headers(session.request_headers.clone())
    .with_toolshim(false);
    let fast_limit = provider
        .get_context_limit(&fast)
        .await
        .unwrap_or_else(|_| fast.context_limit());
    let strong_limit = provider
        .get_context_limit(session)
        .await
        .unwrap_or_else(|_| session.context_limit());
    if fast_limit < strong_limit {
        return Err(Inactive::SmallerWindow {
            fast: fast_name,
            fast_limit,
            strong_limit,
        });
    }
    Ok(CascadePolicy {
        fast,
        strong: session.clone(),
    })
}

/// What turns extended reasoning on for the calls of `session`, if anything.
/// The provider then keeps reasoning one model wrote in the conversation.
pub fn extended_reasoning(session: &ModelConfig, config: &Config) -> Option<String> {
    if session.request_param::<bool>("enable_thinking") == Some(true) {
        return Some("enable_thinking".to_string());
    }
    if let Some(budget) = session
        .request_param::<i64>("thinking_budget")
        .filter(|budget| *budget > 0)
    {
        return Some(format!("thinking budget {budget}"));
    }
    match session
        .thinking_effort()
        .or_else(|| config.get_kaji_thinking_effort())
    {
        None | Some(ThinkingEffort::Off) => None,
        Some(effort) => Some(format!("thinking effort {effort}")),
    }
}

/// The cascade of `session` as its state stands, or why it has none.
async fn session_state(
    provider: &dyn Provider,
    session_model: &ModelConfig,
    session: &crate::session::Session,
    switch: &SessionSwitch,
    lock: Option<&ModelLock>,
) -> Result<CascadePolicy, Inactive> {
    let (session_override, disabled) = {
        let state = switch.lock().unwrap();
        (state.switch, state.disabled.clone())
    };
    if let Some(cause) = disabled {
        return Err(Inactive::FastModelFailed(cause));
    }
    let delegate = session.session_type == crate::session::SessionType::SubAgent;
    resolve(provider, session_model, session_override, lock, delegate).await
}

/// The cascade a loop runs for a reply of `session`. A replay never resolves
/// one: it serves the recorded routes. A delegated agent runs without a
/// cascade in this first slice.
pub async fn reply_policy(
    provider: &dyn Provider,
    session_model: &ModelConfig,
    session: &crate::session::Session,
    switch: &SessionSwitch,
    lock: Option<&ModelLock>,
    replay: bool,
) -> Option<CascadePolicy> {
    if replay {
        return None;
    }
    match session_state(provider, session_model, session, switch, lock).await {
        Ok(policy) => Some(policy),
        Err(Inactive::Off) => None,
        Err(reason) => {
            tracing::debug!(%reason, "model cascade inactive");
            None
        }
    }
}

/// The messages as the provider receives them: what the agent no longer
/// sees does not count, whichever view a loop holds.
pub fn provider_view(messages: &[Message]) -> Vec<Message> {
    crate::conversation::Conversation::new_unvalidated(messages.iter().cloned())
        .agent_visible_messages()
}

/// The route of the call a loop is about to make: the recorded one on a
/// replay, else the live decision under `policy`.
pub fn call_route(
    policy: Option<&CascadePolicy>,
    replay: Option<&crate::replay::source::ReplaySource>,
    switch: &SessionSwitch,
    call_config: &ModelConfig,
    messages: &[Message],
) -> Option<RoutedCall> {
    if let Some(replay) = replay {
        return routed_call(
            policy,
            Some(replay.model_route()),
            call_config,
            messages,
            false,
        );
    }
    let policy = policy?;
    let view = provider_view(messages);
    let mut state = switch.lock().unwrap();
    if state.disabled.is_some() {
        return None;
    }
    if turn_starts_at_steer(&view) {
        state.held = false;
    }
    let call = routed_call(Some(policy), None, call_config, &view, state.held)?;
    state.held |= call.tier == Tier::Strong;
    Some(call)
}

/// One model call under the cascade, live or replayed.
#[derive(Debug, Clone)]
pub struct RoutedCall {
    pub tier: Tier,
    pub model_config: ModelConfig,
    /// The other tier's model.
    pub other_model: String,
    pub reason: String,
    /// Why the turn moved up, shown to the developer once per turn.
    pub detail: Option<String>,
}

impl RoutedCall {
    pub fn model(&self) -> &str {
        &self.model_config.model_name
    }
}

/// A recorded `model_route` event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedRoute {
    pub tier: Tier,
    pub model: String,
    pub other_model: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// The call the loop is about to make, under `policy`. `call_config` is the
/// session's model as the loop assembled it for this call; the strong tier is
/// exactly that config. A replay serves the recorded route and never
/// evaluates [`decide`]; a recording without one runs the session's model.
pub fn routed_call(
    policy: Option<&CascadePolicy>,
    recorded: Option<Option<RecordedRoute>>,
    call_config: &ModelConfig,
    messages: &[Message],
    held: bool,
) -> Option<RoutedCall> {
    if let Some(recorded) = recorded {
        let recorded = recorded?;
        let mut model_config = call_config.clone();
        model_config.model_name = recorded.model;
        return Some(RoutedCall {
            tier: recorded.tier,
            model_config,
            other_model: recorded.other_model,
            reason: recorded.reason,
            detail: recorded.detail,
        });
    }
    let policy = policy?;
    let route = decide(messages, held, &policy.fast.model_name);
    let (model_config, other_model) = match route.tier {
        Tier::Fast => (policy.fast.clone(), call_config.model_name.clone()),
        Tier::Strong => (call_config.clone(), policy.fast.model_name.clone()),
    };
    Some(RoutedCall {
        tier: route.tier,
        model_config,
        other_model,
        reason: route.reason().to_string(),
        detail: route.escalation.as_ref().map(Escalation::to_string),
    })
}

impl From<&RoutedCall> for RecordedRoute {
    fn from(call: &RoutedCall) -> Self {
        RecordedRoute {
            tier: call.tier,
            model: call.model_config.model_name.clone(),
            other_model: call.other_model.clone(),
            reason: call.reason.clone(),
            detail: call.detail.clone(),
        }
    }
}

/// The provenance an assistant message of a routed call carries: the model
/// it was asked of. A call to the session's model keeps the provenance the
/// loop resolved for it (`session`), alias included.
pub fn inference(
    provider: &str,
    call: &RoutedCall,
    session: Option<&InferenceMetadata>,
) -> InferenceMetadata {
    if let Some(session) = session.filter(|session| session.requested_model == call.model()) {
        return session.clone();
    }
    InferenceMetadata {
        provider: provider.to_string(),
        requested_model: call.model().to_string(),
        resolved_model: None,
    }
}

/// The line shown when a turn moves up, never sent to the model: the
/// first strong call after a call to the fast tier in this turn.
pub fn escalation_notice(messages: &[Message], call: &RoutedCall) -> Option<Message> {
    let detail = call.detail.as_ref().filter(|_| call.tier == Tier::Strong)?;
    let view = provider_view(messages);
    let previous = turn_messages(&view)
        .iter()
        .rev()
        .find(|message| message.role == rmcp::model::Role::Assistant)?;
    let after_fast = previous
        .metadata
        .inference
        .as_ref()
        .is_some_and(|inference| inference.requested_model == call.other_model);
    if !after_fast {
        return None;
    }
    Some(Message::assistant().with_system_notification_with_data(
        crate::conversation::message::SystemNotificationType::InlineMessage,
        format!(
            "Switched to {} for this turn: {detail}.",
            call.model_config.model_name
        ),
        serde_json::json!({
            "kind": MODEL_ROUTE_NOTICE,
            "tier": call.tier.word(),
            "model": call.model_config.model_name,
            "reason": call.reason,
        }),
    ))
}

/// The `model_route` data of a notice message, if it is one.
pub fn notice_route(message: &Message) -> Option<&Value> {
    message.content.iter().find_map(|content| match content {
        MessageContent::SystemNotification(notification) => notification
            .data
            .as_ref()
            .filter(|data| data.get("kind").and_then(Value::as_str) == Some(MODEL_ROUTE_NOTICE)),
        _ => None,
    })
}

/// A refusal of the model itself: unknown to the provider, or not allowed
/// for the key. Network, quota and other errors are not.
pub fn is_model_unavailable(error: &ProviderError) -> bool {
    match error {
        ProviderError::EndpointNotFound(_) => true,
        ProviderError::RequestFailed(message) => {
            regex::Regex::new(r"(?i)\b4\d{2}\b.*\bmodel|\bmodel.*\b4\d{2}\b")
                .unwrap()
                .is_match(message)
        }
        ProviderError::Authentication(message) => message
            .to_lowercase()
            .replace("models/", "")
            .contains("model"),
        _ => false,
    }
}

/// A call to the fast tier that failed because its model is not available.
pub fn falls_back(call: Option<&RoutedCall>, error: &ProviderError) -> bool {
    call.is_some_and(|call| call.tier == Tier::Fast) && is_model_unavailable(error)
}

/// The notice when a call to the fast tier fails because its model is not
/// available: the cascade turns off for the rest of the session and the loop
/// runs the call again on the session's model. `None` for any other failure,
/// which keeps its handling.
pub fn fall_back(
    switch: &SessionSwitch,
    call: Option<&RoutedCall>,
    error: &ProviderError,
) -> Option<Message> {
    let call = call.filter(|call| falls_back(Some(call), error))?;
    let fast = call.model();
    switch.lock().unwrap().disabled = Some(format!("the fast model {fast} failed: {error}"));
    Some(Message::assistant().with_system_notification_with_data(
        crate::conversation::message::SystemNotificationType::InlineMessage,
        format!(
            "The fast model {fast} is not available ({error}). The call runs again on {}, and the model cascade is off for the rest of this session.",
            call.other_model
        ),
        serde_json::json!({
            "kind": MODEL_ROUTE_NOTICE,
            "tier": Tier::Strong.word(),
            "model": call.other_model,
            "reason": "fast_model_unavailable",
        }),
    ))
}

/// `/cascade on` or `/cascade off` for this session; `/cascade` alone changes
/// nothing. The team's lock on `KAJI_CASCADE` refuses a switch to another
/// value. The error is the text to show.
pub fn apply_switch(params: &str, switch: &SessionSwitch) -> Result<(), String> {
    let on = match params.trim() {
        "" => return Ok(()),
        "on" => true,
        "off" => false,
        other => {
            return Err(format!(
                "Unknown /cascade argument `{other}`. Use /cascade, /cascade on or /cascade off."
            ))
        }
    };
    let config = Config::global();
    if let (Some(team), Some(locked)) = (config.team(), config.locked_string(CASCADE_KEY)) {
        let locked_on = CascadeSetting::parse(Some(&locked)) == Ok(CascadeSetting::Auto);
        if locked_on != on {
            return Err(format!(
                "The model cascade is locked to {locked} by your team settings ({}).",
                team.path.display()
            ));
        }
    }
    let mut state = switch.lock().unwrap();
    state.switch = Some(on);
    if on {
        state.disabled = None;
    }
    Ok(())
}

/// The answer to `/cascade` in either loop.
pub async fn run_command(
    params: &str,
    provider: &dyn Provider,
    session_model: &ModelConfig,
    session: &crate::session::Session,
    switch: &SessionSwitch,
    lock: Option<&ModelLock>,
) -> String {
    if let Err(refusal) = apply_switch(params, switch) {
        return refusal;
    }
    status_text(&session_state(provider, session_model, session, switch, lock).await)
}

/// One line for a run that asked for the cascade: where its calls go, or
/// why it does not run. Nothing when the cascade is simply off.
pub fn requested_notice(state: &Result<CascadePolicy, Inactive>) -> Option<String> {
    match state {
        Ok(policy) => Some(format!(
            "on: routine calls go to {} (fast tier); {} stays the ceiling",
            policy.fast.model_name, policy.strong.model_name
        )),
        Err(Inactive::Off) => None,
        Err(reason) => Some(format!("requested, but off: {reason}")),
    }
}

/// [`requested_notice`] for the session as it stands.
pub async fn session_notice(
    provider: &dyn Provider,
    session_model: &ModelConfig,
    session: &crate::session::Session,
    switch: &SessionSwitch,
    lock: Option<&ModelLock>,
) -> Option<String> {
    requested_notice(&session_state(provider, session_model, session, switch, lock).await)
}

pub fn status_text(state: &Result<CascadePolicy, Inactive>) -> String {
    match state {
        Ok(policy) => format!(
            "Model cascade: on. Routine calls go to {} (fast tier); a turn whose tool calls keep failing moves up to {} (your model, the ceiling) until your next message.",
            policy.fast.model_name, policy.strong.model_name
        ),
        Err(reason) => format!("Model cascade: off ({reason})."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_requested_cascade_says_whether_it_runs_and_where_calls_go() {
        assert_eq!(requested_notice(&Err(Inactive::Off)), None);
        assert_eq!(
            requested_notice(&Err(Inactive::NoFastModel)).as_deref(),
            Some(
                "requested, but off: no fast model: set KAJI_CASCADE_FAST_MODEL or KAJI_FAST_MODEL"
            )
        );
        let policy = CascadePolicy {
            fast: ModelConfig::new("small"),
            strong: ModelConfig::new("large"),
        };
        assert_eq!(
            requested_notice(&Ok(policy)).as_deref(),
            Some("on: routine calls go to small (fast tier); large stays the ceiling")
        );
    }
    use rmcp::model::{CallToolRequestParams, CallToolResult, ContentBlock, ErrorCode, ErrorData};
    use rmcp::object;

    fn user(text: &str) -> Message {
        Message::user().with_text(text)
    }

    fn call(id: &str, tool: &str, arguments: Value) -> Message {
        let Value::Object(arguments) = arguments else {
            panic!("object arguments");
        };
        Message::assistant().with_tool_request(
            id,
            Ok(CallToolRequestParams::new(tool.to_string()).with_arguments(arguments)),
        )
    }

    fn result(id: &str, ok: bool) -> Message {
        let result = if ok {
            CallToolResult::success(vec![ContentBlock::text("ok")])
        } else {
            CallToolResult::error(vec![ContentBlock::text("exit status 1")])
        };
        Message::user().with_tool_response(id, Ok(result))
    }

    fn tool_error(id: &str) -> Message {
        Message::user().with_tool_response(
            id,
            Err(ErrorData::new(ErrorCode::INTERNAL_ERROR, "boom", None)),
        )
    }

    fn arguments(n: u32) -> Value {
        serde_json::json!({ "command": format!("step {n}") })
    }

    #[test]
    fn a_routine_turn_stays_on_the_fast_tier() {
        let mut messages = vec![user("fix the build")];
        for n in 0..5 {
            messages.push(call(&format!("c{n}"), "shell", arguments(n)));
            messages.push(result(&format!("c{n}"), true));
        }
        assert_eq!(route(&messages).tier, Tier::Fast);
    }

    #[test]
    fn two_failures_in_a_row_move_the_turn_up_and_it_stays_up() {
        let mut messages = vec![
            user("fix the build"),
            call("a", "shell", arguments(1)),
            result("a", false),
        ];
        assert_eq!(
            route(&messages).tier,
            Tier::Fast,
            "one failure is not enough"
        );
        messages.push(call("b", "shell", arguments(2)));
        messages.push(tool_error("b"));
        let up = route(&messages);
        assert_eq!(up.tier, Tier::Strong);
        assert_eq!(up.escalation, Some(Escalation::FailuresInARow(2)));
        assert_eq!(
            up.escalation.unwrap().to_string(),
            "2 tool calls failed in a row"
        );
        for n in 3..6 {
            messages.push(call(&format!("c{n}"), "shell", arguments(n)));
            messages.push(result(&format!("c{n}"), true));
        }
        assert_eq!(
            route(&messages).tier,
            Tier::Strong,
            "sticky within the turn"
        );
    }

    #[test]
    fn three_failures_in_a_turn_move_it_up() {
        let mut messages = vec![user("fix the build")];
        for (n, ok) in [false, true, false, true].into_iter().enumerate() {
            messages.push(call(&format!("c{n}"), "shell", arguments(n as u32)));
            messages.push(result(&format!("c{n}"), ok));
        }
        assert_eq!(route(&messages).tier, Tier::Fast);
        messages.push(call("c9", "shell", arguments(9)));
        messages.push(result("c9", false));
        assert_eq!(
            route(&messages).escalation,
            Some(Escalation::FailuresInTurn(3))
        );
    }

    #[test]
    fn the_same_call_three_times_moves_the_turn_up() {
        let mut messages = vec![user("read it")];
        for n in 0..2 {
            messages.push(call(
                &format!("c{n}"),
                "read",
                serde_json::json!({ "path": "a.rs", "limit": 10 }),
            ));
            messages.push(result(&format!("c{n}"), true));
        }
        assert_eq!(route(&messages).tier, Tier::Fast);
        messages.push(call(
            "c2",
            "read",
            serde_json::json!({ "limit": 10, "path": "a.rs" }),
        ));
        assert_eq!(
            route(&messages).escalation,
            Some(Escalation::RepeatedCall {
                tool: "read".into(),
                times: 3
            }),
            "argument order does not matter"
        );
    }

    #[test]
    fn the_next_user_message_starts_on_the_fast_tier_again() {
        let mut messages = vec![
            user("fix the build"),
            call("a", "shell", arguments(1)),
            result("a", false),
            call("b", "shell", arguments(2)),
            result("b", false),
        ];
        assert_eq!(route(&messages).tier, Tier::Strong);
        messages.push(Message::assistant().with_text("done"));
        messages.push(user("now the tests"));
        assert_eq!(route(&messages).tier, Tier::Fast);
    }

    #[test]
    fn a_steer_is_a_new_instruction_and_resets_the_tier() {
        let mut messages = vec![
            user("fix the build"),
            call("a", "shell", arguments(1)),
            result("a", false),
            call("b", "shell", arguments(2)),
            result("b", false),
        ];
        assert_eq!(route(&messages).tier, Tier::Strong);
        messages.push(user("try the other crate instead"));
        assert_eq!(route(&messages).tier, Tier::Fast);
    }

    #[test]
    fn a_turn_context_block_is_not_a_new_instruction() {
        let mut messages = vec![
            user("fix the build"),
            call("a", "shell", arguments(1)),
            result("a", false),
            call("b", "shell", arguments(2)),
            result("b", false),
        ];
        let mut turn_context = user("<turn-context>budget</turn-context>");
        turn_context.metadata.turn_context = true;
        messages.push(turn_context);
        assert_eq!(route(&messages).tier, Tier::Strong);
    }

    fn inputs<'a>(session: &'a ModelConfig, lock: Option<&'a ModelLock>) -> CascadeInputs<'a> {
        CascadeInputs {
            setting: Ok(CascadeSetting::Auto),
            session_override: None,
            lock,
            session,
            provider_name: "anthropic",
            manages_own_context: false,
            cascade_fast_model: None,
            fast_model: Some("haiku".into()),
            delegate: false,
        }
    }

    #[test]
    fn the_cascade_is_off_unless_asked_for() {
        let session = ModelConfig::new("sonnet");
        let mut off = inputs(&session, None);
        off.setting = Ok(CascadeSetting::Off);
        assert_eq!(fast_tier(&off), Err(Inactive::Off));
        off.session_override = Some(true);
        assert_eq!(fast_tier(&off), Ok("haiku".into()));
        let mut turned_off = inputs(&session, None);
        turned_off.session_override = Some(false);
        assert_eq!(fast_tier(&turned_off), Err(Inactive::TurnedOff));
        let mut unreadable = inputs(&session, None);
        unreadable.setting = CascadeSetting::parse(Some("on"));
        assert_eq!(
            fast_tier(&unreadable),
            Err(Inactive::Unreadable("on".into()))
        );
        assert_eq!(
            CascadeSetting::parse(Some(" AUTO ")),
            Ok(CascadeSetting::Auto)
        );
        assert_eq!(CascadeSetting::parse(None), Ok(CascadeSetting::Off));
    }

    #[test]
    fn the_fast_tier_prefers_its_own_key_and_never_is_the_session_model() {
        let session = ModelConfig::new("sonnet");
        let mut own = inputs(&session, None);
        own.cascade_fast_model = Some("mini".into());
        assert_eq!(fast_tier(&own), Ok("mini".into()));
        let mut none = inputs(&session, None);
        none.fast_model = None;
        assert_eq!(fast_tier(&none), Err(Inactive::NoFastModel));
        let mut same = inputs(&session, None);
        same.cascade_fast_model = Some("sonnet".into());
        assert_eq!(
            fast_tier(&same),
            Err(Inactive::FastIsSessionModel("sonnet".into()))
        );
        let toolshim = ModelConfig::new("sonnet").with_toolshim(true);
        assert_eq!(fast_tier(&inputs(&toolshim, None)), Err(Inactive::Toolshim));
        let mut acp = inputs(&session, None);
        acp.provider_name = "claude-acp";
        assert_eq!(
            fast_tier(&acp),
            Err(Inactive::OwnContext("claude-acp".into()))
        );
        let mut delegate = inputs(&session, None);
        delegate.delegate = true;
        assert_eq!(fast_tier(&delegate), Err(Inactive::Delegate));
    }

    #[test]
    fn under_a_model_lock_only_a_locked_cascade_fast_model_runs() {
        let session = ModelConfig::new("sonnet");
        let lock = ModelLock::new(None, Some("sonnet"), "/etc/kaji/team.yaml");
        let mut locked = inputs(&session, Some(&lock));
        locked.cascade_fast_model = Some("mini".into());
        assert_eq!(
            fast_tier(&locked),
            Err(Inactive::Locked {
                path: "/etc/kaji/team.yaml".into()
            })
        );
        let lock = lock.with_locked_role(ModelRole::CascadeFast, "haiku");
        let mut allowed = inputs(&session, Some(&lock));
        allowed.cascade_fast_model = Some("mini".into());
        assert_eq!(fast_tier(&allowed), Ok("haiku".into()));
        let provider_only = ModelLock::new(Some("anthropic"), None, "/etc/kaji/team.yaml");
        assert_eq!(
            fast_tier(&inputs(&session, Some(&provider_only))),
            Ok("haiku".into())
        );
    }

    fn policy() -> CascadePolicy {
        CascadePolicy {
            fast: ModelConfig::new("haiku"),
            strong: ModelConfig::new("sonnet"),
        }
    }

    #[test]
    fn a_replay_serves_the_recorded_route_and_never_routes_again() {
        let messages = vec![user("go")];
        let recorded = RecordedRoute {
            tier: Tier::Strong,
            model: "sonnet".into(),
            other_model: "haiku".into(),
            reason: "tool_failures_in_a_row".into(),
            detail: Some("2 tool calls failed in a row".into()),
        };
        let call = routed_call(
            None,
            Some(Some(recorded.clone())),
            &ModelConfig::new("sonnet"),
            &messages,
            false,
        )
        .unwrap();
        assert_eq!(RecordedRoute::from(&call), recorded);
        assert!(routed_call(
            Some(&policy()),
            Some(None),
            &ModelConfig::new("sonnet"),
            &messages,
            false
        )
        .is_none());
        let live = routed_call(
            Some(&policy()),
            None,
            &ModelConfig::new("sonnet"),
            &messages,
            false,
        )
        .unwrap();
        assert_eq!((live.tier, live.model()), (Tier::Fast, "haiku"));
        assert_eq!(live.other_model, "sonnet");
        assert!(routed_call(None, None, &ModelConfig::new("sonnet"), &messages, false).is_none());
    }

    fn asked_of(message: Message, model: &str) -> Message {
        let mut message = message;
        message.metadata.inference = Some(InferenceMetadata {
            provider: "anthropic".into(),
            requested_model: model.into(),
            resolved_model: None,
        });
        message
    }

    #[test]
    fn a_turn_holding_reasoning_stays_on_its_tier() {
        let thinking_call = |id: &str, n: u32, model: &str| {
            let message = call(id, "shell", arguments(n));
            let mut message = message;
            message.content.insert(
                0,
                Message::assistant()
                    .with_thinking("thoughts", "sig")
                    .content
                    .remove(0),
            );
            asked_of(message, model)
        };
        let messages = vec![
            user("go"),
            thinking_call("a", 1, "haiku"),
            result("a", false),
            thinking_call("b", 2, "haiku"),
            result("b", false),
        ];
        assert_eq!(
            route(&messages).tier,
            Tier::Strong,
            "the signals alone move up"
        );
        let held = decide(&messages, false, "haiku");
        assert_eq!(held.tier, Tier::Fast, "reasoning the fast model wrote");
        assert_eq!(held.reason(), "reasoning");
        let mut on_strong = messages.clone();
        on_strong[3] = thinking_call("b", 2, "sonnet");
        assert_eq!(decide(&on_strong, false, "haiku").tier, Tier::Strong);
        let mut next = messages;
        next.push(user("next"));
        assert_eq!(
            decide(&next, false, "haiku").tier,
            Tier::Fast,
            "a new turn holds no reasoning yet"
        );
    }

    #[test]
    fn a_turn_that_moved_up_stays_up_through_a_relaunch() {
        let relaunch = Message::user()
            .with_text("Keep working.")
            .with_visibility(false, true);
        let messages = vec![user("go"), relaunch];
        assert_eq!(decide(&messages, false, "haiku").tier, Tier::Fast);
        let held = decide(&messages, true, "haiku");
        assert_eq!(held.tier, Tier::Strong);
        assert_eq!(held.reason(), "held");
        assert_eq!(held.escalation, None, "no second notice");
    }

    #[test]
    fn a_steer_releases_a_held_turn() {
        let switch = SessionSwitch::default();
        let session = ModelConfig::new("sonnet");
        let failing = vec![
            user("go"),
            call("a", "shell", arguments(1)),
            result("a", false),
            call("b", "shell", arguments(2)),
            result("b", false),
        ];
        let tier = |messages: &[Message]| {
            call_route(Some(&policy()), None, &switch, &session, messages).map(|call| call.tier)
        };
        assert_eq!(tier(&failing), Some(Tier::Strong));
        let mut relaunched = failing.clone();
        relaunched.push(
            Message::user()
                .with_text("Continue.")
                .with_visibility(false, true),
        );
        assert_eq!(tier(&relaunched), Some(Tier::Strong), "held");
        let mut steered = relaunched;
        steered.push(Message::user().with_text("try another way").with_steer());
        assert_eq!(tier(&steered), Some(Tier::Fast), "typed by the developer");
    }

    #[test]
    fn only_a_missing_or_refused_model_falls_back() {
        let switch = SessionSwitch::default();
        let fast = routed_call(
            Some(&policy()),
            None,
            &ModelConfig::new("sonnet"),
            &[user("go")],
            false,
        )
        .unwrap();
        for error in [
            ProviderError::NetworkError("reset".into()),
            ProviderError::RateLimitExceeded {
                details: "slow down".into(),
                retry_delay: None,
            },
            ProviderError::Authentication("invalid key".into()),
            ProviderError::ServerError("500".into()),
        ] {
            assert!(fall_back(&switch, Some(&fast), &error).is_none(), "{error}");
        }
        assert!(switch.lock().unwrap().disabled.is_none());
        for error in [
            ProviderError::EndpointNotFound("no such model".into()),
            ProviderError::RequestFailed("400 Bad Request: model `x` is invalid".into()),
            ProviderError::Authentication("key has no access to model haiku".into()),
        ] {
            assert!(is_model_unavailable(&error), "{error}");
        }
        let mut strong = fast.clone();
        strong.tier = Tier::Strong;
        let missing = ProviderError::EndpointNotFound("no such model".into());
        assert!(
            fall_back(&switch, Some(&strong), &missing).is_none(),
            "only a fast call falls back"
        );
        assert!(fall_back(&switch, Some(&fast), &missing).is_some());
        assert!(switch.lock().unwrap().disabled.is_some());
    }

    #[test]
    fn both_loops_route_on_what_the_provider_receives() {
        let hidden = |message: Message| message.with_visibility(true, false);
        let messages = vec![
            user("fix the build"),
            call("a", "shell", arguments(1)),
            hidden(result("a", false)),
            call("b", "shell", arguments(2)),
            hidden(result("b", false)),
        ];
        let provider_view = crate::conversation::Conversation::new_unvalidated(messages.clone())
            .agent_visible_messages();
        let session = ModelConfig::new("sonnet");
        let tier = |messages: &[Message]| {
            call_route(
                Some(&policy()),
                None,
                &SessionSwitch::default(),
                &session,
                messages,
            )
            .map(|call| call.tier)
        };
        assert_eq!(
            tier(&messages),
            tier(&provider_view),
            "results the agent no longer sees do not count, whichever view a loop passes"
        );
        assert_eq!(tier(&provider_view), Some(Tier::Fast));
    }

    #[test]
    fn a_call_to_the_session_model_keeps_its_resolved_alias() {
        let resolved = InferenceMetadata {
            provider: "anthropic".into(),
            requested_model: "sonnet".into(),
            resolved_model: Some("sonnet-20250929".into()),
        };
        let mut call = routed_call(
            Some(&policy()),
            None,
            &ModelConfig::new("sonnet"),
            &[user("go")],
            true,
        )
        .unwrap();
        assert_eq!(inference("anthropic", &call, Some(&resolved)), resolved);
        call.tier = Tier::Fast;
        call.model_config = ModelConfig::new("haiku");
        assert_eq!(
            inference("anthropic", &call, Some(&resolved)).resolved_model,
            None,
            "the alias of the session's model is not the fast model's"
        );
    }

    #[test]
    fn the_notice_names_the_model_and_the_reason() {
        let messages = vec![
            user("go"),
            call("a", "shell", object!({"command": "make"}).into()),
            result("a", false),
            call("b", "shell", object!({"command": "make all"}).into()),
            result("b", false),
        ];
        let call = routed_call(
            Some(&policy()),
            None,
            &ModelConfig::new("sonnet"),
            &messages,
            false,
        )
        .unwrap();
        let mut messages = messages;
        messages[1].metadata.inference = Some(inference(
            "anthropic",
            &RoutedCall {
                tier: Tier::Fast,
                model_config: ModelConfig::new("haiku"),
                other_model: "sonnet".into(),
                reason: "routine".into(),
                detail: None,
            },
            None,
        ));
        messages[3].metadata.inference = messages[1].metadata.inference.clone();
        let notice = escalation_notice(&messages, &call).unwrap();
        let text = notice.content.iter().find_map(|content| match content {
            MessageContent::SystemNotification(notification) => Some(notification.msg.as_str()),
            _ => None,
        });
        assert_eq!(
            text,
            Some("Switched to sonnet for this turn: 2 tool calls failed in a row.")
        );
        assert!(!notice.is_agent_visible(), "never sent to the model");
        assert_eq!(
            notice_route(&notice).unwrap()["reason"],
            "tool_failures_in_a_row"
        );
        let routine = routed_call(
            Some(&policy()),
            None,
            &ModelConfig::new("sonnet"),
            &messages[..1],
            false,
        )
        .unwrap();
        assert!(escalation_notice(&messages, &routine).is_none());
        let mut strong_before = messages.clone();
        strong_before[3].metadata.inference = Some(inference("anthropic", &call, None));
        assert!(
            escalation_notice(&strong_before, &call).is_none(),
            "shown once, when the turn moves up"
        );
    }
}
