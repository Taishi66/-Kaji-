kaji_test_support::isolated_home!();

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

const ENGINES: [&str; 2] = ["0", "1"];

#[derive(Clone, Copy)]
enum Reply {
    Text,
    ToolCall,
    Unauthorized,
}

fn read_request(stream: &mut TcpStream) {
    let mut reader = BufReader::new(stream);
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
}

fn respond(mut stream: TcpStream, reply: Reply) {
    read_request(&mut stream);
    let response = match reply {
        Reply::Text => {
            let chunk = |delta: &str, finish: &str| {
                format!(
                    "data: {{\"id\":\"fx\",\"object\":\"chat.completion.chunk\",\"created\":1,\
                     \"model\":\"fixture-model\",\"choices\":[{{\"index\":0,\"delta\":{delta},\
                     \"finish_reason\":{finish}}}],\"usage\":{{\"prompt_tokens\":1,\
                     \"completion_tokens\":1,\"total_tokens\":2}}}}\n\n"
                )
            };
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{}{}data: [DONE]\n\n",
                chunk(r#"{"role":"assistant","content":"fixture reply"}"#, "null"),
                chunk("{}", r#""stop""#),
            )
        }
        Reply::ToolCall => {
            let chunk = |delta: &str, finish: &str| {
                format!(
                    "data: {{\"id\":\"fx\",\"object\":\"chat.completion.chunk\",\"created\":1,\
                     \"model\":\"fixture-model\",\"choices\":[{{\"index\":0,\"delta\":{delta},\
                     \"finish_reason\":{finish}}}],\"usage\":{{\"prompt_tokens\":1,\
                     \"completion_tokens\":1,\"total_tokens\":2}}}}\n\n"
                )
            };
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{}{}data: [DONE]\n\n",
                chunk(
                    r#"{"role":"assistant","tool_calls":[{"index":0,"id":"call_fx","type":"function","function":{"name":"nowhere__nothing","arguments":"{}"}}]}"#,
                    "null"
                ),
                chunk("{}", r#""tool_calls""#),
            )
        }
        Reply::Unauthorized => {
            let body = r#"{"error":{"message":"Incorrect API key provided","type":"fixture"}}"#;
            format!(
                "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
        }
    };
    let _ = stream.write_all(response.as_bytes());
}

fn run_kaji(reply: Reply, format: &str, engine: &str) -> Output {
    run_kaji_with(reply, format, engine, &[], "auto").0
}

/// Runs `kaji run` against a fixture server; also returns how many requests
/// reached the model.
fn run_kaji_with(
    reply: Reply,
    format: &str,
    engine: &str,
    extra_args: &[&str],
    mode: &str,
) -> (Output, usize) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let requests = Arc::new(AtomicUsize::new(0));
    let counted = requests.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            counted.fetch_add(1, Ordering::SeqCst);
            std::thread::spawn(move || respond(stream, reply));
        }
    });
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_kaji"))
        .args([
            "run",
            "--no-session",
            "--no-profile",
            "-t",
            "say hello",
            "--output-format",
            format,
        ])
        .args(extra_args)
        .current_dir(&workspace)
        .env("HOME", root.path())
        .env("KAJI_PATH_ROOT", root.path().join("kaji"))
        .env("KAJI_MEMORY_DIR", root.path().join("memory"))
        .env("KAJI_DISABLE_KEYRING", "1")
        .env("KAJI_PROVIDER", "openai")
        .env("KAJI_MODEL", "fixture-model")
        .env("OPENAI_HOST", format!("http://127.0.0.1:{port}"))
        .env("OPENAI_BASE_URL", format!("http://127.0.0.1:{port}/v1"))
        .env("OPENAI_API_KEY", "fake-local-fixture-key")
        .env("KAJI_MODE", mode)
        .env("KAJI_STATE_MACHINE", engine)
        .env_remove("KAJI_PROFILE")
        .env_remove("KAJI_MAX_TURNS")
        .output()
        .unwrap();
    (output, requests.load(Ordering::SeqCst))
}

fn stdout_json_lines(output: &Output) -> Vec<serde_json::Value> {
    let stdout = String::from_utf8(output.stdout.clone()).unwrap();
    stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            serde_json::from_str(line).unwrap_or_else(|error| {
                panic!("stdout line is not JSON ({error}): {line:?}\nstdout:\n{stdout}")
            })
        })
        .collect()
}

fn stdout_json_document(output: &Output) -> serde_json::Value {
    let stdout = String::from_utf8(output.stdout.clone()).unwrap();
    serde_json::from_str(&stdout).unwrap_or_else(|error| {
        panic!(
            "stdout is not one JSON document ({error}):\n{stdout}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

#[test]
fn json_output_is_a_single_document_on_success() {
    for engine in ENGINES {
        let output = run_kaji(Reply::Text, "json", engine);
        assert!(output.status.success(), "{output:?}");
        let document = stdout_json_document(&output);
        assert_eq!(document["metadata"]["status"], "completed");
        assert!(document.get("error").is_none());
    }
}

#[test]
fn json_output_reports_errors_on_stdout_with_a_failing_exit_code() {
    for engine in ENGINES {
        let output = run_kaji(Reply::Unauthorized, "json", engine);
        assert!(!output.status.success(), "{output:?}");
        let document = stdout_json_document(&output);
        assert_eq!(document["metadata"]["status"], "error");
        assert!(document["error"]
            .as_str()
            .unwrap()
            .contains("Incorrect API key provided"));
    }
}

#[test]
fn stream_json_output_is_json_lines_on_success() {
    for engine in ENGINES {
        let output = run_kaji(Reply::Text, "stream-json", engine);
        assert!(output.status.success(), "{output:?}");
        let events = stdout_json_lines(&output);
        assert_eq!(events.last().unwrap()["type"], "complete");
    }
}

#[test]
fn stream_json_output_ends_with_one_error_event_on_failure() {
    for engine in ENGINES {
        let output = run_kaji(Reply::Unauthorized, "stream-json", engine);
        assert!(!output.status.success(), "{output:?}");
        let events = stdout_json_lines(&output);
        let errors: Vec<_> = events
            .iter()
            .filter(|event| event["type"] == "error")
            .collect();
        assert_eq!(errors.len(), 1, "{events:?}");
        assert_eq!(events.last().unwrap()["type"], "error");
    }
}

#[test]
fn a_run_that_reaches_max_turns_says_so_and_fails_with_its_own_code() {
    for engine in ENGINES {
        let (output, _) = run_kaji_with(
            Reply::ToolCall,
            "json",
            engine,
            &["--max-turns", "1"],
            "auto",
        );
        assert_eq!(output.status.code(), Some(3), "engine {engine}: {output:?}");
        let document = stdout_json_document(&output);
        assert_eq!(
            document["metadata"]["status"], "max_turns",
            "engine {engine}"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("limit of 1 turns"),
            "engine {engine}: {stderr}"
        );
        assert!(stderr.contains("--max-turns"), "engine {engine}: {stderr}");
        assert!(!stderr.contains("kaji report"), "engine {engine}: {stderr}");

        let (output, _) = run_kaji_with(
            Reply::ToolCall,
            "text",
            engine,
            &["--max-turns", "1"],
            "auto",
        );
        assert_eq!(output.status.code(), Some(3), "engine {engine}: {output:?}");
        assert!(String::from_utf8_lossy(&output.stderr).contains("--max-turns"));
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            !stdout.contains("Would you like me to continue"),
            "engine {engine}: a script gets no question to answer: {stdout}"
        );
    }
}

#[test]
fn approve_mode_is_refused_before_the_model_is_called() {
    for engine in ENGINES {
        let (output, requests) = run_kaji_with(Reply::Text, "text", engine, &[], "approve");
        assert_eq!(requests, 0, "engine {engine}: {output:?}");
        assert_eq!(output.status.code(), Some(1), "engine {engine}: {output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("\"approve\""), "engine {engine}: {stderr}");
        assert!(
            stderr.contains("KAJI_MODE=auto"),
            "engine {engine}: {stderr}"
        );
        assert!(stderr.contains("kaji session"), "engine {engine}: {stderr}");
        assert!(!stderr.contains("KajiMode"), "engine {engine}: {stderr}");
    }
}
