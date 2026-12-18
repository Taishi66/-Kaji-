//! Why a turn ended before the agent finished, read from its last message, so
//! a caller that cannot see the loop (`kaji run`, a script) can tell.

use crate::config::Config;
use crate::conversation::message::Message;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnStop {
    MaxTurns,
    RepeatedToolCalls,
}

pub fn turn_stop(last: &Message) -> Option<TurnStop> {
    if last.role != rmcp::model::Role::Assistant {
        return None;
    }
    let text = last.as_concat_text();
    if text == super::state_machine::MAX_TURNS_MESSAGE {
        Some(TurnStop::MaxTurns)
    } else if text == super::repetition::REPEATED_TOOL_CALLS_MESSAGE {
        Some(TurnStop::RepeatedToolCalls)
    } else {
        None
    }
}

/// The turn budget a reply runs with when the session sets none.
pub fn max_turns(session_max_turns: Option<u32>) -> u32 {
    session_max_turns.unwrap_or_else(|| {
        Config::global()
            .get_param::<u32>("KAJI_MAX_TURNS")
            .unwrap_or(super::agent::DEFAULT_MAX_TURNS)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_stop_messages_of_both_loops_are_recognised() {
        assert_eq!(
            turn_stop(
                &Message::assistant().with_text(super::super::state_machine::MAX_TURNS_MESSAGE)
            ),
            Some(TurnStop::MaxTurns)
        );
        assert_eq!(
            turn_stop(
                &Message::assistant()
                    .with_text(super::super::repetition::REPEATED_TOOL_CALLS_MESSAGE)
            ),
            Some(TurnStop::RepeatedToolCalls)
        );
        assert_eq!(turn_stop(&Message::assistant().with_text("Done.")), None);
        assert_eq!(
            turn_stop(&Message::user().with_text(super::super::state_machine::MAX_TURNS_MESSAGE)),
            None
        );
    }
}
