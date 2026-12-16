use crate::agent::entries;
use crate::agent::history::Reopened;
use crate::agent::tool_batch::interrupted_outcome;
use crate::agent::{
    Author, Halt, History, Message, Sessions, Stop, ToolResult, ToolUse, UserMessage,
};

pub fn resume(sessions: &Sessions, id: &str) -> Result<Reopened, String> {
    let mut reopened = sessions.reopen(id)?;
    settle(&mut reopened.history);
    Ok(reopened)
}

fn settle(history: &mut History) {
    if let Some(calls) = unanswered_calls(history) {
        let parts = calls.iter().map(interrupted_result).collect();
        history.push(Message::User(UserMessage { author: Author::User, parts }));
    }
    if history.awaits_model() {
        history.push(entries::stopped_note());
        history.halt(Halt::Stopped);
    }
}

fn unanswered_calls(history: &History) -> Option<Vec<ToolUse>> {
    let Message::Reply(reply) = &**history.messages().last()? else { return None };
    let calls = reply.calls();
    (reply.stop != Stop::Aborted && !calls.is_empty()).then_some(calls)
}

fn interrupted_result(call: &ToolUse) -> crate::agent::UserPart {
    let outcome = interrupted_outcome("");
    let result =
        ToolResult { id: call.id.clone(), content: outcome.content, is_error: outcome.is_error };
    entries::output(&result, &call.name)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::agent::{Reply, UserPart, INTERRUPTED_BY_USER};

    fn calling(stop: Stop) -> Message {
        let call = ToolUse {
            id: "c1".into(),
            name: "shell".into(),
            arguments: serde_json::json!({"command": "sleep 9"}),
        };
        Message::Reply(Reply { model: "m".into(), items: vec![Reply::call_item(&call)], stop })
    }

    fn interrupted_results() -> Message {
        Message::User(UserMessage {
            author: Author::User,
            parts: vec![UserPart::Result {
                call_id: "c1".into(),
                name: "shell".into(),
                text: format!("{}{INTERRUPTED_BY_USER}", entries::TOOL_ERROR_PREFIX),
                is_error: true,
            }],
        })
    }

    type Held = (Vec<Message>, Option<Halt>);

    fn answered() -> Message {
        Message::Reply(Reply::said("m", "done"))
    }

    #[test]
    fn a_turn_cut_off_by_the_process_ending_is_settled_as_the_live_interrupt_leaves_it() {
        let go = || Message::user("go");
        let stopped = entries::stopped_note;
        let calls = || vec![go(), calling(Stop::Done)];
        let answered_calls = || vec![go(), calling(Stop::Done), interrupted_results()];
        let settled_calls = || vec![go(), calling(Stop::Done), interrupted_results(), stopped()];
        let aborted = || vec![go(), calling(Stop::Aborted), stopped()];
        let stopped_halt = Some(Halt::Stopped);
        let cases: Vec<(&str, Held, Held)> = vec![
            ("an answered turn", (vec![go(), answered()], None), (vec![go(), answered()], None)),
            ("a request never answered", (vec![go()], None), (vec![go(), stopped()], stopped_halt)),
            ("tool calls never answered", (calls(), None), (settled_calls(), stopped_halt)),
            (
                "tool results never answered",
                (answered_calls(), None),
                (settled_calls(), stopped_halt),
            ),
            ("an interrupt already settled", (aborted(), stopped_halt), (aborted(), stopped_halt)),
            (
                "a failed turn keeps its halt",
                (answered_calls(), Some(Halt::Kept)),
                (answered_calls(), Some(Halt::Kept)),
            ),
            ("an empty session", (vec![], None), (vec![], None)),
        ];
        for (label, (held, halted), (want, want_halted)) in cases {
            let held = held.into_iter().map(Arc::new).collect();
            let mut history = History::restored(held, halted, Vec::new());
            settle(&mut history);
            let want: Vec<Arc<Message>> = want.into_iter().map(Arc::new).collect();
            assert_eq!(history.messages(), &want[..], "{label}");
            assert_eq!(history.halted(), want_halted, "{label}");
        }
    }

    #[test]
    fn what_settling_adds_waits_to_be_saved_with_the_next_change() {
        let mut history = History::restored(vec![Arc::new(Message::user("go"))], None, Vec::new());
        settle(&mut history);
        let unsaved = history.take_unsaved();
        assert_eq!(unsaved.len(), 2, "{unsaved:?}");
    }
}
