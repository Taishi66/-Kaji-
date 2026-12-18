//! What a front end says while a provider stays silent. Only what is known is
//! stated; the loading guess is added for a server on this machine, where a
//! model is loaded on its first call.

use kaji::agents::provider_stall::ProviderStall;
use kaji_providers::retry::StallKind;

pub fn waiting_text(stall: &ProviderStall) -> String {
    if stall.kind != StallKind::StillWaiting {
        return stall.status();
    }
    let known = format!(
        "waiting for {} — no reply after {}s",
        stall.provider,
        stall.waited.as_secs()
    );
    if crate::commands::configure::rows::is_local_provider(&stall.provider) {
        format!("{known} (a local model may be loading, or reading a long prompt)")
    } else {
        known
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn waiting(provider: &str) -> ProviderStall {
        ProviderStall {
            session_id: None,
            provider: provider.to_string(),
            waited: Duration::from_secs(30),
            retry: 0,
            retries: 0,
            kind: StallKind::StillWaiting,
        }
    }

    #[test]
    fn a_remote_provider_gets_only_what_is_known() {
        assert_eq!(
            waiting_text(&waiting("openai")),
            "waiting for openai — no reply after 30s"
        );
    }

    #[test]
    fn a_local_server_adds_the_loading_guess() {
        assert_eq!(
            waiting_text(&waiting("ollama")),
            "waiting for ollama — no reply after 30s (a local model may be loading, or reading a long prompt)"
        );
    }
}
