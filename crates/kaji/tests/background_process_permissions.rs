//! A background start is judged exactly like a foreground `shell` command;
//! reading, listing and stopping a process the session started are read-only
//! for SmartApprove and asked in Approve.

#![cfg(unix)]

kaji_test_support::isolated_home!();

mod background_process_support;

use std::sync::Arc;

use background_process_support::{engine_env, step, Harness};
use kaji::config::permission::{PermissionLevel, PermissionManager};
use kaji::config::KajiMode;
use kaji::conversation::message::ToolRequest;
use kaji::permission::PermissionInspector;
use kaji::session::session_manager::SessionType;
use kaji::session::SessionManager;
use kaji::tool_inspection::{InspectionAction, ToolInspectionManager};
use rmcp::model::{CallToolRequestParams, JsonObject};
use rmcp::object;
use tempfile::TempDir;
use tokio::sync::Mutex;

fn background_start() -> JsonObject {
    object!({ "command": "touch marker && sleep 300", "background": true, "timeout_secs": 1 })
}

async fn assert_never_allow_refuses_a_background_start(engine: Option<&str>) {
    let memory = TempDir::new().unwrap();
    let _env = engine_env(engine, &memory);
    let label = format!("engine {engine:?}");

    let control = Harness::new(KajiMode::Auto, vec![step("shell", background_start())]).await;
    control.turn("start it", None).await;
    assert!(
        control.workspace.join("marker").exists(),
        "{label}: without a rule the background start runs"
    );
    control.agent.shutdown_processes().await;

    for mode in [KajiMode::Auto, KajiMode::Approve, KajiMode::SmartApprove] {
        let denied = Harness::with_permissions(
            mode,
            vec![step("shell", background_start())],
            |permissions| {
                permissions.update_user_permission("shell(touch *)", PermissionLevel::NeverAllow)
            },
        )
        .await;
        denied.turn("start it", None).await;
        assert!(
            !denied.workspace.join("marker").exists(),
            "{label} {mode:?}: never_allow shell(touch *) refuses the background start"
        );
        assert!(
            denied.agent.shutdown_processes().await.is_empty(),
            "{label} {mode:?}: nothing was started"
        );
    }
}

#[tokio::test]
async fn legacy_engine_never_allow_refuses_a_background_start() {
    assert_never_allow_refuses_a_background_start(None).await;
}

#[tokio::test]
async fn state_machine_never_allow_refuses_a_background_start() {
    assert_never_allow_refuses_a_background_start(Some("1")).await;
}

struct Inspector {
    _root: TempDir,
    session_id: String,
    manager: ToolInspectionManager,
}

impl Inspector {
    async fn new() -> Self {
        let root = TempDir::new().unwrap();
        let sessions = Arc::new(SessionManager::new(root.path().join("sessions")));
        let workspace = root.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let session = sessions
            .create_session(
                workspace,
                "process permissions".into(),
                SessionType::User,
                KajiMode::Approve,
            )
            .await
            .unwrap();
        let permissions = Arc::new(PermissionManager::new(root.path().join("permissions")));
        let mut manager = ToolInspectionManager::new();
        manager.add_inspector(Box::new(PermissionInspector::new(
            permissions,
            Arc::new(Mutex::new(None)),
            sessions,
        )));
        Self {
            _root: root,
            session_id: session.id,
            manager,
        }
    }

    async fn action(&self, tool: &str, arguments: JsonObject, mode: KajiMode) -> InspectionAction {
        let request = ToolRequest {
            id: "request".into(),
            tool_call: Ok(CallToolRequestParams::new(tool.to_string()).with_arguments(arguments)),
            metadata: None,
            tool_meta: None,
        };
        self.manager
            .inspect_tools(&self.session_id, &[request], &[], mode)
            .await
            .unwrap()
            .remove(0)
            .action
    }
}

#[tokio::test]
async fn process_control_is_read_only_for_smart_approve_and_asked_in_approve() {
    let inspector = Inspector::new().await;
    for tool in ["process", "developer__process"] {
        for arguments in [
            object!({ "action": "read", "id": "p1" }),
            object!({ "action": "list" }),
            object!({ "action": "stop", "id": "p1" }),
        ] {
            assert_eq!(
                inspector
                    .action(tool, arguments.clone(), KajiMode::SmartApprove)
                    .await,
                InspectionAction::Allow,
                "{tool} {arguments:?}"
            );
            assert_eq!(
                inspector
                    .action(tool, arguments.clone(), KajiMode::Approve)
                    .await,
                InspectionAction::RequireApproval(None),
                "{tool} {arguments:?}"
            );
            assert_eq!(
                inspector.action(tool, arguments, KajiMode::Auto).await,
                InspectionAction::Allow
            );
        }
    }
}

#[tokio::test]
async fn approving_a_background_start_says_it_keeps_running() {
    let inspector = Inspector::new().await;
    let InspectionAction::RequireApproval(Some(prompt)) = inspector
        .action("shell", background_start(), KajiMode::Approve)
        .await
    else {
        panic!("a background start asks with its own prompt in Approve");
    };
    assert!(prompt.contains("keeps running"), "{prompt}");
    assert_eq!(
        inspector
            .action(
                "shell",
                object!({ "command": "touch marker" }),
                KajiMode::Approve
            )
            .await,
        InspectionAction::RequireApproval(None)
    );
}
