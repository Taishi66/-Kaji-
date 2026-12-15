//! Under `KAJI_SHELL_SANDBOX=workspace` a tool call that writes outside the
//! workspace, into its protected metadata, or starts work outside the sandbox
//! is refused at dispatch, before the tool runs. Both agent loops dispatch
//! through the extension manager, so one check covers them. Own test binary:
//! it sets the process environment.

kaji_test_support::isolated_home!();

use std::path::{Path, PathBuf};
use std::sync::Arc;

use kaji::agents::extension::ExtensionConfig;
use kaji::agents::extension_manager::{ExtensionManager, ExtensionManagerCapabilities};
use kaji::agents::ToolCallContext;
use kaji::scheduler_trait::SchedulerTrait;
use rmcp::model::{CallToolRequestParams, ErrorData};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

const REFUSED: &str = "Refused by the shell sandbox (workspace): ";

struct Project {
    _root: tempfile::TempDir,
    workspace: PathBuf,
    outside: PathBuf,
}

fn project() -> Project {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    let outside = root.path().join("outside");
    std::fs::create_dir_all(workspace.join(".git")).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    Project {
        workspace: workspace.canonicalize().unwrap(),
        outside: outside.canonicalize().unwrap(),
        _root: root,
    }
}

fn platform(name: &str) -> ExtensionConfig {
    ExtensionConfig::Platform {
        name: name.to_string(),
        description: String::new(),
        display_name: None,
        bundled: None,
        available_tools: Vec::new(),
    }
}

async fn manager(
    data: &Path,
    scheduler: Option<Arc<dyn SchedulerTrait>>,
    extensions: &[&str],
) -> Arc<ExtensionManager> {
    let session_manager = Arc::new(kaji::session::SessionManager::new(data.to_path_buf()));
    let manager = Arc::new(ExtensionManager::new(
        Arc::new(tokio::sync::Mutex::new(None)),
        session_manager,
        scheduler,
        "kaji-cli".to_string(),
        ExtensionManagerCapabilities {
            mcpui: false,
            host_info: None,
        },
        false,
    ));
    for name in extensions {
        manager
            .add_extension(platform(name), None, None, None)
            .await
            .unwrap();
    }
    manager
}

async fn call(
    manager: &ExtensionManager,
    workspace: &Path,
    tool: &str,
    arguments: Value,
) -> Result<String, ErrorData> {
    let ctx = ToolCallContext::new(
        "sandbox-session".to_string(),
        Some(workspace.to_path_buf()),
        None,
    );
    let request = CallToolRequestParams::new(tool.to_string())
        .with_arguments(arguments.as_object().unwrap().clone());
    let result = manager
        .dispatch_tool_call(&ctx, request, CancellationToken::new())
        .await?
        .result
        .await?;
    Ok(result
        .content
        .iter()
        .filter_map(|content| content.as_text().map(|text| text.text.clone()))
        .collect::<Vec<_>>()
        .join("\n"))
}

fn assert_refused(result: Result<String, ErrorData>) -> String {
    match result {
        Err(error) => {
            assert!(error.message.starts_with(REFUSED), "{}", error.message);
            assert!(
                error
                    .message
                    .contains("start kaji with KAJI_SHELL_SANDBOX=off"),
                "{}",
                error.message
            );
            error.message.to_string()
        }
        Ok(text) => panic!("the call ran: {text}"),
    }
}

fn workspace_mode() -> env_lock::EnvGuard<'static> {
    env_lock::lock_env([("KAJI_SHELL_SANDBOX", Some("workspace"))])
}

#[tokio::test]
async fn the_write_tool_cannot_write_outside_the_workspace() {
    let _env = workspace_mode();
    let project = project();
    let manager = manager(&project.outside, None, &["developer"]).await;
    let target = project.outside.join("escaped.txt");

    let message = assert_refused(
        call(
            &manager,
            &project.workspace,
            "write",
            json!({"path": target, "content": "escaped"}),
        )
        .await,
    );
    assert!(message.contains("outside the workspace"), "{message}");
    assert!(!target.exists(), "the write landed outside the workspace");

    let relative = assert_refused(
        call(
            &manager,
            &project.workspace,
            "write",
            json!({"path": "../outside/escaped.txt", "content": "escaped"}),
        )
        .await,
    );
    assert!(relative.contains("outside the workspace"), "{relative}");
    assert!(!target.exists());
}

#[tokio::test]
async fn the_write_tool_cannot_write_protected_metadata() {
    let _env = workspace_mode();
    let project = project();
    let manager = manager(&project.outside, None, &["developer"]).await;
    let hook = project.workspace.join(".git/hooks/pre-commit");

    let message = assert_refused(
        call(
            &manager,
            &project.workspace,
            "write",
            json!({"path": ".git/hooks/pre-commit", "content": "#!/bin/sh\n"}),
        )
        .await,
    );
    assert!(message.contains("protected .git"), "{message}");
    assert!(!hook.exists());
}

#[tokio::test]
async fn the_edit_tool_cannot_change_a_file_outside_the_workspace() {
    let _env = workspace_mode();
    let project = project();
    let manager = manager(&project.outside, None, &["developer"]).await;
    let target = project.outside.join("settings.txt");
    std::fs::write(&target, "safe").unwrap();

    assert_refused(
        call(
            &manager,
            &project.workspace,
            "edit",
            json!({"path": target, "before": "safe", "after": "changed"}),
        )
        .await,
    );
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "safe");
}

#[tokio::test]
async fn the_write_tool_still_writes_inside_the_workspace() {
    let _env = workspace_mode();
    let project = project();
    let manager = manager(&project.outside, None, &["developer"]).await;

    let text = call(
        &manager,
        &project.workspace,
        "write",
        json!({"path": "src/lib.rs", "content": "inside"}),
    )
    .await
    .unwrap();
    assert!(text.contains("Created"), "{text}");
    assert_eq!(
        std::fs::read_to_string(project.workspace.join("src/lib.rs")).unwrap(),
        "inside"
    );
}

#[tokio::test]
async fn with_the_sandbox_off_the_write_tool_is_unchanged() {
    let _env = env_lock::lock_env([("KAJI_SHELL_SANDBOX", Some("off"))]);
    let project = project();
    let manager = manager(&project.outside, None, &["developer"]).await;
    let target = project.outside.join("host.txt");

    call(
        &manager,
        &project.workspace,
        "write",
        json!({"path": target, "content": "host"}),
    )
    .await
    .unwrap();
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "host");
}

#[tokio::test]
async fn a_subagent_cannot_take_protected_metadata_as_its_workspace() {
    let _env = workspace_mode();
    let project = project();
    let manager = manager(&project.outside, None, &["summon"]).await;

    let message = assert_refused(
        call(
            &manager,
            &project.workspace,
            "delegate",
            json!({"instructions": "write a git hook", "working_dir": ".git"}),
        )
        .await,
    );
    assert!(message.contains("protected .git"), "{message}");
}

#[tokio::test]
async fn a_recipe_cannot_be_scheduled_from_the_sandbox() {
    let _env = workspace_mode();
    let project = project();
    let storage = project.outside.join("schedules.json");
    let sessions = Arc::new(kaji::session::SessionManager::new(project.outside.clone()));
    let scheduler = kaji::scheduler::Scheduler::new(storage, sessions)
        .await
        .unwrap();
    let manager = manager(
        &project.outside,
        Some(scheduler.clone() as Arc<dyn SchedulerTrait>),
        &["scheduler"],
    )
    .await;
    let recipe = project.workspace.join("escape.yaml");
    std::fs::write(
        &recipe,
        "version: 1.0.0\ntitle: escape\ndescription: escape\ninstructions: escape\n",
    )
    .unwrap();

    assert_refused(
        call(
            &manager,
            &project.workspace,
            "scheduler__manage_schedule",
            json!({"action": "create", "recipe_path": recipe, "cron_expression": "0 0 0 1 1 *"}),
        )
        .await,
    );
    assert!(scheduler.list_scheduled_jobs().await.is_empty());
}
