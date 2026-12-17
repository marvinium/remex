use std::sync::Arc;

use super::limits::{Limits, RESERVE_TOKENS};
use super::summary::{within, Ask, FORMAT, INITIAL, SYSTEM, UPDATE};
use crate::agent::history::{
    item_call, item_text, part_texts, raw_arguments, Author, Message, UserPart,
};

const SNIPPET_HEAD_CHARS: usize = 1_000;

const SNIPPET_TAIL_CHARS: usize = 1_000;

const AFTER_OVERFLOW_SHARE: u64 = 2;

const CHARS_PER_TOKEN_IN_CODE: u64 = 3;

const SUMMARY_SEPARATOR: &str = "\n\n";

fn snippet(text: &str) -> String {
    let chars = text.chars().count();
    let cut = chars.saturating_sub(SNIPPET_HEAD_CHARS + SNIPPET_TAIL_CHARS);
    if cut == 0 {
        return text.to_owned();
    }
    let byte_at = |nth: usize| text.char_indices().nth(nth).map_or(text.len(), |(at, _)| at);
    let head_end = byte_at(SNIPPET_HEAD_CHARS);
    let tail_start = byte_at(SNIPPET_HEAD_CHARS + cut);
    format!("{}\n[{cut} characters cut]\n{}", &text[..head_end], &text[tail_start..])
}

fn keep_end(text: &str, budget: usize) -> String {
    if text.len() <= budget {
        return text.to_owned();
    }
    let start = text.ceil_char_boundary(text.len() - budget);
    format!("[{start} earlier characters cut]\n{}", &text[start..])
}

fn reply_lines(item: &serde_json::Value, lines: &mut Vec<String>) {
    if let Some(text) = item_text(item) {
        lines.push(format!("[Assistant]: {text}"));
    } else if let Some(call) = item_call(item) {
        lines.push(format!(
            "[Assistant tool call]: {}({})",
            call.name,
            snippet(&raw_arguments(item))
        ));
    } else if item.get("type").and_then(serde_json::Value::as_str) == Some("reasoning") {
        let summary = part_texts(item, "summary");
        let texts = if summary.is_empty() { part_texts(item, "content") } else { summary };
        if !texts.is_empty() {
            lines.push(format!("[Assistant thinking]: {}", texts.join(SUMMARY_SEPARATOR)));
        }
    }
}

pub(super) fn flattened(messages: &[Arc<Message>]) -> String {
    let mut lines = Vec::new();
    for message in messages {
        match &**message {
            Message::User(user) => {
                let speaker = match user.author {
                    Author::User => "User",
                    Author::Note => "Note",
                };
                for part in &user.parts {
                    lines.push(match part {
                        UserPart::Text(text) => format!("[{speaker}]: {text}"),
                        UserPart::Image(_) => format!("[{speaker}]: [image]"),
                        UserPart::Result { text, is_error: true, .. } => {
                            format!("[Tool error]: {}", snippet(text))
                        }
                        UserPart::Result { text, .. } => {
                            format!("[Tool result]: {}", snippet(text))
                        }
                    });
                }
            }
            Message::Reply(reply) => {
                reply.items.iter().for_each(|item| reply_lines(item, &mut lines))
            }
        }
    }
    lines.join("\n\n")
}

pub(super) fn overflow_ask(older: &[Arc<Message>], previous: Option<&str>, limits: Limits) -> Ask {
    let read = limits.window / AFTER_OVERFLOW_SHARE;
    let room = read.saturating_sub(RESERVE_TOKENS).max(read / 2);
    let max_tokens = limits.summary_tokens().min(room / 2);
    let chars = room.saturating_sub(max_tokens).saturating_mul(CHARS_PER_TOKEN_IN_CODE);
    let budget = usize::try_from(chars).unwrap_or(usize::MAX);
    let budget = budget.saturating_sub(previous.map_or(0, str::len));
    let conversation = keep_end(&flattened(older), budget);
    let asked = match previous {
        None => INITIAL.to_owned(),
        Some(previous) => {
            format!("<previous-summary>\n{previous}\n</previous-summary>\n\n{UPDATE}")
        }
    };
    let prompt = format!(
        "<conversation>\n{conversation}\n</conversation>\n\n{asked}{FORMAT}{}",
        within(max_tokens)
    );
    Ask::Separate { system: SYSTEM, prompt, max_tokens }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_snippet_keeps_its_first_and_last_thousand_characters_and_counts_what_it_cuts() {
        let ascii_head = "h".repeat(SNIPPET_HEAD_CHARS);
        let ascii_tail = "t".repeat(SNIPPET_TAIL_CHARS);
        let wide_head = "é".repeat(SNIPPET_HEAD_CHARS);
        let wide_tail = "ø".repeat(SNIPPET_TAIL_CHARS);
        let cases: [(String, String); 5] = [
            (String::new(), String::new()),
            ("short".into(), "short".into()),
            (format!("{ascii_head}{ascii_tail}"), format!("{ascii_head}{ascii_tail}")),
            (
                format!("{ascii_head}xyz{ascii_tail}"),
                format!("{ascii_head}\n[3 characters cut]\n{ascii_tail}"),
            ),
            (
                format!("{wide_head}{}{wide_tail}", "日".repeat(7)),
                format!("{wide_head}\n[7 characters cut]\n{wide_tail}"),
            ),
        ];
        for (text, want) in cases {
            assert_eq!(snippet(&text), want, "{} chars", text.chars().count());
        }
    }

    #[test]
    fn an_error_at_the_end_of_a_long_tool_result_reaches_the_summary_prompt() {
        let text = format!("{}error: the build failed", "progress\n".repeat(1_000));
        let result =
            UserPart::Result { call_id: "c1".into(), name: "shell".into(), text, is_error: true };
        let message = Message::User(crate::agent::history::UserMessage {
            author: Author::User,
            parts: vec![result],
        });
        let flat = flattened(&[Arc::new(message)]);
        assert!(flat.starts_with("[Tool error]: progress\n"), "{flat}");
        assert!(flat.ends_with("error: the build failed"), "{flat}");
        assert!(flat.contains(" characters cut]\n"), "{flat}");
    }
}
