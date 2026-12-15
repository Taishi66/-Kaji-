//! What kaji may put in exported OpenTelemetry data: the single switch for
//! conversation content, and the pseudonymous identifiers that stand in for
//! the raw OS user name and project path.

use crate::utils::bytes_to_hex;
use sha2::{Digest, Sha256};
use std::path::Path;

/// The one switch for prompts, responses, tool arguments and tool results in
/// OTLP export (span attributes, span events and log records). Off unless set
/// to `true`.
pub const CAPTURE_MESSAGE_CONTENT_ENV: &str = "OTEL_INSTRUMENTATION_GENAI_CAPTURE_MESSAGE_CONTENT";

pub fn capture_message_content() -> bool {
    std::env::var(CAPTURE_MESSAGE_CONTENT_ENV).is_ok_and(|value| capture_enabled_by(&value))
}

/// How a value of the switch reads. A set variable decides even when it is
/// empty or not `true`: a value saved in the configuration only applies when
/// the variable is absent.
pub fn capture_enabled_by(value: &str) -> bool {
    value.eq_ignore_ascii_case("true")
}

fn short_hash(domain: &str, value: &str) -> String {
    let digest = Sha256::digest(format!("{domain}\0{value}").as_bytes());
    bytes_to_hex(digest).chars().take(16).collect()
}

/// Stable pseudonym of the local OS user: the same login always yields the
/// same value, and the value does not reveal the login.
pub fn user_hash() -> String {
    short_hash("kaji.user", &crate::session_context::session_user())
}

/// Stable pseudonym of the project: the git root containing `working_dir`,
/// or `working_dir` itself outside a repository.
pub fn project_hash(working_dir: &Path) -> String {
    let root = crate::config::paths::find_git_root(working_dir).unwrap_or(working_dir);
    short_hash("kaji.project", &root.to_string_lossy())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifiers_are_stable_and_do_not_reveal_their_input() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("a/b");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();

        let from_root = project_hash(dir.path());
        assert_eq!(project_hash(&nested), from_root);
        assert_eq!(from_root.len(), 16);
        assert!(!from_root.contains(&*dir.path().to_string_lossy()));

        assert_eq!(user_hash(), user_hash());
        assert_ne!(user_hash(), crate::session_context::session_user());
        assert_ne!(
            short_hash("kaji.user", "x"),
            short_hash("kaji.project", "x")
        );
    }
}
