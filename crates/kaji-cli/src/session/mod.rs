mod builder;
mod completion;
pub mod editor;
mod elicitation;
pub(crate) mod fresh;
mod input;
pub mod model_switch;
mod output;
mod paste;
pub mod slash_line;
pub mod streaming_buffer;
mod task_execution_display;
mod thinking;
pub mod waiting;

use crate::session::task_execution_display::{
    format_task_execution_notification, TASK_EXECUTION_NOTIFICATION_TYPE,
};
use kaji::conversation::{fix_conversation, merge_consecutive_messages_for_request, Conversation};
use std::env;
use std::io::Write;
use std::str::FromStr;
use tokio::signal::ctrl_c;
use tokio_util::task::AbortOnDropHandle;

pub use builder::{build_session, SessionBuilderConfig};
use console::Color;
use kaji::agents::platform_extensions::developer::shell::{
    parse_shell_output_notification, ShellOutputNotificationParams, ShellOutputStream,
};
use kaji::agents::AgentEvent;
use kaji::agents::SUBAGENT_TOOL_REQUEST_TYPE;
use kaji::permission::permission_confirmation::PrincipalType;
use kaji::permission::Permission;
use kaji::permission::PermissionConfirmation;
use kaji::providers::base::Provider;
use kaji::providers::base::ProviderUsage;
use kaji::utils::safe_truncate;

use anyhow::{Context, Result};
use completion::KajiCompleter;
use input::InputResult;
use kaji::agents::extension::{Envs, ExtensionConfig, PLATFORM_EXTENSIONS};
use kaji::agents::types::RetryConfig;
use kaji::agents::{Agent, SessionConfig, COMPACT_TRIGGERS};
use kaji::config::extensions::name_to_key;
use kaji::config::{Config, KajiMode};
use rmcp::model::ServerNotification;
use rmcp::model::{ElicitationAction, PromptMessage};
use rmcp::model::{ErrorCode, ErrorData};
use strum::VariantNames;

use kaji::config::paths::Paths;
use kaji::config::providers;
use kaji::conversation::message::{ActionRequiredData, Message, MessageContent};
use kaji::providers::inventory::ProviderInventoryService;
use kaji::session::SessionManager;
use rustyline::EditMode;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::io::IsTerminal;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio;
use tokio_util::sync::CancellationToken;
use tracing::warn;

const KAJI_PLANNER_CONTEXT_LIMIT: &str = "KAJI_PLANNER_CONTEXT_LIMIT";
const SHELL_STATUS_FALLBACK_WIDTH: usize = 120;
const SHELL_STATUS_MAX_LINES: usize = 3;
const SHELL_STATUS_RESERVED_WIDTH: usize = 2;

fn planner_provider_messages(plan_messages: &Conversation) -> Conversation {
    // The planner prompt has no turn-context instructions; drop the blocks.
    let projected_messages: Vec<Message> = plan_messages
        .agent_visible_messages()
        .into_iter()
        .filter(|message| !message.is_turn_context())
        .collect();
    let fixed = fix_conversation(Conversation::new_unvalidated(projected_messages)).0;
    Conversation::new_unvalidated(merge_consecutive_messages_for_request(
        fixed.messages().clone(),
    ))
}

#[derive(Serialize, Deserialize, Debug)]
struct JsonOutput {
    messages: Vec<Message>,
    metadata: JsonMetadata,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Serialize, Deserialize, Debug)]
struct JsonMetadata {
    total_tokens: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    input_tokens: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_tokens: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_read_input_tokens: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_write_input_tokens: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cost_usd: Option<f64>,
    status: String,
}

#[derive(Serialize, Debug)]
#[serde(tag = "type", rename_all = "snake_case")]
enum StreamEvent {
    Message {
        message: Message,
    },
    Notification {
        extension_id: String,
        #[serde(flatten)]
        data: NotificationData,
    },
    Error {
        error: String,
    },
    Complete {
        total_tokens: Option<i32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        input_tokens: Option<i32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        output_tokens: Option<i32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_read_input_tokens: Option<i32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_write_input_tokens: Option<i32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cost_usd: Option<f64>,
    },
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "snake_case")]
enum NotificationData {
    Log {
        message: String,
    },
    Progress {
        progress: f64,
        total: Option<f64>,
        message: Option<String>,
    },
}

pub enum RunMode {
    Normal,
    Plan,
}

struct HistoryManager {
    history_file: PathBuf,
    old_history_file: PathBuf,
}

impl HistoryManager {
    fn new() -> Self {
        Self {
            history_file: Paths::state_dir().join("history.txt"),
            old_history_file: Paths::config_dir().join("history.txt"),
        }
    }

    fn load(
        &self,
        editor: &mut rustyline::Editor<KajiCompleter, rustyline::history::DefaultHistory>,
    ) {
        if let Some(parent) = self.history_file.parent() {
            if !parent.exists() {
                if let Err(e) = std::fs::create_dir_all(parent) {
                    eprintln!("Warning: Failed to create history directory: {}", e);
                }
            }
        }

        let history_files = [&self.history_file, &self.old_history_file];
        if let Some(file) = history_files.iter().find(|f| f.exists()) {
            if let Err(err) = editor.load_history(file) {
                eprintln!("Warning: Failed to load command history: {}", err);
            }
        }
    }

    fn save(
        &self,
        editor: &mut rustyline::Editor<KajiCompleter, rustyline::history::DefaultHistory>,
    ) {
        if let Err(err) = editor.save_history(&self.history_file) {
            eprintln!("Warning: Failed to save command history: {}", err);
        } else if self.old_history_file.exists() {
            if let Err(err) = std::fs::remove_file(&self.old_history_file) {
                eprintln!("Warning: Failed to remove old history file: {}", err);
            }
        }
    }
}

pub struct CliSession {
    agent: Agent,
    messages: Conversation,
    session_id: String,
    completion_cache: Arc<std::sync::RwLock<CompletionCache>>,
    debug: bool,
    run_mode: RunMode,
    scheduled_job_id: Option<String>,
    max_turns: Option<u32>,
    edit_mode: Option<EditMode>,
    retry_config: Option<RetryConfig>,
    output_format: String,
    stats: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HintStatus {
    Default,
    Interrupted,
    MaybeExit,
}

// Cache structure for completion data
pub struct CompletionCache {
    pub prompts: HashMap<String, Vec<String>>,
    pub prompt_info: HashMap<String, output::PromptInfo>,
    pub provider_names: Vec<String>,
    pub provider_models: HashMap<String, Vec<String>>,
    pub current_session_provider: String,
    pub last_updated: Instant,
    pub hint_status: HintStatus,
}

impl CompletionCache {
    fn new() -> Self {
        Self {
            prompts: HashMap::new(),
            prompt_info: HashMap::new(),
            provider_names: Vec::new(),
            provider_models: HashMap::new(),
            current_session_provider: String::new(),
            last_updated: Instant::now(),
            hint_status: HintStatus::Default,
        }
    }
}

pub enum PlannerResponseType {
    Plan,
    ClarifyingQuestions,
}

/// Decide if the planner's response is a plan or a clarifying question
///
/// This function is called after the planner has generated a response
/// to the user's message. The response is either a plan or a clarifying
/// question.
pub async fn classify_planner_response(
    session_id: &str,
    message_text: String,
    provider: Arc<dyn Provider>,
    model_config: kaji_providers::model::ModelConfig,
) -> Result<PlannerResponseType> {
    let prompt = format!(
        "The text below is the output from an AI model which can either provide a plan or list of clarifying questions. Based on the text below, decide if the output is a \"plan\" or \"clarifying questions\".\n---\n{message_text}"
    );

    let message = Message::user().with_text(&prompt);
    let (result, _usage) = kaji::session_context::with_session_id(
        Some(session_id.to_string()),
        provider.complete(
            &model_config,
            "Reply only with the classification label: \"plan\" or \"clarifying questions\"",
            &[message],
            &[],
        ),
    )
    .await?;

    let predicted = result.as_concat_text();
    if predicted.to_lowercase().contains("plan") {
        Ok(PlannerResponseType::Plan)
    } else {
        Ok(PlannerResponseType::ClarifyingQuestions)
    }
}

fn planner_classification_text(response: &Message) -> Result<String> {
    let text = response.agent_visible_content().as_concat_text();
    anyhow::ensure!(
        !text.trim().is_empty(),
        "Planner returned no agent-visible text to classify"
    );
    Ok(text)
}

impl CliSession {
    #[allow(clippy::too_many_arguments)]
    pub async fn new(
        agent: Agent,
        session_id: String,
        debug: bool,
        scheduled_job_id: Option<String>,
        max_turns: Option<u32>,
        edit_mode: Option<EditMode>,
        retry_config: Option<RetryConfig>,
        output_format: String,
        stats: bool,
    ) -> Self {
        let messages = agent
            .config
            .session_manager
            .get_session(&session_id, true)
            .await
            .map(|session| session.conversation.unwrap_or_default())
            .unwrap();

        CliSession {
            agent,
            messages,
            session_id,
            completion_cache: Arc::new(std::sync::RwLock::new(CompletionCache::new())),
            debug,
            run_mode: RunMode::Normal,
            scheduled_job_id,
            max_turns,
            edit_mode,
            retry_config,
            output_format,
            stats,
        }
    }

    pub fn session_id(&self) -> &String {
        &self.session_id
    }

    pub fn into_parts(self) -> (Agent, String, Conversation) {
        (self.agent, self.session_id, self.messages)
    }

    /// Parse a stdio extension command string into an ExtensionConfig
    /// Format: "ENV1=val1 ENV2=val2 command args..."
    pub fn parse_stdio_extension(extension_command: &str) -> Result<ExtensionConfig> {
        let mut parts = kaji::utils::split_command_args(extension_command)?;
        let mut envs = HashMap::new();

        while let Some(part) = parts.first() {
            if !part.contains('=') {
                break;
            }
            let env_part = parts.remove(0);
            let (key, value) = env_part.split_once('=').unwrap();
            envs.insert(key.to_string(), value.to_string());
        }

        if parts.is_empty() {
            return Err(anyhow::anyhow!("No command provided in extension string"));
        }

        let cmd = parts.remove(0);
        let name = std::path::Path::new(&cmd)
            .file_name()
            .and_then(|f| f.to_str())
            .unwrap_or("unnamed")
            .to_string();

        Ok(ExtensionConfig::Stdio {
            name,
            cmd,
            args: parts,
            envs: Envs::new(envs),
            env_keys: Vec::new(),
            description: kaji::config::DEFAULT_EXTENSION_DESCRIPTION.to_string(),
            timeout: Some(kaji::config::DEFAULT_EXTENSION_TIMEOUT),
            cwd: None,
            bundled: None,
            available_tools: Vec::new(),
        })
    }

    pub fn parse_streamable_http_extension(extension_url: &str, timeout: u64) -> ExtensionConfig {
        let name = url::Url::parse(extension_url)
            .ok()
            .map(|u| {
                let mut s = String::new();
                if let Some(host) = u.host_str() {
                    s.push_str(host);
                }
                if let Some(port) = u.port() {
                    s.push('_');
                    s.push_str(&port.to_string());
                }
                let path = u.path().trim_matches('/');
                if !path.is_empty() {
                    s.push('_');
                    s.push_str(path);
                }
                name_to_key(&s)
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "unnamed".to_string());

        ExtensionConfig::StreamableHttp {
            name,
            uri: extension_url.to_string(),
            envs: Envs::new(HashMap::new()),
            env_keys: Vec::new(),
            headers: HashMap::new(),
            description: kaji::config::DEFAULT_EXTENSION_DESCRIPTION.to_string(),
            timeout: Some(timeout),
            socket: None,
            bundled: None,
            available_tools: Vec::new(),
        }
    }

    /// Parse builtin extension names (comma-separated) into ExtensionConfigs
    pub fn parse_builtin_extensions(builtin_name: &str) -> Vec<ExtensionConfig> {
        builtin_name
            .split(',')
            .map(|name| {
                let extension_name = name.trim();
                if PLATFORM_EXTENSIONS.contains_key(extension_name) {
                    ExtensionConfig::Platform {
                        name: extension_name.to_string(),
                        description: extension_name.to_string(),
                        display_name: None,
                        bundled: None,
                        available_tools: Vec::new(),
                    }
                } else {
                    ExtensionConfig::Builtin {
                        name: extension_name.to_string(),
                        display_name: None,
                        timeout: None,
                        bundled: None,
                        description: extension_name.to_string(),
                        available_tools: Vec::new(),
                    }
                }
            })
            .collect()
    }

    async fn add_and_persist_extensions(&mut self, configs: Vec<ExtensionConfig>) -> Result<()> {
        for config in configs {
            self.agent
                .add_extension(config, &self.session_id)
                .await
                .map_err(|e| anyhow::anyhow!("Failed to start extension: {}", e))?;
        }

        self.invalidate_completion_cache().await;

        Ok(())
    }

    pub async fn add_extension(&mut self, extension_command: String) -> Result<()> {
        let config = Self::parse_stdio_extension(&extension_command)?;
        self.add_and_persist_extensions(vec![config]).await
    }

    pub async fn add_streamable_http_extension(&mut self, extension_url: String) -> Result<()> {
        let config = Self::parse_streamable_http_extension(
            &extension_url,
            kaji::config::DEFAULT_EXTENSION_TIMEOUT,
        );
        self.add_and_persist_extensions(vec![config]).await
    }

    pub async fn add_builtin(&mut self, builtin_name: String) -> Result<()> {
        let configs = Self::parse_builtin_extensions(&builtin_name);
        self.add_and_persist_extensions(configs).await
    }

    pub async fn list_prompts(
        &mut self,
        extension: Option<String>,
    ) -> Result<HashMap<String, Vec<String>>> {
        let prompts = self.agent.list_extension_prompts(&self.session_id).await;

        // Early validation if filtering by extension
        if let Some(filter) = &extension {
            if !prompts.contains_key(filter) {
                return Err(anyhow::anyhow!("Extension '{}' not found", filter));
            }
        }

        // Convert prompts into filtered map of extension names to prompt names
        Ok(prompts
            .into_iter()
            .filter(|(ext, _)| extension.as_ref().is_none_or(|f| f == ext))
            .map(|(extension, prompt_list)| {
                let names = prompt_list.into_iter().map(|p| p.name).collect();
                (extension, names)
            })
            .collect())
    }

    pub async fn get_prompt_info(&mut self, name: &str) -> Result<Option<output::PromptInfo>> {
        let prompts = self.agent.list_extension_prompts(&self.session_id).await;

        // Find which extension has this prompt
        for (extension, prompt_list) in prompts {
            if let Some(prompt) = prompt_list.iter().find(|p| p.name == name) {
                return Ok(Some(output::PromptInfo {
                    name: prompt.name.clone(),
                    description: prompt.description.clone(),
                    arguments: prompt.arguments.clone(),
                    extension: Some(extension),
                }));
            }
        }

        Ok(None)
    }

    pub async fn get_prompt(&mut self, name: &str, arguments: Value) -> Result<Vec<PromptMessage>> {
        Ok(self
            .agent
            .get_prompt(&self.session_id, name, arguments)
            .await?
            .messages)
    }

    /// Process a single message and get the response
    pub(crate) async fn process_message(
        &mut self,
        message: Message,
        cancel_token: CancellationToken,
        interactive: bool,
    ) -> Result<()> {
        let cancel_token = cancel_token.clone();
        self.push_message(message);
        self.process_agent_response(interactive, cancel_token)
            .await?;
        Ok(())
    }

    /// Start an interactive session, optionally with an initial message
    pub async fn interactive(&mut self, prompt: Option<String>) -> Result<()> {
        let result = self.run_interactive(prompt).await;

        self.agent
            .emit_hook(kaji::hooks::HookEvent::SessionEnd, &self.session_id)
            .await;

        if result.is_ok() {
            println!(
                "\n  {} {}",
                console::style("●").red(),
                console::style(format!("session closed · {}", &self.session_id)).dim()
            );
        }

        result
    }

    async fn run_interactive(&mut self, prompt: Option<String>) -> Result<()> {
        if let Some(prompt) = prompt {
            let msg = Message::user().with_text(&prompt);
            self.process_message(msg, CancellationToken::default(), true)
                .await?;
        }

        self.update_completion_cache().await?;

        let mut editor = self.create_editor()?;
        let history_manager = HistoryManager::new();
        history_manager.load(&mut editor);

        loop {
            self.display_context_usage().await?;

            let conversation_strings: Vec<String> = self
                .messages
                .user_visible_messages()
                .iter()
                .map(|msg| {
                    let role = match msg.role {
                        rmcp::model::Role::User => "User",
                        rmcp::model::Role::Assistant => "Assistant",
                    };
                    format!("## {}: {}", role, msg.as_concat_text())
                })
                .collect();

            output::run_status_hook("waiting");
            let input = input::get_input(&mut editor, Some(&conversation_strings))?;
            if matches!(input, InputResult::Exit) {
                break;
            }
            self.handle_input(input, &history_manager, &mut editor, &conversation_strings)
                .await?;
        }

        Ok(())
    }

    fn create_editor(
        &self,
    ) -> Result<rustyline::Editor<KajiCompleter, rustyline::history::DefaultHistory>> {
        let builder =
            rustyline::Config::builder().completion_type(rustyline::CompletionType::Circular);
        let builder = match self.edit_mode {
            Some(mode) => builder.edit_mode(mode),
            None => builder.edit_mode(EditMode::Emacs),
        };
        let config = builder.build();
        let mut editor =
            rustyline::Editor::<KajiCompleter, rustyline::history::DefaultHistory>::with_config(
                config,
            )?;
        let completer = KajiCompleter::new(self.completion_cache.clone());
        editor.set_helper(Some(completer));
        Ok(editor)
    }

    async fn handle_input(
        &mut self,
        input: InputResult,
        history: &HistoryManager,
        editor: &mut rustyline::Editor<KajiCompleter, rustyline::history::DefaultHistory>,
        conversation_messages: &[String],
    ) -> Result<()> {
        match input {
            InputResult::Message(content) => {
                self.handle_message_input(&content, history, editor).await?;
            }
            InputResult::Exit => unreachable!("Exit is handled in the main loop"),
            InputResult::AddExtension(cmd) => {
                history.save(editor);
                match self.add_extension(cmd.clone()).await {
                    Ok(_) => output::render_extension_success(&cmd),
                    Err(e) => output::render_extension_error(&cmd, &e.to_string()),
                }
            }
            InputResult::AddBuiltin(names) => {
                history.save(editor);
                match self.add_builtin(names.clone()).await {
                    Ok(_) => output::render_builtin_success(&names),
                    Err(e) => output::render_builtin_error(&names, &e.to_string()),
                }
            }
            InputResult::ToggleTheme => {
                history.save(editor);
                self.handle_toggle_theme();
            }
            InputResult::ToggleFullToolOutput => {
                history.save(editor);
                self.handle_toggle_full_tool_output();
            }
            InputResult::SelectTheme(theme_name) => {
                history.save(editor);
                self.handle_select_theme(&theme_name);
            }
            InputResult::Retry => {}
            InputResult::ListPrompts(extension) => {
                history.save(editor);
                match self.list_prompts(extension).await {
                    Ok(prompts) => output::render_prompts(&prompts),
                    Err(e) => output::render_error(&e.to_string()),
                }
            }
            InputResult::KajiMode(mode) => {
                history.save(editor);
                self.handle_kaji_mode(&mode).await?;
            }
            InputResult::Model(options) => {
                history.save(editor);
                self.handle_model(options).await?;
            }
            InputResult::Effort(options) => {
                history.save(editor);
                self.handle_effort(options).await?;
            }
            InputResult::Plan(options) => {
                self.handle_plan_mode(options).await?;
            }
            InputResult::EndPlan => {
                self.run_mode = RunMode::Normal;
                output::render_exit_plan_mode();
            }
            InputResult::Clear => {
                history.save(editor);
                self.handle_clear().await?;
            }
            InputResult::PromptCommand(opts) => {
                history.save(editor);
                self.handle_prompt_command(opts).await?;
            }
            InputResult::Recipe(filepath_opt) => {
                history.save(editor);
                self.handle_recipe(filepath_opt).await;
            }
            InputResult::Compact => {
                history.save(editor);
                self.handle_compact().await?;
            }
            InputResult::Edit(prefill) => {
                history.save(editor);
                match crate::session::editor::resolve_editor_command() {
                    Some(editor_cmd) => {
                        let messages: Vec<&str> =
                            conversation_messages.iter().map(|s| s.as_str()).collect();
                        match crate::session::editor::get_editor_input(
                            &editor_cmd,
                            &messages,
                            prefill.as_deref(),
                        ) {
                            Ok((message, true)) => {
                                editor.add_history_entry(message.as_str())?;
                                history.save(editor);
                                self.handle_message_input(&message, history, editor).await?;
                            }
                            Ok((_, false)) => {}
                            Err(e) => {
                                output::render_error(&format!("Failed to open editor: {}", e));
                            }
                        }
                    }
                    None => {
                        output::render_error(
                            "No editor found. Set one with:\n  \
                                 kaji configure set kaji_prompt_editor \"vim\"\n  \
                                 or set $VISUAL or $EDITOR in your shell.",
                        );
                    }
                }
            }
            InputResult::LoadSkills(names) => {
                history.save(editor);
                self.handle_load_skills(&names).await?;
            }
            InputResult::ListSkills => {
                history.save(editor);
                self.handle_list_skills().await?;
            }
        }
        Ok(())
    }

    async fn handle_message_input(
        &mut self,
        content: &str,
        history: &HistoryManager,
        editor: &mut rustyline::Editor<KajiCompleter, rustyline::history::DefaultHistory>,
    ) -> Result<()> {
        match self.run_mode {
            RunMode::Normal => {
                history.save(editor);
                self.push_message(Message::user().with_text(content));

                let _provider = self.agent.provider().await?;

                println!();
                output::run_status_hook("thinking");
                output::show_thinking();
                let start_time = Instant::now();
                self.process_agent_response(true, CancellationToken::default())
                    .await?;
                output::hide_thinking();

                let elapsed = start_time.elapsed();
                let elapsed_str = format_elapsed_time(elapsed);
                println!("{}", console::style(format!("  ⏱ {}", elapsed_str)).dim());
            }
            RunMode::Plan => {
                let mut plan_messages = self.messages.clone();
                plan_messages.push(Message::user().with_text(content));
                let (reasoner, reasoner_model_config) = get_reasoner().await?;
                self.plan_with_reasoner_model(plan_messages, reasoner, reasoner_model_config)
                    .await?;
            }
        }
        Ok(())
    }

    fn handle_toggle_theme(&self) {
        let current = output::get_theme();
        let new_theme = match current {
            output::Theme::Ansi => {
                println!("Switching to Light theme");
                output::Theme::Light
            }
            output::Theme::Light => {
                println!("Switching to Dark theme");
                output::Theme::Dark
            }
            output::Theme::Dark => {
                println!("Switching to Ansi theme");
                output::Theme::Ansi
            }
        };
        output::set_theme(new_theme);
    }

    fn handle_select_theme(&self, theme_name: &str) {
        let new_theme = match theme_name {
            "light" => {
                println!("Switching to Light theme");
                output::Theme::Light
            }
            "dark" => {
                println!("Switching to Dark theme");
                output::Theme::Dark
            }
            "ansi" => {
                println!("Switching to Ansi theme");
                output::Theme::Ansi
            }
            _ => output::Theme::Dark,
        };
        output::set_theme(new_theme);
    }

    fn handle_toggle_full_tool_output(&self) {
        let enabled = output::toggle_full_tool_output();
        if enabled {
            println!(
                "{}",
                console::style(
                    "✓ Full tool output enabled - tool parameters will no longer be truncated"
                )
                .green()
            );
        } else {
            println!(
                "{}",
                console::style(
                    "✓ Full tool output disabled - tool parameters will be truncated to fit terminal width"
                )
                .dim()
            );
        }
    }

    /// Switches the session to `mode`; under the team's lock, returns what
    /// the user reads instead.
    async fn switch_kaji_mode(&self, mode: KajiMode) -> Result<Option<String>> {
        match self.agent.update_kaji_mode(mode, &self.session_id).await {
            Ok(()) => Ok(None),
            Err(error) => match error.downcast_ref::<kaji::config::ModeLocked>() {
                Some(locked) => Ok(Some(locked.to_string())),
                None => Err(error),
            },
        }
    }

    async fn handle_kaji_mode(&self, mode: &str) -> Result<()> {
        let config = Config::global();
        let mode = match KajiMode::from_str(&mode.to_lowercase()) {
            Ok(mode) => mode,
            Err(_) => {
                output::render_error(&format!(
                    "Invalid mode '{mode}'. Mode must be one of: {}",
                    KajiMode::VARIANTS.join(", ")
                ));
                return Ok(());
            }
        };
        if let Some(refusal) = self.switch_kaji_mode(mode).await? {
            output::render_error(&refusal);
            return Ok(());
        }
        config.set_kaji_mode(mode)?;
        output::kaji_mode_message(&format!("Kaji mode set to '{mode}'"));
        Ok(())
    }

    #[cfg(test)]
    fn model_switch_refusal(&self, provider: &str, model: &str) -> Option<String> {
        self.agent
            .check_model_switch(provider, model)
            .err()
            .map(|locked| locked.to_string())
    }

    async fn handle_model(&mut self, options: input::ModelCommandOptions) -> Result<()> {
        if options.provider.is_none() && options.model.is_none() {
            let provider = self.agent.provider().await?;
            let current_model_config = self
                .agent
                .model_config_for_session(&self.session_id)
                .await?;
            output::kaji_mode_message(&format!(
                "Current session model: '{}' (provider '{}')\n\
                 Tip: use '/model <name>' to switch model, or '/model --provider <name> [model]' to switch provider.",
                current_model_config.model_name,
                provider.get_name()
            ));
            return Ok(());
        }

        let requested_provider = options
            .provider
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if options.provider.is_some() && requested_provider.is_none() {
            output::render_error("Provider name is required after '--provider'.");
            return Ok(());
        }

        if options
            .model
            .as_deref()
            .is_some_and(|model| model.split_whitespace().count() > 1)
        {
            output::render_error("Unexpected arguments after model name.");
            return Ok(());
        }

        let request = model_switch::SwitchRequest {
            provider: requested_provider.map(str::to_string),
            model: options.model.clone(),
        };
        let switch = match model_switch::prepare(&self.agent, &self.session_id, request, None).await
        {
            Err(refusal) => {
                output::render_error(&refusal);
                return Ok(());
            }
            Ok(model_switch::Prepared::Unchanged(message)) => {
                output::kaji_mode_message(&message);
                return Ok(());
            }
            Ok(model_switch::Prepared::Switch(switch)) => switch,
        };

        for note in &switch.notes {
            eprintln!("{}", console::style(format!("Warning: {note}")).yellow());
        }

        if let Err(error) = model_switch::apply(&self.agent, &self.session_id, &switch).await {
            output::render_error(&format!(
                "Model not switched: {error:#}. Session continues with '{}' (provider '{}').",
                switch.from_model, switch.from_provider
            ));
            return Ok(());
        }

        self.update_completion_cache().await?;

        if switch.to_provider == switch.from_provider {
            output::kaji_mode_message(&format!(
                "Session model switched from '{}' to '{}' for provider '{}'",
                switch.from_model, switch.to_model, switch.from_provider
            ));
        } else {
            output::kaji_mode_message(&format!(
                "Session switched from provider '{}' / model '{}' to provider '{}' / model '{}'",
                switch.from_provider, switch.from_model, switch.to_provider, switch.to_model
            ));
        }
        Ok(())
    }

    async fn handle_effort(&mut self, options: input::EffortCommandOptions) -> Result<()> {
        let provider = self.agent.provider().await?;
        let provider_name = provider.get_name().to_string();

        if provider_name.ends_with("-acp") {
            output::render_error(
                "Session thinking-effort switching is not supported for ACP providers in the CLI.",
            );
            return Ok(());
        }

        if provider.manages_own_context() {
            output::render_error(&format!(
                "Session thinking-effort switching is not supported for provider '{}' because it manages its own conversation context.",
                provider_name
            ));
            return Ok(());
        }

        let current_model_config = self
            .agent
            .model_config_for_session(&self.session_id)
            .await?;
        let configured_effort = Config::global().get_kaji_thinking_effort();
        let current_effort = current_model_config.thinking_effort().or(configured_effort);
        let effort_was_set = options.effort.is_some();

        let target_effort = match options.effort {
            Some(level) => match level.parse::<kaji_providers::thinking::ThinkingEffort>() {
                Ok(effort) => effort,
                Err(_) => {
                    output::render_error(&format!(
                        "Unknown thinking effort '{}'. Use one of: off, low, medium, high, max.",
                        level
                    ));
                    return Ok(());
                }
            },
            None => {
                let next = next_thinking_effort(current_effort);
                output::kaji_mode_message(&format!(
                    "Thinking effort for this session: {} -> {}",
                    display_effort(current_effort),
                    next
                ));
                next
            }
        };

        self.agent
            .update_thinking_effort(&self.session_id, target_effort)
            .await?;

        if effort_was_set {
            output::kaji_mode_message(&format!(
                "Session thinking effort set to '{}' (was {})",
                target_effort,
                display_effort(current_effort)
            ));
        }
        Ok(())
    }

    async fn handle_plan_mode(&mut self, options: input::PlanCommandOptions) -> Result<()> {
        self.run_mode = RunMode::Plan;
        output::render_enter_plan_mode();

        if options.message_text.is_empty() {
            return Ok(());
        }

        let mut plan_messages = self.messages.clone();
        plan_messages.push(Message::user().with_text(&options.message_text));

        let (reasoner, reasoner_model_config) = get_reasoner().await?;
        self.plan_with_reasoner_model(plan_messages, reasoner, reasoner_model_config)
            .await
    }

    async fn handle_clear(&mut self) -> Result<()> {
        if let Err(e) = self
            .agent
            .config
            .session_manager
            .replace_conversation(&self.session_id, &Conversation::default())
            .await
        {
            output::render_error(&format!("Failed to clear session: {}", e));
            return Ok(());
        }

        if let Err(e) = self
            .agent
            .config
            .session_manager
            .update(&self.session_id)
            .usage(kaji_providers::conversation::token_usage::Usage::new(
                Some(0),
                Some(0),
                Some(0),
            ))
            .apply()
            .await
        {
            output::render_error(&format!("Failed to reset token counts: {}", e));
            return Ok(());
        }

        self.messages.clear();
        tracing::info!("Chat context cleared by user.");
        output::render_message(
            &Message::assistant().with_text("Chat context cleared.\n"),
            self.debug,
        );
        Ok(())
    }

    async fn handle_recipe(&mut self, filepath_opt: Option<String>) {
        println!("{}", console::style("Generating Recipe").green());

        output::show_thinking();
        let recipe = self
            .agent
            .create_recipe(&self.session_id, self.messages.clone())
            .await;
        output::hide_thinking();

        match recipe {
            Ok(recipe) => {
                let filepath_str = filepath_opt.as_deref().unwrap_or("recipe.yaml");
                match self.save_recipe(&recipe, filepath_str) {
                    Ok(path) => println!(
                        "{}",
                        console::style(format!("Saved recipe to {}", path.display())).green()
                    ),
                    Err(e) => println!("{}", console::style(e).red()),
                }
            }
            Err(e) => {
                println!(
                    "{}: {:?}",
                    console::style("Failed to generate recipe").red(),
                    e
                );
            }
        }
    }

    async fn handle_load_skills(&mut self, names: &[String]) -> Result<()> {
        // NOTE: We don't validate the skill names here because the load_skill tool will
        // handle that and provide feedback to the user if any skill names are invalid.
        let message = format!(
            "Use the load_skill tool to load the following skills: {}.",
            names
                .iter()
                .map(|n| format!("\"{}\"", n))
                .collect::<Vec<_>>()
                .join(", ")
        );
        self.push_message(Message::user().with_text(&message));
        output::show_thinking();
        let result = self
            .process_agent_response(true, CancellationToken::default())
            .await;
        output::hide_thinking();
        result?;

        Ok(())
    }

    async fn handle_list_skills(&mut self) -> Result<()> {
        use comfy_table::{presets, Cell, ContentArrangement, Table};
        use kaji::custom_requests::SourceType;
        use kaji::skills::list_installed_skills;
        let cwd = std::env::current_dir().unwrap_or_default();
        let skills = list_installed_skills(Some(&cwd));

        if skills.is_empty() {
            println!("{}", console::style("No skills available.").yellow());
            return Ok(());
        }

        let mut table = Table::new();
        table.set_content_arrangement(ContentArrangement::Dynamic);
        table.load_preset(presets::ASCII_FULL);
        table.set_header(vec!["Skill", "Location", "Description"]);

        let mut sorted_skills = skills;
        sorted_skills.sort_by(|a, b| a.name.cmp(&b.name));

        for skill in &sorted_skills {
            let location = if skill.source_type == SourceType::BuiltinSkill {
                "built-in"
            } else if skill.global {
                "global"
            } else {
                "project"
            };
            table.add_row(vec![
                Cell::new(&skill.name),
                Cell::new(location),
                Cell::new(&skill.description),
            ]);
        }

        println!("{table}");
        Ok(())
    }

    async fn handle_compact(&mut self) -> Result<()> {
        let prompt = "Are you sure you want to compact this conversation? This will condense the message history.";
        let should_summarize = match cliclack::confirm(prompt).initial_value(true).interact() {
            Ok(choice) => choice,
            Err(e) => {
                if e.kind() == std::io::ErrorKind::Interrupted {
                    false
                } else {
                    return Err(e.into());
                }
            }
        };

        if should_summarize {
            self.push_message(Message::user().with_text(COMPACT_TRIGGERS[0]));
            output::show_thinking();
            self.process_agent_response(true, CancellationToken::default())
                .await?;
            output::hide_thinking();
        } else {
            println!("{}", console::style("Compaction cancelled.").yellow());
        }
        Ok(())
    }

    async fn plan_with_reasoner_model(
        &mut self,
        plan_messages: Conversation,
        reasoner: Arc<dyn Provider>,
        model_config: kaji_providers::model::ModelConfig,
    ) -> Result<(), anyhow::Error> {
        let plan_prompt = self.agent.get_plan_prompt(&self.session_id).await?;
        let provider_messages = planner_provider_messages(&plan_messages);
        output::show_thinking();
        let (plan_response, _usage) = kaji::session_context::with_session_id(
            Some(self.session_id.clone()),
            reasoner.complete(
                &model_config,
                &plan_prompt,
                provider_messages.messages(),
                &[],
            ),
        )
        .await?;
        let classifier_text = planner_classification_text(&plan_response);
        let plan_response = plan_response.user_visible_content();
        output::render_message(&plan_response, self.debug);
        output::hide_thinking();
        let classifier_text = classifier_text?;
        anyhow::ensure!(
            !plan_response.content.is_empty(),
            "Planner returned no user-visible content"
        );
        let planner_response_type = classify_planner_response(
            &self.session_id,
            classifier_text,
            self.agent.provider().await?,
            self.agent
                .model_config_for_session(&self.session_id)
                .await?,
        )
        .await?;

        match planner_response_type {
            PlannerResponseType::Plan => {
                println!();
                let should_act = match cliclack::confirm(
                    "Do you want to clear message history & act on this plan?",
                )
                .initial_value(true)
                .interact()
                {
                    Ok(choice) => choice,
                    Err(e) => {
                        if e.kind() == std::io::ErrorKind::Interrupted {
                            false // If interrupted, set should_act to false
                        } else {
                            return Err(e.into());
                        }
                    }
                };
                if should_act {
                    output::render_act_on_plan();
                    self.run_mode = RunMode::Normal;
                    // set kaji mode: auto if that isn't already the case
                    let config = Config::global();
                    let curr_kaji_mode = config.get_kaji_mode().unwrap_or_default();
                    if curr_kaji_mode != KajiMode::Auto {
                        config.set_kaji_mode(KajiMode::Auto).unwrap();
                    }

                    // clear the messages before acting on the plan
                    self.messages.clear();
                    // add the plan response as a user message
                    let plan_message = Message::user().with_text(plan_response.as_concat_text());
                    self.push_message(plan_message);
                    // act on the plan
                    output::show_thinking();
                    self.process_agent_response(true, CancellationToken::default())
                        .await?;
                    output::hide_thinking();

                    // Reset run & kaji mode
                    if curr_kaji_mode != KajiMode::Auto {
                        config.set_kaji_mode(curr_kaji_mode)?;
                    }
                } else {
                    // add the plan response (assistant message) & carry the conversation forward
                    // in the next round, the user might wanna slightly modify the plan
                    self.push_message(plan_response);
                }
            }
            PlannerResponseType::ClarifyingQuestions => {
                // add the plan response (assistant message) & carry the conversation forward
                // in the next round, the user will answer the clarifying questions
                self.push_message(plan_response);
            }
        }

        Ok(())
    }

    /// Process a single message and exit
    pub async fn headless(&mut self, prompt: String) -> Result<()> {
        if let Some(refusal) =
            unattended_approval_refusal(Config::global().get_kaji_mode().unwrap_or_default())
        {
            let error = anyhow::anyhow!(refusal);
            self.emit_machine_readable_error(&error).await?;
            return Err(error);
        }
        if let Some(notice) = self.agent.cascade_notice(&self.session_id).await {
            eprintln!("{}", console::style(format!("cascade: {notice}")).yellow());
        }
        let message = Message::user().with_text(&prompt);
        let result = self
            .process_message(message, CancellationToken::default(), false)
            .await;
        self.agent
            .emit_hook(kaji::hooks::HookEvent::SessionEnd, &self.session_id)
            .await;
        if let Err(error) = &result {
            if error.downcast_ref::<IncompleteRun>().is_none() {
                self.emit_machine_readable_error(error).await?;
            }
        }
        result
    }

    // Scripts consuming json/stream-json read stdout only, so a failed run must
    // still end with a parseable error record there.
    async fn emit_machine_readable_error(&self, error: &anyhow::Error) -> Result<()> {
        match self.output_format.as_str() {
            "json" => {
                let json_output = JsonOutput {
                    messages: self.messages.user_visible_messages(),
                    metadata: self.json_metadata("error").await,
                    error: Some(error.to_string()),
                };
                println!("{}", serde_json::to_string_pretty(&json_output)?);
            }
            "stream-json" => emit_stream_event(&StreamEvent::Error {
                error: error.to_string(),
            }),
            _ => {}
        }
        Ok(())
    }

    async fn json_metadata(&self, status: &str) -> JsonMetadata {
        match self
            .agent
            .config
            .session_manager
            .get_session_usage_totals(&self.session_id)
            .await
        {
            Ok(totals) => JsonMetadata {
                total_tokens: totals.accumulated_usage.total_tokens,
                input_tokens: totals.accumulated_usage.input_tokens,
                output_tokens: totals.accumulated_usage.output_tokens,
                cache_read_input_tokens: totals.accumulated_usage.cache_read_input_tokens,
                cache_write_input_tokens: totals.accumulated_usage.cache_write_input_tokens,
                cost_usd: totals.accumulated_cost,
                status: status.to_string(),
            },
            Err(_) => JsonMetadata {
                total_tokens: None,
                input_tokens: None,
                output_tokens: None,
                cache_read_input_tokens: None,
                cache_write_input_tokens: None,
                cost_usd: None,
                status: status.to_string(),
            },
        }
    }

    async fn process_agent_response(
        &mut self,
        interactive: bool,
        cancel_token: CancellationToken,
    ) -> Result<()> {
        let is_json_mode = self.output_format == "json";
        let is_stream_json_mode = self.output_format == "stream-json";

        let session_config = SessionConfig {
            id: self.session_id.clone(),
            schedule_id: self.scheduled_job_id.clone(),
            max_turns: self.max_turns,
            retry_config: self.retry_config.clone(),
        };
        let user_message = self
            .messages
            .last()
            .ok_or_else(|| anyhow::anyhow!("No user message"))?;

        let cancel_token_interrupt = cancel_token.clone();
        let handle = tokio::spawn(async move {
            if ctrl_c().await.is_ok() {
                cancel_token_interrupt.cancel();
            }
        });
        let _drop_handle = AbortOnDropHandle::new(handle);
        let mut stalls = kaji::agents::provider_stall::subscribe();
        let _stall_printer = AbortOnDropHandle::new(tokio::spawn(async move {
            let mut last = String::new();
            while let Ok(stall) = stalls.recv().await {
                let status = waiting::waiting_text(&stall);
                if status != last {
                    eprintln!("kaji: {status} (Ctrl+C cancels)");
                    last = status;
                }
            }
        }));

        let mut stream = self
            .agent
            .reply(
                user_message.clone(),
                session_config.clone(),
                Some(cancel_token.clone()),
            )
            .await?;

        let mut progress_bars = output::McpSpinners::new();
        let cancel_token_clone = cancel_token.clone();
        let mut markdown_buffer = streaming_buffer::MarkdownBuffer::new();
        let mut prompted_credits_urls: HashSet<String> = HashSet::new();
        let mut thinking_header_shown = false;
        let run_started = Instant::now();
        let mut first_token_at: Option<Instant> = None;
        let mut last_usage: Option<ProviderUsage> = None;
        let mut run_tokens = RunTokens::default();

        use futures::StreamExt;
        loop {
            tokio::select! {
                result = stream.next() => {
                    match result {
                        Some(Ok(AgentEvent::Message(message))) => {
                            if first_token_at.is_none() && message_has_text(&message) {
                                first_token_at = Some(Instant::now());
                            }
                            if let Some((id, tool_name, security_prompt)) = find_tool_confirmation(&message) {
                                let confirmed_write =
                                    kaji::config::connectors::is_confirmed_write(&tool_name);
                                let permission = if interactive {
                                    prompt_tool_confirmation(&security_prompt, !confirmed_write)?
                                } else if confirmed_write {
                                    headless_confirmation(&tool_name)
                                } else {
                                    // Non-interactive/headless mode: refuse to run in
                                    // Approve/SmartApprove modes since auto-allowing would
                                    // bypass the safety contract those modes are meant to enforce.
                                    let config = Config::global();
                                    let kaji_mode = config.get_kaji_mode().unwrap_or(KajiMode::Auto);
                                    if kaji_mode == KajiMode::Approve || kaji_mode == KajiMode::SmartApprove {
                                        cancel_token_clone.cancel();
                                        drop(stream);
                                        return Err(anyhow::anyhow!(
                                            "{}",
                                            approval_needed_refusal(kaji_mode, &tool_name)
                                        ));
                                    }
                                    tracing::warn!(
                                        "Tool confirmation required in non-interactive mode, auto-allowing"
                                    );
                                    Permission::AllowOnce
                                };

                                if permission == Permission::Cancel {
                                    output::render_text("Tool call cancelled. Returning to chat...", Some(Color::Yellow), true);
                                    self.agent.handle_confirmation(id.clone(), PermissionConfirmation {
                                        principal_type: PrincipalType::Tool,
                                        permission: Permission::DenyOnce,
                                    }).await;
                                    let mut response_message = Message::user();
                                    response_message.content.push(MessageContent::tool_response(
                                        id,
                                        Err(ErrorData {
                                            code: ErrorCode::INVALID_REQUEST,
                                            message: std::borrow::Cow::from("Tool call cancelled by user"),
                                            data: None,
                                        }),
                                    ));
                                    self.messages.push(response_message);
                                    cancel_token_clone.cancel();
                                    drop(stream);
                                    break;
                                }
                                self.agent.handle_confirmation(id, PermissionConfirmation {
                                    principal_type: PrincipalType::Tool,
                                    permission,
                                }).await;
                            } else if let Some((elicitation_id, elicitation_message, schema)) = find_elicitation_request(&message) {
                                if !interactive {
                                    // Non-interactive/headless mode: cannot collect user input
                                    tracing::warn!(
                                        "Elicitation requested in non-interactive mode, cancelling"
                                    );
                                    cancel_token_clone.cancel();
                                    drop(stream);
                                    return Err(anyhow::anyhow!(
                                        "Elicitation requested but no interactive terminal is available to collect user input"
                                    ));
                                }

                                output::hide_thinking();
                                let _ = progress_bars.hide();

                                match elicitation::collect_elicitation_input(&elicitation_message, &schema) {
                                    Ok(input) => {
                                        match &input.action {
                                            ElicitationAction::Decline => {
                                                output::render_text("Information request declined.", Some(Color::Yellow), true);
                                            }
                                            ElicitationAction::Cancel => {
                                                output::render_text("Information request cancelled.", Some(Color::Yellow), true);
                                            }
                                            ElicitationAction::Accept => {}
                                            _ => {}
                                        }

                                        let should_cancel = input.action == ElicitationAction::Cancel;
                                        let action = input.action;
                                        let user_data_value = serde_json::to_value(input.user_data)
                                            .unwrap_or(serde_json::Value::Object(serde_json::Map::new()));
                                        let response_message = Message::user()
                                            .with_content(MessageContent::action_required_elicitation_response(
                                                elicitation_id,
                                                user_data_value,
                                                action,
                                            ))
                                            .with_visibility(false, true);
                                        self.messages.push(response_message.clone());
                                        // Elicitation responses return an empty stream - the response
                                        // unblocks the waiting tool call via ActionRequiredManager
                                        let _ = self.agent.reply(response_message, session_config.clone(), Some(cancel_token.clone())).await?;
                                        if should_cancel {
                                            cancel_token_clone.cancel();
                                            drop(stream);
                                            break;
                                        }
                                    }
                                    Err(e) => {
                                        output::render_error(&format!("Failed to collect input: {}", e));
                                        cancel_token_clone.cancel();
                                        drop(stream);
                                        break;
                                    }
                                }
                            } else if !interactive && kaji::agents::cascade::notice_route(&message).is_some() {
                                if !is_json_mode && !is_stream_json_mode {
                                    // The notice leaves stdout for stderr, not the line break
                                    // that separates what comes before it from what follows.
                                    output::flush_markdown_buffer_current_theme(&mut markdown_buffer);
                                    println!();
                                }
                                eprintln!("{}", console::style(format!("cascade: {}", cascade_notice_text(&message))).yellow());
                                self.messages.push(message.clone());
                                if is_stream_json_mode {
                                    emit_stream_event(&StreamEvent::Message { message: message.clone() });
                                }
                            } else if !interactive && is_max_turns_question(&message) {
                                // A script cannot answer it; the stop is reported on stderr.
                                self.messages.push(message.clone());
                            } else {
                                self.messages.push(message.clone());

                                if interactive { output::hide_thinking() };
                                let _ = progress_bars.hide();

                                if is_stream_json_mode {
                                    emit_stream_event(&StreamEvent::Message { message: message.clone() });
                                } else if !is_json_mode {
                                    output::render_message_streaming(&message, &mut markdown_buffer, &mut thinking_header_shown, self.debug);
                                    maybe_open_credits_top_up_url(
                                        &message,
                                        interactive,
                                        &mut prompted_credits_urls,
                                    );
                                }
                            }
                        }
                        Some(Ok(AgentEvent::Usage(usage))) => {
                            run_tokens.add(&usage);
                            last_usage = Some(usage);
                        }
                        Some(Ok(AgentEvent::MessageUsage { .. })) => {}
                        Some(Ok(AgentEvent::McpNotification((extension_id, notification)))) => {
                            handle_mcp_notification(
                                &extension_id,
                                &notification,
                                &mut progress_bars,
                                is_stream_json_mode,
                                interactive,
                                is_json_mode,
                                self.debug,
                            );
                        }
                        Some(Ok(AgentEvent::HistoryReplaced(updated_conversation))) => {
                            self.messages = updated_conversation;
                        }
                        Some(Err(e)) => {
                            // Headless runs report the error record once, from `headless`.
                            handle_agent_error(
                                &e,
                                is_stream_json_mode && interactive,
                                is_json_mode || is_stream_json_mode,
                            );
                            cancel_token_clone.cancel();
                            drop(stream);
                            if let Err(e) = self.handle_interrupted_messages(false).await {
                                eprintln!("Error handling interruption: {}", e);
                            } else if !is_json_mode && !is_stream_json_mode {
                                output::render_error(
                                    "The error above was an exception we were not able to handle.\n\
                                    These errors are often related to connection or authentication\n\
                                    We've removed the conversation up to the most recent user message\n\
                                    - depending on the error you may be able to continue",
                                );
                            }
                            if !interactive {
                                return Err(e);
                            }
                            break;
                        }
                        None => break,
                    }
                }
                _ = cancel_token_clone.cancelled() => {
                    drop(stream);
                    if let Err(e) = self.handle_interrupted_messages(true).await {
                        eprintln!("Error handling interruption: {}", e);
                    }
                    break;
                }
            }
        }

        if !is_json_mode && !is_stream_json_mode {
            output::flush_markdown_buffer_current_theme(&mut markdown_buffer);
        }

        if !interactive {
            headless_response_result(&self.messages, !is_json_mode && !is_stream_json_mode)?;
        }
        let incomplete = if interactive {
            None
        } else {
            self.messages
                .last()
                .and_then(kaji::agents::turn_stop::turn_stop)
                .map(|stop| IncompleteRun::new(stop, self.max_turns))
        };

        if is_json_mode {
            let json_output = JsonOutput {
                messages: self.messages.user_visible_messages(),
                metadata: self
                    .json_metadata(incomplete.as_ref().map_or("completed", |run| run.status))
                    .await,
                error: None,
            };
            println!("{}", serde_json::to_string_pretty(&json_output)?);
        } else if is_stream_json_mode {
            let totals = self
                .agent
                .config
                .session_manager
                .get_session_usage_totals(&self.session_id)
                .await
                .ok();
            let (
                total_tokens,
                input_tokens,
                output_tokens,
                cache_read_input_tokens,
                cache_write_input_tokens,
                cost_usd,
            ) = match totals {
                Some(totals) => (
                    totals.accumulated_usage.total_tokens,
                    totals.accumulated_usage.input_tokens,
                    totals.accumulated_usage.output_tokens,
                    totals.accumulated_usage.cache_read_input_tokens,
                    totals.accumulated_usage.cache_write_input_tokens,
                    totals.accumulated_cost,
                ),
                None => (None, None, None, None, None, None),
            };
            emit_stream_event(&StreamEvent::Complete {
                total_tokens,
                input_tokens,
                output_tokens,
                cache_read_input_tokens,
                cache_write_input_tokens,
                cost_usd,
            });
        } else {
            println!();
            if self.stats {
                print_run_stats(
                    run_started,
                    first_token_at,
                    last_usage.as_ref(),
                    &run_tokens,
                );
            }
        }

        match incomplete {
            Some(run) => Err(run.into()),
            None => Ok(()),
        }
    }

    async fn handle_interrupted_messages(&mut self, interrupt: bool) -> Result<()> {
        if interrupt {
            let mut cache = self.completion_cache.write().unwrap();
            cache.hint_status = HintStatus::Interrupted;
        }

        let tool_requests = self
            .messages
            .last()
            .filter(|msg| msg.role == rmcp::model::Role::Assistant)
            .map_or(Vec::new(), |msg| {
                msg.content
                    .iter()
                    .filter_map(|content| {
                        if let MessageContent::ToolRequest(req) = content {
                            Some((req.id.clone(), req.tool_call.clone()))
                        } else {
                            None
                        }
                    })
                    .collect()
            });

        let interrupt_prompt = "Yes — what would you like me to do?";

        if !tool_requests.is_empty() {
            let mut response_message = Message::user();

            let notification = if interrupt {
                "Interrupted by the user to make a correction".to_string()
            } else {
                "An uncaught error happened during tool use".to_string()
            };
            for (req_id, _) in &tool_requests {
                response_message.content.push(MessageContent::tool_response(
                    req_id.clone(),
                    Err(ErrorData {
                        code: ErrorCode::INTERNAL_ERROR,
                        message: std::borrow::Cow::from(notification.clone()),
                        data: None,
                    }),
                ));
            }
            self.push_message(response_message);
            self.push_message(Message::assistant().with_text(interrupt_prompt));
            output::render_message(
                &Message::assistant().with_text(interrupt_prompt),
                self.debug,
            );
        } else {
            while self.messages.last().is_some_and(Message::is_turn_context) {
                self.messages.pop();
            }
            if let Some(last_msg) = self.messages.last() {
                if last_msg.role == rmcp::model::Role::User {
                    match last_msg.content.first() {
                        Some(MessageContent::ToolResponse(_)) => {
                            self.push_message(Message::assistant().with_text(interrupt_prompt));
                            output::render_message(
                                &Message::assistant().with_text(interrupt_prompt),
                                self.debug,
                            );
                        }
                        Some(_) => {
                            self.messages.pop();
                            let assistant_msg = Message::assistant().with_text(interrupt_prompt);
                            self.push_message(assistant_msg.clone());
                            output::render_message(&assistant_msg, self.debug);
                        }
                        None => {
                            // Empty message content — nothing to do, just continue gracefully
                        }
                    }
                }
            }
        }
        Ok(())
    }

    pub async fn update_completion_cache(&mut self) -> Result<()> {
        let prompts = self.agent.list_extension_prompts(&self.session_id).await;
        let all_providers = kaji::providers::providers().await;
        let session_provider = self.agent.provider().await?.get_name().to_string();

        let provider_ids: Vec<String> = all_providers.iter().map(|(m, _)| m.name.clone()).collect();
        let inventory_models: HashMap<String, Vec<String>> = {
            let storage = SessionManager::instance().storage().clone();
            let inventory = ProviderInventoryService::new(storage);
            inventory
                .entries(&provider_ids)
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|entry| {
                    let model_ids: Vec<String> =
                        entry.models.iter().map(|m| m.id.clone()).collect();
                    (entry.provider_id, model_ids)
                })
                .collect()
        };

        let config = Config::global();
        let configured_models: HashMap<String, String> = all_providers
            .iter()
            .filter_map(|(m, _)| {
                providers::get_provider_entry(config, &m.name)
                    .map(|entry| (m.name.clone(), entry.model))
                    .filter(|(_, model)| !model.is_empty())
            })
            .collect();

        let mut cache = self.completion_cache.write().unwrap();
        cache.prompts.clear();
        cache.prompt_info.clear();

        for (extension, prompt_list) in prompts {
            let names: Vec<String> = prompt_list.iter().map(|p| p.name.clone()).collect();
            cache.prompts.insert(extension.clone(), names);

            for prompt in prompt_list {
                cache.prompt_info.insert(
                    prompt.name.clone(),
                    output::PromptInfo {
                        name: prompt.name.clone(),
                        description: prompt.description.clone(),
                        arguments: prompt.arguments.clone(),
                        extension: Some(extension.clone()),
                    },
                );
            }
        }

        cache.provider_names = all_providers.iter().map(|(m, _)| m.name.clone()).collect();
        cache.current_session_provider = session_provider;
        cache.provider_models.clear();
        for (metadata, _) in &all_providers {
            let mut models: Vec<String> = metadata
                .known_models
                .iter()
                .map(|m| m.name.clone())
                .collect();

            if let Some(inv_models) = inventory_models.get(&metadata.name) {
                for model_id in inv_models {
                    if !models.contains(model_id) {
                        models.push(model_id.clone());
                    }
                }
            }

            if let Some(model) = configured_models.get(&metadata.name) {
                if !models.contains(model) {
                    models.push(model.clone());
                }
            }

            cache.provider_models.insert(metadata.name.clone(), models);
        }

        cache.last_updated = Instant::now();
        Ok(())
    }

    /// Invalidate the completion cache
    /// This should be called when extensions are added or removed
    async fn invalidate_completion_cache(&self) {
        let mut cache = self.completion_cache.write().unwrap();
        cache.prompts.clear();
        cache.prompt_info.clear();
        cache.last_updated = Instant::now();
    }

    pub fn message_history(&self) -> Conversation {
        self.messages.clone()
    }

    /// Render all past messages from the session history
    pub fn render_message_history(&self) {
        let messages = self.messages.user_visible_messages();
        if messages.is_empty() {
            return;
        }

        println!(
            "\n  {} {}",
            console::style("↻").cyan(),
            console::style(format!("{} messages restored", messages.len())).dim()
        );

        // Render each message
        for message in &messages {
            output::render_message(message, self.debug);
        }

        println!();
    }

    pub async fn get_session(&self) -> Result<kaji::session::Session> {
        self.agent
            .config
            .session_manager
            .get_session(&self.session_id, false)
            .await
    }

    pub async fn get_total_token_usage(&self) -> Result<Option<i32>> {
        let metadata = self.get_session().await?;
        Ok(metadata.accumulated_usage.total_tokens)
    }

    /// Display enhanced context usage with session totals
    pub async fn display_context_usage(&self) -> Result<()> {
        let provider = self.agent.provider().await?;
        let model_config = self
            .agent
            .model_config_for_session(&self.session_id)
            .await?;
        let context_limit = provider
            .get_context_limit(&model_config)
            .await
            .unwrap_or_else(|_| model_config.context_limit());

        let config = Config::global();
        let show_cost = config
            .get_param::<bool>("KAJI_CLI_SHOW_COST")
            .unwrap_or(false);

        let provider_name = config
            .get_kaji_provider()
            .unwrap_or_else(|_| "unknown".to_string());

        match self.get_session().await {
            Ok(metadata) => {
                let total_tokens = metadata.usage.total_tokens.unwrap_or(0) as usize;

                output::display_context_usage(total_tokens, context_limit);

                if show_cost {
                    output::display_cost_usage(
                        &provider_name,
                        &model_config.model_name,
                        &metadata.usage,
                    );
                }
            }
            Err(_) => {
                output::display_context_usage(0, context_limit);
            }
        }

        Ok(())
    }

    /// Handle prompt command execution
    async fn handle_prompt_command(&mut self, opts: input::PromptCommandOptions) -> Result<()> {
        // name is required
        if opts.name.is_empty() {
            output::render_error("Prompt name argument is required");
            return Ok(());
        }

        if opts.info {
            match self.get_prompt_info(&opts.name).await? {
                Some(info) => output::render_prompt_info(&info),
                None => output::render_error(&format!("Prompt '{}' not found", opts.name)),
            }
        } else {
            // Convert the arguments HashMap to a Value
            let arguments = serde_json::to_value(opts.arguments)
                .map_err(|e| anyhow::anyhow!("Failed to serialize arguments: {}", e))?;

            match self.get_prompt(&opts.name, arguments).await {
                Ok(messages) => {
                    let start_len = self.messages.len();
                    let mut valid = true;
                    let num_messages = messages.len();
                    for (i, prompt_message) in messages.into_iter().enumerate() {
                        let msg = Message::from(prompt_message);
                        // ensure we get a User - Assistant - User type pattern
                        let expected_role = if i % 2 == 0 {
                            rmcp::model::Role::User
                        } else {
                            rmcp::model::Role::Assistant
                        };

                        if msg.role != expected_role {
                            output::render_error(&format!(
                                "Expected {:?} message at position {}, but found {:?}",
                                expected_role, i, msg.role
                            ));
                            valid = false;
                            // get rid of everything we added to messages
                            self.messages.truncate(start_len);
                            break;
                        }

                        if msg.role == rmcp::model::Role::User {
                            output::render_message(&msg, self.debug);
                        }
                        self.push_message(msg);
                    }

                    if valid {
                        if num_messages > 1 {
                            for i in 0..(num_messages - 1) {
                                let msg = &self.messages.messages()[start_len + i];
                                self.agent
                                    .config
                                    .session_manager
                                    .add_message(&self.session_id, msg)
                                    .await?;
                            }
                        }

                        output::show_thinking();
                        self.process_agent_response(true, CancellationToken::default())
                            .await?;
                        output::hide_thinking();
                    }
                }
                Err(e) => output::render_error(&e.to_string()),
            }
        }

        Ok(())
    }

    /// Save a recipe to a file
    ///
    /// # Arguments
    /// * `recipe` - The recipe to save
    /// * `filepath_str` - The path to save the recipe to
    ///
    /// # Returns
    /// * `Result<PathBuf, String>` - The path the recipe was saved to or an error message
    fn save_recipe(
        &self,
        recipe: &kaji::recipe::Recipe,
        filepath_str: &str,
    ) -> anyhow::Result<PathBuf> {
        let path_buf = PathBuf::from(filepath_str);
        let mut path = path_buf.clone();

        // Update the final path if it's relative
        if path_buf.is_relative() {
            // If the path is relative, resolve it relative to the current working directory
            let cwd = std::env::current_dir().context("Failed to get current directory")?;
            path = cwd.join(&path_buf);
        }

        // Check if parent directory exists
        if let Some(parent) = path.parent() {
            if !parent.exists() {
                return Err(anyhow::anyhow!(
                    "Directory '{}' does not exist",
                    parent.display()
                ));
            }
        }

        // Try creating the file
        let file = std::fs::File::create(path.as_path())
            .context(format!("Failed to create file '{}'", path.display()))?;

        // Write YAML
        serde_yaml::to_writer(file, recipe).context("Failed to save recipe")?;

        Ok(path)
    }

    fn push_message(&mut self, message: Message) {
        self.messages.push(message);
    }
}

fn message_has_text(message: &Message) -> bool {
    message.content.iter().any(
        |content| matches!(content, MessageContent::Text(text) if !text.text.trim().is_empty()),
    )
}

/// The output tokens of every provider call of one run.
#[derive(Default)]
struct RunTokens {
    output: Option<usize>,
}

impl RunTokens {
    fn add(&mut self, usage: &ProviderUsage) {
        let call = usage
            .usage
            .output_tokens
            .and_then(|tokens| usize::try_from(tokens).ok())
            .or_else(|| usage.stats.as_ref().and_then(|stats| stats.output_tokens));
        if let Some(call) = call {
            self.output = Some(self.output.unwrap_or(0) + call);
        }
    }

    fn output(&self) -> Option<usize> {
        self.output
    }
}

/// `usage` is the last provider call's: its rate and timings describe that
/// call. The output token count is the run's.
fn print_run_stats(
    run_started: Instant,
    first_token_at: Option<Instant>,
    usage: Option<&ProviderUsage>,
    run_tokens: &RunTokens,
) {
    let elapsed = run_started.elapsed();
    let stats = usage.and_then(|usage| usage.stats.as_ref());
    let generation_elapsed = stats
        .and_then(|stats| stats.elapsed_ms)
        .map(Duration::from_millis);
    let output_tokens = usage
        .and_then(|usage| usage.usage.output_tokens)
        .and_then(|tokens| usize::try_from(tokens).ok())
        .or_else(|| stats.and_then(|stats| stats.output_tokens));
    let tokens_per_second = output_tokens.map(|tokens| {
        let rate_elapsed = generation_elapsed.unwrap_or(elapsed);
        if rate_elapsed.as_secs_f64() > 0.0 {
            tokens as f64 / rate_elapsed.as_secs_f64()
        } else {
            0.0
        }
    });
    let model_load_ms = stats.and_then(|stats| stats.model_load_ms);
    let generation_time_to_first_token_ms = stats.and_then(|stats| stats.time_to_first_token_ms);

    eprintln!("\nStats:");
    if let Some(ms) = model_load_ms {
        eprintln!("  Model load: {:.2}s", ms as f64 / 1000.0);
    }
    if model_load_ms.is_some() {
        match generation_time_to_first_token_ms {
            Some(ms) => eprintln!(
                "  Generation time to first token: {:.2}s",
                ms as f64 / 1000.0
            ),
            None => eprintln!("  Generation time to first token: unavailable"),
        }
        match first_token_at {
            Some(first) => eprintln!(
                "  End-to-end time to first token: {:.2}s",
                first.duration_since(run_started).as_secs_f64()
            ),
            None => eprintln!("  End-to-end time to first token: unavailable"),
        }
    } else if let Some(ms) = generation_time_to_first_token_ms {
        eprintln!("  Time to first token: {:.2}s", ms as f64 / 1000.0);
    } else {
        match first_token_at {
            Some(first) => eprintln!(
                "  Time to first token: {:.2}s",
                first.duration_since(run_started).as_secs_f64()
            ),
            None => eprintln!("  Time to first token: unavailable"),
        }
    }
    match tokens_per_second {
        Some(rate) => eprintln!("  Tokens/sec: {:.2}", rate),
        None => eprintln!("  Tokens/sec: unavailable"),
    }
    if let Some(tokens) = run_tokens.output().or(output_tokens) {
        eprintln!("  Output tokens: {tokens}");
    }

    if let Some(draft) = stats.and_then(|stats| stats.draft.as_ref()) {
        eprintln!("  Draft accept rate: {:.1}%", draft.accept_rate * 100.0);
        eprintln!(
            "  Draft tokens: {} accepted: {} target verified: {} rounds: {}",
            draft.draft_tokens, draft.accepted_tokens, draft.target_tokens, draft.rounds
        );
        if let Some(model) = &draft.model {
            eprintln!("  Draft model: {model}");
        }
    }
}

fn maybe_open_credits_top_up_url(
    message: &Message,
    interactive: bool,
    prompted_credits_urls: &mut HashSet<String>,
) {
    if !interactive || !std::io::stdout().is_terminal() {
        return;
    }

    let Some(url) = output::get_credits_top_up_url(message) else {
        return;
    };

    if !prompted_credits_urls.insert(url.clone()) {
        return;
    }

    let should_open = cliclack::confirm("Open the top-up URL in your browser?")
        .initial_value(false)
        .interact()
        .unwrap_or(false);

    if should_open && webbrowser::open(&url).is_err() {
        output::render_text(
            "Could not open browser automatically. Visit the URL above.",
            Some(Color::Yellow),
            true,
        );
    }
}

fn emit_stream_event(event: &StreamEvent) {
    if let Ok(json) = serde_json::to_string(event) {
        println!("{}", json);
    }
}

/// Prompt user for tool call confirmation, returns the Permission selected
fn prompt_tool_confirmation(
    security_prompt: &Option<String>,
    offers_grants: bool,
) -> Result<Permission> {
    output::hide_thinking();

    let prompt = if let Some(security_message) = security_prompt {
        println!("\n{}", security_message);
        "Do you allow this tool call?".to_string()
    } else {
        "Kaji would like to call the above tool, do you allow?".to_string()
    };

    let permission_result = if security_prompt.is_none() && offers_grants {
        cliclack::select(prompt)
            .item(Permission::AllowOnce, "Allow", "Allow the tool call once")
            .item(
                Permission::AllowSession,
                "Allow for this session",
                "Allow similar tool calls until kaji exits",
            )
            .item(
                Permission::AlwaysAllow,
                "Always Allow",
                "Always allow the tool call",
            )
            .item(Permission::DenyOnce, "Deny", "Deny the tool call")
            .item(
                Permission::Cancel,
                "Cancel",
                "Cancel the AI response and tool call",
            )
            .interact()
    } else {
        cliclack::select(prompt)
            .item(Permission::AllowOnce, "Allow", "Allow the tool call once")
            .item(Permission::DenyOnce, "Deny", "Deny the tool call")
            .item(
                Permission::Cancel,
                "Cancel",
                "Cancel the AI response and tool call",
            )
            .interact()
    };

    match permission_result {
        Ok(p) => Ok(p),
        Err(e) => {
            if e.kind() == std::io::ErrorKind::Interrupted {
                Ok(Permission::Cancel)
            } else {
                Err(e.into())
            }
        }
    }
}

/// The text of a cascade notice.
fn cascade_notice_text(message: &Message) -> String {
    message
        .content
        .iter()
        .find_map(|content| match content {
            MessageContent::SystemNotification(notification) => Some(notification.msg.clone()),
            _ => None,
        })
        .unwrap_or_default()
}

/// Extract tool confirmation request from a message
fn find_tool_confirmation(message: &Message) -> Option<(String, String, Option<String>)> {
    message.content.iter().find_map(|content| {
        if let MessageContent::ActionRequired(action) = content {
            if let ActionRequiredData::ToolConfirmation {
                id,
                tool_name,
                prompt,
                ..
            } = &action.data
            {
                return Some((id.clone(), tool_name.clone(), prompt.clone()));
            }
        }
        None
    })
}

const UNATTENDED_MODE_CHOICES: &str = "Choose one:\n  \
     - run it in a terminal session: `kaji session`, or `kaji run --interactive`\n  \
     - let this run use tools without asking: `KAJI_MODE=auto kaji run ...`\n  \
     - answer without using any tool: `KAJI_MODE=chat kaji run ...`";

/// Why a run nobody can answer must not start in `mode`: in approve mode every
/// tool call waits for an answer that would never come.
fn unattended_approval_refusal(mode: KajiMode) -> Option<String> {
    (mode == KajiMode::Approve).then(|| {
        format!(
            "This run cannot start: the permission mode is \"approve\", which asks you \
             before every tool call, and a run without a terminal has no one to ask.\n\
             {UNATTENDED_MODE_CHOICES}"
        )
    })
}

fn approval_needed_refusal(mode: KajiMode, tool_name: &str) -> String {
    format!(
        "The run stopped: `{tool_name}` needs your approval in the \"{mode}\" permission \
         mode, and a run without a terminal has no one to ask. The tool was not run.\n\
         {UNATTENDED_MODE_CHOICES}"
    )
}

/// What a headless session answers for a tool it cannot ask anyone about: a
/// connector write is refused, whatever the mode; anything else keeps the
/// historical auto-allow of Auto mode.
/// The question kaji itself adds when a turn reaches its limit.
fn is_max_turns_question(message: &Message) -> bool {
    message.as_concat_text() == kaji::agents::state_machine::MAX_TURNS_MESSAGE
}

fn headless_confirmation(tool_name: &str) -> Permission {
    if kaji::config::connectors::is_confirmed_write(tool_name) {
        Permission::DenyOnce
    } else {
        Permission::AllowOnce
    }
}

/// Extract elicitation request from a message
fn find_elicitation_request(message: &Message) -> Option<(String, String, Value)> {
    message.content.iter().find_map(|content| {
        if let MessageContent::ActionRequired(action) = content {
            if let ActionRequiredData::Elicitation {
                id,
                message,
                requested_schema,
            } = &action.data
            {
                return Some((id.clone(), message.clone(), requested_schema.clone()));
            }
        }
        None
    })
}

/// Handle MCP notification event (logging or progress)
#[expect(deprecated)]
fn handle_mcp_notification(
    extension_id: &str,
    notification: &ServerNotification,
    progress_bars: &mut output::McpSpinners,
    is_stream_json_mode: bool,
    interactive: bool,
    is_json_mode: bool,
    debug: bool,
) {
    match notification {
        ServerNotification::LoggingMessageNotification(log_notif) => {
            if let Some(obj) = log_notif.params.data.as_object() {
                if obj.get("type").and_then(|v| v.as_str()) == Some(SUBAGENT_TOOL_REQUEST_TYPE) {
                    if let (Some(subagent_id), Some(tool_call)) = (
                        obj.get("subagent_id").and_then(|v| v.as_str()),
                        obj.get("tool_call").and_then(|v| v.as_object()),
                    ) {
                        let tool_name = tool_call
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("unknown");
                        let arguments = tool_call
                            .get("arguments")
                            .and_then(|v| v.as_object())
                            .cloned();

                        if interactive {
                            let _ = progress_bars.hide();
                        }
                        if is_stream_json_mode {
                            emit_stream_event(&StreamEvent::Notification {
                                extension_id: extension_id.to_string(),
                                data: NotificationData::Log {
                                    message: output::format_subagent_tool_call_message(
                                        subagent_id,
                                        tool_name,
                                    ),
                                },
                            });
                            return;
                        }
                        if !is_json_mode {
                            output::render_subagent_tool_call(
                                subagent_id,
                                tool_name,
                                arguments.as_ref(),
                                debug,
                            );
                            return;
                        }
                    }
                }
            }

            let (formatted, subagent_id, notif_type) =
                format_logging_notification(&log_notif.params.data, debug);

            if is_stream_json_mode {
                emit_stream_event(&StreamEvent::Notification {
                    extension_id: extension_id.to_string(),
                    data: NotificationData::Log {
                        message: formatted.clone(),
                    },
                });
            } else {
                display_log_notification(
                    &formatted,
                    subagent_id.as_deref(),
                    notif_type.as_deref(),
                    progress_bars,
                    interactive,
                    is_json_mode,
                );
            }
        }
        ServerNotification::ProgressNotification(prog_notif) => {
            if is_stream_json_mode {
                emit_stream_event(&StreamEvent::Notification {
                    extension_id: extension_id.to_string(),
                    data: NotificationData::Progress {
                        progress: prog_notif.params.progress,
                        total: prog_notif.params.total,
                        message: prog_notif.params.message.clone(),
                    },
                });
            } else {
                progress_bars.update(
                    &prog_notif.params.progress_token.0.to_string(),
                    prog_notif.params.progress,
                    prog_notif.params.total,
                    prog_notif.params.message.as_deref(),
                );
            }
        }
        ServerNotification::CustomNotification(notification) => {
            if let Some(params) = parse_shell_output_notification(notification) {
                if is_stream_json_mode
                    || is_json_mode
                    || !interactive
                    || !std::io::stdout().is_terminal()
                {
                    return;
                }
                display_shell_output_notification(params, progress_bars);
            }
        }
        _ => (),
    }
}

fn display_shell_output_notification(
    params: ShellOutputNotificationParams,
    progress_bars: &mut output::McpSpinners,
) {
    if params.truncated {
        return;
    }

    let max_width = console::Term::stdout()
        .size_checked()
        .map(|(_, width)| usize::from(width).saturating_sub(SHELL_STATUS_RESERVED_WIDTH))
        .unwrap_or(SHELL_STATUS_FALLBACK_WIDTH);
    let lines = latest_shell_output_lines(&params, max_width)
        .into_iter()
        .map(|(stream, line)| match stream {
            ShellOutputStream::Stdout => console::style(line).dim().to_string(),
            ShellOutputStream::Stderr => console::style(line).yellow().dim().to_string(),
        })
        .collect::<Vec<_>>();
    if !lines.is_empty() {
        progress_bars.log_shell_output(lines, SHELL_STATUS_MAX_LINES);
    }
}

fn latest_shell_output_lines(
    params: &ShellOutputNotificationParams,
    max_width: usize,
) -> Vec<(ShellOutputStream, String)> {
    let mut lines = params
        .chunks
        .iter()
        .rev()
        .flat_map(|chunk| {
            chunk
                .output
                .lines()
                .rev()
                .map(move |line| (chunk.stream, line))
        })
        .take(SHELL_STATUS_MAX_LINES)
        .map(|(stream, line)| {
            let line = output::sanitize_terminal_line(line);
            (stream, safe_truncate(&line, max_width))
        })
        .collect::<Vec<_>>();
    lines.reverse();
    lines
}

/// Format a logging notification from MCP, returns (formatted_message, subagent_id, notification_type)
fn format_logging_notification(
    data: &Value,
    debug: bool,
) -> (String, Option<String>, Option<String>) {
    match data {
        Value::String(s) => (s.clone(), None, None),
        Value::Object(o) => {
            if let Some(Value::String(msg)) = o.get("message") {
                let subagent_id = o.get("subagent_id").and_then(|v| v.as_str());
                let notification_type = o.get("type").and_then(|v| v.as_str());

                let formatted = match notification_type {
                    Some("subagent_created") | Some("completed") | Some("terminated") => {
                        format!("🤖 {}", msg)
                    }
                    Some("tool_usage") | Some("tool_completed") | Some("tool_error") => {
                        format!("🔧 {}", msg)
                    }
                    Some("message_processing") | Some("turn_progress") => {
                        format!("💭 {}", msg)
                    }
                    Some("response_generated") => {
                        let config = Config::global();
                        let min_priority = config
                            .get_param::<f32>("KAJI_CLI_MIN_PRIORITY")
                            .ok()
                            .unwrap_or(output::DEFAULT_MIN_PRIORITY);

                        if min_priority > 0.1 && !debug {
                            if let Some(response_content) = msg.strip_prefix("Responded: ") {
                                format!("🤖 Responded: {}", safe_truncate(response_content, 100))
                            } else {
                                format!("🤖 {}", msg)
                            }
                        } else {
                            format!("🤖 {}", msg)
                        }
                    }
                    _ => msg.to_string(),
                };
                (
                    formatted,
                    subagent_id.map(str::to_string),
                    notification_type.map(str::to_string),
                )
            } else if let Some(Value::String(output)) = o.get("output") {
                let notification_type = o.get("type").and_then(|v| v.as_str()).map(str::to_string);
                (output.to_owned(), None, notification_type)
            } else if let Some(result) = format_task_execution_notification(data) {
                result
            } else {
                (data.to_string(), None, None)
            }
        }
        v => (v.to_string(), None, None),
    }
}

/// Display a logging notification based on its type and context
fn display_log_notification(
    formatted_message: &str,
    subagent_id: Option<&str>,
    notification_type: Option<&str>,
    progress_bars: &mut output::McpSpinners,
    interactive: bool,
    is_json_mode: bool,
) {
    if subagent_id.is_some() {
        if interactive {
            let _ = progress_bars.hide();
            if !is_json_mode {
                println!("{}", console::style(formatted_message).green().dim());
            }
        } else if !is_json_mode {
            progress_bars.log(formatted_message);
        }
    } else if let Some(ntype) = notification_type {
        if ntype == TASK_EXECUTION_NOTIFICATION_TYPE {
            if interactive {
                let _ = progress_bars.hide();
            }
            if !is_json_mode {
                for line in formatted_message.lines() {
                    println!("    {}", console::style(line).dim());
                }
                std::io::stdout().flush().unwrap();
            }
        } else if ntype == "shell_output" {
            let config = Config::global();
            let min_priority = config
                .get_param::<f32>("KAJI_CLI_MIN_PRIORITY")
                .ok()
                .unwrap_or(output::DEFAULT_MIN_PRIORITY);

            if min_priority < 0.1 {
                if interactive {
                    let _ = progress_bars.hide();
                }
                if !is_json_mode {
                    println!("    {}", console::style(formatted_message).dim());
                }
            }
        }
    } else if output::is_showing_thinking() {
        output::set_thinking_message(&formatted_message.to_string());
    } else {
        progress_bars.log(formatted_message);
    }
}

pub const EXIT_MAX_TURNS: i32 = 3;
pub const EXIT_REPEATED_TOOL_CALLS: i32 = 4;

/// A run that ended before the agent finished: `main` prints why on stderr
/// and exits with `code`, so a script can tell it from a success.
#[derive(Debug)]
pub struct IncompleteRun {
    pub code: i32,
    pub status: &'static str,
    message: String,
}

impl IncompleteRun {
    fn new(stop: kaji::agents::turn_stop::TurnStop, max_turns: Option<u32>) -> Self {
        use kaji::agents::turn_stop::TurnStop;
        match stop {
            TurnStop::MaxTurns => Self {
                code: EXIT_MAX_TURNS,
                status: "max_turns",
                message: format!(
                    "the run stopped before finishing: it used its limit of {} turns. \
                     Raise the limit with --max-turns <number> or KAJI_MAX_TURNS.",
                    kaji::agents::turn_stop::max_turns(max_turns)
                ),
            },
            TurnStop::RepeatedToolCalls => Self {
                code: EXIT_REPEATED_TOOL_CALLS,
                status: "repeated_tool_calls",
                message: "the run stopped before finishing: the model kept making the same \
                          tool call and getting the same result. Rephrase the task or try \
                          another model; KAJI_MAX_TOOL_REPETITIONS sets how many identical \
                          calls are allowed (0 turns the check off)."
                    .to_string(),
            },
        }
    }
}

impl std::fmt::Display for IncompleteRun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for IncompleteRun {}

/// A failure the run already printed: `main` exits on it without printing
/// it a second time.
#[derive(Debug)]
pub struct AlreadyShown(pub String);

impl std::fmt::Display for AlreadyShown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for AlreadyShown {}

/// `shown`: the transcript already displayed the error.
fn headless_response_result(messages: &Conversation, shown: bool) -> Result<()> {
    if let Some(error) = messages
        .last()
        .and_then(|message| message.content.iter().find_map(MessageContent::as_error))
    {
        if shown {
            return Err(AlreadyShown(error.message.clone()).into());
        }
        anyhow::bail!("{}", error.message);
    }
    Ok(())
}

fn handle_agent_error(e: &anyhow::Error, emit_stream_error: bool, machine_output: bool) {
    let error_msg = e.to_string();

    if emit_stream_error {
        emit_stream_event(&StreamEvent::Error {
            error: error_msg.clone(),
        });
    }

    if e.downcast_ref::<kaji_providers::errors::ProviderError>()
        .map(|provider_error| {
            matches!(
                provider_error,
                kaji_providers::errors::ProviderError::ContextLengthExceeded(_)
            )
        })
        .unwrap_or(false)
    {
        if !machine_output {
            output::render_text(
                "Compaction requested. Should have happened in the agent!",
                Some(Color::Yellow),
                true,
            );
        }
        warn!("Compaction requested. Should have happened in the agent!");
    }

    if !emit_stream_error {
        eprintln!("Error: {}", error_msg);
    }
}

async fn get_reasoner(
) -> Result<(Arc<dyn Provider>, kaji_providers::model::ModelConfig), anyhow::Error> {
    use kaji::providers::create;

    let config = Config::global();
    let (planner_provider, planner_model) = kaji::config::model_lock::planner_choice(config);

    // Try planner-specific provider first, fall back to default provider
    let provider = if let Some(provider) = planner_provider {
        provider
    } else {
        println!("WARNING: KAJI_PLANNER_PROVIDER not found. Using default provider...");
        config
            .get_kaji_provider()
            .expect("No provider configured. Run 'kaji configure' first")
    };

    // Try planner-specific model first, fall back to default model
    let model = if let Some(model) = planner_model {
        model
    } else {
        println!("WARNING: KAJI_PLANNER_MODEL not found. Using default model...");
        config
            .get_kaji_model()
            .expect("No model configured. Run 'kaji configure' first")
    };

    let planner_context_limit = match env::var(KAJI_PLANNER_CONTEXT_LIMIT)
        .ok()
        .map(|v| v.parse::<usize>())
    {
        Some(Ok(n)) if n >= 4096 => Some(n),
        Some(Ok(_)) => anyhow::bail!("{} must be at least 4096", KAJI_PLANNER_CONTEXT_LIMIT),
        Some(Err(e)) => anyhow::bail!("{}: {}", KAJI_PLANNER_CONTEXT_LIMIT, e),
        None => None,
    };

    let model_config =
        kaji::model_config::model_config_from_user_config(&provider, model.as_str())?
            .with_context_limit(planner_context_limit);
    let extensions = kaji::config::extensions::get_enabled_extensions_with_config(config);
    let reasoner = create(&provider, extensions).await?;

    Ok((reasoner, model_config))
}

/// Format elapsed time duration
/// Shows seconds if less than 60, otherwise shows minutes:seconds
fn format_elapsed_time(duration: std::time::Duration) -> String {
    let total_secs = duration.as_secs();
    if total_secs < 60 {
        format!("{:.2}s", duration.as_secs_f64())
    } else {
        let minutes = total_secs / 60;
        let seconds = total_secs % 60;
        format!("{}m {:02}s", minutes, seconds)
    }
}

fn build_switched_model_config(
    provider_name: &str,
    model_name: &str,
    current_model_config: &kaji_providers::model::ModelConfig,
) -> Result<kaji_providers::model::ModelConfig> {
    kaji::model_config::model_config_from_user_config(provider_name, model_name)
        .map(|config| {
            config
                .with_temperature(current_model_config.temperature)
                .with_toolshim(current_model_config.toolshim)
                .with_toolshim_model(current_model_config.toolshim_model.clone())
        })
        .map_err(|e| anyhow::anyhow!("Failed to create model configuration: {e}"))
}

fn next_thinking_effort(
    current: Option<kaji_providers::thinking::ThinkingEffort>,
) -> kaji_providers::thinking::ThinkingEffort {
    use kaji_providers::thinking::ThinkingEffort;
    match current {
        None | Some(ThinkingEffort::Off) => ThinkingEffort::Low,
        Some(ThinkingEffort::Low) => ThinkingEffort::Medium,
        Some(ThinkingEffort::Medium) => ThinkingEffort::High,
        Some(ThinkingEffort::High) => ThinkingEffort::Max,
        Some(ThinkingEffort::Max) => ThinkingEffort::Off,
    }
}

fn display_effort(effort: Option<kaji_providers::thinking::ThinkingEffort>) -> String {
    match effort {
        Some(effort) => format!("'{effort}'"),
        None => "provider default".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kaji::agents::extension::Envs;

    #[test]
    fn run_output_tokens_add_up_every_provider_call() {
        let call = |output: i32| {
            ProviderUsage::new(
                "model".to_string(),
                kaji::providers::base::Usage::new(Some(10), Some(output), None),
            )
        };
        let mut tokens = RunTokens::default();
        tokens.add(&call(5));
        tokens.add(&call(7));
        assert_eq!(tokens.output(), Some(12));
        assert_eq!(RunTokens::default().output(), None);
    }

    /// `/mode` under the team's lock says why and leaves the mode as it is.
    #[tokio::test]
    async fn slash_mode_under_the_team_lock_says_so_and_keeps_the_mode() {
        let data = tempfile::tempdir().unwrap();
        let session_manager = std::sync::Arc::new(kaji::session::SessionManager::new(
            data.path().to_path_buf(),
        ));
        let session = session_manager
            .create_session(
                data.path().to_path_buf(),
                "cli".to_string(),
                kaji::session::SessionType::User,
                KajiMode::Approve,
            )
            .await
            .unwrap();
        let agent = Agent::with_config(
            kaji::agents::AgentConfig::new(
                session_manager,
                std::sync::Arc::new(kaji::config::permission::PermissionManager::new(
                    data.path().join("permissions"),
                )),
                None,
                KajiMode::Approve,
                true,
                kaji::agents::KajiPlatform::KajiCli,
            )
            .with_mode_lock(Some(kaji::config::ModeLock {
                mode: KajiMode::Approve,
                path: "/etc/kaji/team.yaml".into(),
            })),
        );
        let cli = CliSession::new(
            agent,
            session.id.clone(),
            false,
            None,
            None,
            None,
            None,
            "text".to_string(),
            false,
        )
        .await;

        assert_eq!(
            cli.switch_kaji_mode(KajiMode::Auto).await.unwrap(),
            Some("Mode is locked to approve by your team settings (/etc/kaji/team.yaml).".into())
        );
        assert_eq!(cli.agent.kaji_mode().await, KajiMode::Approve);
        assert_eq!(cli.switch_kaji_mode(KajiMode::Approve).await.unwrap(), None);
    }

    /// `/model` under the team's lock on the model leaves the session on the
    /// locked model.
    #[tokio::test]
    async fn slash_model_under_the_team_lock_keeps_the_locked_model() {
        let _env = env_lock::lock_env([
            ("OPENAI_API_KEY", Some("test-key")),
            ("OPENAI_HOST", Some("http://127.0.0.1:9")),
        ]);
        let data = tempfile::tempdir().unwrap();
        let session_manager = std::sync::Arc::new(kaji::session::SessionManager::new(
            data.path().to_path_buf(),
        ));
        let session = session_manager
            .create_session(
                data.path().to_path_buf(),
                "cli".to_string(),
                kaji::session::SessionType::User,
                KajiMode::Approve,
            )
            .await
            .unwrap();
        let agent = Agent::with_config(
            kaji::agents::AgentConfig::new(
                session_manager,
                std::sync::Arc::new(kaji::config::permission::PermissionManager::new(
                    data.path().join("permissions"),
                )),
                None,
                KajiMode::Approve,
                true,
                kaji::agents::KajiPlatform::KajiCli,
            )
            .with_model_lock(Some(kaji::config::ModelLock::new(
                Some("openai"),
                Some("gpt-4.1"),
                "/etc/kaji/team.yaml",
            ))),
        );
        let provider = kaji::providers::create("openai", Vec::new()).await.unwrap();
        agent
            .update_provider(
                provider,
                kaji_providers::model::ModelConfig::new("gpt-4.1"),
                &session.id,
            )
            .await
            .unwrap();
        let mut cli = CliSession::new(
            agent,
            session.id.clone(),
            false,
            None,
            None,
            None,
            None,
            "text".to_string(),
            false,
        )
        .await;

        assert_eq!(
            cli.model_switch_refusal("openai", "gpt-4o"),
            Some("Model is locked to gpt-4.1 by your team settings (/etc/kaji/team.yaml).".into())
        );
        cli.handle_model(input::ModelCommandOptions {
            provider: None,
            model: Some("gpt-4o".to_string()),
        })
        .await
        .unwrap();
        assert_eq!(
            cli.agent
                .model_config_for_session(&session.id)
                .await
                .unwrap()
                .model_name,
            "gpt-4.1"
        );
    }

    /// `/model` towards a provider kaji does not know, or one with no
    /// credentials, reports why and leaves the session on its model.
    #[tokio::test]
    async fn slash_model_to_an_unusable_provider_keeps_the_current_model() {
        let _env = env_lock::lock_env([
            ("OPENAI_API_KEY", Some("test-key")),
            ("OPENAI_HOST", Some("http://127.0.0.1:9")),
            ("ANTHROPIC_API_KEY", None),
            ("KAJI_DISABLE_KEYRING", Some("1")),
        ]);
        let data = tempfile::tempdir().unwrap();
        let session_manager = std::sync::Arc::new(kaji::session::SessionManager::new(
            data.path().to_path_buf(),
        ));
        let session = session_manager
            .create_session(
                data.path().to_path_buf(),
                "cli".to_string(),
                kaji::session::SessionType::User,
                KajiMode::Auto,
            )
            .await
            .unwrap();
        let agent = Agent::with_config(kaji::agents::AgentConfig::new(
            session_manager,
            std::sync::Arc::new(kaji::config::permission::PermissionManager::new(
                data.path().join("permissions"),
            )),
            None,
            KajiMode::Auto,
            true,
            kaji::agents::KajiPlatform::KajiCli,
        ));
        let provider = kaji::providers::create("openai", Vec::new()).await.unwrap();
        agent
            .update_provider(
                provider,
                kaji_providers::model::ModelConfig::new("gpt-4.1"),
                &session.id,
            )
            .await
            .unwrap();
        let mut cli = CliSession::new(
            agent,
            session.id.clone(),
            false,
            None,
            None,
            None,
            None,
            "text".to_string(),
            false,
        )
        .await;

        for provider in ["no-such-provider", "anthropic"] {
            cli.handle_model(input::ModelCommandOptions {
                provider: Some(provider.to_string()),
                model: Some("some-model".to_string()),
            })
            .await
            .unwrap();
            let saved = cli
                .agent
                .config
                .session_manager
                .get_session(&session.id, false)
                .await
                .unwrap();
            assert_eq!(
                cli.agent.provider().await.unwrap().get_name(),
                "openai",
                "{provider}"
            );
            assert_eq!(saved.provider_name.as_deref(), Some("openai"), "{provider}");
            assert_eq!(
                saved
                    .model_config
                    .map(|config| config.model_name)
                    .as_deref(),
                Some("gpt-4.1"),
                "{provider}"
            );
        }
    }
    use kaji::config::ExtensionConfig;
    use std::collections::HashMap;
    use std::time::Duration;
    use test_case::test_case;

    #[test]
    fn headless_refuses_a_connector_write_it_cannot_ask_about() {
        for tool_name in [
            "gitlab_write",
            "redmine_write",
            "connectors__gitlab_write",
            "functions.redmine_write",
        ] {
            assert_eq!(headless_confirmation(tool_name), Permission::DenyOnce);
        }
        assert_eq!(headless_confirmation("shell"), Permission::AllowOnce);
        assert_eq!(headless_confirmation("gitlab"), Permission::AllowOnce);
    }

    #[test]
    fn the_confirmation_carries_the_tool_name() {
        let message = Message::assistant().with_action_required(
            "req-1".to_owned(),
            "gitlab_write".to_owned(),
            rmcp::model::JsonObject::new(),
            Some("GitLab git.test — resolve".to_owned()),
        );
        let (id, tool_name, prompt) = find_tool_confirmation(&message).expect("a confirmation");
        assert_eq!(id, "req-1");
        assert_eq!(tool_name, "gitlab_write");
        assert_eq!(prompt.as_deref(), Some("GitLab git.test — resolve"));
    }

    #[test]
    fn only_approve_mode_is_refused_before_a_run_starts() {
        assert!(unattended_approval_refusal(KajiMode::Approve).is_some());
        for mode in [KajiMode::Auto, KajiMode::SmartApprove, KajiMode::Chat] {
            assert!(unattended_approval_refusal(mode).is_none(), "{mode}");
        }
        let late = approval_needed_refusal(KajiMode::SmartApprove, "developer__shell");
        assert!(late.contains("\"smart_approve\""), "{late}");
        assert!(late.contains("KAJI_MODE=auto"), "{late}");
        assert!(!late.contains("KajiMode"), "{late}");
    }

    #[test]
    fn a_run_stopped_early_exits_with_its_own_code_and_status() {
        use kaji::agents::turn_stop::TurnStop;
        let max_turns = IncompleteRun::new(TurnStop::MaxTurns, Some(7));
        let repeated = IncompleteRun::new(TurnStop::RepeatedToolCalls, Some(7));
        assert_eq!((max_turns.code, max_turns.status), (3, "max_turns"));
        assert_eq!((repeated.code, repeated.status), (4, "repeated_tool_calls"));
        assert!(max_turns.to_string().contains("limit of 7 turns"));
        assert!(max_turns.to_string().contains("--max-turns"));
        assert!(repeated.to_string().contains("KAJI_MAX_TOOL_REPETITIONS"));
    }

    #[test]
    fn headless_rejects_a_final_provider_error() {
        use kaji::conversation::message::MessageErrorKind;

        for kind in [
            MessageErrorKind::Authentication,
            MessageErrorKind::InvalidRequest,
            MessageErrorKind::Network,
            MessageErrorKind::Refusal,
        ] {
            let messages = Conversation::new_unvalidated([
                Message::user().with_text("run the checks"),
                Message::assistant().with_error(kind, "provider failed"),
            ]);
            assert_eq!(
                headless_response_result(&messages, false)
                    .unwrap_err()
                    .to_string(),
                "provider failed"
            );
        }
    }

    #[test]
    fn a_final_provider_error_already_on_screen_is_not_printed_again() {
        use kaji::conversation::message::MessageErrorKind;

        let messages = Conversation::new_unvalidated([
            Message::user().with_text("say hi"),
            Message::assistant().with_error(MessageErrorKind::InvalidRequest, "model not found"),
        ]);
        let shown = headless_response_result(&messages, true).unwrap_err();
        assert!(shown.downcast_ref::<AlreadyShown>().is_some());
        assert_eq!(shown.to_string(), "model not found");
        let unseen = headless_response_result(&messages, false).unwrap_err();
        assert!(unseen.downcast_ref::<AlreadyShown>().is_none());
    }

    #[test]
    fn headless_accepts_recovery_after_an_earlier_provider_error() {
        use kaji::conversation::message::MessageErrorKind;

        let messages = Conversation::new_unvalidated([
            Message::assistant().with_error(MessageErrorKind::Network, "earlier failure"),
            Message::assistant().with_text("checks completed"),
        ]);
        assert!(headless_response_result(&messages, false).is_ok());
    }

    #[test]
    fn headless_does_not_treat_ordinary_error_discussion_as_failure() {
        let messages = Conversation::new_unvalidated([
            Message::assistant().with_text("Fixed the authentication error.")
        ]);
        assert!(headless_response_result(&messages, false).is_ok());
    }

    #[test]
    fn planner_classification_excludes_user_only_content() {
        use rmcp::model::{Annotations, Role, TextContent};

        let user_only = TextContent::new("user-only plan")
            .with_annotations(Annotations::default().with_audience(vec![Role::User]));
        let assistant_only = TextContent::new("agent classification text")
            .with_annotations(Annotations::default().with_audience(vec![Role::Assistant]));
        let mixed = Message::assistant()
            .with_content(MessageContent::Text(user_only.clone()))
            .with_content(MessageContent::Text(assistant_only));

        assert_eq!(
            planner_classification_text(&mixed).unwrap(),
            "agent classification text"
        );
        assert!(planner_classification_text(
            &Message::assistant().with_content(MessageContent::Text(user_only))
        )
        .is_err());
    }

    #[test]
    fn planner_history_is_fixed_after_audience_projection() {
        use rmcp::model::{Annotations, Role, TextContent};

        let hidden_separator = MessageContent::Text(
            TextContent::new("hidden separator")
                .with_annotations(Annotations::default().with_audience(vec![Role::User])),
        );
        let history = Conversation::new_unvalidated([
            Message::user().with_text("first request"),
            Message::assistant().with_content(hidden_separator),
            Message::user().with_text("second request"),
        ]);

        let provider_messages = planner_provider_messages(&history).agent_visible_messages();

        assert_eq!(provider_messages.len(), 1);
        assert_eq!(provider_messages[0].role, Role::User);
        assert_eq!(
            provider_messages[0].as_concat_text(),
            "first request\nsecond request"
        );
        assert!(!provider_messages[0]
            .as_concat_text()
            .contains("hidden separator"));
    }

    #[test]
    fn planner_history_excludes_turn_context_events() {
        use kaji::conversation::message::MessageMetadata;

        let history = Conversation::new_unvalidated([
            Message::user().with_text("plan the refactor"),
            Message::user()
                .with_text("<turn-context>cwd /repo, todo: ship v2</turn-context>")
                .with_metadata(MessageMetadata::agent_only().with_turn_context()),
            Message::assistant().with_text("on it"),
        ]);

        let provider_text = planner_provider_messages(&history)
            .agent_visible_messages()
            .iter()
            .map(|message| message.as_concat_text())
            .collect::<Vec<_>>()
            .join("\n");

        assert!(provider_text.contains("plan the refactor"));
        assert!(
            !provider_text.contains("turn-context"),
            "the planner prompt has no turn-context instructions, so blocks must not reach it"
        );
    }

    #[test]
    fn test_format_elapsed_time_under_60_seconds() {
        // Test sub-second duration
        let duration = Duration::from_millis(500);
        assert_eq!(format_elapsed_time(duration), "0.50s");

        // Test exactly 1 second
        let duration = Duration::from_secs(1);
        assert_eq!(format_elapsed_time(duration), "1.00s");

        // Test 45.75 seconds
        let duration = Duration::from_millis(45750);
        assert_eq!(format_elapsed_time(duration), "45.75s");

        // Test 59.99 seconds
        let duration = Duration::from_millis(59990);
        assert_eq!(format_elapsed_time(duration), "59.99s");
    }

    #[test]
    fn test_format_elapsed_time_minutes() {
        // Test exactly 60 seconds (1 minute)
        let duration = Duration::from_secs(60);
        assert_eq!(format_elapsed_time(duration), "1m 00s");

        // Test 61 seconds (1 minute 1 second)
        let duration = Duration::from_secs(61);
        assert_eq!(format_elapsed_time(duration), "1m 01s");

        // Test 90 seconds (1 minute 30 seconds)
        let duration = Duration::from_secs(90);
        assert_eq!(format_elapsed_time(duration), "1m 30s");

        // Test 119 seconds (1 minute 59 seconds)
        let duration = Duration::from_secs(119);
        assert_eq!(format_elapsed_time(duration), "1m 59s");

        // Test 120 seconds (2 minutes)
        let duration = Duration::from_secs(120);
        assert_eq!(format_elapsed_time(duration), "2m 00s");

        // Test 605 seconds (10 minutes 5 seconds)
        let duration = Duration::from_secs(605);
        assert_eq!(format_elapsed_time(duration), "10m 05s");

        // Test 3661 seconds (61 minutes 1 second)
        let duration = Duration::from_secs(3661);
        assert_eq!(format_elapsed_time(duration), "61m 01s");
    }

    #[test]
    fn test_format_elapsed_time_edge_cases() {
        // Test zero duration
        let duration = Duration::from_secs(0);
        assert_eq!(format_elapsed_time(duration), "0.00s");

        // Test very small duration (1 millisecond)
        let duration = Duration::from_millis(1);
        assert_eq!(format_elapsed_time(duration), "0.00s");

        // Test fractional seconds are truncated for minute display
        // 60.5 seconds should still show as 1m 00s (not 1m 00.5s)
        let duration = Duration::from_millis(60500);
        assert_eq!(format_elapsed_time(duration), "1m 00s");
    }

    #[test_case(
        "/usr/bin/my-server",
        ExtensionConfig::Stdio {
            name: "my-server".into(),
            cmd: "/usr/bin/my-server".into(),
            args: vec![],
            envs: Envs::default(),
            env_keys: vec![],
            description: kaji::config::DEFAULT_EXTENSION_DESCRIPTION.to_string(),
            timeout: Some(kaji::config::DEFAULT_EXTENSION_TIMEOUT),
            cwd: None,
            bundled: None,
            available_tools: vec![],
        }
        ; "name_from_cmd_basename"
    )]
    #[test_case(
        "MY_SECRET=s3cret npx -y @modelcontextprotocol/server-everything",
        ExtensionConfig::Stdio {
            name: "npx".into(),
            cmd: "npx".into(),
            args: vec!["-y".into(), "@modelcontextprotocol/server-everything".into()],
            envs: Envs::new([("MY_SECRET".into(), "s3cret".into())].into()),
            env_keys: vec![],
            description: kaji::config::DEFAULT_EXTENSION_DESCRIPTION.to_string(),
            timeout: Some(kaji::config::DEFAULT_EXTENSION_TIMEOUT),
            cwd: None,
            bundled: None,
            available_tools: vec![],
        }
        ; "env_prefix_name_from_cmd"
    )]
    #[test_case(
        r#""/Applications/IntelliJ IDEA.app/Contents/jbr/Contents/Home/bin/java" -classpath "/path/with spaces/lib.jar" Main"#,
        ExtensionConfig::Stdio {
            name: "java".into(),
            cmd: "/Applications/IntelliJ IDEA.app/Contents/jbr/Contents/Home/bin/java".into(),
            args: vec!["-classpath".into(), "/path/with spaces/lib.jar".into(), "Main".into()],
            envs: Envs::default(),
            env_keys: vec![],
            description: kaji::config::DEFAULT_EXTENSION_DESCRIPTION.to_string(),
            timeout: Some(kaji::config::DEFAULT_EXTENSION_TIMEOUT),
            cwd: None,
            bundled: None,
            available_tools: vec![],
        }
        ; "quoted_path_with_spaces"
    )]
    fn test_parse_stdio_extension(input: &str, expected: ExtensionConfig) {
        assert_eq!(CliSession::parse_stdio_extension(input).unwrap(), expected);
    }

    #[test]
    fn test_parse_stdio_extension_no_command() {
        assert!(CliSession::parse_stdio_extension("").is_err());
    }

    #[test]
    fn test_build_switched_model_config_rebuilds_target_model_settings() {
        let _guard = env_lock::lock_env([
            ("KAJI_MAX_TOKENS", None::<&str>),
            ("KAJI_TEMPERATURE", None::<&str>),
            ("KAJI_CONTEXT_LIMIT", None::<&str>),
            ("KAJI_TOOLSHIM", None::<&str>),
            ("KAJI_TOOLSHIM_OLLAMA_MODEL", None::<&str>),
        ]);

        let current_model_config = kaji_providers::model::ModelConfig {
            model_name: "gpt-4o".to_string(),
            context_limit: Some(128_000),
            temperature: Some(0.25),
            max_tokens: Some(16_384),
            toolshim: true,
            toolshim_model: Some("qwen2.5-coder".to_string()),
            request_params: Some(HashMap::from([(
                "anthropic_beta".to_string(),
                serde_json::json!(["output-128k-2025-02-19"]),
            )])),
            reasoning: Some(false),
            request_headers: None,
        };

        let switched =
            build_switched_model_config("openai", "gpt-5.4", &current_model_config).unwrap();
        let expected = kaji_providers::model::ModelConfig::new("gpt-5.4")
            .with_canonical_limits("openai")
            .with_temperature(Some(0.25))
            .with_toolshim(true)
            .with_toolshim_model(Some("qwen2.5-coder".to_string()));

        assert_eq!(switched.model_name, expected.model_name);
        assert_eq!(switched.context_limit, expected.context_limit);
        assert_eq!(switched.max_tokens, expected.max_tokens);
        assert_eq!(switched.request_params, expected.request_params);
        assert_eq!(switched.reasoning, expected.reasoning);
        assert_eq!(switched.temperature, Some(0.25));
        assert!(switched.toolshim);
        assert_eq!(switched.toolshim_model.as_deref(), Some("qwen2.5-coder"));
    }

    #[test]
    fn test_build_switched_model_config_detects_effort_suffix_change() {
        let _guard = env_lock::lock_env([
            ("KAJI_MAX_TOKENS", None::<&str>),
            ("KAJI_TEMPERATURE", None::<&str>),
            ("KAJI_CONTEXT_LIMIT", None::<&str>),
            ("KAJI_TOOLSHIM", None::<&str>),
            ("KAJI_TOOLSHIM_OLLAMA_MODEL", None::<&str>),
            ("KAJI_THINKING_EFFORT", None::<&str>),
        ]);

        let current =
            kaji_providers::model::ModelConfig::new("gpt-5.4-high").with_canonical_limits("openai");
        assert_eq!(current.model_name, "gpt-5.4");
        assert_eq!(
            current.thinking_effort(),
            Some(kaji_providers::thinking::ThinkingEffort::High)
        );

        let switched = build_switched_model_config("openai", "gpt-5.4", &current).unwrap();

        assert_eq!(switched.model_name, current.model_name);
        assert_ne!(switched.thinking_effort(), current.thinking_effort());
    }

    #[test]
    fn next_thinking_effort_cycles_through_levels() {
        use kaji_providers::thinking::ThinkingEffort;

        assert_eq!(next_thinking_effort(None), ThinkingEffort::Low);
        assert_eq!(
            next_thinking_effort(Some(ThinkingEffort::Off)),
            ThinkingEffort::Low
        );
        assert_eq!(
            next_thinking_effort(Some(ThinkingEffort::Low)),
            ThinkingEffort::Medium
        );
        assert_eq!(
            next_thinking_effort(Some(ThinkingEffort::Medium)),
            ThinkingEffort::High
        );
        assert_eq!(
            next_thinking_effort(Some(ThinkingEffort::High)),
            ThinkingEffort::Max
        );
        assert_eq!(
            next_thinking_effort(Some(ThinkingEffort::Max)),
            ThinkingEffort::Off
        );
    }

    #[test]
    fn thinking_effort_parses_levels() {
        use kaji_providers::thinking::ThinkingEffort;

        assert_eq!("off".parse::<ThinkingEffort>(), Ok(ThinkingEffort::Off));
        assert_eq!("max".parse::<ThinkingEffort>(), Ok(ThinkingEffort::Max));
        assert!("bogus".parse::<ThinkingEffort>().is_err());
    }

    #[test]
    fn test_split_command_args_windows_paths() {
        assert_eq!(
            kaji::utils::split_command_args(r"C:\tools\mcp.exe --arg value").unwrap(),
            vec![r"C:\tools\mcp.exe", "--arg", "value"]
        );
        assert_eq!(
            kaji::utils::split_command_args(r#""C:\Program Files\server\mcp.exe" --arg"#).unwrap(),
            vec![r"C:\Program Files\server\mcp.exe", "--arg"]
        );
    }

    #[test]
    fn test_split_command_args_unmatched_quote() {
        assert!(kaji::utils::split_command_args(r#""unmatched"#).is_err());
    }

    #[test_case(
        "https://mcp.kiwi.com", 300,
        ExtensionConfig::StreamableHttp {
            name: "mcp_kiwi_com".into(),
            uri: "https://mcp.kiwi.com".into(),
            envs: Envs::default(),
            env_keys: vec![],
            headers: HashMap::new(),
            description: kaji::config::DEFAULT_EXTENSION_DESCRIPTION.to_string(),
            timeout: Some(300),
            socket: None,
            bundled: None,
            available_tools: vec![],
        }
        ; "name_from_host"
    )]
    #[test_case(
        "http://localhost:8080/api", 300,
        ExtensionConfig::StreamableHttp {
            name: "localhost_8080_api".into(),
            uri: "http://localhost:8080/api".into(),
            envs: Envs::default(),
            env_keys: vec![],
            headers: HashMap::new(),
            description: kaji::config::DEFAULT_EXTENSION_DESCRIPTION.to_string(),
            timeout: Some(300),
            socket: None,
            bundled: None,
            available_tools: vec![],
        }
        ; "port_and_path"
    )]
    #[test_case(
        "http://localhost:9090/other", 300,
        ExtensionConfig::StreamableHttp {
            name: "localhost_9090_other".into(),
            uri: "http://localhost:9090/other".into(),
            envs: Envs::default(),
            env_keys: vec![],
            headers: HashMap::new(),
            description: kaji::config::DEFAULT_EXTENSION_DESCRIPTION.to_string(),
            timeout: Some(300),
            socket: None,
            bundled: None,
            available_tools: vec![],
        }
        ; "different_port_and_path"
    )]
    fn test_parse_streamable_http_extension(url: &str, timeout: u64, expected: ExtensionConfig) {
        assert_eq!(
            CliSession::parse_streamable_http_extension(url, timeout),
            expected
        );
    }
}
