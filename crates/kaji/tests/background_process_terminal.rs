//! `tty: true` runs a background process on a pseudo-terminal: a program
//! that checks for a terminal sees one, sized 120x40 and controlling; a
//! prompt waiting without a newline reaches `wait` and `read`; colours are
//! stripped from what the model reads; `close_stdin` is an end of file; and
//! a stop takes the whole group down.

#![cfg(unix)]

kaji_test_support::isolated_home!();

mod background_process_support;

use std::time::Duration;

use background_process_support::{
    engine_env, group_gone_within, group_members, guard_pids, pid_in, process_call, result_text,
    shell_call, step, Harness,
};
use kaji::agents::platform_extensions::developer::shell::ShellTool;
use kaji::config::KajiMode;
use rmcp::object;
use serde_json::json;
use tempfile::TempDir;

const PROMPT: &str = "python3 -c \"name = input('name? '); print('hi ' + name)\"";

async fn assert_a_prompt_without_newline_is_answered(engine: Option<&str>) {
    let memory = TempDir::new().unwrap();
    let _env = engine_env(engine, &memory);
    let label = format!("engine {engine:?}");
    let harness = Harness::new(
        KajiMode::Auto,
        vec![
            step(
                "shell",
                object!({
                    "command": PROMPT,
                    "background": true,
                    "tty": true,
                    "wait_for": "name\\? $"
                }),
            ),
            step(
                "process",
                object!({ "action": "input", "id": "p1", "text": "kaji\n" }),
            ),
            step(
                "process",
                object!({ "action": "wait", "id": "p1", "until": "^hi kaji$" }),
            ),
        ],
    )
    .await;
    harness.turn("answer the prompt", None).await;

    let texts = harness.tool_texts().await;
    assert_eq!(texts.len(), 3, "{label}: {texts:#?}");
    let start = &texts[0];
    assert!(
        start.starts_with("[p1 running · pid ")
            && start.contains(r#"matched "name\\? $"] lines 0-0 · next 1"#),
        "{label}: {start}"
    );
    assert!(
        start.contains("\nname? \n\np1 keeps running."),
        "{label}: the prompt is its own last line, trailing space kept: {start:?}"
    );
    let answered = format!("{}\n{}", texts[1], texts[2]);
    assert!(texts[1].contains("sent 5 bytes"), "{label}: {}", texts[1]);
    assert!(
        answered.lines().any(|line| line == "hi kaji"),
        "{label}: {answered}"
    );
    assert!(
        !answered.lines().any(|line| line == "kaji"),
        "{label}: echo is off, the input is not read back: {answered}"
    );
    harness.agent.shutdown_processes().await;
}

#[tokio::test]
async fn legacy_engine_answers_a_prompt_without_newline_on_a_terminal() {
    assert_a_prompt_without_newline_is_answered(None).await;
}

#[tokio::test]
async fn state_machine_answers_a_prompt_without_newline_on_a_terminal() {
    assert_a_prompt_without_newline_is_answered(Some("1")).await;
}

const PROBE: &str = "test -t 0 && test -t 1 && test -t 2 && echo on a terminal; \
                     stty size; \
                     echo probe > /dev/tty && echo has a controlling terminal; \
                     echo \"pgid $(ps -o pgid= -p $$ | tr -d ' ') pid $$\"";

#[tokio::test]
async fn the_child_sees_a_controlling_terminal_of_120_by_40() {
    let tool = ShellTool::new(false).unwrap();
    let result = shell_call(
        &tool,
        json!({ "command": PROBE, "background": true, "tty": true, "timeout_secs": 10 }),
        None,
    )
    .await;
    let text = result_text(&result);
    assert!(text.starts_with("[p1 exited 0 · pid "), "{text}");
    let lines: Vec<&str> = text.lines().collect();
    for expected in [
        "on a terminal",
        "40 120",
        "probe",
        "has a controlling terminal",
    ] {
        assert!(lines.contains(&expected), "{expected:?} missing: {text}");
    }
    let pid = pid_in(&text);
    assert!(
        lines.contains(&format!("pgid {pid} pid {pid}").as_str()),
        "the shell leads its own group: {text}"
    );

    let piped = result_text(
        &shell_call(
            &tool,
            json!({ "command": PROBE, "background": true, "timeout_secs": 10 }),
            None,
        )
        .await,
    );
    assert!(
        !piped.lines().any(|line| line == "on a terminal"),
        "without tty nothing is a terminal: {piped}"
    );
}

#[tokio::test]
async fn colours_a_terminal_brings_out_are_stripped_for_the_model() {
    let tool = ShellTool::new(false).unwrap();
    let result = shell_call(
        &tool,
        json!({
            "command": "if [ -t 1 ]; then printf '\\033[1;32mgreen\\033[0m on a tty\\n'; else echo plain; fi",
            "background": true,
            "tty": true,
            "timeout_secs": 10
        }),
        None,
    )
    .await;
    let text = result_text(&result);
    assert!(text.ends_with("\ngreen on a tty"), "{text:?}");
    assert!(!text.contains('\u{1b}'), "{text:?}");
}

#[tokio::test]
async fn close_stdin_is_an_end_of_file_on_a_terminal() {
    let tool = ShellTool::new(false).unwrap();
    for (id, text, expected) in [("p1", "one\n", "one"), ("p2", "two", "twoeof reached")] {
        shell_call(
            &tool,
            json!({
                "command": "cat; echo eof reached",
                "background": true,
                "tty": true,
                "timeout_secs": 1
            }),
            None,
        )
        .await;
        let sent = process_call(
            &tool,
            json!({ "action": "input", "id": id, "text": text, "close_stdin": true }),
        )
        .await;
        assert!(!sent.is_error.unwrap_or(false), "{sent:?}");
        assert!(result_text(&sent).contains("stdin closed"), "{sent:?}");
        let done = result_text(
            &process_call(
                &tool,
                json!({ "action": "wait", "id": id, "until": "eof reached", "timeout_secs": 5 }),
            )
            .await,
        );
        let output = format!("{}\n{done}", result_text(&sent));
        assert!(
            done.starts_with(&format!("[{id} exited 0")),
            "{text:?}: cat saw end of file: {output}"
        );
        assert!(
            output.lines().collect::<String>().contains(expected),
            "{text:?}: {output}"
        );
    }
}

#[tokio::test]
async fn a_stop_takes_the_terminal_group_down() {
    let tool = ShellTool::new(false).unwrap();
    let start = result_text(
        &shell_call(
            &tool,
            json!({
                "command": "sleep 300 & echo started; wait",
                "background": true,
                "tty": true,
                "wait_for": "^started$"
            }),
            None,
        )
        .await,
    );
    let pgid = pid_in(&start);
    assert_eq!(group_members(pgid), 2, "the shell and its sleep: {start}");
    assert_eq!(
        guard_pids(pgid).len(),
        1,
        "a lifeline guard watches the group"
    );

    let stop = result_text(&process_call(&tool, json!({ "action": "stop", "id": "p1" })).await);
    assert!(stop.contains("stopped with TERM"), "{stop}");
    assert!(
        group_gone_within(pgid, Duration::from_secs(5)).await,
        "{stop}"
    );
    assert_eq!(group_members(pgid), 0);
}

#[tokio::test]
async fn tty_needs_background() {
    let tool = ShellTool::new(false).unwrap();
    let refused = shell_call(&tool, json!({ "command": "true", "tty": true }), None).await;
    assert_eq!(refused.is_error, Some(true));
    assert_eq!(result_text(&refused), "tty requires background: true.");
}

/// Every open descriptor of the probe, `t` marking a terminal.
const OPEN_FDS: &str = "python3 -c 'import os
fds = []
for fd in range(256):
    try:
        os.fstat(fd)
    except OSError:
        continue
    fds.append(str(fd) + (\"t\" if os.isatty(fd) else \"\"))
print(\"fds\", \" \".join(fds))'";

fn fds_line(text: &str) -> String {
    text.lines()
        .find(|line| line.starts_with("fds "))
        .unwrap_or_else(|| panic!("no fds line: {text}"))
        .to_string()
}

#[tokio::test]
async fn a_terminal_job_holds_its_slave_as_0_1_2_and_nothing_else() {
    let tool = ShellTool::new(false).unwrap();
    let foreground = result_text(&shell_call(&tool, json!({ "command": OPEN_FDS }), None).await);
    let piped = result_text(
        &shell_call(
            &tool,
            json!({ "command": OPEN_FDS, "background": true, "timeout_secs": 10 }),
            None,
        )
        .await,
    );
    let terminal = result_text(
        &shell_call(
            &tool,
            json!({ "command": OPEN_FDS, "background": true, "tty": true, "timeout_secs": 10 }),
            None,
        )
        .await,
    );
    assert_eq!(fds_line(&foreground), "fds 0 1 2", "{foreground}");
    assert_eq!(fds_line(&piped), "fds 0 1 2", "{piped}");
    assert_eq!(
        fds_line(&terminal),
        "fds 0t 1t 2t",
        "the slave as stdio, no master, no other kaji descriptor: {terminal}"
    );
}
