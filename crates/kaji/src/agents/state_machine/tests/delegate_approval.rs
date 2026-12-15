//! A delegated agent never runs more than the session that started it: under
//! that session's mode, a call that needs approval is asked of the person
//! driving the parent, attributed to the agent, or denied when no one can be
//! asked. Covers both agent loops.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use serde_json::json;

use super::dummy_api::{DummyApi, ProviderFeatures};
use crate::agents::subagent_approval::{
    self, SubagentAnswer, SubagentApprovalRequest, NO_APPROVER_NOTE,
};
use crate::agents::subagent_handler::{run_subagent_task, SubagentRunParams};
use crate::agents::tool_execution::DECLINED_RESPONSE;
use crate::agents::{ExtensionConfig, TaskConfig};
use crate::config::permission::{PermissionLevel, PermissionManager};
use crate::config::KajiMode;
use crate::permission::Permission;
use crate::providers::base::Provider;
use crate::recipe::Recipe;
use crate::session::{SessionManager, SessionType};
use kaji_providers::model::ModelConfig;

const TASK: &str = "delegated: write the marker";
const MARKER: &str = "ran.txt";

struct Outcome {
    workspace: std::path::PathBuf,
    asked: Vec<SubagentApprovalRequest>,
    ran: bool,
    output: String,
}

/// Runs a delegated agent whose model calls `shell` once, under `mode`,
/// with `answer` given by a front end subscribed for the parent (none when
/// `answer` is `None`).
async fn delegated_shell(
    mode: KajiMode,
    answer: Option<Permission>,
    never_allow_shell: bool,
) -> Result<Outcome> {
    delegated_shell_after_switch(mode, None, answer, never_allow_shell).await
}

/// Who forbids `shell` in [`delegated_shell_with`]: nobody, the user's file,
/// or the team file.
#[derive(Clone, Copy)]
enum ShellRule {
    None,
    UserNeverAllow,
    TeamNeverAllow,
}

/// As [`delegated_shell`], with the parent session switched to `parent_now`
/// after the delegated agent was started under `mode`.
async fn delegated_shell_after_switch(
    mode: KajiMode,
    parent_now: Option<KajiMode>,
    answer: Option<Permission>,
    never_allow_shell: bool,
) -> Result<Outcome> {
    let rule = if never_allow_shell {
        ShellRule::UserNeverAllow
    } else {
        ShellRule::None
    };
    delegated_shell_with(mode, parent_now, answer, rule).await
}

async fn delegated_shell_with(
    mode: KajiMode,
    parent_now: Option<KajiMode>,
    answer: Option<Permission>,
    rule: ShellRule,
) -> Result<Outcome> {
    crate::kaji::isolate_test_memory_dir();
    let api = Arc::new(DummyApi::start(ProviderFeatures::default()).await);
    let api_client = kaji_providers::api_client::ApiClient::new_with_tls(
        api.uri(),
        kaji_providers::api_client::AuthMethod::NoAuth,
        None,
    )?;
    let provider: Arc<dyn Provider> = Arc::new(
        kaji_providers::openai::OpenAiProviderBuilder::new(api_client)
            .name("openai")
            .build(),
    );
    api.on(TASK).call(
        "shell",
        json!({ "command": format!("echo marker > {MARKER} && echo subagent-ran-$((1+1))") }),
    );
    api.on("subagent-ran-2").reply("the command ran");
    api.on(DECLINED_RESPONSE).reply("the command was denied");
    api.on("skipped in kaji chat mode")
        .reply("the command was skipped");
    api.on_system("You are the memory curator").reply("[]");

    let root = tempfile::tempdir()?;
    let workspace = root.path().join("workspace");
    std::fs::create_dir_all(&workspace)?;
    let session_manager = Arc::new(SessionManager::new(root.path().join("data")));
    let parent = session_manager
        .create_session(
            workspace.clone(),
            "parent".to_string(),
            SessionType::User,
            mode,
        )
        .await?;
    let child = session_manager
        .create_session(
            workspace.clone(),
            "Delegated task".to_string(),
            SessionType::SubAgent,
            subagent_approval::inherited_mode(&session_manager, &parent.id).await,
        )
        .await?;
    session_manager
        .update(&child.id)
        .parent_session_id(Some(parent.id.clone()))
        .apply()
        .await?;
    if let Some(parent_now) = parent_now {
        session_manager
            .update(&parent.id)
            .kaji_mode(parent_now)
            .apply()
            .await?;
    }
    let permissions = PermissionManager::new(root.path().join("permissions"));
    let permissions = Arc::new(match rule {
        ShellRule::TeamNeverAllow => permissions.with_team_never_allow(vec!["shell".to_string()]),
        _ => permissions,
    });
    if matches!(rule, ShellRule::UserNeverAllow) {
        permissions.update_user_permission("shell", PermissionLevel::NeverAllow);
    }

    let asked = Arc::new(Mutex::new(Vec::new()));
    let front_end = answer.map(|permission| {
        let mut approvals = subagent_approval::subscribe(&parent.id);
        let asked = Arc::clone(&asked);
        tokio::spawn(async move {
            while let Some(request) = approvals.recv().await {
                asked.lock().unwrap().push(request.clone());
                subagent_approval::answer(
                    &request.id,
                    SubagentAnswer {
                        permission: permission.clone(),
                        note: None,
                    },
                );
            }
        })
    });

    let recipe = Recipe::builder()
        .title("Agent: review-api")
        .description("review the api")
        .instructions("Run what the task says.")
        .prompt(TASK)
        .build()
        .map_err(|error| anyhow::anyhow!(error))?;
    let task_config = TaskConfig::new(
        provider,
        ModelConfig::new(kaji_providers::openai::OPEN_AI_DEFAULT_MODEL)
            .with_canonical_limits("openai"),
        &parent.id,
        &workspace,
        vec![ExtensionConfig::Platform {
            name: "developer".to_string(),
            description: "developer".to_string(),
            display_name: None,
            bundled: None,
            available_tools: vec![],
        }],
    )
    .with_max_turns(Some(3));
    let output = tokio::time::timeout(
        Duration::from_secs(60),
        run_subagent_task(SubagentRunParams {
            config: subagent_approval::delegate_agent_config_with(
                Arc::clone(&session_manager),
                permissions,
                &child,
                false,
            ),
            recipe,
            task_config,
            return_last_only: true,
            session_id: child.id.clone(),
            cancellation_token: None,
            on_message: None,
            notification_tx: None,
        }),
    )
    .await
    .map_err(|_| anyhow::anyhow!("the delegated agent never finished: it waits on nobody"))??;
    if let Some(front_end) = front_end {
        front_end.abort();
    }
    let asked = asked.lock().unwrap().clone();
    Ok(Outcome {
        workspace: workspace.clone(),
        asked,
        ran: workspace.join(MARKER).exists(),
        output,
    })
}

#[tokio::test]
async fn approve_mode_asks_the_parent_front_end_for_a_delegated_shell() -> Result<()> {
    for state_machine in [None, Some("1")] {
        let _guard = env_lock::lock_env([
            ("KAJI_STATE_MACHINE", state_machine),
            ("KAJI_SHELL_SANDBOX", None),
        ]);
        let denied = delegated_shell(KajiMode::Approve, Some(Permission::DenyOnce), false).await?;
        assert!(
            !denied.ran,
            "engine={state_machine:?}: a denied call never runs"
        );
        assert_eq!(denied.asked.len(), 1, "engine={state_machine:?}");
        assert_eq!(denied.asked[0].agent, "review-api");
        assert_eq!(denied.asked[0].tool_name, "shell");
        assert_eq!(denied.asked[0].working_dir, denied.workspace);
        assert!(denied.asked[0].reason_reaches_model);
        assert!(
            denied.output.contains("the command was denied"),
            "engine={state_machine:?}: {}",
            denied.output
        );

        let allowed =
            delegated_shell(KajiMode::Approve, Some(Permission::AllowOnce), false).await?;
        assert!(
            allowed.ran,
            "engine={state_machine:?}: the approved call ran"
        );
        assert_eq!(allowed.asked.len(), 1, "engine={state_machine:?}");
    }
    Ok(())
}

#[tokio::test]
async fn with_no_one_to_ask_a_delegated_call_is_denied_with_the_reason() -> Result<()> {
    for state_machine in [None, Some("1")] {
        let _guard = env_lock::lock_env([
            ("KAJI_STATE_MACHINE", state_machine),
            ("KAJI_SHELL_SANDBOX", None),
        ]);
        let outcome = delegated_shell(KajiMode::Approve, None, false).await?;
        assert!(!outcome.ran, "engine={state_machine:?}");
        assert!(
            outcome.output.contains("the command was denied"),
            "engine={state_machine:?}: {}",
            outcome.output
        );
    }
    assert!(NO_APPROVER_NOTE.contains("never gets more rights than its parent session"));
    Ok(())
}

#[tokio::test]
async fn never_allow_and_chat_mode_hold_inside_a_delegated_agent() -> Result<()> {
    for state_machine in [None, Some("1")] {
        let _guard = env_lock::lock_env([
            ("KAJI_STATE_MACHINE", state_machine),
            ("KAJI_SHELL_SANDBOX", None),
        ]);
        let never = delegated_shell(KajiMode::Auto, Some(Permission::AllowOnce), true).await?;
        assert!(!never.ran, "engine={state_machine:?}: never_allow holds");
        assert!(never.asked.is_empty(), "engine={state_machine:?}");

        let chat = delegated_shell(KajiMode::Chat, Some(Permission::AllowOnce), false).await?;
        assert!(
            !chat.ran,
            "engine={state_machine:?}: chat mode runs no tool"
        );
        assert!(chat.asked.is_empty(), "engine={state_machine:?}");
    }
    Ok(())
}

/// The team's `never_allow` holds inside a delegated agent built the way
/// production builds it, even in auto mode with a front end that would allow.
#[tokio::test]
async fn the_team_never_allow_holds_inside_a_delegated_agent() -> Result<()> {
    for state_machine in [None, Some("1")] {
        let _guard = env_lock::lock_env([
            ("KAJI_STATE_MACHINE", state_machine),
            ("KAJI_SHELL_SANDBOX", None),
        ]);
        let outcome = delegated_shell_with(
            KajiMode::Auto,
            None,
            Some(Permission::AllowOnce),
            ShellRule::TeamNeverAllow,
        )
        .await?;
        assert!(!outcome.ran, "engine={state_machine:?}: never_allow holds");
        assert!(outcome.asked.is_empty(), "engine={state_machine:?}");
    }
    Ok(())
}

/// A delegated agent checks the process's permission manager, the one that
/// loads the team file's `never_allow`, never a manager of its own.
#[tokio::test]
async fn a_delegated_agent_checks_the_process_permissions() -> Result<()> {
    let root = tempfile::tempdir()?;
    let session_manager = Arc::new(SessionManager::new(root.path().to_path_buf()));
    let child = session_manager
        .create_session(
            root.path().to_path_buf(),
            "Delegated task".to_string(),
            SessionType::SubAgent,
            KajiMode::Approve,
        )
        .await?;
    let config = subagent_approval::delegate_agent_config(session_manager, &child, false);
    assert!(Arc::ptr_eq(
        &config.permission_manager,
        &PermissionManager::instance()
    ));
    Ok(())
}

/// The person driving the parent switched to a stricter mode after the
/// delegated agent started: the agent's next call follows the parent's mode
/// as it is now, never the one it was started under.
#[tokio::test]
async fn a_delegated_agent_follows_its_parent_to_a_stricter_mode() -> Result<()> {
    for state_machine in [None, Some("1")] {
        let _guard = env_lock::lock_env([
            ("KAJI_STATE_MACHINE", state_machine),
            ("KAJI_SHELL_SANDBOX", None),
        ]);
        let approve = delegated_shell_after_switch(
            KajiMode::Auto,
            Some(KajiMode::Approve),
            Some(Permission::DenyOnce),
            false,
        )
        .await?;
        assert!(
            !approve.ran,
            "engine={state_machine:?}: the parent now asks, so the call waits for an answer"
        );
        assert_eq!(approve.asked.len(), 1, "engine={state_machine:?}");
        assert_eq!(
            approve.asked[0].kaji_mode,
            KajiMode::Approve,
            "engine={state_machine:?}: the dialog names the mode the call was inspected under"
        );

        let unattended =
            delegated_shell_after_switch(KajiMode::Auto, Some(KajiMode::Approve), None, false)
                .await?;
        assert!(!unattended.ran, "engine={state_machine:?}");

        let chat = delegated_shell_after_switch(
            KajiMode::Auto,
            Some(KajiMode::Chat),
            Some(Permission::AllowOnce),
            false,
        )
        .await?;
        assert!(
            !chat.ran,
            "engine={state_machine:?}: a parent in chat mode runs no tool, nor do its agents"
        );
        assert!(chat.asked.is_empty(), "engine={state_machine:?}");
    }
    Ok(())
}

/// The other way round, the delegated agent keeps the stricter mode it was
/// started under: a parent switched to auto does not widen it.
#[tokio::test]
async fn a_delegated_agent_keeps_its_stricter_mode_when_the_parent_relaxes() -> Result<()> {
    for state_machine in [None, Some("1")] {
        let _guard = env_lock::lock_env([
            ("KAJI_STATE_MACHINE", state_machine),
            ("KAJI_SHELL_SANDBOX", None),
        ]);
        let outcome = delegated_shell_after_switch(
            KajiMode::Approve,
            Some(KajiMode::Auto),
            Some(Permission::DenyOnce),
            false,
        )
        .await?;
        assert!(!outcome.ran, "engine={state_machine:?}");
        assert_eq!(outcome.asked.len(), 1, "engine={state_machine:?}");
    }
    Ok(())
}
