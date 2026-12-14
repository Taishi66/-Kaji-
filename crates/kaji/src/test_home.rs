use std::path::{Path, PathBuf};

use crate::config::paths::Paths;

#[test]
fn unit_tests_run_with_a_throwaway_home() {
    let _env = env_lock::lock_env([("KAJI_PATH_ROOT", None::<&str>)]);
    let home = kaji_test_support::home::process_home().expect("the test process is isolated");
    assert!(home
        .file_name()
        .unwrap()
        .to_string_lossy()
        .starts_with("kaji-test-home-"));
    assert_eq!(dirs::home_dir().as_deref(), Some(home));
    for dir in [
        Paths::config_dir(),
        Paths::data_dir(),
        Paths::state_dir(),
        Paths::agents_home_dir(),
    ] {
        assert!(
            dir.starts_with(home),
            "{} escapes {}",
            dir.display(),
            home.display()
        );
    }
}

/// Test targets compiled as their own crate (integration tests, binaries) do
/// not see the library's `#[cfg(test)]` code: each must register the isolation
/// itself, or it reads and writes the developer's real home.
#[test]
fn every_test_target_isolates_its_home() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut targets: Vec<PathBuf> = Vec::new();
    for crate_dir in ["kaji", "kaji-cli"] {
        let root = crates.join(crate_dir);
        for dir in ["tests", "src/bin"] {
            let Ok(entries) = std::fs::read_dir(root.join(dir)) else {
                continue;
            };
            targets.extend(
                entries
                    .map(|entry| entry.unwrap().path())
                    .filter(|path| path.extension().is_some_and(|ext| ext == "rs")),
            );
        }
        targets.extend(
            ["src/lib.rs", "src/main.rs"]
                .iter()
                .map(|file| root.join(file))
                .filter(|path| path.exists()),
        );
    }
    assert!(targets.len() > 50, "found only {targets:?}");
    let missing: Vec<_> = targets
        .iter()
        .filter(|path| {
            !std::fs::read_to_string(path)
                .unwrap()
                .contains("kaji_test_support::isolated_home!();")
        })
        .collect();
    assert!(
        missing.is_empty(),
        "add `kaji_test_support::isolated_home!();` to {missing:?}"
    );
}
