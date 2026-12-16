use std::collections::BTreeMap;
use std::sync::Arc;

use super::clear::{CLEARED_OUTPUT, NEVER_CLEAR_UNDER_TOKENS};
use super::estimate::{tokens_of, BYTES_PER_TOKEN};
use crate::agent::history::{History, Message, UserPart};

pub(super) const TRIM_AT_LEAST_TOKENS: u64 = NEVER_CLEAR_UNDER_TOKENS;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Trimming {
    targets: BTreeMap<usize, Vec<usize>>,
    cap: u64,
    pub(crate) results: usize,
    pub(crate) tokens: u64,
}

fn marker(cut: usize) -> String {
    format!(
        "\n[{cut} bytes cut here to fit the context window; call the tool again more narrowly \
         to see them]\n"
    )
}

pub(super) fn shortened(text: &str, cap: u64) -> String {
    let budget = usize::try_from(cap).unwrap_or(usize::MAX).saturating_mul(BYTES_PER_TOKEN);
    if text.len() <= budget {
        return text.to_owned();
    }
    let side = budget.saturating_sub(marker(text.len()).len()) / 2;
    let head = text.floor_char_boundary(side);
    let tail = text.ceil_char_boundary(text.len() - side);
    format!("{}{}{}", &text[..head], marker(tail - head), &text[tail..])
}

fn saved(sizes: &[u64], cap: u64) -> u64 {
    sizes.iter().map(|size| size.saturating_sub(cap)).sum()
}

pub(super) fn cap_for(sizes: &[u64], excess: u64) -> u64 {
    let mut low = NEVER_CLEAR_UNDER_TOKENS;
    let mut high = sizes.iter().copied().max().unwrap_or(low).max(low);
    if saved(sizes, low) < excess {
        return low;
    }
    while low < high {
        let mid = low + (high - low).div_ceil(2);
        if saved(sizes, mid) >= excess {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    low
}

fn newest_results(messages: &[Arc<Message>]) -> Vec<(usize, usize, u64)> {
    let trailing = messages.iter().enumerate().rev().map_while(|(at, message)| match &**message {
        Message::User(user) => Some((at, user)),
        Message::Reply(_) => None,
    });
    let mut found = Vec::new();
    for (at, user) in trailing {
        for (part_at, part) in user.parts.iter().enumerate() {
            if let UserPart::Result { text, .. } = part {
                if text != CLEARED_OUTPUT {
                    found.push((at, part_at, tokens_of(text)));
                }
            }
        }
    }
    found
}

impl Trimming {
    pub(super) fn plan(messages: &[Arc<Message>], excess: u64) -> Self {
        let found = newest_results(messages);
        let sizes: Vec<u64> = found.iter().map(|(_, _, tokens)| *tokens).collect();
        let cap = cap_for(&sizes, excess);
        let mut trimming = Self { cap, ..Self::default() };
        for (at, part_at, tokens) in found.into_iter().filter(|(_, _, tokens)| *tokens > cap) {
            trimming.targets.entry(at).or_default().push(part_at);
            trimming.results += 1;
            trimming.tokens += tokens - cap;
        }
        trimming
    }

    pub(super) fn apply(&self, history: &mut History) {
        let mut at = 0;
        history.edit(|message| {
            let parts = self.targets.get(&at);
            at += 1;
            let (Message::User(user), Some(parts)) = (message, parts) else { return None };
            let mut trimmed = user.clone();
            for part in parts {
                if let Some(UserPart::Result { text, .. }) = trimmed.parts.get_mut(*part) {
                    *text = shortened(text, self.cap);
                }
            }
            Some(Message::User(trimmed))
        });
    }
}
