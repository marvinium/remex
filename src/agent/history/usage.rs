use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageTotals {
    pub tokens: Usage,
    pub calls: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionUsage {
    pub last: Usage,
    pub totals: UsageTotals,
}

impl Usage {
    pub fn is_reported(&self) -> bool {
        *self != Self::default()
    }

    fn add(&mut self, other: &Usage) {
        let sum = |lhs: Option<u64>, rhs: Option<u64>| match (lhs, rhs) {
            (None, None) => None,
            (lhs, rhs) => Some(lhs.unwrap_or(0).saturating_add(rhs.unwrap_or(0))),
        };
        self.input_tokens = sum(self.input_tokens, other.input_tokens);
        self.output_tokens = sum(self.output_tokens, other.output_tokens);
        self.total_tokens = sum(self.total_tokens, other.total_tokens);
        self.cached_input_tokens = sum(self.cached_input_tokens, other.cached_input_tokens);
        self.cache_creation_input_tokens =
            sum(self.cache_creation_input_tokens, other.cache_creation_input_tokens);
        self.reasoning_tokens = sum(self.reasoning_tokens, other.reasoning_tokens);
    }
}

impl SessionUsage {
    pub fn record(&mut self, usage: &Usage) {
        self.last = *usage;
        self.totals.calls += 1;
        self.totals.tokens.add(usage);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reported(input: u64, output: u64, cached: u64) -> Usage {
        Usage {
            input_tokens: Some(input),
            output_tokens: Some(output),
            cached_input_tokens: Some(cached),
            ..Usage::default()
        }
    }

    #[test]
    fn recording_a_reply_sets_the_last_request_and_adds_to_the_running_totals() {
        let mut usage = SessionUsage::default();
        usage.record(&reported(100, 20, 80));
        usage.record(&reported(150, 30, 120));
        assert_eq!(usage.last.input_tokens, Some(150));
        assert_eq!(usage.totals.tokens.input_tokens, Some(250));
        assert_eq!(usage.totals.tokens.output_tokens, Some(50));
        assert_eq!(usage.totals.tokens.cached_input_tokens, Some(200));
        assert_eq!(
            usage.totals.tokens.reasoning_tokens, None,
            "a counter never reported stays unknown"
        );
        assert_eq!(usage.totals.calls, 2);
    }

    #[test]
    fn the_saved_usage_keeps_its_field_names() {
        let mut usage = SessionUsage::default();
        usage.record(&Usage {
            input_tokens: Some(7),
            output_tokens: Some(1),
            total_tokens: Some(8),
            cached_input_tokens: Some(2),
            cache_creation_input_tokens: Some(3),
            reasoning_tokens: Some(4),
        });
        let json = serde_json::to_value(usage).expect("serialize");
        assert_eq!(
            json,
            serde_json::json!({
                "last": {"input_tokens": 7, "output_tokens": 1, "total_tokens": 8,
                    "cached_input_tokens": 2, "cache_creation_input_tokens": 3, "reasoning_tokens": 4},
                "totals": {"tokens": {"input_tokens": 7, "output_tokens": 1, "total_tokens": 8,
                    "cached_input_tokens": 2, "cache_creation_input_tokens": 3, "reasoning_tokens": 4},
                    "calls": 1},
            })
        );
        assert_eq!(serde_json::from_value::<SessionUsage>(json).expect("deserialize"), usage);
    }
}
