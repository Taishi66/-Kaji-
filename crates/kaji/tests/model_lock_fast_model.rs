//! A team file that locks the model but not the fast model: side tasks run
//! the locked model, whatever `KAJI_FAST_MODEL` or the provider's default
//! fast model says. The process-wide config is read once, so this target
//! holds one test.

kaji_test_support::isolated_home!();

use kaji::config::Config;
use kaji_providers::model::ModelConfig;

const LOCKED_MODEL: &str = "claude-sonnet-4-5";

#[tokio::test]
async fn side_tasks_run_the_locked_model_when_no_fast_model_is_locked() {
    let root = tempfile::tempdir().unwrap();
    let team_file = root.path().join("team.yaml");
    std::fs::write(
        &team_file,
        format!("locked:\n  KAJI_PROVIDER: anthropic\n  KAJI_MODEL: {LOCKED_MODEL}\n"),
    )
    .unwrap();
    let team_file = team_file.display().to_string();
    let main = ModelConfig::new(LOCKED_MODEL);

    {
        let _env = env_lock::lock_env([
            ("KAJI_TEAM_CONFIG", Some(team_file.as_str())),
            ("KAJI_FAST_MODEL", Some("env-fast-model")),
        ]);
        let config = Config::global();
        assert!(config.team().is_some(), "{:?}", config.team_error());
        let fast = kaji::model_config::get_fast_model("anthropic", &main)
            .await
            .unwrap();
        assert_eq!(fast.model_name, LOCKED_MODEL, "KAJI_FAST_MODEL is ignored");
    }

    let _env = env_lock::lock_env([
        ("KAJI_TEAM_CONFIG", Some(team_file.as_str())),
        ("KAJI_FAST_MODEL", None),
    ]);
    let fast = kaji::model_config::get_fast_model("anthropic", &main)
        .await
        .unwrap();
    assert_eq!(
        fast.model_name, LOCKED_MODEL,
        "the provider's default fast model is not the locked model"
    );
}
