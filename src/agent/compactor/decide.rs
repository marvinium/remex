use std::sync::Arc;

use super::clear::Clearing;
use super::estimate::{messages_tokens, Ledger, Prefix};
use super::limits::Limits;
use super::summary::{accepted, Applied, Refused, Summary};
use super::trim::{Trimming, TRIM_AT_LEAST_TOKENS};
use crate::agent::history::{History, Message, Usage};
use crate::agent::Turn;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Compactor {
    ledger: Ledger,
    summary_tried: bool,
    overflowed_at: Option<u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Step {
    Send { max_tokens: u64 },
    Clear(Clearing),
    Summarize(Summary),
    Trim(Trimming),
}

impl Compactor {
    pub(crate) fn decide(
        &self,
        prefix: &Prefix,
        messages: &[Arc<Message>],
        limits: Limits,
    ) -> Step {
        let used = self.gauged(self.ledger.estimate(prefix, messages), limits);
        if limits.over_threshold(used) && !self.summary_tried {
            let clearing = Clearing::plan(messages, limits.keep_recent());
            if clearing.results > 0 {
                return Step::Clear(clearing);
            }
            if let Some(summary) = Summary::in_place(messages, limits, prefix) {
                return Step::Summarize(summary);
            }
        }
        let excess = self.counted(limits.unfit(used), limits);
        if excess >= TRIM_AT_LEAST_TOKENS {
            let trimming = Trimming::plan(messages, excess);
            if trimming.results > 0 {
                return Step::Trim(trimming);
            }
        }
        let room = limits.output_room(used);
        Step::Send { max_tokens: if room > 0 { room } else { limits.max_output } }
    }

    pub(crate) fn clear(&mut self, history: &mut History, clearing: &Clearing) {
        clearing.apply(history);
        self.ledger.forget();
    }

    fn undercount(&self, limits: Limits) -> Option<u64> {
        self.overflowed_at.filter(|counted| (1..limits.window).contains(counted))
    }

    fn gauged(&self, estimate: u64, limits: Limits) -> u64 {
        match self.undercount(limits) {
            Some(counted) => estimate.saturating_mul(limits.window).div_ceil(counted),
            None => estimate,
        }
    }

    fn counted(&self, gauged: u64, limits: Limits) -> u64 {
        match self.undercount(limits) {
            Some(counted) => gauged.saturating_mul(counted).div_ceil(limits.window),
            None => gauged,
        }
    }

    pub(crate) fn trim(&mut self, history: &mut History, trimming: &Trimming) {
        trimming.apply(history);
    }

    pub(crate) fn trims_after_overflow(&self, messages: &[Arc<Message>], limits: Limits) -> bool {
        let gauged = self.gauged(messages_tokens(messages), limits);
        let excess = self.counted(limits.unfit(gauged), limits);
        let worth = excess >= TRIM_AT_LEAST_TOKENS;
        self.overflowed_at.is_some() && worth && Trimming::plan(messages, excess).results > 0
    }

    pub(crate) fn overflowed(
        &mut self,
        messages: &[Arc<Message>],
        limits: Limits,
    ) -> Option<Summary> {
        self.overflowed_at = Some(messages_tokens(messages));
        if self.summary_tried {
            return None;
        }
        Summary::after_overflow(messages, limits)
    }

    pub(crate) fn summarized(
        &mut self,
        history: &mut History,
        summary: Summary,
        reply: Option<&Turn>,
    ) -> Result<Applied, Refused> {
        let checkpoint = reply.ok_or(Refused::Unanswered).and_then(accepted);
        self.summary_tried = true;
        let applied = summary.apply(history, checkpoint?);
        self.ledger.forget();
        Ok(applied)
    }

    pub(crate) fn replied(
        &mut self,
        usage: Option<&Usage>,
        prefix: &Prefix,
        messages: &[Arc<Message>],
    ) {
        self.ledger.replied(usage, prefix, messages);
        self.summary_tried = false;
        self.overflowed_at = None;
    }

    pub(crate) fn turn_started(&mut self) {
        self.summary_tried = false;
        self.overflowed_at = None;
    }
}
