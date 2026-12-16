use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;

use crate::agent::history::{item_text, part_texts, raw_arguments, Message, Usage, UserPart};
use crate::agent::ToolDefinition;

pub(super) const BYTES_PER_TOKEN: usize = 4;

const MESSAGE_OVERHEAD_TOKENS: u64 = 4;

pub(super) const IMAGE_TOKENS: u64 = 1_200;

pub(super) fn tokens_of(text: &str) -> u64 {
    text.len().div_ceil(BYTES_PER_TOKEN) as u64
}

fn part_tokens(part: &UserPart) -> u64 {
    match part {
        UserPart::Text(text) | UserPart::Result { text, .. } => tokens_of(text),
        UserPart::Image(_) => IMAGE_TOKENS,
    }
}

fn item_tokens(item: &serde_json::Value) -> u64 {
    if let Some(text) = item_text(item) {
        return tokens_of(&text);
    }
    match item.get("type").and_then(serde_json::Value::as_str) {
        Some("reasoning") => {
            let tokens = |key| part_texts(item, key).into_iter().map(tokens_of).sum::<u64>();
            tokens("summary").max(tokens("content"))
        }
        Some("function_call") => {
            let name = item.get("name").and_then(serde_json::Value::as_str).unwrap_or_default();
            tokens_of(name) + tokens_of(&raw_arguments(item))
        }
        _ => tokens_of(&item.to_string()),
    }
}

pub(super) fn message_tokens(message: &Message) -> u64 {
    let content: u64 = match message {
        Message::User(user) => user.parts.iter().map(part_tokens).sum(),
        Message::Reply(reply) => reply.items.iter().map(item_tokens).sum(),
    };
    content + MESSAGE_OVERHEAD_TOKENS
}

pub(super) fn messages_tokens(messages: &[Arc<Message>]) -> u64 {
    messages.iter().map(|message| message_tokens(message)).sum()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Prefix {
    fingerprint: u64,
    pub(super) tokens: u64,
}

impl Prefix {
    pub(crate) fn of(model: &str, system: &str, tools: &[ToolDefinition]) -> Self {
        let mut hasher = DefaultHasher::new();
        (model, system).hash(&mut hasher);
        let mut tokens = match system.is_empty() {
            true => 0,
            false => tokens_of(system) + MESSAGE_OVERHEAD_TOKENS,
        };
        for tool in tools {
            let parameters = tool.parameters.to_string();
            (&tool.name, &tool.description, &parameters).hash(&mut hasher);
            let bytes = tool.name.len() + tool.description.len() + parameters.len();
            tokens += bytes.div_ceil(BYTES_PER_TOKEN) as u64 + MESSAGE_OVERHEAD_TOKENS;
        }
        Self { fingerprint: hasher.finish(), tokens }
    }
}

fn held(messages: &[Arc<Message>]) -> u64 {
    let mut hasher = DefaultHasher::new();
    for message in messages {
        Arc::as_ptr(message).hash(&mut hasher);
    }
    hasher.finish()
}

fn context_tokens(usage: &Usage) -> Option<u64> {
    usage
        .total_tokens
        .or_else(|| Some(usage.input_tokens?.saturating_add(usage.output_tokens.unwrap_or(0))))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Anchor {
    reported: u64,
    at: usize,
    prefix: u64,
    held: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Ledger {
    anchor: Option<Anchor>,
}

impl Ledger {
    pub(super) fn estimate(&self, prefix: &Prefix, messages: &[Arc<Message>]) -> u64 {
        let anchored = self.anchor.filter(|anchor| {
            anchor.prefix == prefix.fingerprint
                && anchor.at < messages.len()
                && anchor.held == held(&messages[..=anchor.at])
        });
        match anchored {
            Some(anchor) => {
                anchor.reported.saturating_add(messages_tokens(&messages[anchor.at + 1..]))
            }
            None => prefix.tokens + messages_tokens(messages),
        }
    }

    pub(super) fn replied(
        &mut self,
        usage: Option<&Usage>,
        prefix: &Prefix,
        messages: &[Arc<Message>],
    ) {
        let reported = usage.and_then(context_tokens);
        self.anchor = reported.zip(messages.len().checked_sub(1)).map(|(reported, at)| Anchor {
            reported,
            at,
            prefix: prefix.fingerprint,
            held: held(&messages[..=at]),
        });
    }

    pub(super) fn forget(&mut self) {
        self.anchor = None;
    }
}
