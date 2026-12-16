use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use futures::{FutureExt, StreamExt};
use tokio::sync::mpsc;

use crate::agent::agent_loop::{Closed, Session};
use crate::agent::tool_summary::summarize_tool_call;
use crate::agent::{
    AgentEvent, CallObservation, ImageData, ToolContext, ToolError, ToolOutput, ToolPayload,
    ToolResult, ToolUse, WriteAction,
};

const RESULT_SUMMARY_BYTES: usize = 200;

pub(super) const NOT_PERFORMED: &str = "Interrupted: this operation was not performed.";

pub const INTERRUPTED_BY_USER: &str = "Interrupted: the user stopped this call before it finished.";

pub const INTERRUPTED_PARTIAL_HEADING: &str =
    "Everything it had produced up to that point is below, and nothing beyond it exists.";

pub const DISPATCH_MAX_CONCURRENCY: usize = 8;

impl Session<'_> {
    pub(super) async fn execute_tools(
        &mut self,
        tool_uses: Vec<ToolUse>,
    ) -> Result<ToolBatch, Closed> {
        let summaries: Vec<String> =
            tool_uses.iter().map(|tu| summarize_tool_call(&self.config.tools, tu)).collect();
        let parallel_safe: Vec<bool> = tool_uses.iter().map(|tu| self.parallel_safe(tu)).collect();
        let runs = crate::agent::dispatch::plan(&parallel_safe);

        let mut outcomes: Vec<ToolOutcome> = Vec::with_capacity(tool_uses.len());
        let mut interrupted = false;

        for indices in runs {
            for &i in &indices {
                crate::dbglog!(
                    "agent.tool",
                    "exec start id={} name={} parallel_run={} summary={}",
                    tool_uses[i].id,
                    tool_uses[i].name,
                    indices.len(),
                    crate::agent::debug_log::trim(&summaries[i])
                );
                self.emit(AgentEvent::ToolCallStarted {
                    id: tool_uses[i].id.clone(),
                    name: tool_uses[i].name.clone(),
                    summary: summaries[i].clone(),
                    arguments: tool_uses[i].arguments.clone(),
                })?;
            }

            let produced: Vec<ToolOutcome> = if interrupted {
                indices.iter().map(|_| ToolOutcome::not_performed()).collect()
            } else if let [i] = indices[..] {
                vec![self.run_one_tool(&tool_uses[i], &mut interrupted).await?]
            } else {
                self.run_parallel(&tool_uses, &indices, &mut interrupted).await?
            };

            for (&i, mut outcome) in indices.iter().zip(produced) {
                self.redact_outcome(&tool_uses[i].name, &mut outcome);
                self.cap_result(&tool_uses[i], &mut outcome);
                crate::dbglog!(
                    "agent.tool",
                    "exec end id={} is_error={} result={}",
                    tool_uses[i].id,
                    outcome.is_error,
                    crate::agent::debug_log::trim(&outcome.content)
                );
                self.emit(AgentEvent::ToolCallCompleted {
                    id: tool_uses[i].id.clone(),
                    summary: crate::agent::tools::truncate(&outcome.content, RESULT_SUMMARY_BYTES),
                    is_error: outcome.is_error,
                    payload: outcome.payload.clone(),
                    images: outcome.images.clone(),
                })?;
                outcomes.push(outcome);
            }
        }

        let mut loop_guard_stop = false;
        if !interrupted {
            let round: Vec<CallObservation> = tool_uses
                .iter()
                .zip(&outcomes)
                .map(|(tu, o)| CallObservation {
                    tool: tu.name.clone(),
                    is_error: o.is_error,
                    message: o.content.clone(),
                    write_key: write_signature(tu, self.config.tools.write_action(&tu.name)),
                })
                .collect();
            if let Some(fired) = self.state.loop_guard.observe_round(&round) {
                outcomes[fired.index].content.push_str(&fired.directive);
                crate::dbglog!(
                    "agent.tool",
                    "loop guard fired (terminating={}): {}",
                    fired.terminate,
                    fired.notice
                );
                let message = fired.notice;
                self.emit(AgentEvent::LoopGuard { message, terminating: fired.terminate })?;
                loop_guard_stop = fired.terminate;
            }
        }

        let mut results = Vec::with_capacity(tool_uses.len());
        let mut images = Vec::new();
        for (tu, o) in tool_uses.into_iter().zip(outcomes) {
            images.extend(o.images.into_iter().map(|image| (tu.id.clone(), image)));
            results.push(ToolResult { id: tu.id, content: o.content, is_error: o.is_error });
        }

        Ok(ToolBatch { results, images, interrupted, loop_guard_stop })
    }

    fn parallel_safe(&self, tu: &ToolUse) -> bool {
        self.config.tools.get(&tu.name).is_some_and(|tool| tool.read_only())
    }

    pub(super) fn admit(
        &self,
        tool_use: &ToolUse,
    ) -> Result<Arc<dyn crate::agent::tool::Tool>, String> {
        let Some(tool) = self.config.tools.get(&tool_use.name) else {
            return Err(format!("unknown tool: {}", tool_use.name));
        };
        match crate::agent::tool::arguments_refusal(tool.as_ref(), tool_use) {
            Some(refusal) => Err(refusal),
            None => Ok(tool.clone()),
        }
    }

    pub(super) fn redact_outcome(&self, tool: &str, outcome: &mut ToolOutcome) {
        let ctx = &self.config.context;
        let (content, report) = ctx.redact_tool_output(tool, &outcome.content);
        outcome.content = content;
        if let Some(trailer) = report.trailer() {
            outcome.content.push('\n');
            outcome.content.push_str(&trailer);
        }
        match outcome.payload.as_mut() {
            Some(ToolPayload::FileEdit(edit)) => {
                edit.old = ctx.redact_values_only(&edit.old).0;
                edit.new = ctx.redact_values_only(&edit.new).0;
            }
            None => {}
        }
    }

    fn cap_result(&self, tool_use: &ToolUse, outcome: &mut ToolOutcome) {
        let cap = self.config.tools.max_result_bytes(&tool_use.name);
        if let Some(capped) =
            crate::agent::result_file::cap(&tool_use.name, &tool_use.id, &outcome.content, cap)
        {
            crate::dbglog!(
                "agent.tool",
                "result truncated id={} cap={} of {}",
                tool_use.id,
                cap,
                outcome.content.len()
            );
            outcome.content = capped;
        }
    }

    pub(super) async fn run_parallel(
        &mut self,
        tool_uses: &[ToolUse],
        indices: &[usize],
        interrupted: &mut bool,
    ) -> Result<Vec<ToolOutcome>, Closed> {
        let concurrency = DISPATCH_MAX_CONCURRENCY;
        let ctx = self.config.context.clone();
        let jobs: Vec<ParallelJob> = indices
            .iter()
            .enumerate()
            .map(|(slot, &i)| {
                let tu = &tool_uses[i];
                ParallelJob {
                    slot,
                    tool: self.admit(tu),
                    args: tu.arguments.clone(),
                    ctx: ctx.clone(),
                }
            })
            .collect();

        let stopped = AtomicBool::new(false);
        let stream = futures::stream::iter(jobs)
            .map(|job| run_parallel_job(job, &stopped))
            .buffer_unordered(concurrency);
        tokio::pin!(stream);

        let mut done: Vec<Option<ToolOutcome>> = vec![None; indices.len()];
        let all_done = async {
            while let Some((slot, outcome)) = stream.next().await {
                done[slot] = Some(outcome);
            }
        };
        if self.race_interrupt(all_done).await?.is_none() {
            *interrupted = true;
            stopped.store(true, Ordering::SeqCst);
        }

        while let Some((slot, outcome)) = stream.next().now_or_never().flatten() {
            done[slot] = Some(outcome);
        }

        Ok(done.into_iter().map(|o| o.unwrap_or_else(|| interrupted_outcome(""))).collect())
    }

    pub(super) async fn run_one_tool(
        &mut self,
        tool_use: &ToolUse,
        interrupted: &mut bool,
    ) -> Result<ToolOutcome, Closed> {
        let tool = match self.admit(tool_use) {
            Ok(tool) => tool,
            Err(refused) => return Ok(ToolOutcome::error(refused)),
        };

        let (partial_tx, mut partial_rx) = mpsc::unbounded_channel::<String>();
        let config = self.config;
        let fut = Box::pin(crate::agent::partial::scope(
            partial_tx,
            tool.execute(tool_use.arguments.clone(), &config.context),
        ));
        let finish = self.race_interrupt(fut).await?;
        *interrupted |= finish.is_none();
        let produced: Vec<String> = std::iter::from_fn(|| partial_rx.try_recv().ok()).collect();

        Ok(finish.map_or_else(|| interrupted_outcome(&produced.join("\n")), ToolOutcome::from))
    }
}

#[derive(Debug, Clone)]
pub(super) struct ToolOutcome {
    pub(super) content: String,
    pub(super) is_error: bool,
    payload: Option<ToolPayload>,
    pub(super) images: Vec<ImageData>,
}

impl ToolOutcome {
    pub(super) fn ok(content: String, payload: Option<ToolPayload>) -> Self {
        Self { content, is_error: false, payload, images: Vec::new() }
    }

    pub(super) fn error(content: impl Into<String>) -> Self {
        Self { content: content.into(), is_error: true, payload: None, images: Vec::new() }
    }

    fn not_performed() -> Self {
        Self::error(NOT_PERFORMED)
    }
}

impl From<Result<ToolOutput, ToolError>> for ToolOutcome {
    fn from(result: Result<ToolOutput, ToolError>) -> Self {
        match result {
            Ok(out) => Self { images: out.images, ..Self::ok(out.content, out.payload) },
            Err(err) => Self::error(err.to_string()),
        }
    }
}

pub(super) fn interrupted_outcome(produced: &str) -> ToolOutcome {
    let produced = produced.trim();
    if produced.is_empty() {
        return ToolOutcome::error(INTERRUPTED_BY_USER);
    }
    ToolOutcome::error(format!("{INTERRUPTED_BY_USER} {INTERRUPTED_PARTIAL_HEADING}\n\n{produced}"))
}

struct ParallelJob {
    slot: usize,
    tool: Result<Arc<dyn crate::agent::tool::Tool>, String>,
    args: serde_json::Value,
    ctx: ToolContext,
}

async fn run_parallel_job(job: ParallelJob, stopped: &AtomicBool) -> (usize, ToolOutcome) {
    let ParallelJob { slot, tool, args, ctx } = job;
    if stopped.load(Ordering::SeqCst) {
        return (slot, ToolOutcome::not_performed());
    }
    let outcome = match tool {
        Err(refused) => ToolOutcome::error(refused),
        Ok(tool) => tool.execute(args, &ctx).await.into(),
    };
    (slot, outcome)
}

pub(super) struct ToolBatch {
    pub(super) results: Vec<ToolResult>,
    pub(super) images: Vec<(String, ImageData)>,
    pub(super) interrupted: bool,
    pub(super) loop_guard_stop: bool,
}

fn write_signature(tool_use: &ToolUse, action: WriteAction) -> Option<String> {
    (action == WriteAction::File).then(|| format!("{}\u{1f}{}", tool_use.name, tool_use.arguments))
}
