//! Brings the approvals a delegated agent needs to the person driving the
//! session that started it. A delegated agent runs under its parent's mode,
//! so a call that mode does not allow on its own waits here for that person's
//! answer. With no one to ask (no front end subscribed for the parent
//! session), the call is denied and the model is told why.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use rmcp::model::JsonObject;
use tokio::sync::{mpsc, oneshot};

use crate::permission::Permission;

/// What the model of a delegated agent reads when its call could not be
/// put to anyone.
pub const NO_APPROVER_NOTE: &str = "No one can approve this delegated agent's tool call: \
     the session that started it has no one to ask (for example `kaji run`, or a front end \
     that does not show delegated approvals). The call was denied. A delegated agent never \
     gets more rights than its parent session. To have such calls approved, start the work \
     from the TUI, which shows delegated approvals; to let them run, allow the tool in the \
     permission settings, or choose auto mode explicitly if the team settings do not lock \
     the mode.";

#[derive(Debug, Clone, PartialEq)]
pub struct SubagentApprovalRequest {
    /// Unique across delegated agents: the agent's session id and the call id.
    pub id: String,
    pub parent_session_id: String,
    /// The delegated agent, as the user knows it.
    pub agent: String,
    pub tool_name: String,
    pub arguments: JsonObject,
    pub prompt: Option<String>,
    /// Where the delegated agent runs: its calls resolve paths from here,
    /// not from the parent's directory.
    pub working_dir: std::path::PathBuf,
    /// The mode the call was inspected under.
    pub kaji_mode: crate::config::KajiMode,
    /// Whether a reason given with a denial reaches the delegated agent's
    /// model (`Agent::denial_notes_reach_model`).
    pub reason_reaches_model: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SubagentAnswer {
    pub permission: Permission,
    /// What the denial tells the delegated agent's model, such as the reason
    /// the user typed.
    pub note: Option<String>,
}

#[derive(Default)]
struct Hub {
    approvers: Mutex<HashMap<String, mpsc::UnboundedSender<SubagentApprovalRequest>>>,
    waiting: Mutex<HashMap<String, oneshot::Sender<SubagentAnswer>>>,
}

static HUB: LazyLock<Hub> = LazyLock::new(Hub::default);

/// Sessions driven by another one's agent (the orchestrator's
/// `send_message`), by the driving session, for as long as a drive lasts.
static DRIVERS: LazyLock<Mutex<HashMap<String, String>>> = LazyLock::new(Default::default);

/// While the guard lives, `session_id`'s agent follows `driver`'s mode the
/// way a delegated agent follows its parent's (`follow_parent_mode`).
pub fn drive(session_id: &str, driver: &str) -> DriveGuard {
    DRIVERS
        .lock()
        .unwrap()
        .insert(session_id.to_string(), driver.to_string());
    DriveGuard(session_id.to_string())
}

pub struct DriveGuard(String);

impl Drop for DriveGuard {
    fn drop(&mut self) {
        DRIVERS.lock().unwrap().remove(&self.0);
    }
}

fn driver_of(session_id: &str) -> Option<String> {
    DRIVERS.lock().unwrap().get(session_id).cloned()
}

/// Longest chain of parents and drivers followed before giving up on
/// reading it, then counting approve.
const MAX_MODE_CHAIN: usize = 32;

/// The front end driving `parent_session_id` answers its delegated agents'
/// approvals from now on. Dropping the receiver withdraws it.
pub fn subscribe(parent_session_id: &str) -> mpsc::UnboundedReceiver<SubagentApprovalRequest> {
    let (sender, receiver) = mpsc::unbounded_channel();
    HUB.approvers
        .lock()
        .unwrap()
        .insert(parent_session_id.to_string(), sender);
    receiver
}

/// Delivers the answer to the delegated agent waiting on `id`. False when no
/// one waits any more (the agent was cancelled).
pub fn answer(id: &str, answer: SubagentAnswer) -> bool {
    HUB.waiting
        .lock()
        .unwrap()
        .remove(id)
        .is_some_and(|waiting| waiting.send(answer).is_ok())
}

/// Puts `request` to the front end of its parent session and waits for the
/// answer. `None` when no front end listens for that session.
pub(crate) async fn ask(request: SubagentApprovalRequest) -> Option<SubagentAnswer> {
    let (sender, receiver) = oneshot::channel();
    let id = request.id.clone();
    HUB.waiting.lock().unwrap().insert(id.clone(), sender);
    let delivered = {
        let mut approvers = HUB.approvers.lock().unwrap();
        match approvers.get(&request.parent_session_id) {
            Some(approver) if approver.send(request.clone()).is_ok() => true,
            Some(_) => {
                approvers.remove(&request.parent_session_id);
                false
            }
            None => false,
        }
    };
    if !delivered {
        HUB.waiting.lock().unwrap().remove(&id);
        return None;
    }
    let answer = receiver.await.ok();
    HUB.waiting.lock().unwrap().remove(&id);
    answer
}

/// The mode a delegated agent runs under: its parent session's mode as it
/// is in effect, which is never more permissive than the parent's own
/// parent or driver, up the chain. A session that cannot be read, or a chain
/// too long to read, gives the strictest mode that still runs tools.
pub async fn inherited_mode(
    session_manager: &crate::session::SessionManager,
    parent_session_id: &str,
) -> crate::config::KajiMode {
    use crate::config::KajiMode;
    let mut mode = KajiMode::Auto;
    let mut next = Some(parent_session_id.to_string());
    for _ in 0..MAX_MODE_CHAIN {
        let Some(id) = next.take() else {
            return mode;
        };
        let Ok(session) = session_manager.get_session(&id, false).await else {
            return stricter(mode, KajiMode::Approve);
        };
        mode = stricter(mode, session.kaji_mode);
        next = match session.session_type {
            crate::session::SessionType::SubAgent => session.parent_session_id,
            _ => driver_of(&id),
        };
    }
    stricter(mode, KajiMode::Approve)
}

/// The stricter of two modes. Chat runs no tool at all; approve asks for
/// every call, smart approve for sensitive ones, auto for none.
pub fn stricter(a: crate::config::KajiMode, b: crate::config::KajiMode) -> crate::config::KajiMode {
    use crate::config::KajiMode;
    fn rank(mode: KajiMode) -> u8 {
        match mode {
            KajiMode::Auto => 0,
            KajiMode::SmartApprove => 1,
            KajiMode::Approve => 2,
            KajiMode::Chat => 3,
        }
    }
    if rank(a) >= rank(b) {
        a
    } else {
        b
    }
}

/// The current mode of the session that started `session`, when `session`
/// is a delegated agent's, or of the session driving it. A parent that
/// cannot be read gives approve.
pub async fn parent_mode_now(
    session_manager: &crate::session::SessionManager,
    session: &crate::session::Session,
) -> Option<crate::config::KajiMode> {
    let parent = match session.session_type {
        crate::session::SessionType::SubAgent => session.parent_session_id.clone()?,
        _ => driver_of(&session.id)?,
    };
    Some(inherited_mode(session_manager, &parent).await)
}

/// A delegated or driven agent never runs under a mode more permissive than
/// its parent's or driver's mode as it is now: `current` becomes the
/// stricter of `own`, the mode the agent was started under, and theirs. The
/// parent switching to a stricter mode reaches agents already running;
/// switching back never widens them past `own`, and a drive that ends gives
/// the agent back `own`. Both agent loops call this before they assemble a
/// call and before they inspect a batch of calls.
pub async fn follow_parent_mode(
    session_manager: &crate::session::SessionManager,
    session: &crate::session::Session,
    own: &tokio::sync::Mutex<crate::config::KajiMode>,
    current: &tokio::sync::Mutex<crate::config::KajiMode>,
) -> crate::config::KajiMode {
    let own = *own.lock().await;
    let mode = match parent_mode_now(session_manager, session).await {
        Some(parent) => stricter(own, parent),
        None => own,
    };
    *current.lock().await = mode;
    mode
}

/// Denies at once every call in `message` that waits for an approval, with
/// `note` for the model: used where no one can be asked, so that no call is
/// left waiting forever.
pub async fn deny_unanswerable_confirmations(
    agent: &crate::agents::Agent,
    message: &crate::conversation::message::Message,
    note: &str,
) {
    use crate::conversation::message::{ActionRequiredData, MessageContent};
    for content in &message.content {
        if let MessageContent::ActionRequired(action) = content {
            if let ActionRequiredData::ToolConfirmation { id, .. } = &action.data {
                agent
                    .handle_confirmation_with_note(
                        id.clone(),
                        crate::permission::PermissionConfirmation {
                            principal_type:
                                crate::permission::permission_confirmation::PrincipalType::Tool,
                            permission: Permission::DenyOnce,
                        },
                        Some(note.to_string()),
                    )
                    .await;
            }
        }
    }
}

/// The configuration of a delegated agent's own `Agent`: it runs under the
/// mode of its session, which took its parent's when it was created. Every
/// place that starts a delegated agent builds it here, so none can pass a
/// mode of its own.
pub fn delegate_agent_config(
    session_manager: std::sync::Arc<crate::session::SessionManager>,
    delegate: &crate::session::Session,
    use_login_shell_path: bool,
) -> crate::agents::AgentConfig {
    delegate_agent_config_with(
        session_manager,
        crate::config::permission::PermissionManager::instance(),
        delegate,
        use_login_shell_path,
    )
}

/// [`delegate_agent_config`] with the permissions it checks: production
/// passes the process's manager, which carries the team's `never_allow`.
pub fn delegate_agent_config_with(
    session_manager: std::sync::Arc<crate::session::SessionManager>,
    permission_manager: std::sync::Arc<crate::config::permission::PermissionManager>,
    delegate: &crate::session::Session,
    use_login_shell_path: bool,
) -> crate::agents::AgentConfig {
    crate::agents::AgentConfig::new(
        session_manager,
        permission_manager,
        None,
        delegate.kaji_mode,
        true,
        crate::agents::KajiPlatform::KajiCli,
    )
    .with_model_lock(
        crate::config::ModelLock::of(crate::config::Config::global())
            .map(crate::config::ModelLock::for_delegate),
    )
    .with_use_login_shell_path(use_login_shell_path)
}

/// The answer to a call no one could be asked about.
pub fn no_approver_answer() -> SubagentAnswer {
    SubagentAnswer {
        permission: Permission::DenyOnce,
        note: Some(NO_APPROVER_NOTE.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(parent: &str, id: &str) -> SubagentApprovalRequest {
        SubagentApprovalRequest {
            id: id.to_string(),
            parent_session_id: parent.to_string(),
            agent: "review-api".to_string(),
            tool_name: "shell".to_string(),
            arguments: JsonObject::new(),
            prompt: None,
            working_dir: std::path::PathBuf::from("/work"),
            kaji_mode: crate::config::KajiMode::Approve,
            reason_reaches_model: true,
        }
    }

    async fn session(
        manager: &crate::session::SessionManager,
        session_type: crate::session::SessionType,
        mode: crate::config::KajiMode,
        parent: Option<&str>,
    ) -> crate::session::Session {
        let session = manager
            .create_session(
                std::path::PathBuf::from("/work"),
                "s".to_string(),
                session_type,
                mode,
            )
            .await
            .unwrap();
        manager
            .update(&session.id)
            .parent_session_id(parent.map(str::to_string))
            .apply()
            .await
            .unwrap();
        manager.get_session(&session.id, false).await.unwrap()
    }

    /// A delegated agent's parent may itself be delegated, or driven: the
    /// mode in effect is the strictest up the chain, not the parent's own.
    #[tokio::test]
    async fn the_inherited_mode_is_the_strictest_up_the_chain() {
        use crate::config::KajiMode::*;
        use crate::session::SessionType::*;
        let dir = tempfile::tempdir().unwrap();
        let manager = crate::session::SessionManager::new(dir.path().to_path_buf());
        let top = session(&manager, User, Chat, None).await;
        let middle = session(&manager, SubAgent, Auto, Some(&top.id)).await;
        assert_eq!(inherited_mode(&manager, &middle.id).await, Chat);

        let driver = session(&manager, User, Approve, None).await;
        let driven = session(&manager, User, Auto, None).await;
        let below = session(&manager, SubAgent, Auto, Some(&driven.id)).await;
        assert_eq!(inherited_mode(&manager, &driven.id).await, Auto);
        {
            let _drive = drive(&driven.id, &driver.id);
            assert_eq!(inherited_mode(&manager, &driven.id).await, Approve);
            assert_eq!(parent_mode_now(&manager, &driven).await, Some(Approve));
            assert_eq!(parent_mode_now(&manager, &below).await, Some(Approve));
        }
        assert_eq!(parent_mode_now(&manager, &driven).await, None);
        assert_eq!(inherited_mode(&manager, &driven.id).await, Auto);
    }

    /// A driven agent follows its driver while the drive lasts, then gets
    /// its own mode back.
    #[tokio::test]
    async fn a_driven_agent_follows_its_driver_only_while_driven() {
        use crate::config::KajiMode::*;
        use crate::session::SessionType::*;
        let dir = tempfile::tempdir().unwrap();
        let manager = crate::session::SessionManager::new(dir.path().to_path_buf());
        let driver = session(&manager, User, Auto, None).await;
        let driven = session(&manager, User, Auto, None).await;
        let own = tokio::sync::Mutex::new(Auto);
        let current = tokio::sync::Mutex::new(Auto);
        {
            let _drive = drive(&driven.id, &driver.id);
            assert_eq!(
                follow_parent_mode(&manager, &driven, &own, &current).await,
                Auto
            );
            manager
                .update(&driver.id)
                .kaji_mode(Approve)
                .apply()
                .await
                .unwrap();
            assert_eq!(
                follow_parent_mode(&manager, &driven, &own, &current).await,
                Approve,
                "the driver switching mid-drive reaches the driven agent"
            );
        }
        assert_eq!(
            follow_parent_mode(&manager, &driven, &own, &current).await,
            Auto
        );
    }

    #[test]
    fn the_stricter_mode_is_chat_then_approve_then_smart_approve_then_auto() {
        use crate::config::KajiMode::*;
        let order = [Auto, SmartApprove, Approve, Chat];
        for (i, a) in order.iter().enumerate() {
            for (j, b) in order.iter().enumerate() {
                assert_eq!(stricter(*a, *b), order[i.max(j)], "{a:?} vs {b:?}");
            }
        }
    }

    #[tokio::test]
    async fn a_request_reaches_the_parent_front_end_and_waits_for_its_answer() {
        let mut approvals = subscribe("hub-parent-1");
        let asked = tokio::spawn(ask(request("hub-parent-1", "hub-call-1")));
        let received = approvals.recv().await.expect("the front end is asked");
        assert_eq!(received.agent, "review-api");
        assert!(answer(
            &received.id,
            SubagentAnswer {
                permission: Permission::AllowOnce,
                note: None,
            }
        ));
        assert_eq!(
            asked.await.unwrap().map(|answer| answer.permission),
            Some(Permission::AllowOnce)
        );
    }

    #[tokio::test]
    async fn without_a_front_end_no_one_is_asked() {
        assert_eq!(ask(request("hub-parent-nobody", "hub-call-2")).await, None);
        let gone = subscribe("hub-parent-gone");
        drop(gone);
        assert_eq!(ask(request("hub-parent-gone", "hub-call-3")).await, None);
    }
}
