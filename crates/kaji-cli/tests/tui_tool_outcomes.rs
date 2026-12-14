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
