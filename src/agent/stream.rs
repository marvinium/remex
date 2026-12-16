use std::pin::Pin;

use futures::{Stream, StreamExt};

use crate::agent::backend::ToolUse;
use crate::agent::error::BackendError;
use crate::agent::history::{Reply, Usage};
use crate::agent::responses::reply::{Event, Fold};

const CONTENT_FILTER: &str = "content_filter";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Live {
    Text(String),
    Reasoning(String),
    Progress { bytes: usize },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Finish {
    Stop,
    Length,
    ContentFilter,
    Other(String),
}

#[derive(Debug)]
pub struct Turn {
    pub reply: Reply,
    pub usage: Option<Usage>,
    pub finish: Finish,
    pub cut_calls: Vec<ToolUse>,
}

impl Turn {
    pub(crate) fn ended(
        reply: Reply,
        usage: Option<Usage>,
        finish: Finish,
        cut_calls: Vec<ToolUse>,
    ) -> Self {
        Self { reply, usage, finish, cut_calls }
    }

    pub fn tool_uses(&self) -> Vec<ToolUse> {
        self.reply.calls()
    }

    pub fn cut_calls(&self) -> Vec<ToolUse> {
        self.cut_calls.clone()
    }

    pub fn usage(&self) -> Option<Usage> {
        self.usage
    }

    pub fn truncated(&self) -> bool {
        self.finish == Finish::Length
    }

    pub fn reply(&self) -> Option<Reply> {
        let mut reply = self.reply.clone();
        reply.items.extend(self.cut_calls.iter().map(Reply::call_item));
        (!reply.items.is_empty()).then_some(reply)
    }

    pub fn spoke(&self) -> bool {
        !self.reply.text().trim().is_empty()
    }

    pub fn answered(&self) -> bool {
        !self.reply.text().is_empty() || self.called()
    }

    pub fn failure(&self) -> Option<String> {
        let reason = match &self.finish {
            Finish::Stop | Finish::Length => return None,
            Finish::ContentFilter => CONTENT_FILTER,
            Finish::Other(reason) => reason.as_str(),
        };
        let ended = format!("the provider ended the turn with {reason}");
        Some(match (self.called(), self.answered()) {
            (true, _) => format!("{ended}; none of its tool calls ran"),
            (false, true) => ended,
            (false, false) => format!("{ended} before any answer"),
        })
    }

    fn called(&self) -> bool {
        !self.tool_uses().is_empty() || !self.cut_calls.is_empty()
    }
}

pub(crate) type Events = Pin<Box<dyn Stream<Item = Event> + Send>>;

pub struct BackendStream {
    events: Events,
    reply: Box<Fold>,
    failure: Option<BackendError>,
    drained: bool,
}

impl BackendStream {
    pub(crate) fn new(events: Events, reply: Fold) -> Self {
        Self { events, reply: Box::new(reply), failure: None, drained: false }
    }

    pub async fn next(&mut self) -> Option<Result<Live, BackendError>> {
        if self.drained || self.failure.is_some() || self.reply.ended() {
            return None;
        }
        let Some(event) = self.events.next().await else {
            self.drained = true;
            return None;
        };
        match self.reply.push(event) {
            Ok(live) => Some(Ok(live)),
            Err(err) => {
                self.failure = Some(err.clone());
                Some(Err(err))
            }
        }
    }

    pub async fn finish(mut self) -> Result<Turn, BackendError> {
        while let Some(item) = self.next().await {
            item?;
        }
        match self.failure.take() {
            Some(err) => Err(err),
            None => self.reply.finish(),
        }
    }

    pub fn partial(&self) -> Turn {
        self.reply.partial()
    }

    #[cfg(test)]
    pub(crate) async fn drain(mut self) -> (Vec<Live>, Result<Turn, BackendError>) {
        let mut live = Vec::new();
        while let Some(Ok(item)) = self.next().await {
            live.push(item);
        }
        (live, self.finish().await)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::history::Stop;

    fn turn(finish: Finish, items: Vec<serde_json::Value>, cut: Vec<ToolUse>) -> Turn {
        Turn::ended(Reply { model: "m".into(), items, stop: Stop::Done }, None, finish, cut)
    }

    fn read() -> ToolUse {
        ToolUse { id: "c1".into(), name: "read".into(), arguments: serde_json::json!({}) }
    }

    #[test]
    fn a_turn_fails_only_when_the_provider_filtered_it_or_ended_it_for_another_reason() {
        let said = || vec![Reply::text_item("hi")];
        let cases = [
            ("a natural stop", turn(Finish::Stop, said(), vec![]), None),
            ("the output limit", turn(Finish::Length, said(), vec![]), None),
            (
                "filtered with an answer",
                turn(Finish::ContentFilter, said(), vec![]),
                Some("the provider ended the turn with content_filter"),
            ),
            (
                "filtered with nothing said",
                turn(Finish::ContentFilter, vec![], vec![]),
                Some("the provider ended the turn with content_filter before any answer"),
            ),
            (
                "another reason with a call",
                turn(Finish::Other("guardrail".into()), vec![Reply::call_item(&read())], vec![]),
                Some("the provider ended the turn with guardrail; none of its tool calls ran"),
            ),
            (
                "another reason with a cut call",
                turn(Finish::Other("guardrail".into()), vec![], vec![read()]),
                Some("the provider ended the turn with guardrail; none of its tool calls ran"),
            ),
        ];
        for (label, turn, failure) in cases {
            assert_eq!(turn.failure().as_deref(), failure, "{label}");
        }
    }

    #[test]
    fn a_turn_with_no_items_holds_no_reply_to_record() {
        assert!(turn(Finish::Stop, vec![], vec![]).reply().is_none());
        assert!(turn(Finish::Stop, vec![Reply::text_item("")], vec![]).reply().is_some());
    }

    #[test]
    fn the_reply_to_record_ends_with_its_cut_calls_so_the_results_answering_them_pair() {
        let said = Reply::text_item("writing");
        let recorded = turn(Finish::Length, vec![said.clone()], vec![read()]).reply();
        let items = recorded.expect("a reply").items;
        assert_eq!(items, vec![said, Reply::call_item(&read())]);
        let cut_alone = turn(Finish::Length, vec![], vec![read()]).reply().expect("a reply");
        assert_eq!(cut_alone.calls(), vec![read()]);
    }

    #[test]
    fn a_turn_speaks_with_visible_text_and_answers_with_any_text_or_call() {
        let cases = [
            ("blank text", turn(Finish::Stop, vec![Reply::text_item(" ")], vec![]), false, true),
            ("text", turn(Finish::Stop, vec![Reply::text_item("hi")], vec![]), true, true),
            ("a call", turn(Finish::Stop, vec![Reply::call_item(&read())], vec![]), false, true),
            ("a cut call", turn(Finish::Length, vec![], vec![read()]), false, true),
            ("nothing", turn(Finish::Stop, vec![], vec![]), false, false),
        ];
        for (label, turn, spoke, answered) in cases {
            assert_eq!((turn.spoke(), turn.answered()), (spoke, answered), "{label}");
        }
    }
}
