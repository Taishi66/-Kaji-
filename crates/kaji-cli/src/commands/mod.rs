pub mod configure;
pub mod doctor;
pub mod gateway;
pub mod info;
pub mod memory;
pub mod metrics;
pub mod plugin;
pub mod recipe;
pub mod replay;
pub mod report;
pub mod review;
pub mod schedule;
pub mod session;
pub mod skills;
pub mod term;
#[cfg(feature = "tui")]
pub mod tui;
#[cfg(feature = "update")]
pub mod update;
pub mod workflow;

/// `std::process::exit` skips every destructor, so background processes are
/// stopped first.
pub(crate) async fn exit_stopping_processes(code: i32) -> ! {
    kaji::agents::platform_extensions::developer::process::shutdown_all().await;
    std::process::exit(code)
}
