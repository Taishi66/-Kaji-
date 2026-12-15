//! What a chatty background process can cost: a bounded memory ring, a
//! bounded view per call, a capped disk log, one bounded line per line.

#![cfg(unix)]

kaji_test_support::isolated_home!();

mod background_process_support;

use std::path::PathBuf;

use background_process_support::result_text;
use kaji::agents::platform_extensions::developer::process::{ProcessAction, ProcessParams};
use kaji::agents::platform_extensions::developer::shell::{ShellParams, ShellTool};
use tokio_util::sync::CancellationToken;

const MIB: u64 = 1024 * 1024;

async fn run_to_exit(tool: &ShellTool, command: &str) -> String {
    let result = tool
        .shell_with_cwd(
            ShellParams {
                command: command.to_string(),
                timeout_secs: Some(120),
                background: true,
                wait_for: None,
                ..Default::default()
            },
            None,
            Some("session"),
            CancellationToken::new(),
        )
        .await;
    result_text(&result)
}

async fn read(tool: &ShellTool, id: &str, since: Option<u64>, lines: Option<usize>) -> String {
    result_text(
        &tool
            .process(
                ProcessParams {
                    action: ProcessAction::Read,
                    id: Some(id.to_string()),
                    since,
                    lines,
                    signal: Default::default(),
                    ..Default::default()
                },
                Some("session"),
            )
            .await,
    )
}

fn log_path(text: &str) -> PathBuf {
    let start = text.find("full log: ").expect("a log path") + "full log: ".len();
    let rest = text.get(start..).unwrap();
    PathBuf::from(rest.get(..rest.find(']').unwrap()).unwrap())
}

fn output_lines(text: &str) -> Vec<&str> {
    text.lines()
        .filter(|line| line.starts_with("line "))
        .collect()
}

#[tokio::test]
async fn a_flood_of_lines_keeps_memory_view_and_disk_bounded() {
    let tool = ShellTool::new(false).unwrap();
    let start = run_to_exit(
        &tool,
        "python3 -c 'import sys\nfor i in range(200000): sys.stdout.write(\"line %d\\n\" % i)'",
    )
    .await;
    assert!(start.starts_with("[p1 exited 0 · pid "), "{start}");
    let shown = output_lines(&start);
    assert_eq!(shown.len(), 100, "the start shows the newest 100 lines");
    assert_eq!(shown.last(), Some(&"line 199999"), "{start}");
    assert!(
        start.contains("lines 199900-199999 · next 200000"),
        "{start}"
    );
    assert!(
        start.contains("[196000 lines dropped from memory; full log: "),
        "the ring keeps the last 4000 lines: {start}"
    );
    assert!(
        start.contains("… 3900 earlier new lines skipped, read with since=196000"),
        "{start}"
    );

    let caught_up = read(&tool, "p1", None, None).await;
    assert!(
        caught_up.contains("no new output · next 200000"),
        "{caught_up}"
    );

    let forward = read(&tool, "p1", Some(196_000), Some(3)).await;
    assert_eq!(
        output_lines(&forward),
        ["line 196000", "line 196001", "line 196002"],
        "{forward}"
    );
    assert!(
        forward.contains("lines 196000-196002 · next 196003"),
        "{forward}"
    );
    assert!(
        forward.contains("… 3997 more lines, read with since=196003"),
        "{forward}"
    );

    let wide = read(&tool, "p1", Some(196_000), Some(2_000)).await;
    assert!(
        wide.len() < 7 * 1024,
        "a read stays near 6 KiB whatever `lines` asks: {} bytes",
        wide.len()
    );

    let log = std::fs::read_to_string(log_path(&start)).unwrap();
    assert_eq!(log.lines().count(), 200_000, "the disk log has every line");
}

#[tokio::test]
async fn the_disk_log_stops_at_its_cap() {
    let tool = ShellTool::new(false).unwrap();
    let start = run_to_exit(
        &tool,
        "python3 -c 'import sys\nfor i in range(41000): sys.stdout.write(\"x\" * 1023 + \"\\n\")'",
    )
    .await;
    assert!(start.contains("[disk log capped at 32 MiB: "), "{start}");
    let path = start
        .split("[disk log capped at 32 MiB: ")
        .nth(1)
        .and_then(|rest| rest.split(']').next())
        .map(PathBuf::from)
        .unwrap();
    assert_eq!(std::fs::metadata(path).unwrap().len(), 32 * MIB);
}

#[tokio::test]
async fn lines_are_cleaned_for_the_model_and_kept_raw_on_disk() {
    let tool = ShellTool::new(false).unwrap();
    let start = run_to_exit(
        &tool,
        "printf '\\033[32mgreen\\033[0m\\n'; printf '10%%\\r50%%\\r100%%\\n'; \
         python3 -c 'print(\"w\" * 5000)'",
    )
    .await;
    let lines: Vec<&str> = start.lines().skip(1).collect();
    assert_eq!(lines.first(), Some(&"green"), "{start}");
    assert_eq!(lines.get(1), Some(&"100%"), "{start}");
    let long = lines.get(2).unwrap();
    assert!(long.ends_with('…'), "{long}");
    assert!(
        long.len() <= 2 * 1024 + '…'.len_utf8(),
        "{} bytes",
        long.len()
    );

    let read_from_start = read(&tool, "p1", Some(0), None).await;
    assert!(!read_from_start.contains('\u{1b}'), "{read_from_start}");

    let flooded = run_to_exit(
        &tool,
        "printf '\\033[31mred\\033[0m\\n'; \
         python3 -c 'import sys\nfor i in range(5000): sys.stdout.write(\"line %d\\n\" % i)'",
    )
    .await;
    let raw = std::fs::read(log_path(&flooded)).unwrap();
    assert!(
        raw.starts_with(b"\x1b[31mred\x1b[0m\n"),
        "escape sequences stay in the disk log"
    );
}
