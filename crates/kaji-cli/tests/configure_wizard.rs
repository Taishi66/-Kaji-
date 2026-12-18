kaji_test_support::isolated_home!();

use std::collections::HashSet;

use kaji::config::{Config, KajiMode};
use kaji_cli::commands::configure::connectors::{
    self, ConnectorDraft, ConnectorKind, ConnectorStatus, InstanceConfig, TokenChoice, TokenStatus,
};
use kaji_cli::commands::configure::recovery::SecretTransaction;
use kaji_cli::commands::configure::rows::{
    provider_screen, render_plain, Detection, ProviderChoice, ProviderInfo, ProviderKind,
    RECOMMENDED_PROVIDERS,
};
use kaji_cli::commands::configure::settings::{
    hub_screen, network_screen, permission_screen, telemetry_status, HubStatus, ModeChoice,
    NetworkChoice, NetworkStatus, TelemetryStatus, CAPTURE_CONTENT_ENV, CAPTURE_CONTENT_KEY,
    OTLP_ENDPOINT_KEY,
};
use kaji_cli::commands::configure::wizard::{
    apply, integrations_screen, wizard_permission_screen, Applied, Draft, Effect, Input,
    IntegrationChoice, Step, Wizard,
};

fn file_config() -> (tempfile::TempDir, Config) {
    let dir = tempfile::tempdir().unwrap();
    let config = Config::new_with_file_secrets(
        dir.path().join("config.yaml"),
        dir.path().join("secrets.yaml"),
    )
    .unwrap();
    (dir, config)
}

fn secrets(config: &Config) -> Vec<String> {
    let mut keys: Vec<String> = config.all_secrets().unwrap().into_keys().collect();
    keys.sort();
    keys
}

fn tested(model: &str) -> Input {
    Input::ModelTested {
        model: model.to_string(),
        effort: None,
    }
}

/// Runs `inputs` from a fresh wizard and returns the final state and the
/// effects of the last input.
fn run(inputs: Vec<Input>) -> (Wizard, Vec<Effect>) {
    let mut state = Wizard::new();
    let mut effects = Vec::new();
    for input in inputs {
        (state, effects) = state.next(input);
    }
    (state, effects)
}

/// The inputs that bring a fresh wizard to `step`.
fn inputs_to(step: Step) -> Vec<Input> {
    let all = vec![
        Input::ProviderChosen("ollama".to_string()),
        tested("qwen3:8b"),
        Input::ModeChosen(KajiMode::SmartApprove),
        Input::IntegrationsDone(Vec::new()),
    ];
    let count = match step {
        Step::Team | Step::Provider => 0,
        Step::Model => 1,
        Step::Permission => 2,
        Step::Integrations => 3,
        Step::Ready => 4,
    };
    all.into_iter().take(count).collect()
}

const STEPS: [Step; 5] = [
    Step::Provider,
    Step::Model,
    Step::Permission,
    Step::Integrations,
    Step::Ready,
];

#[test]
fn the_forward_path_saves_once_then_starts_the_session() {
    let mut inputs = inputs_to(Step::Ready);
    let (before_confirm, effects) = run(inputs.clone());
    assert_eq!(before_confirm.step, Step::Ready);
    assert!(effects.is_empty(), "nothing is written before the summary");

    inputs.push(Input::Confirm);
    let (_, effects) = run(inputs);
    let expected = Draft {
        provider: Some("ollama".to_string()),
        model: Some("qwen3:8b".to_string()),
        tested: true,
        mode: KajiMode::SmartApprove,
        ..Draft::default()
    };
    assert_eq!(effects, vec![Effect::Save(expected), Effect::StartSession]);
}

#[test]
fn every_step_is_numbered_out_of_four() {
    let headings: Vec<String> = STEPS.iter().map(|step| step.heading()).collect();
    assert_eq!(
        headings,
        vec![
            "Step 1 of 4",
            "Step 2 of 4",
            "Step 3 of 4",
            "Step 4 of 4",
            "Ready"
        ]
    );
}

#[test]
fn back_from_each_screen_returns_to_the_previous_one_and_keeps_the_answers() {
    for (step, previous) in [
        (Step::Model, Step::Provider),
        (Step::Permission, Step::Model),
        (Step::Integrations, Step::Permission),
        (Step::Ready, Step::Integrations),
    ] {
        let (at_step, _) = run(inputs_to(step));
        let (back, effects) = at_step.clone().next(Input::Back);
        assert_eq!(back.step, previous, "back from {step:?}");
        assert_eq!(
            back.draft, at_step.draft,
            "answers kept going back from {step:?}"
        );
        assert!(
            effects.is_empty(),
            "going back from {step:?} writes nothing"
        );
    }
}

#[test]
fn back_from_the_integrations_step_keeps_the_connectors_entered_there() {
    let draft = ConnectorDraft {
        kind: ConnectorKind::GitLab,
        instance: InstanceConfig {
            url: Some("https://gitlab.example.com".to_string()),
            ..InstanceConfig::default()
        },
        token: Some("glpat-test".to_string()),
        check: Some("checked".to_string()),
    };
    let mut inputs = inputs_to(Step::Integrations);
    inputs.push(Input::IntegrationsBack(vec![draft.clone()]));
    let (state, effects) = run(inputs);
    assert_eq!(state.step, Step::Permission);
    assert_eq!(state.draft.connectors, vec![draft]);
    assert!(effects.is_empty());
}

#[test]
fn abandoning_any_screen_rolls_back_and_exits() {
    for step in STEPS {
        let (at_step, _) = run(inputs_to(step));
        let (_, effects) = at_step.next(Input::Abandon);
        assert_eq!(effects, vec![Effect::RollBack, Effect::Exit], "{step:?}");
    }
    let (_, effects) = Wizard::new().next(Input::Back);
    assert_eq!(
        effects,
        vec![Effect::RollBack, Effect::Exit],
        "back on the first screen leaves the wizard"
    );
}

#[test]
fn a_failed_key_test_resumes_on_the_key_and_keeps_the_provider() {
    let (at_model, _) = run(inputs_to(Step::Model));
    let (state, effects) = at_model.next(Input::ReEnterKey);
    assert_eq!(state.step, Step::Provider);
    assert!(state.draft.reenter_key);
    assert_eq!(state.draft.provider.as_deref(), Some("ollama"));
    assert!(
        effects.is_empty(),
        "the rejected key is handled by the transaction"
    );

    let (state, effects) = state.next(Input::ProviderChosen("ollama".to_string()));
    assert_eq!(state.step, Step::Model);
    assert!(!state.draft.reenter_key);
    assert!(effects.is_empty());

    let (state, _) = state.next(tested("qwen3:8b"));
    assert_eq!(state.step, Step::Permission);
    assert!(state.draft.tested);
}

#[test]
fn choosing_another_provider_after_a_failed_test_undoes_the_first_attempt() {
    let (at_model, _) = run(inputs_to(Step::Model));
    let (state, effects) = at_model.next(Input::ChooseAnotherProvider);
    assert_eq!(effects, vec![Effect::RollBack]);
    assert_eq!(state.step, Step::Provider);
    assert_eq!(state.draft.provider, None);
}

#[test]
fn switching_provider_after_going_back_drops_the_earlier_model() {
    let mut inputs = inputs_to(Step::Permission);
    inputs.extend([Input::Back, Input::Back]);
    let (state, _) = run(inputs);
    assert_eq!(state.step, Step::Provider);
    let (state, effects) = state.next(Input::ProviderChosen("anthropic".to_string()));
    assert_eq!(effects, vec![Effect::RollBack]);
    assert_eq!(state.draft.model, None);
}

#[test]
fn a_model_kept_after_a_failed_test_is_marked_untested() {
    let (at_model, _) = run(inputs_to(Step::Model));
    let (state, _) = at_model.next(Input::ModelUntested {
        model: "qwen3:8b".to_string(),
        effort: None,
    });
    assert_eq!(state.step, Step::Permission);
    assert!(!state.draft.tested);
}

/// A model kept after its test call failed is saved, but no session starts:
/// its first call would fail the same way, after "kaji is ready".
#[test]
fn confirming_an_untested_model_saves_without_starting_a_session() {
    let mut inputs = inputs_to(Step::Ready);
    inputs[1] = Input::ModelUntested {
        model: "qwen3:8b".to_string(),
        effort: None,
    };
    inputs.push(Input::Confirm);
    let (_, effects) = run(inputs);
    assert!(
        matches!(effects.first(), Some(Effect::Save(draft)) if !draft.tested),
        "{effects:?}"
    );
    assert!(!effects.contains(&Effect::StartSession), "{effects:?}");
}

/// What a live test writes during the provider and model steps.
fn write_like_a_live_test(txn: &mut SecretTransaction<'_>) {
    txn.store("ANTHROPIC_API_KEY", "sk-ant-test").unwrap();
    txn.config()
        .set_param("OLLAMA_HOST", "http://localhost:11434")
        .unwrap();
}

#[test]
fn abandoning_at_any_screen_leaves_no_config_and_no_secret() {
    for step in STEPS {
        let (dir, config) = file_config();
        let mut txn = SecretTransaction::new(&config);
        write_like_a_live_test(&mut txn);
        assert!(config.exists());

        let (at_step, _) = run(inputs_to(step));
        let (_, effects) = at_step.next(Input::Abandon);
        let mut ended = Applied::Continue;
        for effect in &effects {
            ended = apply(&mut txn, effect).unwrap();
        }
        drop(txn);

        assert_eq!(ended, Applied::Abandoned, "{step:?}");
        assert!(
            !dir.path().join("config.yaml").exists(),
            "no config file after abandoning at {step:?}"
        );
        assert!(
            secrets(&config).is_empty(),
            "no secret after abandoning at {step:?}"
        );
    }
}

#[test]
fn abandoning_keeps_a_config_that_existed_before() {
    let (dir, config) = file_config();
    config.set_param("KAJI_MAX_TURNS", 50).unwrap();
    let before = std::fs::read_to_string(dir.path().join("config.yaml")).unwrap();

    let mut txn = SecretTransaction::new(&config);
    write_like_a_live_test(&mut txn);
    let (_, effects) = Wizard::new().next(Input::Abandon);
    for effect in &effects {
        apply(&mut txn, effect).unwrap();
    }

    assert_eq!(
        std::fs::read_to_string(dir.path().join("config.yaml")).unwrap(),
        before
    );
}

#[test]
fn confirming_saves_the_provider_model_mode_and_secrets() {
    let (_dir, config) = file_config();
    let mut txn = SecretTransaction::new(&config);
    write_like_a_live_test(&mut txn);

    let mut inputs = inputs_to(Step::Ready);
    inputs.push(Input::Confirm);
    let (_, effects) = run(inputs);
    let mut ended = Applied::Continue;
    for effect in &effects {
        ended = apply(&mut txn, effect).unwrap();
    }
    assert_eq!(ended, Applied::Started);
    txn.commit();

    assert_eq!(config.get_kaji_provider().unwrap(), "ollama");
    assert_eq!(config.get_kaji_model().unwrap(), "qwen3:8b");
    assert_eq!(
        config
            .get_param_from_files::<KajiMode>("KAJI_MODE")
            .unwrap(),
        KajiMode::SmartApprove
    );
    assert_eq!(secrets(&config), vec!["ANTHROPIC_API_KEY"]);
}

#[test]
fn the_global_default_mode_is_unchanged() {
    assert_eq!(KajiMode::default(), KajiMode::Auto);
}

#[test]
fn wizard_permission_screen_at_80_columns() {
    assert_eq!(
        render_plain(&wizard_permission_screen(KajiMode::SmartApprove, 80)),
        "\
◆  Step 3 of 4 · How much should kaji ask before acting?
│  ● Smart approve  recommended  asks before every write and command
│  ○ Approve                     asks before every tool call, reads too
│  ○ Auto                        writes and runs commands without asking
│  ○ Chat                        answers only, uses no tools
│  ○ ← Back
└"
    );
}

#[test]
fn wizard_permission_screen_at_60_columns() {
    let rendered = render_plain(&wizard_permission_screen(KajiMode::SmartApprove, 60));
    assert_eq!(
        rendered,
        "\
◆  Step 3 of 4 · How much should kaji ask before acting?
│  ● Smart approve  recommended  asks before any change
│  ○ Approve                     asks before any tool
│  ○ Auto                        never asks
│  ○ Chat                        no tools
│  ○ ← Back
└"
    );
    assert!(rendered.lines().all(|line| line.chars().count() <= 60));
}

#[test]
fn going_back_to_the_permission_screen_keeps_the_earlier_choice() {
    let screen = wizard_permission_screen(KajiMode::Chat, 80);
    assert_eq!(screen.default, ModeChoice::Mode(KajiMode::Chat));
}

#[test]
fn the_settings_permission_screen_marks_the_mode_in_use() {
    let screen = permission_screen(Some(KajiMode::Auto), 80);
    assert_eq!(screen.default, ModeChoice::Mode(KajiMode::Auto));
    let labels = screen.labels();
    assert!(labels[0].starts_with("Smart approve  recommended"));
    assert!(labels[2].starts_with("Auto           in use"));
}

fn hub_fixture() -> HubStatus {
    HubStatus {
        provider: Some("anthropic".to_string()),
        provider_name: None,
        model: Some("claude-sonnet-4-5".to_string()),
        mode: KajiMode::SmartApprove,
        mode_saved: true,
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
        locks: Default::default(),
    }
}

#[test]
fn settings_hub_top_level_at_80_columns() {
    assert_eq!(
        render_plain(&hub_screen(&hub_fixture(), 80)),
        "\
◆  kaji settings
│  ● Provider & model     anthropic · claude-sonnet-4-5
│  ○ Permission mode      Smart approve
│  ○ Connectors           1 of 4 set
│  ○ Telemetry            OTLP off · no content
│  ○ Network (custom CA)  system certificates only
│  ○ Extensions           3 of 5 enabled
│  ○ Custom providers     none
│  ○ More settings        tool output, max turns, secrets
│  ○ Done
└"
    );
}

#[test]
fn settings_hub_fits_60_columns() {
    let rendered = render_plain(&hub_screen(&hub_fixture(), 60));
    assert!(rendered.lines().all(|line| line.chars().count() <= 60));
    assert!(
        !rendered.contains('…'),
        "nothing is cut at 60 columns:\n{rendered}"
    );
}

#[test]
fn the_hub_says_when_the_permission_mode_is_the_default() {
    let mut status = hub_fixture();
    status.mode = KajiMode::Auto;
    status.mode_saved = false;
    assert!(hub_screen(&status, 80).labels()[1].ends_with("Auto (default)"));
}

fn connector_fixture() -> Vec<ConnectorStatus> {
    let configured = |url: &str| InstanceConfig {
        url: Some(url.to_string()),
        ..InstanceConfig::default()
    };
    vec![
        ConnectorStatus {
            kind: ConnectorKind::GitLab,
            instance: configured("https://gitlab.example.com"),
            token: TokenStatus::Saved,
        },
        ConnectorStatus {
            kind: ConnectorKind::Redmine,
            instance: InstanceConfig::default(),
            token: TokenStatus::NotSet,
        },
        ConnectorStatus {
            kind: ConnectorKind::SonarQube,
            instance: configured("https://sonar.example.com"),
            token: TokenStatus::Environment,
        },
        ConnectorStatus {
            kind: ConnectorKind::Okd,
            instance: InstanceConfig::default(),
            token: TokenStatus::NotSet,
        },
    ]
}

#[test]
fn connectors_screen_at_80_columns() {
    let rendered = render_plain(&connectors::connectors_screen(
        &connector_fixture(),
        80,
        &[],
    ));
    assert_eq!(
        rendered,
        "\
◆  Connectors: servers kaji can read for you
│  ● GitLab     gitlab.example.com · token set
│  ○ Redmine    not set
│  ○ SonarQube  sonar.example.com · token set (environment)
│  ○ OKD        not set
│  ○ ← Back
└"
    );
    assert_eq!(
        rendered,
        render_plain(&connectors::connectors_screen(
            &connector_fixture(),
            60,
            &[]
        ))
    );
}

#[test]
fn the_integrations_step_continues_by_default_and_shows_entered_connectors() {
    let statuses = connector_fixture();
    let fresh = integrations_screen(&statuses, &[], 80);
    assert_eq!(fresh.default, IntegrationChoice::Continue);
    assert!(fresh.prompt.starts_with("Step 4 of 4 · "));
    assert_eq!(fresh.labels()[0], "Continue without integrations");
    assert_eq!(*fresh.labels().last().unwrap(), "← Back");

    let entered = ConnectorDraft {
        kind: ConnectorKind::Redmine,
        instance: InstanceConfig {
            url: Some("https://redmine.example.com".to_string()),
            ..InstanceConfig::default()
        },
        token: Some("redmine-secret".to_string()),
        check: Some("checked".to_string()),
    };
    let screen = integrations_screen(&statuses, &[entered], 80);
    let labels = screen.labels().join("\n");
    assert!(labels.contains("Connect Redmine    redmine.example.com · token set · checked"));
    assert!(!labels.contains("redmine-secret"));
    assert!(!format!("{:?}", screen).contains("redmine-secret"));
}

#[test]
fn a_token_in_the_shell_is_offered_first_without_showing_it() {
    let env = |name: &str| (name == "GITLAB_TOKEN").then(|| "glpat-from-shell".to_string());
    let screen = connectors::token_screen(ConnectorKind::GitLab, TokenStatus::Saved, &env, false);
    assert_eq!(
        screen.default,
        TokenChoice::Import("GITLAB_TOKEN".to_string())
    );
    assert_eq!(
        screen.labels(),
        vec![
            "Use the value of GITLAB_TOKEN from your environment",
            "Keep the current personal access token",
            "Paste a personal access token",
            "← Back"
        ]
    );
    assert!(!format!("{screen:?}").contains("glpat-from-shell"));
}

#[test]
fn without_a_shell_token_pasting_is_the_default() {
    let screen =
        connectors::token_screen(ConnectorKind::Okd, TokenStatus::NotSet, &|_| None, false);
    assert_eq!(screen.default, TokenChoice::Paste);
}

#[test]
fn token_status_reads_the_environment_before_the_store() {
    let stored: HashSet<String> = ["KAJI_REDMINE_API_KEY".to_string()].into();
    let env = |name: &str| (name == "KAJI_GITLAB_TOKEN").then(|| "x".to_string());
    assert_eq!(
        connectors::token_status(ConnectorKind::GitLab, &env, &stored),
        TokenStatus::Environment
    );
    assert_eq!(
        connectors::token_status(ConnectorKind::Redmine, &env, &stored),
        TokenStatus::Saved
    );
    assert_eq!(
        connectors::token_status(ConnectorKind::Okd, &env, &stored),
        TokenStatus::NotSet
    );
}

#[test]
fn a_draft_never_prints_its_token() {
    let draft = ConnectorDraft {
        kind: ConnectorKind::GitLab,
        instance: InstanceConfig::default(),
        token: Some("glpat-secret".to_string()),
        check: None,
    };
    assert!(!format!("{draft:?}").contains("glpat-secret"));
}

#[test]
fn a_back_row_keeps_the_scroll_note_right() {
    let providers: Vec<ProviderInfo> = RECOMMENDED_PROVIDERS
        .iter()
        .map(|id| ProviderInfo::new(id, id, ProviderKind::ApiKey))
        .collect();
    let screen = provider_screen(&providers, &Detection::default(), 80, 5);
    let total = screen.rows.len();
    assert!(screen.max_rows.is_some());
    let with_back = screen.with_back(ProviderChoice::Back, 5);
    assert!(with_back
        .prompt
        .ends_with(&format!("(5 of {} shown, scroll with ↓)", total + 1)));
    assert_eq!(with_back.prompt.matches("shown").count(), 1);
}

#[cfg(feature = "connectors")]
mod connector_settings {
    use super::*;
    use serde_json::Value;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;

    /// Answers one request on loopback with `status` and `body`, and hands the
    /// raw request back.
    fn serve_once(status: &'static str, body: &'static str) -> (String, mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut request = [0u8; 4096];
                let read = stream.read(&mut request).unwrap_or(0);
                let _ = sender.send(String::from_utf8_lossy(&request[..read]).into_owned());
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        (format!("http://{address}"), receiver)
    }

    fn at(url: String) -> InstanceConfig {
        InstanceConfig {
            url: Some(url),
            ..InstanceConfig::default()
        }
    }

    #[tokio::test]
    async fn gitlab_check_reads_the_current_user_with_one_get() {
        let (url, request) = serve_once("200 OK", r#"{"id":7,"username":"alice"}"#);
        let outcome = connectors::check(ConnectorKind::GitLab, &at(url), "glpat-test", None).await;
        assert_eq!(
            outcome,
            connectors::CheckOutcome::SignedIn("signed in as alice".to_string())
        );
        assert_eq!(
            outcome.line(ConnectorKind::GitLab),
            "✓ GitLab answered: signed in as alice"
        );
        let request = request.recv().unwrap().to_lowercase();
        assert!(
            request.starts_with("get /api/v4/user http/1.1"),
            "{request}"
        );
        assert!(request.contains("private-token: glpat-test"));
    }

    #[tokio::test]
    async fn redmine_sonarqube_and_okd_checks_read_who_the_token_is() {
        let (url, request) = serve_once("200 OK", r#"{"user":{"id":3,"login":"bob"}}"#);
        let outcome = connectors::check(ConnectorKind::Redmine, &at(url), "key", None).await;
        assert_eq!(
            outcome,
            connectors::CheckOutcome::SignedIn("signed in as bob".to_string())
        );
        assert!(request
            .recv()
            .unwrap()
            .starts_with("GET /users/current.json "));

        let (url, request) = serve_once("200 OK", r#"{"valid":true}"#);
        let outcome = connectors::check(ConnectorKind::SonarQube, &at(url), "squ_x", None).await;
        assert_eq!(
            outcome,
            connectors::CheckOutcome::SignedIn("token accepted".to_string())
        );
        assert!(request
            .recv()
            .unwrap()
            .starts_with("GET /api/authentication/validate "));

        let (url, request) = serve_once("200 OK", r#"{"metadata":{"name":"carol"}}"#);
        let outcome = connectors::check(ConnectorKind::Okd, &at(url), "sha256~x", None).await;
        assert_eq!(
            outcome,
            connectors::CheckOutcome::SignedIn("signed in as carol".to_string())
        );
        assert!(request
            .recv()
            .unwrap()
            .starts_with("GET /apis/user.openshift.io/v1/users/"));
    }

    #[tokio::test]
    async fn a_rejected_token_fails_without_echoing_it() {
        let (url, _request) = serve_once("401 Unauthorized", r#"{"message":"401 Unauthorized"}"#);
        let outcome = connectors::check(ConnectorKind::GitLab, &at(url), "glpat-wrong", None).await;
        let line = outcome.line(ConnectorKind::GitLab);
        assert!(!outcome.passed());
        assert!(line.starts_with("✗ GitLab: "), "{line}");
        assert!(line.contains("401"));
        assert!(!line.contains("glpat-wrong"));
    }

    #[tokio::test]
    async fn sonarqube_saying_invalid_is_a_failure() {
        let (url, _request) = serve_once("200 OK", r#"{"valid":false}"#);
        let outcome = connectors::check(ConnectorKind::SonarQube, &at(url), "squ_x", None).await;
        assert_eq!(
            outcome,
            connectors::CheckOutcome::Failed("the token was not accepted".to_string())
        );
    }

    #[test]
    fn plain_http_is_refused_except_on_loopback() {
        let error =
            connectors::validate_address(ConnectorKind::GitLab, "http://gitlab.example.com")
                .unwrap_err()
                .to_string();
        assert!(error.contains("https"), "{error}");
        assert_eq!(
            connectors::validate_address(ConnectorKind::GitLab, "http://127.0.0.1:8080/").unwrap(),
            "http://127.0.0.1:8080"
        );
        assert_eq!(
            connectors::validate_address(ConnectorKind::Redmine, " https://redmine.example.com/ ")
                .unwrap(),
            "https://redmine.example.com"
        );
    }

    #[test]
    fn saving_a_connector_writes_only_the_keys_the_connector_reads() {
        let (_dir, config) = file_config();
        let draft = ConnectorDraft {
            kind: ConnectorKind::Okd,
            instance: InstanceConfig {
                url: Some("https://api.okd.example.com:6443".to_string()),
                ca_cert_path: Some("/etc/ssl/company.pem".to_string()),
                namespaces: vec!["team-dev".to_string()],
            },
            token: Some("sha256~token".to_string()),
            check: Some("checked".to_string()),
        };
        let mut txn = SecretTransaction::new(&config);
        connectors::save(&mut txn, &draft).unwrap();
        txn.commit();

        let section = config.get_param_from_files::<Value>("connectors").unwrap();
        assert_eq!(
            section,
            serde_json::json!({"okd": {
                "url": "https://api.okd.example.com:6443",
                "ca_cert_path": "/etc/ssl/company.pem",
                "namespaces": ["team-dev"]
            }})
        );
        assert_eq!(secrets(&config), vec!["KAJI_OKD_TOKEN"]);
        let settings = kaji::agents::platform_extensions::connectors::load_settings(&config)
            .expect("the connector reads what was written");
        assert!(settings.okd.is_some());
    }

    #[test]
    fn a_section_with_an_unknown_key_is_not_made_worse() {
        let mut section = serde_json::Map::new();
        section.insert(
            "gitlab".to_string(),
            serde_json::json!({"url": "https://gitlab.example.com", "token": "inline"}),
        );
        let draft = ConnectorDraft {
            kind: ConnectorKind::Redmine,
            instance: InstanceConfig {
                url: Some("https://redmine.example.com".to_string()),
                ..InstanceConfig::default()
            },
            token: None,
            check: None,
        };
        let error = connectors::section_with(section, &draft)
            .unwrap_err()
            .to_string();
        assert!(error.contains("config.yaml"), "{error}");
    }

    #[test]
    fn removing_a_connector_drops_its_address_and_token() {
        let (_dir, config) = file_config();
        let mut txn = SecretTransaction::new(&config);
        for (kind, url) in [
            (ConnectorKind::GitLab, "https://gitlab.example.com"),
            (ConnectorKind::Redmine, "https://redmine.example.com"),
        ] {
            let draft = ConnectorDraft {
                kind,
                instance: InstanceConfig {
                    url: Some(url.to_string()),
                    ..InstanceConfig::default()
                },
                token: Some("t".to_string()),
                check: None,
            };
            connectors::save(&mut txn, &draft).unwrap();
        }
        txn.commit();

        connectors::remove(&config, ConnectorKind::GitLab).unwrap();
        let statuses = connectors::statuses(
            &connectors::read_section(&config),
            &|_| None,
            &config.all_secrets().unwrap().into_keys().collect(),
        );
        assert!(!statuses[0].instance.is_configured());
        assert_eq!(statuses[0].token, TokenStatus::NotSet);
        assert!(statuses[1].instance.is_configured());
        assert_eq!(statuses[1].token, TokenStatus::Saved);
    }

    #[test]
    fn connectors_entered_in_the_wizard_are_saved_on_confirmation_only() {
        let (dir, config) = file_config();
        let draft = ConnectorDraft {
            kind: ConnectorKind::GitLab,
            instance: InstanceConfig {
                url: Some("https://gitlab.example.com".to_string()),
                ..InstanceConfig::default()
            },
            token: Some("glpat-test".to_string()),
            check: Some("checked".to_string()),
        };
        let mut inputs = inputs_to(Step::Integrations);
        inputs.push(Input::IntegrationsDone(vec![draft]));

        let mut txn = SecretTransaction::new(&config);
        let (_, effects) = run(inputs.clone());
        assert!(effects.is_empty());
        assert!(!dir.path().join("config.yaml").exists());

        inputs.push(Input::Confirm);
        let (_, effects) = run(inputs);
        for effect in &effects {
            apply(&mut txn, effect).unwrap();
        }
        txn.commit();
        assert_eq!(
            connectors::read_section(&config)["gitlab"]["url"],
            "https://gitlab.example.com"
        );
        assert_eq!(secrets(&config), vec!["KAJI_GITLAB_TOKEN"]);
    }
}

#[test]
fn telemetry_settings_come_from_the_file_unless_the_environment_sets_them() {
    let (_dir, config) = file_config();
    config
        .set_param(OTLP_ENDPOINT_KEY, "http://collector.internal:4318")
        .unwrap();
    config.set_param(CAPTURE_CONTENT_KEY, true).unwrap();

    let from_file = telemetry_status(&config, &|_| None);
    assert_eq!(
        from_file.endpoint.as_deref(),
        Some("http://collector.internal:4318")
    );
    assert!(!from_file.endpoint_from_env);
    assert!(from_file.capture);

    let env = |name: &str| match name {
        "OTEL_EXPORTER_OTLP_ENDPOINT" => Some("http://localhost:4318".to_string()),
        "OTEL_INSTRUMENTATION_GENAI_CAPTURE_MESSAGE_CONTENT" => Some("false".to_string()),
        _ => None,
    };
    let from_env = telemetry_status(&config, &env);
    assert_eq!(from_env.endpoint.as_deref(), Some("http://localhost:4318"));
    assert!(from_env.endpoint_from_env);
    assert!(!from_env.capture);
    assert!(from_env.capture_from_env);
}

/// The hub shows the switch as the exporter will read it: a variable that is
/// set decides, whatever its value, and the saved choice only applies without it.
#[test]
fn the_hub_reads_the_content_switch_as_the_exporter_does() {
    let (_dir, config) = file_config();
    config.set_param(CAPTURE_CONTENT_KEY, true).unwrap();
    for value in ["", " true", "false", "TRUE"] {
        let env = |name: &str| (name == CAPTURE_CONTENT_ENV).then(|| value.to_string());
        let status = telemetry_status(&config, &env);
        assert!(status.capture_from_env, "{value:?}");
        assert_eq!(
            status.capture,
            kaji::telemetry_policy::capture_enabled_by(value),
            "{value:?}"
        );
    }
    assert_eq!(
        CAPTURE_CONTENT_ENV,
        kaji::telemetry_policy::CAPTURE_MESSAGE_CONTENT_ENV
    );
}

#[test]
fn a_saved_content_switch_reaches_the_exporter_only_when_the_variable_is_absent() {
    let (_dir, config) = file_config();
    config.set_param(CAPTURE_CONTENT_KEY, true).unwrap();
    let process_env = |name: &str| std::env::var(name).ok();

    for (variable, exported) in [(None, true), (Some("false"), false), (Some(""), false)] {
        let _env = env_lock::lock_env([(CAPTURE_CONTENT_ENV, variable)]);
        kaji::telemetry_policy::apply_config(&config);
        assert_eq!(
            kaji::telemetry_policy::capture_message_content(),
            exported,
            "{variable:?}"
        );
        assert_eq!(
            telemetry_status(&config, &process_env).capture,
            exported,
            "{variable:?}"
        );
    }
}

#[test]
fn content_capture_is_off_by_default() {
    let (_dir, config) = file_config();
    let status = telemetry_status(&config, &|_| None);
    assert!(!status.capture);
    assert_eq!(status.endpoint, None);
}

#[test]
fn the_network_screen_lists_ca_bundles_found_on_this_machine() {
    let status = NetworkStatus {
        ca_cert: None,
        from_env: false,
    };
    let exists = |path: &std::path::Path| path == std::path::Path::new("/etc/ssl/cert.pem");
    let screen = network_screen(&status, &exists, 80);
    assert_eq!(screen.default, NetworkChoice::SystemOnly);
    assert_eq!(
        screen.values(),
        vec![
            NetworkChoice::SystemOnly,
            NetworkChoice::Use("/etc/ssl/cert.pem".to_string()),
            NetworkChoice::Manual,
            NetworkChoice::Back,
        ]
    );
}

#[test]
fn the_network_screen_keeps_the_current_ca_first() {
    let status = NetworkStatus {
        ca_cert: Some("/opt/company/ca.pem".to_string()),
        from_env: false,
    };
    let screen = network_screen(&status, &|_| false, 80);
    assert_eq!(
        screen.default,
        NetworkChoice::Use("/opt/company/ca.pem".to_string())
    );
}
