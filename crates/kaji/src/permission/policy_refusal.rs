//! A call refused by a permission rule rather than by a person: how the
//! permission inspector records it, and how the model, the transcript and
//! the error journal are told about it.
//!
//! The refusal travels in the inspection result's `reason`, which the turn
//! journal already records for replay: a replayed turn reads back the very
//! refusal it was given live. A reason recorded before this format existed
//! parses as no refusal, so those turns keep the decline they were given.

use crate::tool_inspection::{InspectionAction, InspectionResult};

/// Start of what the model is told; the transcript recognises it.
pub const POLICY_REFUSAL_PREFIX: &str = "Blocked by a permission rule";

const REASON_PREFIX: &str = "Denied by ";
const REASON_RULE: &str = " rule";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleKind {
    /// A `never_allow` entry of the user's permission.yaml.
    NeverAllow,
    /// A `never_allow` entry of the team file, which the user cannot lift.
    TeamLock,
}

impl RuleKind {
    pub fn as_str(self) -> &'static str {
        match self {
            RuleKind::NeverAllow => "never_allow",
            RuleKind::TeamLock => "team_lock",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        [RuleKind::NeverAllow, RuleKind::TeamLock]
            .into_iter()
            .find(|kind| kind.as_str() == text)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyRefusal {
    pub kind: RuleKind,
    /// The rule as written in the configuration, when one rule alone matched.
    pub pattern: Option<String>,
}

impl PolicyRefusal {
    pub fn reason(&self) -> String {
        match &self.pattern {
            Some(pattern) => format!(
                "{REASON_PREFIX}{}{REASON_RULE}: {pattern}",
                self.kind.as_str()
            ),
            None => format!("{REASON_PREFIX}{}{REASON_RULE}", self.kind.as_str()),
        }
    }

    pub fn from_reason(reason: &str) -> Option<Self> {
        let rest = reason.strip_prefix(REASON_PREFIX)?;
        let (kind, pattern) = match rest.split_once(&format!("{REASON_RULE}: ")) {
            Some((kind, pattern)) => (kind, Some(pattern.to_string())),
            None => (rest.strip_suffix(REASON_RULE)?, None),
        };
        Some(Self {
            kind: RuleKind::parse(kind)?,
            pattern,
        })
    }

    /// What the model reads as the call's result.
    pub fn model_text(&self) -> String {
        let rule = match (self.kind, &self.pattern) {
            (RuleKind::NeverAllow, Some(pattern)) => {
                format!("never_allow `{pattern}` in permission.yaml")
            }
            (RuleKind::NeverAllow, None) => "never_allow in permission.yaml".to_string(),
            (RuleKind::TeamLock, Some(pattern)) => {
                format!("team never_allow `{pattern}`, locked by the team file")
            }
            (RuleKind::TeamLock, None) => "team never_allow, locked by the team file".to_string(),
        };
        format!(
            "{POLICY_REFUSAL_PREFIX} ({rule}), without asking the user. \
             The same call will be blocked again: do not retry it. \
             Continue without it, or tell the user which rule blocked it."
        )
    }
}

/// The part of a refusal's text worth one line of a transcript.
pub fn policy_refusal_headline(text: &str) -> Option<&str> {
    text.starts_with(POLICY_REFUSAL_PREFIX).then(|| {
        text.split_once(", without asking the user")
            .map_or(text, |(head, _)| head)
    })
}

/// The permission rule that refused `request_id`, if a rule did.
pub fn policy_refusal_of(
    request_id: &str,
    inspection_results: &[InspectionResult],
) -> Option<PolicyRefusal> {
    inspection_results
        .iter()
        .find(|result| {
            result.tool_request_id == request_id
                && result.inspector_name == "permission"
                && result.action == InspectionAction::Deny
        })
        .and_then(|result| PolicyRefusal::from_reason(&result.reason))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refusal_reads_back_from_its_reason() {
        for refusal in [
            PolicyRefusal {
                kind: RuleKind::NeverAllow,
                pattern: Some("shell(git commit *)".to_string()),
            },
            PolicyRefusal {
                kind: RuleKind::TeamLock,
                pattern: None,
            },
        ] {
            assert_eq!(PolicyRefusal::from_reason(&refusal.reason()), Some(refusal));
        }
        assert_eq!(
            PolicyRefusal::from_reason("User permission denies this tool"),
            None
        );
    }

    #[test]
    fn the_headline_names_the_rule() {
        let text = PolicyRefusal {
            kind: RuleKind::NeverAllow,
            pattern: Some("shell(git commit *)".to_string()),
        }
        .model_text();
        assert_eq!(
            policy_refusal_headline(&text),
            Some("Blocked by a permission rule (never_allow `shell(git commit *)` in permission.yaml)")
        );
    }
}
