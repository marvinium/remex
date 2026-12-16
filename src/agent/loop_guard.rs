use std::collections::HashMap;
use std::hash::{Hash, Hasher};

pub const MAX_BLOCKER_BYTES: usize = 200;

pub const DIRECTIVE_PREFIX: &str = "[loop guard]";

pub fn normalize_blocker(message: &str) -> String {
    let collapsed = message.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.len() <= MAX_BLOCKER_BYTES {
        return collapsed;
    }
    collapsed[..collapsed.floor_char_boundary(MAX_BLOCKER_BYTES)].to_string()
}

fn result_fingerprint(message: &str) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for word in message.split_whitespace() {
        word.hash(&mut hasher);
    }
    hasher.finish()
}

#[derive(Debug, Clone)]
pub struct CallObservation {
    pub tool: String,
    pub is_error: bool,
    pub message: String,
    pub write_key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuardTrigger {
    RepeatedFailure { tool: String, blocker: String, count: u32 },
    DuplicateWrite { tool: String, count: u32 },
    RepeatedFailingWrite { tool: String, count: u32 },
    RepeatedIdenticalSuccess { tool: String, count: u32 },
}

impl GuardTrigger {
    pub fn describe(&self) -> String {
        match self {
            GuardTrigger::RepeatedFailure { tool, blocker, count } => format!(
                "`{tool}` has returned the same blocker {count} times in a row with no progress on it in between: {blocker}"
            ),
            GuardTrigger::DuplicateWrite { tool, count } => format!(
                "`{tool}` has written the exact same content {count} times — the file already has it, so the rewrite changes nothing"
            ),
            GuardTrigger::RepeatedFailingWrite { tool, count } => format!(
                "`{tool}` has been reissued {count} times with identical arguments and keeps failing — re-reading the file and resending the same stale anchor is still zero progress"
            ),
            GuardTrigger::RepeatedIdenticalSuccess { tool, count } => format!(
                "`{tool}` has returned the exact same result {count} times in a row and nothing else has made progress in between — another call will not say anything new, so move the work forward some other way, or stop and say in your final report what you are waiting for"
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fired {
    pub index: usize,
    pub directive: String,
    pub notice: String,
    pub terminate: bool,
}

const REPEAT_THRESHOLD: u32 = 3;
const DUPLICATE_WRITE_THRESHOLD: u32 = 2;
const IDENTICAL_SUCCESS_THRESHOLD: u32 = REPEAT_THRESHOLD * 4;

#[derive(Debug)]
struct IdenticalSuccesses {
    tool: String,
    fingerprint: u64,
    count: u32,
}

#[derive(Debug, Default)]
pub struct LoopGuard {
    blockers_by_tool: HashMap<String, HashMap<String, u32>>,
    triggers: u32,
    successful_writes: HashMap<String, u32>,
    failing_writes: HashMap<String, u32>,
    identical_successes: Option<IdenticalSuccesses>,
}

impl LoopGuard {
    pub fn reset(&mut self) {
        self.clear_detectors();
        self.triggers = 0;
    }

    fn clear_detectors(&mut self) {
        self.blockers_by_tool.clear();
        self.successful_writes.clear();
        self.failing_writes.clear();
        self.identical_successes = None;
    }

    pub fn observe_round(&mut self, round: &[CallObservation]) -> Option<Fired> {
        if round.is_empty() {
            return None;
        }

        for call in round.iter().filter(|c| !c.is_error) {
            self.blockers_by_tool.remove(&call.tool);
        }

        let mut trigger: Option<(usize, GuardTrigger)> = None;

        for (i, call) in round.iter().enumerate() {
            if !call.is_error {
                continue;
            }
            let blocker = normalize_blocker(&call.message);
            let seen = self
                .blockers_by_tool
                .entry(call.tool.clone())
                .or_default()
                .entry(blocker.clone())
                .or_insert(0);
            *seen += 1;
            let count = *seen;
            if trigger.is_none() && count >= REPEAT_THRESHOLD {
                trigger = Some((
                    i,
                    GuardTrigger::RepeatedFailure { tool: call.tool.clone(), blocker, count },
                ));
            }
        }

        for (i, call) in round.iter().enumerate() {
            let Some(key) = call.write_key.as_deref() else {
                continue;
            };
            let map =
                if call.is_error { &mut self.failing_writes } else { &mut self.successful_writes };
            let count = map.entry(key.to_string()).or_insert(0);
            *count += 1;
            let count = *count;
            if trigger.is_none() && count >= DUPLICATE_WRITE_THRESHOLD {
                trigger = Some((
                    i,
                    if call.is_error {
                        GuardTrigger::RepeatedFailingWrite { tool: call.tool.clone(), count }
                    } else {
                        GuardTrigger::DuplicateWrite { tool: call.tool.clone(), count }
                    },
                ));
            }
        }

        if let Some(repeat) = self.observe_identical_successes(round) {
            trigger = trigger.or(Some(repeat));
        }

        trigger.map(|(index, trigger)| self.fire(index, trigger))
    }

    fn observe_identical_successes(
        &mut self,
        round: &[CallObservation],
    ) -> Option<(usize, GuardTrigger)> {
        let mut groups: Vec<(usize, &str, u64, u32)> = Vec::new();
        for (i, call) in round.iter().enumerate().filter(|(_, c)| !c.is_error) {
            let fingerprint = result_fingerprint(&call.message);
            match groups.iter_mut().find(|(_, t, f, _)| *t == call.tool && *f == fingerprint) {
                Some(group) => {
                    group.0 = i;
                    group.3 += 1;
                }
                None => groups.push((i, call.tool.as_str(), fingerprint, 1)),
            }
        }

        let [(index, tool, fingerprint, calls)] = groups[..] else {
            if !groups.is_empty() {
                self.identical_successes = None;
            }
            return None;
        };

        let streak = match self.identical_successes.as_mut() {
            Some(s) if s.tool == tool && s.fingerprint == fingerprint => s,
            _ => self.identical_successes.insert(IdenticalSuccesses {
                tool: tool.to_string(),
                fingerprint,
                count: 0,
            }),
        };
        streak.count += calls;
        let count = streak.count;
        if count < IDENTICAL_SUCCESS_THRESHOLD {
            return None;
        }
        Some((index, GuardTrigger::RepeatedIdenticalSuccess { tool: tool.to_string(), count }))
    }

    fn fire(&mut self, index: usize, trigger: GuardTrigger) -> Fired {
        self.triggers += 1;
        self.clear_detectors();

        let what = trigger.describe();
        let terminate = self.triggers > 1;
        let directive = if terminate {
            format!(
                "\n\n{DIRECTIVE_PREFIX} {what}. This is the second time the loop guard has fired \
                 this turn, so the turn is ending here. Nothing further will run. Report what you \
                 tried, what blocked it, and what you need from the user to proceed."
            )
        } else {
            format!(
                "\n\n{DIRECTIVE_PREFIX} {what}. Reissuing it will not change the outcome. Change \
                 approach — a different tool, a different target, or whatever prerequisite is \
                 missing — or stop here and say in your final report what you tried, what blocked \
                 it, and what you need to get past it. If the loop continues, this turn will be \
                 ended."
            )
        };
        let notice = if terminate {
            format!("Loop guard: {what}. Ending the turn.")
        } else {
            format!("Loop guard: {what}. Asked the model to change approach.")
        };
        Fired { index, directive, notice, terminate }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn guard() -> LoopGuard {
        LoopGuard::default()
    }

    fn fires(g: &mut LoopGuard, round: &[CallObservation]) -> bool {
        g.observe_round(round).is_some()
    }

    fn failure(tool: &str, message: &str) -> CallObservation {
        CallObservation {
            tool: tool.to_string(),
            is_error: true,
            message: message.to_string(),
            write_key: None,
        }
    }

    fn success(tool: &str) -> CallObservation {
        CallObservation {
            tool: tool.to_string(),
            is_error: false,
            message: "ok".to_string(),
            write_key: None,
        }
    }

    fn success_with(tool: &str, message: &str) -> CallObservation {
        CallObservation { message: message.to_string(), ..success(tool) }
    }

    const STILL_RUNNING: &str = "build.log: still compiling\n[exit code 0]";

    fn write_call(tool: &str, key: &str, is_error: bool) -> CallObservation {
        CallObservation {
            tool: tool.to_string(),
            is_error,
            message: if is_error { "old_string not found".into() } else { "written".into() },
            write_key: Some(key.to_string()),
        }
    }

    #[test]
    fn normalize_trims_and_collapses_whitespace() {
        assert_eq!(normalize_blocker("  the   user\n\ndenied\tthis  "), "the user denied this");
    }

    #[test]
    fn normalize_caps_length_on_a_char_boundary() {
        let long = format!("prefix {}", "é".repeat(500));
        let n = normalize_blocker(&long);
        assert!(n.len() <= MAX_BLOCKER_BYTES);
        assert!(long.starts_with(&n), "the cap must be a prefix, not a re-encoding");
    }

    #[test]
    fn genuine_loop_is_caught_at_the_threshold() {
        let mut g = guard();
        let msg = "error: could not find `Cargo.toml`";
        assert!(!fires(&mut g, &[failure("shell", msg)]));
        assert!(!fires(&mut g, &[failure("shell", msg)]));
        let v = g.observe_round(&[failure("shell", msg)]);
        let v = v.expect("the third identical blocker fires");
        assert!(!v.terminate, "the first trigger is a warning, not a termination");
        assert_eq!(v.index, 0);
        assert!(v.directive.contains(DIRECTIVE_PREFIX));
        assert!(v.directive.contains("Change approach"));
        assert!(v.notice.contains("Loop guard"));
    }

    #[test]
    fn reworded_arguments_for_the_same_target_still_count_as_a_loop() {
        let mut g = guard();
        let refusal = "old_string was not found in the file";
        let reworded = |attempt: usize| CallObservation {
            write_key: Some(format!("attempt-{attempt}")),
            ..failure("shell", refusal)
        };
        for attempt in 0..2 {
            assert!(!fires(&mut g, &[reworded(attempt)]));
        }
        let v = g.observe_round(&[reworded(2)]);
        let v = v.expect("rewording the arguments must not reset the repeat counter");
        assert!(v.notice.contains("same blocker"));
    }

    #[test]
    fn varied_probing_across_targets_is_not_a_loop() {
        let mut g = guard();
        for name in ["a.rs", "b.rs", "c.rs", "d.rs", "e.rs", "f.rs", "g.rs", "h.rs"] {
            let probe = failure("read", &format!("file {name} does not exist in the project"));
            assert!(
                !fires(&mut g, &[probe]),
                "probing a different target each time is not a storm ({name})"
            );
        }
    }

    #[test]
    fn varied_probing_within_one_parallel_round_is_not_a_loop() {
        let mut g = guard();
        let round = vec![
            failure("read", "file a.rs does not exist"),
            failure("read", "file b.rs does not exist"),
            failure("read", "file c.rs does not exist"),
            failure("grep", "file d.rs does not exist"),
        ];
        assert!(!fires(&mut g, &round));
    }

    #[test]
    fn different_tools_hitting_the_same_message_do_not_accumulate() {
        let mut g = guard();
        let msg = "path /etc/x is outside the project root";
        assert!(!fires(&mut g, &[failure("read", msg)]));
        assert!(!fires(&mut g, &[failure("write", msg)]));
        assert!(!fires(&mut g, &[failure("grep", msg)]));
    }

    #[test]
    fn an_unrelated_success_does_not_clear_a_repeating_blocker() {
        let mut g = guard();
        let msg = "error: could not find `Cargo.toml`";
        assert!(!fires(&mut g, &[failure("shell", msg)]));
        assert!(!fires(&mut g, &[success("read")]));
        assert!(!fires(&mut g, &[failure("shell", msg)]));
        assert!(!fires(&mut g, &[success("grep")]));
        assert!(fires(&mut g, &[failure("shell", msg)]));
    }

    #[test]
    fn a_read_that_succeeds_beside_the_failing_shell_does_not_launder_the_round() {
        let mut g = guard();
        let msg = "error: could not find `Cargo.toml`";
        let round = || vec![failure("shell", msg), success("read")];
        assert!(!fires(&mut g, &round()));
        assert!(!fires(&mut g, &round()));
        let v = g.observe_round(&round());
        let v = v.expect("a companion success must not immunize the repeated blocker");
        assert_eq!(v.index, 0, "the directive lands on the failing call");
    }

    #[test]
    fn a_success_from_the_same_tool_clears_that_tools_blocker() {
        let mut g = guard();
        let msg = "sh: 1: ./missing.sh: not found";
        assert!(!fires(&mut g, &[failure("shell", msg)]));
        assert!(!fires(&mut g, &[failure("shell", msg)]));
        assert!(!fires(&mut g, &[success("shell")]));
        assert!(!fires(&mut g, &[failure("shell", msg)]));
        assert!(!fires(&mut g, &[failure("shell", msg)]));
        assert!(fires(&mut g, &[failure("shell", msg)]));
    }

    #[test]
    fn two_different_blockers_taking_turns_do_not_pool_into_one_count() {
        let mut g = guard();
        let (a, b) = ("denied: curl example.com", "denied: rm -rf /etc");
        for _ in 0..2 {
            assert!(!fires(&mut g, &[failure("shell", a)]));
            assert!(!fires(&mut g, &[failure("shell", b)]));
        }
        let v = g.observe_round(&[failure("shell", a)]);
        let v = v.expect("each blocker keeps its own count and reaches the threshold on its own");
        assert!(v.notice.contains("curl example.com"));
    }

    #[test]
    fn three_identical_failures_inside_one_round_fire() {
        let mut g = guard();
        let msg = "denied";
        let round = vec![failure("shell", msg), failure("shell", msg), failure("shell", msg)];
        let v = g.observe_round(&round).expect("three identical failures fire");
        assert_eq!(v.index, 2, "the directive lands on the call that tipped it");
    }

    #[test]
    fn a_repeated_identical_successful_write_fires_at_two() {
        let mut g = guard();
        assert!(!fires(&mut g, &[write_call("write", "write|{path:a}", false)]));
        let v = g.observe_round(&[write_call("write", "write|{path:a}", false)]);
        assert!(v.expect("the second identical write fires").notice.contains("same content"));
    }

    #[test]
    fn a_different_successful_write_does_not_accumulate() {
        let mut g = guard();
        assert!(!fires(&mut g, &[write_call("write", "write|{path:a}", false)]));
        assert!(!fires(&mut g, &[write_call("write", "write|{path:b}", false)]));
        assert!(!fires(&mut g, &[write_call("edit", "edit|{path:a}", false)]));
    }

    #[test]
    fn re_reading_between_identical_failing_edits_does_not_clear_the_state() {
        let mut g = guard();
        assert!(!fires(&mut g, &[write_call("edit", "edit|{path:a,old:X}", true)]));
        assert!(!fires(&mut g, &[success("read")]));
        let v = g.observe_round(&[write_call("edit", "edit|{path:a,old:X}", true)]);
        let v = v.expect("an intervening read must not launder the repeated failing edit");
        assert!(v.notice.contains("stale anchor"));
    }

    #[test]
    fn failing_and_succeeding_writes_are_counted_separately() {
        let mut g = guard();
        assert!(!fires(&mut g, &[write_call("edit", "k", true)]));
        assert!(!fires(&mut g, &[write_call("edit", "k", false)]));
    }

    #[test]
    fn the_second_trigger_terminates_the_turn() {
        let mut g = guard();
        let msg = "denied";
        for _ in 0..2 {
            assert!(!fires(&mut g, &[failure("shell", msg)]));
        }
        let first = g.observe_round(&[failure("shell", msg)]);
        assert!(!first.expect("the first trigger fires").terminate);

        for _ in 0..2 {
            assert!(!fires(&mut g, &[failure("shell", msg)]));
        }
        let second = g.observe_round(&[failure("shell", msg)]).expect("the second trigger fires");
        assert!(second.terminate, "a second trigger ends the turn");
        assert!(second.directive.contains("turn is ending here"));
        assert!(second.notice.contains("Ending the turn"));
    }

    #[test]
    fn reset_clears_everything_including_the_trigger_count() {
        let mut g = guard();
        let msg = "denied";
        for _ in 0..3 {
            g.observe_round(&[failure("shell", msg)]);
        }
        g.reset();
        for _ in 0..2 {
            assert!(!fires(&mut g, &[failure("shell", msg)]));
        }
        let v = g.observe_round(&[failure("shell", msg)]);
        assert!(!v.expect("a reset guard fires again at the threshold").terminate);
    }

    #[test]
    fn polling_a_command_fires_once_its_replies_stop_changing() {
        let mut g = guard();
        for _ in 0..IDENTICAL_SUCCESS_THRESHOLD - 1 {
            assert!(!fires(&mut g, &[success_with("shell", STILL_RUNNING)]));
        }
        let v = g.observe_round(&[success_with("shell", STILL_RUNNING)]);
        let v = v.expect("a byte-identical successful reply repeated to the threshold must fire");
        assert!(!v.terminate, "the first trigger is a nudge, not a termination");
        assert_eq!(v.index, 0);
        let text = v.directive;
        assert!(
            text.contains(&format!("exact same result {IDENTICAL_SUCCESS_THRESHOLD} times")),
            "got: {text}"
        );
        assert!(text.contains("nothing else has made progress"), "got: {text}");
        assert!(text.contains("what you are waiting for"), "got: {text}");
    }

    #[test]
    fn new_output_in_a_reply_resets_the_identical_success_streak() {
        let mut g = guard();
        for i in 0..IDENTICAL_SUCCESS_THRESHOLD * 3 {
            let reply = format!("Compiling crate {i}\n[exit code 0]");
            assert!(
                !fires(&mut g, &[success_with("shell", &reply)]),
                "a command whose output keeps changing is making progress"
            );
        }
    }

    #[test]
    fn another_success_beside_the_poll_is_progress_that_clears_the_streak() {
        let mut g = guard();
        for _ in 0..IDENTICAL_SUCCESS_THRESHOLD * 2 {
            let round = vec![success_with("shell", STILL_RUNNING), success("read")];
            assert!(!fires(&mut g, &round));
        }
    }

    #[test]
    fn an_interleaved_success_from_another_tool_is_progress_that_clears_the_streak() {
        let mut g = guard();
        for _ in 0..IDENTICAL_SUCCESS_THRESHOLD * 2 {
            assert!(!fires(&mut g, &[success_with("shell", STILL_RUNNING)]));
            assert!(!fires(&mut g, &[success("read")]));
        }
    }

    #[test]
    fn polling_two_targets_in_turn_does_not_pool_into_one_streak() {
        let mut g = guard();
        let other = STILL_RUNNING.replace("build.log", "test.log");
        for _ in 0..IDENTICAL_SUCCESS_THRESHOLD {
            assert!(!fires(&mut g, &[success_with("shell", STILL_RUNNING)]));
            assert!(!fires(&mut g, &[success_with("shell", &other)]));
        }
    }

    #[test]
    fn a_failing_call_between_polls_is_not_progress() {
        let mut g = guard();
        let mut fired = false;
        for i in 0..IDENTICAL_SUCCESS_THRESHOLD {
            assert!(!fires(&mut g, &[failure("read", &format!("no such file: {i}.rs"))]));
            fired |= fires(&mut g, &[success_with("shell", STILL_RUNNING)]);
        }
        assert!(fired, "an error in between is not progress, so the poll streak keeps counting");
    }

    #[test]
    fn identical_parallel_polls_in_one_round_each_count_as_a_repeat() {
        let mut g = guard();
        let round =
            vec![success_with("shell", STILL_RUNNING); IDENTICAL_SUCCESS_THRESHOLD as usize];
        let last = round.len() - 1;
        let v = g.observe_round(&round).expect("identical parallel polls fire");
        assert_eq!(v.index, last, "the directive lands on the call that tipped it");
    }

    #[test]
    fn an_empty_round_is_inert() {
        let mut g = guard();
        assert_eq!(g.observe_round(&[]), None);
    }
}
