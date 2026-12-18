#![recursion_limit = "256"]

#[cfg(test)]
kaji_test_support::isolated_home!();

use anyhow::Result;
use kaji_cli::cli::cli;
use kaji_cli::commands::report::REPORT_HINT;

/// Enable ANSI/VT escape sequence processing on Windows Console Host.
///
/// Without this, spinners and progress bars from cliclack/indicatif render as
/// repeated new lines instead of updating in place, because Windows Console Host
/// does not process ANSI escapes by default.
#[cfg(windows)]
fn enable_windows_vt_processing() {
    // colors_supported() has the side effect of calling SetConsoleMode with
    // ENABLE_VIRTUAL_TERMINAL_PROCESSING on the underlying console handle.
    let _ = console::Term::stdout().features().colors_supported();
    let _ = console::Term::stderr().features().colors_supported();
}

/// Apply `--profile <name>` from the raw argv before config is first touched.
///
/// `Config::global()` can be initialized as early as `setup_logging` (otel/layers
/// read it), which runs before clap parses. Scanning argv here guarantees the
/// profile is visible to `Config::default()` regardless of the code path.
fn apply_profile_from_argv() {
    let args: Vec<String> = std::env::args().collect();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--profile" => {
                if let Some(value) = args.get(i + 1) {
                    std::env::set_var("KAJI_PROFILE", value);
                    return;
                }
            }
            flag if flag.starts_with("--profile=") => {
                if let Some(value) = flag.strip_prefix("--profile=") {
                    if !value.is_empty() {
                        std::env::set_var("KAJI_PROFILE", value);
                        return;
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
}

async fn run() -> Result<()> {
    if let Some(usage) = kaji_cli::cli::usage_request_from(std::env::args_os()) {
        usage.exit();
    }
    apply_profile_from_argv();
    kaji::telemetry_policy::apply_config(kaji::config::Config::global());

    // Les hooks déclarés en config n'existent que dans ce binaire : une suite
    // de tests qui construit un `Agent` ne doit jamais exécuter les hooks de la
    // machine qui la lance (`kaji::hooks::enable_config_hooks`).
    kaji::hooks::enable_config_hooks();

    if let Err(e) = kaji_cli::logging::setup_logging(None) {
        eprintln!("Warning: Failed to initialize logging: {}", e);
    }

    let result = cli().await;
    kaji::agents::platform_extensions::developer::process::shutdown_all().await;

    #[cfg(feature = "otel")]
    if kaji::otel::otlp::is_otlp_initialized() {
        kaji::otel::otlp::shutdown_otlp();
    }

    result
}

/// Journals every panic, of the TUI and of the other commands alike (the
/// TUI's hooks chain onto this one), then points at `kaji report`.
fn install_journal_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        previous(info);
        kaji::error_journal::panic(info);
        eprintln!("{REPORT_HINT}");
    }));
}

/// The subcommand, when it is a plain word: anything else could be text the
/// user typed.
fn command_word() -> String {
    std::env::args()
        .skip(1)
        .find(|arg| !arg.starts_with('-'))
        .filter(|arg| arg.len() <= 24 && arg.chars().all(|c| c.is_ascii_lowercase() || c == '-'))
        .unwrap_or_else(|| "default".to_string())
}

fn journal_command_error(error: &anyhow::Error) {
    let from_provider = error
        .chain()
        .any(|cause| cause.is::<kaji_providers::errors::ProviderError>());
    if !from_provider {
        kaji::error_journal::command_error(&command_word(), &error.to_string());
    }
}

fn main() -> Result<()> {
    #[cfg(windows)]
    enable_windows_vt_processing();
    install_journal_panic_hook();

    let handle = std::thread::Builder::new()
        .name("kaji-cli-main".to_string())
        .stack_size(8 * 1024 * 1024)
        .spawn(|| {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("Failed to build Tokio runtime");
            runtime.block_on(run())
        })
        .map_err(|e| anyhow::anyhow!("Failed to spawn kaji-cli main thread: {}", e))?;

    let Ok(result) = handle.join() else {
        std::process::exit(101);
    };
    if let Err(error) = result {
        if let Some(incomplete) = error.downcast_ref::<kaji_cli::session::IncompleteRun>() {
            eprintln!("kaji: {incomplete}");
            std::process::exit(incomplete.code);
        }
        journal_command_error(&error);
        if error
            .downcast_ref::<kaji_cli::session::AlreadyShown>()
            .is_none()
        {
            eprintln!("Error: {error:?}");
        }
        eprintln!("{REPORT_HINT}");
        std::process::exit(1);
    }
    Ok(())
}
