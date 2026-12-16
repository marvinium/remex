use crate::agent::history::{item_call, item_text};
use crate::agent::injection::block_open;
use crate::agent::tool_summary::summarize_tool_call;
use crate::agent::turn::OUTCOME_REASK_KIND;
use crate::agent::{AgentEvent, Author, History, Message, ToolSet, UserMessage, UserPart};

#[derive(Debug, Clone, PartialEq)]
pub enum Reprinted {
    Typed(String),
    Turn(Vec<AgentEvent>),
}

pub fn transcript(history: &History, tools: &ToolSet) -> Vec<Reprinted> {
    let mut reprinted = Vec::new();
    let mut turn = Vec::new();
    let mut said = String::new();
    let mut failures = history.failures().iter().peekable();
    for (at, message) in history.messages().iter().enumerate() {
        while let Some(failure) = failures.next_if(|failure| failure.at == at) {
            fail_turn(&mut reprinted, &mut turn, &failure.error);
        }
        match &**message {
            Message::User(user) => match typed(user) {
                Some(text) => {
                    end_turn(&mut reprinted, &mut turn);
                    reprinted.push(Reprinted::Typed(text.to_string()));
                }
                None if reasks_outcome(user) && !said.is_empty() && !said.ends_with('\n') => {
                    turn.push(AgentEvent::TextDelta("\n".to_string()));
                }
                None => turn.extend(user.parts.iter().filter_map(completed)),
            },
            Message::Reply(reply) => {
                said = reply.text();
                for item in &reply.items {
                    if let Some(text) = item_text(item) {
                        turn.push(AgentEvent::TextDelta(text));
                    } else if let Some(call) = item_call(item) {
                        turn.push(AgentEvent::ToolCallStarted {
                            summary: summarize_tool_call(tools, &call),
                            id: call.id,
                            name: call.name,
                            arguments: call.arguments,
                        });
                    }
                }
            }
        }
    }
    for failure in failures.filter(|failure| failure.at == history.len()) {
        fail_turn(&mut reprinted, &mut turn, &failure.error);
    }
    end_turn(&mut reprinted, &mut turn);
    reprinted
}

fn typed(user: &UserMessage) -> Option<&str> {
    match (user.author, user.parts.first()) {
        (Author::User, Some(UserPart::Text(text))) => Some(text),
        _ => None,
    }
}

fn reasks_outcome(user: &UserMessage) -> bool {
    let opening = block_open(OUTCOME_REASK_KIND);
    user.author == Author::Note
        && user.texts().next().is_some_and(|text| text.starts_with(&opening))
}

fn completed(part: &UserPart) -> Option<AgentEvent> {
    let UserPart::Result { call_id, is_error, .. } = part else { return None };
    Some(AgentEvent::ToolCallCompleted {
        id: call_id.clone(),
        summary: String::new(),
        is_error: *is_error,
        payload: None,
        images: Vec::new(),
    })
}

fn fail_turn(reprinted: &mut Vec<Reprinted>, turn: &mut Vec<AgentEvent>, error: &str) {
    turn.push(AgentEvent::Error(error.to_string()));
    reprinted.push(Reprinted::Turn(std::mem::take(turn)));
}

fn end_turn(reprinted: &mut Vec<Reprinted>, turn: &mut Vec<AgentEvent>) {
    if turn.is_empty() {
        return;
    }
    turn.push(AgentEvent::TurnCompleted);
    reprinted.push(Reprinted::Turn(std::mem::take(turn)));
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;

    use super::*;
    use crate::agent::{builtin_tools, Failure, Reply, Stop, ToolUse};

    fn result(call_id: &str, is_error: bool) -> UserPart {
        UserPart::Result {
            call_id: call_id.into(),
            name: "shell".into(),
            text: "x".into(),
            is_error,
        }
    }

    fn results(parts: Vec<UserPart>) -> Message {
        Message::User(UserMessage { author: Author::User, parts })
    }

    fn calling(text: &str, id: &str, command: &str) -> Message {
        let call =
            ToolUse { id: id.into(), name: "shell".into(), arguments: json!({"command": command}) };
        let items = vec![Reply::text_item(text), Reply::call_item(&call)];
        Message::Reply(Reply { model: "m".into(), items, stop: Stop::Done })
    }

    fn started(id: &str, summary: &str) -> AgentEvent {
        AgentEvent::ToolCallStarted {
            id: id.into(),
            name: "shell".into(),
            summary: summary.into(),
            arguments: json!({"command": summary}),
        }
    }

    fn completed_event(id: &str, is_error: bool) -> AgentEvent {
        completed(&result(id, is_error)).expect("a result")
    }

    #[test]
    fn a_saved_conversation_is_reprinted_as_typed_lines_and_the_events_of_each_turn() {
        let messages = [
            Message::note("<remex:summary>\nearlier\n</remex:summary>"),
            Message::user("look"),
            calling("checking", "c1", "ls"),
            results(vec![result("c1", false)]),
            calling("", "c2", "false"),
            results(vec![result("c2", true)]),
            Message::note("<remex:nudge>\nsay something\n</remex:nudge>"),
            Message::Reply(Reply::said("m", "all good\nOUTCOME done")),
            Message::user("again"),
            Message::Reply(Reply::said("m", "fine")),
            Message::user("stopped"),
        ];
        let want = vec![
            Reprinted::Typed("look".into()),
            Reprinted::Turn(vec![
                AgentEvent::TextDelta("checking".into()),
                started("c1", "ls"),
                completed_event("c1", false),
                AgentEvent::TextDelta(String::new()),
                started("c2", "false"),
                completed_event("c2", true),
                AgentEvent::TextDelta("all good\nOUTCOME done".into()),
                AgentEvent::TurnCompleted,
            ]),
            Reprinted::Typed("again".into()),
            Reprinted::Turn(vec![AgentEvent::TextDelta("fine".into()), AgentEvent::TurnCompleted]),
            Reprinted::Typed("stopped".into()),
        ];
        assert_eq!(transcript(&History::from_messages(messages), &builtin_tools()), want);
    }

    #[test]
    fn a_failed_turn_is_reprinted_ending_with_its_saved_error_where_it_failed() {
        let messages = [
            Message::user("look"),
            calling("checking", "c1", "ls"),
            results(vec![result("c1", false)]),
            Message::user("again"),
            Message::Reply(Reply::said("m", "fine")),
            Message::user("once more"),
        ];
        let failure = |at: usize, error: &str| Failure { at, error: error.into() };
        let failures = vec![failure(3, "stream error: boom"), failure(6, "ended early")];
        let messages = messages.into_iter().map(Arc::new).collect();
        let history = History::restored(messages, None, failures);
        let want = vec![
            Reprinted::Typed("look".into()),
            Reprinted::Turn(vec![
                AgentEvent::TextDelta("checking".into()),
                started("c1", "ls"),
                completed_event("c1", false),
                AgentEvent::Error("stream error: boom".into()),
            ]),
            Reprinted::Typed("again".into()),
            Reprinted::Turn(vec![AgentEvent::TextDelta("fine".into()), AgentEvent::TurnCompleted]),
            Reprinted::Typed("once more".into()),
            Reprinted::Turn(vec![AgentEvent::Error("ended early".into())]),
        ];
        assert_eq!(transcript(&history, &builtin_tools()), want);
    }

    fn printed(messages: Vec<Message>) -> String {
        let mut text = String::new();
        for entry in transcript(&History::from_messages(messages), &builtin_tools()) {
            let Reprinted::Turn(events) = entry else { continue };
            for event in events {
                if let AgentEvent::TextDelta(delta) = event {
                    text.push_str(&delta);
                }
            }
        }
        text
    }

    #[test]
    fn a_reply_after_a_note_in_the_same_turn_is_joined_as_the_live_turn_printed_it() {
        let outcome = crate::agent::injection::framed_block(
            OUTCOME_REASK_KIND,
            crate::agent::turn::OUTCOME_REASK,
        );
        let truncated = "<remex:truncated>\ncontinue\n</remex:truncated>";
        let cases = [
            (
                "- No other files touched.",
                outcome.as_str(),
                "- No other files touched.\nOUTCOME done",
            ),
            ("fixed\n", outcome.as_str(), "fixed\nOUTCOME done"),
            ("", outcome.as_str(), "OUTCOME done"),
            ("half an", truncated, "half anOUTCOME done"),
        ];
        for (first, note, want) in cases {
            let messages = vec![
                Message::user("do it"),
                Message::Reply(Reply::said("m", first)),
                Message::note(note),
                Message::Reply(Reply::said("m", "OUTCOME done")),
            ];
            assert_eq!(printed(messages), want, "{first:?} then {note:?}");
        }
    }
}
