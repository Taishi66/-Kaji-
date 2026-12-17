//! A provider that accepted the request and stays silent is retried a bounded
//! number of times (`kaji_providers::retry::STALL_RETRIES`). Each retry is
//! published here, with the session whose call stalled, so a front end can
//! say so while it happens instead of showing a model that "thinks".

use std::sync::LazyLock;
use std::time::Duration;

use kaji_providers::retry::StallNotice;
use tokio::sync::broadcast;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderStall {
    /// The session whose model call stalled; `None` outside any session.
    pub session_id: Option<String>,
    pub provider: String,
    pub waited: Duration,
    /// 1 for the first retry.
    pub retry: usize,
    pub retries: usize,
}

impl ProviderStall {
    /// One line for a status bar: what is happening, which attempt this is.
    pub fn status(&self) -> String {
        format!(
            "no reply from {} for {}s — retry {} of {}",
            self.provider,
            self.waited.as_secs(),
            self.retry,
            self.retries
        )
    }
}

static BUS: LazyLock<broadcast::Sender<ProviderStall>> = LazyLock::new(|| broadcast::channel(32).0);

fn publish(notice: &StallNotice<'_>) {
    crate::error_journal::stream_stall(
        notice.provider,
        notice.waited,
        notice.retry,
        notice.retries,
    );
    let _ = BUS.send(ProviderStall {
        session_id: crate::session_context::current_session_id(),
        provider: notice.provider.to_string(),
        waited: notice.waited,
        retry: notice.retry,
        retries: notice.retries,
    });
}

/// Connects stalled attempts to this bus and to the error journal.
pub fn install() {
    kaji_providers::retry::set_stall_observer(publish);
}

/// Every stalled attempt about to be retried, in this process, from now on.
pub fn subscribe() -> broadcast::Receiver<ProviderStall> {
    install();
    BUS.subscribe()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_retry_is_published_with_the_session_it_belongs_to() {
        let mut stalls = subscribe();
        crate::session_context::with_session_id(Some("stall-session".to_string()), async {
            publish(&StallNotice {
                provider: "ollama",
                waited: Duration::from_secs(45),
                retry: 1,
                retries: 2,
            });
        })
        .await;
        let stall = loop {
            let stall = stalls.recv().await.unwrap();
            if stall.session_id.as_deref() == Some("stall-session") {
                break stall;
            }
        };
        assert_eq!(
            stall.status(),
            "no reply from ollama for 45s — retry 1 of 2"
        );
    }
}
