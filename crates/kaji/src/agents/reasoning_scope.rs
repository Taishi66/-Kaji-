//! Signed reasoning (a thinking block with a signature, or a redacted block)
//! only verifies at the provider that issued it, and a session may change
//! provider at any point. Each block records its provider as it streams in;
//! a call sends it back to that provider only. A block recorded before
//! provenance was kept goes out only while the session has never changed
//! provider. Unsigned reasoning text is left to each formatter.

use std::borrow::Cow;

use crate::conversation::message::{Message, MessageContent};

/// Kind of the permanent session event written when a session moves to
/// another provider.
pub const PROVIDER_SWITCH_EVENT: &str = "provider_switch";

/// Which signed reasoning one provider call may carry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReasoningScope {
    pub provider: String,
    pub keeps_unattributed: bool,
}

impl ReasoningScope {
    /// Records this call's provider on the reasoning blocks it streamed.
    pub fn stamp(&self, message: &mut Message) {
        for content in &mut message.content {
            let provider = match content {
                MessageContent::Thinking(thinking) => &mut thinking.provider,
                MessageContent::RedactedThinking(redacted) => &mut redacted.provider,
                _ => continue,
            };
            if provider.is_none() {
                *provider = Some(self.provider.clone());
            }
        }
    }

    fn sends(&self, content: &MessageContent) -> bool {
        let provider = match content {
            MessageContent::Thinking(thinking) if !thinking.signature.is_empty() => {
                &thinking.provider
            }
            MessageContent::RedactedThinking(redacted) => &redacted.provider,
            _ => return true,
        };
        match provider {
            Some(provider) => *provider == self.provider,
            None => self.keeps_unattributed,
        }
    }

    /// The outbound copy of `messages` without the signed reasoning this
    /// call's provider cannot verify. The stored conversation is untouched.
    pub fn retain<'a>(&self, messages: &'a [Message]) -> Cow<'a, [Message]> {
        let sends_all = |message: &Message| message.content.iter().all(|c| self.sends(c));
        if messages.iter().all(sends_all) {
            return Cow::Borrowed(messages);
        }
        Cow::Owned(
            messages
                .iter()
                .map(|message| {
                    let mut message = message.clone();
                    message.content.retain(|content| self.sends(content));
                    message
                })
                .collect(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope(provider: &str, keeps_unattributed: bool) -> ReasoningScope {
        ReasoningScope {
            provider: provider.to_string(),
            keeps_unattributed,
        }
    }

    fn streamed(provider: &str) -> Message {
        let mut message = Message::assistant()
            .with_thinking("signed", "signature")
            .with_redacted_thinking("opaque")
            .with_thinking("unsigned", "")
            .with_text("answer");
        scope(provider, true).stamp(&mut message);
        message
    }

    fn kinds(messages: &[Message]) -> Vec<String> {
        messages[0]
            .content
            .iter()
            .map(|content| match content {
                MessageContent::Thinking(thinking) => format!("thinking:{}", thinking.thinking),
                MessageContent::RedactedThinking(_) => "redacted".to_string(),
                MessageContent::Text(text) => format!("text:{}", text.text),
                _ => "other".to_string(),
            })
            .collect()
    }

    #[test]
    fn signed_reasoning_returns_only_to_the_provider_that_issued_it() {
        let history = [streamed("first")];

        assert_eq!(
            kinds(&scope("first", false).retain(&history)),
            [
                "thinking:signed",
                "redacted",
                "thinking:unsigned",
                "text:answer"
            ]
        );
        assert_eq!(
            kinds(&scope("second", true).retain(&history)),
            ["thinking:unsigned", "text:answer"]
        );
        assert_eq!(history[0].content.len(), 4, "the history is untouched");
    }

    #[test]
    fn stamping_keeps_a_provenance_already_recorded() {
        let mut message = streamed("first");
        scope("second", true).stamp(&mut message);

        assert_eq!(kinds(&scope("first", false).retain(&[message])).len(), 4);
    }

    #[test]
    fn unattributed_signed_reasoning_leaves_only_while_the_provider_never_changed() {
        let history = [Message::assistant()
            .with_thinking("signed", "signature")
            .with_redacted_thinking("opaque")
            .with_text("answer")];

        assert_eq!(*scope("any", true).retain(&history), history);
        assert_eq!(
            kinds(&scope("any", false).retain(&history)),
            ["text:answer"]
        );
    }
}
