kaji_test_support::isolated_home!();

use kaji::config::Config;
use kaji_cli::commands::configure::{first_run_gate, FirstRun, SetupEnd};

/// `KAJI_PROVIDER` and `KAJI_MODEL` from the environment are a complete
/// setup: bare `kaji` starts like `kaji tui` instead of opening the wizard.
#[tokio::test]
async fn a_setup_given_by_the_environment_skips_the_first_run_wizard() {
    let _env = env_lock::lock_env([
        ("KAJI_PROVIDER", Some("ollama")),
        ("KAJI_MODEL", Some("qwen3:8b")),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let config = Config::new_with_file_secrets(
        dir.path().join("config.yaml"),
        dir.path().join("secrets.yaml"),
    )
    .unwrap();
    assert!(!config.exists());

    let mut setup_ran = false;
    let gate = first_run_gate(&config, || {
        setup_ran = true;
        async { Ok::<SetupEnd, anyhow::Error>(SetupEnd::Abandoned) }
    })
    .await
    .unwrap();

    assert_eq!(gate, FirstRun::NotNeeded);
    assert!(!setup_ran);
}

#[tokio::test]
async fn a_provider_without_a_model_in_the_environment_still_opens_setup() {
    let _env = env_lock::lock_env([
        ("KAJI_PROVIDER", Some("ollama")),
        ("KAJI_MODEL", None::<&str>),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let config = Config::new_with_file_secrets(
        dir.path().join("config.yaml"),
        dir.path().join("secrets.yaml"),
    )
    .unwrap();

    let gate = first_run_gate(&config, || async {
        Ok::<SetupEnd, anyhow::Error>(SetupEnd::Abandoned)
    })
    .await
    .unwrap();

    assert_eq!(gate, FirstRun::Stop);
}
