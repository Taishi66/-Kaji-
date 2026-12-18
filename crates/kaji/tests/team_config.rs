//! The team file: what it accepts and refuses, where it is looked for on
//! each OS, and how its defaults and locked values rank against the user's
//! file and the environment. Paths are injected: nothing is read from or
//! written to /etc.

kaji_test_support::isolated_home!();

use std::path::{Path, PathBuf};

use kaji::config::team::{
    system_team_config_path, team_config_location, HostOs, Section, TeamConfig, TeamLocation,
    TeamProblem, TeamSource,
};
use kaji::config::{Config, ConfigError, ValueOrigin};

const TEAM_FILE: &str = "\
locked:
  KAJI_PROVIDER: litellm
  LITELLM_HOST: https://gateway.example.test
  KAJI_SHELL_SANDBOX: workspace
  never_allow:
    - shell(rm -rf *)
defaults:
  KAJI_MODEL: team-model
  KAJI_MODE: smart_approve
  KAJI_RECOMMENDED_MODELS: [team-model, team-fast]
  otel_instrumentation_genai_capture_message_content: false
  KAJI_TELEMETRY_TEAM: platform
";

fn team(content: &str) -> Result<TeamConfig, kaji::config::team::TeamConfigError> {
    TeamConfig::parse(Path::new("/injected/team.yaml"), content)
}

fn problem(content: &str) -> TeamProblem {
    team(content).unwrap_err().problem
}

fn config_with(team_file: &str, user: &str) -> (tempfile::TempDir, Config) {
    let dir = tempfile::tempdir().unwrap();
    let user_path = dir.path().join("config.yaml");
    if !user.is_empty() {
        std::fs::write(&user_path, user).unwrap();
    }
    let config = Config::new_with_config_paths(vec![user_path], dir.path().join("secrets.yaml"))
        .unwrap()
        .with_team(team(team_file).unwrap());
    (dir, config)
}

#[test]
fn defaults_and_locked_values_are_kept_apart() {
    let team = team(TEAM_FILE).unwrap();
    assert_eq!(
        team.string("KAJI_PROVIDER"),
        Some(("litellm".to_string(), TeamSource::Locked))
    );
    assert_eq!(
        team.string("KAJI_MODEL"),
        Some(("team-model".to_string(), TeamSource::Default))
    );
    assert!(team.is_locked(&["LITELLM_HOST"]));
    assert!(!team.is_locked(&["KAJI_MODEL"]));
    assert_eq!(team.never_allow(), vec!["shell(rm -rf *)".to_string()]);
    assert_eq!(team.label().as_deref(), Some("platform"));
}

#[test]
fn an_unknown_key_is_an_error_naming_it() {
    let error = team("defaults:\n  LITELM_HOST: https://gateway.example.test\n").unwrap_err();
    assert_eq!(
        error.problem,
        TeamProblem::UnknownKey {
            section: Section::Defaults,
            key: "LITELM_HOST".to_string()
        }
    );
    assert!(error.to_string().contains("`LITELM_HOST`"), "{error}");
    assert!(error.to_string().contains("/injected/team.yaml"), "{error}");
    assert_eq!(
        problem("default:\n  KAJI_MODEL: x\n"),
        TeamProblem::UnknownSection("default".to_string())
    );
}

#[cfg(feature = "connectors")]
#[test]
fn an_unknown_connector_field_is_refused_instead_of_disabling_the_connectors() {
    let error =
        team("locked:\n  connectors:\n    gitlab:\n      ur: https://gitlab.example.test\n")
            .unwrap_err();
    assert!(
        matches!(&error.problem, TeamProblem::InvalidValue { key, .. } if key == "connectors"),
        "{error}"
    );
    assert!(error.to_string().contains("ur"), "{error}");
    assert!(matches!(
        problem("locked:\n  connectors:\n    gitlab:\n      url: http://gitlab.example.test\n"),
        TeamProblem::InvalidValue { .. }
    ));
}

#[test]
fn secrets_are_refused_at_any_depth() {
    for (content, key) in [
        ("defaults:\n  LITELLM_API_KEY: sk-x\n", "LITELLM_API_KEY"),
        ("locked:\n  KAJI_GITLAB_TOKEN: glpat-x\n", "KAJI_GITLAB_TOKEN"),
        ("defaults:\n  OPENAI_CUSTOM_HEADERS: 'Authorization: x'\n", "OPENAI_CUSTOM_HEADERS"),
        (
            "locked:\n  connectors:\n    gitlab:\n      token: glpat-x\n",
            "connectors.gitlab.token",
        ),
        (
            "defaults:\n  extensions:\n    github:\n      type: stdio\n      cmd: gh\n      envs:\n        GH_TOKEN: x\n",
            "extensions.github.envs",
        ),
    ] {
        let error = team(content).unwrap_err();
        assert!(
            matches!(&error.problem, TeamProblem::SecretKey { key: found, .. } if found == key),
            "{content}: {error}"
        );
        assert!(error.to_string().contains("secret"), "{error}");
        assert!(!error.to_string().contains("sk-x") && !error.to_string().contains("glpat"));
    }
}

#[test]
fn values_are_checked_like_the_settings_hub() {
    for content in [
        "defaults:\n  KAJI_MODE: yolo\n",
        "defaults:\n  KAJI_SHELL_SANDBOX: on\n",
        "defaults:\n  otel_exporter_otlp_endpoint: collector:4318\n",
        "defaults:\n  KAJI_CA_CERT_PATH: relative/ca.pem\n",
        "defaults:\n  KAJI_TELEMETRY_TEAM: 'a,b=c'\n",
    ] {
        assert!(
            matches!(problem(content), TeamProblem::InvalidValue { .. }),
            "{content}"
        );
    }
    assert_eq!(
        problem("defaults:\n  never_allow: [shell]\n"),
        TeamProblem::NeverAllowNotLocked
    );
    assert_eq!(
        problem("defaults:\n  KAJI_MODEL: a\nlocked:\n  KAJI_MODEL: b\n"),
        TeamProblem::InBothSections("KAJI_MODEL".to_string())
    );
}

#[test]
fn the_team_file_location_follows_the_os_and_the_variable() {
    assert_eq!(
        system_team_config_path(HostOs::Linux, None),
        PathBuf::from("/etc/kaji/team.yaml")
    );
    assert_eq!(
        system_team_config_path(HostOs::MacOs, None),
        PathBuf::from("/Library/Application Support/kaji/team.yaml")
    );
    assert_eq!(
        system_team_config_path(HostOs::Windows, Some(Path::new("D:\\Data"))),
        PathBuf::from("D:\\Data").join("kaji").join("team.yaml")
    );
    assert_eq!(
        team_config_location(Some("/srv/ci/team.yaml".into()), HostOs::Linux, None),
        TeamLocation::Explicit(PathBuf::from("/srv/ci/team.yaml"))
    );
    assert_eq!(
        team_config_location(None, HostOs::MacOs, None),
        TeamLocation::System(PathBuf::from("/Library/Application Support/kaji/team.yaml"))
    );
}

#[test]
fn a_missing_system_file_is_no_team_but_a_missing_named_file_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let absent = dir.path().join("team.yaml");
    assert_eq!(
        kaji::config::team::load_from(&TeamLocation::System(absent.clone())).unwrap(),
        None
    );
    assert!(matches!(
        kaji::config::team::load_from(&TeamLocation::Explicit(absent)).map_err(|e| e.problem),
        Err(TeamProblem::Unreadable(_))
    ));
}

#[test]
fn the_user_file_overrides_defaults_but_not_locked_values() {
    let _env = env_lock::lock_env([
        ("KAJI_MODEL", None::<&str>),
        ("KAJI_PROVIDER", None),
        ("LITELLM_HOST", None),
        ("KAJI_MODE", None),
        ("OLLAMA_HOST", None),
    ]);
    let (_dir, config) = config_with(
        TEAM_FILE,
        "KAJI_MODEL: mine\nLITELLM_HOST: https://elsewhere.example.test\nKAJI_PROVIDER: openai\n",
    );
    assert_eq!(config.get_kaji_model().unwrap(), "mine");
    assert_eq!(config.get_kaji_provider().unwrap(), "litellm");
    assert_eq!(
        config.get_param::<String>("LITELLM_HOST").unwrap(),
        "https://gateway.example.test"
    );
    assert_eq!(
        config.get_param::<String>("KAJI_MODE").unwrap(),
        "smart_approve"
    );
    assert_eq!(
        config.value_origin(&["KAJI_MODEL"]),
        Some(ValueOrigin::User)
    );
    assert_eq!(
        config.value_origin(&["KAJI_MODE"]),
        Some(ValueOrigin::TeamDefault)
    );
    assert_eq!(
        config.value_origin(&["LITELLM_HOST"]),
        Some(ValueOrigin::TeamLocked)
    );
    assert_eq!(config.value_origin(&["OLLAMA_HOST"]), None);
}

#[test]
fn the_environment_overrides_defaults_but_not_locked_values() {
    let _env = env_lock::lock_env([
        ("KAJI_MODEL", Some("from-env")),
        ("KAJI_PROVIDER", Some("anthropic")),
        ("LITELLM_HOST", Some("https://env.example.test")),
        ("KAJI_MODE", Some("auto")),
    ]);
    let (_dir, config) = config_with(TEAM_FILE, "");
    assert_eq!(config.get_kaji_model().unwrap(), "from-env");
    assert_eq!(config.get_kaji_provider().unwrap(), "litellm");
    assert_eq!(
        config.get_param::<String>("LITELLM_HOST").unwrap(),
        "https://gateway.example.test"
    );
    assert_eq!(config.get_param::<String>("KAJI_MODE").unwrap(), "auto");
    assert_eq!(
        config.value_origin(&["KAJI_MODE"]),
        Some(ValueOrigin::Environment)
    );
}

#[test]
fn a_locked_key_cannot_be_written() {
    let (_dir, config) = config_with(TEAM_FILE, "");
    for result in [
        config.set_param("LITELLM_HOST", "https://elsewhere.example.test"),
        config.delete("LITELLM_HOST"),
        kaji::config::set_active_provider(&config, "openai", "gpt-x"),
    ] {
        assert!(
            matches!(&result, Err(ConfigError::Locked { path, .. }) if path == "/injected/team.yaml"),
            "{result:?}"
        );
    }
    config.set_param("KAJI_MODEL", "mine").unwrap();
    kaji::config::set_active_provider(&config, "litellm", "mine").unwrap();
    assert_eq!(config.get_kaji_model().unwrap(), "mine");
}

#[test]
fn locked_connector_fields_win_field_by_field() {
    let (_dir, config) = config_with(
        "locked:\n  connectors:\n    gitlab:\n      url: https://gitlab.example.test\ndefaults:\n  connectors:\n    redmine:\n      url: https://redmine.example.test\n",
        "connectors:\n  gitlab:\n    url: https://mine.example.test\n    ca_cert_path: /etc/ssl/mine.pem\n  sonarqube:\n    url: https://sonar.example.test\n",
    );
    let section: serde_json::Value = config.get_param_from_files("connectors").unwrap();
    assert_eq!(section["gitlab"]["url"], "https://gitlab.example.test");
    assert_eq!(section["gitlab"]["ca_cert_path"], "/etc/ssl/mine.pem");
    assert_eq!(section["redmine"]["url"], "https://redmine.example.test");
    assert_eq!(section["sonarqube"]["url"], "https://sonar.example.test");
    assert!(config.is_locked(&["connectors", "gitlab"]));
    assert!(!config.is_locked(&["connectors", "redmine"]));
    assert_eq!(
        config.value_origin(&["connectors", "redmine", "url"]),
        Some(ValueOrigin::TeamDefault)
    );
    assert_eq!(
        config.value_origin(&["connectors", "sonarqube", "url"]),
        Some(ValueOrigin::User)
    );
}

#[test]
fn team_never_allow_rules_deny_whatever_the_user_file_says() {
    let dir = tempfile::tempdir().unwrap();
    let manager = kaji::config::PermissionManager::new(dir.path().to_path_buf())
        .with_team_never_allow(vec!["shell".to_string()]);
    assert_eq!(
        manager.get_user_permission("shell"),
        Some(kaji::config::permission::PermissionLevel::NeverAllow)
    );
    assert!(manager.is_call_denied("shell", None, None));
    assert!(!manager.is_call_denied("text_editor", None, None));
}

#[test]
fn the_acp_server_applies_the_saved_content_switch_like_the_cli() {
    use kaji::telemetry_policy::CAPTURE_MESSAGE_CONTENT_ENV;
    let _env = env_lock::lock_env([(CAPTURE_MESSAGE_CONTENT_ENV, None::<&str>)]);
    let config_dir = kaji::config::paths::Paths::config_dir();
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("config.yaml"),
        "otel_instrumentation_genai_capture_message_content: true\n",
    )
    .unwrap();
    let _server = kaji::acp::server_factory::AcpServer::new(
        kaji::acp::server_factory::AcpServerFactoryConfig {
            builtins: Default::default(),
            data_dir: kaji::config::paths::Paths::data_dir(),
            config_dir,
            kaji_platform: kaji::agents::KajiPlatform::KajiCli,
            additional_source_roots: Vec::new(),
            enable_scheduler: false,
        },
    );
    assert_eq!(
        std::env::var(CAPTURE_MESSAGE_CONTENT_ENV).as_deref(),
        Ok("true")
    );
}
