use std::ops::Range;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::message::{Message, Stop};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Halt {
    Stopped,
    Kept,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    Pushed(Arc<Message>),
    Spliced { from: usize, to: usize, with: Vec<Arc<Message>> },
    Edited { at: usize, with: Arc<Message> },
    Halted(Option<Halt>),
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub at: usize,
    pub error: String,
}

pub(crate) fn splice_failures(failures: &mut Vec<Failure>, from: usize, to: usize, added: usize) {
    failures.retain(|failure| failure.at <= from || failure.at > to);
    for failure in failures.iter_mut().filter(|failure| failure.at > to) {
        failure.at = failure.at - (to - from) + added;
    }
}

#[derive(Debug, Clone, Default)]
pub struct History {
    messages: Vec<Arc<Message>>,
    halted: Option<Halt>,
    failures: Vec<Failure>,
    unsaved: Vec<Change>,
}

impl History {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_messages(messages: impl IntoIterator<Item = Message>) -> Self {
        Self { messages: messages.into_iter().map(Arc::new).collect(), ..Self::default() }
    }

    pub(crate) fn restored(
        messages: Vec<Arc<Message>>,
        halted: Option<Halt>,
        failures: Vec<Failure>,
    ) -> Self {
        Self { messages, halted, failures, unsaved: Vec::new() }
    }

    pub fn messages(&self) -> &[Arc<Message>] {
        &self.messages
    }

    pub fn len(&self) -> usize {
        self.messages.len()
    }

    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    pub fn halted(&self) -> Option<Halt> {
        self.halted
    }

    pub fn failures(&self) -> &[Failure] {
        &self.failures
    }

    pub fn push(&mut self, message: impl Into<Arc<Message>>) {
        let message = message.into();
        self.messages.push(Arc::clone(&message));
        self.unsaved.push(Change::Pushed(message));
        self.clear_halt();
    }

    pub fn splice(&mut self, range: Range<usize>, with: Vec<Arc<Message>>) {
        let to = range.end.min(self.messages.len());
        let from = range.start.min(to);
        if from == to && with.is_empty() {
            return;
        }
        let reaches_the_end = to == self.messages.len();
        self.messages.splice(from..to, with.iter().cloned());
        splice_failures(&mut self.failures, from, to, with.len());
        self.unsaved.push(Change::Spliced { from, to, with });
        if reaches_the_end {
            self.clear_halt();
        }
    }

    pub fn edit(&mut self, mut edit: impl FnMut(&Message) -> Option<Message>) -> Vec<usize> {
        let mut edited = Vec::new();
        for (at, held) in self.messages.iter_mut().enumerate() {
            let Some(message) = edit(held) else { continue };
            *held = Arc::new(message);
            self.unsaved.push(Change::Edited { at, with: Arc::clone(held) });
            edited.push(at);
        }
        edited
    }

    pub fn awaits_model(&self) -> bool {
        let read = self.messages.iter().rev().find(
            |message| !matches!(&***message, Message::Reply(reply) if reply.stop == Stop::Aborted),
        );
        self.halted.is_none() && matches!(read.map(|message| &**message), Some(Message::User(_)))
    }

    pub fn halt(&mut self, halt: Halt) -> bool {
        let halts = self.awaits_model();
        if halts {
            self.halted = Some(halt);
            self.unsaved.push(Change::Halted(Some(halt)));
        }
        halts
    }

    pub fn fail(&mut self, error: String) {
        self.failures.push(Failure { at: self.messages.len(), error: error.clone() });
        self.unsaved.push(Change::Failed(error));
    }

    pub fn take_unsaved(&mut self) -> Vec<Change> {
        std::mem::take(&mut self.unsaved)
    }

    fn clear_halt(&mut self) {
        if self.halted.take().is_some() {
            self.unsaved.push(Change::Halted(None));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::history::Reply;

    fn aborted() -> Message {
        Message::Reply(Reply { stop: Stop::Aborted, ..Reply::said("m", "half") })
    }

    #[test]
    fn a_history_halts_only_while_the_model_owes_an_answer_and_an_aborted_reply_is_no_answer() {
        let cases: [(&str, Vec<Message>, bool); 5] = [
            ("empty", vec![], false),
            ("a request", vec![Message::user("go")], true),
            (
                "an answered request",
                vec![Message::user("go"), Message::Reply(Reply::said("m", "ok"))],
                false,
            ),
            ("a request with an aborted reply", vec![Message::user("go"), aborted()], true),
            (
                "a note after an aborted reply",
                vec![Message::user("go"), aborted(), Message::note("n")],
                true,
            ),
        ];
        for (label, messages, halts) in cases {
            let mut history = History::from_messages(messages);
            assert_eq!(history.halt(Halt::Kept), halts, "{label}");
            assert_eq!(history.halted(), halts.then_some(Halt::Kept), "{label}");
            assert!(!history.halt(Halt::Stopped), "{label}: a halted history halts no further");
        }
    }

    #[test]
    fn a_push_or_a_splice_reaching_the_end_clears_the_halt_but_a_splice_short_of_it_does_not() {
        let mut history = History::from_messages([Message::user("a"), Message::user("b")]);
        history.halt(Halt::Stopped);
        history.splice(0..1, vec![Arc::new(Message::note("summary"))]);
        assert_eq!(history.halted(), Some(Halt::Stopped));
        history.splice(1..2, vec![Arc::new(Message::user("B"))]);
        assert_eq!(history.halted(), None);
        history.halt(Halt::Kept);
        history.push(Message::user("c"));
        assert_eq!(history.halted(), None);
    }

    #[test]
    fn every_change_waits_in_the_outbox_in_order_until_taken() {
        let mut history = History::new();
        let first = Arc::new(Message::user("look"));
        history.push(Arc::clone(&first));
        history.halt(Halt::Stopped);
        let edited = history
            .edit(|message| matches!(message, Message::User(_)).then(|| Message::user("LOOK")));
        assert_eq!(edited, [0]);
        let summary = Arc::new(Message::note("summary"));
        history.splice(0..1, vec![Arc::clone(&summary)]);
        let changes = history.take_unsaved();
        assert_eq!(
            changes,
            [
                Change::Pushed(first),
                Change::Halted(Some(Halt::Stopped)),
                Change::Edited { at: 0, with: Arc::new(Message::user("LOOK")) },
                Change::Spliced { from: 0, to: 1, with: vec![summary] },
                Change::Halted(None),
            ]
        );
        assert!(history.take_unsaved().is_empty());
    }

    #[test]
    fn a_failure_sits_after_the_messages_held_when_it_happened_and_waits_in_the_outbox() {
        let mut history = History::from_messages([Message::user("go")]);
        history.fail("boom".into());
        history.push(Message::user("again"));
        assert_eq!(history.failures(), [Failure { at: 1, error: "boom".into() }]);
        assert_eq!(
            history.take_unsaved(),
            [Change::Failed("boom".into()), Change::Pushed(Arc::new(Message::user("again")))]
        );
    }

    #[test]
    fn a_splice_keeps_failures_before_it_drops_those_ending_a_replaced_turn_and_moves_the_rest() {
        let cases: [(&str, usize, usize, usize, Vec<usize>); 4] = [
            ("a summary replacing the first two", 0, 2, 1, vec![3]),
            ("a summary replacing the middle", 1, 3, 1, vec![1, 3]),
            ("an insertion at a failure", 1, 1, 2, vec![1, 4, 6]),
            ("everything removed", 0, 4, 0, vec![]),
        ];
        for (label, from, to, added, want) in cases {
            let mut failures: Vec<Failure> =
                [1, 2, 4].into_iter().map(|at| Failure { at, error: "e".into() }).collect();
            splice_failures(&mut failures, from, to, added);
            let at: Vec<usize> = failures.iter().map(|failure| failure.at).collect();
            assert_eq!(at, want, "{label}");
        }
    }

    #[test]
    fn a_splice_is_clamped_to_the_history_and_an_empty_one_changes_nothing() {
        let mut history = History::from_messages([Message::user("a")]);
        history.splice(5..9, Vec::new());
        assert!(history.take_unsaved().is_empty());
        history.splice(0..9, Vec::new());
        assert!(history.is_empty());
        assert_eq!(history.take_unsaved(), [Change::Spliced { from: 0, to: 1, with: Vec::new() }]);
    }
}
