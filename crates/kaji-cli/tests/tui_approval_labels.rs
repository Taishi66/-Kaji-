#![cfg(feature = "tui")]

use kaji_cli::tui::app::ToolApprovalRequest;
use rmcp::object;

#[test]
fn a_whole_tool_grant_is_labelled_in_english() {
    let request = ToolApprovalRequest {
        id: "t1".into(),
        tool_name: "tree".into(),
        arguments: object!({ "path": "." }),
        prompt: None,
    };
    assert_eq!(request.grant_label(), "every tree call");
}
