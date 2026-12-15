//! Background processes never outlive their session: an explicit shutdown,
//! the exit-path sweep and dropping the shell tool each stop the whole
//! process group, grandchildren included. When kaji dies without running any
//! of them (SIGKILL, crash), each job's lifeline guard kills the group. The
//! running count is capped.

#![cfg(unix)]

kaji_test_support::isolated_home!();

mod background_process_support;

use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::time::Duration;

use background_process_support::{
    engine_env, group_alive, group_gone_within, group_members, guard_gone_within, guard_pids,
    kill_group, pid_in, result_text, step, Harness,
};
use kaji::agents::platform_extensions::developer::process::{
    shutdown_all, ProcessAction, ProcessParams,
};
use kaji::agents::platform_extensions::developer::shell::{ShellParams, ShellTool};
use kaji::config::KajiMode;
use rmcp::object;
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

const WITH_GRANDCHILD: &str = "sleep 300 & sleep 300";
const CRASH_HELPER: &str = "KAJI_BACKGROUND_PROCESS_CRASH_HELPER";

/// Run as a child of the test: starts a background job with a grandchild,
/// prints its process group and waits to be killed.
#[ctor::ctor(unsafe)]
fn maybe_run_crash_helper() {
    if std::env::var_os(CRASH_HELPER).is_none() {
        return;
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let tool = ShellTool::new(false).expect("shell tool");
        let (pgid, _) = start(&tool, WITH_GRANDCHILD).await;
        println!("{pgid}");
        tokio::time::sleep(Duration::from_secs(300)).await;
        drop(tool);
    });
    std::process::exit(0);
}

/// The exit sweep reaches every tool of this binary: the suites holding a
/// process run one at a time.
fn serial() -> env_lock::EnvGuard<'static> {
    env_lock::lock_env([("KAJI_SHELL_SANDBOX", None::<&str>)])
}

fn background(command: &str) -> ShellParams {
    ShellParams {
        command: command.to_string(),
        timeout_secs: Some(1),
        background: true,
        wait_for: None,
        ..Default::default()
    }
}

async fn start(tool: &ShellTool, command: &str) -> (u32, String) {
    let result = tool
        .shell_with_cwd(
            background(command),
            None,
            Some("session"),
            CancellationToken::new(),
        )
        .await;
    let text = result_text(&result);
    (pid_in(&text), text)
}

async fn assert_session_end_stops_every_process(engine: Option<&str>) {
    let memory = TempDir::new().unwrap();
    let _env = engine_env(engine, &memory);
    let harness = Harness::new(
        KajiMode::Auto,
        vec![step(
            "shell",
            object!({ "command": WITH_GRANDCHILD, "background": true, "timeout_secs": 1 }),
        )],
    )
    .await;
    harness.turn("start it", None).await;
    let texts = harness.tool_texts().await;
    let label = format!("engine {engine:?}");
    assert!(texts[0].starts_with("[p1 running"), "{label}: {texts:?}");
    let pgid = pid_in(&texts[0]);
    assert!(
        group_members(pgid) >= 2,
        "{label}: the shell and its backgrounded grandchild share the group"
    );

    let stopped = harness.agent.shutdown_processes().await;
    assert_eq!(stopped, ["p1"], "{label}");
    assert!(
        group_gone_within(pgid, Duration::from_secs(1)).await,
        "{label}: session end killed the grandchild too"
    );
}

#[tokio::test]
async fn legacy_engine_session_end_stops_every_process() {
    assert_session_end_stops_every_process(None).await;
}

#[tokio::test]
async fn state_machine_session_end_stops_every_process() {
    assert_session_end_stops_every_process(Some("1")).await;
}

#[tokio::test]
async fn dropping_the_shell_tool_stops_its_processes() {
    let _serial = serial();
    let tool = ShellTool::new(false).unwrap();
    let (pgid, text) = start(&tool, WITH_GRANDCHILD).await;
    assert!(group_alive(pgid), "{text}");
    drop(tool);
    assert!(group_gone_within(pgid, Duration::from_secs(2)).await);
}

#[tokio::test]
async fn the_exit_sweep_stops_processes_of_every_tool() {
    let _serial = serial();
    let first = ShellTool::new(false).unwrap();
    let second = ShellTool::new(false).unwrap();
    let (first_pgid, _) = start(&first, WITH_GRANDCHILD).await;
    let (second_pgid, _) = start(&second, "trap '' TERM; sleep 300").await;

    let stopped = shutdown_all().await;
    assert!(stopped.len() >= 2, "{stopped:?}");
    assert!(group_gone_within(first_pgid, Duration::from_secs(1)).await);
    assert!(
        group_gone_within(second_pgid, Duration::from_secs(1)).await,
        "a process ignoring TERM is killed after the grace period"
    );
}

#[tokio::test]
async fn the_running_count_is_capped() {
    let memory = TempDir::new().unwrap();
    let _env = env_lock::lock_env([
        ("KAJI_MAX_BACKGROUND_PROCESSES", Some("2")),
        ("KAJI_MEMORY_DIR", Some(memory.path().to_str().unwrap())),
    ]);
    let tool = ShellTool::new(false).unwrap();
    let (first, _) = start(&tool, "sleep 300").await;
    let (second, _) = start(&tool, "sleep 300").await;
    let refused = tool
        .shell(ShellParams {
            command: "sleep 300".to_string(),
            background: true,
            timeout_secs: Some(0),
            ..Default::default()
        })
        .await;
    assert_eq!(refused.is_error, Some(true));
    assert!(
        result_text(&refused).contains("Too many background processes are running (2, limit 2"),
        "{}",
        result_text(&refused)
    );

    tool.process(
        ProcessParams {
            action: ProcessAction::Stop,
            id: Some("p1".to_string()),
            since: None,
            lines: None,
            signal: Default::default(),
            ..Default::default()
        },
        Some("session"),
    )
    .await;
    let (third, text) = start(&tool, "sleep 300").await;
    assert!(text.starts_with("[p3 running"), "{text}");
    for pgid in [first, second, third] {
        kill_group(pgid);
    }
}

#[tokio::test]
async fn killing_kaji_takes_its_background_jobs_down() {
    let mut helper = Command::new(std::env::current_exe().unwrap())
        .env(CRASH_HELPER, "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn helper");
    let mut line = String::new();
    BufReader::new(helper.stdout.take().unwrap())
        .read_line(&mut line)
        .expect("the helper prints the job's process group");
    let pgid: u32 = line.trim().parse().expect("a process group id");
    assert!(group_members(pgid) >= 2, "the job runs with its grandchild");

    helper.kill().unwrap();
    helper.wait().unwrap();

    assert!(
        group_gone_within(pgid, Duration::from_secs(5)).await,
        "the whole group dies with kaji; still alive: {}",
        group_members(pgid)
    );
    assert!(guard_gone_within(pgid, Duration::from_secs(5)).await);
}

#[tokio::test]
async fn a_normal_stop_disarms_the_guard() {
    let _serial = serial();
    let tool = ShellTool::new(false).unwrap();
    let (pgid, text) = start(&tool, WITH_GRANDCHILD).await;
    assert_eq!(guard_pids(pgid).len(), 1, "{text}");

    assert_eq!(tool.shutdown_processes().await, ["p1"]);
    assert!(group_gone_within(pgid, Duration::from_secs(1)).await);
    assert!(
        guard_gone_within(pgid, Duration::from_secs(2)).await,
        "the guard exits once the group is gone"
    );
}

#[tokio::test]
async fn the_guard_exits_when_its_job_exits() {
    let _serial = serial();
    let tool = ShellTool::new(false).unwrap();
    let (pgid, text) = start(&tool, "sleep 2").await;
    assert_eq!(guard_pids(pgid).len(), 1, "{text}");
    assert!(group_gone_within(pgid, Duration::from_secs(5)).await);
    assert!(
        guard_gone_within(pgid, Duration::from_secs(2)).await,
        "the guard exits after its job"
    );
}
