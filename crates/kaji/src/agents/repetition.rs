//! Notices when the model keeps making the same tool call and getting the same
//! result, so a weak model stuck on a no-op cannot burn a whole turn budget.
//!
//! Everything is derived from the conversation, so both agent loops, a resumed
//! session and a replay reach the same verdict.

use std::collections::HashMap;

use rmcp::model::{
    Annotations, CallToolRequestParams, CallToolResult, ContentBlock, Role, TextContent,
};
use serde_json::Value;

use crate::config::Config;
use crate::conversation::message::{Message, MessageContent};
use crate::mcp_utils::ToolResult;

pub const MAX_TOOL_REPETITIONS_KEY: &str = "KAJI_MAX_TOOL_REPETITIONS";
pub const DEFAULT_MAX_TOOL_REPETITIONS: u32 = 3;
pub const REPEATED_TOOL_CALLS_MESSAGE: &str = "I stopped because I kept making the same tool call and getting the same result, without making progress. Tell me how you would like to proceed.";
const NOTICE_PREFIX: &str = "Repeated call:";

/// Identical calls in a row that earn the model a warning; twice as many end
/// the turn. 0 turns the check off.
pub fn max_tool_repetitions() -> u32 {
    Config::global()
        .get_param::<u32>(MAX_TOOL_REPETITIONS_KEY)
        .unwrap_or(DEFAULT_MAX_TOOL_REPETITIONS)
}

#[derive(PartialEq)]
struct Call {
    name: String,
    arguments: Value,
    outcome: (bool, Vec<Value>),
}

impl Call {
    fn succeeded(&self) -> bool {
        !self.outcome.0
    }
}

fn is_notice(content: &ContentBlock) -> bool {
    content
        .as_text()
        .is_some_and(|text| text.text.starts_with(NOTICE_PREFIX))
}

fn outcome(result: &ToolResult<CallToolResult>) -> (bool, Vec<Value>) {
    match result {
        Ok(result) => (
            result.is_error.unwrap_or(false),
            result
                .content
                .iter()
                .filter(|content| !is_notice(content))
                .map(|content| serde_json::to_value(content).unwrap_or(Value::Null))
                .collect(),
        ),
        Err(error) => (
            true,
            vec![
                serde_json::to_value(ContentBlock::text(error.message.to_string()))
                    .unwrap_or(Value::Null),
            ],
        ),
    }
}

/// The messages of the run under way: a message the user typed starts afresh.
fn run_messages<'a>(messages: impl DoubleEndedIterator<Item = &'a Message>) -> Vec<&'a Message> {
    let mut run: Vec<&Message> = messages
        .rev()
        .take_while(|message| {
            !(message.role == Role::User
                && message.is_user_visible()
                && !message.is_tool_response())
        })
        .collect();
    run.reverse();
    run
}

fn call_of(request: &CallToolRequestParams, result: &ToolResult<CallToolResult>) -> Call {
    Call {
        name: request.name.to_string(),
        arguments: request
            .arguments
            .clone()
            .map(Value::Object)
            .unwrap_or(Value::Null),
        outcome: outcome(result),
    }
}

/// The calls of `run`, oldest first, and the requests they answer by id.
fn calls<'a>(run: &[&'a Message]) -> (Vec<Call>, HashMap<&'a str, &'a CallToolRequestParams>) {
    let mut requests = HashMap::new();
    let mut calls = Vec::new();
    for message in run {
        for content in &message.content {
            match content {
                MessageContent::ToolRequest(request) => {
                    if let Ok(call) = &request.tool_call {
                        requests.insert(request.id.as_str(), call);
                    }
                }
                MessageContent::ToolResponse(response) => {
                    if let Some(request) = requests.get(response.id.as_str()) {
                        calls.push(call_of(request, &response.tool_result));
                    }
                }
                _ => {}
            }
        }
    }
    (calls, requests)
}

/// How many times in a row the last call was made with the same arguments and
/// gave the same result. A different call that succeeded in between may have
/// changed what the repeated one sees, so it breaks the series; one that
/// failed changed nothing.
fn streak(calls: &[Call]) -> u32 {
    let Some(last) = calls.last() else {
        return 0;
    };
    let mut count = 0;
    for call in calls.iter().rev() {
        if call == last {
            count += 1;
        } else if call.succeeded() {
            break;
        }
    }
    count
}

/// Cycle lengths watched besides a single call repeated: a model alternating
/// two or three calls is as stuck as one repeating a single call.
const CYCLE_PERIODS: [usize; 2] = [2, 3];

/// The longest run of the same short cycle of calls ending with the last
/// call: its period and how many times in a row it came round. The cycles
/// must follow one another with nothing in between, every call giving the
/// same result each time; a cycle of one call repeated is left to [`streak`].
fn cycle(calls: &[Call]) -> Option<(usize, u32)> {
    CYCLE_PERIODS
        .iter()
        .filter_map(|&period| {
            let pattern = calls.get(calls.len().checked_sub(period)?..)?;
            if pattern.iter().all(|call| *call == pattern[0]) {
                return None;
            }
            let rounds = calls
                .rchunks_exact(period)
                .take_while(|chunk| *chunk == pattern)
                .count() as u32;
            Some((period, rounds))
        })
        .max_by_key(|(_, rounds)| *rounds)
}

fn cycle_notice(names: &[&str], rounds: u32, limit: u32) -> ContentBlock {
    let names = names
        .iter()
        .map(|name| format!("`{name}`"))
        .collect::<Vec<_>>()
        .join(", ");
    ContentBlock::Text(
        TextContent::new(format!(
            "{NOTICE_PREFIX} you have gone through the same calls ({names}) {rounds} times in \
             a row, with the same arguments and the same results each time. Going round \
             again will not change anything: change your approach (check the current state \
             again, or try something different). The turn stops after {} rounds.",
            limit * 2
        ))
        .with_annotations(Annotations::default().with_audience(vec![Role::Assistant])),
    )
}

fn notice(name: &str, count: u32, limit: u32) -> ContentBlock {
    ContentBlock::Text(
        TextContent::new(format!(
            "{NOTICE_PREFIX} you have run `{name}` {count} times in a row with the same \
             arguments and got the same result each time. Repeating it will not change \
             anything: change your approach (check the current state again, or try \
             something different). The turn stops after {} identical calls.",
            limit * 2
        ))
        .with_annotations(Annotations::default().with_audience(vec![Role::Assistant])),
    )
}

/// Adds a warning for the model to each response in `response` that repeats
/// the same call and result `limit` times or more. `history` holds every
/// message before `response`, including the requests it answers.
pub fn annotate<'a>(
    history: impl DoubleEndedIterator<Item = &'a Message>,
    response: &mut Message,
    limit: u32,
) {
    if limit == 0 || !response.is_tool_response() {
        return;
    }
    let run = run_messages(history);
    let (mut calls, requests) = calls(&run);
    for content in response.content.iter_mut() {
        let MessageContent::ToolResponse(tool_response) = content else {
            continue;
        };
        let Some(request) = requests.get(tool_response.id.as_str()) else {
            continue;
        };
        calls.push(call_of(request, &tool_response.tool_result));
        let count = streak(&calls);
        let warning = if count >= limit {
            notice(&request.name, count, limit)
        } else {
            match cycle(&calls) {
                Some((period, rounds)) if rounds >= limit => {
                    let names: Vec<&str> = calls[calls.len() - period..]
                        .iter()
                        .map(|call| call.name.as_str())
                        .collect();
                    cycle_notice(&names, rounds, limit)
                }
                _ => continue,
            }
        };
        tool_response.tool_result = match std::mem::replace(
            &mut tool_response.tool_result,
            Ok(CallToolResult::success(Vec::new())),
        ) {
            Ok(mut result) => {
                result.content.push(warning);
                Ok(result)
            }
            Err(error) => Ok(CallToolResult::error(vec![
                ContentBlock::text(error.message.to_string()),
                warning,
            ])),
        };
    }
}

/// Whether the turn must stop: the conversation ends on a response that
/// repeats the same call and result, or the same short cycle of calls and
/// results, twice `limit` times.
pub fn exceeded(messages: &[Message], limit: u32) -> bool {
    if limit == 0 || !messages.last().is_some_and(Message::is_tool_response) {
        return false;
    }
    let calls = calls(&run_messages(messages.iter())).0;
    let stop = limit.saturating_mul(2);
    streak(&calls) >= stop || cycle(&calls).is_some_and(|(_, rounds)| rounds >= stop)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(id: &str, name: &str, arguments: Value) -> Message {
        Message::assistant().with_tool_request(
            id,
            Ok(CallToolRequestParams::new(name.to_string())
                .with_arguments(arguments.as_object().cloned().unwrap_or_default())),
        )
    }

    fn response(id: &str, result: CallToolResult) -> Message {
        Message::user().with_tool_response(id, Ok(result))
    }

    fn texts(message: &Message) -> Vec<String> {
        message
            .content
            .iter()
            .filter_map(|content| match content {
                MessageContent::ToolResponse(response) => response.tool_result.as_ref().ok(),
                _ => None,
            })
            .flat_map(|result| &result.content)
            .filter_map(|content| content.as_text().map(|text| text.text.clone()))
            .collect()
    }

    /// Runs `calls` (name, arguments, result) one after the other as the loop
    /// would, returning whether each response carried a warning and whether
    /// the turn would then stop.
    fn run(calls: &[(&str, Value, CallToolResult)], limit: u32) -> Vec<(bool, bool)> {
        let mut history = vec![Message::user().with_text("fix the test")];
        let mut verdicts = Vec::new();
        for (index, (name, arguments, result)) in calls.iter().enumerate() {
            let id = format!("call-{index}");
            history.push(request(&id, name, arguments.clone()));
            let mut answer = response(&id, result.clone());
            annotate(history.iter(), &mut answer, limit);
            let warned = texts(&answer)
                .iter()
                .any(|text| text.starts_with(NOTICE_PREFIX));
            history.push(answer);
            verdicts.push((warned, exceeded(&history, limit)));
        }
        verdicts
    }

    fn no_op_edit() -> (&'static str, Value, CallToolResult) {
        (
            "developer__edit",
            serde_json::json!({ "path": "stats.py", "before": "x", "after": "x" }),
            CallToolResult::error(vec![ContentBlock::text("The file was not changed")]),
        )
    }

    #[test]
    fn identical_calls_are_warned_at_the_limit_and_stopped_at_twice_the_limit() {
        let verdicts = run(&vec![no_op_edit(); 6], 3);
        assert_eq!(
            verdicts,
            vec![
                (false, false),
                (false, false),
                (true, false),
                (true, false),
                (true, false),
                (true, true),
            ]
        );
    }

    #[test]
    fn the_warning_tells_the_model_to_change_its_approach() {
        let mut history = vec![Message::user().with_text("go")];
        let (name, arguments, result) = no_op_edit();
        let mut last = Message::user();
        for index in 0..3 {
            let id = format!("call-{index}");
            history.push(request(&id, name, arguments.clone()));
            last = response(&id, result.clone());
            annotate(history.iter(), &mut last, 3);
            history.push(last.clone());
        }
        let warning = texts(&last).pop().unwrap();
        assert!(warning.contains("`developer__edit` 3 times"), "{warning}");
        assert!(warning.contains("change your approach"), "{warning}");
    }

    #[test]
    fn the_same_call_with_a_different_result_is_not_a_repetition() {
        let calls: Vec<_> = (0..8)
            .map(|total| {
                (
                    "developer__shell",
                    serde_json::json!({ "command": "tail build.log" }),
                    CallToolResult::success(vec![ContentBlock::text(format!("line {total}"))]),
                )
            })
            .collect();
        assert!(run(&calls, 3)
            .iter()
            .all(|verdict| *verdict == (false, false)));
    }

    #[test]
    fn a_successful_change_in_between_restarts_the_count() {
        let test = (
            "developer__shell",
            serde_json::json!({ "command": "python3 -m unittest" }),
            CallToolResult::error(vec![ContentBlock::text("FAILED (failures=1)")]),
        );
        let fix = |n: i64| {
            (
                "developer__edit",
                serde_json::json!({ "path": "stats.py", "before": n, "after": n + 1 }),
                CallToolResult::success(vec![ContentBlock::text("Edited stats.py")]),
            )
        };
        let calls = vec![
            test.clone(),
            fix(1),
            test.clone(),
            fix(2),
            test.clone(),
            fix(3),
            test.clone(),
            test.clone(),
        ];
        let verdicts = run(&calls, 3);
        assert!(verdicts.iter().all(|(warned, _)| !warned), "{verdicts:?}");
    }

    #[test]
    fn a_failed_call_in_between_does_not_restart_the_count() {
        let unknown = (
            "developer__read",
            serde_json::json!({ "path": "missing.py" }),
            CallToolResult::error(vec![ContentBlock::text("No such file")]),
        );
        let calls = vec![no_op_edit(), unknown, no_op_edit(), no_op_edit()];
        assert_eq!(run(&calls, 3).last(), Some(&(true, false)));
    }

    #[test]
    fn a_message_from_the_user_starts_a_new_count() {
        let mut history = vec![Message::user().with_text("go")];
        let (name, arguments, result) = no_op_edit();
        for index in 0..5 {
            let id = format!("call-{index}");
            history.push(request(&id, name, arguments.clone()));
            history.push(response(&id, result.clone()));
        }
        history.push(Message::user().with_text("try once more"));
        history.push(request("again", name, arguments));
        let mut answer = response("again", result);
        annotate(history.iter(), &mut answer, 3);
        assert_eq!(texts(&answer).len(), 1);
    }

    fn read_call(command: &str, output: &str) -> (&'static str, Value, CallToolResult) {
        (
            "developer__shell",
            serde_json::json!({ "command": command }),
            CallToolResult::success(vec![ContentBlock::text(output.to_string())]),
        )
    }

    fn alternating(period: usize, rounds: usize) -> Vec<(&'static str, Value, CallToolResult)> {
        let cycle: Vec<_> = (0..period)
            .map(|index| read_call(&format!("cat file{index}.py"), &format!("content {index}")))
            .collect();
        cycle
            .iter()
            .cloned()
            .cycle()
            .take(period * rounds)
            .collect()
    }

    /// The verdict after each round of a cycle: whether its last call was
    /// warned and whether the turn would stop.
    fn per_round(verdicts: &[(bool, bool)], period: usize) -> Vec<(bool, bool)> {
        verdicts
            .chunks(period)
            .map(|round| round[period - 1])
            .collect()
    }

    #[test]
    fn two_calls_alternating_with_the_same_results_are_warned_then_stopped() {
        let verdicts = run(&alternating(2, 6), 3);
        assert_eq!(
            per_round(&verdicts, 2),
            vec![
                (false, false),
                (false, false),
                (true, false),
                (true, false),
                (true, false),
                (true, true),
            ]
        );
        assert!(
            verdicts[..5]
                .iter()
                .all(|verdict| *verdict == (false, false)),
            "{verdicts:?}"
        );
    }

    #[test]
    fn three_calls_going_round_are_caught_too() {
        let verdicts = run(&alternating(3, 6), 3);
        assert_eq!(per_round(&verdicts, 3)[2], (true, false));
        assert_eq!(verdicts.last(), Some(&(true, true)));
        assert!(
            !verdicts[..8].iter().any(|(warned, _)| *warned),
            "{verdicts:?}"
        );
    }

    #[test]
    fn the_cycle_warning_names_the_calls() {
        let mut history = vec![Message::user().with_text("go")];
        let mut last = Message::user();
        for (index, (name, arguments, result)) in alternating(2, 3).into_iter().enumerate() {
            let id = format!("call-{index}");
            history.push(request(&id, name, arguments));
            last = response(&id, result);
            annotate(history.iter(), &mut last, 3);
            history.push(last.clone());
        }
        let warning = texts(&last).pop().unwrap();
        assert!(warning.starts_with(NOTICE_PREFIX), "{warning}");
        assert!(warning.contains("3 times"), "{warning}");
        assert!(warning.contains("`developer__shell`"), "{warning}");
    }

    /// Watching a log grow while checking on the process is progress: the
    /// log read gives a new result every round.
    #[test]
    fn reading_a_growing_log_between_checks_is_not_a_cycle() {
        let calls: Vec<_> = (0..12)
            .flat_map(|round| {
                [
                    read_call("tail -n 5 build.log", &format!("compiled {round} crates")),
                    read_call("ls target", "debug"),
                ]
            })
            .collect();
        assert!(run(&calls, 3)
            .iter()
            .all(|verdict| *verdict == (false, false)));
    }

    #[test]
    fn a_result_that_changes_restarts_the_cycle_count() {
        let mut calls = alternating(2, 4);
        calls.push(read_call("cat file0.py", "content 0, edited"));
        calls.extend(alternating(2, 2));
        let verdicts = run(&calls, 3);
        assert!(
            verdicts[8..].iter().all(|(warned, _)| !warned),
            "{verdicts:?}"
        );
    }

    #[test]
    fn a_different_successful_call_between_rounds_breaks_the_cycle() {
        let fix = |n: usize| {
            (
                "developer__edit",
                serde_json::json!({ "path": "stats.py", "before": n, "after": n + 1 }),
                CallToolResult::success(vec![ContentBlock::text("Edited stats.py")]),
            )
        };
        let mut calls = Vec::new();
        for round in 0..6 {
            calls.extend(alternating(2, 2));
            calls.push(fix(round));
        }
        assert!(run(&calls, 3)
            .iter()
            .all(|verdict| *verdict == (false, false)));
    }

    #[test]
    fn a_limit_of_zero_turns_the_check_off() {
        assert!(run(&vec![no_op_edit(); 8], 0)
            .iter()
            .all(|verdict| *verdict == (false, false)));
    }

    #[test]
    fn a_failure_reported_as_an_error_gets_the_warning_too() {
        let mut history = vec![Message::user().with_text("go")];
        let mut last = Message::user();
        for index in 0..3 {
            let id = format!("call-{index}");
            history.push(request(
                &id,
                "remote__fetch",
                serde_json::json!({ "id": 1 }),
            ));
            last = Message::user().with_tool_response(
                &id,
                Err(rmcp::model::ErrorData::invalid_params("not found", None)),
            );
            annotate(history.iter(), &mut last, 3);
            history.push(last.clone());
        }
        let texts = texts(&last);
        assert_eq!(texts[0], "not found");
        assert!(texts[1].starts_with(NOTICE_PREFIX), "{texts:?}");
        assert!(!exceeded(&history, 3));
    }
}
