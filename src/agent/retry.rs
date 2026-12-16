use std::time::{Duration, Instant};

pub const BASE_DELAY: Duration = Duration::from_millis(250);

pub const MAX_DELAY: Duration = Duration::from_secs(30);

pub const RECOVERY_WINDOW: Duration = Duration::from_secs(2 * 60);

pub const STALL_LIMIT: u32 = 3;

pub const STALLED_REASON: &str = "the stream stopped at the same point on every retry";

pub const LONG_RETRY_AFTER_REASON: &str =
    "the provider asked to wait longer than the recovery window";

pub const QUOTA_EXHAUSTED_REASON: &str =
    "the provider account is out of quota; check its plan and billing";

pub const GIVE_UP_REASON: &str = "still failing at the end of the recovery window";

pub const MAX_SIZE_RETRIES: u32 = 2;

const STILL_OVER_WINDOW_REASON: &str = "still over the context window after compacting once";

const STILL_TOO_LARGE_REASON: &str = "the request is still too large after compacting once";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cause {
    Connect,
    Timeout,
    Transient { retry_after: Option<Duration> },
    InvalidRequest,
    ContextOverflow,
    RequestTooLarge,
    ImageRejected,
    ImageInvalid,
    AuthFailed,
    QuotaExhausted,
}

impl Cause {
    pub fn is_permanent(self) -> bool {
        matches!(self, Cause::InvalidRequest | Cause::AuthFailed | Cause::QuotaExhausted)
    }
}

const MIN_PLAUSIBLE_WINDOW: u64 = 1_024;
const MAX_PLAUSIBLE_WINDOW: u64 = 100_000_000;

static WINDOW_IN_OVERFLOW: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(
        r"(?i)(?:maximum (?:context|model|prompt) length (?:is|of)|context (?:window|length) (?:is|of)) ([0-9][0-9,_]*)|> ?([0-9][0-9,_]*) (?:tokens? )?maximum",
    )
    .expect("the overflow window pattern compiles")
});

pub fn window_from_overflow(detail: &str) -> Option<u64> {
    let caps = WINDOW_IN_OVERFLOW.captures(detail)?;
    let digits: String =
        caps.get(1).or(caps.get(2))?.as_str().chars().filter(char::is_ascii_digit).collect();
    digits.parse().ok().filter(|n| (MIN_PLAUSIBLE_WINDOW..=MAX_PLAUSIBLE_WINDOW).contains(n))
}

const IMAGE_SUBJECTS: &[&str] = &["image", "vision", "multimodal"];

const IMAGE_VERDICTS: &[&str] = &[
    "not support",
    "n't support",
    "unsupported",
    "not accept",
    "invalid content type",
    "does not match any of the expected",
    "at most 0 image",
];

pub fn looks_like_image_rejected(detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();
    IMAGE_SUBJECTS.iter().any(|s| lower.contains(s))
        && IMAGE_VERDICTS.iter().any(|v| lower.contains(v))
}

const INVALID_IMAGE_PHRASES: &[&str] = &["does not represent a valid image"];

pub fn looks_like_image_invalid(detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();
    INVALID_IMAGE_PHRASES.iter().any(|phrase| lower.contains(phrase))
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Recovery {
    #[default]
    Available,
    Spent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Evidence {
    pub cause: Cause,
    pub attempt: u32,
    pub elapsed: Duration,
    pub stalled_timeouts: u32,
    pub overflow_recovery: Recovery,
    pub image_recovery: Recovery,
    pub images_in_request: bool,
    pub size_retries: u32,
}

impl Evidence {
    pub fn first(cause: Cause) -> Self {
        Self {
            cause,
            attempt: 1,
            elapsed: Duration::ZERO,
            stalled_timeouts: 0,
            overflow_recovery: Recovery::Available,
            image_recovery: Recovery::Available,
            images_in_request: false,
            size_retries: 0,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Chain {
    attempt: u32,
    failing_since: Option<Instant>,
    stall: Option<(u64, u32)>,
    told: Option<String>,
    after_long_failure: bool,
}

impl Chain {
    pub fn untold(&mut self, reason: String) -> Option<String> {
        if self.told.as_ref() == Some(&reason) {
            return None;
        }
        self.told = Some(reason.clone());
        Some(reason)
    }

    pub fn record(
        &mut self,
        cause: Cause,
        progress: u64,
        streamed: Duration,
        now: Instant,
    ) -> Evidence {
        self.attempt += 1;
        let long_failure = cause != Cause::Timeout && streamed >= RECOVERY_WINDOW;
        if long_failure && !self.after_long_failure {
            self.failing_since = None;
        }
        self.after_long_failure = long_failure;
        let failing_since = *self.failing_since.get_or_insert(now);
        self.stall = match (cause, self.stall) {
            (Cause::Timeout, Some((at, n))) if at == progress => Some((at, n + 1)),
            (Cause::Timeout, _) => Some((progress, 1)),
            _ => None,
        };
        Evidence {
            cause,
            attempt: self.attempt,
            elapsed: now.saturating_duration_since(failing_since),
            stalled_timeouts: self.stall.map_or(0, |(_, n)| n),
            ..Evidence::first(cause)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    RetryRequest { delay: Duration },
    CompactAndRetry,
    StripImagesAndRetry,
    ShrinkImagesAndRetry,
    Stop { reason: &'static str },
}

pub fn backoff(attempt: u32) -> Duration {
    let shift = attempt.saturating_sub(1).min(u32::BITS - 1);
    BASE_DELAY.saturating_mul(1u32 << shift).min(MAX_DELAY)
}

pub fn decide(e: &Evidence) -> Decision {
    if e.cause.is_permanent() {
        return Decision::Stop { reason: permanent_reason(e.cause) };
    }
    if e.cause == Cause::RequestTooLarge && e.images_in_request && e.size_retries < MAX_SIZE_RETRIES
    {
        return Decision::ShrinkImagesAndRetry;
    }
    if matches!(e.cause, Cause::ContextOverflow | Cause::RequestTooLarge) {
        return match e.overflow_recovery {
            Recovery::Available => Decision::CompactAndRetry,
            Recovery::Spent if e.cause == Cause::RequestTooLarge => {
                Decision::Stop { reason: STILL_TOO_LARGE_REASON }
            }
            Recovery::Spent => Decision::Stop { reason: STILL_OVER_WINDOW_REASON },
        };
    }
    if matches!(e.cause, Cause::ImageRejected | Cause::ImageInvalid) {
        return match e.image_recovery {
            Recovery::Available => Decision::StripImagesAndRetry,
            Recovery::Spent => {
                Decision::Stop { reason: "the model still rejects the request without images" }
            }
        };
    }
    if e.cause == Cause::Timeout && e.stalled_timeouts >= STALL_LIMIT {
        return Decision::Stop { reason: STALLED_REASON };
    }
    let hint = retry_after_hint(e.cause);
    if hint.is_some_and(|wait| wait > RECOVERY_WINDOW) {
        return Decision::Stop { reason: LONG_RETRY_AFTER_REASON };
    }
    let hint = hint.unwrap_or(Duration::ZERO);
    let room = RECOVERY_WINDOW.saturating_sub(e.elapsed);
    if room.is_zero() || hint > room {
        return Decision::Stop { reason: GIVE_UP_REASON };
    }
    Decision::RetryRequest { delay: backoff(e.attempt).max(hint).min(room) }
}

fn retry_after_hint(cause: Cause) -> Option<Duration> {
    match cause {
        Cause::Transient { retry_after } => retry_after.filter(|wait| !wait.is_zero()),
        _ => None,
    }
}

fn permanent_reason(cause: Cause) -> &'static str {
    match cause {
        Cause::InvalidRequest => "the provider rejected the request as invalid",
        Cause::AuthFailed => "authentication failed",
        Cause::QuotaExhausted => QUOTA_EXHAUSTED_REASON,
        _ => "not retryable",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_window_is_read_out_of_the_overflow_message_each_provider_sends() {
        let cases: &[(&str, Option<u64>)] = &[
            ("This model's maximum context length is 32768 tokens. However, you requested 40000 tokens", Some(32_768)),
            ("prompt is too long: 208310 tokens > 200000 maximum", Some(200_000)),
            ("Input exceeds the context window of 131,072 tokens", Some(131_072)),
            ("maximum prompt length is 65536", Some(65_536)),
            ("context_length_exceeded", None),
            ("maximum context length is 12 tokens", None),
            ("the prompt is too long", None),
        ];
        for (detail, want) in cases {
            assert_eq!(window_from_overflow(detail), *want, "{detail}");
        }
    }

    const TRANSIENT_CAUSE: Cause = Cause::Transient { retry_after: None };

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Want {
        Retry,
        Compact,
        StripImages,
        ShrinkImages,
        Stop,
    }

    fn shape(decision: Decision) -> Want {
        match decision {
            Decision::RetryRequest { .. } => Want::Retry,
            Decision::CompactAndRetry => Want::Compact,
            Decision::StripImagesAndRetry => Want::StripImages,
            Decision::ShrinkImagesAndRetry => Want::ShrinkImages,
            Decision::Stop { .. } => Want::Stop,
        }
    }

    const TABLE: &[(Cause, Want)] = &[
        (Cause::Connect, Want::Retry),
        (Cause::Timeout, Want::Retry),
        (TRANSIENT_CAUSE, Want::Retry),
        (Cause::InvalidRequest, Want::Stop),
        (Cause::AuthFailed, Want::Stop),
        (Cause::QuotaExhausted, Want::Stop),
        (Cause::ContextOverflow, Want::Compact),
        (Cause::RequestTooLarge, Want::Compact),
        (Cause::ImageRejected, Want::StripImages),
        (Cause::ImageInvalid, Want::StripImages),
    ];

    fn evidence(cause: Cause) -> Evidence {
        Evidence::first(cause)
    }

    const TRANSIENT: &[Cause] = &[Cause::Connect, Cause::Timeout, TRANSIENT_CAUSE];

    fn after(elapsed: Duration, e: Evidence) -> Evidence {
        Evidence { elapsed, ..e }
    }

    fn hinted(wait: Duration) -> Cause {
        Cause::Transient { retry_after: Some(wait) }
    }

    const PAST_THE_WINDOW: Duration = RECOVERY_WINDOW.saturating_add(Duration::from_secs(1));

    #[test]
    fn every_transient_failure_gives_up_once_the_recovery_window_is_spent_whoever_could_interrupt()
    {
        for &cause in TRANSIENT {
            let e = evidence(cause);
            assert!(
                matches!(
                    decide(&after(RECOVERY_WINDOW - Duration::from_secs(1), e)),
                    Decision::RetryRequest { .. }
                ),
                "inside the window it still retries: {cause:?}"
            );
            assert_eq!(
                decide(&after(RECOVERY_WINDOW, e)),
                Decision::Stop { reason: GIVE_UP_REASON },
                "{cause:?}"
            );
        }
    }

    #[test]
    fn the_table_covers_every_cause_exactly_once() {
        assert_eq!(TABLE.len(), 10, "one row per Cause variant");
        let mut seen: Vec<Cause> = Vec::new();
        for &(cause, _) in TABLE {
            assert!(!seen.contains(&cause), "duplicate row {cause:?}");
            seen.push(cause);
        }
    }

    #[test]
    fn every_row_of_the_table_decides_as_specified() {
        for &(cause, want) in TABLE {
            assert_eq!(shape(decide(&evidence(cause))), want, "row {cause:?}");
        }
    }

    #[test]
    fn backoff_doubles_from_the_base_and_caps() {
        let seq: Vec<u64> = (1..=10).map(|attempt| backoff(attempt).as_millis() as u64).collect();
        assert_eq!(seq, vec![250, 500, 1_000, 2_000, 4_000, 8_000, 16_000, 30_000, 30_000, 30_000]);
        assert_eq!(backoff(0), BASE_DELAY, "an unset attempt counter still gets the base delay");
        assert_eq!(backoff(u32::MAX), MAX_DELAY);
    }

    #[test]
    fn retry_after_raises_the_delay_because_retrying_before_it_is_doomed_but_never_lowers_it() {
        let raised = evidence(hinted(Duration::from_secs(7)));
        assert_eq!(decide(&raised), Decision::RetryRequest { delay: Duration::from_secs(7) });

        let lowered = Evidence { attempt: 6, cause: hinted(Duration::from_millis(1)), ..raised };
        assert_eq!(decide(&lowered), Decision::RetryRequest { delay: backoff(6) });
    }

    #[test]
    fn a_retry_after_beyond_the_recovery_window_stops_and_says_why() {
        let e = evidence(hinted(RECOVERY_WINDOW + Duration::from_secs(1)));
        assert_eq!(decide(&e), Decision::Stop { reason: LONG_RETRY_AFTER_REASON });

        let at_the_edge = Evidence { cause: hinted(RECOVERY_WINDOW), ..e };
        assert_eq!(decide(&at_the_edge), Decision::RetryRequest { delay: RECOVERY_WINDOW });

        let beyond_the_backoff_cap = Evidence { cause: hinted(MAX_DELAY * 4), ..e };
        assert_eq!(
            decide(&beyond_the_backoff_cap),
            Decision::RetryRequest { delay: MAX_DELAY * 4 }
        );
    }

    #[test]
    fn inside_the_recovery_window_any_number_of_attempts_retries_and_no_wait_ends_past_it() {
        let second = Duration::from_secs(1);
        for &cause in TRANSIENT {
            for attempt in [1, 3, 8, 50, 10_000] {
                let cases = [
                    (Duration::ZERO, backoff(attempt)),
                    (RECOVERY_WINDOW - MAX_DELAY, backoff(attempt)),
                    (RECOVERY_WINDOW - second, backoff(attempt).min(second)),
                ];
                for (elapsed, want) in cases {
                    let e = after(elapsed, Evidence { attempt, ..evidence(cause) });
                    let got = decide(&e);
                    assert_eq!(got, Decision::RetryRequest { delay: want }, "{cause:?} {e:?}");
                    assert!(want <= MAX_DELAY);
                }
            }
        }
    }

    #[test]
    fn a_retry_after_that_would_end_past_the_recovery_window_stops_instead_of_waiting() {
        let secs = Duration::from_secs;
        let cases = [
            (secs(90), secs(30), Decision::RetryRequest { delay: secs(30) }),
            (secs(100), secs(30), Decision::Stop { reason: GIVE_UP_REASON }),
            (Duration::ZERO, RECOVERY_WINDOW, Decision::RetryRequest { delay: RECOVERY_WINDOW }),
        ];
        for (elapsed, wait, want) in cases {
            assert_eq!(
                decide(&after(elapsed, evidence(hinted(wait)))),
                want,
                "{elapsed:?} {wait:?}"
            );
        }
    }

    #[test]
    fn a_zero_retry_after_is_treated_as_no_hint_so_a_503_is_not_hammered_back_to_back() {
        for elapsed in [Duration::ZERO, RECOVERY_WINDOW - Duration::from_secs(1)] {
            for attempt in [1, 4, 20] {
                let zero = after(elapsed, Evidence { attempt, ..evidence(hinted(Duration::ZERO)) });
                let none = Evidence { cause: TRANSIENT_CAUSE, ..zero };
                assert_eq!(decide(&zero), decide(&none), "attempt {attempt} after {elapsed:?}");
                assert_ne!(decide(&zero), Decision::RetryRequest { delay: Duration::ZERO });
            }
        }
    }

    #[test]
    fn repeated_timeouts_at_one_offset_stop_as_stalled_and_only_timeouts_count() {
        let stalled = Evidence { stalled_timeouts: STALL_LIMIT, ..evidence(Cause::Timeout) };
        assert_eq!(decide(&stalled), Decision::Stop { reason: STALLED_REASON });

        let not_yet = Evidence { stalled_timeouts: STALL_LIMIT - 1, ..stalled };
        assert_eq!(shape(decide(&not_yet)), Want::Retry);

        for &cause in TRANSIENT.iter().filter(|&&c| c != Cause::Timeout) {
            let e = Evidence { cause, ..stalled };
            assert_eq!(shape(decide(&e)), Want::Retry, "{cause:?}");
        }
    }

    #[test]
    fn the_chain_counts_timeouts_only_while_they_stop_at_the_same_offset() {
        let t0 = Instant::now();
        let mut chain = Chain::default();
        let stalls = |chain: &mut Chain, cause, progress| {
            chain.record(cause, progress, Duration::ZERO, t0).stalled_timeouts
        };
        assert_eq!(stalls(&mut chain, Cause::Timeout, 0), 1);
        assert_eq!(stalls(&mut chain, Cause::Timeout, 0), 2);
        assert_eq!(stalls(&mut chain, Cause::Timeout, 5), 1, "new progress resets the count");
        assert_eq!(stalls(&mut chain, Cause::Timeout, 5), 2);
        assert_eq!(stalls(&mut chain, Cause::Connect, 5), 0, "another cause resets the count");
        assert_eq!(stalls(&mut chain, Cause::Timeout, 5), 1);
        assert_eq!(stalls(&mut chain, Cause::Timeout, 5), 2);
        let third = chain.record(Cause::Timeout, 5, Duration::ZERO, t0);
        assert_eq!(third.stalled_timeouts, STALL_LIMIT);
        assert_eq!(decide(&third), Decision::Stop { reason: STALLED_REASON });
        assert_eq!(third.attempt, 8);
    }

    #[test]
    fn gateway_timeouts_before_any_byte_keep_retrying_like_any_server_error_inside_the_window() {
        let t0 = Instant::now();
        let mut chain = Chain::default();
        let gateway_timeout = || {
            let headers = reqwest::header::HeaderMap::new();
            crate::agent::responses::failure::from_status(504, &headers, "upstream timed out")
        };
        for attempt in 1..=STALL_LIMIT + 2 {
            let e = chain.record(gateway_timeout().cause(), 0, Duration::ZERO, t0);
            assert_eq!(shape(decide(&e)), Want::Retry, "attempt {attempt}");
        }
    }

    #[test]
    fn the_chain_tells_a_retry_reason_only_when_it_differs_from_the_last_one_told() {
        let mut chain = Chain::default();
        let told = |chain: &mut Chain, reason: &str| chain.untold(reason.to_string());
        assert_eq!(told(&mut chain, "502 Bad Gateway"), Some("502 Bad Gateway".to_string()));
        assert_eq!(told(&mut chain, "502 Bad Gateway"), None);
        assert_eq!(told(&mut chain, "connection refused"), Some("connection refused".to_string()));
        assert_eq!(told(&mut chain, "502 Bad Gateway"), Some("502 Bad Gateway".to_string()));
    }

    #[test]
    fn the_chain_measures_elapsed_time_from_its_first_failure() {
        let t0 = Instant::now();
        let mut chain = Chain::default();
        assert_eq!(chain.record(Cause::Connect, 0, Duration::ZERO, t0).elapsed, Duration::ZERO);
        let later = chain.record(TRANSIENT_CAUSE, 0, Duration::ZERO, t0 + PAST_THE_WINDOW);
        assert_eq!(later.elapsed, PAST_THE_WINDOW);
        assert_eq!(later.attempt, 2);
        assert_eq!(decide(&later), Decision::Stop { reason: GIVE_UP_REASON });
    }

    const LONG_STREAM: Duration = Duration::from_secs(10 * 60);

    type Timeline<'a> = &'a [(Duration, Cause, Duration)];

    #[test]
    fn the_window_runs_on_the_wall_clock_from_the_first_failure_until_a_stream_lives_through_a_window(
    ) {
        let secs = Duration::from_secs;
        let zero = Duration::ZERO;
        let cut = Cause::Connect;
        let cases: &[(&str, Timeline<'_>, Duration)] = &[
            ("time before the first failure counts nothing", &[(LONG_STREAM, cut, zero)], zero),
            (
                "the time each failing attempt takes counts",
                &[(zero, cut, zero), (secs(20), TRANSIENT_CAUSE, zero), (secs(20), cut, zero)],
                secs(40),
            ),
            (
                "a stream that delivered for less than the window keeps the streak",
                &[(zero, cut, zero), (secs(90), cut, secs(60))],
                secs(90),
            ),
            (
                "a stream that delivered for the window starts a new streak",
                &[(zero, cut, zero), (LONG_STREAM, cut, RECOVERY_WINDOW), (secs(5), cut, zero)],
                secs(5),
            ),
            (
                "a stream that went silent until the idle timeout keeps the streak",
                &[(zero, cut, zero), (LONG_STREAM, Cause::Timeout, LONG_STREAM)],
                LONG_STREAM,
            ),
        ];
        for &(name, steps, want) in cases {
            let mut now = Instant::now();
            let mut chain = Chain::default();
            let mut last = None;
            for &(wait, cause, streamed) in steps {
                now += wait;
                last = Some(chain.record(cause, 0, streamed, now));
            }
            assert_eq!(last.expect("each case has a failure").elapsed, want, "{name}");
        }
    }

    #[test]
    fn a_long_streamed_failure_starts_a_fresh_streak_only_when_the_attempt_before_it_was_not_one() {
        let secs = Duration::from_secs;
        let zero = Duration::ZERO;
        let cut = Cause::Connect;
        let long = (LONG_STREAM, cut, RECOVERY_WINDOW);
        let cases: &[(&str, Timeline<'_>, Want)] = &[
            ("one long failure retries", &[long], Want::Retry),
            ("a second long failure in a row stops", &[long, long], Want::Stop),
            ("a long failure after a short one retries", &[(zero, cut, zero), long], Want::Retry),
            (
                "a long failure after a long then a short one retries",
                &[long, (secs(1), cut, zero), long],
                Want::Retry,
            ),
            (
                "a long failure after an idle timeout retries",
                &[(zero, Cause::Timeout, LONG_STREAM), long],
                Want::Retry,
            ),
        ];
        for &(name, steps, want) in cases {
            let mut now = Instant::now();
            let mut chain = Chain::default();
            let mut last = None;
            for &(wait, cause, streamed) in steps {
                now += wait;
                last = Some(chain.record(cause, 0, streamed, now));
            }
            let e = last.expect("each case has a failure");
            assert_eq!(shape(decide(&e)), want, "{name}: {e:?}");
        }
    }

    #[test]
    fn failures_that_each_stream_for_the_window_never_reach_a_third_attempt() {
        let mut now = Instant::now();
        let mut chain = Chain::default();
        let mut attempts: u32 = 0;
        loop {
            now += LONG_STREAM;
            attempts += 1;
            let e = chain.record(TRANSIENT_CAUSE, 0, RECOVERY_WINDOW, now);
            let Decision::RetryRequest { delay } = decide(&e) else {
                assert_eq!(decide(&e), Decision::Stop { reason: GIVE_UP_REASON });
                break;
            };
            assert!(attempts < 2, "attempt {attempts} retried");
            now += delay;
        }
        assert_eq!(attempts, 2);
    }

    #[test]
    fn a_streak_of_failing_attempts_starts_none_after_the_window_whatever_each_attempt_takes() {
        let secs = Duration::from_secs;
        let cases = [
            ("failing at once", Duration::ZERO, Duration::ZERO, Cause::Connect),
            ("stalling 20 s then failing", secs(20), Duration::ZERO, TRANSIENT_CAUSE),
            ("streaming 5 s then cut", secs(5), secs(4), Cause::Connect),
            ("silent until the idle timeout", LONG_STREAM, Duration::ZERO, Cause::Timeout),
        ];
        for (name, takes, streamed, cause) in cases {
            let first_failure = Instant::now() + takes;
            let mut now = first_failure;
            let mut chain = Chain::default();
            let mut attempts: u32 = 1;
            loop {
                let e = chain.record(cause, u64::from(attempts), streamed, now);
                let Decision::RetryRequest { delay } = decide(&e) else {
                    assert_eq!(decide(&e), Decision::Stop { reason: GIVE_UP_REASON }, "{name}");
                    break;
                };
                now += delay;
                assert!(now - first_failure <= RECOVERY_WINDOW, "{name}: a retry past the window");
                attempts += 1;
                now += takes;
            }
            assert!(
                now - first_failure <= RECOVERY_WINDOW + takes,
                "{name}: {:?}",
                now - first_failure
            );
            assert!(attempts > 1, "{name}");
        }
    }

    #[test]
    fn a_permanent_cause_stops_with_its_own_reason_even_on_the_first_attempt() {
        for cause in [Cause::InvalidRequest, Cause::AuthFailed, Cause::QuotaExhausted] {
            assert!(cause.is_permanent());
            let stop = Decision::Stop { reason: permanent_reason(cause) };
            assert_eq!(decide(&evidence(cause)), stop);
            let late = after(PAST_THE_WINDOW, Evidence { attempt: 99, ..evidence(cause) });
            assert_eq!(decide(&late), stop);
        }
        assert_eq!(permanent_reason(Cause::QuotaExhausted), QUOTA_EXHAUSTED_REASON);
    }

    #[test]
    fn a_second_overflow_after_one_compaction_stops_instead_of_compacting_again() {
        let spent =
            Evidence { overflow_recovery: Recovery::Spent, ..evidence(Cause::ContextOverflow) };
        assert_eq!(decide(&spent), Decision::Stop { reason: STILL_OVER_WINDOW_REASON });
    }

    #[test]
    fn a_spent_budget_or_images_in_the_request_leave_every_cause_they_do_not_govern_untouched() {
        type Modifier = fn(Evidence) -> Evidence;
        let modifiers: [(Modifier, &[Cause]); 3] = [
            (
                |e| Evidence { overflow_recovery: Recovery::Spent, ..e },
                &[Cause::ContextOverflow, Cause::RequestTooLarge],
            ),
            (
                |e| Evidence { image_recovery: Recovery::Spent, ..e },
                &[Cause::ImageRejected, Cause::ImageInvalid],
            ),
            (|e| Evidence { images_in_request: true, ..e }, &[Cause::RequestTooLarge]),
        ];
        for (modify, governed) in modifiers {
            for &(cause, want) in TABLE.iter().filter(|(cause, _)| !governed.contains(cause)) {
                assert_eq!(shape(decide(&modify(evidence(cause)))), want, "row {cause:?}");
            }
        }
    }

    #[test]
    fn compacting_and_stripping_are_local_steps_so_they_carry_no_backoff_delay() {
        assert!(!Cause::ImageRejected.is_permanent());
        let local = [
            (Cause::ContextOverflow, Decision::CompactAndRetry),
            (Cause::ImageRejected, Decision::StripImagesAndRetry),
        ];
        for (cause, want) in local {
            for attempt in 1..=12 {
                assert_eq!(decide(&Evidence { attempt, ..evidence(cause) }), want, "{cause:?}");
            }
        }
    }

    const IMAGE_DETAILS: &[(&str, bool)] = &[
        ("This model does not support image input", true),
        ("HTTP 400: model gpt-4o-mini-tts doesn't support vision", true),
        ("Unsupported parameter: 'messages[1].content[0].image_url'", true),
        ("Invalid content type. image_url is only supported by certain models.", true),
        ("this endpoint is not multimodal: image blocks are unsupported", true),
        (
            "messages.0.content.1: Input tag 'image' found using 'type' does not match any of the \
             expected tags",
            true,
        ),
        ("the model does not accept image blocks", true),
        ("At most 0 image(s) may be provided in one prompt. (parameter=image)", true),
        ("At most 2 image(s) may be provided in one prompt.", false),
        ("THIS MODEL DOES NOT SUPPORT IMAGE INPUT", true),
        ("Unsupported parameter: 'temperature'", false),
        ("invalid tool schema", false),
        ("messages: at least one message is required", false),
        ("prompt is too long: 210000 tokens > 200000 maximum", false),
        ("This model's maximum context length is 128000 tokens", false),
        ("input is too long for requested model", false),
        ("an image was attached", false),
        ("", false),
    ];

    #[test]
    fn a_rejection_needs_both_an_image_subject_and_a_refusing_verdict() {
        for &(detail, want) in IMAGE_DETAILS {
            assert_eq!(looks_like_image_rejected(detail), want, "detail {detail:?}");
        }
        for needle in IMAGE_SUBJECTS.iter().chain(IMAGE_VERDICTS) {
            assert_eq!(*needle, needle.to_ascii_lowercase(), "needle {needle:?} is not lowercase");
        }
    }

    #[test]
    fn every_image_rejection_wording_on_a_400_asks_for_the_image_rescue_not_compaction() {
        for &(detail, _) in IMAGE_DETAILS.iter().filter(|(_, want)| *want) {
            let err = crate::agent::responses::failure::from_status(
                400,
                &reqwest::header::HeaderMap::new(),
                detail,
            );
            assert_eq!(err.cause(), Cause::ImageRejected, "detail {detail:?}");
        }
    }

    #[test]
    fn only_wording_that_calls_the_image_data_itself_broken_marks_the_image_invalid() {
        let table: &[(&str, bool)] = &[
            (
                "Invalid content: The image data you provided does not represent a valid image.",
                true,
            ),
            ("THE IMAGE DATA YOU PROVIDED DOES NOT REPRESENT A VALID IMAGE", true),
            ("Invalid 'tools[0].parameters': invalid image_url schema", false),
            ("You uploaded an unsupported image. Supported formats: png, jpeg, gif, webp.", false),
            ("This model does not support image input", false),
            ("", false),
        ];
        for &(detail, want) in table {
            assert_eq!(looks_like_image_invalid(detail), want, "detail {detail:?}");
        }
        for phrase in INVALID_IMAGE_PHRASES {
            assert_eq!(*phrase, phrase.to_ascii_lowercase(), "phrase {phrase:?} is not lowercase");
        }
    }

    #[test]
    fn a_second_invalid_image_after_the_images_were_removed_stops_instead_of_stripping_again() {
        let spent = Evidence { image_recovery: Recovery::Spent, ..evidence(Cause::ImageInvalid) };
        assert!(matches!(decide(&spent), Decision::Stop { .. }), "{:?}", decide(&spent));
    }

    #[test]
    fn a_second_rejection_after_the_images_were_removed_stops_instead_of_stripping_again() {
        let spent = Evidence { image_recovery: Recovery::Spent, ..evidence(Cause::ImageRejected) };
        assert_eq!(
            decide(&spent),
            Decision::Stop { reason: "the model still rejects the request without images" }
        );
    }

    #[test]
    fn a_rejected_request_size_shrinks_the_images_twice_a_turn_then_falls_back_to_compaction() {
        let too_large = Evidence { images_in_request: true, ..evidence(Cause::RequestTooLarge) };
        let table = [
            (too_large, Decision::ShrinkImagesAndRetry),
            (
                Evidence { size_retries: MAX_SIZE_RETRIES - 1, ..too_large },
                Decision::ShrinkImagesAndRetry,
            ),
            (Evidence { size_retries: MAX_SIZE_RETRIES, ..too_large }, Decision::CompactAndRetry),
            (Evidence { images_in_request: false, ..too_large }, Decision::CompactAndRetry),
            (
                Evidence { overflow_recovery: Recovery::Spent, ..too_large },
                Decision::ShrinkImagesAndRetry,
            ),
            (
                Evidence {
                    images_in_request: false,
                    overflow_recovery: Recovery::Spent,
                    ..too_large
                },
                Decision::Stop { reason: STILL_TOO_LARGE_REASON },
            ),
            (
                Evidence {
                    size_retries: MAX_SIZE_RETRIES,
                    overflow_recovery: Recovery::Spent,
                    ..too_large
                },
                Decision::Stop { reason: STILL_TOO_LARGE_REASON },
            ),
            (
                Evidence { attempt: 12, elapsed: PAST_THE_WINDOW, ..too_large },
                Decision::ShrinkImagesAndRetry,
            ),
        ];
        for (e, want) in table {
            assert_eq!(decide(&e), want, "{e:?}");
        }
        assert!(!Cause::RequestTooLarge.is_permanent());
    }
}
