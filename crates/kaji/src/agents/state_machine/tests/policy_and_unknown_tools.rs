//! What the model, the transcript and the error journal are told when a
//! call is refused by a permission rule or names a tool that does not exist,
//! in both engines.

use std::time::Duration;

use anyhow::Result;
use futures::StreamExt;
use serde_json::json;
use tokio_util::sync::CancellationToken;

use super::agent_reply::live_approval_agent;
use super::calculator_extension::{value, ADD};
use crate::agents::tool_execution::DECLINED_RESPONSE;
use crate::agents::{Agent, AgentEvent, SessionConfig};
use crate::config::permission::PermissionLevel;
use crate::config::KajiMode;
use crate::conversation::message::{ActionRequiredData, Message, MessageContent};
use crate::error_journal::{Category, Entry};

struct Turn {
    asked_approval: bool,
    tool_responses: Vec<String>,
    journal: Vec<Entry>,
}

async fn run_turn(agent: &Agent, session_id: &str, prompt: &str) -> Result<Turn> {
    let config = SessionConfig {
        id: session_id.to_string(),
        schedule_id: None,
        max_turns: Some(3),
        retry_config: None,
    };
    let mut stream = agent
        .reply(
            Message::user().with_text(prompt),
            config,
            Some(CancellationToken::new()),
        )
        .await?;
    let mut asked_approval = false;
    let mut tool_responses = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(event) = stream.next().await {
            let AgentEvent::Message(message) = event? else {
                continue;
            };
            for content in &message.content {
                match content {
                    MessageContent::ActionRequired(action) => {
                        if matches!(action.data, ActionRequiredData::ToolConfirmation { .. }) {
                            asked_approval = true;
                            return anyhow::Ok(());
                        }
                    }
                    MessageContent::ToolResponse(response) => {
                        tool_responses.push(match &response.tool_result {
                            Ok(result) => result
                                .content
                                .iter()
                                .filter_map(|content| content.as_text())
                                .map(|text| text.text.clone())
                                .collect::<Vec<_>>()
                                .join("\n"),
                            Err(error) => error.message.to_string(),
                        });
                    }
                    _ => {}
                }
            }
        }
        anyhow::Ok(())
    })
    .await??;
    let journal = crate::error_journal::read_entries(&crate::error_journal::journal_path())
        .into_iter()
        .filter(|entry| entry.session_id.as_deref() == Some(session_id))
        .collect();
    Ok(Turn {
        asked_approval,
        tool_responses,
        journal,
    })
}

fn context<'a>(entry: &'a Entry, key: &str) -> Option<&'a str> {
    entry.context.get(key).and_then(|value| value.as_str())
}

/// A never_allow rule refuses the call itself: the model hears that a rule
/// blocked it, which one, and that retrying will not help, never that the
/// user declined, in the same words in both engines.
#[tokio::test]
async fn a_never_allow_rule_is_told_as_a_policy_block_in_both_engines() -> Result<()> {
    let mut answers = Vec::new();
    for state_machine in [None, Some("1")] {
        let _guard = env_lock::lock_env([("KAJI_STATE_MACHINE", state_machine)]);
        let journal_dir = tempfile::tempdir()?;
        let _journal =
            crate::error_journal::redirect_for_test(journal_dir.path().join("errors.jsonl"));
        let (agent, api, session_id, _root, calculator) = live_approval_agent().await?;
        agent.update_kaji_mode(KajiMode::Auto, &session_id).await?;
        agent
            .config
            .permission_manager
            .update_user_permission(ADD, PermissionLevel::NeverAllow);
        api.on("add under a rule").calls([("first", ADD, value(1))]);
        api.on("Blocked by a permission rule")
            .reply("blocked by policy");
        api.on(DECLINED_RESPONSE).reply("told the user declined");
        api.on_system("You are the memory curator").reply("[]");

        let turn = run_turn(&agent, &session_id, "add under a rule").await?;

        let engine = format!("engine={state_machine:?}");
        assert!(!turn.asked_approval, "{engine}");
        assert_eq!(calculator.total(), 0, "{engine}");
        let [answer] = turn.tool_responses.as_slice() else {
            panic!("{engine}: {:?}", turn.tool_responses);
        };
        assert!(!answer.contains(DECLINED_RESPONSE), "{engine}: {answer}");
        assert!(
            answer.starts_with("Blocked by a permission rule"),
            "{engine}: {answer}"
        );
        assert!(answer.contains("never_allow"), "{engine}: {answer}");
        assert!(answer.contains(ADD), "{engine}: {answer}");
        assert!(
            answer.contains("without asking the user"),
            "{engine}: {answer}"
        );
        assert!(answer.contains("do not retry"), "{engine}: {answer}");
        let refusal = turn
            .journal
            .iter()
            .find(|entry| entry.category == Category::PermissionRefusal)
            .unwrap_or_else(|| panic!("{engine}: {:?}", turn.journal));
        assert_eq!(
            context(refusal, "rule_kind"),
            Some("never_allow"),
            "{engine}"
        );
        assert_eq!(context(refusal, "rule"), Some(ADD), "{engine}");
        answers.push(answer.clone());
    }
    assert_eq!(
        answers[0], answers[1],
        "both engines tell the model the same"
    );
    Ok(())
}

/// A call to a tool nobody offers is answered "not found" before any
/// approval is asked, so no grant can ever be saved for it.
#[tokio::test]
async fn an_unknown_tool_is_rejected_before_approval_in_both_engines() -> Result<()> {
    for state_machine in [None, Some("1")] {
        let _guard = env_lock::lock_env([("KAJI_STATE_MACHINE", state_machine)]);
        let journal_dir = tempfile::tempdir()?;
        let _journal =
            crate::error_journal::redirect_for_test(journal_dir.path().join("errors.jsonl"));
        let (agent, api, session_id, _root, _calculator) = live_approval_agent().await?;
        api.on("read the file")
            .unadvertised_call("read", json!({"path": "notes.txt"}));
        api.on("Tool 'read' not found").reply("no such tool");
        api.on("Tool 'read' is not available").reply("no such tool");
        api.on_system("You are the memory curator").reply("[]");

        let turn = run_turn(&agent, &session_id, "read the file").await?;

        let engine = format!("engine={state_machine:?}");
        assert!(
            !turn.asked_approval,
            "{engine}: approval asked for an unknown tool"
        );
        let [answer] = turn.tool_responses.as_slice() else {
            panic!("{engine}: {:?}", turn.tool_responses);
        };
        // Each engine keeps the answer it already gave an unknown tool.
        if state_machine.is_none() {
            assert!(
                answer.starts_with("Tool 'read' not found. Available tools: ["),
                "{engine}: {answer}"
            );
            assert!(answer.contains(ADD), "{engine}: {answer}");
        } else {
            assert_eq!(answer, "Tool 'read' is not available.", "{engine}");
        }
        let failure = turn
            .journal
            .iter()
            .find(|entry| entry.category == Category::ToolFailure)
            .unwrap_or_else(|| panic!("{engine}: {:?}", turn.journal));
        assert_eq!(
            context(failure, "error_class"),
            Some("unknown_tool"),
            "{engine}"
        );
        assert!(
            agent.config.permission_manager.get_user_grants().is_empty(),
            "{engine}"
        );
    }
    Ok(())
}
