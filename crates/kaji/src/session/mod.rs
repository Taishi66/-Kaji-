mod chat_history_search;
mod diagnostics;
mod export_markdown;
pub mod extension_data;
pub mod import_formats;
mod last_message_snippet;
mod legacy;
#[cfg(feature = "nostr")]
pub mod nostr_share;
mod rage;
mod redact;
pub mod session_manager;
mod session_naming;

pub use diagnostics::{
    config_path, generate_diagnostics, get_system_info, latest_llm_log_path, read_capped,
    read_tail, recent_cli_log_paths, DiagnosticsConfig, DiagnosticsError, DiagnosticsExtensions,
    DiagnosticsLevel, DiagnosticsLogs, DiagnosticsPrompt, DiagnosticsReport,
    DiagnosticsScheduledRecipe, DiagnosticsTextFile, SystemInfo,
};
pub use export_markdown::{
    export_session_to_markdown, message_to_markdown, user_projected_message_to_markdown,
};
pub use extension_data::{EnabledExtensionsState, ExtensionData, ExtensionState, TodoState};
pub use rage::{generate_rage_bundle, RageBundle};
pub use redact::redact_text;
pub use session_naming::MODEL_SESSION_NAMING_KEY;
pub use session_manager::{
    Session, SessionInsights, SessionManager, SessionNameUpdate, SessionType, SessionUpdateBuilder,
    UsageAggregate, UsageWindows,
};
