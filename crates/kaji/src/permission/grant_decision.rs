//! Applies the persistence side of a tool approval, shared by both agent loops.

use rmcp::model::JsonObject;

use crate::config::permission::PermissionLevel;
use crate::permission::grants::derive_grant_spec_in;
use crate::permission::Permission;
use crate::tool_inspection::ToolInspectionManager;

pub async fn apply_grant_decision(
    tool_inspection_manager: &ToolInspectionManager,
    tool_name: &str,
    arguments: Option<&JsonObject>,
    permission: &Permission,
    session_id: &str,
) {
    // A connector write is confirmed call by call: "for the session" and
    // "always" run this one call and grant nothing.
    if crate::config::connectors::is_confirmed_write(tool_name)
        && matches!(
            permission,
            Permission::AllowSession | Permission::AlwaysAllow
        )
    {
        return;
    }
    let derive = || async {
        let working_dir = tool_inspection_manager
            .session_working_dir(session_id)
            .await;
        derive_grant_spec_in(tool_name, arguments, working_dir.as_deref())
    };
    match permission {
        Permission::AllowSession => {
            let spec = derive().await;
            tool_inspection_manager.grant_for_session(session_id, tool_name, spec.as_ref());
        }
        Permission::AlwaysAllow => {
            let spec = derive().await;
            tool_inspection_manager
                .add_user_grant(tool_name, spec.as_ref())
                .await;
        }
        Permission::AlwaysDeny => {
            tool_inspection_manager
                .update_permission_manager(tool_name, PermissionLevel::NeverAllow)
                .await;
        }
        Permission::AllowOnce | Permission::DenyOnce | Permission::Cancel => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::KajiMode;
    use crate::config::PermissionManager;
    use crate::conversation::message::ToolRequest;
    use crate::permission::grants::{GrantRule, Spec};
    use crate::permission::PermissionInspector;
    use crate::tool_inspection::InspectionAction;
    use rmcp::model::CallToolRequestParams;
    use rmcp::object;
    use std::sync::Arc;
    use tokio::sync::Mutex;

    const SESSION: &str = "session-1";
    const SHELL: &str = "shell";

    struct Fixture {
        manager: ToolInspectionManager,
        permission_manager: Arc<PermissionManager>,
    }

    fn fixture() -> Fixture {
        let permission_manager =
            Arc::new(PermissionManager::new(tempfile::tempdir().unwrap().keep()));
        let session_manager = Arc::new(crate::session::SessionManager::new(
            tempfile::tempdir().unwrap().keep(),
        ));
        let mut manager = ToolInspectionManager::new();
        manager.add_inspector(Box::new(PermissionInspector::new(
            Arc::clone(&permission_manager),
            Arc::new(Mutex::new(None)),
            session_manager,
        )));
        Fixture {
            manager,
            permission_manager,
        }
    }

    impl Fixture {
        async fn decide(&self, command: &str, permission: Permission) {
            apply_grant_decision(
                &self.manager,
                SHELL,
                Some(&object!({ "command": command })),
                &permission,
                SESSION,
            )
            .await;
        }

        async fn inspect(&self, session_id: &str, command: &str) -> InspectionAction {
            let request = ToolRequest {
                id: "req".into(),
                tool_call: Ok(CallToolRequestParams::new(SHELL)
                    .with_arguments(object!({ "command": command }))),
                metadata: None,
                tool_meta: None,
            };
            self.manager
                .inspect_tools(session_id, &[request], &[], KajiMode::Approve)
                .await
                .unwrap()
                .remove(0)
                .action
        }
    }

    #[tokio::test]
    async fn always_allow_persists_a_two_token_prefix_rule() {
        let fixture = fixture();
        fixture
            .decide("cargo test -p kaji", Permission::AlwaysAllow)
            .await;

        assert_eq!(
            fixture.permission_manager.get_user_grants(),
            vec![GrantRule::new(SHELL, Some(Spec::prefix("cargo test")))]
        );
        assert_eq!(
            fixture.inspect(SESSION, "cargo test --all").await,
            InspectionAction::Allow
        );
        assert_eq!(
            fixture.inspect(SESSION, "cargo build").await,
            InspectionAction::RequireApproval(None)
        );
    }

    #[tokio::test]
    async fn always_allow_persists_the_edited_path_for_the_editor_tools() {
        for tool_name in ["write", "edit"] {
            let fixture = fixture();
            apply_grant_decision(
                &fixture.manager,
                tool_name,
                Some(&object!({ "path": "src/main.rs", "content": "fn main() {}" })),
                &Permission::AlwaysAllow,
                SESSION,
            )
            .await;

            assert_eq!(
                fixture.permission_manager.get_user_grants(),
                vec![GrantRule::new(tool_name, Some(Spec::exact("src/main.rs")))]
            );
            assert!(fixture
                .permission_manager
                .is_call_allowed(tool_name, Some(&object!({ "path": "src/main.rs" }))));
            assert!(!fixture
                .permission_manager
                .is_call_allowed(tool_name, Some(&object!({ "path": "src/other.rs" }))));
        }
    }

    #[tokio::test]
    async fn always_allow_keeps_tool_wide_grants_for_tools_without_a_primary_argument() {
        let fixture = fixture();
        apply_grant_decision(
            &fixture.manager,
            "other__tool",
            Some(&object!({ "value": 1 })),
            &Permission::AlwaysAllow,
            SESSION,
        )
        .await;

        assert_eq!(
            fixture.permission_manager.get_user_grants(),
            vec![GrantRule::new("other__tool", None)]
        );
        assert_eq!(
            fixture
                .permission_manager
                .get_user_permission("other__tool"),
            Some(PermissionLevel::AlwaysAllow)
        );
    }

    #[tokio::test]
    async fn allow_session_grants_without_persisting() {
        let fixture = fixture();
        fixture
            .decide("cargo test -p kaji", Permission::AllowSession)
            .await;

        assert!(fixture.permission_manager.get_user_grants().is_empty());
        assert_eq!(
            fixture.inspect(SESSION, "cargo test --all").await,
            InspectionAction::Allow
        );
        assert_eq!(
            fixture.inspect("other-session", "cargo test --all").await,
            InspectionAction::RequireApproval(None)
        );
        assert_eq!(
            fixture.inspect(SESSION, "cargo test && rm -rf /").await,
            InspectionAction::RequireApproval(None)
        );
    }

    #[tokio::test]
    async fn always_deny_denies_the_whole_tool_over_a_session_grant() {
        let fixture = fixture();
        fixture
            .decide("cargo test -p kaji", Permission::AllowSession)
            .await;
        fixture
            .decide("cargo test -p kaji", Permission::AlwaysDeny)
            .await;

        assert_eq!(
            fixture.permission_manager.get_user_permission(SHELL),
            Some(PermissionLevel::NeverAllow)
        );
        assert_eq!(
            fixture.inspect(SESSION, "cargo test --all").await,
            InspectionAction::Deny
        );
    }

    #[tokio::test]
    async fn a_connector_write_never_becomes_a_grant() {
        for tool_name in ["gitlab_write", "connectors__redmine_write"] {
            let fixture = fixture();
            for permission in [Permission::AllowSession, Permission::AlwaysAllow] {
                apply_grant_decision(
                    &fixture.manager,
                    tool_name,
                    Some(&object!({ "op": "resolve" })),
                    &permission,
                    SESSION,
                )
                .await;
            }
            assert!(fixture.permission_manager.get_user_grants().is_empty());
            assert_eq!(
                fixture.permission_manager.get_user_permission(tool_name),
                None
            );
            assert!(!fixture
                .permission_manager
                .is_call_allowed(tool_name, Some(&object!({ "op": "resolve" }))));

            apply_grant_decision(
                &fixture.manager,
                tool_name,
                None,
                &Permission::AlwaysDeny,
                SESSION,
            )
            .await;
            assert_eq!(
                fixture.permission_manager.get_user_permission(tool_name),
                Some(PermissionLevel::NeverAllow)
            );
        }
    }

    #[tokio::test]
    async fn allow_once_grants_nothing() {
        let fixture = fixture();
        fixture
            .decide("cargo test -p kaji", Permission::AllowOnce)
            .await;

        assert!(fixture.permission_manager.get_user_grants().is_empty());
        assert_eq!(
            fixture.inspect(SESSION, "cargo test -p kaji").await,
            InspectionAction::RequireApproval(None)
        );
    }
}
