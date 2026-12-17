#![cfg(feature = "tui")]

kaji_test_support::isolated_home!();

use kaji::agents::{AgentEvent, DECLINED_RESPONSE, INTERRUPTED_RESPONSE};
use kaji::conversation::message::Message;
use kaji::conversation::Conversation;
use kaji_cli::tui::app::{forge_thread, App};
use rmcp::model::{CallToolRequestParams, CallToolResult, ContentBlock};

fn line_after(result: CallToolResult) -> String {
    let mut app = App::new(None);
    app.apply_agent_event(&AgentEvent::Message(
        Message::assistant().with_tool_request("t1", Ok(CallToolRequestParams::new("shell"))),
    ));
    app.apply_agent_event(&AgentEvent::Message(
        Message::user().with_tool_response("t1", Ok(result)),
    ));
    app.chat
        .iter()
        .map(|line| line.text.clone())
        .find(|text| text.contains("shell"))
        .unwrap()
}

fn forge_line_after(result: CallToolResult) -> String {
    let conversation = Conversation::new_unvalidated(vec![
        Message::assistant().with_tool_request("t1", Ok(CallToolRequestParams::new("shell"))),
        Message::user().with_tool_response("t1", Ok(result)),
    ]);
    forge_thread("blade", &conversation, 0).lines.remove(0)
}

fn declined() -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(DECLINED_RESPONSE)])
}

fn interrupted() -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(format!(
        "partial output\n\n{INTERRUPTED_RESPONSE}"
    ))])
}

#[test]
fn a_denied_tool_is_not_shown_as_successful() {
    for line in [line_after(declined()), forge_line_after(declined())] {
        assert!(!line.contains('✓'), "{line}");
        assert!(line.contains("denied"), "{line}");
    }
}

#[test]
fn an_interrupted_tool_is_not_shown_as_successful() {
    for line in [line_after(interrupted()), forge_line_after(interrupted())] {
        assert!(!line.contains('✓'), "{line}");
        assert!(line.contains("interrupted"), "{line}");
        assert!(!line.contains("denied"), "{line}");
    }
}

#[test]
fn a_completed_tool_keeps_its_checkmark() {
    let ok = || CallToolResult::success(vec![ContentBlock::text("done")]);
    for line in [line_after(ok()), forge_line_after(ok())] {
        assert!(line.starts_with('✓'), "{line}");
    }
}

#[test]
fn a_tool_returning_an_error_is_not_shown_as_successful() {
    let failed = || {
        CallToolResult::error(vec![ContentBlock::text(
            "No match found for the specified text.",
        )])
    };
    for line in [line_after(failed()), forge_line_after(failed())] {
        assert!(!line.contains('✓'), "{line}");
        assert!(line.contains('✗'), "{line}");
        assert!(
            !line.contains("denied") && !line.contains("interrupted"),
            "{line}"
        );
    }
}

#[test]
fn time_spent_waiting_for_approval_is_not_counted_as_tool_time() {
    let mut app = App::new(None);
    app.apply_agent_event(&AgentEvent::Message(
        Message::assistant().with_tool_request("t1", Ok(CallToolRequestParams::new("shell"))),
    ));
    app.apply_agent_event(&AgentEvent::Message(
        Message::assistant().with_action_required(
            "t1".to_string(),
            "shell".to_string(),
            Default::default(),
            None,
        ),
    ));
    std::thread::sleep(std::time::Duration::from_millis(1200));
    assert!(
        app.running_tool().is_none(),
        "the tool waits for the user, it is not running"
    );
    assert!(app.take_tool_approval().is_some());
    app.apply_agent_event(&AgentEvent::Message(Message::user().with_tool_response(
        "t1",
        Ok(CallToolResult::success(vec![ContentBlock::text("done")])),
    )));
    let line = app
        .chat
        .iter()
        .map(|line| line.text.clone())
        .find(|text| text.contains("shell"))
        .unwrap();
    assert_eq!(line, "✓ shell (0.0s)");
}

/// A batch of two calls: the first is approved, then the second dialog stays
/// open. Neither the line of the first call nor the status bar counts that
/// wait as the first call's running time.
#[test]
fn a_queued_call_does_not_count_the_next_dialog_as_its_time() {
    let mut app = App::new(None);
    app.apply_agent_event(&AgentEvent::Message(
        Message::assistant()
            .with_tool_request("t1", Ok(CallToolRequestParams::new("analyze")))
            .with_tool_request("t2", Ok(CallToolRequestParams::new("shell"))),
    ));
    let ask = |app: &mut App, id: &str, tool: &str| {
        app.apply_agent_event(&AgentEvent::Message(
            Message::assistant().with_action_required(
                id.to_string(),
                tool.to_string(),
                Default::default(),
                None,
            ),
        ));
    };
    ask(&mut app, "t1", "analyze");
    assert_eq!(
        app.take_tool_approval().map(|r| r.id),
        Some("t1".to_string())
    );
    ask(&mut app, "t2", "shell");
    std::thread::sleep(std::time::Duration::from_millis(1200));
    assert!(
        app.running_tool().is_none(),
        "while a dialog is open the status bar shows no tool time"
    );
    assert_eq!(
        app.take_tool_approval().map(|r| r.id),
        Some("t2".to_string())
    );
    app.apply_agent_event(&AgentEvent::Message(Message::user().with_tool_response(
        "t1",
        Ok(CallToolResult::success(vec![ContentBlock::text("done")])),
    )));
    let line = app
        .chat
        .iter()
        .map(|line| line.text.clone())
        .find(|text| text.contains("analyze"))
        .unwrap();
    assert_eq!(line, "✓ analyze (0.0s)");
}

fn sandbox_refusal() -> rmcp::model::ErrorData {
    rmcp::model::ErrorData::new(
        rmcp::model::ErrorCode::INVALID_REQUEST,
        "Refused by the shell sandbox (workspace): /tmp/x is outside the workspace /w. \
         To turn the shell sandbox off, start kaji with KAJI_SHELL_SANDBOX=off.",
        None,
    )
}

#[test]
fn a_call_refused_by_the_sandbox_says_so_in_the_transcript_and_mission_control() {
    let mut app = App::new(None);
    app.apply_agent_event(&AgentEvent::Message(
        Message::assistant().with_tool_request("t1", Ok(CallToolRequestParams::new("write"))),
    ));
    assert!(app.running_tool().is_some());
    app.apply_agent_event(&AgentEvent::Message(
        Message::user().with_tool_response("t1", Err(sandbox_refusal())),
    ));
    assert!(
        app.running_tool().is_none(),
        "a refused call no longer shows as running in the status bar"
    );
    let transcript = app
        .chat
        .iter()
        .map(|line| line.text.clone())
        .find(|text| text.contains("write"))
        .unwrap();

    let conversation = Conversation::new_unvalidated(vec![
        Message::assistant().with_tool_request("t1", Ok(CallToolRequestParams::new("write"))),
        Message::user().with_tool_response("t1", Err(sandbox_refusal())),
    ]);
    let thread = forge_thread("blade", &conversation, 0);
    assert!(thread.tool.is_none(), "{thread:?}");

    for line in [transcript, thread.lines[0].clone()] {
        assert!(line.starts_with('✗'), "{line}");
        assert!(line.contains("refused by the shell sandbox"), "{line}");
        assert!(!line.contains("denied"), "{line}");
    }
}

#[test]
fn a_failure_that_is_not_a_refusal_is_not_called_one() {
    let failed = rmcp::model::ErrorData::new(
        rmcp::model::ErrorCode::INTERNAL_ERROR,
        "Tool 'write' is not available",
        None,
    );
    let mut app = App::new(None);
    app.apply_agent_event(&AgentEvent::Message(
        Message::assistant().with_tool_request("t1", Ok(CallToolRequestParams::new("write"))),
    ));
    app.apply_agent_event(&AgentEvent::Message(
        Message::user().with_tool_response("t1", Err(failed)),
    ));
    let line = app
        .chat
        .iter()
        .map(|line| line.text.clone())
        .find(|text| text.contains("write"))
        .unwrap();
    assert!(line.starts_with('✗'), "{line}");
    assert!(!line.contains("refused"), "{line}");
}

/// A shell call on a machine where the workspace sandbox cannot start reads
/// as refused for that reason, whether it was refused up front or by the
/// shell itself; it used to read as a bare failure.
#[test]
fn a_shell_call_the_sandbox_cannot_run_says_why_in_the_transcript() {
    use kaji::agents::platform_extensions::developer::sandbox::SandboxUnavailable;
    let unavailable = SandboxUnavailable {
        cause: "bwrap: setting up uid map: Permission denied".to_string(),
        apparmor_restricts_user_namespaces: true,
    }
    .to_string();
    for result in [
        Ok(CallToolResult::error(vec![ContentBlock::text(unavailable)])),
        Err(rmcp::model::ErrorData::new(
            rmcp::model::ErrorCode::INVALID_REQUEST,
            "Refused by the shell sandbox (workspace): the shell sandbox cannot start on this machine, so no shell command runs here.",
            None,
        )),
    ] {
        let mut app = App::new(None);
        app.apply_agent_event(&AgentEvent::Message(
            Message::assistant().with_tool_request("t1", Ok(CallToolRequestParams::new("shell"))),
        ));
        app.apply_agent_event(&AgentEvent::Message(
            Message::user().with_tool_response("t1", result),
        ));
        let lines: Vec<String> = app.chat.iter().map(|line| line.text.clone()).collect();
        assert!(
            lines.contains(
                &"✗ shell (refused: the shell sandbox cannot start on this machine)".to_string()
            ),
            "{lines:?}"
        );
        assert!(!lines.iter().any(|line| line.contains("allowed")), "{lines:?}");
    }
}

#[test]
fn a_call_blocked_by_a_permission_rule_names_the_rule_not_a_denial() {
    use kaji::permission::policy_refusal::{PolicyRefusal, RuleKind};
    let blocked = || {
        CallToolResult::error(vec![ContentBlock::text(
            PolicyRefusal {
                kind: RuleKind::NeverAllow,
                pattern: Some("shell(git commit *)".to_string()),
            }
            .model_text(),
        )])
    };
    let line = line_after(blocked());
    assert!(!line.contains('✓'), "{line}");
    assert!(line.contains("permission rule"), "{line}");
    assert!(line.contains("never_allow `shell(git commit *)`"), "{line}");
    let line = forge_line_after(blocked());
    assert!(line.contains("blocked by a permission rule"), "{line}");
}

#[test]
fn a_call_to_a_tool_that_does_not_exist_says_unknown_tool() {
    let legacy = kaji::agents::extension_manager::unknown_tool_error("shell", &["calculator__add"]);
    let mut app = App::new(None);
    app.apply_agent_event(&AgentEvent::Message(
        Message::assistant().with_tool_request("t1", Ok(CallToolRequestParams::new("shell"))),
    ));
    app.apply_agent_event(&AgentEvent::Message(
        Message::user().with_tool_response("t1", Err(legacy)),
    ));
    let line = app
        .chat
        .iter()
        .map(|line| line.text.clone())
        .find(|text| text.contains("shell"))
        .unwrap();
    assert!(line.contains("unknown tool"), "{line}");

    let machine = CallToolResult::error(vec![ContentBlock::text("Tool 'shell' is not available.")]);
    let line = line_after(machine.clone());
    assert!(line.contains("unknown tool"), "{line}");
    let line = forge_line_after(machine);
    assert!(line.contains("unknown tool"), "{line}");
}
