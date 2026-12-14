//! Names shared by the native connectors and by every path that must keep
//! their tokens away from child processes. Not gated on the `connectors`
//! feature: a build without it still strips these variables from the shell,
//! hooks and MCP stdio children.

pub const CONNECTORS_CONFIG_KEY: &str = "connectors";

pub const GITLAB_TOKEN_KEY: &str = "KAJI_GITLAB_TOKEN";
pub const REDMINE_API_KEY_KEY: &str = "KAJI_REDMINE_API_KEY";
pub const SONARQUBE_TOKEN_KEY: &str = "KAJI_SONARQUBE_TOKEN";
pub const OKD_TOKEN_KEY: &str = "KAJI_OKD_TOKEN";

pub const SECRET_ENV_KEYS: [&str; 4] = [
    GITLAB_TOKEN_KEY,
    REDMINE_API_KEY_KEY,
    SONARQUBE_TOKEN_KEY,
    OKD_TOKEN_KEY,
];

/// Tools whose every call needs a person to confirm it, in every mode, and
/// that no grant (session or persisted) can pre-approve.
pub const CONFIRMED_WRITE_TOOLS: [&str; 2] = ["gitlab_write", "redmine_write"];

/// The confirmed-write tool `tool_name` designates, whatever spelling the
/// model used (`gitlab_write`, `connectors__gitlab_write`,
/// `functions.gitlab_write`). The `connectors__` prefix is folded here too, so
/// the answer does not depend on the `connectors` feature being compiled in.
pub fn confirmed_write_name(tool_name: &str) -> Option<&'static str> {
    let canonical = crate::agents::extension_manager::canonical_tool_name(tool_name);
    let bare = canonical
        .strip_prefix("connectors__")
        .unwrap_or(canonical.as_str());
    CONFIRMED_WRITE_TOOLS.into_iter().find(|name| *name == bare)
}

pub fn is_confirmed_write(tool_name: &str) -> bool {
    confirmed_write_name(tool_name).is_some()
}

/// The text shown above the confirmation of a connector write, built only
/// from the arguments and the config so it replays identically. `None` for
/// every other tool.
pub fn confirmation_prompt(
    tool_name: &str,
    arguments: Option<&rmcp::model::JsonObject>,
) -> Option<String> {
    let name = confirmed_write_name(tool_name)?;
    #[cfg(feature = "connectors")]
    {
        Some(crate::agents::platform_extensions::connectors::confirmation_summary(name, arguments))
    }
    #[cfg(not(feature = "connectors"))]
    {
        let _ = arguments;
        Some(format!("{name}: connector write"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_spelling_of_a_write_tool_is_recognised() {
        for name in [
            "gitlab_write",
            "redmine_write",
            "connectors__gitlab_write",
            "functions.redmine_write",
            " gitlab_write ",
        ] {
            assert!(is_confirmed_write(name), "{name}");
        }
        for name in [
            "gitlab",
            "redmine",
            "shell",
            "other__gitlab_write_x",
            "sonar",
        ] {
            assert!(!is_confirmed_write(name), "{name}");
        }
    }
}
