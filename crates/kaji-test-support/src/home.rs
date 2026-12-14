//! Runs a whole test process as a user with an empty, throwaway home.
//!
//! kaji resolves its config, sessions, memory store, OAuth caches, logs and
//! instance id from `HOME` and the XDG variables (through `Paths`, `dirs` and
//! `etcetera`), and so do the global git config, skills and hints it reads.
//! Every test target registers [`isolated_home!`](crate::isolated_home) once:
//! before any test thread starts, the process gets a fresh home, so no test
//! reads or writes the developer's real files and no result depends on what
//! an earlier run left behind.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub use ctor;

/// Set in the isolated process. A child that re-executes the test binary
/// inherits it and keeps the home its parent chose for it.
const ISOLATED_MARKER: &str = "KAJI_TEST_HOME_ISOLATED";

static PROCESS_HOME: OnceLock<PathBuf> = OnceLock::new();

/// The throwaway home of this process, when this process created one.
pub fn process_home() -> Option<&'static Path> {
    PROCESS_HOME.get().map(PathBuf::as_path)
}

/// Points `HOME` and the XDG base directories at a fresh temporary directory
/// and drops the variables that redirect kaji or git elsewhere.
///
/// Only sound before any other thread exists: call it through
/// [`isolated_home!`](crate::isolated_home), never from a test body.
pub fn isolate_process_home() {
    if std::env::var_os(ISOLATED_MARKER).is_some() {
        return;
    }
    let home = tempfile::Builder::new()
        .prefix("kaji-test-home-")
        .tempdir()
        .expect("throwaway home for tests")
        .keep();
    let home = home.canonicalize().unwrap_or(home);
    std::env::set_var("HOME", &home);
    std::env::set_var("XDG_CONFIG_HOME", home.join(".config"));
    std::env::set_var("XDG_DATA_HOME", home.join(".local/share"));
    std::env::set_var("XDG_STATE_HOME", home.join(".local/state"));
    std::env::set_var("XDG_CACHE_HOME", home.join(".cache"));
    for name in ["KAJI_PATH_ROOT", "KAJI_MEMORY_DIR", "GIT_CONFIG_GLOBAL"] {
        std::env::remove_var(name);
    }
    std::env::set_var(ISOLATED_MARKER, "1");
    let _ = PROCESS_HOME.set(home);
}

pub fn remove_process_home() {
    if let Some(home) = process_home() {
        let _ = std::fs::remove_dir_all(home);
    }
}

/// Gives the test target that invokes it an empty throwaway home for the whole
/// process. Invoke it once at the root of every test target: the crate root
/// of a library or binary under `#[cfg(test)]`, and each `tests/*.rs` file.
#[macro_export]
macro_rules! isolated_home {
    () => {
        #[$crate::home::ctor::ctor(unsafe)]
        fn kaji_test_support_isolate_process_home() {
            $crate::home::isolate_process_home();
        }

        #[$crate::home::ctor::dtor(unsafe)]
        fn kaji_test_support_remove_process_home() {
            $crate::home::remove_process_home();
        }
    };
}
