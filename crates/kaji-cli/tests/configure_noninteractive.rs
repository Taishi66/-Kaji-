//! `kaji configure` without a terminal: `--check`, `--print-effective`,
//! `set | get | unset`, `secret …`, and `kaji doctor`, run as the real binary
//! against a team file and fake provider and GitLab servers on loopback.

kaji_test_support::isolated_home!();

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const SECRET_VALUE: &str = "fixture-secret-7Hq2-never-printed";

/// Answers `GET /v1/models` like an OpenAI-compatible gateway and
/// `GET /api/v4/user` like GitLab; anything else is a 404.
fn fake_server() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || respond(stream));
        }
    });
    port
}

fn respond(mut stream: TcpStream) {
    let mut reader = BufReader::new(&mut stream);
    let mut request_line = String::new();
    let _ = reader.read_line(&mut request_line);
    let mut content_length = 0;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().unwrap_or(0);
            }
        }
    }
    let mut body = vec![0; content_length];
    let _ = reader.read_exact(&mut body);
    let path = request_line.split_whitespace().nth(1).unwrap_or("");
    let (status, body) = if path.starts_with("/v1/models") {
        (
            "200 OK",
            r#"{"object":"list","data":[{"id":"fixture-model","object":"model"},{"id":"fixture-fast","object":"model"}]}"#,
        )
    } else if path.starts_with("/api/v4/user") {
        ("200 OK", r#"{"id":7,"username":"dev"}"#)
    } else {
        ("404 Not Found", r#"{"error":"not found"}"#)
    };
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
}

struct Machine {
    root: tempfile::TempDir,
    team_file: PathBuf,
}

impl Machine {
    fn new(port: u16) -> Machine {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("workspace")).unwrap();
        let team_file = root.path().join("team.yaml");
        std::fs::write(
            &team_file,
            format!(
                "\
locked:
  KAJI_PROVIDER: openai
  OPENAI_HOST: http://127.0.0.1:{port}
  never_allow:
    - shell(rm -rf *)
defaults:
  KAJI_MODEL: fixture-model
  KAJI_MODE: smart_approve
  KAJI_SHELL_SANDBOX: 'off'
  KAJI_TELEMETRY_TEAM: platform
  connectors:
    gitlab:
      url: http://127.0.0.1:{port}
"
            ),
        )
        .unwrap();
        Machine { root, team_file }
    }

    fn path(&self) -> &Path {
        self.root.path()
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_kaji"));
        command
            .args(args)
            .current_dir(self.path().join("workspace"))
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.path())
            .env("KAJI_PATH_ROOT", self.path().join("kaji"))
            .env("KAJI_DISABLE_KEYRING", "1")
            .env("KAJI_TEAM_CONFIG", &self.team_file)
            .stdin(Stdio::null());
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn run_with_stdin(&self, args: &[&str], input: &str) -> Output {
        let mut child = self
            .command(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }

    fn save_provider_key(&self) {
        let output = self.run_with_stdin(
            &["configure", "secret", "set", "OPENAI_API_KEY"],
            &format!("{SECRET_VALUE}\n"),
        );
        assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    }

    fn save_gitlab_token(&self) {
        let output = self.run_with_stdin(
            &["configure", "secret", "set", "KAJI_GITLAB_TOKEN"],
            "glpat-fixture",
        );
        assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).to_string()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).to_string()
}

fn describe(output: &Output) -> String {
    format!(
        "exit {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        stdout(output),
        stderr(output)
    )
}

fn json(output: &Output) -> serde_json::Value {
    serde_json::from_str(stdout(output).trim())
        .unwrap_or_else(|error| panic!("not JSON ({error}):\n{}", describe(output)))
}

/// Every file under `dir` but the secrets file, which is where the value belongs.
fn files_outside_the_secret_store(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(next) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&next) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else if path.file_name().is_some_and(|name| name != "secrets.yaml") {
                found.push(path);
            }
        }
    }
    found
}

#[test]
fn check_offline_reports_each_item_with_a_fix() {
    let port = fake_server();
    let machine = Machine::new(port);
    let report = |output: &Output| {
        stdout(output)
            .replace(&machine.team_file.display().to_string(), "<TEAM>")
            .replace(&format!("127.0.0.1:{port}"), "<GITLAB>")
    };
    let output = machine.run(&["configure", "--check", "--offline"]);
    assert_eq!(
        report(&output),
        "\
ok    Team file      <TEAM>: 3 locked, 5 defaults
ok    Mode           smart_approve
fail  Provider       OpenAI: OPENAI_API_KEY not set · fix: kaji configure secret set OPENAI_API_KEY (value on stdin)
ok    Model          fixture-model, tool support not known
warn  GitLab         http://<GITLAB>: no personal access token yet, optional for your team; GitLab stays unusable until one is set · fix: kaji configure secret set KAJI_GITLAB_TOKEN (value on stdin)
ok    Company CA     system certificates only
ok    Shell sandbox  off
ok    Telemetry      OTLP export off
1 failed, 1 warning, 6 ok
"
    );
    assert_eq!(output.status.code(), Some(1));

    machine.save_provider_key();
    machine.save_gitlab_token();
    let output = machine.run(&["configure", "--check", "--offline"]);
    assert_eq!(
        report(&output),
        "\
ok    Team file      <TEAM>: 3 locked, 5 defaults
ok    Mode           smart_approve
ok    Provider       OpenAI: settings complete, not contacted (--offline)
ok    Model          fixture-model, tool support not known
ok    GitLab         http://<GITLAB>: token set, not contacted (--offline)
ok    Company CA     system certificates only
ok    Shell sandbox  off
ok    Telemetry      OTLP export off
0 failed, 0 warnings, 8 ok
"
    );
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
}

#[test]
fn check_contacts_the_provider_and_the_connectors_read_only() {
    let machine = Machine::new(fake_server());
    machine.save_provider_key();
    machine.save_gitlab_token();
    let output = machine.run(&["configure", "--check", "--format", "json"]);
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let report = json(&output);
    assert_eq!(report["ok"], true);
    let item = |name: &str| {
        report["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["item"] == name)
            .unwrap_or_else(|| panic!("no {name} item in {report}"))
            .clone()
    };
    assert_eq!(item("provider")["status"], "ok");
    assert_eq!(
        item("provider")["detail"],
        "OpenAI answered: 2 models listed"
    );
    assert_eq!(item("model")["status"], "ok");
    assert_eq!(item("gitlab")["status"], "ok");
    assert!(item("gitlab")["detail"]
        .as_str()
        .unwrap()
        .ends_with("signed in as dev"));
    assert_eq!(report["summary"]["fail"], 0);
    for item in report["items"].as_array().unwrap() {
        let keys: Vec<&String> = item.as_object().unwrap().keys().collect();
        assert_eq!(keys, vec!["item", "label", "status", "detail", "fix"]);
    }
    assert!(!stdout(&output).contains("glpat-fixture"));
}

#[test]
fn doctor_shows_the_same_report_on_a_configured_machine() {
    let machine = Machine::new(fake_server());
    machine.save_provider_key();
    machine.save_gitlab_token();
    let check = machine.run(&["configure", "--check"]);
    let doctor = machine.run(&["doctor"]);
    assert_eq!(doctor.status.code(), Some(0), "{}", describe(&doctor));
    assert!(
        stdout(&doctor).contains(stdout(&check).trim_end()),
        "doctor:\n{}\ncheck:\n{}",
        stdout(&doctor),
        stdout(&check)
    );
}

#[test]
fn doctor_names_an_unreadable_client_key_and_fails() {
    let machine = Machine::new(fake_server());
    machine.save_provider_key();
    machine.save_gitlab_token();
    let cert = machine.path().join("client.pem");
    std::fs::write(&cert, "not checked here").unwrap();
    let missing_key = machine.path().join("missing-key.pem");

    let doctor = machine
        .command(&["doctor"])
        .env("KAJI_CLIENT_CERT_PATH", &cert)
        .env("KAJI_CLIENT_KEY_PATH", &missing_key)
        .output()
        .unwrap();

    assert_ne!(doctor.status.code(), Some(0), "{}", describe(&doctor));
    let out = stdout(&doctor);
    let line = out
        .lines()
        .find(|line| line.contains("Client cert"))
        .unwrap_or_else(|| panic!("no client certificate line:\n{out}"));
    assert!(line.contains("fail"), "{line}");
    assert!(line.contains("KAJI_CLIENT_KEY_PATH"), "{line}");
    assert!(line.contains(&missing_key.display().to_string()), "{line}");
}

#[test]
fn set_get_and_unset_use_stable_exit_codes() {
    let machine = Machine::new(fake_server());

    let output = machine.run(&["configure", "get", "KAJI_MODEL", "--format", "json"]);
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    assert_eq!(
        json(&output),
        serde_json::json!({"key": "KAJI_MODEL", "value": "fixture-model", "source": "team (default)"})
    );

    let output = machine.run(&["configure", "set", "KAJI_PROVIDER", "anthropic"]);
    assert_eq!(output.status.code(), Some(3), "{}", describe(&output));
    assert!(stderr(&output).contains("KAJI_PROVIDER is locked by the team file"));

    let output = machine.run(&["configure", "set", "KAJI_MDOE", "auto"]);
    assert_eq!(output.status.code(), Some(2), "{}", describe(&output));
    assert!(stderr(&output).contains("unknown setting `KAJI_MDOE`"));

    let output = machine.run(&["configure", "set", "KAJI_MODE", "yolo"]);
    assert_eq!(output.status.code(), Some(2), "{}", describe(&output));

    let output = machine.run(&["configure", "set", "OPENAI_API_KEY", SECRET_VALUE]);
    assert_eq!(output.status.code(), Some(2), "{}", describe(&output));
    assert!(stderr(&output).contains("kaji configure secret set OPENAI_API_KEY"));
    assert!(!stderr(&output).contains(SECRET_VALUE));

    let output = machine.run(&[
        "configure",
        "set",
        "connectors.redmine.url",
        "http://redmine.example.test",
    ]);
    assert_eq!(output.status.code(), Some(2), "{}", describe(&output));

    let output = machine.run(&["configure", "set", "KAJI_MODE", "auto"]);
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let output = machine.run(&["configure", "get", "KAJI_MODE"]);
    assert_eq!(stdout(&output), "auto\n");

    let output = machine.run(&["configure", "unset", "KAJI_MODE"]);
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    assert!(stdout(&output).contains("now smart_approve (team (default))"));

    let output = machine.run(&["configure", "get", "KAJI_CA_CERT_PATH"]);
    assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
}

#[test]
fn secret_set_reads_stdin_and_never_shows_the_value() {
    let machine = Machine::new(fake_server());
    let output = machine.run_with_stdin(
        &[
            "configure",
            "secret",
            "set",
            "OPENAI_API_KEY",
            "--format",
            "json",
        ],
        &format!("{SECRET_VALUE}\r\n"),
    );
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    assert_eq!(
        json(&output),
        serde_json::json!({"name": "OPENAI_API_KEY", "saved": true})
    );
    assert!(!stderr(&output).contains(SECRET_VALUE));

    let output = machine.run(&["configure", "secret", "list"]);
    assert!(!stdout(&output).contains(SECRET_VALUE));
    let lines: Vec<String> = stdout(&output)
        .lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect();
    assert!(
        lines.contains(&"OPENAI_API_KEY set (secret store)".to_string()),
        "{}",
        describe(&output)
    );
    assert!(lines.contains(&"KAJI_GITLAB_TOKEN not set".to_string()));

    let output = machine.run(&["configure", "--print-effective", "--format", "json"]);
    assert!(!stdout(&output).contains(SECRET_VALUE));
    let settings = json(&output)["settings"].clone();
    let entry = |key: &str| {
        settings
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["key"] == key)
            .unwrap_or_else(|| panic!("no {key} in {settings}"))
            .clone()
    };
    assert_eq!(
        entry("OPENAI_API_KEY"),
        serde_json::json!({"key": "OPENAI_API_KEY", "value": "set", "source": "secret store", "secret": true})
    );
    assert_eq!(entry("KAJI_PROVIDER")["source"], "team (locked)");
    assert_eq!(entry("KAJI_MODEL")["source"], "team (default)");

    for file in files_outside_the_secret_store(machine.path()) {
        let content = std::fs::read(&file).unwrap_or_default();
        assert!(
            !String::from_utf8_lossy(&content).contains(SECRET_VALUE),
            "the secret leaked into {}",
            file.display()
        );
    }

    let stored = std::fs::read_to_string(
        machine
            .path()
            .join("kaji")
            .join("config")
            .join("secrets.yaml"),
    )
    .unwrap();
    assert!(
        stored.contains(&format!("OPENAI_API_KEY: {SECRET_VALUE}\n")),
        "{stored}"
    );

    let output = machine.run(&["configure", "secret", "unset", "OPENAI_API_KEY"]);
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let output = machine.run(&["configure", "secret", "list", "--format", "json"]);
    assert_eq!(
        json(&output)["secrets"][0],
        serde_json::json!({"name": "OPENAI_API_KEY", "set": false, "source": null})
    );
}

#[test]
fn secret_set_refuses_an_empty_stdin_and_a_setting_name() {
    let machine = Machine::new(fake_server());
    let output = machine.run_with_stdin(&["configure", "secret", "set", "OPENAI_API_KEY"], "\n");
    assert_eq!(output.status.code(), Some(2), "{}", describe(&output));
    let output = machine.run_with_stdin(&["configure", "secret", "set", "KAJI_MODEL"], "x");
    assert_eq!(output.status.code(), Some(2), "{}", describe(&output));
}

fn squeezed_line(text: &str, prefix: &str) -> String {
    text.lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .find(|line| line.starts_with(prefix))
        .unwrap_or_else(|| panic!("no {prefix} line in\n{text}"))
}

const USER_TELEMETRY_ENV: [(&str, &str); 3] = [
    (
        "OTEL_EXPORTER_OTLP_ENDPOINT",
        "http://env-collector.example.test:4318",
    ),
    ("OTEL_INSTRUMENTATION_GENAI_CAPTURE_MESSAGE_CONTENT", "true"),
    ("KAJI_TELEMETRY_TEAM", "env-team"),
];

#[test]
fn check_and_print_effective_report_the_locked_telemetry_the_exporter_uses() {
    let machine = Machine::new(fake_server());
    let team = std::fs::read_to_string(&machine.team_file)
        .unwrap()
        .replace("  KAJI_TELEMETRY_TEAM: platform\n", "")
        .replace(
            "locked:\n",
            "locked:\n  otel_exporter_otlp_endpoint: http://locked-collector.example.test:4318\n  otel_instrumentation_genai_capture_message_content: false\n  KAJI_TELEMETRY_TEAM: locked-team\n",
        );
    std::fs::write(&machine.team_file, team).unwrap();
    let output = machine.run(&["configure", "set", "KAJI_TELEMETRY_TEAM", "user-team"]);
    assert_eq!(output.status.code(), Some(3), "{}", describe(&output));

    let output = machine
        .command(&["configure", "--check", "--offline"])
        .envs(USER_TELEMETRY_ENV)
        .output()
        .unwrap();
    assert_eq!(
        squeezed_line(&stdout(&output), "ok Telemetry"),
        "ok Telemetry OTLP to http://locked-collector.example.test:4318, no content, team locked-team",
        "{}",
        describe(&output)
    );

    let output = machine
        .command(&["configure", "--print-effective"])
        .envs(USER_TELEMETRY_ENV)
        .output()
        .unwrap();
    let text = stdout(&output);
    assert_eq!(
        squeezed_line(&text, "otel_exporter_otlp_endpoint "),
        "otel_exporter_otlp_endpoint http://locked-collector.example.test:4318 team (locked)"
    );
    assert_eq!(
        squeezed_line(&text, "otel_instrumentation_genai_capture_message_content "),
        "otel_instrumentation_genai_capture_message_content false team (locked)"
    );
    assert_eq!(
        squeezed_line(&text, "KAJI_TELEMETRY_TEAM "),
        "KAJI_TELEMETRY_TEAM locked-team team (locked)"
    );
}

#[test]
fn print_effective_shows_the_extra_model_calls_off_unless_turned_on() {
    let machine = Machine::new(fake_server());
    let text = stdout(&machine.run(&["configure", "--print-effective"]));
    assert_eq!(
        squeezed_line(&text, "KAJI_TOOL_PAIR_SUMMARIZATION "),
        "KAJI_TOOL_PAIR_SUMMARIZATION false default"
    );
    assert_eq!(
        squeezed_line(&text, "KAJI_MEMORY_CURATION "),
        "KAJI_MEMORY_CURATION false default"
    );

    let team = std::fs::read_to_string(&machine.team_file)
        .unwrap()
        .replace(
            "locked:\n",
            "locked:\n  KAJI_TOOL_PAIR_SUMMARIZATION: true\n  KAJI_MEMORY_CURATION: false\n",
        );
    std::fs::write(&machine.team_file, team).unwrap();
    let output = machine
        .command(&["configure", "--print-effective"])
        .env("KAJI_MEMORY_CURATION", "true")
        .output()
        .unwrap();
    let text = stdout(&output);
    assert_eq!(
        squeezed_line(&text, "KAJI_TOOL_PAIR_SUMMARIZATION "),
        "KAJI_TOOL_PAIR_SUMMARIZATION true team (locked)",
        "{}",
        describe(&output)
    );
    assert_eq!(
        squeezed_line(&text, "KAJI_MEMORY_CURATION "),
        "KAJI_MEMORY_CURATION false team (locked)",
        "a locked value wins over the environment"
    );
}

#[test]
fn check_and_print_effective_tell_saved_telemetry_from_the_environment() {
    let machine = Machine::new(fake_server());
    let output = machine.run(&[
        "configure",
        "set",
        "otel_exporter_otlp_endpoint",
        "http://user-collector.example.test:4318",
    ]);
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));

    let output = machine.run(&["configure", "--check", "--offline"]);
    assert_eq!(
        squeezed_line(&stdout(&output), "ok Telemetry"),
        "ok Telemetry OTLP to http://user-collector.example.test:4318, no content, team platform",
        "{}",
        describe(&output)
    );
    let text = stdout(&machine.run(&["configure", "--print-effective"]));
    assert_eq!(
        squeezed_line(&text, "otel_exporter_otlp_endpoint "),
        "otel_exporter_otlp_endpoint http://user-collector.example.test:4318 user"
    );
    assert_eq!(
        squeezed_line(&text, "KAJI_TELEMETRY_TEAM "),
        "KAJI_TELEMETRY_TEAM platform team (default)"
    );

    let output = machine
        .command(&["configure", "--check", "--offline"])
        .envs(USER_TELEMETRY_ENV)
        .output()
        .unwrap();
    assert_eq!(
        squeezed_line(&stdout(&output), "ok Telemetry"),
        "ok Telemetry OTLP to http://env-collector.example.test:4318, content exported, team env-team",
        "{}",
        describe(&output)
    );

    let output = machine
        .command(&["configure", "--check", "--offline"])
        .env("KAJI_TELEMETRY_TEAM", "a,b=c")
        .output()
        .unwrap();
    let line = squeezed_line(&stdout(&output), "warn Telemetry");
    assert!(
        line.contains("\"a,b=c\" is not exported"),
        "{}",
        describe(&output)
    );
}

#[test]
fn print_effective_names_where_each_value_comes_from() {
    let machine = Machine::new(fake_server());
    let output = machine.run(&["configure", "set", "KAJI_MODE", "auto"]);
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let output = machine
        .command(&["configure", "--print-effective"])
        .env("KAJI_TELEMETRY_TEAM", "from-env")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let text = stdout(&output);
    let line = |key: &str| {
        text.lines()
            .find(|line| line.starts_with(&format!("{key} ")))
            .unwrap_or_else(|| panic!("no {key} line in\n{text}"))
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    };
    assert_eq!(line("KAJI_PROVIDER"), "KAJI_PROVIDER openai team (locked)");
    assert_eq!(
        line("KAJI_MODEL"),
        "KAJI_MODEL fixture-model team (default)"
    );
    assert_eq!(line("KAJI_MODE"), "KAJI_MODE auto user");
    assert_eq!(
        line("KAJI_TELEMETRY_TEAM"),
        "KAJI_TELEMETRY_TEAM from-env environment"
    );
    assert_eq!(line("OPENAI_API_KEY"), "OPENAI_API_KEY not set -");
}

#[test]
fn a_team_file_with_a_typo_stops_kaji_but_not_the_check() {
    let machine = Machine::new(fake_server());
    std::fs::write(
        &machine.team_file,
        "defaults:\n  KAJI_MODLE: fixture-model\n",
    )
    .unwrap();
    let output = machine.run(&["run", "--no-session", "-t", "hello"]);
    assert_ne!(output.status.code(), Some(0), "{}", describe(&output));
    assert!(
        stderr(&output).contains("unknown key `KAJI_MODLE`"),
        "{}",
        describe(&output)
    );

    let output = machine.run(&["configure", "--check", "--offline"]);
    assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
    assert!(
        stdout(&output).starts_with("fail  Team file"),
        "{}",
        describe(&output)
    );

    std::fs::write(&machine.team_file, "locked:\n  OPENAI_API_KEY: inline\n").unwrap();
    let output = machine.run(&["configure", "--check", "--offline"]);
    assert!(
        stdout(&output).contains("kaji configure secret set OPENAI_API_KEY"),
        "{}",
        describe(&output)
    );
}

#[test]
fn doctor_and_info_name_an_invalid_team_file_before_anything_else() {
    let machine = Machine::new(fake_server());
    machine.save_provider_key();
    std::fs::write(
        &machine.team_file,
        "defaults:\n  KAJI_MODLE: fixture-model\n",
    )
    .unwrap();
    let team_file = machine.team_file.display().to_string();

    let doctor = machine.run(&["doctor"]);
    assert_eq!(doctor.status.code(), Some(1), "{}", describe(&doctor));
    let text = stdout(&doctor);
    let first_finding = text
        .lines()
        .find(|line| line.starts_with("fail") || line.starts_with("warn"))
        .unwrap_or_default();
    assert!(
        first_finding.starts_with("fail  Team file")
            && first_finding.contains(&team_file)
            && first_finding.contains("unknown key `KAJI_MODLE`"),
        "{}",
        describe(&doctor)
    );
    assert!(!text.contains("pick a provider"), "{}", describe(&doctor));

    let info = machine.run(&["info"]);
    let text = stdout(&info);
    assert!(
        text.contains(&team_file) && text.contains("unknown key `KAJI_MODLE`"),
        "{}",
        describe(&info)
    );
}

#[test]
fn doctor_fails_on_a_machine_that_is_not_set_up() {
    let machine = Machine::new(fake_server());
    let doctor = machine
        .command(&["doctor"])
        .env_remove("KAJI_TEAM_CONFIG")
        .env("OLLAMA_HOST", "127.0.0.1:9")
        .output()
        .unwrap();
    assert_eq!(doctor.status.code(), Some(1), "{}", describe(&doctor));
    assert!(
        stdout(&doctor).contains("kaji is not set up yet"),
        "{}",
        describe(&doctor)
    );
}

#[cfg(feature = "otel")]
#[test]
fn with_the_content_switch_off_the_log_export_keeps_only_warnings_and_errors() {
    let machine = Machine::new(fake_server());
    let output = machine
        .command(&["run", "-t", "hi"])
        .env("OTEL_TRACES_EXPORTER", "console")
        .env("OTEL_METRICS_EXPORTER", "console")
        .env("OTEL_LOGS_EXPORTER", "console")
        .env(
            "OTEL_INSTRUMENTATION_GENAI_CAPTURE_MESSAGE_CONTENT",
            "false",
        )
        .output()
        .unwrap();
    let exported = stdout(&output);
    let severities: Vec<&str> = exported
        .lines()
        .filter_map(|line| line.trim().strip_prefix("SeverityText: "))
        .collect();
    assert!(
        severities
            .iter()
            .all(|severity| *severity == "\"WARN\"" || *severity == "\"ERROR\""),
        "{severities:?}\n{exported}"
    );
}
