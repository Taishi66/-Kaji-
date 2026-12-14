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
