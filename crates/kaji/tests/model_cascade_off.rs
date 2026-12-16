//! With `KAJI_CASCADE` unset, the cascade changes nothing: every request the
//! provider receives (model config, system prompt, messages, tools) and the
//! kinds the journal records are byte for byte those of the commit before
//! the cascade existed. The snapshots were written on that commit; this
//! file uses no API the cascade added.

kaji_test_support::isolated_home!();

mod cascade_support;

use cascade_support::{cascade_env, Harness, Step};
use tempfile::TempDir;

const SCRIPT: [Step; 4] = [
    Step::Shell("exit 3"),
    Step::Shell("exit 4"),
    Step::Shell("echo ok"),
    Step::Done,
];

async fn requests_and_kinds(engine: Option<&str>) -> String {
    let memory = TempDir::new().unwrap();
    let _env = cascade_env(engine, None, &memory);
    let harness = Harness::new(SCRIPT.to_vec()).await;
    harness.turn("fix the build").await;
    harness.turn("now the tests").await;

    let calls = harness.seen.lock().unwrap().clone();
    assert_eq!(calls.len(), 5, "{engine:?}");
    let mut out = String::new();
    for (index, call) in calls.iter().enumerate() {
        out.push_str(&format!(
            "## call {index}\nconfig: {}\n{}",
            call.config,
            call.request_text()
        ));
    }
    let mut kinds = harness.event_kinds().await;
    kinds.sort();
    kinds.dedup();
    out.push_str(&format!("## kinds\n{}\n", kinds.join("\n")));
    harness.normalize(&out)
}

#[tokio::test]
async fn legacy_requests_without_the_cascade_are_unchanged() {
    insta::assert_snapshot!(requests_and_kinds(None).await);
}

#[tokio::test]
async fn state_machine_requests_without_the_cascade_are_unchanged() {
    insta::assert_snapshot!(requests_and_kinds(Some("1")).await);
}
