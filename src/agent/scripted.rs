use std::collections::VecDeque;
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;

use crate::agent::backend::{BackendStream, CompletionBackend, Finish, Live, Request, ToolUse};
use crate::agent::error::BackendError;
use crate::agent::history::Usage;
use crate::agent::responses::reply::{Event, Fold, Part};

pub const TEST_SCRIPT_ENV: &str = "REMEX_TEST_SCRIPT";

const SCRIPT: &str = "remex.script";

const SCRIPT_TAG: &str = "script.raw";

#[derive(Debug)]
pub enum ScriptItem {
    Text(String),
    Reasoning(String),
    Call(ToolUse),
    CutCall(ToolUse),
    Usage(Usage),
    Stop(Finish),
    Pause(Duration),
    Hang,
    Fail(BackendError),
}

enum Step {
    Send(Box<Event>),
    Pause(Duration),
    Hang,
}

#[derive(Default)]
struct Steps {
    steps: Vec<Step>,
    open_text: String,
    finish: Option<Finish>,
}

impl Steps {
    fn send(&mut self, event: Event) {
        self.steps.push(Step::Send(Box::new(event)));
    }

    fn text(&mut self, fragment: String) {
        self.open_text.push_str(&fragment);
        self.send(Event::Live(Live::Text(fragment)));
    }

    fn part(&mut self, part: Part) {
        self.close_text();
        self.send(Event::Part(part));
    }

    fn close_text(&mut self) {
        if !self.open_text.is_empty() {
            let text = std::mem::take(&mut self.open_text);
            self.send(Event::Part(Part::text(text)));
        }
    }

    fn ended(mut self) -> Vec<Step> {
        self.close_text();
        let finish = self.finish.take().unwrap_or(Finish::Stop);
        self.send(Event::Ended(finish));
        self.steps
    }
}

impl BackendStream {
    pub fn script(items: impl IntoIterator<Item = ScriptItem>) -> Self {
        let mut steps = Steps::default();
        let mut ends = true;
        for item in items {
            match item {
                ScriptItem::Text(text) => steps.text(text),
                ScriptItem::Reasoning(text) => steps.part(Part::item(serde_json::json!({
                    "type": "reasoning",
                    "summary": [{ "type": "summary_text", "text": text }],
                }))),
                ScriptItem::Call(call) => steps.part(Part::call(call)),
                ScriptItem::CutCall(call) => steps.part(Part::cut_call(call)),
                ScriptItem::Usage(usage) => steps.send(Event::Usage(usage)),
                ScriptItem::Stop(reason) => steps.finish = Some(reason),
                ScriptItem::Pause(delay) => steps.steps.push(Step::Pause(delay)),
                ScriptItem::Hang => {
                    steps.steps.push(Step::Hang);
                    ends = false;
                    break;
                }
                ScriptItem::Fail(err) => {
                    steps.send(Event::Failed(err));
                    ends = false;
                    break;
                }
            }
        }
        let steps = if ends { steps.ended() } else { steps.steps };
        let events = futures::stream::unfold(steps.into_iter(), |mut steps| async move {
            loop {
                match steps.next()? {
                    Step::Send(event) => return Some((*event, steps)),
                    Step::Pause(delay) => tokio::time::sleep(delay).await,
                    Step::Hang => futures::future::pending::<()>().await,
                }
            }
        });
        let reply = Fold::new(SCRIPT, SCRIPT_TAG);
        BackendStream::new(Box::pin(events), reply)
    }
}

#[derive(Debug, Deserialize)]
struct Script {
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    responses: Vec<ScriptResponse>,
}

#[derive(Debug, Deserialize)]
struct ScriptResponse {
    #[serde(default)]
    items: Vec<JsonItem>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum JsonItem {
    TextDelta {
        text: String,
        #[serde(default)]
        delay_ms: u64,
    },
    ToolUse {
        id: String,
        name: String,
        #[serde(default)]
        arguments: serde_json::Value,
        #[serde(default)]
        delay_ms: u64,
    },
    Usage {
        #[serde(default)]
        input_tokens: u64,
        #[serde(default)]
        output_tokens: u64,
        #[serde(default)]
        cache_read_tokens: u64,
    },
    Stop {
        #[serde(default)]
        reason: String,
    },
}

pub struct ScriptedBackend {
    model: String,
    responses: Mutex<VecDeque<ScriptResponse>>,
}

impl ScriptedBackend {
    pub fn from_json(json: &str) -> Result<Self, BackendError> {
        let script: Script = serde_json::from_str(json)
            .map_err(|e| BackendError::Init(format!("invalid REMEX_TEST_SCRIPT json: {e}")))?;
        Ok(Self {
            model: script.model.unwrap_or_else(|| "scripted".to_string()),
            responses: Mutex::new(script.responses.into_iter().collect()),
        })
    }

    pub fn from_path(path: impl AsRef<Path>) -> Result<Self, BackendError> {
        let path = path.as_ref();
        let json = std::fs::read_to_string(path).map_err(|e| {
            BackendError::Init(format!("cannot read REMEX_TEST_SCRIPT {}: {e}", path.display()))
        })?;
        Self::from_json(&json)
    }
}

fn finish_reason(named: &str) -> Finish {
    match named {
        "tool_use" | "end_turn" | "" => Finish::Stop,
        "length" => Finish::Length,
        "content_filter" => Finish::ContentFilter,
        other => Finish::Other(other.to_string()),
    }
}

fn script_items(item: JsonItem) -> Vec<ScriptItem> {
    let paused = |delay_ms: u64, item: ScriptItem| {
        let pause = (delay_ms > 0).then(|| ScriptItem::Pause(Duration::from_millis(delay_ms)));
        pause.into_iter().chain([item]).collect()
    };
    match item {
        JsonItem::TextDelta { text, delay_ms } => paused(delay_ms, ScriptItem::Text(text)),
        JsonItem::ToolUse { id, name, arguments, delay_ms } => {
            paused(delay_ms, ScriptItem::Call(ToolUse { id, name, arguments }))
        }
        JsonItem::Usage { input_tokens, output_tokens, cache_read_tokens } => {
            vec![ScriptItem::Usage(Usage {
                input_tokens: Some(input_tokens),
                output_tokens: Some(output_tokens),
                cached_input_tokens: Some(cache_read_tokens),
                ..Usage::default()
            })]
        }
        JsonItem::Stop { reason } => vec![ScriptItem::Stop(finish_reason(&reason))],
    }
}

#[async_trait]
impl CompletionBackend for ScriptedBackend {
    async fn stream(&self, _request: Request<'_>) -> Result<BackendStream, BackendError> {
        let response = self.responses.lock().expect("no panic holds this lock").pop_front();
        let items = response.map(|r| r.items).unwrap_or_default();
        Ok(BackendStream::script(items.into_iter().flat_map(script_items)))
    }

    fn model_name(&self) -> &str {
        &self.model
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::backend::Turn;
    use crate::agent::history::{Reply, Stop};
    use crate::agent::retry::Cause;

    async fn drain(backend: &ScriptedBackend) -> (Vec<Live>, Turn) {
        let request = Request { system: "", messages: &[], tools: &[], max_output_tokens: 1 };
        let (live, turn) = backend.stream(request).await.unwrap().drain().await;
        (live, turn.expect("a scripted reply ends"))
    }

    fn call(id: &str, name: &str) -> ToolUse {
        ToolUse {
            id: id.into(),
            name: name.into(),
            arguments: serde_json::json!({"path": "a.txt"}),
        }
    }

    #[tokio::test]
    async fn replays_text_then_stop() {
        let backend = ScriptedBackend::from_json(
            r#"{"model":"m","responses":[{"items":[
                {"type":"text_delta","text":"hi"},
                {"type":"stop","reason":"end_turn"}
            ]}]}"#,
        )
        .unwrap();
        assert_eq!(backend.model_name(), "m");
        let (live, turn) = drain(&backend).await;
        assert!(live.contains(&Live::Text("hi".to_string())), "{live:?}");
        assert_eq!(turn.reply.items, vec![Reply::text_item("hi")]);
        assert_eq!((turn.finish, turn.reply.stop), (Finish::Stop, Stop::Done));
    }

    #[tokio::test]
    async fn each_stream_call_pops_the_next_response() {
        let backend = ScriptedBackend::from_json(
            r#"{"responses":[
                {"items":[{"type":"tool_use","id":"t1","name":"shell","arguments":{"command":"echo hi"}},{"type":"stop","reason":"tool_use"}]},
                {"items":[{"type":"text_delta","text":"done"},{"type":"stop","reason":"end_turn"}]}
            ]}"#,
        )
        .unwrap();

        let (_, first) = drain(&backend).await;
        let calls = first.tool_uses();
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert_eq!(calls[0].name, "shell");
        assert_eq!(calls[0].arguments["command"], "echo hi");
        assert_eq!(first.finish, Finish::Stop);

        let (_, second) = drain(&backend).await;
        assert_eq!(second.reply.items, vec![Reply::text_item("done")]);

        let (live, third) = drain(&backend).await;
        assert_eq!(live, vec![Live::Progress { bytes: 0 }], "only the end arrives");
        assert!(third.reply().is_none(), "{third:?}");
    }

    #[tokio::test]
    async fn usage_item_maps_through() {
        let backend = ScriptedBackend::from_json(
            r#"{"responses":[{"items":[{"type":"usage","input_tokens":100,"output_tokens":20,"cache_read_tokens":80}]}]}"#,
        )
        .unwrap();
        let (_, turn) = drain(&backend).await;
        let usage = turn.usage().expect("reported");
        assert_eq!(
            (usage.input_tokens, usage.output_tokens, usage.cached_input_tokens),
            (Some(100), Some(20), Some(80))
        );
    }

    #[tokio::test]
    async fn named_stop_reasons_map_to_their_finish_reasons() {
        let backend = ScriptedBackend::from_json(
            r#"{"responses":[
                {"items":[{"type":"stop","reason":"length"}]},
                {"items":[{"type":"stop","reason":"content_filter"}]},
                {"items":[{"type":"stop","reason":"guardrail"}]}
            ]}"#,
        )
        .unwrap();
        let wanted =
            [Finish::Length, Finish::ContentFilter, Finish::Other("guardrail".to_string())];
        for want in wanted {
            let (_, turn) = drain(&backend).await;
            assert_eq!(turn.finish, want);
        }
    }

    #[tokio::test]
    async fn consecutive_text_items_are_one_block_and_a_call_between_them_splits_it() {
        let stream = BackendStream::script([
            ScriptItem::Text("let me ".into()),
            ScriptItem::Text("look".into()),
            ScriptItem::Call(call("c1", "read")),
            ScriptItem::Text("done".into()),
        ]);
        let (live, turn) = stream.drain().await;
        let turn = turn.expect("the reply ends");
        assert_eq!(
            turn.reply.items,
            vec![
                Reply::text_item("let me look"),
                Reply::call_item(&call("c1", "read")),
                Reply::text_item("done"),
            ]
        );
        let texts: Vec<&Live> = live.iter().filter(|item| matches!(item, Live::Text(_))).collect();
        assert_eq!(
            texts,
            vec![
                &Live::Text("let me ".into()),
                &Live::Text("look".into()),
                &Live::Text("done".into()),
            ]
        );
    }

    #[tokio::test]
    async fn a_cut_call_is_listed_unfinished_and_never_reaches_the_tool_uses() {
        let stream = BackendStream::script([
            ScriptItem::Text("writing".into()),
            ScriptItem::CutCall(call("c1", "write")),
            ScriptItem::Stop(Finish::Length),
        ]);
        let turn = stream.drain().await.1.expect("the reply ends");
        assert_eq!(turn.cut_calls(), vec![call("c1", "write")], "{turn:?}");
        assert!(turn.tool_uses().is_empty(), "{turn:?}");
        assert!(turn.truncated());
        assert_eq!(turn.reply.items, vec![Reply::text_item("writing")]);
    }

    #[tokio::test]
    async fn a_scripted_failure_ends_the_reply_with_that_very_error_after_what_came_before() {
        let stream = BackendStream::script([
            ScriptItem::Text("partial".into()),
            ScriptItem::Fail(BackendError::completion(
                "slow down",
                Cause::Transient { retry_after: None },
            )),
            ScriptItem::Text("never".into()),
        ]);
        let (live, turn) = stream.drain().await;
        assert!(live.contains(&Live::Text("partial".into())), "{live:?}");
        assert!(!live.contains(&Live::Text("never".into())), "{live:?}");
        let err = turn.expect_err("the reply fails");
        assert_eq!(err.cause(), Cause::Transient { retry_after: None });
        assert!(err.to_string().contains("slow down"), "{err}");
    }

    #[tokio::test]
    async fn a_hung_reply_keeps_what_arrived_in_its_partial_turn() {
        let mut stream =
            BackendStream::script([ScriptItem::Text("partial".into()), ScriptItem::Hang]);
        let mut texts = Vec::new();
        while texts.is_empty() {
            if let Some(Ok(Live::Text(text))) = stream.next().await {
                texts.push(text);
            }
        }
        let pending = tokio::time::timeout(Duration::from_millis(20), stream.next()).await;
        assert!(pending.is_err(), "a hung reply sends nothing more");
        let partial = stream.partial();
        assert_eq!(partial.reply.items, vec![Reply::text_item("partial")]);
        assert_eq!(partial.reply.stop, Stop::Aborted);
    }

    #[tokio::test]
    async fn a_delayed_item_arrives_after_its_pause() {
        let backend = ScriptedBackend::from_json(
            r#"{"responses":[{"items":[{"type":"text_delta","text":"slow","delay_ms":30}]}]}"#,
        )
        .unwrap();
        let started = std::time::Instant::now();
        let (_, turn) = drain(&backend).await;
        assert!(started.elapsed() >= Duration::from_millis(30));
        assert_eq!(turn.reply.items, vec![Reply::text_item("slow")]);
    }

    #[test]
    fn invalid_json_is_an_init_error() {
        assert!(matches!(ScriptedBackend::from_json("not json"), Err(BackendError::Init(_))));
    }
}
