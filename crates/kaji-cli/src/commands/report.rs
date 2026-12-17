use std::path::PathBuf;

use anyhow::Result;
use kaji::config::Config;
use kaji::error_journal::redact::Redactor;
use kaji::error_journal::report::{self, DoctorLine, ReportOptions};
use kaji::session::SessionManager;

use crate::commands::configure::check::{run_check, CheckOptions};

pub const REPORT_HINT: &str = "Run `kaji report` to write a diagnostic report.";

#[derive(Debug, Clone, Default)]
pub struct ReportRequest {
    pub session_id: Option<String>,
    pub last: Option<String>,
    pub output: Option<PathBuf>,
    pub json: bool,
}

/// The offline doctor: no provider and no connector is contacted.
async fn doctor_lines(config: &Config) -> Vec<DoctorLine> {
    run_check(config, CheckOptions { offline: true })
        .await
        .items
        .into_iter()
        .map(|item| DoctorLine {
            status: serde_json::to_value(item.status)
                .ok()
                .and_then(|status| status.as_str().map(str::to_string))
                .unwrap_or_default(),
            item: item.label,
            detail: item.detail,
            fix: item.fix,
        })
        .collect()
}

/// Writes the report and returns the absolute paths written.
pub async fn write_report(request: &ReportRequest) -> Result<Vec<PathBuf>> {
    let options = ReportOptions {
        session_id: request.session_id.clone(),
        last: request
            .last
            .as_deref()
            .map(report::parse_window)
            .transpose()?,
    };
    let config = Config::global();
    let sessions = SessionManager::instance();
    let built = report::build(
        config,
        Some(&sessions),
        &kaji::error_journal::journal_path(),
        &options,
        doctor_lines(config).await,
    )
    .await;
    let redactor = Redactor::from_environment().with_connectors_of(config);
    let rendered = report::render(&built, &redactor);
    let output = request
        .output
        .clone()
        .unwrap_or_else(report::default_output);
    report::write(&rendered, &output, request.json)
}

pub async fn handle_report(request: ReportRequest) -> Result<()> {
    for path in write_report(&request).await? {
        println!("{}", path.display());
    }
    Ok(())
}
