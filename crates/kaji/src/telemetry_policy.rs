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

/// The config key holding the content switch when the variable is absent.
pub const CAPTURE_MESSAGE_CONTENT_KEY: &str = "otel_instrumentation_genai_capture_message_content";
pub const OTLP_ENDPOINT_KEY: &str = "otel_exporter_otlp_endpoint";
const OTLP_ENDPOINT_ENV: &str = "OTEL_EXPORTER_OTLP_ENDPOINT";
const RESOURCE_ATTRIBUTES_ENV: &str = "OTEL_RESOURCE_ATTRIBUTES";
pub const TEAM_RESOURCE_ATTRIBUTE: &str = "kaji.team";

/// Makes the saved telemetry settings visible to the exporter, which reads
/// the environment: the content switch, a locked collector endpoint and the
/// team label. Every entry point (CLI, ACP server) calls it before telemetry
/// starts. A variable already set wins, except over a value the team file locks.
pub fn apply_config(config: &crate::config::Config) {
    let set = |name: &str, value: &str| std::env::set_var(name, value);
    let locked_capture = match config.locked_value(CAPTURE_MESSAGE_CONTENT_KEY) {
        Some(serde_yaml::Value::Bool(capture)) => Some(capture.to_string()),
        _ => config.locked_string(CAPTURE_MESSAGE_CONTENT_KEY),
    };
    match locked_capture {
        Some(locked) => set(CAPTURE_MESSAGE_CONTENT_ENV, &locked),
        None if std::env::var_os(CAPTURE_MESSAGE_CONTENT_ENV).is_none()
            && config
                .get_param_from_files::<bool>(CAPTURE_MESSAGE_CONTENT_KEY)
                .unwrap_or(false) =>
        {
            set(CAPTURE_MESSAGE_CONTENT_ENV, "true")
        }
        None => {}
    }
    if let Some(endpoint) = config.locked_string(OTLP_ENDPOINT_KEY) {
        set(OTLP_ENDPOINT_ENV, &endpoint);
    }
    let label = config
        .get_param::<String>(crate::config::team::TEAM_LABEL_KEY)
        .ok()
        .filter(|label| {
            !label.is_empty()
                && label
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
        });
    if let Some(label) = label {
        let existing = std::env::var(RESOURCE_ATTRIBUTES_ENV).unwrap_or_default();
        set(
            RESOURCE_ATTRIBUTES_ENV,
            &with_team_attribute(&existing, &label),
        );
    }
}

/// `attributes` (the `OTEL_RESOURCE_ATTRIBUTES` syntax) with `kaji.team`
/// set to `label`, replacing any earlier value.
pub fn with_team_attribute(attributes: &str, label: &str) -> String {
    let mut parts: Vec<String> = attributes
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .filter(|part| {
            part.split_once('=')
                .is_none_or(|(name, _)| name.trim() != TEAM_RESOURCE_ATTRIBUTE)
        })
        .map(str::to_string)
        .collect();
    parts.push(format!("{TEAM_RESOURCE_ATTRIBUTE}={label}"));
    parts.join(",")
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
    fn the_team_label_joins_the_resource_attributes_once() {
        assert_eq!(with_team_attribute("", "platform"), "kaji.team=platform");
        assert_eq!(
            with_team_attribute("deployment.environment=prod, kaji.team=old", "platform"),
            "deployment.environment=prod,kaji.team=platform"
        );
    }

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
