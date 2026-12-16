//! A team file that locks `KAJI_CASCADE: off` and a subagent model, read
//! once by the process: `/cascade on` is refused and the environment does
//! not turn the cascade on, in both loops; the configuration production
//! gives a delegated agent lets it run the subagent model the team locks.

kaji_test_support::isolated_home!();

mod cascade_support;

use cascade_support::{cascade_env_with, Harness, Step, STRONG};
use kaji::agents::subagent_approval::delegate_agent_config;
use kaji::config::KajiMode;
use kaji::conversation::message::Message;
use kaji::session::session_manager::SessionType;
use std::sync::Arc;
use tempfile::TempDir;

const SUBAGENT_MODEL: &str = "subagent-model";

fn command_text(messages: &[Message]) -> String {
    messages
        .iter()
        .map(Message::as_concat_text)
        .filter(|text| text.starts_with("Model cascade") || text.starts_with("The model cascade"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn the_team_lock_on_the_cascade_and_the_subagent_model_holds() {
    let root = TempDir::new().unwrap();
    let team_file = root.path().join("team.yaml");
    std::fs::write(
        &team_file,
        format!(
            "locked:\n  KAJI_MODEL: {STRONG}\n  KAJI_SUBAGENT_MODEL: {SUBAGENT_MODEL}\n  KAJI_CASCADE: \"off\"\n"
        ),
    )
    .unwrap();
    let team_file = team_file.display().to_string();
    for engine in [None, Some("1")] {
        let memory = TempDir::new().unwrap();
        let _env = cascade_env_with(
            engine,
            Some("auto"),
            &memory,
            &[("KAJI_TEAM_CONFIG", Some(team_file.as_str()))],
        );
        let harness = Harness::new(vec![
            Step::Shell("exit 3"),
            Step::Shell("exit 4"),
            Step::Done,
        ])
        .await;
        assert_eq!(
            command_text(&harness.turn("/cascade on").await),
            format!("The model cascade is locked to off by your team settings ({team_file})."),
            "{engine:?}"
        );
        harness.turn("fix the build").await;
        assert_eq!(
            harness.models(),
            vec![STRONG; 3],
            "{engine:?}: neither the environment nor /cascade on gets past the lock"
        );

        let child = harness
            .sessions
            .create_session(
                harness.workspace(),
                "delegate".into(),
                SessionType::SubAgent,
                KajiMode::Auto,
            )
            .await
            .unwrap();
        let config = delegate_agent_config(Arc::clone(&harness.sessions), &child, false);
        let lock = config.model_lock.expect("a delegate runs under the lock");
        assert_eq!(
            lock.check("cascade-fixture", SUBAGENT_MODEL),
            Ok(()),
            "{engine:?}: the subagent model the team locks"
        );
        assert!(
            lock.check("cascade-fixture", "another-model").is_err(),
            "{engine:?}"
        );
    }
}
