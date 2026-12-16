use serde_json::Value;

use crate::agent::backend::{Finish, Live, ToolUse, Turn};
use crate::agent::error::BackendError;
use crate::agent::history::{item_call, item_text, Reply, Stop, Usage};
use crate::agent::retry::Cause;

pub(crate) const NO_TERMINAL_EVENT: &str = "the stream ended before the provider ended the reply";

#[derive(Debug)]
pub(crate) enum Event {
    Live(Live),
    Part(Part),
    Usage(Usage),
    Ended(Finish),
    Failed(BackendError),
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Piece {
    Item(Value),
    Cut(ToolUse),
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Part {
    pub(crate) piece: Piece,
    pub(crate) at: Option<usize>,
}

impl Part {
    pub(crate) fn item(item: Value) -> Self {
        Self { piece: Piece::Item(item), at: None }
    }

    pub(crate) fn text(text: impl Into<String>) -> Self {
        Self::item(Reply::text_item(&text.into()))
    }

    pub(crate) fn call(call: ToolUse) -> Self {
        Self::item(Reply::call_item(&call))
    }

    pub(crate) fn cut_call(call: ToolUse) -> Self {
        Self { piece: Piece::Cut(call), at: None }
    }

    fn text_of(&self) -> Option<String> {
        match &self.piece {
            Piece::Item(item) => item_text(item),
            Piece::Cut(_) => None,
        }
    }

    fn is_call(&self) -> bool {
        match &self.piece {
            Piece::Item(item) => item_call(item).is_some(),
            Piece::Cut(_) => true,
        }
    }

    fn cut_unless_readable(&mut self) {
        let Piece::Item(item) = &self.piece else { return };
        if let Some(call) = item_call(item).filter(|call| !call.arguments.is_object()) {
            self.piece = Piece::Cut(call);
        }
    }
}

pub(crate) struct Fold {
    tag: &'static str,
    model: String,
    parts: Vec<Part>,
    open_text: String,
    usage: Usage,
    finish: Option<Finish>,
}

impl Fold {
    pub(crate) fn new(model: &str, tag: &'static str) -> Self {
        Self {
            tag,
            model: model.to_owned(),
            parts: Vec::new(),
            open_text: String::new(),
            usage: Usage::default(),
            finish: None,
        }
    }

    pub(crate) fn ended(&self) -> bool {
        self.finish.is_some()
    }

    pub(crate) fn push(&mut self, event: Event) -> Result<Live, BackendError> {
        let tag = self.tag;
        Ok(match event {
            Event::Live(live) => {
                match &live {
                    Live::Text(text) => {
                        crate::dbglog!(tag, "Text {}", crate::agent::debug_log::trim(text));
                        self.open_text.push_str(text);
                    }
                    Live::Reasoning(text) => {
                        crate::dbglog!(tag, "Reasoning {}", crate::agent::debug_log::trim(text));
                    }
                    Live::Progress { .. } => {}
                }
                live
            }
            Event::Part(part) => {
                crate::dbglog!(tag, "part {:?}", part);
                if let Some(text) = part.text_of() {
                    if self.open_text.starts_with(&text) {
                        self.open_text.drain(..text.len());
                    } else {
                        self.open_text.clear();
                    }
                }
                self.parts.push(part);
                Live::Progress { bytes: 0 }
            }
            Event::Usage(usage) => {
                crate::dbglog!(tag, "usage {:?}", usage);
                self.usage = usage;
                Live::Progress { bytes: 0 }
            }
            Event::Ended(finish) => {
                crate::dbglog!(tag, "finish {:?}", finish);
                self.finish = Some(finish);
                Live::Progress { bytes: 0 }
            }
            Event::Failed(err) => return Err(err),
        })
    }

    pub(crate) fn finish(self) -> Result<Turn, BackendError> {
        let Some(finish) = self.finish else {
            return Err(BackendError::completion(NO_TERMINAL_EVENT, Cause::Connect));
        };
        let mut parts = self.parts;
        parts.sort_by_key(|part| part.at.unwrap_or(usize::MAX));
        if finish == Finish::Length {
            if let Some(last) = parts.iter_mut().rev().find(|part| part.is_call()) {
                last.cut_unless_readable();
            }
        }
        let mut items = Vec::new();
        let mut cut_calls = Vec::new();
        for part in parts {
            match part.piece {
                Piece::Item(item) => items.push(item),
                Piece::Cut(call) => cut_calls.push(call),
            }
        }
        let stop = match finish {
            Finish::Length => Stop::Truncated,
            _ => Stop::Done,
        };
        let reply = Reply { model: self.model, items, stop };
        let usage = self.usage.is_reported().then_some(self.usage);
        Ok(Turn::ended(reply, usage, finish, cut_calls))
    }

    pub(crate) fn partial(&self) -> Turn {
        let mut closed: Vec<&Part> = self.parts.iter().collect();
        closed.sort_by_key(|part| part.at.unwrap_or(usize::MAX));
        let texts = closed.into_iter().filter_map(Part::text_of);
        let items = texts
            .chain(std::iter::once(self.open_text.clone()))
            .filter(|text| !text.is_empty())
            .map(|text| Reply::text_item(&text))
            .collect();
        let reply = Reply { model: self.model.clone(), items, stop: Stop::Aborted };
        Turn::ended(reply, None, Finish::Stop, Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const TAG: &str = "test.raw";

    fn read_a_txt() -> ToolUse {
        ToolUse {
            id: "call_1".to_string(),
            name: "read_file".to_string(),
            arguments: json!({"path": "a.txt"}),
        }
    }

    fn folded(events: Vec<Event>) -> (Vec<Live>, Result<Turn, BackendError>) {
        let mut reply = Fold::new("m", TAG);
        let mut live = Vec::new();
        for event in events {
            match reply.push(event) {
                Ok(item) => live.push(item),
                Err(err) => return (live, Err(err)),
            }
        }
        (live, reply.finish())
    }

    fn at(item: Value, index: Option<usize>) -> Event {
        Event::Part(Part { piece: Piece::Item(item), at: index })
    }

    fn message(id: &str, text: &str) -> Value {
        json!({"type": "message", "id": id, "content": [{"type": "output_text", "text": text}]})
    }

    #[test]
    fn a_stream_that_carried_only_the_done_sentinel_fails_as_a_broken_connection() {
        let (live, ended) = folded(Vec::new());

        assert!(live.is_empty());
        let err = ended.expect_err("no terminal event, no turn");
        assert_eq!(err.cause(), Cause::Connect);
        assert!(err.to_string().contains(NO_TERMINAL_EVENT), "{err}");
    }

    #[test]
    fn a_stream_read_no_further_still_hands_over_what_arrived_as_canonical_text_items() {
        let mut reply = Fold::new("m", TAG);
        for event in [
            Event::Live(Live::Text("first. ".into())),
            at(message("msg_1", "first. "), Some(0)),
            Event::Live(Live::Reasoning("hmm".into())),
            Event::Live(Live::Text("partial".into())),
        ] {
            reply.push(event).expect("not an error");
        }

        let partial = reply.partial();
        assert_eq!(
            partial.reply.items,
            vec![Reply::text_item("first. "), Reply::text_item("partial")]
        );
        assert_eq!(partial.reply.stop, Stop::Aborted);
        assert!(!partial.truncated());
        assert_eq!(partial.usage(), None);
        assert_eq!(partial.failure(), None);
    }

    #[test]
    fn parts_follow_their_output_index_and_a_part_with_no_index_goes_last() {
        let (_, ended) = folded(vec![
            at(Reply::text_item("none"), None),
            at(Reply::text_item("two"), Some(2)),
            at(Reply::text_item("zero"), Some(0)),
            Event::Ended(Finish::Stop),
        ]);

        let turn = ended.expect("a terminal event arrived");
        assert_eq!(turn.reply.text(), "zerotwonone");
    }

    #[test]
    fn closed_parts_keep_their_provider_items_and_a_cut_call_stays_out_of_them() {
        let cut = ToolUse { id: "call_2".into(), ..read_a_txt() };
        let (_, ended) = folded(vec![
            at(message("msg_0", "kept"), Some(0)),
            Event::Part(Part { at: Some(1), ..Part::cut_call(cut) }),
            at(message("msg_2", "after"), Some(2)),
            Event::Ended(Finish::Length),
        ]);

        let turn = ended.expect("a terminal event arrived");
        assert_eq!(turn.reply.items, vec![message("msg_0", "kept"), message("msg_2", "after")]);
        assert_eq!(turn.cut_calls().len(), 1);
    }
}
