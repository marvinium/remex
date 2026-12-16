const ASSUMED_WINDOW_TOKENS: u64 = 1_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Limits {
    pub(crate) window: u64,
    pub(crate) max_output: u64,
}

impl Limits {
    pub(crate) fn new(window: Option<u64>, max_output: u64) -> Self {
        Self { window: window.unwrap_or(ASSUMED_WINDOW_TOKENS), max_output }
    }
}

pub(super) const RESERVE_TOKENS: u64 = 16_384;

const OUTPUT_MARGIN_TOKENS: u64 = 4_096;

const SUMMARY_TOKENS: u64 = 32_000;

const KEEP_RECENT_TOKENS: u64 = 20_000;

const KEPT_SHARE_OF_WINDOW: u64 = 4;

impl Limits {
    pub(super) fn output_room(self, estimate: u64) -> u64 {
        let left = self.window.saturating_sub(estimate.saturating_add(OUTPUT_MARGIN_TOKENS));
        left.min(self.max_output)
    }

    pub(super) fn over_threshold(self, estimate: u64) -> bool {
        estimate > self.window.saturating_sub(RESERVE_TOKENS) || self.output_room(estimate) == 0
    }

    pub(super) fn unfit(self, estimate: u64) -> u64 {
        if self.output_room(estimate) > 0 {
            return 0;
        }
        let answer = RESERVE_TOKENS.min(self.window / KEPT_SHARE_OF_WINDOW);
        estimate.saturating_sub(self.window.saturating_sub(answer))
    }

    pub(super) fn summary_tokens(self) -> u64 {
        SUMMARY_TOKENS.min(self.max_output)
    }

    pub(super) fn keep_recent(self) -> u64 {
        KEEP_RECENT_TOKENS.min(self.window / KEPT_SHARE_OF_WINDOW)
    }
}
