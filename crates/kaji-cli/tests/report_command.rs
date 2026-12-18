kaji_test_support::isolated_home!();

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, Output};

const HINT: &str = "Run `kaji report` to write a diagnostic report.";
const PROMPT: &str = "PROMPT-walrus-58 summarize my diary";
const FIXTURE_KEY: &str = "sk-fixture-0123456789abcdef";

fn unauthorized(mut stream: TcpStream) {
    let mut reader = BufReader::new(&mut stream);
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
    let body = r#"{"error":{"message":"Incorrect API key provided","type":"fixture"}}"#;
    let _ = stream.write_all(
        format!(
            "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .as_bytes(),
    );
}

fn kaji(root: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_kaji"));
    command
        .args(args)
        .current_dir(root)
        .env("HOME", root)
        .env("KAJI_PATH_ROOT", root.join("kaji"))
        .env("KAJI_MEMORY_DIR", root.join("memory"))
        .env("KAJI_DISABLE_KEYRING", "1")
        .env_remove("KAJI_PROFILE")
        .env_remove("KAJI_TEAM_CONFIG");
    command
}

fn failing_run(root: &Path, engine: &str) -> Output {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || unauthorized(stream));
        }
    });
    kaji(root, &["run", "--no-profile", "-t", PROMPT])
        .env("KAJI_PROVIDER", "openai")
        .env("KAJI_MODEL", "fixture-model")
        .env("OPENAI_HOST", format!("http://127.0.0.1:{port}"))
        .env("OPENAI_BASE_URL", format!("http://127.0.0.1:{port}/v1"))
        .env("OPENAI_API_KEY", FIXTURE_KEY)
        .env("KAJI_MODE", "auto")
        .env("KAJI_STATE_MACHINE", engine)
        .output()
        .unwrap()
}

fn report(root: &Path, extra: &[&str]) -> (Output, String) {
    let output_path = root.join("report.md");
    let mut args = vec!["report", "--output", output_path.to_str().unwrap()];
    args.extend_from_slice(extra);
    let output = kaji(root, &args).output().unwrap();
    let markdown = std::fs::read_to_string(&output_path).unwrap_or_default();
    (output, markdown)
}

#[test]
fn a_failed_run_points_at_the_report_which_names_the_error_and_nothing_else() {
    for engine in ["0", "1"] {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();

        let run = failing_run(root, engine);
        assert!(!run.status.success(), "{run:?}");
        let stderr = String::from_utf8_lossy(&run.stderr);
        assert!(stderr.contains(HINT), "engine {engine}: {stderr}");

        let (output, markdown) = report(root, &["--json"]);
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let printed: Vec<&str> = stdout.lines().collect();
        assert_eq!(printed.len(), 2, "{stdout}");
        assert!(printed.iter().all(|path| Path::new(path).is_absolute()));
        assert!(
            markdown.contains("| provider_error |"),
            "engine {engine}:\n{markdown}"
        );
        assert!(markdown.contains("answered 401"), "{markdown}");
        let json = std::fs::read_to_string(root.join("report.json")).unwrap();
        for text in [&markdown, &json] {
            for forbidden in [
                PROMPT,
                "walrus",
                FIXTURE_KEY,
                "127.0.0.1",
                "Incorrect API key",
            ] {
                assert!(!text.contains(forbidden), "{forbidden} in:\n{text}");
            }
            assert!(
                !text.contains(root.to_str().unwrap()),
                "home path in:\n{text}"
            );
        }
    }
}

#[test]
fn the_report_is_written_when_the_config_and_team_file_are_broken() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let config_dir = root.join("kaji").join("config");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(config_dir.join("config.yaml"), "KAJI_PROVIDER: [unclosed\n").unwrap();
    let team = root.join("team.yaml");
    std::fs::write(&team, "locked: [not a mapping\n").unwrap();

    let run = kaji(root, &["run", "-t", "hello"])
        .env("KAJI_TEAM_CONFIG", &team)
        .output()
        .unwrap();
    assert!(!run.status.success());
    assert!(String::from_utf8_lossy(&run.stderr).contains(HINT));

    let output_path = root.join("broken.md");
    let output = kaji(root, &["report", "--output", output_path.to_str().unwrap()])
        .env("KAJI_TEAM_CONFIG", &team)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let markdown = std::fs::read_to_string(&output_path).unwrap();
    assert!(
        markdown.contains("| Team file | refused (see doctor) |"),
        "{markdown}"
    );
    assert!(markdown.contains("| config_error |"), "{markdown}");
    assert!(markdown.contains("## kaji doctor (offline)"), "{markdown}");
}

fn journal_lines(root: &Path) -> Vec<String> {
    fn walk(dir: &Path, found: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, found);
            } else if path
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("errors"))
            {
                let text = std::fs::read_to_string(&path).unwrap_or_default();
                found.extend(text.lines().map(str::to_string));
            }
        }
    }
    let mut found = Vec::new();
    walk(root, &mut found);
    found
}

/// A failed check is the answer `kaji configure --check` was asked for, not
/// an error of the command.
#[test]
fn a_check_that_finds_a_problem_is_not_a_command_error() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let check = kaji(root, &["configure", "--check", "--offline"])
        .env_remove("KAJI_PROVIDER")
        .env_remove("KAJI_MODEL")
        .output()
        .unwrap();
    assert!(!check.status.success(), "{check:?}");
    let lines = journal_lines(root);
    assert!(
        lines.iter().all(|line| !line.contains("command_error")),
        "{lines:?}"
    );
}
