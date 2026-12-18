use std::io::IsTerminal;

use anyhow::Result;
use kaji::config::Config;

use crate::commands::configure::check::{run_check, CheckOptions};
use crate::commands::configure::rows::{Detection, ProviderInfo};
use crate::commands::configure::{
    detect_providers, load_inventory, setup_complete, ProviderInventory,
};
use crate::session::build_session;
use crate::session::SessionBuilderConfig;

pub async fn handle_doctor() -> Result<()> {
    let config = Config::global();
    if config.team_error().is_some() {
        let report = run_check(config, CheckOptions { offline: true }).await;
        println!("kaji doctor: {}\n", config.path());
        println!("{}", report.render_text());
        println!("\n{BROKEN_TEAM_FILE}");
        std::process::exit(1);
    }
    if !setup_complete(config) {
        let inventory: ProviderInventory = load_inventory().await;
        let detection = detect_providers(config, &inventory).await;
        let facts = SetupFacts {
            config_path: config.path(),
            config_exists: config.exists(),
            provider: config.get_kaji_provider().ok(),
            model: config.get_kaji_model().ok(),
        };
        println!(
            "{}",
            not_set_up_report(&facts, &detection, &inventory.infos)
        );
        if let Err(error) = kaji::config::tls::provider_tls_config_from_config(config) {
            println!("\nTLS settings: {error:#}");
        }
        std::process::exit(1);
    }

    let report = run_check(config, CheckOptions::default()).await;
    println!("kaji doctor: {}\n", config.path());
    println!("{}", report.render_text());
    if !std::io::stdin().is_terminal() {
        if !report.passed() {
            std::process::exit(report.exit_code());
        }
        return Ok(());
    }
    println!("\nNext: the same checks inside a session, with the extensions and their tools.");

    let mut session = build_session(SessionBuilderConfig {
        no_session: true,
        interactive: true,
        ..Default::default()
    })
    .await;

    session.interactive(Some("/doctor".to_string())).await
}

const BROKEN_TEAM_FILE: &str = "kaji does not start while the team file cannot be applied. \
Correct the file named above, or ask your administrator; the other lines are checked without it.";

pub struct SetupFacts {
    pub config_path: String,
    pub config_exists: bool,
    pub provider: Option<String>,
    pub model: Option<String>,
}

/// What `kaji doctor` prints before any provider is set up: where the
/// configuration goes, what is missing, what kaji found on this machine and
/// the one command to run next.
pub fn not_set_up_report(
    facts: &SetupFacts,
    detection: &Detection,
    providers: &[ProviderInfo],
) -> String {
    let mut lines = vec![
        "kaji doctor: kaji is not set up yet.".to_string(),
        String::new(),
        format!(
            "  Config file  {}{}",
            facts.config_path,
            if facts.config_exists {
                ""
            } else {
                " (not created yet)"
            }
        ),
        format!(
            "  Provider     {}",
            facts.provider.as_deref().unwrap_or("not configured")
        ),
        format!(
            "  Model        {}",
            facts.model.as_deref().unwrap_or("not configured")
        ),
        String::new(),
    ];

    if detection.providers.is_empty() {
        lines.push(
            "Found on this machine: nothing yet (no provider key in the environment, no local model server, no coding CLI)."
                .to_string(),
        );
    } else {
        lines.push("Found on this machine:".to_string());
        for (id, readiness) in &detection.providers {
            let name = providers
                .iter()
                .find(|info| &info.id == id)
                .map_or(id.as_str(), |info| info.display_name.as_str());
            lines.push(format!("  {name}: {}", readiness.describe()));
        }
    }
    lines.push(String::new());
    lines.push(
        "Next step: run `kaji configure` to pick a provider; what was found is listed first."
            .to_string(),
    );
    lines.join("\n")
}
