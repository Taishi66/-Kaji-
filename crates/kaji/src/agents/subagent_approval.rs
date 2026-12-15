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

/// The mode a delegated agent runs under: its parent session's. A parent
/// that cannot be read gives the strictest mode that still runs tools.
pub async fn inherited_mode(
    session_manager: &crate::session::SessionManager,
    parent_session_id: &str,
) -> crate::config::KajiMode {
    match session_manager.get_session(parent_session_id, false).await {
        Ok(parent) => parent.kaji_mode,
        Err(_) => crate::config::KajiMode::Approve,
    }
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
