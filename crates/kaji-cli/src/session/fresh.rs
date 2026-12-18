//! A session this process created for a new conversation is deleted again
//! when the run ends before anyone used it, so a failed start or an
//! immediate quit leaves nothing to list or resume.

use std::sync::Mutex;

use kaji::session::SessionManager;

static FRESH_SESSION: Mutex<Option<String>> = Mutex::new(None);

pub(crate) fn remember(session_id: &str) {
    *FRESH_SESSION.lock().unwrap_or_else(|e| e.into_inner()) = Some(session_id.to_string());
}

/// Deletes the session [`remember`] recorded if it holds no conversation and
/// no model call.
pub(crate) async fn discard_if_unused() {
    let Some(session_id) = FRESH_SESSION
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
    else {
        return;
    };
    if let Err(error) = SessionManager::instance()
        .delete_if_unused(&session_id)
        .await
    {
        tracing::warn!("could not remove the unused session: {error}");
    }
}

/// Exits the process from a startup failure, discarding the unused session
/// first when the runtime allows blocking here.
pub(crate) fn exit_startup(code: i32) -> ! {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread {
            tokio::task::block_in_place(|| handle.block_on(discard_if_unused()));
        }
    }
    std::process::exit(code)
}
