use crate::agent::history::Reopened;
use crate::agent::injection::framed_block;
use crate::agent::{
    entries, Author, History, Message, Sessions, Stop, ToolResult, ToolUse, UserMessage,
};

pub(crate) const RESUMED_KIND: &str = "resumed";

pub(crate) const RESUMED_NOTE: &str = "The session ended before the turn above was done and has \
     now resumed. A call marked interrupted did not finish; check its effects before running it \
     again. Carry the turn on.";

pub(crate) const CUT_OFF_CALL: &str = "Interrupted: the session ended before this call finished.";

pub fn resume(sessions: &Sessions, id: &str) -> Result<(Reopened, bool), String> {
    let mut reopened = sessions.reopen(id)?;
    let cut_off = settle(&mut reopened.history);
    Ok((reopened, cut_off))
}

fn resumed_note() -> Message {
    Message::note(framed_block(RESUMED_KIND, RESUMED_NOTE))
}

fn settle(history: &mut History) -> bool {
    if let Some(calls) = unanswered_calls(history) {
        let parts = calls.iter().map(interrupted_result).collect();
        history.push(Message::User(UserMessage { author: Author::User, parts }));
    }
    let cut_off = history.awaits_model();
    if cut_off {
        history.push(resumed_note());
    }
    cut_off
}

fn unanswered_calls(history: &History) -> Option<Vec<ToolUse>> {
    let Message::Reply(reply) = &**history.messages().last()? else { return None };
    let calls = reply.calls();
    (reply.stop != Stop::Aborted && !calls.is_empty()).then_some(calls)
}

fn interrupted_result(call: &ToolUse) -> crate::agent::UserPart {
    let result = ToolResult { id: call.id.clone(), content: CUT_OFF_CALL.into(), is_error: true };
    entries::output(&result, &call.name)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::agent::{Halt, Reply, UserPart};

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
                text: format!("{}{CUT_OFF_CALL}", entries::TOOL_ERROR_PREFIX),
                is_error: true,
            }],
        })
    }

    type Held = (Vec<Message>, Option<Halt>);

    type Settled = (Vec<Message>, Option<Halt>, bool);

    fn answered() -> Message {
        Message::Reply(Reply::said("m", "done"))
    }

    #[test]
    fn the_names_and_notes_a_resume_writes_into_a_history_are_pinned() {
        assert_eq!(RESUMED_KIND, "resumed");
        let Message::User(note) = resumed_note() else { panic!("a note") };
        assert_eq!(note.author, Author::Note);
        let text: Vec<&str> = note.texts().collect();
        assert_eq!(text, [format!("<remex:resumed>\n{RESUMED_NOTE}\n</remex:resumed>")]);
        assert_eq!(CUT_OFF_CALL, "Interrupted: the session ended before this call finished.");
    }

    #[test]
    fn a_turn_cut_off_by_the_process_ending_continues_and_a_turn_stopped_on_purpose_does_not() {
        let go = || Message::user("go");
        let resumed = resumed_note;
        let stopped = entries::stopped_note;
        let calls = || vec![go(), calling(Stop::Done)];
        let answered_calls = || vec![go(), calling(Stop::Done), interrupted_results()];
        let continued_calls = || vec![go(), calling(Stop::Done), interrupted_results(), resumed()];
        let aborted = || vec![go(), calling(Stop::Aborted), stopped()];
        let stopped_halt = Some(Halt::Stopped);
        let cases: Vec<(&str, Held, Settled)> = vec![
            (
                "an answered turn",
                (vec![go(), answered()], None),
                (vec![go(), answered()], None, false),
            ),
            ("a request never answered", (vec![go()], None), (vec![go(), resumed()], None, true)),
            ("tool calls never answered", (calls(), None), (continued_calls(), None, true)),
            (
                "tool results never answered",
                (answered_calls(), None),
                (continued_calls(), None, true),
            ),
            (
                "a turn the user stopped",
                (aborted(), stopped_halt),
                (aborted(), stopped_halt, false),
            ),
            (
                "a failed turn keeps its halt",
                (answered_calls(), Some(Halt::Kept)),
                (answered_calls(), Some(Halt::Kept), false),
            ),
            ("an empty session", (vec![], None), (vec![], None, false)),
        ];
        for (label, (held, halted), (want, want_halted, want_cut_off)) in cases {
            let held = held.into_iter().map(Arc::new).collect();
            let mut history = History::restored(held, halted, Vec::new());
            let cut_off = settle(&mut history);
            let want: Vec<Arc<Message>> = want.into_iter().map(Arc::new).collect();
            assert_eq!(history.messages(), &want[..], "{label}");
            assert_eq!(history.halted(), want_halted, "{label}");
            assert_eq!(cut_off, want_cut_off, "{label}");
            assert_eq!(history.awaits_model(), cut_off, "{label}: it awaits the model");
        }
    }

    #[test]
    fn what_settling_adds_waits_to_be_saved_with_the_next_change() {
        let mut history = History::restored(vec![Arc::new(Message::user("go"))], None, Vec::new());
        settle(&mut history);
        let unsaved = history.take_unsaved();
        assert_eq!(unsaved.len(), 1, "{unsaved:?}");
    }
}
