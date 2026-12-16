use std::collections::BTreeMap;
use std::sync::Arc;

use super::estimate::tokens_of;
use crate::agent::history::{History, Message, UserPart};

pub(crate) const CLEARED_OUTPUT: &str =
    "[output cleared to make room in the context window; call the tool again if you need it]";

pub(super) const NEVER_CLEAR_UNDER_TOKENS: u64 = 500;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Clearing {
    targets: BTreeMap<usize, Vec<usize>>,
    pub(crate) results: usize,
    pub(crate) tokens: u64,
}

fn clearable(part: &UserPart) -> Option<u64> {
    match part {
        UserPart::Result { text, is_error: false, .. } if text != CLEARED_OUTPUT => {
            Some(tokens_of(text)).filter(|tokens| *tokens >= NEVER_CLEAR_UNDER_TOKENS)
        }
        _ => None,
    }
}

impl Clearing {
    pub(super) fn plan(messages: &[Arc<Message>], keep: u64) -> Self {
        let mut clearing = Self::default();
        let mut kept = 0;
        let answered = messages.iter().rposition(|message| matches!(**message, Message::Reply(_)));
        let Some((_, earlier)) = messages.split_last() else { return clearing };
        for (at, message) in earlier.iter().enumerate().rev() {
            let Message::User(user) = &**message else { continue };
            for (part_at, part) in user.parts.iter().enumerate().rev() {
                let Some(tokens) = clearable(part) else { continue };
                kept += tokens;
                if kept <= keep || answered.is_none_or(|reply| at > reply) {
                    continue;
                }
                clearing.targets.entry(at).or_default().push(part_at);
                clearing.results += 1;
                clearing.tokens += tokens;
            }
        }
        clearing
    }

    pub(super) fn apply(&self, history: &mut History) {
        let mut at = 0;
        history.edit(|message| {
            let parts = self.targets.get(&at);
            at += 1;
            let (Message::User(user), Some(parts)) = (message, parts) else { return None };
            let mut cleared = user.clone();
            for part in parts {
                if let Some(UserPart::Result { text, .. }) = cleared.parts.get_mut(*part) {
                    *text = CLEARED_OUTPUT.to_owned();
                }
            }
            Some(Message::User(cleared))
        });
    }
}
