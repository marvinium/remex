use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::time::Instant;

use crate::agent::agent_loop::{Closed, Session};
use crate::agent::compaction::{Summarized, COMPACTION_FAILED};
use crate::agent::compactor::Prefix;
use crate::agent::history::{images_in, request_view, strip_images, ImageLoad};
use crate::agent::injection::framed_block;
use crate::agent::tool_batch::ToolBatch;
use crate::agent::{
    entries, output_limit_error, retry, AgentEvent, Author, BackendError, BackendStream,
    CompletionBackend, Halt, ImageData, Live, Message, Reply, Request, ToolUse, Turn, Usage,
    UserMessage, UserPart,
};

const SILENT_TOOL_STEPS_BEFORE_NUDGE: u32 = 2;

const SILENT_NUDGE: &str = "Summarize what you just did.";

const SILENT_TOOL_STEPS_BEFORE_REPORT: u32 = 8;

const SILENT_REPORT_NUDGE: &str =
    "You have taken {n} tool steps in a row without telling the user anything. In one or two \
     sentences, say what you found and what you do next, then continue the task in the same reply; \
     do not stop or wait for a reply.";

const CHECKPOINT_INTERVAL: Duration = Duration::from_secs(45 * 60);

const CHECKPOINT_KIND: &str = "checkpoint";

const CHECKPOINT_NOTE: &str = "This turn has run for {n} minutes. If the work is converging, \
     continue. If it is not, stop and report what works and what does not rather than trying \
     further variations.";

const EMPTY_FINAL_TEXT: &str = "Done.";

pub(crate) const OUTCOME_REASK: &str = "Your final message did not end with an outcome line. \
     Reply with only that line, unquoted and alone: `OUTCOME done`; `OUTCOME blocked` and one \
     concrete question or missing prerequisite; or `OUTCOME dropped` and one sentence of reason.";

pub(crate) const OUTCOME_REASK_KIND: &str = "outcome";

const FAILED_TURN: &str = "Your previous turn ended before completion because the model \
     provider failed. Any tool calls it made already ran and their effects remain; check them \
     before repeating any.";

const EMPTY_RESPONSE_NOTICE: &str = "the model returned an empty response";

const CONTEXT_OVERFLOW_NOTICE: &str =
    "the provider rejected the request as over its context window — compacting and retrying";

const IMAGE_REJECTED_NOTICE: &str =
    "this model rejected image input — the attached images were removed and the request retried";

const TOO_LARGE_COMPACT_NOTICE: &str =
    "the provider rejected the request as too large — compacting and retrying";

pub(super) const REQUEST_TOO_LARGE_NOTICE: &str =
    "the provider rejected the request as too large — resending \
     with fewer of the oldest images; the conversation keeps them";

const NOTHING_LEFT_TO_COMPACT: &str = "nothing left to compact";

const STREAM_SETUP: &str = "stream setup";

const STREAM_ERROR: &str = "stream error";

const NANOS_PER_SECOND: u32 = 1_000_000_000;

fn jittered(delay: Duration, room: Duration, nanos: u32) -> Duration {
    let share = f64::from(nanos % NANOS_PER_SECOND) / f64::from(NANOS_PER_SECOND);
    (delay + (delay / 2).mul_f64(share)).min(room.max(delay))
}

fn with_jitter(delay: Duration, room: Duration) -> Duration {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
    jittered(delay, room, nanos)
}

async fn sleep_before_retry(delay: Duration, room: Duration, cap: Option<Duration>) {
    let delay = with_jitter(delay, room);
    tokio::time::sleep(cap.map_or(delay, |cap| delay.min(cap))).await;
}

fn checkpoints_due(elapsed: Duration) -> u64 {
    elapsed.as_secs() / CHECKPOINT_INTERVAL.as_secs()
}

fn checkpoint_note(elapsed: Duration) -> String {
    let minutes = elapsed.as_secs() / 60;
    framed_block(CHECKPOINT_KIND, &CHECKPOINT_NOTE.replace("{n}", &minutes.to_string()))
}

fn silent_report_note(steps: u32) -> String {
    framed_block("nudge", &SILENT_REPORT_NUDGE.replace("{n}", &steps.to_string()))
}

pub(super) fn failed_turn_note() -> String {
    framed_block("failed", FAILED_TURN)
}

fn truncation_note(max_output_tokens: u64) -> String {
    let body = format!(
        "your response was cut off at the max_tokens limit ({max_output_tokens}). Continue in \
         smaller pieces."
    );
    framed_block("truncated", &body)
}

impl Session<'_> {
    fn replied(&mut self, usage: Option<Usage>, prefix: &Prefix) {
        let messages = self.state.history.messages();
        self.state.compactor.replied(usage.as_ref(), prefix, messages);
    }

    pub(super) async fn run_turn(&mut self) -> Result<(), Closed> {
        self.emit(AgentEvent::TurnStarted)?;
        self.state.loop_guard.reset();
        crate::dbglog!(
            "agent.turn",
            "turn start; model={} messages={}",
            self.backend.model_name(),
            self.state.history.len()
        );
        let tool_defs = self.config.tools.definitions();
        let prefix = Prefix::of(self.backend.model_name(), &self.config.system_prompt, &tool_defs);
        let mut silent_tool_steps = 0u32;
        let mut nudged = false;
        let mut report_nudged = false;
        let mut follows_truncation = false;
        let mut outcome_reasked = false;
        let mut ran_tools = false;
        let started = Instant::now();
        let mut checkpoints = 0u64;

        let backend = self.keyed_backend();
        let config = self.config;

        loop {
            let mut chain = retry::Chain::default();
            let mut recovery = TurnRecovery::default();
            let (read, max_output_tokens) = loop {
                if self.state.learned.rejects_images(self.backend.model_name())
                    && strip_images(&mut self.state.history) > 0
                {
                    self.save()?;
                }
                let Some(max_output_tokens) = self.fit(&prefix).await? else {
                    crate::dbglog!("agent.turn", "turn completed (interrupted while compacting)");
                    return self.end_interrupted_turn();
                };
                let limit = self.state.learned.image_limit(self.backend.model_name());
                let messages = request_view(self.state.history.messages(), limit).into_owned();
                let sent = images_in(&messages);
                let request = Request {
                    system: &config.system_prompt,
                    messages: &messages,
                    tools: &tool_defs,
                    max_output_tokens,
                };
                let open = self.open_once(backend.as_ref(), request, &mut chain).await;
                let (what, err, evidence) = match open? {
                    Opened::Stream(stream) => match self.read_stream(stream).await? {
                        ReadResult::Finished { turn, interrupted } => {
                            break ((*turn, interrupted), max_output_tokens)
                        }
                        ReadResult::Error { err, progress, streamed } => {
                            let now = Instant::now().into_std();
                            let evidence = chain.record(err.cause(), progress, streamed, now);
                            (STREAM_ERROR, err, evidence)
                        }
                    },
                    Opened::Interrupted => {
                        crate::dbglog!(
                            "agent.turn",
                            "turn completed (interrupted while connecting)"
                        );
                        return self.end_interrupted_turn();
                    }
                    Opened::Failed(err, evidence) => (STREAM_SETUP, err, evidence),
                };
                let handled = self
                    .handle_stream_failure(evidence, &mut recovery, sent, what, &err, &mut chain)
                    .await?;
                if !handled {
                    return Ok(());
                }
                self.inject_steering()?;
            };
            let (turn, interrupted_stream) = read;
            let tool_uses = turn.tool_uses();
            let cut = turn.cut_calls();
            let usage = turn.usage();
            let truncated = turn.truncated();
            let advise = truncated && !follows_truncation;
            follows_truncation = truncated;
            let spoke = turn.spoke();
            let mut said = turn.reply.text();
            let mut reply = turn.reply();

            let ending =
                tool_uses.is_empty() && cut.is_empty() && !interrupted_stream && !truncated;
            let nudge =
                ending && !spoke && !nudged && silent_tool_steps >= SILENT_TOOL_STEPS_BEFORE_NUDGE;
            let canned = ending && !spoke && nudged;
            if canned {
                let done = Reply::text_item(EMPTY_FINAL_TEXT);
                let mut canned_reply = reply.unwrap_or_else(|| turn.reply.clone());
                canned_reply.items.push(done);
                reply = Some(canned_reply);
                self.emit(AgentEvent::TextDelta(EMPTY_FINAL_TEXT.to_string()))?;
                said.push_str(EMPTY_FINAL_TEXT);
            }

            if truncated {
                self.emit(AgentEvent::OutputTruncated {
                    max_output_tokens,
                    tool_call_cut: !cut.is_empty(),
                })?;
            }

            if !turn.answered() && !canned && !interrupted_stream && !truncated {
                self.emit(AgentEvent::Notice { text: EMPTY_RESPONSE_NOTICE.to_string() })?;
            }

            if let Some(usage) = usage {
                self.state.usage.record(&usage);
                self.emit_usage()?;
            }
            if interrupted_stream {
                if let Some(reply) = reply {
                    self.record(Message::Reply(reply));
                    crate::dbglog!("agent.turn", "turn completed (interrupted mid-stream)");
                } else {
                    crate::dbglog!("agent.turn", "turn completed (interrupted before any output)");
                }
                return self.end_interrupted_turn();
            }

            if let Some(failure) = turn.failure() {
                self.replied(usage, &prefix);
                crate::dbglog!("agent.turn", "turn failed: {}", failure);
                return if ran_tools { self.end_failed_turn(failure) } else { self.fail(failure) };
            }

            if let Some(reply) = reply {
                self.record(Message::Reply(reply));
            }
            self.replied(usage, &prefix);

            if nudge {
                nudged = true;
                self.push_note(framed_block("nudge", SILENT_NUDGE));
                self.save()?;
                continue;
            }

            if tool_uses.is_empty() {
                if !cut.is_empty() {
                    let parts = entries::cut_off(&cut);
                    self.record(Message::User(UserMessage { author: Author::User, parts }));
                } else if advise {
                    self.push_note(truncation_note(max_output_tokens));
                }
                let reask = config.reask_missing_outcome
                    && cut.is_empty()
                    && !truncated
                    && !outcome_reasked
                    && self.state.pending_user.is_empty()
                    && !crate::agent::outcome::well_formed(&said);
                if reask {
                    outcome_reasked = true;
                    self.push_note(framed_block(OUTCOME_REASK_KIND, OUTCOME_REASK));
                }
                if truncated && !advise {
                    self.state.history.fail(output_limit_error(max_output_tokens));
                }
                self.save()?;
                if reask && !said.is_empty() && !said.ends_with('\n') {
                    self.emit(AgentEvent::TextDelta("\n".to_string()))?;
                }
                if advise || reask {
                    continue;
                }
                crate::dbglog!("agent.turn", "turn completed (no tool_use; end of turn)");
                self.emit(AgentEvent::TurnCompleted)?;
                return Ok(());
            }
            self.save()?;
            silent_tool_steps = if spoke { 0 } else { silent_tool_steps.saturating_add(1) };
            let report = !report_nudged && silent_tool_steps == SILENT_TOOL_STEPS_BEFORE_REPORT;
            if report {
                report_nudged = true;
            }

            let tools: Vec<String> = tool_uses.iter().map(|tu| tu.name.clone()).collect();
            let batch = self.execute_tools(tool_uses).await?;
            ran_tools = true;
            let mut notes = Vec::new();
            if advise && cut.is_empty() {
                notes.push(truncation_note(max_output_tokens));
            }
            if report {
                notes.push(silent_report_note(silent_tool_steps));
            }
            let interrupted = batch.interrupted;
            let loop_guard_stop = batch.loop_guard_stop;
            let steer = !interrupted && !loop_guard_stop;
            let elapsed = started.elapsed();
            let due = checkpoints_due(elapsed);
            if steer && due > checkpoints {
                checkpoints = due;
                notes.push(checkpoint_note(elapsed));
            }
            self.push_tool_results(batch, &tools, &cut, notes, steer)?;

            if interrupted {
                crate::dbglog!("agent.turn", "turn completed (interrupted during tool exec)");
                return self.end_interrupted_turn();
            }
            self.save()?;
            if loop_guard_stop {
                crate::dbglog!("agent.turn", "turn completed (loop guard terminated the turn)");
                self.emit(AgentEvent::TurnCompleted)?;
                return Ok(());
            }
        }
    }

    pub(super) async fn open_stream(
        &mut self,
        backend: &dyn CompletionBackend,
        request: Request<'_>,
        chain: &mut retry::Chain,
    ) -> Result<Opened, Closed> {
        loop {
            let (err, evidence) = match self.open_once(backend, request, chain).await? {
                Opened::Failed(err, evidence) => (err, evidence),
                opened => return Ok(opened),
            };
            let retry::Decision::RetryRequest { delay } = retry::decide(&evidence) else {
                return Ok(Opened::Failed(err, evidence));
            };
            if !self.retry_after(STREAM_SETUP, &evidence, delay, &err, chain).await? {
                return Ok(Opened::Interrupted);
            }
        }
    }

    async fn open_once(
        &mut self,
        backend: &dyn CompletionBackend,
        request: Request<'_>,
        chain: &mut retry::Chain,
    ) -> Result<Opened, Closed> {
        let Some(opened) = self.race_interrupt(backend.stream(request)).await? else {
            return Ok(Opened::Interrupted);
        };
        match opened {
            Ok(stream) => Ok(Opened::Stream(stream)),
            Err(err) => {
                let now = Instant::now().into_std();
                let evidence = chain.record(err.cause(), 0, Duration::ZERO, now);
                Ok(Opened::Failed(err, evidence))
            }
        }
    }

    async fn retry_after(
        &mut self,
        what: &str,
        evidence: &retry::Evidence,
        delay: Duration,
        err: &BackendError,
        chain: &mut retry::Chain,
    ) -> Result<bool, Closed> {
        crate::dbglog!(
            "agent.turn",
            "{}: retry attempt={} elapsed_s={} delay_ms={}: {}",
            what,
            evidence.attempt,
            evidence.elapsed.as_secs(),
            delay.as_millis(),
            err
        );
        self.emit(AgentEvent::Retrying {
            attempt: evidence.attempt,
            delay_ms: delay.as_millis() as u64,
            reason: chain.untold(err.retry_reason()),
        })?;
        let cap = self.config.retry_delay_cap;
        let room = retry::RECOVERY_WINDOW.saturating_sub(evidence.elapsed);
        Ok(self.race_interrupt(sleep_before_retry(delay, room, cap)).await?.is_some())
    }

    pub(super) async fn race_interrupt<F: std::future::Future>(
        &mut self,
        fut: F,
    ) -> Result<Option<F::Output>, Closed> {
        self.race_noting_steers(fut, &AtomicBool::new(false)).await
    }

    pub(super) async fn race_noting_steers<F: std::future::Future>(
        &mut self,
        fut: F,
        steered: &AtomicBool,
    ) -> Result<Option<F::Output>, Closed> {
        tokio::pin!(fut);
        let mut commands_open = true;
        loop {
            tokio::select! {
                out = &mut fut => return Ok(Some(out)),
                cmd = self.commands.recv(), if commands_open => match cmd {
                    None => commands_open = false,
                    Some(cmd) => {
                        if self.interrupts(cmd)? {
                            return Ok(None);
                        }
                        if !self.state.pending_user.is_empty() {
                            steered.store(true, Ordering::SeqCst);
                        }
                    }
                },
            }
        }
    }

    fn end_failed_turn(&mut self, error: String) -> Result<(), Closed> {
        self.state.history.halt(Halt::Kept);
        self.fail(error)
    }

    fn fail(&mut self, error: String) -> Result<(), Closed> {
        self.state.history.fail(error.clone());
        self.save()?;
        self.emit(AgentEvent::Error(error))
    }

    fn end_interrupted_turn(&mut self) -> Result<(), Closed> {
        if self.state.history.awaits_model() {
            self.record(entries::stopped_note());
            self.state.history.halt(Halt::Stopped);
        }
        self.save()?;
        self.emit(AgentEvent::Interrupted)?;
        self.emit(AgentEvent::TurnCompleted)
    }

    async fn handle_stream_failure(
        &mut self,
        evidence: retry::Evidence,
        recovery: &mut TurnRecovery,
        sent: ImageLoad,
        what: &str,
        err: &BackendError,
        chain: &mut retry::Chain,
    ) -> Result<bool, Closed> {
        let msg = &err.to_string();
        let evidence = retry::Evidence {
            overflow_recovery: recovery.overflow,
            image_recovery: recovery.image,
            images_in_request: sent.count > 0,
            size_retries: recovery.size_retries,
            ..evidence
        };
        match retry::decide(&evidence) {
            retry::Decision::ShrinkImagesAndRetry => {
                recovery.size_retries += 1;
                let limit = self.state.learned.shrink_image_limit(self.backend.model_name(), sent);
                crate::dbglog!(
                    "agent.turn",
                    "{}: request too large with {} image(s) of {} bytes; limit now {} image(s) of \
                     {} bytes: {}",
                    what,
                    sent.count,
                    sent.bytes,
                    limit.count,
                    limit.bytes,
                    msg
                );
                self.emit(AgentEvent::Notice { text: REQUEST_TOO_LARGE_NOTICE.to_string() })?;
                Ok(true)
            }
            retry::Decision::StripImagesAndRetry => {
                recovery.image = retry::Recovery::Spent;
                if evidence.cause == retry::Cause::ImageRejected {
                    self.state.learned.learn_images_rejected(self.backend.model_name());
                }
                let removed = strip_images(&mut self.state.history);
                self.save()?;
                crate::dbglog!(
                    "agent.turn",
                    "{}: the model rejected image input; removed {} image(s) and retrying: {}",
                    what,
                    removed,
                    msg
                );
                self.emit(AgentEvent::Notice { text: IMAGE_REJECTED_NOTICE.to_string() })?;
                Ok(true)
            }
            retry::Decision::CompactAndRetry => {
                recovery.overflow = retry::Recovery::Spent;
                crate::dbglog!("agent.turn", "{}: over the window, compacting then retrying", what);
                self.learn_window_from_overflow(msg)?;
                let notice = match evidence.cause {
                    retry::Cause::RequestTooLarge => TOO_LARGE_COMPACT_NOTICE,
                    _ => CONTEXT_OVERFLOW_NOTICE,
                };
                self.emit(AgentEvent::Notice { text: notice.to_string() })?;
                let limits = self.spec();
                let messages = self.state.history.messages();
                let Some(summary) = self.state.compactor.overflowed(messages, limits) else {
                    if self.state.compactor.trims_after_overflow(messages, limits) {
                        *chain = retry::Chain::default();
                        return Ok(true);
                    }
                    self.end_failed_turn(format!("{what}: {NOTHING_LEFT_TO_COMPACT}: {msg}"))?;
                    return Ok(false);
                };
                match self.summarize(summary).await? {
                    Summarized::Applied(compacted) => {
                        *chain = retry::Chain::default();
                        self.emit(compacted)?;
                        Ok(true)
                    }
                    Summarized::Failed(why) => {
                        self.end_failed_turn(format!("{what}: {COMPACTION_FAILED}: {why}: {msg}"))?;
                        Ok(false)
                    }
                    Summarized::Interrupted => {
                        self.end_interrupted_turn()?;
                        Ok(false)
                    }
                }
            }
            retry::Decision::RetryRequest { delay } => {
                if self.retry_after(what, &evidence, delay, err, chain).await? {
                    return Ok(true);
                }
                self.end_interrupted_turn()?;
                Ok(false)
            }
            retry::Decision::Stop { reason } => {
                crate::dbglog!("agent.turn", "{}: giving up ({}): {}", what, reason, msg);
                self.end_failed_turn(format!("{what}: {reason}: {msg}"))?;
                Ok(false)
            }
        }
    }

    async fn read_stream(&mut self, mut stream: BackendStream) -> Result<ReadResult, Closed> {
        let mut commands_open = true;
        let mut progress = 0u64;
        let mut first_event = None;
        let streamed = |first_event: Option<Instant>| {
            first_event.map_or(Duration::ZERO, |at: Instant| at.elapsed())
        };

        let interrupted = loop {
            tokio::select! {
                item = stream.next() => {
                    if matches!(item, Some(Ok(_))) {
                        progress += 1;
                        first_event.get_or_insert_with(Instant::now);
                    }
                    match item {
                        None => break false,
                        Some(Ok(Live::Text(delta))) => {
                            crate::dbglog!("core.stream", "TextDelta len={}", delta.chars().count());
                            self.emit(AgentEvent::TextDelta(delta))?;
                        }
                        Some(Ok(Live::Reasoning(delta))) => {
                            self.emit(AgentEvent::ReasoningDelta(delta))?;
                        }
                        Some(Ok(Live::Progress { bytes })) => {
                            self.emit(AgentEvent::Received { bytes })?;
                        }
                        Some(Err(err)) => {
                            let streamed = streamed(first_event);
                            return Ok(ReadResult::Error { err, progress, streamed });
                        }
                    }
                }
                cmd = self.commands.recv(), if commands_open => match cmd {
                    None => commands_open = false,
                    Some(cmd) => {
                        if self.interrupts(cmd)? {
                            crate::dbglog!("core.stream", "interrupt received; canceling stream");
                            break true;
                        }
                    }
                },
            }
        };

        let turn = if interrupted {
            stream.partial()
        } else {
            match stream.finish().await {
                Ok(turn) => turn,
                Err(err) => {
                    let streamed = streamed(first_event);
                    return Ok(ReadResult::Error { err, progress, streamed });
                }
            }
        };
        crate::dbglog!(
            "core.stream",
            "read ended: items={} interrupted={}",
            turn.reply.items.len(),
            interrupted
        );
        Ok(ReadResult::Finished { turn: Box::new(turn), interrupted })
    }

    fn push_tool_results(
        &mut self,
        batch: ToolBatch,
        tools: &[String],
        cut: &[ToolUse],
        notes: Vec<String>,
        steer: bool,
    ) -> Result<(), Closed> {
        let mut output: Vec<UserPart> = batch
            .results
            .iter()
            .zip(tools)
            .map(|(result, tool)| entries::output(result, tool))
            .collect();
        output.extend(entries::cut_off(cut));
        for (call_id, image) in batch.images {
            output.push(UserPart::Text(image_tag(&call_id, &image)));
            output.push(UserPart::Image(image));
        }
        self.record(Message::User(UserMessage { author: Author::User, parts: output }));
        for note in notes {
            self.push_note(note);
        }
        if !steer {
            return Ok(());
        }
        self.inject_steering()
    }

    fn inject_steering(&mut self) -> Result<(), Closed> {
        let steered: Vec<String> = self.state.pending_user.drain(..).collect();
        if !steered.is_empty() {
            for text in steered {
                self.record(entries::steering(&text));
            }
            self.emit(AgentEvent::SteeringInjected)?;
        }
        Ok(())
    }

    fn learn_window_from_overflow(&mut self, detail: &str) -> Result<(), Closed> {
        let Some(tokens) = retry::window_from_overflow(detail) else { return Ok(()) };
        if tokens >= self.spec().window {
            return Ok(());
        }
        crate::dbglog!("agent.context", "the provider named a {} token window", tokens);
        self.state.learned.learn_window(&self.backend.window_key(), tokens);
        self.emit(AgentEvent::ContextWindowLearned { window: tokens })
    }
}

pub(super) fn image_tag(call_id: &str, image: &ImageData) -> String {
    format!(
        "<remex:image tool_call_id=\"{}\" name=\"{}\"/>",
        crate::agent::injection::escape_attr(call_id),
        crate::agent::injection::escape_attr(&image.name)
    )
}

#[derive(Debug)]
enum ReadResult {
    Finished { turn: Box<Turn>, interrupted: bool },
    Error { err: BackendError, progress: u64, streamed: Duration },
}

#[derive(Debug, Default)]
struct TurnRecovery {
    overflow: retry::Recovery,
    image: retry::Recovery,
    size_retries: u32,
}

pub(super) enum Opened {
    Stream(BackendStream),
    Failed(BackendError, retry::Evidence),
    Interrupted,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jitter_adds_up_to_half_the_delay_in_proportion_to_its_seed_but_never_past_the_room() {
        let secs = Duration::from_secs;
        let millis = Duration::from_millis;
        let wide = secs(3600);
        let cases = [
            (secs(30), wide, 0, secs(30)),
            (secs(30), wide, 500_000_000, millis(37_500)),
            (secs(1), wide, 250_000_000, millis(1_125)),
            (secs(30), secs(40), 999_999_999, secs(40)),
            (secs(30), secs(10), 500_000_000, secs(30)),
            (Duration::ZERO, wide, 500_000_000, Duration::ZERO),
            (Duration::from_nanos(1), wide, 999_999_999, Duration::from_nanos(1)),
        ];
        for (delay, room, nanos, want) in cases {
            assert_eq!(jittered(delay, room, nanos), want, "{delay:?} {room:?} {nanos}");
        }
        for nanos in (0..NANOS_PER_SECOND).step_by(37_000_001) {
            let got = jittered(secs(30), wide, nanos);
            assert!(got >= secs(30) && got < secs(45), "{nanos}: {got:?}");
        }
    }

    #[test]
    fn the_silent_report_nudge_asks_for_progress_and_never_to_wait_for_the_user() {
        let note = silent_report_note(8);
        assert!(note.contains("8 tool steps in a row without telling the user anything"), "{note}");
        assert!(note.contains("continue the task in the same reply"), "{note}");
        for forbidden in ["Stop here", "wait for the user", "before taking further steps"] {
            assert!(!note.contains(forbidden), "{forbidden:?} in {note}");
        }
    }

    #[test]
    fn a_checkpoint_falls_due_at_each_whole_interval_of_the_turn() {
        let minutes = |m: u64| Duration::from_secs(m * 60);
        let table: &[(Duration, u64)] = &[
            (Duration::ZERO, 0),
            (minutes(30), 0),
            (minutes(45) - Duration::from_millis(1), 0),
            (minutes(45), 1),
            (minutes(89), 1),
            (minutes(90), 2),
            (minutes(136), 3),
        ];
        for (elapsed, due) in table {
            assert_eq!(checkpoints_due(*elapsed), *due, "at {elapsed:?}");
        }
    }

    #[test]
    fn a_checkpoint_states_the_whole_minutes_the_turn_has_run() {
        let note = checkpoint_note(Duration::from_secs(121 * 60 + 59));
        let opening = "<remex:checkpoint>\nThis turn has run for 121 minutes. If the work is \
                       converging, continue. ";
        assert!(note.starts_with(opening), "{note}");
        let closing = "rather than trying further variations.\n</remex:checkpoint>";
        assert!(note.ends_with(closing), "{note}");
    }
}
