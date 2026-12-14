//! The verified-write protocol: a write is reported as done only when a
//! re-read of the remote state shows every requested field.

use super::http::Sent;
use anyhow::{anyhow, Result};
use std::future::Future;
use std::time::Duration;

/// A replica can lag: one more re-read after this delay before concluding.
const REREAD_DELAY: Duration = Duration::from_secs(1);
const DO_NOT_REPORT: &str = "Do not report this change as done.";
const UNVERIFIED: &str = "UNVERIFIED — it may or may not have been applied; check the remote \
                          state before any retry, which could apply it twice.";

#[derive(Debug, Clone, PartialEq)]
pub struct Check {
    pub field: String,
    pub requested: String,
    pub remote: String,
    pub applied: bool,
}

impl Check {
    pub fn new(field: &str, requested: impl Into<String>, remote: impl Into<String>) -> Self {
        let requested = requested.into();
        let remote = remote.into();
        let applied = requested == remote;
        Self {
            field: field.to_owned(),
            requested,
            remote,
            applied,
        }
    }

    /// Free text compared the way the servers store it: CRLF becomes LF and
    /// trailing whitespace at the very end is ignored.
    pub fn text(field: &str, requested: &str, remote: &str) -> Self {
        let mut check = Self::new(field, requested, remote);
        check.applied = normalize(requested) == normalize(remote);
        check
    }

    pub fn flag(field: &str, applied: bool, requested: &str, remote: &str) -> Self {
        let mut check = Self::new(field, requested, remote);
        check.applied = applied;
        check
    }

    fn line(&self) -> String {
        if self.applied {
            format!("- {}: applied", self.field)
        } else {
            format!(
                "- {}: not applied: requested {}, remote {}",
                self.field,
                quote(&self.requested),
                quote(&self.remote)
            )
        }
    }
}

fn normalize(text: &str) -> String {
    text.replace("\r\n", "\n").trim_end().to_owned()
}

fn quote(value: &str) -> String {
    let value = super::output::one_line(value, 200);
    if value.is_empty() {
        "(empty)".to_owned()
    } else {
        format!("{value:?}")
    }
}

/// A refusal before any write: the precondition failed, nothing was sent.
pub fn not_applied(reason: impl std::fmt::Display) -> anyhow::Error {
    anyhow!("NOT APPLIED: {reason}. Nothing was sent. {DO_NOT_REPORT}")
}

/// The answer to a 4xx: the server refused the write.
pub fn rejected(answer: &str) -> anyhow::Error {
    anyhow!("NOT APPLIED: {answer}. {DO_NOT_REPORT}")
}

/// Re-reads (twice at most) and turns the comparison into the tool result.
/// `transport` carries the error when the write's own answer was lost or was
/// a 5xx: the outcome is then unknown unless the re-read proves it.
pub async fn settle<F, Fut>(what: &str, transport: Option<String>, mut reread: F) -> Result<String>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<Vec<Check>>>,
{
    let mut outcome = reread().await;
    if !matches!(&outcome, Ok(checks) if checks.iter().all(|check| check.applied)) {
        tokio::time::sleep(REREAD_DELAY).await;
        outcome = reread().await;
    }
    let checks = match outcome {
        Ok(checks) => checks,
        Err(error) => {
            let cause = transport.map(|t| format!(" ({t})")).unwrap_or_default();
            return Err(anyhow!(
                "OUTCOME UNKNOWN: {what}{cause}; the re-read failed: {error:#}. {UNVERIFIED} \
                 {DO_NOT_REPORT}"
            ));
        }
    };
    if checks.is_empty() {
        return Err(anyhow!(
            "OUTCOME UNKNOWN: {what}; the re-read checked nothing. {UNVERIFIED} {DO_NOT_REPORT}"
        ));
    }
    let lines: Vec<String> = checks.iter().map(Check::line).collect();
    let applied = checks.iter().filter(|check| check.applied).count();
    if applied == checks.len() {
        let note = transport
            .map(|t| format!(" (the write's own answer was lost: {t})"))
            .unwrap_or_default();
        return Ok(format!(
            "{what}: verified on the remote{note}.\n{}",
            lines.join("\n")
        ));
    }
    let verdict = match (&transport, applied) {
        (Some(t), _) => format!("OUTCOME UNKNOWN: {what} ({t}). {UNVERIFIED}"),
        (None, 0) => format!("NOT APPLIED: {what}"),
        (None, _) => format!("PARTIALLY APPLIED: {what}"),
    };
    Err(anyhow!("{verdict}\n{}\n{DO_NOT_REPORT}", lines.join("\n")))
}

/// Splits a [`Sent`] into the accepted reply (if any) and the transport note.
pub fn after_send(sent: Sent) -> Result<(Option<super::http::Reply>, Option<String>)> {
    match sent {
        Sent::Accepted(reply) => Ok((Some(reply), None)),
        Sent::Rejected(answer) => Err(rejected(&answer)),
        Sent::Unknown(cause) => Ok((None, Some(cause))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_ignores_line_endings_and_trailing_space() {
        assert!(Check::text("notes", "a\r\nb  \n", "a\nb").applied);
        assert!(!Check::text("notes", "a", "b").applied);
    }

    #[tokio::test]
    async fn every_field_applied_is_a_success() {
        let text = settle("resolve", None, || async {
            Ok(vec![Check::new("resolved", "true", "true")])
        })
        .await
        .unwrap();
        assert!(text.contains("verified on the remote"));
    }

    #[tokio::test]
    async fn a_reread_that_checks_nothing_proves_nothing() {
        let error = settle("resolve", None, || async { Ok(vec![]) })
            .await
            .unwrap_err()
            .to_string();
        assert!(error.starts_with("OUTCOME UNKNOWN: resolve"), "{error}");
    }

    #[tokio::test]
    async fn a_mismatch_is_reread_once_then_reported() {
        let mut calls = 0;
        let error = settle("update #1", None, || {
            calls += 1;
            async {
                Ok(vec![
                    Check::new("status", "11", "7"),
                    Check::new("notes", "x", "x"),
                ])
            }
        })
        .await
        .unwrap_err()
        .to_string();
        assert_eq!(calls, 2);
        assert!(error.starts_with("PARTIALLY APPLIED: update #1"), "{error}");
        assert!(error.contains("- status: not applied: requested \"11\", remote \"7\""));
        assert!(error.contains("- notes: applied"));
        assert!(error.ends_with(DO_NOT_REPORT));
    }

    #[tokio::test]
    async fn a_lost_answer_is_unknown_unless_the_reread_proves_it() {
        let error = settle("log", Some("connection reset".to_owned()), || async {
            Ok(vec![Check::new("hours", "1.5", "")])
        })
        .await
        .unwrap_err()
        .to_string();
        assert!(error.starts_with("OUTCOME UNKNOWN"), "{error}");
    }
}
