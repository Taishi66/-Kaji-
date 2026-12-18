//! The first run and the settings hub with a team file: what the wizard
//! skips, the one-screen summary, the locked hub rows, and the leftovers of
//! the earlier slices (custom endpoint rollback, provider name in the hub,
//! listed choices before manual entry).

kaji_test_support::isolated_home!();

use std::path::Path;

use kaji::config::team::TeamConfig;
use kaji::config::{Config, KajiMode};
use kaji_cli::commands::configure::check::{
    ca_item, cascade_item, mode_item, side_model_item, telemetry_item, Status,
};
use kaji_cli::commands::configure::connectors::{
    self, ConnectorDraft, ConnectorKind, InstanceConfig, TokenChoice, TokenStatus,
};
use kaji_cli::commands::configure::recovery::SecretTransaction;
use kaji_cli::commands::configure::rows::render_plain;
use kaji_cli::commands::configure::settings::{
    command_suggestions, env_name_suggestions, hub_lock_reason, hub_screen, is_command_start,
    uri_suggestions, HubChoice, HubStatus, NetworkStatus, TelemetryStatus,
};
use kaji_cli::commands::configure::team::{
    missing_items, render_summary, required_connectors, summary_body, summary_rows, summary_screen,
    summary_title, HubLocks, TeamPreset,
};
use kaji_cli::commands::configure::wizard::{apply, Applied, Effect, Input, Step, Wizard};
use kaji_cli::commands::configure::{blocked_message, first_run_gate, FirstRun, SetupEnd};

const TEAM_FILE: &str = "\
locked:
  KAJI_PROVIDER: litellm
  LITELLM_HOST: https://gateway.example.test
  KAJI_MODE: smart_approve
  never_allow:
    - shell(rm -rf *)
    - shell(git push --force *)
defaults:
  KAJI_MODEL: team-model
  KAJI_RECOMMENDED_MODELS: [team-model, team-fast]
  KAJI_SHELL_SANDBOX: workspace
  connectors:
    gitlab:
      url: https://gitlab.example.test
  KAJI_TELEMETRY_TEAM: platform
";

/// Variables that tests here set and that `Config` reads ahead of the files.
const SHARED_VARIABLES: [&str; 7] = [
    "KAJI_PROVIDER",
    "KAJI_MODEL",
    "KAJI_FAST_MODEL",
    "KAJI_MODE",
    "KAJI_CASCADE",
    "KAJI_CASCADE_FAST_MODEL",
    "KAJI_THINKING_EFFORT",
];

/// Every test that reads config holds the process environment lock with the
/// shared variables cleared, so it never sees what a concurrent test set.
fn lock_env<'a>(
    variables: impl IntoIterator<Item = (&'a str, Option<&'a str>)>,
) -> env_lock::EnvGuard<'a> {
    let mut all: Vec<(&str, Option<&str>)> =
        SHARED_VARIABLES.iter().map(|name| (*name, None)).collect();
    for (name, value) in variables {
        all.retain(|(other, _)| *other != name);
        all.push((name, value));
    }
    env_lock::lock_env(all)
}

fn lock_shared_env() -> env_lock::EnvGuard<'static> {
    let nothing_else: [(&str, Option<&str>); 0] = [];
    lock_env(nothing_else)
}

/// A KAJI_MODE that names no mode never falls back to auto: sessions run
/// in approve mode, and `kaji doctor` / `kaji configure --check` say why.
#[test]
fn a_mode_that_names_no_mode_runs_as_approve_and_is_flagged() {
    let _env = lock_env([("KAJI_MODE", None::<&str>)]);
    let dir = tempfile::tempdir().unwrap();
    let file = |content: &str| {
        std::fs::write(dir.path().join("config.yaml"), content).unwrap();
        Config::new_with_file_secrets(
            dir.path().join("config.yaml"),
            dir.path().join("secrets.yaml"),
        )
        .unwrap()
    };

    let typo = file("KAJI_MODE: aprove\n");
    assert_eq!(typo.get_kaji_mode().unwrap(), KajiMode::Approve);
    let item = mode_item(&typo);
    assert_eq!(item.status, Status::Warn);
    assert_eq!(
        item.detail,
        "KAJI_MODE is set to \"aprove\", which is not a mode, so kaji runs in approve mode. \
         Accepted values: auto, approve, smart_approve, chat."
    );

    let unset = file("KAJI_THEME: dark\n");
    assert!(unset.get_kaji_mode().is_err(), "unset stays unset: auto");
    assert_eq!(mode_item(&unset).status, Status::Ok);
    assert_eq!(unset.kaji_mode_problem(), None);

    let set = file("KAJI_MODE: smart_approve\n");
    assert_eq!(set.get_kaji_mode().unwrap(), KajiMode::SmartApprove);
    assert_eq!(mode_item(&set).detail, "smart_approve");
}

/// A KAJI_CASCADE that is neither off nor auto keeps the cascade off, and
/// `kaji doctor` / `kaji configure --check` say why. Unset, the check has
/// no cascade line.
#[test]
fn an_unreadable_cascade_setting_is_off_and_is_flagged() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config::new_with_file_secrets(
        dir.path().join("config.yaml"),
        dir.path().join("secrets.yaml"),
    )
    .unwrap();
    {
        let _env = lock_env([("KAJI_CASCADE", Some("on"))]);
        let item =
            cascade_item(&config, None, None).expect("a cascade line once KAJI_CASCADE is set");
        assert_eq!(item.status, Status::Warn);
        assert_eq!(
            item.detail,
            "KAJI_CASCADE is `on`: use off or auto. The model cascade stays off."
        );
        assert_eq!(
            kaji::agents::cascade::configured_setting(&config).0,
            kaji::agents::cascade::CascadeSetting::Off
        );
    }
    {
        let _env = lock_env([("KAJI_CASCADE", None::<&str>)]);
        assert!(cascade_item(&config, None, None).is_none());
    }
    let _env = lock_env([
        ("KAJI_CASCADE", Some("auto")),
        ("KAJI_CASCADE_FAST_MODEL", Some("small")),
        ("KAJI_FAST_MODEL", None),
        ("KAJI_MODEL", Some("large")),
    ]);
    let item = cascade_item(&config, None, None).unwrap();
    assert_eq!((item.status, item.detail.as_str()), (Status::Ok, "auto"));
}

/// What keeps an `auto` cascade off, or makes it fall back at the first
/// call, is flagged by `kaji doctor` / `kaji configure --check`.
#[test]
fn what_keeps_the_cascade_off_is_flagged() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config::new_with_file_secrets(
        dir.path().join("config.yaml"),
        dir.path().join("secrets.yaml"),
    )
    .unwrap();
    let flagged_with =
        |more: &[(&str, Option<&str>)], listed: Option<&[String]>, provider_fast: Option<&str>| {
            let mut variables = vec![
                ("KAJI_CASCADE", Some("auto")),
                ("KAJI_THINKING_EFFORT", None),
                ("KAJI_CASCADE_FAST_MODEL", Some("small")),
                ("KAJI_FAST_MODEL", None),
                ("KAJI_MODEL", Some("large")),
            ];
            variables.retain(|(name, _)| more.iter().all(|(other, _)| other != name));
            variables.extend_from_slice(more);
            let _env = lock_env(variables);
            let item = cascade_item(&config, listed, provider_fast).unwrap();
            (item.status, item.detail, item.fix)
        };
    let flagged = |more: &[(&str, Option<&str>)], listed: Option<&[String]>| {
        let (status, detail, _) = flagged_with(more, listed, None);
        (status, detail)
    };
    let no_fast_model = [("KAJI_CASCADE_FAST_MODEL", None), ("KAJI_FAST_MODEL", None)];
    assert_eq!(
        flagged_with(&no_fast_model, None, None),
        (
            Status::Warn,
            "KAJI_CASCADE is auto, but there is no fast model: the cascade stays off".to_string(),
            Some(
                "kaji configure set KAJI_CASCADE_FAST_MODEL <a smaller model of your provider>"
                    .to_string()
            )
        )
    );
    assert_eq!(
        flagged_with(&no_fast_model, None, Some("provider-small")).0,
        Status::Ok,
        "the provider's own fast model is enough"
    );
    assert_eq!(flagged(&[], None), (Status::Ok, "auto".to_string()));
    assert_eq!(
        flagged(&[("KAJI_THINKING_EFFORT", Some("high"))], None),
        (
            Status::Warn,
            "KAJI_CASCADE is auto, but KAJI_THINKING_EFFORT is high: the cascade never switches the model of a session with extended reasoning, so it stays off.".to_string()
        )
    );
    assert_eq!(
        flagged(&[("KAJI_CASCADE_FAST_MODEL", Some("large"))], None),
        (
            Status::Warn,
            "the fast model large is the session's model: the cascade stays off".to_string()
        )
    );
    let listed = vec!["large".to_string()];
    assert_eq!(
        flagged(&[], Some(&listed)),
        (
            Status::Warn,
            "the fast model small is not in the provider's model list: its first call falls back to the session's model and the cascade turns off".to_string()
        )
    );
}

/// A team file that locks the model and no fast model: the side tasks run
/// on the locked model, and the check says how to make them cheaper.
#[test]
fn side_tasks_on_the_locked_model_are_explained() {
    let _env = lock_shared_env();
    let dir = tempfile::tempdir().unwrap();
    let team = |content: &str| {
        Config::new_with_file_secrets(
            dir.path().join("config.yaml"),
            dir.path().join("secrets.yaml"),
        )
        .unwrap()
        .with_team(TeamConfig::parse(Path::new("/etc/kaji/team.yaml"), content).unwrap())
    };
    let item = side_model_item(&team("locked:\n  KAJI_MODEL: claude-opus-4-1\n")).unwrap();
    assert_eq!(item.status, Status::Ok);
    assert_eq!(
        item.detail,
        "compaction, session titles and tool labels run on the locked model claude-opus-4-1: lock KAJI_FAST_MODEL in the team file to run them on a cheaper model"
    );
    assert!(side_model_item(&team(
        "locked:\n  KAJI_MODEL: claude-opus-4-1\n  KAJI_FAST_MODEL: claude-haiku-4-5\n"
    ))
    .is_none());
    assert!(side_model_item(&team("locked:\n  KAJI_PROVIDER: anthropic\n")).is_none());
}

#[test]
fn a_mode_in_the_environment_that_names_no_mode_runs_as_approve() {
    let _env = lock_env([("KAJI_MODE", Some("aprove"))]);
    let dir = tempfile::tempdir().unwrap();
    let config = Config::new_with_file_secrets(
        dir.path().join("config.yaml"),
        dir.path().join("secrets.yaml"),
    )
    .unwrap();
    assert_eq!(config.get_kaji_mode().unwrap(), KajiMode::Approve);
    assert!(config.kaji_mode_problem().unwrap().contains("\"aprove\""));
}

fn team() -> TeamConfig {
    TeamConfig::parse(Path::new("/etc/kaji/team.yaml"), TEAM_FILE).unwrap()
}

fn file_config_with_team() -> (tempfile::TempDir, Config) {
    let dir = tempfile::tempdir().unwrap();
    let config = Config::new_with_file_secrets(
        dir.path().join("config.yaml"),
        dir.path().join("secrets.yaml"),
    )
    .unwrap()
    .with_team(team());
    (dir, config)
}

fn display_name(id: &str) -> String {
    match id {
        "litellm" => "LiteLLM".to_string(),
        other => other.to_string(),
    }
}

#[test]
fn the_preset_holds_what_the_team_file_answers() {
    assert_eq!(
        TeamPreset::from_team(&team()),
        TeamPreset {
            provider: Some("litellm".to_string()),
            model: Some("team-model".to_string()),
            mode: Some(KajiMode::SmartApprove),
            connectors: vec![ConnectorKind::GitLab],
        }
    );
}

#[test]
fn the_first_run_summary_at_80_columns() {
    let team = team();
    let preset = TeamPreset::from_team(&team);
    let missing = missing_items(
        &preset,
        Some(&("LiteLLM".to_string(), vec!["LITELLM_API_KEY".to_string()])),
        &[ConnectorKind::GitLab],
        &[],
    );
    let rows = summary_rows(&team, &display_name);
    let rendered = render_summary(
        &summary_title(&team),
        &summary_body(&rows, &missing, 80),
        &summary_screen(missing.len()),
    );
    assert_eq!(
        rendered,
        "\
◇  Team settings (platform) from /etc/kaji/team.yaml
│
│  Provider        LiteLLM                                            locked
│  Model           team-model                                         default
│  Model list      team-model, team-fast                              default
│  LITELLM_HOST    https://gateway.example.test                       locked
│  Permission      Smart approve                                      locked
│  Never allow     2 rules                                            locked
│  Shell sandbox   workspace                                          default
│  Connectors      GitLab                                             default
│  Team label      platform                                           default
│
│  Still needed from you:
│    LiteLLM key (LITELLM_API_KEY)
│    GitLab personal access token (KAJI_GITLAB_TOKEN), optional
│
◆  Team setup · Your team already set these up
│  ● Continue: enter the 2 items above
│  ○ Quit without saving anything
└"
    );
    assert!(rendered.lines().all(|line| line.chars().count() <= 80));
}

#[test]
fn the_summary_says_when_nothing_is_left_to_ask() {
    let team = team();
    let preset = TeamPreset::from_team(&team);
    let missing = missing_items(
        &preset,
        Some(&("LiteLLM".to_string(), Vec::new())),
        &[],
        &[],
    );
    assert!(missing.is_empty());
    let body = summary_body(&summary_rows(&team, &display_name), &missing, 80);
    assert!(body.ends_with("Nothing else is needed from you."), "{body}");
    assert_eq!(summary_screen(0).labels()[0], "Save and start kaji");
}

#[test]
fn without_a_team_provider_the_summary_asks_for_the_open_steps() {
    let preset = TeamPreset::default();
    assert_eq!(
        missing_items(&preset, None, &[], &[]),
        vec![
            "Provider: choose one",
            "Model: choose one",
            "Permission mode: choose one"
        ]
    );
}

fn team_wizard() -> Wizard {
    Wizard::with_team(TeamPreset::from_team(&team()))
}

#[test]
fn the_team_wizard_opens_on_the_summary_and_skips_the_answered_steps() {
    let state = team_wizard();
    assert_eq!(state.step, Step::Team);
    assert_eq!(state.draft.provider.as_deref(), Some("litellm"));
    assert_eq!(state.draft.model.as_deref(), Some("team-model"));

    let (state, effects) = state.next(Input::Confirm);
    assert_eq!(state.step, Step::Provider);
    assert!(effects.is_empty());

    let (state, _) = state.next(Input::ProviderChosen("litellm".to_string()));
    assert_eq!(state.step, Step::Model);
    let (state, _) = state.next(Input::ModelTested {
        model: "team-model".to_string(),
        effort: None,
    });
    assert_eq!(
        state.step,
        Step::Integrations,
        "the team sets the mode: no permission step"
    );

    let token = ConnectorDraft {
        kind: ConnectorKind::GitLab,
        instance: InstanceConfig {
            url: Some("https://gitlab.example.test".to_string()),
            ..InstanceConfig::default()
        },
        token: Some("glpat-fixture".to_string()),
        check: Some("signed in as dev".to_string()),
    };
    let (_, effects) = state.next(Input::IntegrationsDone(vec![token.clone()]));
    let [Effect::Save(draft), Effect::StartSession] = effects.as_slice() else {
        panic!("no second summary: save and start, got {effects:?}");
    };
    assert_eq!(draft.connectors, vec![token]);
}

#[test]
fn a_team_model_kept_after_a_failed_test_starts_no_session() {
    let (state, _) = team_wizard().next(Input::Confirm);
    let (state, _) = state.next(Input::ProviderChosen("litellm".to_string()));
    let (state, _) = state.next(Input::ModelUntested {
        model: "team-model".to_string(),
        effort: None,
    });
    let (_, effects) = state.next(Input::IntegrationsDone(Vec::new()));
    assert!(
        matches!(effects.first(), Some(Effect::Save(_))),
        "{effects:?}"
    );
    assert!(!effects.contains(&Effect::StartSession), "{effects:?}");
}

/// Settings saved with a model that failed its test call end the first run
/// without a session, even though a provider and a model are set.
#[tokio::test]
async fn a_setup_saved_with_an_untested_model_opens_no_session() {
    let _env = lock_shared_env();
    let dir = tempfile::tempdir().unwrap();
    let config = Config::new_with_file_secrets(
        dir.path().join("config.yaml"),
        dir.path().join("secrets.yaml"),
    )
    .unwrap();
    let gate = first_run_gate(&config, || async {
        config.set_param("KAJI_PROVIDER", "ollama")?;
        config.set_param("KAJI_MODEL", "qwen3:8b")?;
        Ok::<SetupEnd, anyhow::Error>(SetupEnd::Saved)
    })
    .await
    .unwrap();
    assert_eq!(gate, FirstRun::Stop);
}

#[test]
fn back_and_quit_from_the_team_summary() {
    let (state, effects) = team_wizard().next(Input::Back);
    assert_eq!(state.step, Step::Team);
    assert_eq!(effects, vec![Effect::RollBack, Effect::Exit]);

    let (state, _) = team_wizard().next(Input::Confirm);
    let (state, _) = state.next(Input::ProviderChosen("litellm".to_string()));
    let (state, _) = state.next(Input::Back);
    assert_eq!(state.step, Step::Team, "the team chose the provider");

    let (state, _) = team_wizard().next(Input::Confirm);
    let (state, _) = state.next(Input::ProviderChosen("litellm".to_string()));
    let (state, _) = state.next(Input::ModelTested {
        model: "team-model".to_string(),
        effort: None,
    });
    let (state, _) = state.next(Input::Back);
    assert_eq!(state.step, Step::Model, "no permission step to go back to");
}

#[test]
fn saving_the_team_draft_writes_only_what_the_team_did_not_set() {
    let _env = lock_shared_env();
    let (dir, config) = file_config_with_team();
    let (state, _) = team_wizard().next(Input::Confirm);
    let (state, _) = state.next(Input::ProviderChosen("litellm".to_string()));
    let (state, _) = state.next(Input::ModelTested {
        model: "team-model".to_string(),
        effort: None,
    });
    let token = ConnectorDraft {
        kind: ConnectorKind::GitLab,
        instance: connectors::instance(&connectors::read_section(&config), ConnectorKind::GitLab),
        token: Some("glpat-fixture".to_string()),
        check: None,
    };
    let (_, effects) = state.next(Input::IntegrationsDone(vec![token]));

    let mut txn = SecretTransaction::new(&config);
    for effect in &effects {
        if apply(&mut txn, effect).unwrap() == Applied::Started {
            txn.commit();
            break;
        }
    }

    let user = std::fs::read_to_string(dir.path().join("config.yaml")).unwrap_or_default();
    for key in [
        "active_provider",
        "KAJI_MODE",
        "KAJI_PROVIDER",
        "connectors",
        "team-model",
    ] {
        assert!(
            !user.contains(key),
            "{key} copied into the user file:\n{user}"
        );
    }
    let secrets = std::fs::read_to_string(dir.path().join("secrets.yaml")).unwrap();
    assert!(secrets.contains("KAJI_GITLAB_TOKEN"), "{secrets}");
    assert_eq!(config.get_kaji_provider().unwrap(), "litellm");
    assert_eq!(config.get_kaji_model().unwrap(), "team-model");
}

#[test]
fn a_model_changed_in_the_wizard_does_not_pin_the_team_provider() {
    let _env = lock_shared_env();
    let (dir, config) = file_config_with_team();
    let (state, _) = team_wizard().next(Input::Confirm);
    let (state, _) = state.next(Input::ProviderChosen("litellm".to_string()));
    let (state, _) = state.next(Input::ModelUntested {
        model: "team-fast".to_string(),
        effort: None,
    });
    let (_, effects) = state.next(Input::IntegrationsDone(Vec::new()));
    let mut txn = SecretTransaction::new(&config);
    apply(&mut txn, &effects[0]).unwrap();
    txn.commit();

    let user = std::fs::read_to_string(dir.path().join("config.yaml")).unwrap();
    assert!(!user.contains("active_provider"), "{user}");
    assert_eq!(config.get_kaji_model().unwrap(), "team-fast");
}

fn hub_fixture() -> HubStatus {
    HubStatus {
        provider: Some("litellm".to_string()),
        provider_name: Some("LiteLLM".to_string()),
        model: Some("team-model".to_string()),
        mode: KajiMode::SmartApprove,
        mode_saved: false,
        connectors: Some((1, 4)),
        telemetry: TelemetryStatus {
            endpoint: None,
            endpoint_from_env: false,
            capture: false,
            capture_from_env: false,
            disabled_by_env: false,
            team: None,
            capture_locked: false,
            endpoint_locked: false,
        },
        network: NetworkStatus {
            ca_cert: None,
            from_env: false,
        },
        extensions_enabled: 3,
        extensions_total: 5,
        custom_providers: 0,
        locks: HubLocks::default(),
    }
}

#[test]
fn the_hub_names_the_provider_by_its_display_name() {
    assert!(hub_screen(&hub_fixture(), 80).labels()[0].ends_with("LiteLLM · team-model"));
}

#[test]
fn the_hub_marks_locked_rows_and_refuses_to_open_them() {
    let _env = lock_shared_env();
    let (_dir, config) = file_config_with_team();
    let mut status = hub_fixture();
    status.locks = HubLocks::read(&config);
    assert_eq!(
        status.locks,
        HubLocks {
            team_file: Some("/etc/kaji/team.yaml".to_string()),
            provider: true,
            mode: true,
            network: false,
            telemetry: false,
            connectors: Vec::new(),
        }
    );
    assert_eq!(
        render_plain(&hub_screen(&status, 80)),
        "\
◆  kaji settings
│  ● Provider & model     LiteLLM · team-model · locked
│  ○ Permission mode      Smart approve · locked
│  ○ Connectors           1 of 4 set
│  ○ Telemetry            OTLP off · no content
│  ○ Network (custom CA)  system certificates only
│  ○ Extensions           3 of 5 enabled
│  ○ Custom providers     none
│  ○ More settings        tool output, max turns, secrets
│  ○ Done
└"
    );

    assert_eq!(
        hub_lock_reason(&status, HubChoice::Permission).as_deref(),
        Some(
            "The permission mode is locked by the team file /etc/kaji/team.yaml; \
             ask your administrator to change it"
        )
    );
    assert!(hub_lock_reason(&status, HubChoice::Network).is_none());
    assert!(hub_lock_reason(&hub_fixture(), HubChoice::Provider).is_none());
}

#[test]
fn a_team_connector_gets_only_its_token_saved() {
    let _env = lock_shared_env();
    let (dir, config) = file_config_with_team();
    let draft = ConnectorDraft {
        kind: ConnectorKind::GitLab,
        instance: connectors::instance(&connectors::read_section(&config), ConnectorKind::GitLab),
        token: Some("glpat-fixture".to_string()),
        check: None,
    };
    let mut txn = SecretTransaction::new(&config);
    connectors::save(&mut txn, &draft).unwrap();
    txn.commit();
    assert!(!dir.path().join("config.yaml").exists());
    assert_eq!(
        config.get_secret::<String>("KAJI_GITLAB_TOKEN").unwrap(),
        "glpat-fixture"
    );

    let error = connectors::remove(&config, ConnectorKind::GitLab).unwrap_err();
    assert!(error.to_string().contains("team file"), "{error}");
}

#[test]
fn an_abandoned_custom_endpoint_leaves_no_definition_file_and_no_key() {
    let _env = lock_shared_env();
    let dir = tempfile::tempdir().unwrap();
    let config = Config::new_with_file_secrets(
        dir.path().join("config.yaml"),
        dir.path().join("secrets.yaml"),
    )
    .unwrap();
    let definition = dir
        .path()
        .join("custom_providers")
        .join("custom_gateway.json");
    {
        let mut txn = SecretTransaction::new(&config);
        std::fs::create_dir_all(definition.parent().unwrap()).unwrap();
        std::fs::write(&definition, "{}").unwrap();
        config
            .set_secret("CUSTOM_GATEWAY_API_KEY", &"fixture-key")
            .unwrap();
        txn.created_provider(definition.clone(), "CUSTOM_GATEWAY_API_KEY");
    }
    assert!(!definition.exists());
    assert!(config
        .get_secret::<String>("CUSTOM_GATEWAY_API_KEY")
        .is_err());
}

#[test]
fn a_kept_custom_endpoint_stays() {
    let _env = lock_shared_env();
    let dir = tempfile::tempdir().unwrap();
    let config = Config::new_with_file_secrets(
        dir.path().join("config.yaml"),
        dir.path().join("secrets.yaml"),
    )
    .unwrap();
    let definition = dir.path().join("custom_gateway.json");
    let mut txn = SecretTransaction::new(&config);
    std::fs::write(&definition, "{}").unwrap();
    txn.created_provider(definition.clone(), "CUSTOM_GATEWAY_API_KEY");
    txn.commit();
    assert!(definition.exists());
}

#[test]
fn stdio_commands_offer_configured_ones_then_runners_found_on_path() {
    let configured = vec![(
        "npx -y @modelcontextprotocol/server-github".to_string(),
        "github".to_string(),
    )];
    let suggestions = command_suggestions(&configured, &|program| program != "docker");
    let values: Vec<(&str, &str)> = suggestions
        .iter()
        .map(|suggestion| (suggestion.value.as_str(), suggestion.source.as_str()))
        .collect();
    assert_eq!(
        values,
        vec![
            (
                "npx -y @modelcontextprotocol/server-github",
                "used by github"
            ),
            ("npx -y", "then type the package to run"),
            ("uvx", "then type the package to run"),
        ]
    );
    assert!(is_command_start("uvx"));
    assert!(!is_command_start("uvx mcp-server-git"));
}

#[test]
fn http_uris_and_variable_names_are_listed_before_manual_entry() {
    let uris = uri_suggestions(&[(
        "https://mcp.example.test/mcp".to_string(),
        "docs".to_string(),
    )]);
    assert_eq!(uris[0].value, "https://mcp.example.test/mcp");
    assert_eq!(uris[1].value, "http://localhost:8000/mcp");

    let names = env_name_suggestions(
        &[("GITHUB_TOKEN".to_string(), "github".to_string())],
        &[
            "PATH".to_string(),
            "JIRA_API_TOKEN".to_string(),
            "HOME".to_string(),
            "AWS_SECRET_ACCESS_KEY".to_string(),
        ],
    );
    let values: Vec<&str> = names.iter().map(|name| name.value.as_str()).collect();
    assert_eq!(
        values,
        vec!["GITHUB_TOKEN", "AWS_SECRET_ACCESS_KEY", "JIRA_API_TOKEN"]
    );
}

#[test]
fn the_check_fails_an_unreadable_ca_and_a_bad_telemetry_endpoint() {
    let _env = lock_env([
        ("KAJI_CA_CERT_PATH", None::<&str>),
        ("OTEL_EXPORTER_OTLP_ENDPOINT", None),
        ("OTEL_SDK_DISABLED", None),
        ("OTEL_INSTRUMENTATION_GENAI_CAPTURE_MESSAGE_CONTENT", None),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing.pem");
    std::fs::write(
        dir.path().join("config.yaml"),
        format!(
            "KAJI_CA_CERT_PATH: {}\notel_exporter_otlp_endpoint: collector:4318\n",
            missing.display()
        ),
    )
    .unwrap();
    let config = Config::new_with_file_secrets(
        dir.path().join("config.yaml"),
        dir.path().join("secrets.yaml"),
    )
    .unwrap();

    let ca = ca_item(&config);
    assert_eq!(ca.status, Status::Fail);
    assert!(ca.fix.as_deref().unwrap().contains("KAJI_CA_CERT_PATH"));

    let telemetry = telemetry_item(&config);
    assert_eq!(telemetry.status, Status::Fail);
    assert_eq!(
        telemetry.detail,
        "collector:4318 is not an http:// or https:// address"
    );

    let pem = dir.path().join("company.pem");
    std::fs::write(
        &pem,
        "-----BEGIN CERTIFICATE-----\nAA==\n-----END CERTIFICATE-----\n",
    )
    .unwrap();
    config
        .set_param("KAJI_CA_CERT_PATH", pem.display().to_string())
        .unwrap();
    assert_eq!(ca_item(&config).status, Status::Ok);
}

#[cfg(unix)]
#[tokio::test]
async fn running_background_processes_leave_the_check_unchanged() {
    use kaji::agents::platform_extensions::developer::process::{ProcessAction, ProcessParams};
    use kaji::agents::platform_extensions::developer::shell::{ShellParams, ShellTool};
    use kaji_cli::commands::configure::check::{run_check, CheckOptions};
    use tokio_util::sync::CancellationToken;

    let _env = lock_env([
        ("KAJI_SHELL_SANDBOX", None::<&str>),
        ("OTEL_EXPORTER_OTLP_ENDPOINT", None),
    ]);
    let (dir, config) = file_config_with_team();
    let offline = CheckOptions { offline: true };
    let before = run_check(&config, offline).await.render_text();

    let tool = ShellTool::new(false).unwrap();
    for tty in [false, true] {
        let result = tool
            .shell_with_cwd(
                ShellParams {
                    command: "echo ready; sleep 300".to_string(),
                    background: true,
                    tty,
                    wait_for: Some("^ready$".to_string()),
                    ..Default::default()
                },
                Some(dir.path()),
                Some("check-session"),
                CancellationToken::new(),
            )
            .await;
        assert_ne!(result.is_error, Some(true), "tty={tty}: {result:?}");
    }
    let during = run_check(&config, offline).await.render_text();

    for id in ["p1", "p2"] {
        tool.process(
            ProcessParams {
                action: ProcessAction::Stop,
                id: Some(id.to_string()),
                ..Default::default()
            },
            Some("check-session"),
        )
        .await;
    }
    assert_eq!(during, before);
}

const KEYLESS_TEAM_WITH_GITLAB: &str = "\
locked:
  KAJI_PROVIDER: ollama
  KAJI_MODEL: team-model
  KAJI_MODE: smart_approve
  connectors:
    gitlab:
      url: https://gitlab.example.test
";

const KEYLESS_TEAM_REQUIRING_GITLAB: &str = "\
locked:
  KAJI_PROVIDER: ollama
  KAJI_MODEL: team-model
  KAJI_MODE: smart_approve
  connectors:
    gitlab:
      url: https://gitlab.example.test
      required: true
";

fn config_with_team(text: &str) -> (tempfile::TempDir, Config) {
    let dir = tempfile::tempdir().unwrap();
    let team = TeamConfig::parse(Path::new("/etc/kaji/team.yaml"), text).unwrap();
    let config = Config::new_with_file_secrets(
        dir.path().join("config.yaml"),
        dir.path().join("secrets.yaml"),
    )
    .unwrap()
    .with_team(team);
    (dir, config)
}

fn names(gate: &FirstRun) -> Vec<String> {
    match gate {
        FirstRun::Blocked(items) => items.iter().map(|item| item.name.clone()).collect(),
        other => panic!("expected Blocked, got {other:?}"),
    }
}

#[tokio::test]
async fn quitting_the_team_setup_never_starts_a_session() {
    let _env = lock_env([("LITELLM_API_KEY", None::<&str>)]);
    let (_dir, config) = file_config_with_team();

    let gate = first_run_gate(&config, || async {
        Ok::<SetupEnd, anyhow::Error>(SetupEnd::Abandoned)
    })
    .await
    .unwrap();
    assert_eq!(names(&gate), vec!["LITELLM_API_KEY"]);
    let FirstRun::Blocked(items) = &gate else {
        unreachable!()
    };
    let message = blocked_message(items);
    assert!(
        message.contains("LiteLLM key (LITELLM_API_KEY)")
            && message.contains("kaji configure secret set LITELLM_API_KEY"),
        "{message}"
    );

    let gate = first_run_gate(&config, || async {
        Ok::<SetupEnd, anyhow::Error>(SetupEnd::Started)
    })
    .await
    .unwrap();
    assert_eq!(names(&gate), vec!["LITELLM_API_KEY"]);
}

#[tokio::test]
async fn quitting_a_keyless_team_setup_does_not_start_a_session_either() {
    let _env = lock_env([("KAJI_GITLAB_TOKEN", None::<&str>)]);
    let (_dir, config) = config_with_team(KEYLESS_TEAM_WITH_GITLAB);

    let mut offered = false;
    let gate = first_run_gate(&config, || {
        offered = true;
        async { Ok::<SetupEnd, anyhow::Error>(SetupEnd::Abandoned) }
    })
    .await
    .unwrap();
    assert!(offered, "the GitLab token is offered at first run");
    assert_eq!(gate, FirstRun::Stop);

    let gate = first_run_gate(&config, || async {
        config.set_param("KAJI_MAX_TURNS", 50)?;
        Ok::<SetupEnd, anyhow::Error>(SetupEnd::Started)
    })
    .await
    .unwrap();
    assert_eq!(gate, FirstRun::Continue, "an optional token may be skipped");
}

#[tokio::test]
async fn a_token_the_team_requires_blocks_every_session_until_it_is_set() {
    let _env = lock_env([("KAJI_GITLAB_TOKEN", None::<&str>)]);
    let (_dir, config) = config_with_team(KEYLESS_TEAM_REQUIRING_GITLAB);

    let gate = first_run_gate(&config, || async {
        config.set_param("KAJI_MAX_TURNS", 50)?;
        Ok::<SetupEnd, anyhow::Error>(SetupEnd::Started)
    })
    .await
    .unwrap();
    assert_eq!(names(&gate), vec!["KAJI_GITLAB_TOKEN"]);

    let gate = first_run_gate(&config, || async {
        Ok::<SetupEnd, anyhow::Error>(SetupEnd::Started)
    })
    .await
    .unwrap();
    assert_eq!(
        names(&gate),
        vec!["KAJI_GITLAB_TOKEN"],
        "the file exists now"
    );

    config
        .set_secret("KAJI_GITLAB_TOKEN", &"glpat-fixture".to_string())
        .unwrap();
    let gate = first_run_gate(&config, || async {
        Ok::<SetupEnd, anyhow::Error>(SetupEnd::Started)
    })
    .await
    .unwrap();
    assert_eq!(gate, FirstRun::NotNeeded);
}

#[test]
fn the_summary_tells_required_tokens_from_optional_ones() {
    let _env = lock_shared_env();
    let (_, required) = config_with_team(KEYLESS_TEAM_REQUIRING_GITLAB);
    assert_eq!(
        required_connectors(required.team().unwrap()),
        vec![ConnectorKind::GitLab]
    );
    let (_, optional) = config_with_team(KEYLESS_TEAM_WITH_GITLAB);
    let team = optional.team().unwrap();
    assert!(required_connectors(team).is_empty());

    let preset = TeamPreset::from_team(team);
    let ollama = ("Ollama".to_string(), Vec::new());
    assert_eq!(
        missing_items(&preset, Some(&ollama), &[ConnectorKind::GitLab], &[]),
        vec!["GitLab personal access token (KAJI_GITLAB_TOKEN), optional"]
    );
    assert_eq!(
        missing_items(
            &preset,
            Some(&ollama),
            &[ConnectorKind::GitLab],
            &[ConnectorKind::GitLab]
        ),
        vec!["GitLab personal access token (KAJI_GITLAB_TOKEN)"]
    );
}

#[test]
fn an_optional_token_can_be_skipped_and_a_required_one_cannot() {
    let optional =
        connectors::token_screen(ConnectorKind::GitLab, TokenStatus::NotSet, &|_| None, true);
    assert_eq!(
        optional.labels(),
        vec!["Paste a personal access token", "Skip for now", "← Back"]
    );
    let required =
        connectors::token_screen(ConnectorKind::GitLab, TokenStatus::NotSet, &|_| None, false);
    assert!(!required
        .rows
        .iter()
        .any(|row| row.value == TokenChoice::Skip));
}

#[tokio::test]
async fn the_check_warns_for_an_optional_team_token_and_fails_for_a_required_one() {
    use kaji_cli::commands::configure::check::{run_check, CheckOptions};
    let _env = lock_env([("KAJI_GITLAB_TOKEN", None::<&str>)]);
    let offline = CheckOptions { offline: true };
    let gitlab = |report: kaji_cli::commands::configure::check::CheckReport| {
        report
            .items
            .into_iter()
            .find(|item| item.item == "gitlab")
            .unwrap()
    };

    let (_dir, config) = config_with_team(KEYLESS_TEAM_WITH_GITLAB);
    let item = gitlab(run_check(&config, offline).await);
    assert_eq!(item.status, Status::Warn, "{item:?}");
    assert!(item.fix.unwrap().contains("KAJI_GITLAB_TOKEN"));

    let (_dir, config) = config_with_team(KEYLESS_TEAM_REQUIRING_GITLAB);
    let item = gitlab(run_check(&config, offline).await);
    assert_eq!(item.status, Status::Fail, "{item:?}");
    assert!(
        item.detail.contains("required by the team file"),
        "{item:?}"
    );
}

#[test]
fn a_sandbox_that_cannot_start_says_why_and_what_an_administrator_can_do() {
    use kaji::agents::platform_extensions::developer::sandbox::how_to_turn_off;
    use kaji_cli::commands::configure::check::sandbox_unavailable_item;
    let cause = "bwrap: loopback: Failed RTM_NEWADDR: Operation not permitted";

    let item = sandbox_unavailable_item("linux", cause, true, how_to_turn_off(true, false));
    assert_eq!(item.status, Status::Fail);
    assert!(item.detail.contains(cause), "{item:?}");
    assert!(
        item.detail.contains("every shell command is refused"),
        "{item:?}"
    );
    assert!(
        item.detail
            .contains("kernel.apparmor_restrict_unprivileged_userns = 1"),
        "{item:?}"
    );
    assert!(!item.detail.contains("the command was NOT run"), "{item:?}");
    let fix = item.fix.unwrap();
    for expected in [
        "AppArmor profile",
        "/usr/bin/bwrap",
        "userns",
        "not verified on this host",
        "KAJI_SHELL_SANDBOX: off in the team file",
    ] {
        assert!(fix.contains(expected), "{expected}: {fix}");
    }

    let item = sandbox_unavailable_item(
        "linux",
        "bwrap: No permissions",
        false,
        how_to_turn_off(false, false),
    );
    let fix = item.fix.unwrap();
    assert!(!fix.contains("AppArmor"), "{fix}");
    assert!(
        fix.contains("kaji configure set KAJI_SHELL_SANDBOX off"),
        "{fix}"
    );
}

/// A session on a machine where the sandbox cannot start opens with one line
/// that says so in the doctor's words: the cause and the way out.
/// A broken team file is the thing to fix: the provider check does not send
/// the developer to set a personal provider that the team file would override.
#[test]
fn an_invalid_team_file_is_fixed_before_the_provider() {
    use kaji_cli::commands::configure::check::provider_not_set_item;
    let item = provider_not_set_item(true);
    let fix = item.fix.unwrap();
    assert!(fix.contains("team file"), "{fix}");
    assert!(!fix.contains("KAJI_PROVIDER"), "{fix}");
    assert!(provider_not_set_item(false)
        .fix
        .unwrap()
        .contains("KAJI_PROVIDER"));
}

#[test]
fn a_token_prompt_uses_the_right_article() {
    use kaji_cli::commands::configure::connectors::with_article;
    assert_eq!(with_article("API key"), "an API key");
    assert_eq!(with_article("user token"), "a user token");
    assert_eq!(with_article("URL"), "a URL");
    assert_eq!(with_article("access token"), "an access token");
    assert_eq!(with_article("unscoped token"), "an unscoped token");
    assert_eq!(
        with_article("personal access token"),
        "a personal access token"
    );
}

#[test]
fn a_session_start_notice_uses_the_doctor_wording() {
    use kaji::agents::platform_extensions::developer::sandbox::how_to_turn_off;
    use kaji_cli::commands::configure::check::{
        sandbox_startup_notice_of, sandbox_unavailable_item,
    };
    let cause = "bwrap: setting up uid map: Permission denied";
    let item = sandbox_unavailable_item("linux", cause, true, how_to_turn_off(false, true));
    let notice = sandbox_startup_notice_of(&item);
    assert!(
        notice.starts_with("Shell sandbox: workspace, cannot start on linux"),
        "{notice}"
    );
    for expected in [
        cause,
        "every shell command is refused",
        "AppArmor",
        "Way out:",
        "start kaji with KAJI_SHELL_SANDBOX=off",
    ] {
        assert!(notice.contains(expected), "{expected}: {notice}");
    }
    assert!(!notice.contains('\n'), "{notice}");
}

#[test]
fn the_check_names_an_enabled_extension_the_workspace_sandbox_refuses() {
    let _env = lock_shared_env();
    use kaji_cli::commands::configure::check::sandbox_extensions_item;
    let dir = tempfile::tempdir().unwrap();
    let config_with = |extensions: &str| {
        let path = dir.path().join("config.yaml");
        std::fs::write(&path, extensions).unwrap();
        Config::new_with_file_secrets(path, dir.path().join("secrets.yaml")).unwrap()
    };

    let enabled = config_with(
        "\
extensions:
  computercontroller:
    enabled: true
    type: builtin
    name: computercontroller
    display_name: Computer Controller
    timeout: 300
",
    );
    let item = sandbox_extensions_item(&enabled).expect("an enabled computercontroller is named");
    assert_eq!(item.status, Status::Ok);
    for expected in [
        "computercontroller",
        "automation_script",
        "computer_control",
    ] {
        assert!(item.detail.contains(expected), "{expected}: {item:?}");
    }

    let disabled = config_with(
        "\
extensions:
  computercontroller:
    enabled: false
    type: builtin
    name: computercontroller
    display_name: Computer Controller
    timeout: 300
",
    );
    assert_eq!(sandbox_extensions_item(&disabled), None);
}

#[test]
fn locked_telemetry_and_connector_rows_say_so_before_they_are_opened() {
    let _env = lock_shared_env();
    use kaji_cli::commands::configure::settings::{
        capture_state, telemetry_screen, telemetry_status,
    };
    let (_dir, config) = config_with_team(
        "\
locked:
  otel_instrumentation_genai_capture_message_content: false
  connectors:
    gitlab:
      url: https://gitlab.example.test
",
    );
    let status = telemetry_status(&config, &|_| None);
    assert!(capture_state(&status).contains("locked"), "{status:?}");
    let telemetry = telemetry_screen(&status, 80).labels().join("\n");
    assert!(telemetry.contains("locked"), "{telemetry}");

    let mut hub = hub_fixture();
    hub.telemetry = status;
    let hub_text = hub_screen(&hub, 80).labels().join("\n");
    assert!(hub_text.contains("content locked"), "{hub_text}");

    let statuses = connectors::current_statuses(&config);
    let list = connectors::connectors_screen(&statuses, 80, &[ConnectorKind::GitLab])
        .labels()
        .join("\n");
    let gitlab = list
        .lines()
        .find(|line| line.starts_with("GitLab"))
        .unwrap();
    assert!(gitlab.ends_with("· locked"), "{list}");
}

#[tokio::test]
async fn the_team_first_run_asks_only_the_missing_provider_key() {
    use kaji_cli::commands::configure::team_keys_to_ask;
    let _env = lock_env([
        ("LITELLM_API_KEY", None::<&str>),
        ("LITELLM_CUSTOM_HEADERS", None),
        ("LITELLM_BASE_PATH", None),
    ]);
    let (_dir, config) = file_config_with_team();
    let registry = kaji::providers::providers().await;
    let (metadata, _) = registry
        .iter()
        .find(|(metadata, _)| metadata.name == "litellm")
        .unwrap();
    assert_eq!(
        team_keys_to_ask(&config, metadata, false),
        vec!["LITELLM_API_KEY"]
    );
}

#[test]
fn a_provider_fixed_by_the_team_is_not_offered_to_change_after_a_failure() {
    use kaji_cli::commands::configure::recovery::{
        fixed_provider, recovery_screen, FailureStage, Recovery, SetupErrorKind,
    };
    let screen = fixed_provider(recovery_screen(
        FailureStage::ModelList,
        SetupErrorKind::Authentication,
        false,
        false,
    ));
    assert!(
        !screen.values().contains(&Recovery::ChooseAnotherProvider),
        "{:?}",
        screen.labels()
    );
    assert_ne!(screen.default, Recovery::ChooseAnotherProvider);
}

#[test]
fn kaji_configure_does_not_announce_a_session_it_does_not_start() {
    use kaji_cli::commands::configure::saved_outro;
    let path = "/home/dev/.config/kaji/config.yaml";
    assert!(!saved_outro(path, false).contains("Starting kaji"));
    assert!(saved_outro(path, false).contains("run 'kaji'"));
    assert!(saved_outro(path, true).contains("Starting kaji"));
    let untested = kaji_cli::commands::configure::untested_outro(path);
    assert!(!untested.contains("Starting kaji"), "{untested}");
    assert!(untested.contains("no session starts"), "{untested}");
}

#[test]
fn a_locked_provider_and_model_read_as_plural() {
    let mut status = hub_fixture();
    status.locks = HubLocks {
        team_file: Some("/etc/kaji/team.yaml".to_string()),
        provider: true,
        ..HubLocks::default()
    };
    let reason = hub_lock_reason(&status, HubChoice::Provider).unwrap();
    assert!(
        reason.starts_with("The provider and model are locked"),
        "{reason}"
    );
}
