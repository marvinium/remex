use std::sync::Arc;

use crate::agent::agent_loop::{Closed, Session};
use crate::agent::compactor::{Ask, Clearing, Prefix, Step, Summary, Trimming};
use crate::agent::history::request_view;
use crate::agent::turn::Opened;
use crate::agent::{retry, AgentEvent, BackendStream, CompletionBackend, Message, Request, Turn};

const SUMMARY_PREVIEW_BYTES: usize = 200;

pub(super) const COMPACTION_FAILED: &str = "compaction failed";

const SENT_AS_IT_IS: &str = "the request goes as it is";

fn cleared_notice(cleared: &Clearing) -> String {
    format!(
        "The conversation nears the model's context window: cleared {} older tool outputs \
         (about {} tokens).",
        cleared.results, cleared.tokens
    )
}

fn trimmed_notice(trimmed: &Trimming) -> String {
    format!(
        "The newest tool outputs do not fit the model's context window: shortened {} of them \
         (about {} tokens cut).",
        trimmed.results, trimmed.tokens
    )
}

async fn drained(mut stream: BackendStream) -> Result<Turn, String> {
    loop {
        match stream.next().await {
            Some(Ok(_)) => {}
            Some(Err(err)) => return Err(err.to_string()),
            None => return stream.finish().await.map_err(|err| err.to_string()),
        }
    }
}

impl Session<'_> {
    pub(super) async fn fit(&mut self, prefix: &Prefix) -> Result<Option<u64>, Closed> {
        loop {
            let limits = self.spec();
            match self.state.compactor.decide(prefix, self.state.history.messages(), limits) {
                Step::Send { max_tokens } => return Ok(Some(max_tokens)),
                Step::Clear(clearing) => {
                    self.state.compactor.clear(&mut self.state.history, &clearing);
                    self.save()?;
                    self.emit(AgentEvent::Notice { text: cleared_notice(&clearing) })?;
                }
                Step::Trim(trimming) => {
                    self.state.compactor.trim(&mut self.state.history, &trimming);
                    self.save()?;
                    self.emit(AgentEvent::Notice { text: trimmed_notice(&trimming) })?;
                }
                Step::Summarize(summary) => match self.summarize(summary).await? {
                    Summarized::Applied(compacted) => self.emit(compacted)?,
                    Summarized::Failed(why) => self.emit(AgentEvent::Notice {
                        text: format!("{COMPACTION_FAILED}: {why}; {SENT_AS_IT_IS}"),
                    })?,
                    Summarized::Interrupted => return Ok(None),
                },
            }
        }
    }

    pub(super) async fn summarize(&mut self, summary: Summary) -> Result<Summarized, Closed> {
        let asked = match &summary.ask {
            Ask::InPlace { messages, max_tokens } => {
                self.ask_in_place(messages, *max_tokens).await?
            }
            Ask::Separate { system, prompt, max_tokens } => {
                self.ask_apart(system, prompt, *max_tokens).await?
            }
        };
        let Some(asked) = asked else { return Ok(Summarized::Interrupted) };
        let history = &mut self.state.history;
        match (self.state.compactor.summarized(history, summary, asked.as_ref().ok()), asked) {
            (Ok(applied), _) => {
                self.save()?;
                let preview =
                    crate::agent::tools::truncate(&applied.checkpoint, SUMMARY_PREVIEW_BYTES);
                Ok(Summarized::Applied(AgentEvent::Compacted {
                    compacted_messages: applied.removed,
                    summary_preview: preview,
                }))
            }
            (Err(_), Err(why)) => Ok(Summarized::Failed(why)),
            (Err(refused), Ok(_)) => Ok(Summarized::Failed(format!("summary refused: {refused}"))),
        }
    }

    async fn ask_in_place(
        &mut self,
        messages: &[Arc<Message>],
        max_output_tokens: u64,
    ) -> Result<Asked, Closed> {
        let config = self.config;
        let limit = self.state.learned.image_limit(self.backend.model_name());
        let messages = request_view(messages, limit);
        let tool_defs = config.tools.definitions();
        let backend = self.keyed_backend();
        let backend = backend.without_tool_calls().unwrap_or(backend);
        let request = Request {
            system: &config.system_prompt,
            messages: &messages,
            tools: &tool_defs,
            max_output_tokens,
        };
        self.complete(backend, request).await
    }

    async fn ask_apart(
        &mut self,
        system: &str,
        prompt: &str,
        max_output_tokens: u64,
    ) -> Result<Asked, Closed> {
        let messages = [Arc::new(Message::user(prompt))];
        let backend = self.keyed_backend();
        let request = Request { system, messages: &messages, tools: &[], max_output_tokens };
        self.complete(backend, request).await
    }

    async fn complete(
        &mut self,
        backend: Arc<dyn CompletionBackend>,
        request: Request<'_>,
    ) -> Result<Asked, Closed> {
        let mut chain = retry::Chain::default();
        let stream = match self.open_stream(backend.as_ref(), request, &mut chain).await? {
            Opened::Stream(stream) => stream,
            Opened::Failed(err, _) => return Ok(Some(Err(err.to_string()))),
            Opened::Interrupted => return Ok(None),
        };
        let asked = self.race_interrupt(drained(stream)).await?;
        if let Some(usage) = asked.as_ref().and_then(|turn| turn.as_ref().ok()?.usage()) {
            self.state.usage.record(&usage);
            self.emit_usage()?;
        }
        Ok(asked)
    }
}

type Asked = Option<Result<Turn, String>>;

pub(super) enum Summarized {
    Applied(AgentEvent),
    Failed(String),
    Interrupted,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{BackendError, ScriptItem};

    #[tokio::test]
    async fn a_drained_reply_fails_with_the_error_that_ended_it() {
        let failing = BackendStream::script([
            ScriptItem::Text("half".into()),
            ScriptItem::Fail(BackendError::completion("upstream fell over", retry::Cause::Connect)),
        ]);
        let failed = drained(failing).await;
        assert!(failed.is_err_and(|msg| msg.contains("upstream fell over")));
    }
}
