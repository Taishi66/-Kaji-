use std::collections::HashMap;

use tokio::sync::{oneshot, Mutex};
use tracing::warn;

use crate::permission::permission_confirmation::PrincipalType;
use crate::permission::PermissionConfirmation;
use crate::replay::source::ReplaySource;

pub struct ToolConfirmationRouter {
    pending: Mutex<HashMap<String, oneshot::Sender<PermissionConfirmation>>>,
    replay: std::sync::Mutex<Option<ReplaySource>>,
    /// What the denial of a call tells the model besides the refusal itself:
    /// the user's reason, or why no one could be asked. Taken by the loop
    /// that writes the call's result.
    denial_notes: std::sync::Mutex<HashMap<String, String>>,
}

impl ToolConfirmationRouter {
    pub fn new() -> Self {
        Self {
            pending: Mutex::new(HashMap::new()),
            replay: std::sync::Mutex::new(None),
            denial_notes: std::sync::Mutex::new(HashMap::new()),
        }
    }

    /// En rejeu le routeur répond lui-même, depuis les rows `approval` du
    /// journal : aucune demande ne part vers l'utilisateur, et un appel dont
    /// le journal ne montre aucune approbation est refusé.
    pub(crate) fn set_replay_source(&self, replay_source: ReplaySource) {
        *self.replay.lock().unwrap() = Some(replay_source);
    }

    fn replayed_confirmation(&self, request_id: &str) -> Option<PermissionConfirmation> {
        let (permission, note) = {
            let replay = self.replay.lock().unwrap();
            let replay = replay.as_ref()?;
            (replay.approval(request_id), replay.denial_note(request_id))
        };
        if let Some(note) = note {
            self.set_denial_note(request_id, note);
        }
        Some(PermissionConfirmation {
            principal_type: PrincipalType::Tool,
            permission,
        })
    }

    pub async fn register(&self, request_id: String) -> oneshot::Receiver<PermissionConfirmation> {
        let (tx, rx) = oneshot::channel();
        if let Some(confirmation) = self.replayed_confirmation(&request_id) {
            let _ = tx.send(confirmation);
            return rx;
        }
        let mut pending = self.pending.lock().await;
        pending.retain(|_, sender| !sender.is_closed());
        pending.insert(request_id, tx);
        rx
    }

    pub fn set_denial_note(&self, request_id: &str, note: String) {
        self.denial_notes
            .lock()
            .unwrap()
            .insert(request_id.to_string(), note);
    }

    pub fn take_denial_note(&self, request_id: &str) -> Option<String> {
        self.denial_notes.lock().unwrap().remove(request_id)
    }

    pub async fn deliver(&self, request_id: String, confirmation: PermissionConfirmation) -> bool {
        if let Some(tx) = self.pending.lock().await.remove(&request_id) {
            if tx.send(confirmation).is_err() {
                warn!(
                    request_id = %request_id,
                    "Confirmation receiver was dropped (task cancelled)"
                );
                false
            } else {
                true
            }
        } else {
            warn!(
                request_id = %request_id,
                "No task waiting for confirmation"
            );
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permission::permission_confirmation::PrincipalType;
    use crate::permission::Permission;

    fn test_confirmation() -> PermissionConfirmation {
        PermissionConfirmation {
            principal_type: PrincipalType::Tool,
            permission: Permission::AllowOnce,
        }
    }

    #[tokio::test]
    async fn test_register_then_deliver() {
        let router = ToolConfirmationRouter::new();
        let rx = router.register("req_1".to_string()).await;
        assert!(
            router
                .deliver("req_1".to_string(), test_confirmation())
                .await
        );
        let confirmation = rx.await.unwrap();
        assert_eq!(confirmation.permission, Permission::AllowOnce);
    }

    #[tokio::test]
    async fn test_deliver_unknown_request() {
        let router = ToolConfirmationRouter::new();
        assert!(
            !router
                .deliver("unknown".to_string(), test_confirmation())
                .await
        );
    }

    #[tokio::test]
    async fn test_cancelled_receiver() {
        let router = ToolConfirmationRouter::new();
        let rx = router.register("req_1".to_string()).await;
        drop(rx); // simulate task cancellation
        assert!(
            !router
                .deliver("req_1".to_string(), test_confirmation())
                .await
        );
    }

    #[tokio::test]
    async fn test_stale_entries_pruned_on_register() {
        let router = ToolConfirmationRouter::new();
        let rx = router.register("req_1".to_string()).await;
        drop(rx); // simulate task cancellation — entry is now stale

        assert_eq!(router.pending.lock().await.len(), 1);

        let _rx2 = router.register("req_2".to_string()).await;
        assert_eq!(router.pending.lock().await.len(), 1); // only req_2 remains
        assert!(router.pending.lock().await.contains_key("req_2"));
    }

    #[tokio::test]
    async fn test_concurrent_requests_out_of_order() {
        use std::sync::Arc;

        let router = Arc::new(ToolConfirmationRouter::new());

        // Register two requests
        let rx1 = router.register("req_1".to_string()).await;
        let rx2 = router.register("req_2".to_string()).await;

        // Deliver in reverse order
        assert!(
            router
                .deliver(
                    "req_2".to_string(),
                    PermissionConfirmation {
                        principal_type: PrincipalType::Tool,
                        permission: Permission::DenyOnce,
                    }
                )
                .await
        );
        assert_eq!(router.pending.lock().await.len(), 1);
        assert!(
            router
                .deliver("req_1".to_string(), test_confirmation())
                .await
        );
        assert_eq!(router.pending.lock().await.len(), 0);

        let c1 = rx1.await.unwrap();
        assert_eq!(c1.permission, Permission::AllowOnce);
        let c2 = rx2.await.unwrap();
        assert_eq!(c2.permission, Permission::DenyOnce);
    }
}
