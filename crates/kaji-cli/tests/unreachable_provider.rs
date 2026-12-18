//! `kaji run` against a local model server that is not running: the refused
//! connection is retried briefly, and the script gets a non-zero exit and an
//! error on stderr naming the address and the setting to fix.

kaji_test_support::isolated_home!();

use std::net::TcpListener;
use std::path::Path;
use std::process::Output;
use std::time::{Duration, Instant};

/// A loopback port nothing listens on.
fn closed_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

fn run_against_closed_ollama(root: &Path, engine: &str, port: u16) -> Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_kaji"))
        .args(["run", "--no-profile", "--no-session", "-t", "Say hello."])
        .current_dir(root)
        .env("HOME", root)
        .env("KAJI_PATH_ROOT", root.join("kaji"))
        .env("KAJI_MEMORY_DIR", root.join("memory"))
        .env("KAJI_DISABLE_KEYRING", "1")
        .env("KAJI_PROVIDER", "ollama")
        .env("KAJI_MODEL", "fixture-model")
        .env("OLLAMA_HOST", format!("http://127.0.0.1:{port}"))
        .env("KAJI_MODE", "auto")
        .env("KAJI_STATE_MACHINE", engine)
        .env_remove("KAJI_PROFILE")
        .env_remove("KAJI_TEAM_CONFIG")
        .output()
        .unwrap()
}

#[test]
fn the_session_banner_stays_off_stdout_in_text_mode() {
    let root = tempfile::tempdir().unwrap();
    let run = run_against_closed_ollama(root.path(), "1", closed_port());
    let stdout = String::from_utf8_lossy(&run.stdout);
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(
        !stdout.contains("kaji is ready"),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(stderr.contains("kaji is ready"), "stderr:\n{stderr}");
}

#[test]
fn a_closed_local_port_fails_fast_on_stderr_with_the_setting_to_fix() {
    for engine in ["0", "1"] {
        let root = tempfile::tempdir().unwrap();
        let port = closed_port();
        let started = Instant::now();
        let run = run_against_closed_ollama(root.path(), engine, port);
        let elapsed = started.elapsed();

        let stdout = String::from_utf8_lossy(&run.stdout);
        let stderr = String::from_utf8_lossy(&run.stderr);
        let context = format!("engine {engine}\nstdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(!run.status.success(), "{context}");
        assert!(
            elapsed < Duration::from_secs(15),
            "{context}\ntook {elapsed:?}"
        );
        let address = format!("127.0.0.1:{port}");
        assert!(stderr.contains(&address), "{context}");
        assert!(stderr.contains("OLLAMA_HOST"), "{context}");
        assert!(
            stderr.contains("cannot connect to ollama — retry 1 of 2"),
            "each retry is told as it happens: {context}"
        );
        assert!(!stdout.contains(&address), "{context}");
        for text in [&stdout, &stderr] {
            assert!(!text.contains("resend your message"), "{context}");
        }
    }
}
