//! A model starts a server in the background, reads only its new log lines,
//! and stops it: the whole process group is gone afterwards.

#![cfg(unix)]

kaji_test_support::isolated_home!();

mod background_process_support;

use std::io::{Read, Write};
use std::time::{Duration, Instant};

use background_process_support::{
    delayed, engine_env, group_alive, group_gone_within, pid_in, result_text, step, Harness,
};
use kaji::agents::platform_extensions::developer::process::{ProcessAction, ProcessParams};
use kaji::agents::platform_extensions::developer::shell::{ShellParams, ShellTool};
use kaji::config::KajiMode;
use rmcp::object;
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

const TICKER: &str = "echo ready; i=0; while :; do i=$((i+1)); echo tick $i; sleep 0.05; done";

fn ticks(text: &str) -> Vec<u64> {
    text.lines()
        .filter_map(|line| line.strip_prefix("tick "))
        .map(|number| number.parse().unwrap())
        .collect()
}

async fn assert_model_runs_a_server_in_the_background(engine: Option<&str>) {
    let memory = TempDir::new().unwrap();
    let _env = engine_env(engine, &memory);
    let read = || object!({ "action": "read", "id": "p1" });
    let harness = Harness::new(
        KajiMode::Auto,
        vec![
            step(
                "shell",
                object!({ "command": TICKER, "background": true, "wait_for": "^ready$" }),
            ),
            delayed("process", read(), Duration::from_millis(400)),
            delayed("process", read(), Duration::from_millis(400)),
            step("process", object!({ "action": "stop", "id": "p1" })),
        ],
    )
    .await;

    harness.turn("start the server", None).await;
    let texts = harness.tool_texts().await;
    let label = format!("engine {engine:?}");
    assert_eq!(texts.len(), 4, "{label}: {texts:#?}");
    let (start, first_read, second_read, stop) = (&texts[0], &texts[1], &texts[2], &texts[3]);

    assert!(start.starts_with("[p1 running · pid "), "{label}: {start}");
    assert!(start.contains("matched \"^ready$\""), "{label}: {start}");
    assert!(
        start.lines().any(|line| line == "ready"),
        "{label}: {start}"
    );
    assert!(start.contains("p1 keeps running"), "{label}: {start}");
    let pgid = pid_in(start);

    let first = ticks(first_read);
    let second = ticks(second_read);
    assert!(!first.is_empty(), "{label}: {first_read}");
    assert!(!second.is_empty(), "{label}: {second_read}");
    assert!(
        !first_read.lines().any(|line| line == "ready"),
        "{label}: a read returns only lines not read yet: {first_read}"
    );
    assert_eq!(
        second[0],
        first[first.len() - 1] + 1,
        "{label}: the second read continues where the first stopped: {first_read}\n---\n{second_read}"
    );
    assert!(first_read.contains(" · next "), "{label}: {first_read}");

    assert!(stop.contains("stopped with TERM"), "{label}: {stop}");
    assert!(stop.contains("killed by SIGTERM"), "{label}: {stop}");
    assert!(
        group_gone_within(pgid, Duration::from_secs(1)).await,
        "{label}: the whole process group is gone after stop"
    );
}

#[tokio::test]
async fn legacy_engine_runs_a_server_in_the_background() {
    assert_model_runs_a_server_in_the_background(None).await;
}

#[tokio::test]
async fn state_machine_runs_a_server_in_the_background() {
    assert_model_runs_a_server_in_the_background(Some("1")).await;
}

fn background(command: &str, wait_for: Option<&str>, timeout_secs: Option<u64>) -> ShellParams {
    ShellParams {
        command: command.to_string(),
        timeout_secs,
        background: true,
        wait_for: wait_for.map(str::to_string),
        ..Default::default()
    }
}

fn read_params(since: Option<u64>) -> ProcessParams {
    ProcessParams {
        action: ProcessAction::Read,
        id: Some("p1".to_string()),
        since,
        lines: None,
        signal: Default::default(),
        ..Default::default()
    }
}

fn http_get(port: u16) -> std::io::Result<String> {
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", port))?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.write_all(b"GET / HTTP/1.0\r\nHost: localhost\r\n\r\n")?;
    let mut response = String::new();
    stream.read_to_string(&mut response)?;
    Ok(response)
}

#[tokio::test]
async fn an_http_server_serves_logs_and_frees_its_port_when_stopped() {
    let workspace = TempDir::new().unwrap();
    let tool = ShellTool::new(false).unwrap();
    let start = tool
        .shell_with_cwd(
            background(
                "exec python3 -u -m http.server 0 --bind 127.0.0.1",
                Some("Serving HTTP"),
                Some(30),
            ),
            Some(workspace.path()),
            Some("session"),
            CancellationToken::new(),
        )
        .await;
    let start_text = result_text(&start);
    assert_eq!(start.is_error, Some(false), "{start_text}");
    let structured = start.structured_content.clone().unwrap();
    assert_eq!(structured["process_id"], "p1", "{structured}");
    assert_eq!(structured["running"], true, "{structured}");
    let port: u16 = start_text
        .split("port ")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|port| port.parse().ok())
        .unwrap_or_else(|| panic!("no port in {start_text}"));
    let pgid = pid_in(&start_text);

    let response = http_get(port).unwrap();
    assert!(response.starts_with("HTTP/1.0 200"), "{response}");

    let deadline = Instant::now() + Duration::from_secs(5);
    let logged = loop {
        let text = result_text(&tool.process(read_params(None), Some("session")).await);
        if text.contains("\"GET / HTTP/1.0\" 200") || Instant::now() > deadline {
            break text;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert!(logged.contains("\"GET / HTTP/1.0\" 200"), "{logged}");
    assert!(!logged.contains("Serving HTTP"), "{logged}");

    let idle = result_text(&tool.process(read_params(None), Some("session")).await);
    assert!(idle.contains("no new output"), "{idle}");

    let from_start = result_text(&tool.process(read_params(Some(0)), Some("session")).await);
    assert!(from_start.contains("lines 0-"), "{from_start}");
    assert!(from_start.contains("Serving HTTP"), "{from_start}");

    let other_session = tool.process(read_params(None), Some("other")).await;
    assert_eq!(other_session.is_error, Some(true));
    assert!(result_text(&other_session).contains("Unknown process p1"));

    let stop = tool
        .process(
            ProcessParams {
                action: ProcessAction::Stop,
                ..read_params(None)
            },
            Some("session"),
        )
        .await;
    let stop_text = result_text(&stop);
    assert!(stop_text.contains("stopped with TERM"), "{stop_text}");
    assert!(!group_alive(pgid), "the process group is gone: {stop_text}");
    assert!(http_get(port).is_err(), "the port is free after stop");

    let list = tool
        .process(
            ProcessParams {
                action: ProcessAction::List,
                ..read_params(None)
            },
            Some("session"),
        )
        .await;
    let list_text = result_text(&list);
    assert!(
        list_text.starts_with("p1 killed by SIGTERM · pid "),
        "{list_text}"
    );
    assert!(
        list_text.contains("python3 -u -m http.server"),
        "{list_text}"
    );
}

#[tokio::test]
async fn a_process_that_exits_on_its_own_returns_at_once_with_its_status() {
    let tool = ShellTool::new(false).unwrap();
    let started = Instant::now();
    let result = tool
        .shell_with_cwd(
            background("echo one; echo two >&2; exit 3", None, None),
            None,
            Some("session"),
            CancellationToken::new(),
        )
        .await;
    let text = result_text(&result);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the default 15 s wait ends when the process exits"
    );
    assert_eq!(result.is_error, Some(true), "{text}");
    assert!(text.starts_with("[p1 exited 3 · pid "), "{text}");
    assert!(text.contains("lines 0-1"), "{text}");
    assert!(text.contains("\none") && text.contains("\ntwo"), "{text}");
    let structured = result.structured_content.unwrap();
    assert_eq!(structured["exit_code"], 3, "{structured}");
    assert_eq!(structured["stdout"], "one", "{structured}");
    assert_eq!(structured["stderr"], "two", "{structured}");
    assert!(structured.get("running").is_none(), "{structured}");

    let stop = tool
        .process(
            ProcessParams {
                action: ProcessAction::Stop,
                ..read_params(None)
            },
            Some("session"),
        )
        .await;
    assert!(
        result_text(&stop).contains("had already exited"),
        "{}",
        result_text(&stop)
    );
}

#[tokio::test]
async fn wait_for_is_refused_without_background_and_must_be_a_valid_regex() {
    let tool = ShellTool::new(false).unwrap();
    let foreground = tool
        .shell(ShellParams {
            command: "echo hi".to_string(),
            wait_for: Some("hi".to_string()),
            ..Default::default()
        })
        .await;
    assert_eq!(foreground.is_error, Some(true));
    assert!(result_text(&foreground).contains("wait_for requires background: true"));

    let invalid = tool.shell(background("echo hi", Some("("), None)).await;
    assert_eq!(invalid.is_error, Some(true));
    assert!(result_text(&invalid).contains("Invalid wait_for regex"));
}
