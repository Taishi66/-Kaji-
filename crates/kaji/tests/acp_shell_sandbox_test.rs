//! An ACP client that offers a terminal does not take the shell out of the
//! workspace sandbox, in either agent loop. Own test binary: it sets the
//! process environment.
#![recursion_limit = "256"]

kaji_test_support::isolated_home!();
#[allow(dead_code)]
#[path = "acp_common_tests/mod.rs"]
mod common_tests;

use common_tests::fixtures::run_test;
use common_tests::fixtures::server::AcpServerConnection;
use common_tests::run_shell_terminal_workspace_sandbox;

fn run_with_engine(state_machine: Option<&'static str>) {
    let _env = env_lock::lock_env([
        ("KAJI_SHELL_SANDBOX", Some("workspace")),
        ("KAJI_STATE_MACHINE", state_machine),
    ]);
    run_test(async { run_shell_terminal_workspace_sandbox::<AcpServerConnection>().await });
}

#[test]
fn the_shell_stays_out_of_the_client_terminal_with_the_legacy_loop() {
    run_with_engine(None);
}

#[test]
fn the_shell_stays_out_of_the_client_terminal_with_the_state_machine() {
    run_with_engine(Some("1"));
}
