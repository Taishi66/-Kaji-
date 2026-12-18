//! A run that ends before anyone talked to the model leaves no session to
//! list or resume; a run that did keeps its session.

kaji_test_support::isolated_home!();

use std::path::Path;
use std::process::{Command, Output, Stdio};

fn closed_local_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

fn kaji(root: &Path, provider: bool, args: &[&str]) -> Output {
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_kaji"));
    command
        .args(args)
        .current_dir(&workspace)
        .stdin(Stdio::null())
        .env("HOME", root)
        .env("KAJI_PATH_ROOT", root.join("kaji"))
        .env("KAJI_MEMORY_DIR", root.join("memory"))
        .env("KAJI_DISABLE_KEYRING", "1")
        .env("KAJI_MODE", "auto")
        .env_remove("KAJI_PROFILE")
        .env_remove("KAJI_PROVIDER")
        .env_remove("KAJI_MODEL");
    if provider {
        let port = closed_local_port();
        command
            .env("KAJI_PROVIDER", "openai")
            .env("KAJI_MODEL", "fixture-model")
            .env("OPENAI_HOST", format!("http://127.0.0.1:{port}"))
            .env("OPENAI_BASE_URL", format!("http://127.0.0.1:{port}/v1"))
            .env("OPENAI_API_KEY", "fake-local-fixture-key");
    }
    command.output().unwrap()
}

fn listed_sessions(root: &Path) -> Vec<serde_json::Value> {
    let output = kaji(root, false, &["session", "list", "--format", "json"]);
    assert!(output.status.success(), "{output:?}");
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| panic!("{error}: {output:?}"))
}

#[test]
fn a_session_that_fails_to_start_is_not_kept() {
    let root = tempfile::tempdir().unwrap();
    let output = kaji(root.path(), false, &["session"]);
    assert!(!output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("No provider configured"),
        "{output:?}"
    );
    assert_eq!(
        listed_sessions(root.path()),
        Vec::<serde_json::Value>::new()
    );
}

#[test]
fn a_session_quit_before_the_first_message_is_not_kept() {
    let root = tempfile::tempdir().unwrap();
    let output = kaji(root.path(), true, &["session"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        listed_sessions(root.path()),
        Vec::<serde_json::Value>::new()
    );
}

#[test]
fn a_session_that_sent_a_message_is_kept() {
    let root = tempfile::tempdir().unwrap();
    kaji(root.path(), true, &["run", "--no-profile", "-t", "hello"]);
    assert_eq!(listed_sessions(root.path()).len(), 1);
}
