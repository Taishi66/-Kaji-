kaji_test_support::isolated_home!();

use std::path::{Path, PathBuf};
use std::sync::Arc;

use kaji::config::permission::{PermissionLevel, PermissionManager};
use kaji::config::KajiMode;
use kaji::conversation::message::ToolRequest;
use kaji::permission::grants::{call_allowed_by, call_denied_by_any, GrantRule, Spec};
use kaji::permission::PermissionInspector;
use kaji::replay::cursor::EventCursor;
use kaji::replay::provider::ReplayPosition;
use kaji::replay::record::TurnRecorder;
use kaji::replay::source::ReplaySource;
use kaji::session::session_manager::SessionType;
use kaji::session::{Session, SessionManager};
use kaji::tool_inspection::{InspectionAction, InspectionContext, ToolInspectionManager};
use rmcp::model::{CallToolRequestParams, Tool, ToolAnnotations};
use rmcp::object;
use tempfile::TempDir;
use tokio::sync::Mutex;

/// Whether two spellings name one existing file, which a case-insensitive or
/// normalizing file system decides, not the strings.
#[cfg(unix)]
fn same_file(left: &Path, right: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (std::fs::metadata(left), std::fs::metadata(right)) {
        (Ok(left), Ok(right)) => (left.dev(), left.ino()) == (right.dev(), right.ino()),
        _ => false,
    }
}

#[cfg(not(unix))]
fn same_file(_left: &Path, _right: &Path) -> bool {
    false
}

fn denied(tool: &str, rule: &str, call: &Path, cwd: &Path) -> bool {
    call_denied_by_any(
        &[GrantRule::new(tool, Some(Spec::exact(rule)))],
        tool,
        Some(&object!({ "path": call.to_str().unwrap() })),
        Some(cwd),
    )
}

#[test]
fn relative_and_absolute_denials_cover_existing_and_future_files() {
    let root = TempDir::new().unwrap();
    std::fs::write(root.path().join("secret"), "original").unwrap();
    for tool in ["write", "edit", "developer__write", "developer__edit"] {
        for name in ["secret", "future/secret", "future/../secret"] {
            let absolute = root.path().join(name);
            assert!(denied(tool, name, &absolute, root.path()));
            assert!(denied(
                tool,
                absolute.to_str().unwrap(),
                Path::new(name),
                root.path()
            ));
        }
        assert!(!denied(tool, "secret", Path::new("other"), root.path()));
    }
}

#[test]
fn relative_rules_use_the_session_directory() {
    let root = TempDir::new().unwrap();
    let first = root.path().join("first");
    let second = root.path().join("second");
    std::fs::create_dir_all(&first).unwrap();
    std::fs::create_dir_all(&second).unwrap();
    assert!(denied("write", "secret", &first.join("secret"), &first));
    assert!(!denied("write", "secret", &first.join("secret"), &second));
}

#[test]
fn unavailable_context_and_unresolvable_components_fail_closed() {
    let root = TempDir::new().unwrap();
    std::fs::write(root.path().join("file"), "not a directory").unwrap();
    assert!(denied(
        "write",
        "secret",
        Path::new("file/child"),
        root.path()
    ));
    let rules = [GrantRule::new("write", Some(Spec::exact("secret")))];
    for cwd in [None, Some(Path::new("relative"))] {
        assert!(call_denied_by_any(
            &rules,
            "write",
            Some(&object!({ "path": "other" })),
            cwd
        ));
    }
    assert!(!root.path().join("future").exists());
}

#[cfg(unix)]
#[test]
fn aliases_of_files_directories_and_dangling_links_are_denied_in_both_directions() {
    use std::os::unix::fs::symlink;
    let root = TempDir::new().unwrap();
    std::fs::create_dir(root.path().join("real")).unwrap();
    std::fs::write(root.path().join("real/secret"), "original").unwrap();
    symlink("real/secret", root.path().join("file-link")).unwrap();
    symlink("real", root.path().join("dir-link")).unwrap();
    symlink("missing/secret", root.path().join("dangling")).unwrap();
    for (target, alias) in [
        ("real/secret", "file-link"),
        ("real/secret", "dir-link/secret"),
        ("real/new/secret", "dir-link/new/secret"),
        ("missing/secret", "dangling"),
    ] {
        for tool in ["write", "edit", "developer__write", "developer__edit"] {
            assert!(
                denied(tool, target, Path::new(alias), root.path()),
                "{target} via {alias}"
            );
            assert!(
                denied(tool, alias, Path::new(target), root.path()),
                "{alias} via {target}"
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn parent_components_are_resolved_after_links_in_rules_and_calls() {
    let root = TempDir::new().unwrap();
    std::fs::create_dir_all(root.path().join("outside/nested")).unwrap();
    std::fs::create_dir(root.path().join("workspace")).unwrap();
    std::os::unix::fs::symlink("../outside/nested", root.path().join("workspace/link")).unwrap();
    let cwd = root.path().join("workspace");
    let target = root.path().join("outside/secret");
    assert!(denied(
        "write",
        target.to_str().unwrap(),
        Path::new("link/../secret"),
        &cwd
    ));
    assert!(denied("write", "link/../secret", &target, &cwd));
    let rule = GrantRule::parse("write(link/../secret)");
    assert_eq!(rule.to_string(), "write(link/../secret)");
    assert!(call_denied_by_any(
        &[rule],
        "write",
        Some(&object!({ "path": target })),
        Some(&cwd)
    ));
}

#[cfg(unix)]
#[test]
fn symlink_loops_fail_closed_only_when_the_tool_has_path_denials() {
    let root = TempDir::new().unwrap();
    std::os::unix::fs::symlink("loop", root.path().join("loop")).unwrap();
    assert!(denied("write", "secret", Path::new("loop"), root.path()));
    assert!(denied("write", "loop", Path::new("other"), root.path()));
    assert!(!call_denied_by_any(
        &[],
        "write",
        Some(&object!({ "path": "loop" })),
        Some(root.path())
    ));
    assert!(!call_denied_by_any(
        &[GrantRule::new("write", Some(Spec::exact("secret")))],
        "thirdparty__write",
        Some(&object!({ "path": "loop" })),
        Some(root.path())
    ));
}

#[test]
fn lexical_allow_matching_and_space_boundary_prefixes_are_preserved() {
    let root = TempDir::new().unwrap();
    let rule = GrantRule::parse("write(./dir/../secret)");
    assert!(call_allowed_by(
        &rule,
        "write",
        Some(&object!({ "path": "secret" }))
    ));
    assert!(!call_allowed_by(
        &rule,
        "write",
        Some(&object!({ "path": root.path().join("secret") }))
    ));
    let rule = GrantRule::new("write", Some(Spec::prefix("folder")));
    assert!(call_denied_by_any(
        std::slice::from_ref(&rule),
        "write",
        Some(&object!({ "path": "folder secret" })),
        Some(root.path())
    ));
    assert!(!call_denied_by_any(
        &[rule],
        "write",
        Some(&object!({ "path": "folder/secret" })),
        Some(root.path())
    ));
}

#[test]
fn argument_rules_the_tool_cannot_evaluate_deny_the_whole_tool() {
    let root = TempDir::new().unwrap();
    for (tool, rule, arguments) in [
        ("read", "secret.txt", object!({ "path": "secret.txt" })),
        ("read", "secret.txt", object!({ "path": "other.txt" })),
        ("tree", "secrets", object!({ "path": "secrets" })),
        ("developer__tree", "secrets", object!({ "path": "." })),
        ("github__get_issue", "42", object!({ "number": 42 })),
    ] {
        let rules = [GrantRule::new(tool, Some(Spec::exact(rule)))];
        assert!(
            call_denied_by_any(&rules, tool, Some(&arguments), Some(root.path())),
            "{tool}({rule})"
        );
        assert!(call_denied_by_any(&rules, tool, None, Some(root.path())));
        assert!(!call_allowed_by(&rules[0], tool, Some(&arguments)));
    }
    let shell_rule = [GrantRule::new("shell", Some(Spec::exact("rm -rf /")))];
    assert!(!call_denied_by_any(
        &shell_rule,
        "shell",
        Some(&object!({ "command": "ls" })),
        Some(root.path())
    ));
}

#[test]
fn whole_tool_fallback_denials_are_reported_once_loaded() {
    let root = TempDir::new().unwrap();
    std::fs::write(
        root.path().join("permission.yaml"),
        "user:\n  always_allow:\n  - read(notes.txt)\n  ask_before: []\n  never_allow:\n  - read(secret.txt)\n  - developer__tree(secrets)\n  - shell(rm -rf /)\n  - write(secret)\n  - fetch\n",
    )
    .unwrap();
    let manager = PermissionManager::new(root.path().to_path_buf());
    assert_eq!(
        manager.whole_tool_fallback_denials(),
        ["read(secret.txt)", "developer__tree(secrets)"]
    );
}

/// On a case- or normalization-insensitive file system (APFS by default) another
/// spelling of an existing file is that same file. Where the spelling names a
/// different or missing file, nothing changes.
#[test]
fn existing_files_are_denied_whatever_their_spelling() {
    let root = TempDir::new().unwrap();
    let nfc = "caf\u{e9}.txt";
    let nfd = "cafe\u{301}.txt";
    std::fs::write(root.path().join("secret.txt"), "original").unwrap();
    std::fs::write(root.path().join(nfc), "original").unwrap();
    for (rule, call) in [
        ("secret.txt", "SECRET.txt"),
        ("secret.txt", "Secret.TXT"),
        ("SECRET.txt", "secret.txt"),
        (nfc, nfd),
        (nfd, nfc),
    ] {
        assert_eq!(
            denied("write", rule, Path::new(call), root.path()),
            same_file(&root.path().join(rule), &root.path().join(call)),
            "write({rule:?}) against {call:?}"
        );
    }
    if cfg!(target_os = "macos") {
        assert!(root.path().join("SECRET.txt").exists());
    }
    if !root.path().join("SECRET.txt").exists() {
        std::fs::write(root.path().join("SECRET.txt"), "another file").unwrap();
        for (rule, call, expected) in [
            ("secret.txt", "SECRET.txt", false),
            ("SECRET.txt", "secret.txt", false),
            ("secret.txt", "secret.txt", true),
            ("SECRET.txt", "SECRET.txt", true),
        ] {
            assert_eq!(
                denied("write", rule, Path::new(call), root.path()),
                expected,
                "case-sensitive write({rule:?}) against {call:?}"
            );
        }
    }
    std::fs::hard_link(root.path().join("secret.txt"), root.path().join("hard")).unwrap();
    assert!(denied(
        "write",
        "secret.txt",
        Path::new("hard"),
        root.path()
    ));
    assert!(!denied(
        "write",
        "missing.txt",
        Path::new("MISSING.txt"),
        root.path()
    ));
    assert!(!denied(
        "write",
        "secret.txt",
        Path::new("other.txt"),
        root.path()
    ));
}

struct Fixture {
    _root: TempDir,
    sessions: Arc<SessionManager>,
    session: Session,
    permissions: Arc<PermissionManager>,
    manager: ToolInspectionManager,
}

impl Fixture {
    async fn new() -> Self {
        let root = TempDir::new().unwrap();
        let sessions = Arc::new(SessionManager::new(root.path().join("sessions")));
        let cwd = root.path().join("workspace");
        std::fs::create_dir(&cwd).unwrap();
        let session = sessions
            .create_session(
                cwd,
                "path permissions".into(),
                SessionType::User,
                KajiMode::Approve,
            )
            .await
            .unwrap();
        let permissions = Arc::new(PermissionManager::new(root.path().join("permissions")));
        permissions.update_user_permission("write(secret)", PermissionLevel::NeverAllow);
        permissions.add_grant("write", None);
        let mut manager = ToolInspectionManager::new();
        manager.add_inspector(Box::new(PermissionInspector::new(
            permissions.clone(),
            Arc::new(Mutex::new(None)),
            sessions.clone(),
        )));
        manager.grant_for_session(&session.id, "write", None);
        manager.apply_tool_annotations(&[Tool::new(
            "write",
            "fixture",
            object!({ "type": "object" }),
        )
        .annotate(ToolAnnotations::default().read_only(true))]);
        Self {
            _root: root,
            sessions,
            session,
            permissions,
            manager,
        }
    }

    fn request(&self, id: &str, path: impl AsRef<Path>) -> ToolRequest {
        ToolRequest {
            id: id.into(),
            tool_call: Ok(CallToolRequestParams::new("write").with_arguments(
                object!({ "path": path.as_ref().to_str().unwrap(), "content": "replacement" }),
            )),
            metadata: None,
            tool_meta: None,
        }
    }

    async fn inspect(
        &self,
        session: &str,
        request: ToolRequest,
        mode: KajiMode,
    ) -> InspectionAction {
        self.manager
            .inspect_tools(session, &[request], &[], mode)
            .await
            .unwrap()
            .remove(0)
            .action
    }

    async fn prepare_journal(&self) {
        for (kind, payload) in [
            (
                "log_meta",
                r#"{"kaji_version":"test","schema_version":2,"idgen_seed":"seed"}"#,
            ),
            ("turn_start", "{}"),
            ("turn_end", "{}"),
        ] {
            self.sessions
                .append_event(&self.session.id, 1, kind, payload)
                .await
                .unwrap();
        }
    }

    async fn replay(&self) -> ReplaySource {
        let cursor = EventCursor::load(&self.sessions, &self.session.id)
            .await
            .unwrap();
        let position = Arc::new(ReplayPosition::default());
        position.begin_turn(1);
        ReplaySource::new(Arc::new(cursor), position)
    }
}

#[tokio::test]
async fn denials_beat_session_grants_persisted_grants_and_readonly_annotations() {
    let fixture = Fixture::new().await;
    for mode in [KajiMode::Approve, KajiMode::SmartApprove] {
        for path in [
            PathBuf::from("./secret"),
            fixture.session.working_dir.join("secret"),
        ] {
            let request = fixture.request("denied", path);
            assert_eq!(
                fixture.inspect(&fixture.session.id, request, mode).await,
                InspectionAction::Deny
            );
        }
        assert_eq!(
            fixture
                .inspect(
                    &fixture.session.id,
                    fixture.request("allowed", "other"),
                    mode
                )
                .await,
            InspectionAction::Allow
        );
        assert_eq!(
            fixture
                .inspect("missing-session", fixture.request("missing", "other"), mode)
                .await,
            InspectionAction::Deny
        );
    }
}

#[tokio::test]
async fn auto_mode_honours_path_and_whole_tool_denials() {
    let fixture = Fixture::new().await;
    fixture
        .permissions
        .update_user_permission("shell", PermissionLevel::NeverAllow);
    for path in [
        PathBuf::from("secret"),
        PathBuf::from("./sub/../secret"),
        fixture.session.working_dir.join("secret"),
    ] {
        assert_eq!(
            fixture
                .inspect(
                    &fixture.session.id,
                    fixture.request("auto", path),
                    KajiMode::Auto
                )
                .await,
            InspectionAction::Deny
        );
    }
    assert_eq!(
        fixture
            .inspect(
                &fixture.session.id,
                fixture.request("other", "other"),
                KajiMode::Auto
            )
            .await,
        InspectionAction::Allow
    );
    let shell = ToolRequest {
        id: "shell".into(),
        tool_call: Ok(
            CallToolRequestParams::new("shell").with_arguments(object!({ "command": "echo hi" }))
        ),
        metadata: None,
        tool_meta: None,
    };
    assert_eq!(
        fixture
            .inspect(&fixture.session.id, shell, KajiMode::Auto)
            .await,
        InspectionAction::Deny
    );
}

#[cfg(unix)]
#[tokio::test]
async fn recorded_verdicts_survive_changed_symlinks_and_permissions() {
    let fixture = Fixture::new().await;
    fixture.prepare_journal().await;
    let link = fixture.session.working_dir.join("alias");
    std::os::unix::fs::symlink("secret", &link).unwrap();
    let requests = vec![
        fixture.request("blocked", "alias"),
        fixture.request("allowed", "other"),
    ];
    let recorder = TurnRecorder::new(fixture.sessions.clone(), fixture.session.id.clone(), 1);
    let recorded = fixture
        .manager
        .inspect_tools_for_turn(
            &fixture.session.id,
            &requests,
            &[],
            KajiMode::Approve,
            InspectionContext {
                recorder: Some(&recorder),
                replay: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(recorded[0].action, InspectionAction::Deny);
    assert_eq!(recorded[1].action, InspectionAction::Allow);
    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink("other", &link).unwrap();
    fixture
        .permissions
        .update_user_permission("write", PermissionLevel::NeverAllow);
    let replay = fixture.replay().await;
    for _ in 0..2 {
        let results = fixture
            .manager
            .inspect_tools_for_turn(
                "unavailable-session",
                &requests,
                &[],
                KajiMode::Approve,
                InspectionContext {
                    recorder: None,
                    replay: Some(&replay),
                },
            )
            .await
            .unwrap();
        assert_eq!(
            serde_json::to_value(&recorded).unwrap(),
            serde_json::to_value(&results).unwrap()
        );
    }
}

#[tokio::test]
async fn historical_path_inspections_are_refused_without_live_fallback() {
    let fixture = Fixture::new().await;
    fixture.prepare_journal().await;
    let replay = fixture.replay().await;
    let error = fixture
        .manager
        .inspect_tools_for_turn(
            &fixture.session.id,
            &[fixture.request("absent", "secret")],
            &[],
            KajiMode::Approve,
            InspectionContext {
                recorder: None,
                replay: Some(&replay),
            },
        )
        .await
        .unwrap_err();
    assert!(error
        .to_string()
        .contains("missing tool inspection for request absent"));
}

#[tokio::test]
async fn auto_mode_verdicts_are_recorded_and_replayed() {
    let fixture = Fixture::new().await;
    fixture.prepare_journal().await;
    fixture
        .permissions
        .update_user_permission("shell", PermissionLevel::NeverAllow);
    let shell = ToolRequest {
        id: "auto-shell".into(),
        tool_call: Ok(
            CallToolRequestParams::new("shell").with_arguments(object!({ "command": "true" }))
        ),
        metadata: None,
        tool_meta: None,
    };
    let requests = vec![
        fixture.request("auto-write", "secret"),
        fixture.request("auto-other", "other"),
        shell,
    ];
    let recorder = TurnRecorder::new(fixture.sessions.clone(), fixture.session.id.clone(), 1);
    let recorded = fixture
        .manager
        .inspect_tools_for_turn(
            &fixture.session.id,
            &requests,
            &[],
            KajiMode::Auto,
            InspectionContext {
                recorder: Some(&recorder),
                replay: None,
            },
        )
        .await
        .unwrap();
    let actions: Vec<_> = recorded.iter().map(|result| &result.action).collect();
    assert_eq!(
        actions,
        [
            &InspectionAction::Deny,
            &InspectionAction::Allow,
            &InspectionAction::Deny
        ]
    );
    fixture
        .permissions
        .update_user_permission("shell", PermissionLevel::AlwaysAllow);
    fixture
        .permissions
        .update_user_permission("write", PermissionLevel::NeverAllow);
    let replay = fixture.replay().await;
    let replayed = fixture
        .manager
        .inspect_tools_for_turn(
            "unavailable-session",
            &requests,
            &[],
            KajiMode::Auto,
            InspectionContext {
                recorder: None,
                replay: Some(&replay),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_value(&recorded).unwrap(),
        serde_json::to_value(&replayed).unwrap()
    );
}

/// Turns without inspection snapshots predate never_allow in Auto mode, when
/// that mode allowed every call: replay keeps that verdict instead of consulting
/// today's permission.yaml and file system.
#[tokio::test]
async fn historical_auto_turns_replay_the_allow_they_were_recorded_with() {
    let fixture = Fixture::new().await;
    fixture.prepare_journal().await;
    fixture
        .permissions
        .update_user_permission("shell", PermissionLevel::NeverAllow);
    let requests = vec![
        fixture.request("historical-write", "secret"),
        ToolRequest {
            id: "historical-shell".into(),
            tool_call: Ok(
                CallToolRequestParams::new("shell").with_arguments(object!({ "command": "true" }))
            ),
            metadata: None,
            tool_meta: None,
        },
    ];
    let replay = fixture.replay().await;
    let results = fixture
        .manager
        .inspect_tools_for_turn(
            &fixture.session.id,
            &requests,
            &[],
            KajiMode::Auto,
            InspectionContext {
                recorder: None,
                replay: Some(&replay),
            },
        )
        .await
        .unwrap();
    assert_eq!(results.len(), 2);
    for result in results {
        assert_eq!(
            result.action,
            InspectionAction::Allow,
            "{}",
            result.tool_request_id
        );
    }
}

#[tokio::test]
async fn malformed_or_duplicate_inspections_are_rejected() {
    for payloads in [
        vec!["{"],
        vec![r#"{"call_idx":0,"request_id":"a","results":null}"#],
        vec![
            r#"{"call_idx":0,"request_id":"a","results":[]}"#,
            r#"{"call_idx":0,"request_id":"a","results":[]}"#,
        ],
    ] {
        let fixture = Fixture::new().await;
        fixture.prepare_journal().await;
        for payload in payloads {
            fixture
                .sessions
                .append_event(&fixture.session.id, 1, "tool_inspection", payload)
                .await
                .unwrap();
        }
        assert!(EventCursor::load(&fixture.sessions, &fixture.session.id)
            .await
            .is_err());
    }
}

#[tokio::test]
async fn repeated_request_ids_are_addressed_by_model_call() {
    let fixture = Fixture::new().await;
    fixture.prepare_journal().await;
    let recorder = Arc::new(TurnRecorder::new(
        fixture.sessions.clone(),
        fixture.session.id.clone(),
        1,
    ));
    let requests = [fixture.request("repeated", "secret")];
    for expected in [InspectionAction::Deny, InspectionAction::Allow] {
        kaji::replay::record::next_llm_call(Some(&recorder));
        let results = fixture
            .manager
            .inspect_tools_for_turn(
                &fixture.session.id,
                &requests,
                &[],
                KajiMode::Approve,
                InspectionContext {
                    recorder: Some(&recorder),
                    replay: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(results[0].action, expected);
        fixture
            .permissions
            .update_user_permission("write(secret)", PermissionLevel::AlwaysAllow);
    }
    let cursor = EventCursor::load(&fixture.sessions, &fixture.session.id)
        .await
        .unwrap();
    assert_eq!(
        cursor.tool_inspections[&(1, 0, "repeated".into())][0].action,
        InspectionAction::Deny
    );
    assert_eq!(
        cursor.tool_inspections[&(1, 1, "repeated".into())][0].action,
        InspectionAction::Allow
    );
}

#[tokio::test]
async fn a_new_turn_snapshot_does_not_disable_historical_non_path_replay() {
    let fixture = Fixture::new().await;
    fixture.prepare_journal().await;
    for kind in ["turn_start", "turn_end"] {
        fixture
            .sessions
            .append_event(&fixture.session.id, 2, kind, "{}")
            .await
            .unwrap();
    }
    TurnRecorder::new(fixture.sessions.clone(), fixture.session.id.clone(), 2)
        .record_tool_inspection("new-turn-request", &[])
        .await;
    fixture.permissions.add_grant("shell", None);
    let request = ToolRequest {
        id: "historical-shell".into(),
        tool_call: Ok(
            CallToolRequestParams::new("shell").with_arguments(object!({ "command": "true" }))
        ),
        metadata: None,
        tool_meta: None,
    };
    let replay = fixture.replay().await;
    let results = fixture
        .manager
        .inspect_tools_for_turn(
            &fixture.session.id,
            &[request],
            &[],
            KajiMode::Approve,
            InspectionContext {
                recorder: None,
                replay: Some(&replay),
            },
        )
        .await
        .unwrap();
    assert_eq!(results[0].action, InspectionAction::Allow);
}

struct ToolCallProvider {
    calls: std::sync::atomic::AtomicUsize,
    name: String,
    arguments: rmcp::model::JsonObject,
}

#[async_trait::async_trait]
impl kaji::providers::base::Provider for ToolCallProvider {
    fn get_name(&self) -> &str {
        "path-permission-fixture"
    }

    async fn stream(
        &self,
        _model: &kaji_providers::model::ModelConfig,
        _system: &str,
        _messages: &[kaji::conversation::message::Message],
        _tools: &[Tool],
    ) -> Result<kaji::providers::base::MessageStream, kaji_providers::errors::ProviderError> {
        use kaji::conversation::message::Message;
        let message = if self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            Message::assistant().with_tool_request(
                "blocked-write",
                Ok(CallToolRequestParams::new(self.name.clone())
                    .with_arguments(self.arguments.clone())),
            )
        } else {
            Message::assistant().with_text("done")
        };
        Ok(kaji::providers::base::stream_from_single_message(
            message,
            kaji_providers::conversation::token_usage::ProviderUsage::new(
                "fixture".into(),
                Default::default(),
            ),
        ))
    }
}

async fn run_agent(
    fixture: &Fixture,
    mode: KajiMode,
    name: &str,
    arguments: rmcp::model::JsonObject,
) {
    use futures::StreamExt;
    use kaji::agents::{Agent, AgentConfig, ExtensionConfig, KajiPlatform, SessionConfig};
    let mut config = AgentConfig::new(
        fixture.sessions.clone(),
        fixture.permissions.clone(),
        None,
        mode,
        true,
        KajiPlatform::KajiCli,
    );
    config.use_login_shell_path = Some(false);
    let agent = Agent::with_config(config);
    agent
        .update_provider(
            Arc::new(ToolCallProvider {
                calls: std::sync::atomic::AtomicUsize::new(0),
                name: name.to_string(),
                arguments,
            }),
            kaji_providers::model::ModelConfig::new("fixture"),
            &fixture.session.id,
        )
        .await
        .unwrap();
    agent
        .add_extension(
            ExtensionConfig::Platform {
                name: "developer".into(),
                description: String::new(),
                display_name: None,
                bundled: None,
                available_tools: Vec::new(),
            },
            &fixture.session.id,
        )
        .await
        .unwrap();
    let stream = agent
        .reply(
            kaji::conversation::message::Message::user().with_text("permission fixture"),
            SessionConfig {
                id: fixture.session.id.clone(),
                schedule_id: None,
                max_turns: Some(3),
                retry_config: None,
            },
            None,
        )
        .await
        .unwrap();
    tokio::pin!(stream);
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while let Some(event) = stream.next().await {
            event.unwrap();
        }
    })
    .await
    .expect("a denied call must finish without asking for approval");
}

fn recorded_permission_actions(
    events: &[kaji::session::session_manager::SessionEvent],
) -> Vec<String> {
    events
        .iter()
        .filter(|event| event.kind == "tool_inspection")
        .flat_map(|event| {
            let payload: serde_json::Value = serde_json::from_str(&event.payload_json).unwrap();
            payload["results"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|result| result["inspector_name"] == "permission")
                .map(|result| result["action"].to_string())
                .collect::<Vec<_>>()
        })
        .collect()
}

async fn assert_engine_denies(engine: Option<&str>, mode: KajiMode) {
    let memory = TempDir::new().unwrap();
    let _guard = env_lock::lock_env([
        ("KAJI_STATE_MACHINE", engine),
        ("KAJI_MEMORY_DIR", Some(memory.path().to_str().unwrap())),
    ]);
    let fixture = Fixture::new().await;
    let protected = fixture.session.working_dir.join("secret");
    std::fs::write(&protected, "original").unwrap();
    #[cfg(unix)]
    let requested = {
        let link = fixture.session.working_dir.join("alias");
        std::os::unix::fs::symlink("secret", &link).unwrap();
        link
    };
    #[cfg(not(unix))]
    let requested = protected.clone();
    run_agent(
        &fixture,
        mode,
        "write",
        object!({ "path": requested.to_str().unwrap(), "content": "replacement" }),
    )
    .await;
    assert_eq!(std::fs::read_to_string(&protected).unwrap(), "original");
    let events = fixture
        .sessions
        .session_events(&fixture.session.id)
        .await
        .unwrap();
    let inspections: Vec<_> = events
        .iter()
        .filter(|event| event.kind == "tool_inspection")
        .collect();
    assert_eq!(inspections.len(), 1, "engine {engine:?} mode {mode:?}");
    let payload: serde_json::Value = serde_json::from_str(&inspections[0].payload_json).unwrap();
    assert_eq!(payload["request_id"], "blocked-write");
    assert!(payload["results"]
        .as_array()
        .unwrap()
        .iter()
        .any(|result| result["inspector_name"] == "permission" && result["action"] == "Deny"));
}

const SHELL_ALIASES: [&str; 6] = [
    "shell",
    "developer__shell",
    "Developer__shell",
    "functions.shell",
    "functions:shell",
    " shell",
];
const WRITE_ALIASES: [&str; 4] = [
    "write",
    "developer__write",
    "functions.write",
    "functions:write",
];

/// The legacy loop dispatches every alias the extension manager resolves; the state
/// machine only runs listed names, answering any other spelling as an unknown tool
/// before any inspector or approval sees it.
fn engine_dispatches(engine: Option<&str>, alias: &str, listed: &str) -> bool {
    engine.is_none() || alias == listed
}

/// Every spelling a loop dispatches must hit the same denial, or a model escapes a
/// never_allow rule by renaming the call.
async fn assert_engine_denies_every_dispatched_alias(engine: Option<&str>) {
    let memory = TempDir::new().unwrap();
    let _guard = env_lock::lock_env([
        ("KAJI_STATE_MACHINE", engine),
        ("KAJI_MEMORY_DIR", Some(memory.path().to_str().unwrap())),
    ]);
    let shell_call = |fixture: &Fixture| {
        let marker = fixture.session.working_dir.join("marker");
        let command = object!({ "command": format!("printf ran > '{}'", marker.display()) });
        (marker, command)
    };
    for alias in SHELL_ALIASES {
        let dispatched = engine_dispatches(engine, alias, "shell");
        let fixture = Fixture::new().await;
        let (marker, command) = shell_call(&fixture);
        run_agent(&fixture, KajiMode::Auto, alias, command).await;
        assert_eq!(marker.exists(), dispatched, "{engine:?} control {alias:?}");
        for (rule, mode) in [
            ("shell", KajiMode::Auto),
            ("developer__shell", KajiMode::Auto),
            ("functions.shell", KajiMode::Auto),
            ("shell", KajiMode::Approve),
        ] {
            let fixture = Fixture::new().await;
            fixture
                .permissions
                .update_user_permission(rule, PermissionLevel::NeverAllow);
            let (marker, command) = shell_call(&fixture);
            run_agent(&fixture, mode, alias, command).await;
            assert!(
                !marker.exists(),
                "{engine:?} {mode:?}: rule {rule:?} must deny {alias:?}"
            );
            let events = fixture
                .sessions
                .session_events(&fixture.session.id)
                .await
                .unwrap();
            let expected: &[&str] = if dispatched { &["\"Deny\""] } else { &[] };
            assert_eq!(
                recorded_permission_actions(&events),
                expected,
                "{engine:?} {mode:?}: rule {rule:?}, alias {alias:?}"
            );
        }
    }
    for alias in WRITE_ALIASES {
        let dispatched = engine_dispatches(engine, alias, "write");
        let fixture = Fixture::new().await;
        let target = fixture.session.working_dir.join("other");
        run_agent(
            &fixture,
            KajiMode::Auto,
            alias,
            object!({ "path": target.to_str().unwrap(), "content": "written" }),
        )
        .await;
        assert_eq!(target.exists(), dispatched, "{engine:?} control {alias:?}");
        for mode in [KajiMode::Auto, KajiMode::Approve] {
            let fixture = Fixture::new().await;
            let protected = fixture.session.working_dir.join("secret");
            std::fs::write(&protected, "original").unwrap();
            run_agent(
                &fixture,
                mode,
                alias,
                object!({ "path": "secret", "content": "replacement" }),
            )
            .await;
            assert_eq!(
                std::fs::read_to_string(&protected).unwrap(),
                "original",
                "{engine:?} {mode:?}: write(secret) must deny {alias:?}"
            );
        }
    }
}

#[tokio::test]
async fn the_shared_inspector_denies_aliases_in_every_mode() {
    let fixture = Fixture::new().await;
    fixture
        .permissions
        .update_user_permission("functions.shell", PermissionLevel::NeverAllow);
    let request = |name: &str, arguments: rmcp::model::JsonObject| ToolRequest {
        id: name.into(),
        tool_call: Ok(CallToolRequestParams::new(name.to_string()).with_arguments(arguments)),
        metadata: None,
        tool_meta: None,
    };
    for mode in [KajiMode::Auto, KajiMode::Approve, KajiMode::SmartApprove] {
        for alias in SHELL_ALIASES {
            let call = request(alias, object!({ "command": "echo hi" }));
            assert_eq!(
                fixture.inspect(&fixture.session.id, call, mode).await,
                InspectionAction::Deny,
                "{mode:?} {alias:?}"
            );
        }
        for alias in WRITE_ALIASES {
            let call = request(alias, object!({ "path": "secret", "content": "x" }));
            assert_eq!(
                fixture.inspect(&fixture.session.id, call, mode).await,
                InspectionAction::Deny,
                "{mode:?} {alias:?}"
            );
        }
    }
}

#[tokio::test]
async fn legacy_engine_denies_every_dispatched_alias() {
    assert_engine_denies_every_dispatched_alias(None).await;
}

#[tokio::test]
async fn state_machine_denies_every_dispatched_alias() {
    assert_engine_denies_every_dispatched_alias(Some("1")).await;
}

#[tokio::test]
async fn legacy_engine_denies_aliases_and_records_the_verdict() {
    assert_engine_denies(None, KajiMode::Approve).await;
}

#[tokio::test]
async fn state_machine_denies_aliases_and_records_the_verdict() {
    assert_engine_denies(Some("1"), KajiMode::Approve).await;
}

#[tokio::test]
async fn legacy_engine_denies_aliases_in_auto_mode() {
    assert_engine_denies(None, KajiMode::Auto).await;
}

#[tokio::test]
async fn state_machine_denies_aliases_in_auto_mode() {
    assert_engine_denies(Some("1"), KajiMode::Auto).await;
}

async fn assert_engine_denies_unevaluable_argument_rules(engine: Option<&str>) {
    let memory = TempDir::new().unwrap();
    let _guard = env_lock::lock_env([
        ("KAJI_STATE_MACHINE", engine),
        ("KAJI_MEMORY_DIR", Some(memory.path().to_str().unwrap())),
    ]);
    for mode in [KajiMode::Auto, KajiMode::Approve] {
        let fixture = Fixture::new().await;
        fixture
            .permissions
            .update_user_permission("tree(secrets)", PermissionLevel::NeverAllow);
        run_agent(&fixture, mode, "tree", object!({ "path": "." })).await;
        let events = fixture
            .sessions
            .session_events(&fixture.session.id)
            .await
            .unwrap();
        assert_eq!(
            recorded_permission_actions(&events),
            ["\"Deny\""],
            "{engine:?} {mode:?}"
        );
    }
}

#[tokio::test]
async fn legacy_engine_denies_unevaluable_argument_rules() {
    assert_engine_denies_unevaluable_argument_rules(None).await;
}

#[tokio::test]
async fn state_machine_denies_unevaluable_argument_rules() {
    assert_engine_denies_unevaluable_argument_rules(Some("1")).await;
}

async fn assert_engine_denies_other_spellings(engine: Option<&str>) {
    let memory = TempDir::new().unwrap();
    let _guard = env_lock::lock_env([
        ("KAJI_STATE_MACHINE", engine),
        ("KAJI_MEMORY_DIR", Some(memory.path().to_str().unwrap())),
    ]);
    for mode in [KajiMode::Auto, KajiMode::Approve] {
        let fixture = Fixture::new().await;
        let protected = fixture.session.working_dir.join("secret");
        std::fs::write(&protected, "original").unwrap();
        if !fixture.session.working_dir.join("SECRET").exists() {
            return;
        }
        run_agent(
            &fixture,
            mode,
            "write",
            object!({ "path": "SECRET", "content": "replacement" }),
        )
        .await;
        assert_eq!(
            std::fs::read_to_string(&protected).unwrap(),
            "original",
            "{engine:?} {mode:?}"
        );
    }
}

#[tokio::test]
async fn legacy_engine_denies_other_spellings_of_an_existing_file() {
    assert_engine_denies_other_spellings(None).await;
}

#[tokio::test]
async fn state_machine_denies_other_spellings_of_an_existing_file() {
    assert_engine_denies_other_spellings(Some("1")).await;
}

fn read_denied(rules: &[GrantRule], call: &Path, cwd: &Path) -> bool {
    call_denied_by_any(
        rules,
        "read",
        Some(&object!({ "path": call.to_str().unwrap() })),
        Some(cwd),
    )
}

/// The read tool shows a file's content: every path rule that keeps the file
/// from `write`, `edit` or `read`, and every `shell` rule that would refuse
/// `cat` of it, refuses the read too, whatever the spelling or link used.
#[cfg(unix)]
#[test]
fn reads_are_refused_by_the_rules_of_the_editor_and_the_shell() {
    use std::os::unix::fs::symlink;
    let root = TempDir::new().unwrap();
    std::fs::create_dir(root.path().join("real")).unwrap();
    std::fs::write(root.path().join("real/secret.env"), "TOKEN=x").unwrap();
    symlink("real/secret.env", root.path().join("file-link")).unwrap();
    symlink("real", root.path().join("dir-link")).unwrap();

    for tool in [
        "read",
        "developer__read",
        "write",
        "developer__write",
        "edit",
        "developer__edit",
    ] {
        let rules = [GrantRule::new(tool, Some(Spec::exact("real/secret.env")))];
        for spelling in [
            "real/secret.env",
            "./real/secret.env",
            "real/../real/secret.env",
            "file-link",
            "dir-link/secret.env",
        ] {
            assert!(
                read_denied(&rules, Path::new(spelling), root.path()),
                "{tool} rule, read of {spelling}"
            );
            assert!(
                call_denied_by_any(
                    &rules,
                    "developer__read",
                    Some(&object!({ "path": spelling })),
                    Some(root.path())
                ),
                "{tool} rule, developer__read of {spelling}"
            );
        }
        assert!(
            read_denied(&rules, &root.path().join("real/secret.env"), root.path()),
            "{tool} rule, absolute read"
        );
        assert_eq!(
            read_denied(&rules, Path::new("real/other.txt"), root.path()),
            tool.ends_with("read"),
            "a read rule bars the whole tool; an editor rule bars only its file"
        );
    }

    for rule in ["cat real/secret.env", "cat *"] {
        let rules = [GrantRule::parse(&format!("shell({rule})"))];
        assert!(
            read_denied(&rules, Path::new("real/secret.env"), root.path()),
            "shell({rule})"
        );
    }
    let unrelated = [GrantRule::parse("shell(rm *)")];
    assert!(!read_denied(
        &unrelated,
        Path::new("real/secret.env"),
        root.path()
    ));
}

#[test]
fn a_tool_wide_denial_of_the_editor_does_not_bar_reading() {
    let root = TempDir::new().unwrap();
    for tool in ["write", "edit", "shell"] {
        assert!(!read_denied(
            &[GrantRule::new(tool, None)],
            Path::new("notes.md"),
            root.path()
        ));
    }
    assert!(read_denied(
        &[GrantRule::new("read", None)],
        Path::new("notes.md"),
        root.path()
    ));
}

impl Fixture {
    fn read_request(&self, id: &str, path: impl AsRef<Path>) -> ToolRequest {
        ToolRequest {
            id: id.into(),
            tool_call: Ok(CallToolRequestParams::new("read")
                .with_arguments(object!({ "path": path.as_ref().to_str().unwrap() }))),
            metadata: None,
            tool_meta: None,
        }
    }
}

/// `write(secret)` keeps `secret` from the read tool in every mode, Auto and
/// SmartApprove included, while a read of another file of the working
/// directory needs no approval in SmartApprove and still needs one in Approve.
#[tokio::test]
async fn a_write_denial_bars_the_read_tool_in_every_mode() {
    let fixture = Fixture::new().await;
    std::fs::write(fixture.session.working_dir.join("other"), "fine").unwrap();
    for mode in [KajiMode::Auto, KajiMode::Approve, KajiMode::SmartApprove] {
        for path in [
            PathBuf::from("./secret"),
            fixture.session.working_dir.join("secret"),
        ] {
            assert_eq!(
                fixture
                    .inspect(&fixture.session.id, fixture.read_request("r", path), mode)
                    .await,
                InspectionAction::Deny,
                "{mode:?}"
            );
        }
    }
    assert_eq!(
        fixture
            .inspect(
                &fixture.session.id,
                fixture.read_request("ok", "other"),
                KajiMode::SmartApprove
            )
            .await,
        InspectionAction::Allow
    );
    assert_eq!(
        fixture
            .inspect(
                &fixture.session.id,
                fixture.read_request("ok", "other"),
                KajiMode::Approve
            )
            .await,
        InspectionAction::RequireApproval(None)
    );
}
