use anyhow::Result;
use kaji::providers::utils::init_kaji_request_log;
use std::sync::OnceLock;

// Used to ensure we only set up tracing once
static INIT: OnceLock<Result<()>> = OnceLock::new();

/// Sets up the logging infrastructure for the CLI.
/// Logs go to a JSON file only (no console output).
pub fn setup_logging(name: Option<&str>) -> &'static Result<()> {
    INIT.get_or_init(|| {
        use tracing_subscriber::util::SubscriberInitExt;

        init_kaji_request_log()?;
        let config = kaji::logging::LoggingConfig {
            component: "cli",
            name,
            extra_directives: &["kaji_cli=info"],
            console: false,
            json: true,
        };
        let subscriber = kaji::logging::build_logging_subscriber(&config)?;

        subscriber
            .try_init()
            .map_err(|e| anyhow::anyhow!("Failed to set global subscriber: {}", e))?;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use kaji::tracing::langfuse_layer;
    use std::env;
    use tempfile::TempDir;

    const LANGFUSE_VARS: [&str; 5] = [
        "LANGFUSE_PUBLIC_KEY",
        "LANGFUSE_SECRET_KEY",
        "LANGFUSE_URL",
        "LANGFUSE_INIT_PROJECT_PUBLIC_KEY",
        "LANGFUSE_INIT_PROJECT_SECRET_KEY",
    ];

    /// A throwaway home, with `KAJI_PATH_ROOT` and `cleared` unset, held under
    /// the env lock so no other test moves the kaji directories meanwhile.
    fn setup_temp_home(cleared: &[&'static str]) -> (TempDir, env_lock::EnvGuard<'static>) {
        let temp_dir = TempDir::new().unwrap();
        let home = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
        let mut variables: Vec<(&'static str, Option<String>)> = vec![
            (home, Some(temp_dir.path().to_string_lossy().into_owned())),
            ("KAJI_PATH_ROOT", None),
        ];
        variables.extend(cleared.iter().map(|name| (*name, None)));
        let guard = env_lock::lock_env(variables);
        (temp_dir, guard)
    }

    #[test]
    fn test_log_directory_creation() {
        let (_temp_dir, _env) = setup_temp_home(&[]);
        let log_dir = kaji::logging::prepare_log_directory("cli", true).unwrap();
        assert!(log_dir.exists());
        assert!(log_dir.is_dir());

        let path_components: Vec<_> = log_dir.components().collect();
        assert!(path_components.iter().any(|c| c.as_os_str() == "kaji"));
        assert!(path_components.iter().any(|c| c.as_os_str() == "logs"));
        assert!(path_components.iter().any(|c| c.as_os_str() == "cli"));
    }

    #[tokio::test]
    async fn test_langfuse_layer_creation() {
        let (_temp_dir, _env) = setup_temp_home(&LANGFUSE_VARS);

        assert!(langfuse_layer::create_langfuse_observer().is_none());

        env::set_var("LANGFUSE_PUBLIC_KEY", "test_public_key");
        env::set_var("LANGFUSE_SECRET_KEY", "test_secret_key");
        assert!(langfuse_layer::create_langfuse_observer().is_some());

        env::remove_var("LANGFUSE_PUBLIC_KEY");
        env::remove_var("LANGFUSE_SECRET_KEY");
        env::set_var("LANGFUSE_INIT_PROJECT_PUBLIC_KEY", "test_public_key");
        env::set_var("LANGFUSE_INIT_PROJECT_SECRET_KEY", "test_secret_key");
        assert!(langfuse_layer::create_langfuse_observer().is_some());

        env::remove_var("LANGFUSE_INIT_PROJECT_PUBLIC_KEY");
        assert!(langfuse_layer::create_langfuse_observer().is_none());
    }

    #[tokio::test]
    async fn test_default_filter_avoids_debug_by_default() {
        // The shared helper honours RUST_LOG; without it the defaults apply.
        // We just smoke-check that building the subscriber doesn't panic.
        let (_temp_dir, _env) = setup_temp_home(&[]);
        let config = kaji::logging::LoggingConfig {
            component: "cli-test",
            name: None,
            extra_directives: &["kaji_cli=info"],
            console: false,
            json: true,
        };
        assert!(kaji::logging::build_logging_subscriber(&config).is_ok());
    }
}
