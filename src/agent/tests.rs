use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use tokio::sync::mpsc;

use crate::agent::agent_loop::{LoopState, Session};
use crate::agent::compaction::Summarized;
use crate::agent::compactor::Summary;
use crate::agent::history::images_in;
use crate::agent::turn::REQUEST_TOO_LARGE_NOTICE;
use crate::agent::{
    entries, output_limit_error, retry, AgentCommand, AgentConfig, AgentEvent, BackendError,
    BackendStream, CompletionBackend, Finish, Halt, History, ImageData, Message, Reply, Request,
    ScriptItem, SessionUsage, ToolUse, UserPart,
};

struct InertBackend;

#[async_trait::async_trait]
impl CompletionBackend for InertBackend {
    async fn stream(&self, _request: Request<'_>) -> Result<BackendStream, BackendError> {
        unreachable!("the routing table never calls a backend")
    }

    fn model_name(&self) -> &str {
        "inert"
    }
}

#[test]
fn every_wait_point_queues_a_steer_and_hands_back_only_an_interrupt() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut fx = SessionFixture::new(dir.path());
    let cases =
        [(AgentCommand::Interrupt, true), (AgentCommand::UserMessage("steer".into()), false)];
    for (command, interrupts) in cases {
        let label = format!("{command:?}");
        let got = fx.session().interrupts(command).ok().expect("the event channel is open");
        assert_eq!(got, interrupts, "{label}");
    }
    assert_eq!(fx.state.pending_user, ["steer"]);
    let events = drained_events(&mut fx);
    assert!(
        matches!(events.as_slice(), [AgentEvent::Steered { text }] if text == "steer"),
        "got {events:?}"
    );
}

#[test]
fn a_failing_session_save_is_reported_once_as_an_error_and_the_turn_goes_on() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut fx = SessionFixture::new(dir.path());
    let log = fx.sessions().create("p1").unwrap();
    std::fs::remove_file(log.path()).unwrap();
    std::fs::create_dir_all(log.path()).unwrap();
    fx.state.log = Some(log);
    {
        let mut session = fx.session();
        session.push_note("one".into());
        assert!(session.save().is_ok());
        session.push_note("two".into());
        assert!(session.save().is_ok());
    }
    let events = drained_events(&mut fx);
    let stopped: Vec<&String> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::LogStopped(text) => Some(text),
            _ => None,
        })
        .collect();
    assert_eq!(stopped.len(), 1, "got {events:?}");
    assert!(stopped[0].starts_with("Session log stopped:"), "{}", stopped[0]);
    assert_eq!(fx.state.history.len(), 2, "the history keeps going in memory");
}

struct SessionFixture {
    config: AgentConfig,
    backend: Arc<dyn CompletionBackend>,
    cmd_tx: Option<mpsc::UnboundedSender<AgentCommand>>,
    commands: mpsc::UnboundedReceiver<AgentCommand>,
    events: mpsc::UnboundedSender<AgentEvent>,
    events_rx: mpsc::UnboundedReceiver<AgentEvent>,
    state: LoopState,
}

impl SessionFixture {
    fn new(root: &std::path::Path) -> Self {
        let config = AgentConfig::new(root);
        let (cmd_tx, commands) = mpsc::unbounded_channel::<AgentCommand>();
        let (events, events_rx) = mpsc::unbounded_channel::<AgentEvent>();
        Self {
            backend: Arc::new(InertBackend),
            cmd_tx: Some(cmd_tx),
            commands,
            events,
            events_rx,
            state: LoopState::new(),
            config,
        }
    }

    fn session(&mut self) -> Session<'_> {
        self.state.session(&self.backend, &self.config, &self.events, &mut self.commands)
    }

    fn sessions(&self) -> crate::agent::Sessions {
        let root = &self.config.project_root;
        crate::agent::Sessions::new(&root.join("data"), root)
    }

    fn recording(mut self, messages: &[Message]) -> Self {
        let mut log = self.sessions().create("p1").unwrap();
        self.holding(messages);
        let changes = self.state.history.take_unsaved();
        log.save("recorded", &changes, &SessionUsage::default()).unwrap();
        self.state.log = Some(log);
        self
    }

    fn holding(&mut self, messages: &[Message]) {
        self.state.history = History::from_messages(messages.iter().cloned());
    }
}

fn said(text: &str) -> Message {
    Message::user(text)
}

fn answered(text: &str) -> Message {
    Message::Reply(Reply::said("replies", text))
}

fn text_of(message: &Message) -> String {
    match message {
        Message::Reply(reply) => reply.text(),
        Message::User(user) => user.texts().collect::<Vec<_>>().join("\n"),
    }
}

fn texts(messages: &[Arc<Message>]) -> Vec<String> {
    messages.iter().map(|message| text_of(message)).collect()
}

fn png(name: &str) -> ImageData {
    let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
    bytes.extend_from_slice(&13u32.to_be_bytes());
    bytes.extend_from_slice(b"IHDR");
    bytes.extend_from_slice(&8u32.to_be_bytes());
    bytes.extend_from_slice(&8u32.to_be_bytes());
    bytes.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
    ImageData::from_bytes(name, &bytes).expect("a png")
}

#[test]
fn a_recorded_session_keys_the_prompt_cache_by_its_session_id_and_an_unrecorded_one_by_a_key_fixed_for_the_run(
) {
    let dir = tempfile::tempdir().unwrap();
    let mut fx = SessionFixture::new(dir.path());
    let run_key = fx.session().prompt_cache_key().to_string();
    assert!(!run_key.is_empty());
    assert_eq!(fx.session().prompt_cache_key(), run_key);

    let mut fx = fx.recording(&[]);
    let session_id = fx.state.log.as_ref().unwrap().id().to_string();
    assert_eq!(fx.session().prompt_cache_key(), session_id);
}

struct SeenRequest {
    system: String,
    tools: Vec<crate::agent::ToolDefinition>,
    messages: Vec<Arc<Message>>,
}

impl SeenRequest {
    fn last(&self) -> String {
        self.messages.last().map(|m| text_of(m)).unwrap_or_default()
    }
}

struct Replies {
    replies: std::sync::Mutex<VecDeque<Vec<ScriptItem>>>,
    seen: std::sync::Mutex<Vec<SeenRequest>>,
    max_images: usize,
}

impl Replies {
    fn of(replies: impl IntoIterator<Item = Vec<ScriptItem>>) -> Arc<Self> {
        Self::capping_images(usize::MAX, replies)
    }

    fn capping_images(
        max_images: usize,
        replies: impl IntoIterator<Item = Vec<ScriptItem>>,
    ) -> Arc<Self> {
        let replies = std::sync::Mutex::new(replies.into_iter().collect());
        Arc::new(Self { replies, seen: std::sync::Mutex::default(), max_images })
    }

    fn taken(&self) -> Vec<SeenRequest> {
        std::mem::take(&mut *self.seen.lock().expect("no panic holds this lock"))
    }
}

#[async_trait::async_trait]
impl CompletionBackend for Replies {
    async fn stream(&self, request: Request<'_>) -> Result<BackendStream, BackendError> {
        self.seen.lock().expect("no panic holds this lock").push(SeenRequest {
            system: request.system.to_string(),
            tools: request.tools.to_vec(),
            messages: request.messages.to_vec(),
        });
        if images_in(request.messages).count > self.max_images {
            return Err(BackendError::completion(
                "HTTP 413: request entity too large",
                retry::Cause::RequestTooLarge,
            ));
        }
        let reply = self.replies.lock().expect("no panic holds this lock").pop_front();
        Ok(BackendStream::script(reply.unwrap_or_default()))
    }

    fn model_name(&self) -> &str {
        "replies"
    }
}

fn drained_events(fx: &mut SessionFixture) -> Vec<AgentEvent> {
    std::iter::from_fn(|| fx.events_rx.try_recv().ok()).collect()
}

#[tokio::test]
async fn a_session_applies_a_whole_text_summary_and_leaves_its_history_untouched_when_one_is_refused(
) {
    let call = ScriptItem::Call(ToolUse {
        id: "c1".into(),
        name: "read".into(),
        arguments: serde_json::json!({}),
    });
    let text = |said: &str| ScriptItem::Text(said.to_string());
    let table: Vec<(Vec<ScriptItem>, Result<&str, &str>)> = vec![
        (vec![text(" summary \n")], Ok("summary")),
        (vec![text("summary"), call], Err("called a tool")),
    ];
    let dir = tempfile::tempdir().unwrap();
    for (reply, want) in table {
        let mut fx = SessionFixture::new(dir.path());
        fx.backend = Replies::of([reply]);
        fx.holding(&[said("go"), answered("done"), said("next")]);
        let before = fx.state.history.messages().to_vec();
        let summary = overflow_summary(&mut fx);
        let summarized = fx.session().summarize(summary).await;
        let failed = match summarized {
            Ok(Summarized::Failed(why)) => Some(why),
            Ok(Summarized::Applied(_)) => None,
            Ok(Summarized::Interrupted) | Err(_) => panic!("{want:?}: the summary was answered"),
        };
        match want {
            Ok(want) => {
                assert_eq!(failed, None, "{want}");
                let summary = text_of(&fx.state.history.messages()[0]);
                assert!(summary.starts_with("<remex:summary>"), "{summary}");
                assert!(summary.contains(&format!("\n\n{want}\n")), "{summary}");
            }
            Err(want) => {
                assert!(
                    failed.as_deref().is_some_and(|why| why.contains(want)),
                    "{want}: {failed:?}"
                );
                assert_eq!(fx.state.history.messages(), before, "{want}: nothing replaced");
                assert!(fx.state.history.take_unsaved().is_empty(), "{want}: nothing to save");
            }
        }
    }
}

fn overflow_summary(fx: &mut SessionFixture) -> Summary {
    let limits = fx.session().spec();
    let messages = fx.state.history.messages();
    fx.state.compactor.overflowed(messages, limits).expect("a summary to ask for")
}

fn png_message(name: &str) -> Message {
    entries::request(&format!("look at {name}"), &[], &[png(name)])
}

#[tokio::test]
async fn a_request_rejected_as_too_large_resends_fewer_images_without_compacting_or_touching_history(
) {
    let dir = tempfile::tempdir().unwrap();
    let mut fx = SessionFixture::new(dir.path());
    let replies = Replies::capping_images(1, [vec![ScriptItem::Text("seen".to_string())]]);
    fx.backend = replies.clone();
    let history: Vec<Message> = ["a.png", "b.png", "c.png"]
        .into_iter()
        .flat_map(|name| [png_message(name), answered("ok")])
        .chain([png_message("d.png")])
        .collect();
    fx.holding(&history);
    let before = fx.state.history.messages().to_vec();

    assert!(fx.session().run_turn().await.is_ok(), "the event channel is open");

    let counts: Vec<usize> =
        replies.taken().iter().map(|request| images_in(&request.messages).count).collect();
    assert_eq!(counts, vec![4, 2, 1], "each rejection halves what the next request carries");
    assert_eq!(
        &fx.state.history.messages()[..before.len()],
        &before[..],
        "the history keeps every image"
    );
    assert_eq!(
        fx.state.learned.image_limit("replies").count,
        1,
        "later requests keep the lower limit"
    );
    let events = drained_events(&mut fx);
    let notices = events
        .iter()
        .filter(|e| matches!(e, AgentEvent::Notice { text } if text == REQUEST_TOO_LARGE_NOTICE))
        .count();
    assert_eq!(notices, 2, "got {events:?}");
    assert!(
        !events.iter().any(|e| matches!(e, AgentEvent::Compacted { .. } | AgentEvent::Error(_))),
        "got {events:?}"
    );
}

fn saved_on_disk(fx: &SessionFixture) -> (Vec<Arc<Message>>, Option<Halt>) {
    let log = fx.state.log.as_ref().expect("a recorded session");
    let saved = crate::agent::history::load(&std::fs::read(log.path()).unwrap()).unwrap();
    (saved.messages, saved.halted)
}

struct Counted {
    runs: Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait::async_trait]
impl crate::agent::Tool for Counted {
    fn name(&self) -> &str {
        "counted"
    }
    fn description(&self) -> &str {
        "counts the calls that reach it"
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {"path": {"type": "string"}, "limit": {"type": "integer"}},
            "required": ["path"]
        })
    }
    fn read_only(&self) -> bool {
        true
    }
    async fn execute(
        &self,
        _args: serde_json::Value,
        _ctx: &crate::agent::ToolContext,
    ) -> Result<crate::agent::ToolOutput, crate::agent::ToolError> {
        self.runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(crate::agent::ToolOutput::text("ran"))
    }
}

fn counted_fixture(
    root: &std::path::Path,
) -> (SessionFixture, Arc<std::sync::atomic::AtomicUsize>) {
    let mut fx = SessionFixture::new(root);
    let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    fx.config.tools.insert(Arc::new(Counted { runs: runs.clone() }));
    (fx, runs)
}

fn counted_call(id: &str, arguments: serde_json::Value) -> ToolUse {
    ToolUse { id: id.into(), name: "counted".into(), arguments }
}

fn misfit_arguments() -> Vec<(serde_json::Value, Vec<&'static str>)> {
    vec![
        (
            serde_json::json!({"path": 3}),
            vec![
                "the arguments of `counted` do not fit its schema",
                "/path must be a string, not a number",
            ],
        ),
        (serde_json::json!({"limit": 1}), vec!["/path is missing"]),
        (
            serde_json::json!({"path": "a", "file": "b"}),
            vec!["`counted` does not take `file`. It takes `path`, `limit`."],
        ),
        (
            serde_json::Value::String(r#"{"path": a.rs"#.into()),
            vec!["not a JSON object", r#"{"path": a.rs"#],
        ),
        (serde_json::json!([1, 2]), vec!["not a JSON object", "[1,2]"]),
    ]
}

#[tokio::test]
async fn a_solo_call_whose_arguments_do_not_fit_the_schema_is_refused_with_the_reason_and_never_runs(
) {
    let dir = tempfile::tempdir().unwrap();
    let (mut fx, runs) = counted_fixture(dir.path());
    for (arguments, expected) in misfit_arguments() {
        let mut interrupted = false;
        let outcome = fx
            .session()
            .run_one_tool(&counted_call("t1", arguments.clone()), &mut interrupted)
            .await
            .unwrap_or_else(|_| panic!("the event channel stays open"));
        assert!(outcome.is_error, "{arguments}: {outcome:?}");
        for fragment in expected {
            assert!(outcome.content.contains(fragment), "{arguments}: {}", outcome.content);
        }
    }
    assert_eq!(
        runs.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "no refused call reached the tool"
    );
}

#[tokio::test]
async fn a_solo_call_whose_arguments_fit_the_schema_still_runs() {
    let dir = tempfile::tempdir().unwrap();
    let (mut fx, runs) = counted_fixture(dir.path());
    let fitting = [
        serde_json::json!({"path": "a"}),
        serde_json::json!({"path": "a", "limit": 3}),
        serde_json::json!({"path": "a", "limit": null}),
    ];
    for arguments in &fitting {
        let mut interrupted = false;
        let outcome = fx
            .session()
            .run_one_tool(&counted_call("t1", arguments.clone()), &mut interrupted)
            .await
            .unwrap_or_else(|_| panic!("the event channel stays open"));
        assert!(!outcome.is_error, "{arguments}: {outcome:?}");
        assert_eq!(outcome.content, "ran");
    }
    assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), fitting.len());
}

#[tokio::test]
async fn a_parallel_run_refuses_each_misfit_call_in_its_own_slot_and_runs_the_rest() {
    let dir = tempfile::tempdir().unwrap();
    let (mut fx, runs) = counted_fixture(dir.path());
    let misfits = misfit_arguments();
    let mut calls = vec![counted_call("ok-first", serde_json::json!({"path": "a"}))];
    calls.extend(
        misfits
            .iter()
            .enumerate()
            .map(|(i, (arguments, _))| counted_call(&format!("bad{i}"), arguments.clone())),
    );
    calls.push(counted_call("ok-last", serde_json::json!({"path": "b", "limit": 1})));
    calls.push(ToolUse {
        id: "gone".into(),
        name: "no_such_tool".into(),
        arguments: serde_json::json!({}),
    });
    let indices: Vec<usize> = (0..calls.len()).collect();

    let mut interrupted = false;
    let outcomes = fx
        .session()
        .run_parallel(&calls, &indices, &mut interrupted)
        .await
        .unwrap_or_else(|_| panic!("the event channel stays open"));

    assert_eq!(outcomes.len(), calls.len());
    assert_eq!(outcomes[0].content, "ran");
    for (slot, (arguments, expected)) in misfits.iter().enumerate() {
        let outcome = &outcomes[slot + 1];
        assert!(outcome.is_error, "{arguments}: {outcome:?}");
        for fragment in expected {
            assert!(outcome.content.contains(fragment), "{arguments}: {}", outcome.content);
        }
    }
    assert_eq!(outcomes[misfits.len() + 1].content, "ran");
    let unknown = &outcomes[misfits.len() + 2].content;
    let listed = unknown.strip_prefix("unknown tool: no_such_tool; available tools: ");
    let listed: Vec<&str> = listed.expect(unknown).split(", ").collect();
    let mut registered: Vec<&str> = fx.config.tools.iter().map(|tool| tool.name()).collect();
    registered.sort();
    assert_eq!(listed, registered, "{unknown}");
    assert!(listed.contains(&"counted"), "{unknown}");
    assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 2, "only the fitting calls ran");
}

struct Snapshot;

#[async_trait::async_trait]
impl crate::agent::Tool for Snapshot {
    fn name(&self) -> &str {
        "snapshot"
    }
    fn description(&self) -> &str {
        "returns a picture"
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }
    fn read_only(&self) -> bool {
        true
    }
    async fn execute(
        &self,
        _args: serde_json::Value,
        _ctx: &crate::agent::ToolContext,
    ) -> Result<crate::agent::ToolOutput, crate::agent::ToolError> {
        let image = png("screen.png");
        Ok(crate::agent::ToolOutput::with_images("took a snapshot", vec![image]))
    }
}

#[tokio::test]
async fn a_representative_session_reads_back_from_its_saved_log_as_it_is_held() {
    let dir = tempfile::tempdir().unwrap();
    let mut fx = SessionFixture::new(dir.path()).recording(&[]);
    fx.config.tools.insert(Arc::new(Snapshot));
    let shot = dir.path().join("shot.png");
    let image = png("shot.png");
    std::fs::write(&shot, STANDARD.decode(&image.data).unwrap()).unwrap();
    let text = |said: &str| ScriptItem::Text(said.to_string());
    let snapshot = ScriptItem::Call(ToolUse {
        id: "c1".into(),
        name: "snapshot".into(),
        arguments: serde_json::json!({}),
    });
    fx.backend = Replies::of([
        vec![text("looking"), snapshot],
        vec![text("seen")],
        vec![text("half an answer"), ScriptItem::Hang],
        vec![text("after the stop")],
        vec![text("SUMMARY")],
        vec![text("after the compaction")],
    ]);
    let commands = fx.cmd_tx.clone().expect("the fixture holds the sender");

    commands.send(AgentCommand::UserMessage("and the tests too".into())).unwrap();
    assert!(fx.session().handle_user_message("look at @shot.png".into()).await.is_ok());

    let interrupt = commands.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let _ = interrupt.send(AgentCommand::Interrupt);
    });
    assert!(fx.session().handle_user_message("next".into()).await.is_ok());
    assert_eq!(fx.state.history.halted(), Some(Halt::Stopped));

    assert!(fx.session().handle_user_message("again".into()).await.is_ok());
    let held = texts(fx.state.history.messages());
    assert!(held.iter().any(|text| text.starts_with("<remex:stopped>")), "{held:?}");

    let summary = overflow_summary(&mut fx);
    assert!(fx.session().summarize(summary).await.is_ok());
    assert!(text_of(&fx.state.history.messages()[0]).starts_with("<remex:summary>"));

    assert!(fx.session().handle_user_message("after".into()).await.is_ok());

    let (saved, _) = saved_on_disk(&fx);
    assert_eq!(saved, fx.state.history.messages(), "the saved session reads back as it is held");
    let events = drained_events(&mut fx);
    assert!(
        !events.iter().any(|e| matches!(e, AgentEvent::LogStopped(_) | AgentEvent::Error(_))),
        "{events:?}"
    );
}

#[tokio::test]
async fn a_retry_tells_its_reason_first_and_again_only_when_the_reason_changes() {
    let dir = tempfile::tempdir().unwrap();
    let mut fx = SessionFixture::new(dir.path());
    fx.config.retry_delay_cap = Some(std::time::Duration::ZERO);
    let fail = |msg: &str| {
        let cause = retry::Cause::Transient { retry_after: None };
        vec![ScriptItem::Fail(BackendError::completion(msg, cause))]
    };
    fx.backend = Replies::of([
        fail("502 Bad Gateway"),
        fail("502 Bad Gateway"),
        fail("connection refused"),
        vec![ScriptItem::Text("ok".into())],
    ]);

    assert!(fx.session().handle_user_message("hi".into()).await.is_ok());
    let told: Vec<Option<String>> = drained_events(&mut fx)
        .into_iter()
        .filter_map(|event| match event {
            AgentEvent::Retrying { reason, .. } => Some(reason),
            _ => None,
        })
        .collect();
    assert_eq!(
        told,
        [Some("502 Bad Gateway".to_string()), None, Some("connection refused".to_string())]
    );
}

#[tokio::test(start_paused = true)]
async fn a_stream_that_breaks_after_streaming_longer_than_the_window_is_still_retried() {
    let dir = tempfile::tempdir().unwrap();
    let mut fx = SessionFixture::new(dir.path());
    let fail = || {
        let cause = retry::Cause::Transient { retry_after: None };
        ScriptItem::Fail(BackendError::completion("error decoding response body", cause))
    };
    let streaming = retry::RECOVERY_WINDOW + Duration::from_secs(60);
    fx.backend = Replies::of([
        vec![fail()],
        vec![ScriptItem::Text("partial".into()), ScriptItem::Pause(streaming), fail()],
        vec![ScriptItem::Text("ok".into())],
    ]);

    assert!(fx.session().handle_user_message("hi".into()).await.is_ok());
    let events = drained_events(&mut fx);
    let retries = events.iter().filter(|e| matches!(e, AgentEvent::Retrying { .. })).count();
    assert_eq!(retries, 2, "{events:?}");
    assert!(!events.iter().any(|e| matches!(e, AgentEvent::Error(_))), "{events:?}");
}

fn permanent_failure() -> ScriptItem {
    ScriptItem::Fail(BackendError::completion("400 bad request", retry::Cause::InvalidRequest))
}

#[tokio::test]
async fn a_turn_failed_by_an_error_or_by_the_provider_after_tool_steps_keeps_their_work_and_the_next_request_says_it_ended_early(
) {
    let failures = [
        vec![permanent_failure()],
        vec![ScriptItem::Text("and then".into()), ScriptItem::Stop(Finish::ContentFilter)],
    ];
    for failure in failures {
        let label = format!("{failure:?}");
        let dir = tempfile::tempdir().unwrap();
        let (fx, runs) = counted_fixture(dir.path());
        let mut fx = fx.recording(&[]);
        fx.backend = Replies::of([
            vec![ScriptItem::Call(counted_call("t1", serde_json::json!({"path": "a"})))],
            failure,
            vec![ScriptItem::Text("picked up".into())],
        ]);

        assert!(fx.session().handle_user_message("edit a".into()).await.is_ok(), "{label}");
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 1, "{label}: the call ran");
        assert_eq!(fx.state.history.halted(), Some(Halt::Kept), "{label}: marked as failed");
        let has_result = |message: &Arc<Message>| {
            matches!(&**message, Message::User(user)
                if user.parts.iter().any(|part| matches!(part, UserPart::Result { .. })))
        };
        assert!(fx.state.history.messages().iter().any(has_result), "{label}: the result stays");
        let events = drained_events(&mut fx);
        assert!(events.iter().any(|e| matches!(e, AgentEvent::Error(_))), "{label}: {events:?}");
        assert_eq!(saved_on_disk(&fx).1, Some(Halt::Kept), "{label}: the halt is saved");

        assert!(fx.session().handle_user_message("go on".into()).await.is_ok(), "{label}");
        let said = texts(fx.state.history.messages());
        let request = said.iter().position(|text| text == "go on").expect("the new request");
        assert!(said[request + 1].starts_with("<remex:failed>"), "{label}: {said:?}");
        assert_eq!(said.iter().filter(|text| text.starts_with("<remex:failed>")).count(), 1);
        assert_eq!(fx.state.history.halted(), None, "{label}");
    }
}

#[tokio::test]
async fn a_failed_turn_saves_the_error_it_showed_and_a_turn_that_ended_normally_saves_none() {
    let cut = || vec![ScriptItem::Text("half".into()), ScriptItem::Stop(Finish::Length)];
    let filtered = vec![ScriptItem::Text("and".into()), ScriptItem::Stop(Finish::ContentFilter)];
    let cases: Vec<(&str, Vec<Vec<ScriptItem>>, bool)> = vec![
        ("an error", vec![vec![permanent_failure()]], false),
        ("the provider", vec![filtered], false),
        ("the output limit twice", vec![cut(), cut()], true),
        ("the output limit once", vec![cut(), vec![ScriptItem::Text("rest".into())]], false),
        ("an answer", vec![vec![ScriptItem::Text("fine".into())]], false),
    ];
    for (label, replies, cut_ends) in cases {
        let dir = tempfile::tempdir().unwrap();
        let mut fx = SessionFixture::new(dir.path()).recording(&[]);
        fx.backend = Replies::of(replies);
        assert!(fx.session().handle_user_message("go".into()).await.is_ok(), "{label}");
        let events = drained_events(&mut fx);
        let mut shown: Vec<String> = events
            .iter()
            .filter_map(|event| match event {
                AgentEvent::Error(error) => Some(error.clone()),
                _ => None,
            })
            .collect();
        let limit = events.iter().rev().find_map(|event| match event {
            AgentEvent::OutputTruncated { max_output_tokens, .. } => Some(*max_output_tokens),
            _ => None,
        });
        shown.extend(limit.filter(|_| cut_ends).map(output_limit_error));
        let held = fx.state.history.failures().to_vec();
        let errors: Vec<String> = held.iter().map(|failure| failure.error.clone()).collect();
        assert_eq!(errors, shown, "{label}");
        assert!(held.iter().all(|failure| failure.at == fx.state.history.len()), "{label}");
        let log = fx.state.log.as_ref().expect("a recorded session");
        let saved = crate::agent::history::load(&std::fs::read(log.path()).unwrap()).unwrap();
        assert_eq!(saved.failures, held, "{label}");
    }
}

struct Reasked {
    requests: Vec<SeenRequest>,
    printed: String,
    completed: usize,
    held: Vec<String>,
    saved: Vec<String>,
}

async fn a_turn_replying(replies: &[&str]) -> Reasked {
    let dir = tempfile::tempdir().unwrap();
    let mut fx = SessionFixture::new(dir.path()).recording(&[]);
    fx.config.reask_missing_outcome = true;
    let replies = Replies::of(replies.iter().map(|text| vec![ScriptItem::Text(text.to_string())]));
    fx.backend = replies.clone();
    assert!(fx.session().handle_user_message("do it".into()).await.is_ok());
    let events = drained_events(&mut fx);
    let printed = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::TextDelta(text) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    let completed = events.iter().filter(|e| matches!(e, AgentEvent::TurnCompleted)).count();
    Reasked {
        requests: replies.taken(),
        printed,
        completed,
        held: texts(fx.state.history.messages()),
        saved: texts(&saved_on_disk(&fx).0),
    }
}

fn outcome_note() -> String {
    crate::agent::injection::framed_block(
        crate::agent::turn::OUTCOME_REASK_KIND,
        crate::agent::turn::OUTCOME_REASK,
    )
}

#[tokio::test]
async fn a_final_message_ending_in_a_well_formed_outcome_line_sends_no_extra_request() {
    let turn = a_turn_replying(&["fixed\nOUTCOME done", "unused"]).await;
    assert_eq!(turn.requests.len(), 1);
    assert_eq!(turn.printed, "fixed\nOUTCOME done");
    assert!(!turn.held.iter().any(|t| t.starts_with("<remex:outcome>")), "{:?}", turn.held);
}

#[tokio::test]
async fn a_final_message_without_an_outcome_line_gets_one_framed_note_and_one_more_step_in_the_same_turn(
) {
    let turn = a_turn_replying(&["fixed", "OUTCOME blocked Which format?", "unused"]).await;
    assert_eq!(turn.requests.len(), 2);
    assert_eq!(turn.requests[1].last(), outcome_note(), "the note ends the second request");
    assert!(
        turn.requests[1].last().starts_with("<remex:outcome>\n"),
        "{}",
        turn.requests[1].last()
    );
    assert_eq!(turn.requests[0].system, turn.requests[1].system, "the system prompt is untouched");
    assert_eq!(turn.requests[0].tools, turn.requests[1].tools, "the tools are untouched");
    assert_eq!(turn.completed, 1, "one turn");
    assert_eq!(turn.printed, "fixed\nOUTCOME blocked Which format?");
    assert_eq!(
        crate::agent::outcome::stated_outcome(&turn.printed),
        crate::agent::outcome::Outcome::Blocked(Some("Which format?".into()))
    );
    assert_eq!(turn.saved, turn.held, "the note is saved with the session");
    assert_eq!(turn.saved.iter().filter(|t| **t == outcome_note()).count(), 1, "{:?}", turn.saved);
}

#[tokio::test]
async fn an_outcome_line_still_missing_after_the_note_ends_the_turn_without_a_third_request() {
    let turn = a_turn_replying(&["fixed", "still no line", "unused"]).await;
    assert_eq!(turn.requests.len(), 2);
    assert_eq!(turn.completed, 1);
    assert_eq!(
        crate::agent::outcome::stated_outcome(&turn.printed),
        crate::agent::outcome::Outcome::Done
    );
}

#[tokio::test]
async fn an_outcome_line_inside_a_fence_or_backticks_counts_as_missing() {
    for reply in
        ["fixed\n```text\nOUTCOME done\n```", "fixed\n`OUTCOME done`", "fixed. OUTCOME done"]
    {
        let turn = a_turn_replying(&[reply, "OUTCOME done", "unused"]).await;
        assert_eq!(turn.requests.len(), 2, "{reply:?}");
        assert!(turn.printed.ends_with("\nOUTCOME done"), "{reply:?}: {:?}", turn.printed);
    }
}

#[tokio::test]
async fn a_report_already_ending_in_a_newline_gets_no_extra_line_break_before_the_asked_for_line() {
    let turn = a_turn_replying(&["fixed\n", "OUTCOME done"]).await;
    assert_eq!(turn.printed, "fixed\nOUTCOME done");
}

#[test]
fn an_image_tag_escapes_a_quote_in_its_attributes_and_leaves_plain_values_as_they_are() {
    let cases = [
        ("t1", "shot.png", "<remex:image tool_call_id=\"t1\" name=\"shot.png\"/>"),
        (
            "t\"2",
            "a\" onload=\"x.png",
            "<remex:image tool_call_id=\"t&quot;2\" name=\"a&quot; onload=&quot;x.png\"/>",
        ),
    ];
    for (call_id, name, expected) in cases {
        assert_eq!(crate::agent::turn::image_tag(call_id, &png(name)), expected, "{name}");
    }
}

struct Paced {
    name: &'static str,
    finishes_on_its_second_poll: bool,
}

#[async_trait::async_trait]
impl crate::agent::Tool for Paced {
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self) -> &str {
        "finishes on its second poll or never"
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type": "object", "properties": {}})
    }
    fn read_only(&self) -> bool {
        true
    }
    async fn execute(
        &self,
        _args: serde_json::Value,
        _ctx: &crate::agent::ToolContext,
    ) -> Result<crate::agent::ToolOutput, crate::agent::ToolError> {
        if !self.finishes_on_its_second_poll {
            std::future::pending::<()>().await;
        }
        let mut polled = false;
        std::future::poll_fn(|cx| {
            if std::mem::replace(&mut polled, true) {
                return std::task::Poll::Ready(());
            }
            cx.waker().wake_by_ref();
            std::task::Poll::Pending
        })
        .await;
        Ok(crate::agent::ToolOutput::text("paced"))
    }
}

const RACES_BETWEEN_THE_INTERRUPT_AND_THE_FIRST_POLL: usize = 32;

#[tokio::test]
async fn an_interrupt_starts_no_call_still_waiting_for_a_slot_in_a_parallel_run() {
    let dir = tempfile::tempdir().unwrap();
    let (mut fx, runs) = counted_fixture(dir.path());
    fx.config.tools.insert(Arc::new(Paced { name: "quick", finishes_on_its_second_poll: true }));
    fx.config.tools.insert(Arc::new(Paced { name: "stuck", finishes_on_its_second_poll: false }));
    let paced = |i: usize| ToolUse {
        id: format!("p{i}"),
        name: if i == 0 { "quick" } else { "stuck" }.into(),
        arguments: serde_json::json!({}),
    };
    let mut calls: Vec<ToolUse> = (0..crate::agent::DISPATCH_MAX_CONCURRENCY).map(paced).collect();
    calls.push(counted_call("waiting", serde_json::json!({"path": "a"})));
    let indices: Vec<usize> = (0..calls.len()).collect();

    for round in 0..RACES_BETWEEN_THE_INTERRUPT_AND_THE_FIRST_POLL {
        fx.cmd_tx.as_ref().unwrap().send(AgentCommand::Interrupt).unwrap();
        let mut interrupted = false;
        let outcomes = fx
            .session()
            .run_parallel(&calls, &indices, &mut interrupted)
            .await
            .unwrap_or_else(|_| panic!("the event channel stays open"));
        assert!(interrupted, "round {round}");
        assert_eq!(
            runs.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "round {round}: the call waiting for a slot never ran"
        );
        let waiting = outcomes.last().expect("one outcome per call");
        assert_eq!(waiting.content, crate::agent::tool_batch::NOT_PERFORMED, "round {round}");
    }
}

#[test]
fn an_unknown_tool_is_refused_with_the_sorted_names_of_the_tools_on_one_line() {
    let cases: &[(&[&str], &str)] = &[
        (&["read", "edit", "bash"], "unknown tool: foo; available tools: bash, edit, read"),
        (&["only"], "unknown tool: foo; available tools: only"),
        (&[], "unknown tool: foo; no tools are available"),
    ];
    for (names, expected) in cases {
        let available = names.iter().map(|name| name.to_string());
        assert_eq!(crate::agent::tool_batch::unknown_tool("foo", available), *expected);
    }
}

const TOOL_NAP: Duration = Duration::from_millis(10);

struct Naps {
    name: &'static str,
    read_only: bool,
    steers: Option<mpsc::UnboundedSender<AgentCommand>>,
}

#[async_trait::async_trait]
impl crate::agent::Tool for Naps {
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self) -> &str {
        "naps, after queueing a message from the user if it steers"
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type": "object", "properties": {}})
    }
    fn read_only(&self) -> bool {
        self.read_only
    }
    async fn execute(
        &self,
        _args: serde_json::Value,
        _ctx: &crate::agent::ToolContext,
    ) -> Result<crate::agent::ToolOutput, crate::agent::ToolError> {
        if let Some(commands) = &self.steers {
            let _ = commands.send(AgentCommand::UserMessage("change of plan".into()));
        }
        tokio::time::sleep(TOOL_NAP).await;
        Ok(crate::agent::ToolOutput::text("napped"))
    }
}

fn nap_call(id: &str, name: &str) -> ToolUse {
    ToolUse { id: id.into(), name: name.into(), arguments: serde_json::json!({}) }
}

fn results_in(message: &Message) -> Vec<(String, String)> {
    let Message::User(user) = message else { return Vec::new() };
    user.parts
        .iter()
        .filter_map(|part| match part {
            UserPart::Result { call_id, text, .. } => Some((call_id.clone(), text.clone())),
            _ => None,
        })
        .collect()
}

#[tokio::test(start_paused = true)]
async fn a_message_that_arrives_mid_batch_skips_the_calls_not_yet_started_and_follows_their_results(
) {
    let dir = tempfile::tempdir().unwrap();
    let (mut fx, runs) = counted_fixture(dir.path());
    let steers = fx.cmd_tx.clone();
    fx.config.tools.insert(Arc::new(Naps { name: "steers", read_only: false, steers }));
    let replies = Replies::of([
        vec![
            ScriptItem::Call(nap_call("s1", "steers")),
            ScriptItem::Call(nap_call("s2", "steers")),
            ScriptItem::Call(counted_call("c1", serde_json::json!({"path": "a"}))),
        ],
        vec![ScriptItem::Text("OUTCOME done".into())],
    ]);
    fx.backend = replies.clone();
    fx.holding(&[said("go")]);

    assert!(fx.session().run_turn().await.is_ok(), "the event channel is open");

    assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 0, "the unstarted call never ran");
    let requests = replies.taken();
    assert_eq!(requests.len(), 2);
    let sent = &requests[1].messages;
    let results = results_in(&sent[sent.len() - 2]);
    let ids: Vec<&str> = results.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(ids, ["s1", "s2", "c1"], "every call keeps its result, in order");
    assert_eq!(results[0].1, "napped", "the call already finished keeps its result");
    let skipped = crate::agent::tool_batch::SKIPPED_FOR_A_NEW_MESSAGE;
    for (id, text) in &results[1..] {
        assert!(text.ends_with(skipped), "{id}: {text}");
    }
    assert_eq!(text_of(&sent[sent.len() - 1]), "change of plan", "the message follows the results");
    assert!(fx.state.pending_user.is_empty());
    let events = drained_events(&mut fx);
    assert!(events.iter().any(|e| matches!(e, AgentEvent::SteeringInjected)), "{events:?}");
    assert!(!events.iter().any(|e| matches!(e, AgentEvent::LoopGuard { .. })), "{events:?}");
}

#[tokio::test(start_paused = true)]
async fn a_message_that_arrives_during_a_parallel_run_starts_no_call_still_waiting_for_a_slot() {
    let dir = tempfile::tempdir().unwrap();
    let (mut fx, runs) = counted_fixture(dir.path());
    let steers = fx.cmd_tx.clone();
    fx.config.tools.insert(Arc::new(Naps { name: "steers", read_only: true, steers }));
    fx.config.tools.insert(Arc::new(Naps { name: "naps", read_only: true, steers: None }));
    let mut calls = vec![nap_call("s0", "steers")];
    calls.extend(
        (1..crate::agent::DISPATCH_MAX_CONCURRENCY).map(|i| nap_call(&format!("n{i}"), "naps")),
    );
    calls.push(counted_call("waiting", serde_json::json!({"path": "a"})));
    let indices: Vec<usize> = (0..calls.len()).collect();

    let mut interrupted = false;
    let outcomes = fx
        .session()
        .run_parallel(&calls, &indices, &mut interrupted)
        .await
        .unwrap_or_else(|_| panic!("the event channel stays open"));

    assert!(!interrupted);
    assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 0, "the waiting call never ran");
    let (running, waiting) = outcomes.split_at(crate::agent::DISPATCH_MAX_CONCURRENCY);
    assert!(running.iter().all(|o| o.content == "napped"), "the started calls finish: {running:?}");
    assert_eq!(waiting[0].content, crate::agent::tool_batch::SKIPPED_FOR_A_NEW_MESSAGE);
    assert_eq!(fx.state.pending_user, ["change of plan"], "the batch leaves the message queued");
}

struct SetupFails {
    failures: std::sync::atomic::AtomicUsize,
    inner: Arc<Replies>,
}

#[async_trait::async_trait]
impl CompletionBackend for SetupFails {
    async fn stream(&self, request: Request<'_>) -> Result<BackendStream, BackendError> {
        let left = self.failures.load(std::sync::atomic::Ordering::SeqCst);
        if left == 0 {
            return self.inner.stream(request).await;
        }
        self.failures.store(left - 1, std::sync::atomic::Ordering::SeqCst);
        self.inner.seen.lock().expect("no panic holds this lock").push(SeenRequest {
            system: request.system.to_string(),
            tools: request.tools.to_vec(),
            messages: request.messages.to_vec(),
        });
        let cause = retry::Cause::Transient { retry_after: None };
        Err(BackendError::completion("502 Bad Gateway", cause))
    }

    fn model_name(&self) -> &str {
        "replies"
    }
}

fn transient_failure() -> ScriptItem {
    let cause = retry::Cause::Transient { retry_after: None };
    ScriptItem::Fail(BackendError::completion("502 Bad Gateway", cause))
}

fn failing_once(
    at_setup: bool,
    then: Vec<ScriptItem>,
) -> (Arc<dyn CompletionBackend>, Arc<Replies>) {
    if at_setup {
        let inner = Replies::of([then]);
        let failures = std::sync::atomic::AtomicUsize::new(1);
        (Arc::new(SetupFails { failures, inner: inner.clone() }), inner)
    } else {
        let replies = Replies::of([vec![transient_failure()], then]);
        (replies.clone(), replies)
    }
}

#[tokio::test(start_paused = true)]
async fn a_message_queued_while_a_request_waits_to_retry_goes_at_the_end_of_the_retried_request() {
    for at_setup in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let mut fx = SessionFixture::new(dir.path());
        fx.config.retry_delay_cap = Some(Duration::from_millis(10));
        let (backend, replies) = failing_once(at_setup, vec![ScriptItem::Text("ok".into())]);
        fx.backend = backend;
        fx.holding(&[said("go")]);
        fx.cmd_tx.as_ref().unwrap().send(AgentCommand::UserMessage("also this".into())).unwrap();

        assert!(fx.session().run_turn().await.is_ok(), "the event channel is open");

        let requests = replies.taken();
        assert_eq!(requests.len(), 2, "at setup {at_setup}");
        let (first, retried) = (&requests[0].messages, &requests[1].messages);
        assert_eq!(texts(first), ["go"], "at setup {at_setup}");
        assert_eq!(&retried[..first.len()], &first[..], "at setup {at_setup}: the prefix holds");
        assert_eq!(texts(&retried[first.len()..]), ["also this"], "at setup {at_setup}");
        assert!(fx.state.pending_user.is_empty(), "at setup {at_setup}");
        let events = drained_events(&mut fx);
        let injected = events.iter().filter(|e| matches!(e, AgentEvent::SteeringInjected)).count();
        assert_eq!(injected, 1, "at setup {at_setup}: {events:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn an_interrupt_during_a_retry_wait_stops_the_turn_without_sending_again() {
    for at_setup in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let mut fx = SessionFixture::new(dir.path());
        let (backend, replies) = failing_once(at_setup, vec![ScriptItem::Text("unused".into())]);
        fx.backend = backend;
        fx.holding(&[said("go")]);
        let interrupt = fx.cmd_tx.clone().expect("the fixture holds the sender");
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let _ = interrupt.send(AgentCommand::Interrupt);
        });

        assert!(fx.session().run_turn().await.is_ok(), "the event channel is open");

        assert_eq!(replies.taken().len(), 1, "at setup {at_setup}: no request after the stop");
        assert_eq!(fx.state.history.halted(), Some(Halt::Stopped), "at setup {at_setup}");
        let events = drained_events(&mut fx);
        assert!(events.iter().any(|e| matches!(e, AgentEvent::Retrying { .. })), "{events:?}");
        assert!(events.iter().any(|e| matches!(e, AgentEvent::Interrupted)), "{events:?}");
    }
}

struct Paged {
    seen: Arc<std::sync::Mutex<Vec<u64>>>,
}

#[derive(serde::Deserialize)]
struct PagedArgs {
    limit: u64,
}

#[async_trait::async_trait]
impl crate::agent::Tool for Paged {
    fn name(&self) -> &str {
        "paged"
    }
    fn description(&self) -> &str {
        "reads an integer limit"
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {"limit": {"type": "integer"}},
            "required": ["limit"]
        })
    }
    fn read_only(&self) -> bool {
        true
    }
    async fn execute(
        &self,
        args: serde_json::Value,
        _ctx: &crate::agent::ToolContext,
    ) -> Result<crate::agent::ToolOutput, crate::agent::ToolError> {
        let args: PagedArgs = crate::agent::tools::arguments(args)?;
        self.seen.lock().expect("no panic holds this lock").push(args.limit);
        Ok(crate::agent::ToolOutput::text("paged"))
    }
}

#[tokio::test]
async fn a_whole_float_for_an_integer_parameter_runs_the_tool_and_a_fraction_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let mut fx = SessionFixture::new(dir.path());
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    fx.config.tools.insert(Arc::new(Paged { seen: seen.clone() }));
    let paged = |limit: serde_json::Value| ToolUse {
        id: "p1".into(),
        name: "paged".into(),
        arguments: serde_json::json!({"limit": limit}),
    };
    let cases = [
        (serde_json::json!(30.0), Ok("paged")),
        (serde_json::json!(30), Ok("paged")),
        (serde_json::json!(30.5), Err("/limit must be an integer, not a number")),
    ];
    for (limit, expected) in cases {
        let call = paged(limit.clone());
        let mut interrupted = false;
        let solo = fx.session().run_one_tool(&call, &mut interrupted).await;
        let solo = solo.unwrap_or_else(|_| panic!("the event channel stays open"));
        let pair = [call.clone(), call];
        let parallel = fx
            .session()
            .run_parallel(&pair, &[0, 1], &mut interrupted)
            .await
            .unwrap_or_else(|_| panic!("the event channel stays open"));
        for outcome in [&solo, &parallel[0], &parallel[1]] {
            match expected {
                Ok(content) => assert_eq!(outcome.content, content, "{limit}"),
                Err(fragment) => {
                    assert!(outcome.is_error && outcome.content.contains(fragment), "{limit}")
                }
            }
        }
    }
    assert_eq!(*seen.lock().unwrap(), [30, 30, 30, 30, 30, 30]);
}
