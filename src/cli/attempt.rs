use crate::agent::AgentEvent;

pub(crate) const ABANDONED_REPLY_NOTE: &str =
    "The reply was cut off mid-stream and restarts from the beginning.";

#[derive(Debug, Default)]
pub(crate) struct StreamedAttempt {
    text_bytes: usize,
}

impl StreamedAttempt {
    pub(crate) fn abandoned_text_bytes(&mut self, event: &AgentEvent) -> Option<usize> {
        match event {
            AgentEvent::TextDelta(text) => {
                self.text_bytes += text.len();
                None
            }
            AgentEvent::ReasoningDelta(_) | AgentEvent::Received { .. } => None,
            AgentEvent::Retrying { .. } => {
                Some(std::mem::take(&mut self.text_bytes)).filter(|n| *n > 0)
            }
            _ => {
                self.text_bytes = 0;
                None
            }
        }
    }
}

pub(crate) fn drop_tail(text: &mut String, bytes: usize) {
    text.truncate(text.len().saturating_sub(bytes));
}

pub(crate) fn retry_note(attempt: u32, delay_ms: u64, reason: &str) -> String {
    format!(
        "Request failed transiently, retrying (attempt {attempt}, waiting {delay_ms} ms): {reason}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn retrying() -> AgentEvent {
        AgentEvent::Retrying { attempt: 1, delay_ms: 0, reason: None }
    }

    fn tool_started() -> AgentEvent {
        AgentEvent::ToolCallStarted {
            id: "t1".into(),
            name: "read".into(),
            summary: "Read a.rs".into(),
            arguments: serde_json::Value::Null,
        }
    }

    #[test]
    fn a_retry_abandons_exactly_the_text_streamed_since_the_attempt_began() {
        let text = |s: &str| AgentEvent::TextDelta(s.into());
        let received = || AgentEvent::Received { bytes: 7 };
        let table: [(&str, Vec<AgentEvent>, Option<usize>); 8] = [
            ("nothing streamed", vec![], None),
            ("one attempt", vec![text("ab"), text("cd")], Some(4)),
            (
                "reasoning is not text",
                vec![text("ab"), AgentEvent::ReasoningDelta("x".into())],
                Some(2),
            ),
            ("an earlier step's text survives a tool call", vec![text("ab"), tool_started()], None),
            (
                "text after the tool call is this attempt's",
                vec![text("ab"), tool_started(), text("é")],
                Some(2),
            ),
            ("a second retry starts from zero", vec![text("ab"), retrying()], None),
            ("a frame with no text keeps the count", vec![text("ab"), received()], Some(2)),
            (
                "text on both sides of a received frame adds up",
                vec![text("ab"), received(), text("cd"), received()],
                Some(4),
            ),
        ];
        for (case, events, expected) in table {
            let mut attempt = StreamedAttempt::default();
            for event in &events {
                attempt.abandoned_text_bytes(event);
            }
            assert_eq!(attempt.abandoned_text_bytes(&retrying()), expected, "{case}");
        }
    }

    #[test]
    fn dropping_more_than_the_text_holds_empties_it_without_panicking() {
        let mut text = "abc".to_string();
        drop_tail(&mut text, 2);
        assert_eq!(text, "a");
        drop_tail(&mut text, 9);
        assert_eq!(text, "");
    }
}
