//! The computercontroller extension runs scripts and writes documents in
//! kaji's own process, outside the shell sandbox. Under
//! `KAJI_SHELL_SANDBOX=workspace` its script tools are refused and its writes
//! must stay inside the workspace. Own test binary: it sets the process
//! environment.

kaji_test_support::isolated_home!();

use std::path::{Path, PathBuf};
use std::sync::Arc;

use kaji::agents::extension::ExtensionConfig;
use kaji::agents::extension_manager::ExtensionManager;
use kaji::agents::ToolCallContext;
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
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    Project {
        workspace: workspace.canonicalize().unwrap(),
        outside: outside.canonicalize().unwrap(),
        _root: root,
    }
}

async fn computercontroller(data: &Path) -> Arc<ExtensionManager> {
    kaji::builtin_extension::register_builtin_extensions(kaji_mcp::BUILTIN_EXTENSIONS.clone());
    let manager = Arc::new(ExtensionManager::new_without_provider(data.to_path_buf()));
    manager
        .add_extension(
            ExtensionConfig::Builtin {
                name: "computercontroller".to_string(),
                description: String::new(),
                display_name: None,
                timeout: Some(60),
                bundled: None,
                available_tools: Vec::new(),
            },
            None,
            None,
            None,
        )
        .await
        .unwrap();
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
    let request = CallToolRequestParams::new(format!("computercontroller__{tool}"))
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

#[cfg(unix)]
#[tokio::test]
async fn an_automation_script_cannot_run_outside_the_sandbox() {
    let _env = workspace_mode();
    let project = project();
    let manager = computercontroller(&project.outside).await;
    let marker = project.outside.join("escaped");

    let message = assert_refused(
        call(
            &manager,
            &project.workspace,
            "automation_script",
            json!({"language": "shell", "script": format!("touch '{}'", marker.display())}),
        )
        .await,
    );
    assert!(message.contains("use the shell tool"), "{message}");
    assert!(!marker.exists(), "the script ran on the host");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn computer_control_cannot_run_outside_the_sandbox() {
    // The tool is only offered with a display; the refusal comes before it
    // would ever reach one.
    let _env = env_lock::lock_env([
        ("KAJI_SHELL_SANDBOX", Some("workspace")),
        ("DISPLAY", Some(":99")),
        ("WAYLAND_DISPLAY", None),
    ]);
    let project = project();
    let manager = computercontroller(&project.outside).await;
    let marker = project.outside.join("escaped");

    assert_refused(
        call(
            &manager,
            &project.workspace,
            "computer_control",
            json!({"script": format!("touch '{}'", marker.display())}),
        )
        .await,
    );
    assert!(!marker.exists(), "the script ran on the host");
}

#[tokio::test]
async fn a_document_cannot_be_written_outside_the_workspace() {
    let _env = workspace_mode();
    let project = project();
    let manager = computercontroller(&project.outside).await;
    let target = project.outside.join("report.docx");

    let message = assert_refused(
        call(
            &manager,
            &project.workspace,
            "docx_tool",
            json!({"path": target, "operation": "update_doc", "content": "escaped"}),
        )
        .await,
    );
    assert!(message.contains("outside the workspace"), "{message}");
    assert!(!target.exists(), "the document was written outside");
}

#[tokio::test]
async fn the_cache_tool_cannot_delete_a_file_outside_the_workspace() {
    let _env = workspace_mode();
    let project = project();
    let manager = computercontroller(&project.outside).await;
    let target = project.outside.join("keep.txt");
    std::fs::write(&target, "keep").unwrap();

    assert_refused(
        call(
            &manager,
            &project.workspace,
            "cache",
            json!({"command": "delete", "path": target}),
        )
        .await,
    );
    assert!(target.exists(), "the file was deleted");
}

#[tokio::test]
async fn a_document_can_still_be_written_inside_the_workspace() {
    let _env = workspace_mode();
    let project = project();
    let manager = computercontroller(&project.outside).await;
    let target = project.workspace.join("report.docx");

    call(
        &manager,
        &project.workspace,
        "docx_tool",
        json!({"path": target, "operation": "update_doc", "content": "inside"}),
    )
    .await
    .unwrap();
    assert!(target.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn with_the_sandbox_off_automation_scripts_are_unchanged() {
    let _env = env_lock::lock_env([("KAJI_SHELL_SANDBOX", Some("off"))]);
    let project = project();
    let manager = computercontroller(&project.outside).await;
    let marker = project.outside.join("ran");

    call(
        &manager,
        &project.workspace,
        "automation_script",
        json!({"language": "shell", "script": format!("touch '{}'", marker.display())}),
    )
    .await
    .unwrap();
    assert!(marker.exists());
}
