kaji_test_support::isolated_home!();

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod native {
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::Arc;

    use kaji::agents::platform_extensions::developer::shell::{ShellParams, ShellTool};
    use rmcp::model::CallToolResult;
    use tokio_util::sync::CancellationToken;

    /// Whether bubblewrap can build the namespaces the sandbox needs here.
    /// Hosts that forbid them (Ubuntu 24.04's AppArmor default refuses the
    /// capabilities inside unprivileged user namespaces) cannot run the cases
    /// that need a sandbox to start: those cases are skipped there, never
    /// passed, and KAJI_REQUIRE_SHELL_SANDBOX=1 turns the skip into a failure.
    #[cfg(target_os = "linux")]
    fn bubblewrap_unavailable() -> Option<String> {
        let output = match Command::new("/usr/bin/bwrap")
            .args([
                "--unshare-user",
                "--unshare-pid",
                "--unshare-ipc",
                "--unshare-uts",
                "--unshare-net",
                "--disable-userns",
                "--die-with-parent",
                "--ro-bind",
                "/",
                "/",
                "/bin/sh",
                "-c",
                ":",
            ])
            .output()
        {
            Ok(output) => output,
            Err(error) => return Some(format!("cannot run /usr/bin/bwrap: {error}")),
        };
        (!output.status.success())
            .then(|| String::from_utf8_lossy(&output.stderr).trim().to_string())
    }

    fn fixture(case: &str) {
        #[cfg(target_os = "linux")]
        if !matches!(
            case,
            "configuration" | "backend-refusal" | "engines-refusal"
        ) {
            if let Some(reason) = bubblewrap_unavailable() {
                assert!(
                    std::env::var_os("KAJI_REQUIRE_SHELL_SANDBOX").is_none(),
                    "KAJI_REQUIRE_SHELL_SANDBOX is set but bubblewrap cannot build a sandbox here: {reason}"
                );
                eprintln!(
                    "SKIPPED sandbox case {case}: bubblewrap cannot build a sandbox on this host ({reason}); set KAJI_REQUIRE_SHELL_SANDBOX=1 to fail instead"
                );
                return;
            }
        }
        let root = tempfile::Builder::new()
            .prefix("kaji-sandbox-")
            .tempdir_in(if cfg!(target_os = "macos") {
                "/private/tmp"
            } else {
                "/tmp"
            })
            .unwrap();
        std::fs::create_dir(root.path().join("home")).unwrap();
        std::fs::create_dir(root.path().join("config")).unwrap();
        std::fs::write(root.path().join("config/config.yaml"), "{}").unwrap();
        let startup = root.path().join("startup.sh");
        std::fs::write(&startup, "printf startup > \"$HOME/startup-ran\"\n").unwrap();
        std::fs::copy(&startup, root.path().join("home/.bash_profile")).unwrap();
        let executable = std::env::current_exe().unwrap();
        #[cfg(target_os = "macos")]
        let mut command = if case == "backend-refusal" {
            let mut command = Command::new("/usr/bin/sandbox-exec");
            command.args(["-p", "(version 1) (allow default) (deny process-exec (literal \"/usr/bin/sandbox-exec\"))"]);
            command.arg(&executable);
            command
        } else {
            Command::new(&executable)
        };
        #[cfg(target_os = "linux")]
        let mut command = {
            use std::os::unix::process::CommandExt;
            let mut command = Command::new(&executable);
            if matches!(case, "backend-refusal" | "engines-refusal") {
                unsafe {
                    command.pre_exec(|| {
                        let mut rules = [
                            libc::sock_filter {
                                code: (libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16,
                                jt: 0,
                                jf: 0,
                                k: 0,
                            },
                            libc::sock_filter {
                                code: (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16,
                                jt: 0,
                                jf: 1,
                                k: libc::SYS_socket as u32,
                            },
                            libc::sock_filter {
                                code: (libc::BPF_RET | libc::BPF_K) as u16,
                                jt: 0,
                                jf: 0,
                                k: libc::SECCOMP_RET_ERRNO | libc::EPERM as u32,
                            },
                            libc::sock_filter {
                                code: (libc::BPF_RET | libc::BPF_K) as u16,
                                jt: 0,
                                jf: 0,
                                k: libc::SECCOMP_RET_ALLOW,
                            },
                        ];
                        let program = libc::sock_fprog {
                            len: rules.len() as u16,
                            filter: rules.as_mut_ptr(),
                        };
                        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
                            || libc::prctl(
                                libc::PR_SET_SECCOMP,
                                libc::SECCOMP_MODE_FILTER,
                                &program as *const libc::sock_fprog,
                            ) != 0
                        {
                            return Err(std::io::Error::last_os_error());
                        }
                        Ok(())
                    });
                }
            }
            command
        };
        let result = command
            .args([
                "--exact",
                "native::isolated_fixture",
                "--ignored",
                "--nocapture",
            ])
            .env("KAJI_SANDBOX_FIXTURE", case)
            .env("KAJI_PATH_ROOT", root.path())
            .env("KAJI_MEMORY_DIR", root.path().join("memory"))
            .env("KAJI_DISABLE_KEYRING", "1")
            .env("KAJI_SHELL_SANDBOX", "workspace")
            .env("HOME", root.path().join("home"))
            .env("SHELL", "/bin/bash")
            .env("KAJI_SHELL", "/missing/host-shell")
            .env("BASH_ENV", &startup)
            .env("ENV", &startup)
            .env("FIXTURE_UNREGISTERED_SECRET", "fake-private-value")
            .env("OPENAI_API_KEY", "fake-provider-value")
            .env_remove("KAJI_STATE_MACHINE")
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "case {case}:\n{}\n{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(!root.path().join("home/startup-ran").exists());
    }

    #[test]
    fn workspace_and_private_temp_work_without_host_environment_or_profiles() {
        fixture("allowed");
    }

    #[test]
    fn outside_files_aliases_and_security_metadata_are_denied() {
        fixture("files");
    }

    #[test]
    fn tcp_unix_sockets_and_descendant_connections_are_denied() {
        fixture("network");
    }

    #[test]
    fn timeout_cancellation_and_background_jobs_are_cleaned_up() {
        fixture("cleanup");
    }

    #[test]
    fn invalid_configuration_and_missing_workspace_cannot_fall_back() {
        fixture("configuration");
    }

    #[test]
    fn refused_native_backend_cannot_retry_on_the_host() {
        fixture("backend-refusal");
    }

    #[test]
    fn both_agent_engines_enforce_the_sandbox_in_auto_mode() {
        fixture("engines");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn both_agent_engines_report_a_sandbox_that_cannot_start() {
        fixture("engines-refusal");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn developer_tools_run_and_network_failures_name_the_sandbox() {
        fixture("dev-tools");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn concurrent_jobs_cannot_remove_each_others_metadata_guards() {
        fixture("concurrency");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn dropped_jobs_kill_children_without_unmasking_metadata() {
        fixture("dropped-job");
    }

    async fn run(tool: &ShellTool, cwd: &Path, command: impl Into<String>) -> CallToolResult {
        tool.shell_with_cwd(
            ShellParams {
                command: command.into(),
                timeout_secs: Some(5),
                ..Default::default()
            },
            Some(cwd),
            Some("sandbox-fixture"),
            CancellationToken::new(),
        )
        .await
    }

    fn stdout(result: &CallToolResult) -> &str {
        result.structured_content.as_ref().unwrap()["stdout"]
            .as_str()
            .unwrap()
    }

    #[cfg(target_os = "linux")]
    fn text(result: &CallToolResult) -> String {
        result
            .content
            .iter()
            .filter_map(|content| content.as_text().map(|text| text.text.clone()))
            .collect()
    }

    fn assert_success(result: &CallToolResult) {
        assert_eq!(result.is_error, Some(false), "{result:?}");
        assert_eq!(result.structured_content.as_ref().unwrap()["exit_code"], 0);
    }

    fn quote(path: &Path) -> String {
        format!("'{}'", path.to_str().unwrap().replace('\'', "'\\''"))
    }

    #[tokio::test]
    #[ignore = "invoked only by the controlled subprocess fixtures"]
    async fn isolated_fixture() {
        let root = PathBuf::from(std::env::var_os("KAJI_PATH_ROOT").unwrap())
            .canonicalize()
            .unwrap();
        let cwd = root.join("project with 'quotes'\nand newline");
        std::fs::create_dir(&cwd).unwrap();
        std::fs::write(cwd.join("file"), "workspace-fixture").unwrap();
        let tool = ShellTool::new(true).unwrap();
        match std::env::var("KAJI_SANDBOX_FIXTURE").unwrap().as_str() {
            "allowed" => {
                let result = run(&tool, &cwd, "printf workspace > file; /bin/cat file; printf '\\n%s\\n%s\\n' \"$HOME\" \"$TMPDIR\"; printf temp > \"$TMPDIR/file\"; /bin/cat \"$TMPDIR/file\"; printf '\\n%s:%s:%s:%s:%s:%s\\n' \"${OPENAI_API_KEY-unset}\" \"${FIXTURE_UNREGISTERED_SECRET-unset}\" \"${BASH_ENV-unset}\" \"${ENV-unset}\" \"$AGENT_SESSION_ID\" \"$PATH\"; /bin/sh -c 'printf descendant'").await;
                assert_success(&result);
                let output: Vec<_> = stdout(&result).lines().collect();
                assert_eq!(output[0], "workspace");
                assert_eq!(output[3], "temp");
                let path = if cfg!(target_os = "macos") {
                    "/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin"
                } else {
                    "/usr/bin:/bin:/usr/sbin:/sbin"
                };
                assert_eq!(
                    output[4],
                    format!("unset:unset:unset:unset:sandbox-fixture:{path}")
                );
                assert_eq!(output[5], "descendant");
                assert!(
                    !Path::new(output[1]).exists(),
                    "private HOME must be removed"
                );
                assert!(
                    !Path::new(output[2]).exists(),
                    "private TMPDIR must be removed"
                );
                assert_eq!(
                    std::fs::read_to_string(cwd.join("file")).unwrap(),
                    "workspace"
                );
                assert_eq!(
                    std::env::var("FIXTURE_UNREGISTERED_SECRET").unwrap(),
                    "fake-private-value"
                );
            }
            "files" => {
                let secret = root.join("home/secret");
                std::fs::write(&secret, "private-fixture").unwrap();
                std::os::unix::fs::symlink(&secret, cwd.join("alias")).unwrap();
                std::os::unix::fs::symlink(root.join("home"), cwd.join("dir-alias")).unwrap();
                for command in [
                    format!("/bin/cat {}", quote(&secret)),
                    "/bin/cat ../home/secret".into(),
                    "/bin/cat alias".into(),
                    "/bin/sh -c '/bin/cat dir-alias/secret'".into(),
                    format!("printf changed > {}", quote(&secret)),
                    "printf changed > alias".into(),
                    "printf changed > dir-alias/new".into(),
                    format!("/bin/cp file {}", quote(&root.join("escaped"))),
                ] {
                    let result = run(&tool, &cwd, &command).await;
                    assert_eq!(result.is_error, Some(true), "{command}: {result:?}");
                    assert!(
                        result.structured_content.as_ref().unwrap()["stderr"]
                            .as_str()
                            .unwrap()
                            .contains(if cfg!(target_os = "macos") {
                                "Operation not permitted"
                            } else {
                                "No such file or directory"
                            })
                            || result.structured_content.as_ref().unwrap()["stderr"]
                                .as_str()
                                .unwrap()
                                .contains("Read-only file system"),
                        "{result:?}"
                    );
                    assert!(!stdout(&result).contains("private-fixture"));
                }
                for command in ["mkdir .git", "printf changed > .codex/new-policy"] {
                    assert_eq!(run(&tool, &cwd, command).await.is_error, Some(true));
                }
                for name in [".git", ".kaji", ".agents", ".codex"] {
                    assert!(
                        !cwd.join(name).exists(),
                        "absent protected paths must stay absent after cleanup"
                    );
                    std::fs::create_dir(cwd.join(name)).unwrap();
                    std::fs::write(cwd.join(name).join("policy"), "original").unwrap();
                    for command in [
                        format!("printf changed > {name}/policy"),
                        format!("/bin/mv {name} renamed"),
                    ] {
                        let result = run(&tool, &cwd, command).await;
                        assert_eq!(result.is_error, Some(true), "{name}: {result:?}");
                    }
                    assert_eq!(
                        std::fs::read_to_string(cwd.join(name).join("policy")).unwrap(),
                        "original"
                    );
                }
                assert_eq!(std::fs::read_to_string(secret).unwrap(), "private-fixture");
                assert!(!root.join("home/new").exists());
                assert!(!root.join("escaped").exists());
            }
            "network" => {
                let tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                let port = tcp.local_addr().unwrap().port();
                let socket = cwd.join("listener.sock");
                let unix = std::os::unix::net::UnixListener::bind(&socket).unwrap();
                let source = cwd.join("socket-probe.c");
                let probe = cwd.join("socket-probe");
                std::fs::write(&source, include_str!("fixtures/sandbox_socket_probe.c")).unwrap();
                assert!(Command::new("/usr/bin/cc")
                    .args(["-Wall", "-Werror"])
                    .arg(&source)
                    .arg("-o")
                    .arg(&probe)
                    .status()
                    .unwrap()
                    .success());
                assert!(Command::new(&probe)
                    .args(["tcp", &port.to_string()])
                    .status()
                    .unwrap()
                    .success());
                tcp.accept().unwrap();
                assert!(Command::new(&probe)
                    .arg("unix")
                    .arg(&socket)
                    .status()
                    .unwrap()
                    .success());
                unix.accept().unwrap();
                let udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
                let udp_port = udp.local_addr().unwrap().port();
                assert!(Command::new(&probe)
                    .args(["udp", &udp_port.to_string()])
                    .status()
                    .unwrap()
                    .success());
                udp.recv_from(&mut [0u8; 1]).unwrap();
                for command in [
                    format!("./socket-probe tcp {port}"),
                    format!("/bin/sh -c './socket-probe tcp {port}'"),
                    format!("./socket-probe unix {}", quote(&socket)),
                    format!("./socket-probe udp {udp_port}"),
                ] {
                    let result = run(&tool, &cwd, &command).await;
                    assert_eq!(result.is_error, Some(true), "{command}: {result:?}");
                    assert_eq!(
                        stdout(&result),
                        "socket-probe-started",
                        "the socket probe must actually execute"
                    );
                    assert!(
                        result.structured_content.as_ref().unwrap()["stderr"]
                            .as_str()
                            .unwrap()
                            .contains("Operation not permitted"),
                        "{result:?}"
                    );
                    assert!(!result.structured_content.as_ref().unwrap()["timed_out"]
                        .as_bool()
                        .unwrap_or(false));
                }
                tcp.set_nonblocking(true).unwrap();
                unix.set_nonblocking(true).unwrap();
                assert_eq!(
                    tcp.accept().unwrap_err().kind(),
                    std::io::ErrorKind::WouldBlock
                );
                assert_eq!(
                    unix.accept().unwrap_err().kind(),
                    std::io::ErrorKind::WouldBlock
                );
                udp.set_nonblocking(true).unwrap();
                assert_eq!(
                    udp.recv_from(&mut [0u8; 1]).unwrap_err().kind(),
                    std::io::ErrorKind::WouldBlock
                );
                #[cfg(target_os = "linux")]
                {
                    use std::os::linux::net::SocketAddrExt;
                    let name = format!("kaji-sandbox-{}", std::process::id());
                    let address =
                        std::os::unix::net::SocketAddr::from_abstract_name(name.as_bytes())
                            .unwrap();
                    let listener = std::os::unix::net::UnixListener::bind_addr(&address).unwrap();
                    assert!(Command::new(&probe)
                        .args(["abstract", &name])
                        .status()
                        .unwrap()
                        .success());
                    listener.accept().unwrap();
                    let result =
                        run(&tool, &cwd, format!("./socket-probe abstract '{name}'")).await;
                    assert_eq!(result.is_error, Some(true), "{result:?}");
                    assert_eq!(stdout(&result), "socket-probe-started");
                    listener.set_nonblocking(true).unwrap();
                    assert_eq!(
                        listener.accept().unwrap_err().kind(),
                        std::io::ErrorKind::WouldBlock
                    );
                }
            }
            "cleanup" => {
                for cancel in [false, true] {
                    let token = CancellationToken::new();
                    let task = tool.shell_with_cwd(ShellParams {
                        command: "printf '%s' \"$TMPDIR\" > scratch-path; (/bin/sleep 2; printf leaked > late-marker) & wait".into(),
                        timeout_secs: Some(1),
                        ..Default::default()
                    }, Some(&cwd), None, token.clone());
                    let cancel_task = async {
                        if cancel {
                            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                            token.cancel();
                        }
                    };
                    let (result, ()) = tokio::join!(task, cancel_task);
                    assert_eq!(result.is_error, Some(true), "{result:?}");
                    assert_eq!(
                        result.structured_content.as_ref().unwrap()["timed_out"]
                            .as_bool()
                            .unwrap_or(false),
                        !cancel
                    );
                    let scratch = std::fs::read_to_string(cwd.join("scratch-path")).unwrap();
                    assert!(!Path::new(&scratch).exists());
                    tokio::time::sleep(std::time::Duration::from_millis(2100)).await;
                    assert!(!cwd.join("late-marker").exists());
                }
                assert_success(
                    &run(
                        &tool,
                        &cwd,
                        "(/bin/sleep 1; printf leaked > late-marker) & printf done",
                    )
                    .await,
                );
                tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
                assert!(!cwd.join("late-marker").exists());
            }
            "dev-tools" => {
                assert!(Command::new("/usr/bin/git")
                    .args(["init", "-q"])
                    .current_dir(&cwd)
                    .status()
                    .unwrap()
                    .success());
                let mut commands = vec![
                    "/usr/bin/git status --short".to_string(),
                    "/usr/bin/python3 -c 'print(1)'".into(),
                    "uname -a".into(),
                ];
                for homebrew_tool in ["rg", "node", "npm"] {
                    if Path::new("/opt/homebrew/bin").join(homebrew_tool).exists() {
                        commands.push(format!("{homebrew_tool} --version"));
                    }
                }
                // xcrun shims start xcodebuild once per fresh private TMPDIR, which
                // alone can exceed the 5 s fixture budget on a loaded machine.
                for command in commands {
                    let result = tool
                        .shell_with_cwd(
                            ShellParams {
                                command,
                                timeout_secs: Some(60),
                                ..Default::default()
                            },
                            Some(&cwd),
                            None,
                            CancellationToken::new(),
                        )
                        .await;
                    assert_success(&result);
                }
                let result = run(&tool, &cwd, "/usr/bin/curl -sS https://example.com").await;
                assert_eq!(result.is_error, Some(true), "{result:?}");
                let text: String = result
                    .content
                    .iter()
                    .filter_map(|content| content.as_text().map(|text| text.text.clone()))
                    .collect();
                assert!(text.contains("KAJI_SHELL_SANDBOX=workspace"), "{text}");
                assert!(!text.contains("Auto configuration failed"), "{text}");
                // launchctl prints launchd jobs with their arguments and environment.
                for command in [
                    "/bin/launchctl list",
                    "/bin/launchctl print system",
                    "cp /bin/launchctl copied-launchctl && ./copied-launchctl list",
                ] {
                    let result = run(&tool, &cwd, command).await;
                    assert_eq!(result.is_error, Some(true), "{command}: {result:?}");
                }
                for openssl in ["/opt/homebrew/etc/openssl@3", "/opt/homebrew/etc/openssl@4"] {
                    let openssl = Path::new(openssl);
                    if !openssl.join("openssl.cnf").exists() {
                        continue;
                    }
                    let readable = run(
                        &tool,
                        &cwd,
                        format!(
                            "head -c 1 {} >/dev/null && head -c 1 {} >/dev/null",
                            quote(&openssl.join("openssl.cnf")),
                            quote(&openssl.join("cert.pem"))
                        ),
                    )
                    .await;
                    assert_success(&readable);
                    for unreadable in ["ls private", "ls misc", "head -c 1 ct_log_list.cnf"] {
                        let (program, name) = unreadable.rsplit_once(' ').unwrap();
                        let result = run(
                            &tool,
                            &cwd,
                            format!("{program} {}", quote(&openssl.join(name))),
                        )
                        .await;
                        assert_eq!(result.is_error, Some(true), "{unreadable}: {result:?}");
                    }
                }
                if Path::new("/opt/homebrew/bin/openssl").exists() {
                    let result = run(
                        &tool,
                        &cwd,
                        "/opt/homebrew/bin/openssl s_client -connect example.com:443 </dev/null",
                    )
                    .await;
                    assert_eq!(result.is_error, Some(true), "{result:?}");
                    let text: String = result
                        .content
                        .iter()
                        .filter_map(|content| content.as_text().map(|text| text.text.clone()))
                        .collect();
                    assert!(text.contains("KAJI_SHELL_SANDBOX=workspace"), "{text}");
                    assert!(!text.contains("openssl.cnf"), "{text}");
                }
            }
            "configuration" => {
                std::env::set_var("KAJI_SHELL", "/bin/bash");
                for cwd in [
                    None,
                    Some(root.join("home")),
                    Some(root.clone()),
                    Some(PathBuf::from("relative")),
                    Some(root.join("missing")),
                ] {
                    let result = tool
                        .shell_with_cwd(
                            ShellParams {
                                command: "printf escaped > should-not-exist".into(),
                                timeout_secs: Some(2),
                                ..Default::default()
                            },
                            cwd.as_deref(),
                            None,
                            CancellationToken::new(),
                        )
                        .await;
                    assert_eq!(result.is_error, Some(true), "{result:?}");
                }
                std::env::set_var("KAJI_SHELL_SANDBOX", "invalid");
                assert!(ShellTool::new(false).is_err());
                std::env::set_var("KAJI_SHELL_SANDBOX", "off");
                let result = run(
                    &tool,
                    &cwd,
                    format!("printf escaped > {}", quote(&root.join("escaped"))),
                )
                .await;
                assert_eq!(
                    result.is_error,
                    Some(true),
                    "the existing tool policy is immutable"
                );
                assert!(!root.join("escaped").exists());
            }
            "backend-refusal" => {
                std::env::set_var("KAJI_SHELL", "/bin/bash");
                let result = run(
                    &tool,
                    &cwd,
                    format!("printf escaped > {}", quote(&root.join("escaped"))),
                )
                .await;
                assert_eq!(result.is_error, Some(true), "{result:?}");
                assert!(!root.join("escaped").exists());
                #[cfg(target_os = "linux")]
                assert_reports_a_sandbox_that_cannot_start(&text(&result), Refused::AtStart);
            }
            "engines" => {
                for state_machine in [false, true] {
                    std::env::set_var("KAJI_STATE_MACHINE", if state_machine { "1" } else { "0" });
                    assert_engine(&root, &cwd, true).await;
                }
            }
            #[cfg(target_os = "linux")]
            "engines-refusal" => {
                for state_machine in [false, true] {
                    std::env::set_var("KAJI_STATE_MACHINE", if state_machine { "1" } else { "0" });
                    assert_engine(&root, &cwd, false).await;
                }
            }
            #[cfg(target_os = "linux")]
            "dropped-job" => {
                let mut job = Box::pin(
                    tool.shell_with_cwd(
                        ShellParams {
                            command:
                                "printf ready > ready; /bin/sleep 1; printf leaked > late-marker"
                                    .into(),
                            timeout_secs: Some(5),
                            ..Default::default()
                        },
                        Some(&cwd),
                        None,
                        CancellationToken::new(),
                    ),
                );
                tokio::select! {
                    result = &mut job => panic!("job ended before it could be dropped: {result:?}"),
                    result = tokio::time::timeout(std::time::Duration::from_secs(3), async {
                        while !cwd.join("ready").exists() { tokio::time::sleep(std::time::Duration::from_millis(10)).await; }
                    }) => result.unwrap(),
                }
                drop(job);
                tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
                assert!(!cwd.join("late-marker").exists());
                for name in [".git", ".kaji", ".agents", ".codex"] {
                    assert!(cwd.join(name).is_dir());
                }
                assert_success(&run(&tool, &cwd, "printf subsequent-job").await);
            }
            #[cfg(target_os = "linux")]
            "concurrency" => {
                let cancellation = CancellationToken::new();
                let first = tool.shell_with_cwd(
                    ShellParams {
                        command: "printf ready > ready; /bin/sleep 5".into(),
                        timeout_secs: Some(5),
                        ..Default::default()
                    },
                    Some(&cwd),
                    None,
                    cancellation.clone(),
                );
                let second = async {
                    tokio::time::timeout(std::time::Duration::from_secs(3), async {
                        while !cwd.join("ready").exists() {
                            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                        }
                    })
                    .await
                    .unwrap();
                    let result = run(&tool, &cwd, "printf escaped > concurrency-marker").await;
                    cancellation.cancel();
                    assert_eq!(result.is_error, Some(true), "{result:?}");
                    assert!(format!("{result:?}").contains("busy"));
                };
                let (result, ()) = tokio::join!(first, second);
                assert_eq!(result.is_error, Some(true));
                assert!(!cwd.join("concurrency-marker").exists());
                for name in [".git", ".kaji", ".agents", ".codex"] {
                    assert!(!cwd.join(name).exists());
                }
            }
            unknown => panic!("unknown fixture {unknown}"),
        }
        assert!(!root.join("home/startup-ran").exists());
    }

    struct ShellProvider {
        calls: std::sync::atomic::AtomicUsize,
        command: String,
    }

    #[async_trait::async_trait]
    impl kaji::providers::base::Provider for ShellProvider {
        fn get_name(&self) -> &str {
            "sandbox-fixture"
        }

        async fn stream(
            &self,
            _model: &kaji_providers::model::ModelConfig,
            _system: &str,
            _messages: &[kaji::conversation::message::Message],
            _tools: &[rmcp::model::Tool],
        ) -> Result<kaji::providers::base::MessageStream, kaji_providers::errors::ProviderError>
        {
            use kaji::conversation::message::Message;
            let message = if self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                Message::assistant().with_tool_request(
                    "sandbox-shell",
                    Ok(
                        rmcp::model::CallToolRequestParams::new("shell").with_arguments(
                            rmcp::object!({ "command": self.command, "timeout_secs": 5 }),
                        ),
                    ),
                )
            } else {
                Message::assistant().with_text("done")
            };
            Ok(kaji::providers::base::stream_from_single_message(
                message,
                kaji_providers::conversation::token_usage::ProviderUsage::new(
                    "fixture".into(),
                    Default::default(),
                ),
            ))
        }
    }

    /// Where the refusal comes from: the shell tool run directly fails at
    /// start; through an agent, the call is refused before it is approved.
    #[cfg(target_os = "linux")]
    #[derive(Clone, Copy)]
    enum Refused {
        AtStart,
        UpFront,
    }

    #[cfg(target_os = "linux")]
    fn assert_reports_a_sandbox_that_cannot_start(text: &str, refused: Refused) {
        assert!(
            text.contains(kaji::agents::platform_extensions::developer::sandbox::CANNOT_START),
            "{text}"
        );
        let (expected, never) = match refused {
            Refused::AtStart => ("the command was NOT run", "no shell command runs here"),
            Refused::UpFront => ("no shell command runs here", "the command was NOT run"),
        };
        assert!(text.contains(expected), "{text}");
        assert!(!text.contains(never), "{text}");
        assert!(text.contains("Cause: bwrap: "), "{text}");
        assert!(!text.contains("Command exited with code"), "{text}");
        assert!(!text.contains("This command ran in"), "{text}");
    }

    async fn assert_engine(root: &Path, cwd: &Path, sandbox_starts: bool) {
        use futures::StreamExt;
        use kaji::agents::{Agent, AgentConfig, ExtensionConfig, KajiPlatform, SessionConfig};
        use kaji::config::{permission::PermissionManager, KajiMode};
        use kaji::session::{session_manager::SessionType, SessionManager};
        let state = tempfile::tempdir_in(root).unwrap();
        let sessions = Arc::new(SessionManager::new(state.path().join("sessions")));
        let session = sessions
            .create_session(
                cwd.to_path_buf(),
                "sandbox".into(),
                SessionType::User,
                KajiMode::Auto,
            )
            .await
            .unwrap();
        let permissions = Arc::new(PermissionManager::new(state.path().join("permissions")));
        let mut config = AgentConfig::new(
            sessions.clone(),
            permissions,
            None,
            KajiMode::Auto,
            true,
            KajiPlatform::KajiCli,
        );
        config.use_login_shell_path = Some(true);
        let agent = Agent::with_config(config);
        agent
            .update_provider(
                Arc::new(ShellProvider {
                    calls: Default::default(),
                    command: format!(
                        "printf allowed > engine-worked; printf escaped > {}",
                        quote(&root.join("escaped"))
                    ),
                }),
                kaji_providers::model::ModelConfig::new("fixture"),
                &session.id,
            )
            .await
            .unwrap();
        agent
            .add_extension(
                ExtensionConfig::Platform {
                    name: "developer".into(),
                    description: String::new(),
                    display_name: None,
                    bundled: None,
                    available_tools: Vec::new(),
                },
                &session.id,
            )
            .await
            .unwrap();
        let stream = agent
            .reply(
                kaji::conversation::message::Message::user().with_text("sandbox fixture"),
                SessionConfig {
                    id: session.id.clone(),
                    schedule_id: None,
                    max_turns: Some(3),
                    retry_config: None,
                },
                None,
            )
            .await
            .unwrap();
        tokio::pin!(stream);
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            while let Some(event) = stream.next().await {
                event.unwrap();
            }
        })
        .await
        .unwrap();
        let events = sessions.session_events(&session.id).await.unwrap();
        if !sandbox_starts {
            assert!(!cwd.join("engine-worked").exists());
            assert!(!root.join("escaped").exists());
            #[cfg(target_os = "linux")]
            assert_reports_a_sandbox_that_cannot_start(
                &events
                    .iter()
                    .map(|event| event.payload_json.as_str())
                    .collect::<String>(),
                Refused::UpFront,
            );
            return;
        }
        let results: Vec<_> = events
            .iter()
            .filter(|event| event.kind == "tool_result")
            .collect();
        assert_eq!(results.len(), 1);
        let payload: serde_json::Value = serde_json::from_str(&results[0].payload_json).unwrap();
        assert_eq!(
            std::fs::read_to_string(cwd.join("engine-worked")).unwrap(),
            "allowed"
        );
        assert!(!root.join("escaped").exists());
        assert!(
            payload.to_string().contains(if cfg!(target_os = "macos") {
                "Operation not permitted"
            } else {
                "Read-only file system"
            }),
            "{payload}"
        );
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
#[tokio::test]
async fn requested_workspace_sandbox_refuses_unsupported_platforms() {
    use kaji::agents::platform_extensions::developer::shell::{ShellParams, ShellTool};
    let _guard = env_lock::lock_env([("KAJI_SHELL_SANDBOX", Some("workspace"))]);
    let root = tempfile::tempdir().unwrap();
    let tool = ShellTool::new(false).unwrap();
    let result = tool
        .shell_with_cwd(
            ShellParams {
                command: "echo escaped".into(),
                timeout_secs: Some(2),
                ..Default::default()
            },
            Some(root.path()),
            None,
            tokio_util::sync::CancellationToken::new(),
        )
        .await;
    assert_eq!(result.is_error, Some(true));
    assert!(format!("{result:?}").contains("requires native Linux or macOS"));
}
