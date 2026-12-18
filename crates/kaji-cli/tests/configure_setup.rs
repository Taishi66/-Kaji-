kaji_test_support::isolated_home!();

use std::collections::{BTreeMap, HashSet};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::time::Duration;

use kaji::config::Config;
use kaji::providers::base::ConfigKey;
use kaji_cli::commands::configure::detect::{
    cli_readiness, find_binary, key_readiness, models_url, probe_ollama,
};
use kaji_cli::commands::configure::recovery::{
    classify_setup_error, recovery_screen, FailureStage, Recovery, SecretTransaction,
    SetupErrorKind,
};
use kaji_cli::commands::configure::rows::{
    label_width, model_list_screen, model_screen, model_vendors_screen, provider_group_screen,
    provider_groups_screen, provider_screen, render_plain, value_screen, Detection, ModelCatalog,
    ModelChoice, ModelFacts, ProviderChoice, ProviderGroup, ProviderInfo, ProviderKind, Readiness,
    Suggestion, ValueChoice, MANUAL_MODEL_LABEL, RECOMMENDED_PROVIDERS,
};
use kaji_cli::commands::configure::wizard::{ready_screen, Effect, Input, Wizard};
use kaji_cli::commands::configure::{
    asks_advanced_settings, first_run_gate, key_suggestions, load_inventory, saved_outro,
    setup_complete, takes_running_address, FirstRun, SetupEnd,
};
use kaji_cli::commands::doctor::{not_set_up_report, SetupFacts};

const VISIBLE: usize = 16;

fn fixture_providers() -> Vec<ProviderInfo> {
    let mut claude_code = ProviderInfo::new("claude-code", "Claude Code CLI", ProviderKind::Cli);
    claude_code.deprecated = true;
    let mut pi = ProviderInfo::new("pi-acp", "Pi", ProviderKind::Cli);
    pi.hidden_unless_detected = true;
    let mut anthropic = ProviderInfo::new("anthropic", "Anthropic", ProviderKind::ApiKey);
    anthropic.preferred = true;
    vec![
        ProviderInfo::new("groq", "Groq", ProviderKind::ApiKey),
        anthropic,
        ProviderInfo::new("openai", "OpenAI", ProviderKind::ApiKey),
        ProviderInfo::new("ollama", "Ollama", ProviderKind::Local),
        ProviderInfo::new("lmstudio", "LM Studio", ProviderKind::Local),
        ProviderInfo::new("github_copilot", "GitHub Copilot", ProviderKind::SignIn),
        ProviderInfo::new("azure_openai", "Azure OpenAI", ProviderKind::Company),
        ProviderInfo::new("litellm", "LiteLLM", ProviderKind::Company),
        ProviderInfo::new("openrouter", "OpenRouter", ProviderKind::Router),
        ProviderInfo::new("claude-acp", "Claude Code", ProviderKind::Cli),
        claude_code,
        pi,
    ]
}

fn detection(found: &[(&str, Readiness)]) -> Detection {
    Detection {
        providers: found
            .iter()
            .map(|(id, readiness)| (id.to_string(), readiness.clone()))
            .collect::<BTreeMap<_, _>>(),
        current_provider: None,
    }
}

fn ollama_running() -> Readiness {
    Readiness::Running {
        address: "localhost:11434".to_string(),
        models: 3,
    }
}

fn provider_ids(choices: &[ProviderChoice]) -> Vec<String> {
    choices
        .iter()
        .map(|choice| match choice {
            ProviderChoice::Provider(id) => id.clone(),
            other => format!("{other:?}"),
        })
        .collect()
}

/// Serves one HTTP response with `body` on a loopback port and returns its base URL.
fn serve_once(body: &'static str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut request = [0u8; 2048];
            let _ = stream.read(&mut request);
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });
    format!("http://{address}")
}

const OLLAMA_TAGS: &str =
    r#"{"models":[{"name":"qwen3-coder:30b"},{"name":"qwen3:8b"},{"name":"llama3.2:3b"}]}"#;

#[test]
fn fresh_machine_opens_on_the_recommended_block_with_anthropic_selected() {
    let screen = provider_screen(&fixture_providers(), &Detection::default(), 80, VISIBLE);

    assert_eq!(
        render_plain(&screen),
        "\
◆  Which model provider should kaji use?
│  ○ Ollama                   local     not detected
│  ● Anthropic                API key   needs an API key
│  ○ OpenAI                   API key   needs an API key
│  ○ GitHub Copilot           sign-in   browser sign-in
│  ○ Azure OpenAI             company   endpoint + key
│  ○ LiteLLM                  company   endpoint + key
│  ○ OpenRouter               router    one key, many vendors
│  ○ Show all 11 providers…
│  ○ Add an OpenAI-compatible endpoint…
└"
    );
    assert_eq!(
        screen.default,
        ProviderChoice::Provider("anthropic".to_string())
    );
    assert_eq!(screen.max_rows, None);
}

#[test]
fn an_api_key_in_the_environment_puts_its_provider_first_and_selected() {
    let found = detection(&[(
        "openai",
        Readiness::KeyInEnvironment {
            variable: "OPENAI_API_KEY".to_string(),
        },
    )]);
    let screen = provider_screen(&fixture_providers(), &found, 80, VISIBLE);

    assert_eq!(
        screen.default,
        ProviderChoice::Provider("openai".to_string())
    );
    assert_eq!(
        screen.rows[0].label,
        "OpenAI                   API key   ✓ OPENAI_API_KEY found in environment"
    );
    let ids = provider_ids(&screen.values());
    assert_eq!(
        ids.iter().filter(|id| id.as_str() == "openai").count(),
        1,
        "a ready provider is not repeated in the recommended block"
    );
}

#[tokio::test]
async fn ollama_answering_on_loopback_is_detected_with_its_models() {
    let base = serve_once(OLLAMA_TAGS);

    let models = probe_ollama(&base, Duration::from_millis(500)).await;

    assert_eq!(
        models,
        Some(vec![
            "qwen3-coder:30b".to_string(),
            "qwen3:8b".to_string(),
            "llama3.2:3b".to_string()
        ])
    );
}

#[tokio::test]
async fn nothing_listening_ends_the_probe_quickly() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);

    let started = std::time::Instant::now();
    assert_eq!(probe_ollama(&base, Duration::from_millis(300)).await, None);
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[test]
fn fresh_machine_with_ollama_running_at_80_columns() {
    let found = detection(&[("ollama", ollama_running())]);
    let screen = provider_screen(&fixture_providers(), &found, 80, VISIBLE);

    assert_eq!(
        render_plain(&screen),
        "\
◆  Which model provider should kaji use?
│  ● Ollama                   local     ✓ running on localhost:11434 · 3 models
│  ○ Anthropic                API key   needs an API key
│  ○ OpenAI                   API key   needs an API key
│  ○ GitHub Copilot           sign-in   browser sign-in
│  ○ Azure OpenAI             company   endpoint + key
│  ○ LiteLLM                  company   endpoint + key
│  ○ OpenRouter               router    one key, many vendors
│  ○ Show all 11 providers…
│  ○ Add an OpenAI-compatible endpoint…
└"
    );
}

#[test]
fn fresh_machine_with_ollama_running_at_60_columns() {
    let found = detection(&[("ollama", ollama_running())]);
    let screen = provider_screen(&fixture_providers(), &found, 60, VISIBLE);

    assert_eq!(
        render_plain(&screen),
        "\
◆  Which model provider should kaji use?
│  ● Ollama               ✓ running · 3 models
│  ○ Anthropic            needs an API key
│  ○ OpenAI               needs an API key
│  ○ GitHub Copilot       browser sign-in
│  ○ Azure OpenAI         endpoint + key
│  ○ LiteLLM              endpoint + key
│  ○ OpenRouter           one key, many vendors
│  ○ Show all 11 providers…
│  ○ Add an OpenAI-compatible endpoint…
└"
    );
}

fn ollama_catalog() -> ModelCatalog {
    ModelCatalog {
        default_model: "qwen3".to_string(),
        fast_model: None,
        known_models: vec!["qwen3-coder:30b".to_string()],
        current_model: None,
        local: true,
        models: vec![
            ModelFacts {
                id: "qwen3-coder:30b".to_string(),
                context: Some(262_144),
                price: None,
                tools: Some(true),
            },
            ModelFacts {
                id: "qwen3:8b".to_string(),
                context: Some(40_960),
                price: None,
                tools: Some(true),
            },
            ModelFacts::bare("llama3.2:3b"),
        ],
    }
}

#[test]
fn ollama_models_at_80_columns() {
    let screen = model_screen(&ollama_catalog(), 80, VISIBLE);

    assert_eq!(
        render_plain(&screen),
        "\
◆  Which model?
│  ● qwen3-coder:30b             recommended 262k ctx local            tools ✓
│  ○ qwen3:8b                                41k ctx  local            tools ✓
│  ○ llama3.2:3b                             ctx n/a  local            tool n/a
│  ○ Enter a model id manually
└"
    );
}

fn cloud_catalog(count: usize) -> ModelCatalog {
    let vendors = ["anthropic", "openai", "google"];
    let models = (0..count)
        .map(|index| ModelFacts {
            id: format!("{}/model-{index}", vendors[index % vendors.len()]),
            context: Some(200_000),
            price: Some((3.0, 15.0)),
            tools: Some(true),
        })
        .collect();
    ModelCatalog {
        default_model: "openai/model-1".to_string(),
        fast_model: Some("google/model-2".to_string()),
        known_models: vec!["anthropic/model-0".to_string()],
        current_model: None,
        local: false,
        models,
    }
}

#[test]
fn a_large_catalogue_opens_on_recommended_models_never_on_a_search_row() {
    let catalog = cloud_catalog(30);
    let screen = model_screen(&catalog, 80, VISIBLE);
    let values = screen.values();

    assert_eq!(
        screen.default,
        ModelChoice::Model("openai/model-1".to_string())
    );
    assert_eq!(screen.default_index(), 0);
    assert_eq!(
        &values[..3],
        &[
            ModelChoice::Model("openai/model-1".to_string()),
            ModelChoice::Model("google/model-2".to_string()),
            ModelChoice::Model("anthropic/model-0".to_string()),
        ]
    );
    assert_eq!(values[values.len() - 2], ModelChoice::ShowAll);
    assert_eq!(values.last(), Some(&ModelChoice::Manual));
    assert_eq!(screen.rows.last().unwrap().label, MANUAL_MODEL_LABEL);
    assert_eq!(screen.rows[values.len() - 2].label, "Show all 30 models…");
    assert_eq!(
        screen.rows[0].label,
        "openai/model-1              recommended 200k ctx $3/$15 per M     tools ✓"
    );
}

#[test]
fn show_all_groups_a_large_catalogue_by_vendor_and_says_when_it_scrolls() {
    let catalog = cloud_catalog(30);

    let vendors = model_vendors_screen(&catalog, VISIBLE);
    assert_eq!(
        vendors.labels(),
        vec![
            "anthropic (10 models)",
            "google (10 models)",
            "openai (10 models)",
            "Back",
            MANUAL_MODEL_LABEL
        ]
    );

    let everything = model_list_screen(&catalog, None, 80, 8);
    assert_eq!(everything.max_rows, Some(8));
    assert!(everything
        .prompt
        .ends_with("(8 of 32 shown, scroll with ↓)"));
    assert!(everything.default_index() < 8);
}

#[test]
fn labels_fit_60_and_80_column_terminals() {
    let mut catalog = cloud_catalog(12);
    catalog.models.push(ModelFacts {
        id: "a-vendor/an-extremely-long-model-identifier-that-goes-on-and-on".to_string(),
        context: Some(1_048_576),
        price: Some((0.15, 0.6)),
        tools: Some(false),
    });
    let found = detection(&[
        ("ollama", ollama_running()),
        (
            "azure_openai",
            Readiness::KeyInEnvironment {
                variable: "AZURE_OPENAI_API_KEY_WITH_A_LONG_NAME".to_string(),
            },
        ),
        (
            "claude-acp",
            Readiness::AdapterMissing {
                binary: "claude".to_string(),
            },
        ),
    ]);

    for columns in [60, 80] {
        let limit = label_width(columns);
        let providers = fixture_providers();
        let mut labels: Vec<String> = provider_screen(&providers, &found, columns, VISIBLE)
            .labels()
            .into_iter()
            .map(str::to_string)
            .collect();
        for group in ProviderGroup::ALL {
            labels.extend(
                provider_group_screen(group, &providers, &found, columns, VISIBLE)
                    .labels()
                    .into_iter()
                    .map(str::to_string),
            );
        }
        labels.extend(
            model_list_screen(&catalog, None, columns, VISIBLE)
                .labels()
                .into_iter()
                .map(str::to_string),
        );
        for label in labels {
            assert!(
                label.chars().count() <= limit,
                "{columns} columns: {label:?} is wider than {limit}"
            );
        }
    }
}

#[test]
fn show_all_lists_groups_then_members_with_detected_ones_first() {
    let found = detection(&[("lmstudio", ollama_running())]);
    let providers = fixture_providers();

    let groups = provider_groups_screen(&providers, &found, VISIBLE);
    assert_eq!(
        groups.labels(),
        vec![
            "Local models (2)",
            "Subscriptions and coding CLIs (2)",
            "Cloud APIs with an API key (3)",
            "Company and cloud platforms (2)",
            "Routers and gateways (1)",
            "Deprecated (1)",
            "Back to the short list"
        ]
    );

    let local = provider_group_screen(ProviderGroup::Local, &providers, &found, 80, VISIBLE);
    assert_eq!(
        provider_ids(&local.values()),
        vec!["lmstudio", "ollama", "Back"]
    );
}

#[test]
fn a_provider_shown_only_when_installed_appears_once_detected() {
    let providers = fixture_providers();
    let hidden = provider_screen(&providers, &Detection::default(), 80, VISIBLE);
    assert!(!provider_ids(&hidden.values()).contains(&"pi-acp".to_string()));

    let found = detection(&[(
        "pi-acp",
        Readiness::Installed {
            binary: "pi-acp".to_string(),
        },
    )]);
    let shown = provider_screen(&providers, &found, 80, VISIBLE);
    assert_eq!(provider_ids(&shown.values())[0], "pi-acp");
}

#[test]
fn the_configured_provider_stays_on_top_and_selected() {
    let mut found = detection(&[("ollama", ollama_running())]);
    found.current_provider = Some("openrouter".to_string());

    let screen = provider_screen(&fixture_providers(), &found, 80, VISIBLE);

    assert_eq!(
        screen.default,
        ProviderChoice::Provider("openrouter".to_string())
    );
    assert_eq!(
        screen.rows[0].label,
        "OpenRouter               router    ✓ configured · in use"
    );
}

#[cfg(unix)]
#[test]
fn a_vendor_cli_on_the_path_is_found_and_its_missing_adapter_flagged() {
    use std::os::unix::fs::PermissionsExt;

    let bin = tempfile::tempdir().unwrap();
    let claude = bin.path().join("claude");
    std::fs::write(&claude, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
    let not_executable = bin.path().join("claude-agent-acp");
    std::fs::write(&not_executable, "").unwrap();
    let search_path = std::env::join_paths([bin.path()]).unwrap();

    assert_eq!(find_binary("claude", &search_path), Some(claude));
    assert_eq!(find_binary("claude-agent-acp", &search_path), None);

    let installed = |binary: &str| find_binary(binary, &search_path).is_some();
    assert_eq!(
        cli_readiness("claude-agent-acp", "claude", &installed),
        Some(Readiness::AdapterMissing {
            binary: "claude".to_string()
        })
    );
    std::fs::set_permissions(&not_executable, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(
        cli_readiness("claude-agent-acp", "claude", &installed),
        Some(Readiness::Installed {
            binary: "claude-agent-acp".to_string()
        })
    );
    assert_eq!(cli_readiness("codex-acp", "codex", &installed), None);
}

#[test]
fn key_detection_names_the_variable_but_never_holds_its_value() {
    let keys = vec![
        ConfigKey::new("ANTHROPIC_API_KEY", true, true, None, true),
        ConfigKey::new(
            "ANTHROPIC_HOST",
            true,
            false,
            Some("https://api.anthropic.com"),
            false,
        ),
    ];
    let with_env = |name: &str| (name == "ANTHROPIC_API_KEY").then(|| "sk-secret".to_string());
    let no_env = |_: &str| None;
    let nothing_stored = HashSet::new();
    let stored: HashSet<String> = ["ANTHROPIC_API_KEY".to_string()].into();

    let from_env = key_readiness(&keys, &with_env, &nothing_stored);
    assert_eq!(
        from_env,
        Some(Readiness::KeyInEnvironment {
            variable: "ANTHROPIC_API_KEY".to_string()
        })
    );
    assert!(!format!("{from_env:?}").contains("sk-secret"));
    assert_eq!(
        key_readiness(&keys, &no_env, &stored),
        Some(Readiness::KeySaved)
    );
    assert_eq!(key_readiness(&keys, &no_env, &nothing_stored), None);
}

#[tokio::test]
async fn the_real_registry_opens_on_the_recommended_providers_in_order() {
    let inventory = load_inventory().await;
    let screen = provider_screen(&inventory.infos, &Detection::default(), 80, VISIBLE);
    let ids = provider_ids(&screen.values());

    let expected: Vec<String> = RECOMMENDED_PROVIDERS
        .iter()
        .filter(|id| inventory.infos.iter().any(|info| &info.id == *id))
        .map(|id| id.to_string())
        .collect();
    assert!(
        expected.len() >= 6,
        "recommended providers missing: {ids:?}"
    );
    assert_eq!(ids[..expected.len()], expected[..]);
    assert_eq!(ids[expected.len()], "ShowAll");
    assert_eq!(ids[expected.len() + 1], "CustomEndpoint");
    assert_eq!(
        screen.max_rows, None,
        "the first screen fits without scrolling"
    );
    assert!(inventory
        .infos
        .iter()
        .any(|info| info.id == "claude-code" && info.deprecated));
}

fn file_config() -> (tempfile::TempDir, Config) {
    let dir = tempfile::tempdir().unwrap();
    let config = Config::new_with_file_secrets(
        dir.path().join("config.yaml"),
        dir.path().join("secrets.yaml"),
    )
    .unwrap();
    (dir, config)
}

fn stored(config: &Config, key: &str) -> Option<String> {
    config
        .all_secrets()
        .unwrap()
        .get(key)
        .and_then(|value| value.as_str().map(str::to_string))
}

#[test]
fn an_abandoned_attempt_leaves_no_new_secret_behind() {
    let (_dir, config) = file_config();
    {
        let mut txn = SecretTransaction::new(&config);
        txn.store("OPENAI_API_KEY", "sk-typo").unwrap();
        assert_eq!(
            stored(&config, "OPENAI_API_KEY").as_deref(),
            Some("sk-typo")
        );
    }
    assert_eq!(stored(&config, "OPENAI_API_KEY"), None);
}

#[test]
fn an_abandoned_attempt_puts_back_the_key_it_replaced() {
    let (_dir, config) = file_config();
    config.set_secret("OPENAI_API_KEY", &"sk-good").unwrap();
    {
        let mut txn = SecretTransaction::new(&config);
        txn.store("OPENAI_API_KEY", "sk-typo").unwrap();
    }
    assert_eq!(
        stored(&config, "OPENAI_API_KEY").as_deref(),
        Some("sk-good")
    );
}

#[test]
fn a_rejected_saved_key_is_not_kept_as_the_default() {
    let (_dir, config) = file_config();
    config.set_secret("OPENAI_API_KEY", &"sk-revoked").unwrap();
    {
        let mut txn = SecretTransaction::new(&config);
        txn.mark_rejected("OPENAI_API_KEY");
        txn.store("OPENAI_API_KEY", "sk-also-wrong").unwrap();
        txn.mark_rejected("OPENAI_API_KEY");
    }
    assert_eq!(stored(&config, "OPENAI_API_KEY"), None);
}

#[test]
fn save_anyway_keeps_what_was_entered() {
    let (_dir, config) = file_config();
    let mut txn = SecretTransaction::new(&config);
    txn.store("OPENAI_API_KEY", "sk-new").unwrap();
    txn.mark_rejected("OPENAI_API_KEY");
    txn.commit();
    assert_eq!(stored(&config, "OPENAI_API_KEY").as_deref(), Some("sk-new"));
}

#[test]
fn a_rejected_key_offers_reentry_first() {
    let kind = classify_setup_error("Authentication failed. Status: 401 Unauthorized");
    assert_eq!(kind, SetupErrorKind::Authentication);

    let screen = recovery_screen(FailureStage::Test, kind, true, true);
    assert_eq!(screen.default, Recovery::ReEnterKey);
    assert_eq!(
        screen.labels(),
        vec![
            "Re-enter the key",
            "Try again",
            "Pick another model",
            "Choose another provider",
            "Save anyway and continue"
        ]
    );
}

#[test]
fn an_unreachable_local_server_offers_to_retry_or_edit_its_address() {
    let kind = classify_setup_error(
        "error sending request for url (http://localhost:11434/api/tags): connection refused",
    );
    assert_eq!(kind, SetupErrorKind::Unreachable);

    let screen = recovery_screen(FailureStage::ModelList, kind, false, true);
    assert_eq!(screen.default, Recovery::TryAgain);
    assert_eq!(
        screen.labels(),
        vec![
            "Edit the provider settings",
            "Try again",
            "Enter a model id and test it",
            "Choose another provider"
        ]
    );
}

#[tokio::test]
async fn a_successful_first_run_continues_into_the_session() {
    let (_dir, config) = file_config();
    assert!(!config.exists());

    let gate = first_run_gate(&config, || async {
        kaji::config::set_active_provider(&config, "ollama", "qwen3:8b")?;
        Ok::<SetupEnd, anyhow::Error>(SetupEnd::Started)
    })
    .await
    .unwrap();

    assert_eq!(gate, FirstRun::Continue);
    assert!(setup_complete(&config));
}

#[tokio::test]
async fn an_unfinished_first_run_stops_before_the_session() {
    let (_dir, config) = file_config();

    let gate = first_run_gate(&config, || async {
        Ok::<SetupEnd, anyhow::Error>(SetupEnd::Abandoned)
    })
    .await
    .unwrap();

    assert_eq!(gate, FirstRun::Stop);
}

#[tokio::test]
async fn an_existing_configuration_skips_setup() {
    let (_dir, config) = file_config();
    config.set_param("KAJI_MODE", "auto").unwrap();

    let mut setup_ran = false;
    let gate = first_run_gate(&config, || {
        setup_ran = true;
        async { Ok::<SetupEnd, anyhow::Error>(SetupEnd::Started) }
    })
    .await
    .unwrap();

    assert_eq!(gate, FirstRun::NotNeeded);
    assert!(!setup_ran);
}

#[test]
fn doctor_on_a_fresh_install_says_what_is_missing_and_what_to_run() {
    let facts = SetupFacts {
        config_path: "/home/dev/.config/kaji/config.yaml".to_string(),
        config_exists: false,
        provider: None,
        model: None,
    };
    let found = detection(&[("ollama", ollama_running())]);

    assert_eq!(
        not_set_up_report(&facts, &found, &fixture_providers()),
        "\
kaji doctor: kaji is not set up yet.

  Config file  /home/dev/.config/kaji/config.yaml (not created yet)
  Provider     not configured
  Model        not configured

Found on this machine:
  Ollama: ✓ running on localhost:11434 · 3 models

Next step: run `kaji configure` to pick a provider; what was found is listed first."
    );
}

#[test]
fn free_text_settings_list_known_values_and_keep_manual_entry_last() {
    let host = ConfigKey::new("OLLAMA_HOST", true, false, Some("localhost"), true);
    let suggestions = key_suggestions(&host, None, Some("localhost:11434"), None);
    let screen = value_screen(
        "Ollama server address (OLLAMA_HOST)",
        &suggestions,
        "Enter another address",
        80,
    );

    assert_eq!(screen.default, ValueChoice::Value("localhost".to_string()));
    assert_eq!(
        screen.labels(),
        vec!["localhost default, answering now", "Enter another address"]
    );

    let elsewhere = key_suggestions(&host, Some("gpu-box"), Some("localhost:11434"), None);
    assert_eq!(
        elsewhere,
        vec![
            Suggestion::new("gpu-box", "current setting"),
            Suggestion::new("localhost", "default, answering now"),
        ]
    );
    let remote = key_suggestions(&host, None, Some("10.0.0.5:11434"), None);
    assert_eq!(
        remote.last(),
        Some(&Suggestion::new("http://10.0.0.5:11434", "answering now"))
    );

    let duplicates = value_screen(
        "Header name",
        &[
            Suggestion::new("Authorization", "a"),
            Suggestion::new("Authorization", "b"),
        ],
        "Enter another header name",
        80,
    );
    assert_eq!(duplicates.rows.len(), 2);
    assert_eq!(duplicates.rows.last().unwrap().value, ValueChoice::Manual);
}

#[test]
fn custom_endpoints_list_models_from_the_usual_paths() {
    assert_eq!(
        models_url("openai_compatible", "https://llm.example.com/v1/"),
        Some("https://llm.example.com/v1/models".to_string())
    );
    assert_eq!(
        models_url("ollama_compatible", "http://localhost:11434/v1"),
        Some("http://localhost:11434/api/tags".to_string())
    );
    assert_eq!(models_url("anthropic_compatible", "https://x"), None);
}

/// Serves one HTTP response with `status` and `body`, after `delay`.
fn serve_status_once(status: &'static str, body: &'static str, delay: Duration) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut request = [0u8; 2048];
            let _ = stream.read(&mut request);
            std::thread::sleep(delay);
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });
    format!("http://{address}")
}

#[tokio::test]
async fn an_endpoint_that_rejects_the_key_is_told_apart_from_one_without_a_list() {
    use kaji_cli::commands::configure::detect::{fetch_endpoint_models, EndpointModels};
    let url = serve_status_once(
        "401 Unauthorized",
        r#"{"error":"Incorrect API key provided"}"#,
        Duration::ZERO,
    );
    assert_eq!(
        fetch_endpoint_models("openai_compatible", &format!("{url}/v1"), Some("wrong")).await,
        EndpointModels::Rejected(401)
    );
    let url = serve_status_once("404 Not Found", "{}", Duration::ZERO);
    assert_eq!(
        fetch_endpoint_models("openai_compatible", &format!("{url}/v1"), None).await,
        EndpointModels::Unlisted
    );
    let url = serve_once(r#"{"data":[{"id":"m1"}]}"#);
    assert_eq!(
        fetch_endpoint_models("openai_compatible", &format!("{url}/v1"), None).await,
        EndpointModels::Listed(vec!["m1".to_string()])
    );
}

#[test]
fn ollama_without_a_known_model_recommends_nothing_and_hides_embedding_models() {
    let catalog = ModelCatalog {
        default_model: "qwen3".to_string(),
        fast_model: None,
        known_models: Vec::new(),
        current_model: None,
        local: true,
        models: [
            "deepseek-v4-flash:cloud",
            "glm-5.2:cloud",
            "nomic-embed-text:v1.5",
            "qwen3.5:4b",
        ]
        .map(ModelFacts::bare)
        .to_vec(),
    };
    let text = render_plain(&model_screen(&catalog, 80, VISIBLE));
    assert!(!text.contains("recommended"), "{text}");
    assert!(!text.contains("nomic-embed-text"), "{text}");
    let row = |id: &str| {
        text.lines()
            .find(|line| line.contains(id))
            .unwrap_or_default()
            .to_string()
    };
    assert!(
        row("glm-5.2:cloud").contains("cloud ") && !row("glm-5.2:cloud").contains("local"),
        "{text}"
    );
    assert!(row("qwen3.5:4b").contains("local"), "{text}");
}

#[test]
fn a_value_taken_from_the_environment_is_not_announced_as_saved() {
    let note = kaji_cli::commands::configure::env_value_note("OLLAMA_HOST");
    assert!(!note.starts_with("Saved"), "{note}");
    assert!(note.contains("OLLAMA_HOST"), "{note}");
    assert!(note.contains("when you confirm"), "{note}");
}

#[tokio::test]
async fn a_configured_server_over_a_slow_link_is_still_detected() {
    use kaji_cli::commands::configure::detect::{probe_timeout, OLLAMA_DEFAULT_URL};
    let url = serve_status_once("200 OK", OLLAMA_TAGS, Duration::from_millis(900));
    assert!(
        probe_ollama(&url, probe_timeout(&url, OLLAMA_DEFAULT_URL))
            .await
            .is_some(),
        "a server answering in 0.9 s at a configured address"
    );
    assert_eq!(
        probe_timeout(OLLAMA_DEFAULT_URL, OLLAMA_DEFAULT_URL),
        Duration::from_millis(400)
    );
}

#[tokio::test]
async fn the_detection_line_in_team_mode_names_the_team_provider() {
    use kaji_cli::commands::configure::detection_summary;
    let inventory = load_inventory().await;
    let line = detection_summary(&inventory, &Detection::default(), Some("ollama"));
    assert!(!line.contains("pick a provider"), "{line}");
    assert!(line.contains("Ollama"), "{line}");
    let line = detection_summary(&inventory, &Detection::default(), None);
    assert!(line.contains("pick a provider"), "{line}");
}

#[test]
fn a_custom_endpoint_created_in_this_setup_is_known_to_the_transaction() {
    let (dir, config) = file_config();
    let mut txn = SecretTransaction::new(&config);
    txn.created_provider(dir.path().join("custom_x.json"), "CUSTOM_X_API_KEY");
    assert!(txn.created_secret("CUSTOM_X_API_KEY"));
    assert!(!txn.created_secret("OPENAI_API_KEY"));
}

/// Enter presses from `kaji` to the first prompt with Ollama found running:
/// one per wizard screen, plus the questions the provider step still asks.
async fn first_run_keystrokes(first_run: bool) -> usize {
    let inventory = load_inventory().await;
    let ollama = inventory.metadata("ollama").expect("ollama is registered");
    let running = Readiness::Running {
        address: "localhost:11434".to_string(),
        models: 3,
    };
    let settings = ollama
        .config_keys
        .iter()
        .filter(|key| key.primary && !key.oauth_flow && !key.secret)
        .filter(|key| !takes_running_address(first_run, &key.name, Some(&running)))
        .count();
    let has_advanced = ollama
        .config_keys
        .iter()
        .any(|key| !key.primary && !key.oauth_flow);
    let advanced = usize::from(has_advanced && asks_advanced_settings(first_run, Some(&running)));

    let screens = [
        Input::ProviderChosen("ollama".to_string()),
        Input::ModelTested {
            model: "qwen3:8b".to_string(),
            effort: None,
        },
        Input::ModeChosen(kaji::config::KajiMode::SmartApprove),
        Input::IntegrationsDone(Vec::new()),
        Input::Confirm,
    ];
    let mut state = Wizard::new();
    let mut effects = Vec::new();
    for input in screens.iter().cloned() {
        (state, effects) = state.next(input);
    }
    assert!(
        effects.contains(&Effect::StartSession),
        "the last Enter starts the session: {effects:?}"
    );
    screens.len() + settings + advanced
}

#[tokio::test]
async fn a_running_local_server_reaches_the_first_prompt_in_five_keystrokes() {
    assert_eq!(
        first_run_keystrokes(false).await,
        7,
        "address and advanced settings asked"
    );
    let keystrokes = first_run_keystrokes(true).await;
    assert_eq!(keystrokes, 5);
    assert!(keystrokes <= 8);
}

#[test]
fn save_and_start_starts_kaji_in_the_same_process() {
    assert_eq!(
        render_plain(&ready_screen(true)),
        "\
◆  Ready · Save these settings and start kaji?
│  ● Save and start kaji
│  ○ Quit without saving anything
│  ○ ← Back
└"
    );
    assert_eq!(
        saved_outro("/home/dev/.config/kaji/config.yaml", true),
        "Saved to /home/dev/.config/kaji/config.yaml. Starting kaji; run 'kaji configure' to change anything."
    );
}
