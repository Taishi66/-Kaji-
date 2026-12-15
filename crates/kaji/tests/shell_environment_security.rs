kaji_test_support::isolated_home!();

#[cfg(unix)]
mod unix {
    use kaji::agents::platform_extensions::developer::shell::{ShellParams, ShellTool};
    use std::process::Command;

    #[test]
    fn shell_filters_credentials_without_changing_parent_environment() {
        let directory = tempfile::tempdir().unwrap();
        let config_directory = directory.path().join("config");
        std::fs::create_dir(&config_directory).unwrap();
        let config = config_directory.join("config.yaml");
        std::fs::write(&config, "{}").unwrap();
        let custom = config_directory.join("custom_providers");
        std::fs::create_dir(&custom).unwrap();
        std::fs::write(custom.join("security.json"), r#"{
            "name":"custom_security", "display_name":"Security fixture", "engine":"openai", "base_url":"https://invalid.test",
            "api_key_env":"fixture_provider_key", "models":[{"name":"fixture", "context_limit":4096}]
        }"#).unwrap();
        let startup = directory.path().join("startup.sh");
        std::fs::write(&startup, "printf STARTUP_SECRET_LEAK\\n\n").unwrap();
        let result = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "unix::isolated_shell_environment_fixture",
                "--ignored",
                "--nocapture",
            ])
            .env("KAJI_PATH_ROOT", directory.path())
            .env("KAJI_DISABLE_KEYRING", "1")
            .env("KAJI_SHELL", "/bin/bash")
            .env("OPENAI_API_KEY", "fake-parent-provider-key")
            .env("FIXTURE_PROVIDER_KEY", "fake-custom-provider-key")
            .env("REFRESHED_PROVIDER_KEY", "fake-refreshed-provider-key")
            .env("BASH_ENV", &startup)
            .env("ENV", &startup)
            .env("KAJI_SECURITY_DEV_VARIABLE", "preserved-development-value")
            .env("KAJI_GITLAB_TOKEN", "fake-gitlab-connector-token")
            .env("KAJI_OKD_TOKEN", "fake-okd-connector-token")
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
    }

    #[tokio::test]
    #[ignore = "run only in the controlled subprocess above"]
    async fn isolated_shell_environment_fixture() {
        assert_eq!(
            std::env::var("OPENAI_API_KEY").unwrap(),
            "fake-parent-provider-key"
        );
        let root = std::path::PathBuf::from(std::env::var_os("KAJI_PATH_ROOT").unwrap());
        assert_eq!(
            kaji::config::paths::Paths::config_dir(),
            root.join("config")
        );
        let custom = kaji::providers::get_from_registry("custom_security")
            .await
            .unwrap();
        assert!(custom
            .metadata()
            .config_keys
            .iter()
            .any(|key| key.secret && key.name == "fixture_provider_key"));
        let tool = ShellTool::new(false).unwrap();
        let result = tool.shell(ShellParams {
            command: "printf 'parent:%s:%s:%s:%s:%s\\n' \"${OPENAI_API_KEY-unset}\" \"${FIXTURE_PROVIDER_KEY-unset}\" \"${BASH_ENV-unset}\" \"${ENV-unset}\" \"$KAJI_SECURITY_DEV_VARIABLE\"; /bin/sh -c 'printf \"child:%s:%s\\n\" \"${OPENAI_API_KEY-unset}\" \"${FIXTURE_PROVIDER_KEY-unset}\"'".to_owned(),
            timeout_secs: Some(5),
            ..Default::default()
        }).await;
        assert_eq!(result.is_error, Some(false));
        let stdout = result.structured_content.unwrap()["stdout"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            stdout,
            "parent:unset:unset:unset:unset:preserved-development-value\nchild:unset:unset"
        );
        let background = tool.shell(ShellParams {
            command: "printf 'parent:%s:%s:%s:%s:%s\\n' \"${OPENAI_API_KEY-unset}\" \"${FIXTURE_PROVIDER_KEY-unset}\" \"${BASH_ENV-unset}\" \"${ENV-unset}\" \"$KAJI_SECURITY_DEV_VARIABLE\"; /bin/sh -c 'printf \"child:%s:%s\\n\" \"${OPENAI_API_KEY-unset}\" \"${FIXTURE_PROVIDER_KEY-unset}\"'".to_owned(),
            timeout_secs: Some(5),
            background: true,
            ..Default::default()
        }).await;
        assert_eq!(background.is_error, Some(false));
        assert_eq!(
            background.structured_content.unwrap()["stdout"],
            stdout,
            "a background start scrubs the same environment as a foreground command"
        );
        let terminal = tool.shell(ShellParams {
            command: "printf 'parent:%s:%s:%s:%s:%s\\n' \"${OPENAI_API_KEY-unset}\" \"${FIXTURE_PROVIDER_KEY-unset}\" \"${BASH_ENV-unset}\" \"${ENV-unset}\" \"$KAJI_SECURITY_DEV_VARIABLE\"; /bin/sh -c 'printf \"child:%s:%s\\n\" \"${OPENAI_API_KEY-unset}\" \"${FIXTURE_PROVIDER_KEY-unset}\"'".to_owned(),
            background: true,
            tty: true,
            wait_for: Some("^child:".to_owned()),
            ..Default::default()
        }).await;
        let terminal_text = terminal
            .content
            .iter()
            .filter_map(|content| content.as_text().map(|text| text.text.clone()))
            .collect::<String>();
        assert_ne!(terminal.is_error, Some(true), "{terminal_text}");
        for line in stdout.lines() {
            assert!(
                terminal_text.contains(line),
                "a terminal start scrubs the same environment: {line} missing from {terminal_text}"
            );
        }
        #[cfg(target_os = "linux")]
        {
            let running = tool
                .shell(ShellParams {
                    command: "sleep 300".to_owned(),
                    background: true,
                    timeout_secs: Some(0),
                    ..Default::default()
                })
                .await;
            let header = running
                .content
                .iter()
                .filter_map(|content| content.as_text().map(|text| text.text.clone()))
                .collect::<String>();
            let pgid = header
                .split("pid ")
                .nth(1)
                .and_then(|rest| rest.split(' ').next())
                .expect("a pid in the header");
            let guards = Command::new("pgrep")
                .args(["-f", &format!("kaji-process-guard {pgid}$")])
                .output()
                .unwrap();
            let guard = String::from_utf8_lossy(&guards.stdout).trim().to_owned();
            assert!(!guard.is_empty(), "the job has a lifeline guard");
            let environment = std::fs::read(format!("/proc/{guard}/environ")).unwrap();
            assert_eq!(
                String::from_utf8_lossy(&environment),
                "PATH=/usr/bin:/bin\0",
                "the lifeline guard starts from an empty environment"
            );
            tool.shutdown_processes().await;
        }
        assert_eq!(
            std::env::var("OPENAI_API_KEY").unwrap(),
            "fake-parent-provider-key"
        );
        assert_eq!(
            std::env::var("FIXTURE_PROVIDER_KEY").unwrap(),
            "fake-custom-provider-key"
        );
        let result = tool
            .shell(ShellParams {
                command:
                    "printf '%s:%s' \"${KAJI_GITLAB_TOKEN-unset}\" \"${KAJI_OKD_TOKEN-unset}\""
                        .to_owned(),
                timeout_secs: Some(5),
                ..Default::default()
            })
            .await;
        assert_eq!(result.is_error, Some(false));
        assert_eq!(result.structured_content.unwrap()["stdout"], "unset:unset");
        assert_eq!(
            std::env::var("KAJI_GITLAB_TOKEN").unwrap(),
            "fake-gitlab-connector-token"
        );
        let directory = std::path::PathBuf::from(std::env::var_os("KAJI_PATH_ROOT").unwrap());
        std::fs::write(
            directory.join("config/custom_providers/refresh.json"),
            r#"{
            "name":"custom_refresh", "display_name":"Refresh fixture", "engine":"openai",
            "base_url":"https://invalid.test", "api_key_env":"REFRESHED_PROVIDER_KEY",
            "models":[{"name":"fixture", "context_limit":4096}]
        }"#,
        )
        .unwrap();
        kaji::providers::refresh_custom_providers().await.unwrap();
        let result = tool.shell_with_cwd(ShellParams {
            command: "printf '%s:%s:%s' \"${REFRESHED_PROVIDER_KEY-unset}\" \"$AGENT_SESSION_ID\" \"$PWD\"".to_owned(),
            timeout_secs: Some(5),
            ..Default::default()
        }, Some(&directory), Some("fixture-session"), tokio_util::sync::CancellationToken::new()).await;
        assert_eq!(result.is_error, Some(false));
        let stdout = result.structured_content.unwrap()["stdout"]
            .as_str()
            .unwrap()
            .to_owned();
        let expected_dir = std::fs::canonicalize(directory).unwrap();
        assert_eq!(
            stdout,
            format!("unset:fixture-session:{}", expected_dir.display())
        );
        assert_eq!(
            std::env::var("REFRESHED_PROVIDER_KEY").unwrap(),
            "fake-refreshed-provider-key"
        );
        let providers_dir = expected_dir.join("config/custom_providers");
        std::fs::rename(&providers_dir, expected_dir.join("config/saved_providers")).unwrap();
        std::fs::write(&providers_dir, "not a directory").unwrap();
        assert!(kaji::providers::refresh_custom_providers().await.is_err());
        let result = tool.shell(ShellParams {
            command: "printf '%s:%s' \"${FIXTURE_PROVIDER_KEY-unset}\" \"${REFRESHED_PROVIDER_KEY-unset}\"".to_owned(),
            timeout_secs: Some(5),
            ..Default::default()
        }).await;
        assert_eq!(result.is_error, Some(false));
        assert_eq!(result.structured_content.unwrap()["stdout"], "unset:unset");
    }
}
