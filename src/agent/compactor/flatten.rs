use std::sync::Arc;

use super::limits::{Limits, RESERVE_TOKENS};
use super::summary::{within, Ask, FORMAT, INITIAL, SYSTEM, UPDATE};
use crate::agent::history::{
    item_call, item_text, part_texts, raw_arguments, Author, Message, UserPart,
};

const SNIPPET_CHARS: usize = 2_000;

const AFTER_OVERFLOW_SHARE: u64 = 2;

const CHARS_PER_TOKEN_IN_CODE: u64 = 3;

const SUMMARY_SEPARATOR: &str = "\n\n";

fn snippet(text: &str) -> String {
    match text.char_indices().nth(SNIPPET_CHARS) {
        Some((end, _)) => format!("{}\n[{} more characters cut]", &text[..end], text.len() - end),
        None => text.to_owned(),
    }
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
