mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use common::{
    call, collect_until_idle, config_with_tools, header_only_png, latch_tool, text, tool_results,
    tool_use, wait_for, FnTool, Run, ScriptedBackend,
};
use remex::agent::retry::Cause;
use remex::agent::{
    AgentCommand, AgentCommands, AgentConfig, AgentEvent, AgentEvents, AgentHandle, Author,
    BackendError, BackendStream, CompletionBackend, Finish, History, Message, Reply, Request,
    ScriptItem, Sessions, Stop, Tool, ToolContext, ToolError, ToolOutput, ToolSet, ToolUse, Usage,
    UserMessage, UserPart, WriteAction,
};
use serde_json::Value;

const MODEL: &str = "scripted";

const TOOL_ERROR_PREFIX: &str = "[tool error] ";

fn read_by_model(messages: &[Arc<Message>]) -> Vec<Value> {
    remex::agent::input_items(messages, MODEL)
}

fn field<'a>(item: &'a Value, key: &str) -> &'a str {
    item[key].as_str().unwrap_or_default()
}

fn content_of(item: &Value) -> &[Value] {
    item["content"].as_array().map(Vec::as_slice).unwrap_or_default()
}

fn shown_item(item: &Value) -> String {
    match field(item, "type") {
        "message" => {
            let parts: Vec<&str> = content_of(item)
                .iter()
                .map(|part| match field(part, "type") {
                    "input_image" => "image",
                    _ => field(part, "text"),
                })
                .collect();
            format!("{}: {}", field(item, "role"), parts.join(" | "))
        }
        "function_call" => format!("call {}", field(item, "call_id")),
        "function_call_output" => {
            format!("result {}: {}", field(item, "call_id"), field(item, "output"))
        }
        _ => item.to_string(),
    }
}

fn shown(messages: &[Arc<Message>]) -> Vec<String> {
    read_by_model(messages).iter().map(shown_item).collect()
}

fn is_user(item: &Value) -> bool {
    field(item, "type") == "message" && field(item, "role") == "user"
}

fn item_texts(item: &Value) -> Vec<String> {
    let texts = content_of(item).iter().filter(|part| field(part, "type") == "input_text");
    texts.filter(|_| is_user(item)).map(|part| field(part, "text").to_string()).collect()
}

fn item_text(item: &Value) -> String {
    content_of(item).iter().map(|part| field(part, "text")).collect()
}

fn item_results(item: &Value) -> Vec<(String, String)> {
    match field(item, "type") {
        "function_call_output" => {
            vec![(field(item, "call_id").to_string(), field(item, "output").to_string())]
        }
        _ => Vec::new(),
    }
}

fn item_images(item: &Value) -> Vec<String> {
    content_of(item)
        .iter()
        .filter(|part| field(part, "type") == "input_image")
        .map(|part| {
            let url = field(part, "image_url");
            url.split_once("base64,").map_or(url, |(_, data)| data).to_string()
        })
        .collect()
}

fn closing_block(messages: &[Arc<Message>]) -> Vec<Value> {
    let read = read_by_model(messages);
    let answered =
        |item: &Value| field(item, "type") == "function_call" || field(item, "role") == "assistant";
    let start = read.iter().rposition(answered).map_or(0, |at| at + 1);
    read[start..].to_vec()
}

fn calls_and_results_pair(items: &[Value]) -> bool {
    let ids = |kind: &str| -> Vec<&str> {
        items
            .iter()
            .filter(|item| field(item, "type") == kind)
            .map(|i| field(i, "call_id"))
            .collect()
    };
    let (calls, outputs) = (ids("function_call"), ids("function_call_output"));
    calls.iter().all(|id| outputs.contains(id)) && outputs.iter().all(|id| calls.contains(id))
}

fn user_parts(message: &Message) -> &[UserPart] {
    match message {
        Message::User(user) => &user.parts,
        Message::Reply(_) => &[],
    }
}

fn texts_in(message: &Message) -> Vec<String> {
    user_parts(message)
        .iter()
        .filter_map(|part| match part {
            UserPart::Text(text) => Some(text.clone()),
            _ => None,
        })
        .collect()
}

fn text_of(message: &Message) -> String {
    match message {
        Message::User(user) => user.texts().collect(),
        Message::Reply(reply) => reply.text(),
    }
}

fn cwd_frame(root: &std::path::Path) -> String {
    let root = std::fs::canonicalize(root).unwrap();
    format!("<remex:cwd>\n{}\n</remex:cwd>", root.display())
}

fn user(parts: Vec<UserPart>) -> Message {
    Message::User(UserMessage { author: Author::User, parts })
}

fn answer(text: &str) -> Message {
    Message::Reply(Reply::said(MODEL, text))
}

fn text_with_usage(text: &str, input: u64, output: u64) -> Vec<ScriptItem> {
    vec![
        ScriptItem::Text(text.to_string()),
        ScriptItem::Usage(Usage {
            input_tokens: Some(input),
            output_tokens: Some(output),
            ..Usage::default()
        }),
        ScriptItem::Stop(Finish::Stop),
    ]
}

fn config_with_one_tool(tool: Arc<dyn Tool>, root: &std::path::Path) -> AgentConfig {
    config_with_tools(vec![tool], root)
}

const NO_REAL_SLEEP: Option<std::time::Duration> = Some(std::time::Duration::from_millis(1));

#[derive(Clone, Copy, Debug)]
enum FailAt {
    Connect,
    MidStream,
}

fn failing(at: FailAt, cause: Cause, fails: usize) -> Arc<ScriptedBackend> {
    let (backend, _) = ScriptedBackend::intercepting(Vec::new(), move |_, served| {
        if served >= fails {
            return Some(Ok(text(&["ok"])));
        }
        let message = match cause {
            Cause::Transient { .. } => "503 overloaded",
            _ => "400 bad request",
        };
        let error = BackendError::completion(message, cause);
        Some(match at {
            FailAt::Connect => Err(error),
            FailAt::MidStream => Ok(vec![ScriptItem::Fail(error)]),
        })
    });
    backend
}

fn slow_tool(started: Arc<AtomicUsize>, finished: Arc<AtomicUsize>) -> Arc<dyn Tool> {
    let tool = FnTool::new("slow", move |_| {
        let (started, finished) = (started.clone(), finished.clone());
        async move {
            started.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(std::time::Duration::from_secs(300)).await;
            finished.fetch_add(1, Ordering::SeqCst);
            Ok("done".into())
        }
    });
    tool.shared()
}

fn latched_turn(
    after: Vec<Vec<ScriptItem>>,
) -> (Arc<dyn Tool>, Arc<tokio::sync::Notify>, Vec<Vec<ScriptItem>>) {
    let release = Arc::new(tokio::sync::Notify::new());
    let mut scripts = vec![call("t1", "latch", serde_json::json!({}))];
    scripts.extend(after);
    (latch_tool(release.clone()), release, scripts)
}

fn spy(name: &'static str, calls: &Arc<Mutex<usize>>) -> Arc<dyn Tool> {
    let calls = calls.clone();
    let tool = FnTool::new(name, move |_| {
        *calls.lock().unwrap() += 1;
        std::future::ready(Ok("ok".into()))
    });
    match name {
        "read" => tool.shared(),
        _ => tool.writer(WriteAction::File).shared(),
    }
}

#[tokio::test]
async fn emits_ordered_text_events_for_a_turn() {
    let (backend, _) = ScriptedBackend::new(vec![text(&["Hello", " world"])]);
    let mut run = Run::plain(backend);

    run.ask("hi");
    let events: Vec<AgentEvent> = collect_until_idle(&mut run.events)
        .await
        .into_iter()
        .filter(|event| !matches!(event, AgentEvent::Received { .. }))
        .collect();

    assert!(matches!(events[0], AgentEvent::TurnStarted));
    assert!(matches!(&events[1], AgentEvent::TextDelta(t) if t == "Hello"));
    assert!(matches!(&events[2], AgentEvent::TextDelta(t) if t == " world"));
    assert!(matches!(events[3], AgentEvent::TurnCompleted));
    assert_eq!(events.len(), 4);
}

#[tokio::test]
async fn maintains_history_across_turns_and_only_the_first_message_states_the_working_directory() {
    let (backend, seen) = ScriptedBackend::new(vec![text(&["ab"]), text(&["cd"])]);
    let mut run = Run::plain(backend);

    run.turn("hi").await;
    run.turn("hi2").await;

    let first = format!("user: hi | {}", cwd_frame(run.dir.path()));
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(shown(&seen[0]), [first.as_str()]);
    assert_eq!(shown(&seen[1]), [first.as_str(), "assistant: ab", "user: hi2"]);
}

#[tokio::test]
async fn read_only_tool_runs_and_loops_back() {
    let calls = Arc::new(Mutex::new(0));
    let tool = spy("read", &calls);
    let (backend, seen) =
        ScriptedBackend::new(vec![call("t1", "read", serde_json::json!({})), text(&["done"])]);
    let mut run = Run::start(backend, |root| config_with_one_tool(tool, root));

    let events = run.turn("go").await;

    assert!(events
        .iter()
        .any(|e| matches!(e, AgentEvent::ToolCallStarted { name, .. } if name == "read")));
    assert!(events
        .iter()
        .any(|e| matches!(e, AgentEvent::ToolCallCompleted { is_error, .. } if !is_error)));
    assert_eq!(*calls.lock().unwrap(), 1);
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
}

#[tokio::test]
async fn a_call_whose_arguments_are_not_an_object_fails_and_the_turn_goes_on() {
    let calls = Arc::new(Mutex::new(0));
    let tool = spy("write", &calls);
    let raw = r#"{"path": main.rs}"#;
    let (backend, seen) = ScriptedBackend::new(vec![
        call("t1", "write", serde_json::Value::String(raw.into())),
        text(&["fixed it"]),
    ]);
    let mut run = Run::start(backend, |root| config_with_one_tool(tool, root));

    let events = run.turn("go").await;

    assert!(events.iter().any(
        |e| matches!(e, AgentEvent::ToolCallCompleted { id, is_error: true, .. } if id == "t1")
    ));
    assert_eq!(*calls.lock().unwrap(), 0, "the tool never runs");

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2, "the model gets the error and answers again: {seen:?}");
    let result = read_by_model(&seen[1]).iter().flat_map(item_results).find(|(id, _)| id == "t1");
    let (_, text) = result.expect("the call is answered");
    assert!(text.starts_with(TOOL_ERROR_PREFIX), "{text}");
    assert!(
        text.contains("not a JSON object") && text.contains(raw),
        "the error names the defect and quotes what arrived: {text}"
    );
}

fn spent(event: &AgentEvent) -> Option<(u64, u64, u64, u64)> {
    let AgentEvent::Usage(usage) = event else { return None };
    let tokens = |n: Option<u64>| n.unwrap_or(0);
    Some((
        tokens(usage.last.input_tokens),
        tokens(usage.last.output_tokens),
        tokens(usage.totals.tokens.input_tokens),
        tokens(usage.totals.tokens.output_tokens),
    ))
}

#[tokio::test]
async fn accumulates_usage_across_turns() {
    let (backend, _) =
        ScriptedBackend::new(vec![text_with_usage("hi", 100, 20), text_with_usage("ho", 150, 30)]);
    let mut run = Run::plain(backend);

    let first = run.turn("a").await;
    let u1 = first.iter().find_map(spent);
    assert_eq!(u1, Some((100, 20, 100, 20)));

    let second = run.turn("b").await;
    let u2 = second.iter().find_map(spent);
    assert_eq!(u2, Some((150, 30, 250, 50)));
}

#[tokio::test]
async fn a_reply_stopped_mid_stream_is_replayed_as_its_text_its_call_never_runs_and_the_next_request_says_it_was_stopped(
) {
    let first = vec![
        ScriptItem::Call(tool_use("t1", "read", serde_json::json!({}))),
        ScriptItem::Text("partial answer".into()),
    ];
    let (backend, seen) = ScriptedBackend::hanging_at(vec![first, text(&["second round"])], 0);
    let dir = tempfile::tempdir().unwrap();
    let (commands, mut events_rx) = AgentHandle::spawn_with(backend, AgentConfig::new(dir.path()));

    commands.send(AgentCommand::UserMessage("go".into())).unwrap();
    wait_for(&mut events_rx, |e| {
        matches!(e, AgentEvent::TextDelta(t) if t == "partial answer").then_some(())
    })
    .await;
    commands.send(AgentCommand::Interrupt).unwrap();
    let events = collect_until_idle(&mut events_rx).await;
    assert!(events.iter().any(|e| matches!(e, AgentEvent::Interrupted)), "{events:?}");
    assert!(
        !events.iter().any(|e| matches!(e, AgentEvent::ToolCallStarted { .. })),
        "a call in a stopped reply never runs: {events:?}"
    );

    commands.send(AgentCommand::UserMessage("continue".into())).unwrap();
    collect_until_idle(&mut events_rx).await;

    let seen = seen.lock().unwrap();
    let kept = seen[1].iter().any(|message| {
        matches!(&**message, Message::Reply(reply) if text_of(message) == "partial answer"
            && reply.stop == Stop::Aborted)
    });
    assert!(kept, "the stopped reply stays in the conversation, marked as stopped: {:?}", seen[1]);
    let read = read_by_model(&seen[1]);
    assert!(calls_and_results_pair(&read), "{read:?}");
}

const PAST_THE_OLD_ATTEMPT_BUDGET: usize = 25;

async fn retry_until_interrupted(
    commands: &AgentCommands,
    events_rx: &mut AgentEvents,
) -> Vec<AgentEvent> {
    let mut events = Vec::new();
    let mut retries = 0;
    while retries < PAST_THE_OLD_ATTEMPT_BUDGET {
        let event = events_rx.next().await.expect("the agent keeps running");
        assert!(!matches!(event, AgentEvent::Error(_)), "a transient failure gave up: {event:?}");
        retries += usize::from(matches!(event, AgentEvent::Retrying { .. }));
        events.push(event);
    }
    commands.send(AgentCommand::Interrupt).unwrap();
    let rest =
        tokio::time::timeout(std::time::Duration::from_secs(5), collect_until_idle(events_rx))
            .await
            .expect("an interrupt ends a retrying turn promptly");
    events.extend(rest);
    events
}

fn ended_as_interrupted(events: &[AgentEvent]) -> bool {
    events.iter().any(|e| matches!(e, AgentEvent::Interrupted))
        && matches!(events.last(), Some(AgentEvent::TurnCompleted))
        && !events.iter().any(|e| matches!(e, AgentEvent::Error(_)))
}

const TRANSIENT: Cause = Cause::Transient { retry_after: None };

async fn start_failing(
    at: FailAt,
    cause: Cause,
    fails: usize,
) -> (AgentCommands, AgentEvents, Arc<ScriptedBackend>, tempfile::TempDir) {
    let backend = failing(at, cause, fails);
    let dir = tempfile::tempdir().unwrap();
    let config = AgentConfig { retry_delay_cap: NO_REAL_SLEEP, ..AgentConfig::new(dir.path()) };
    let (commands, events_rx) = AgentHandle::spawn_with(backend.clone(), config);
    commands.send(AgentCommand::UserMessage("hi".into())).unwrap();
    (commands, events_rx, backend, dir)
}

#[tokio::test]
async fn failures_at_connect_or_mid_stream_retry_only_when_transient_and_stop_on_interrupt() {
    for at in [FailAt::Connect, FailAt::MidStream] {
        let (_commands, mut events_rx, backend, _dir) = start_failing(at, TRANSIENT, 2).await;
        let events = collect_until_idle(&mut events_rx).await;
        let retrying: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                AgentEvent::Retrying { attempt, .. } => Some(*attempt),
                _ => None,
            })
            .collect();
        assert_eq!(retrying, vec![1, 2], "{at:?}: two failures, two retries: {events:?}");
        assert!(matches!(events.last(), Some(AgentEvent::TurnCompleted)), "{at:?}: {events:?}");
        assert_eq!(backend.requests(), 3, "{at:?}: two failed, one succeeded");

        let (_commands, mut events_rx, backend, _dir) =
            start_failing(at, Cause::InvalidRequest, 1).await;
        let events = collect_until_idle(&mut events_rx).await;
        assert!(
            !events.iter().any(|e| matches!(e, AgentEvent::Retrying { .. })),
            "{at:?}: a non-retryable error must not retry: {events:?}"
        );
        assert!(
            events.iter().any(|e| matches!(e, AgentEvent::Error(m) if m.contains("400"))),
            "{at:?}: {events:?}"
        );
        assert_eq!(backend.requests(), 1, "{at:?}: attempted only once");

        let (commands, mut events_rx, backend, _dir) =
            start_failing(at, TRANSIENT, usize::MAX).await;
        let events = retry_until_interrupted(&commands, &mut events_rx).await;
        assert!(ended_as_interrupted(&events), "{at:?}: {events:?}");
        let settled = backend.requests();
        assert!(settled >= PAST_THE_OLD_ATTEMPT_BUDGET, "{at:?}: {settled}");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(backend.requests(), settled, "{at:?}: no retry outlives the interrupt");
    }
}

async fn until_settled(events: &mut AgentEvents) -> Vec<AgentEvent> {
    let mut seen = Vec::new();
    while let Some(event) = events.next().await {
        let settled = matches!(event, AgentEvent::TurnCompleted | AgentEvent::Error(_));
        seen.push(event);
        if settled {
            break;
        }
    }
    seen
}

type Attempt = fn() -> Vec<ScriptItem>;

const SLOW_ATTEMPT: std::time::Duration = std::time::Duration::from_secs(20);

fn slow_503() -> Vec<ScriptItem> {
    vec![
        ScriptItem::Pause(SLOW_ATTEMPT),
        ScriptItem::Fail(BackendError::completion("HTTP 503", TRANSIENT)),
    ]
}

fn cut_before_completed() -> Vec<ScriptItem> {
    let cut = BackendError::completion("error decoding response body", Cause::Connect);
    vec![ScriptItem::Text("partial".into()), ScriptItem::Pause(SLOW_ATTEMPT), ScriptItem::Fail(cut)]
}

#[tokio::test(start_paused = true)]
async fn a_streak_of_slow_or_cut_attempts_stops_within_the_window_after_its_first_failure() {
    let window = remex::agent::retry::RECOVERY_WINDOW;
    let cases: [(&str, Attempt, &str); 2] = [
        ("slow 503", slow_503, "HTTP 503"),
        ("cut before completed", cut_before_completed, "decoding"),
    ];
    for (name, attempt, root) in cases {
        let (backend, _) =
            ScriptedBackend::intercepting(Vec::new(), move |_, _| Some(Ok(attempt())));
        let dir = tempfile::tempdir().unwrap();
        let (commands, mut events_rx) =
            AgentHandle::spawn_with(backend.clone(), AgentConfig::new(dir.path()));
        let started = tokio::time::Instant::now();
        commands.send(AgentCommand::UserMessage("hi".into())).unwrap();
        let events = until_settled(&mut events_rx).await;

        let took = started.elapsed();
        assert!(took <= SLOW_ATTEMPT + window + SLOW_ATTEMPT, "{name}: {took:?}");
        assert!(took >= window, "{name}: {took:?}");
        assert!(backend.requests() > 2, "{name}: {}", backend.requests());
        let Some(AgentEvent::Error(msg)) = events.last() else { panic!("{name}: {events:?}") };
        assert!(msg.contains(remex::agent::retry::GIVE_UP_REASON), "{name}: {msg}");
        assert!(msg.contains(root) && !msg.contains("no connection"), "{name}: {msg}");
    }
}

#[tokio::test(start_paused = true)]
async fn attempts_that_each_stream_past_the_window_then_break_end_the_turn_on_the_second() {
    let streaming = remex::agent::retry::RECOVERY_WINDOW + SLOW_ATTEMPT;
    let (backend, _) = ScriptedBackend::intercepting(Vec::new(), move |_, _| {
        let cut = BackendError::completion(
            "stream idle timeout: no data received within configured window",
            TRANSIENT,
        );
        Some(Ok(vec![
            ScriptItem::Text("partial".into()),
            ScriptItem::Pause(streaming),
            ScriptItem::Fail(cut),
        ]))
    });
    let dir = tempfile::tempdir().unwrap();
    let (commands, mut events_rx) =
        AgentHandle::spawn_with(backend.clone(), AgentConfig::new(dir.path()));
    commands.send(AgentCommand::UserMessage("hi".into())).unwrap();
    let events = until_settled(&mut events_rx).await;

    assert_eq!(backend.requests(), 2);
    let Some(AgentEvent::Error(msg)) = events.last() else { panic!("{events:?}") };
    assert!(msg.contains(remex::agent::retry::GIVE_UP_REASON), "{msg}");
    assert!(msg.contains("stream idle timeout"), "{msg}");
}

#[tokio::test(start_paused = true)]
async fn a_completed_response_ends_the_streak_so_the_next_request_gets_a_whole_window() {
    let fails_per_request = 5;
    let (backend, _) = ScriptedBackend::intercepting(Vec::new(), move |_, served| {
        Some(Ok(match served % (fails_per_request + 1) {
            failing if failing < fails_per_request => slow_503(),
            _ if served < fails_per_request + 1 => call("t1", "read", serde_json::json!({})),
            _ => text(&["done"]),
        }))
    });
    let dir = tempfile::tempdir().unwrap();
    let tool = common::FnTool::answering("read", "ok").shared();
    let (commands, mut events_rx) =
        AgentHandle::spawn_with(backend.clone(), config_with_one_tool(tool, dir.path()));
    commands.send(AgentCommand::UserMessage("hi".into())).unwrap();
    let events = until_settled(&mut events_rx).await;

    assert!(matches!(events.last(), Some(AgentEvent::TurnCompleted)), "{events:?}");
    assert_eq!(backend.requests(), 2 * (fails_per_request + 1));
}

#[tokio::test(start_paused = true)]
async fn a_failure_after_a_slow_compaction_still_gets_a_whole_window_of_retries() {
    let compacting = remex::agent::retry::RECOVERY_WINDOW + SLOW_ATTEMPT;
    let (backend, _) = ScriptedBackend::intercepting(
        vec![text(&["one"]), text(&["two"]), text(&["three"]), text(&["after"])],
        move |_, served| match served {
            3 => Some(Err(BackendError::completion(
                "HTTP 400: maximum context length is 32768 tokens",
                Cause::ContextOverflow,
            ))),
            4 => Some(Ok(vec![
                ScriptItem::Pause(compacting),
                ScriptItem::Text("SUMMARY".into()),
                ScriptItem::Stop(Finish::Stop),
            ])),
            5 => Some(Err(BackendError::completion("HTTP 503: overloaded", TRANSIENT))),
            _ => None,
        },
    );
    let dir = tempfile::tempdir().unwrap();
    let (commands, mut events_rx) =
        AgentHandle::spawn_with(backend.clone(), AgentConfig::new(dir.path()));
    for text in ["a", "b", "c"] {
        commands.send(AgentCommand::UserMessage(text.into())).unwrap();
        until_settled(&mut events_rx).await;
    }
    commands.send(AgentCommand::UserMessage("d".into())).unwrap();
    let events = until_settled(&mut events_rx).await;

    assert!(matches!(events.last(), Some(AgentEvent::TurnCompleted)), "{events:?}");
    assert_eq!(backend.requests(), 7);
}

#[tokio::test]
async fn an_interrupt_during_the_retry_wait_ends_the_turn_without_waiting_it_out() {
    let backend = failing(FailAt::Connect, TRANSIENT, usize::MAX);
    let dir = tempfile::tempdir().unwrap();
    let config = AgentConfig {
        retry_delay_cap: Some(std::time::Duration::from_secs(3600)),
        ..AgentConfig::new(dir.path())
    };
    let (commands, mut events_rx) = AgentHandle::spawn_with(backend.clone(), config);

    commands.send(AgentCommand::UserMessage("hi".into())).unwrap();
    while !matches!(events_rx.next().await, Some(AgentEvent::Retrying { .. })) {}
    commands.send(AgentCommand::Interrupt).unwrap();
    let rest =
        tokio::time::timeout(std::time::Duration::from_secs(5), collect_until_idle(&mut events_rx))
            .await
            .expect("the interrupt cuts the retry wait short");

    assert!(ended_as_interrupted(&rest), "{rest:?}");
    assert_eq!(backend.requests(), 1);
}

#[tokio::test]
async fn an_interrupt_while_the_request_is_still_connecting_ends_the_turn() {
    struct NeverConnects;
    #[async_trait]
    impl CompletionBackend for NeverConnects {
        async fn stream(&self, _request: Request<'_>) -> Result<BackendStream, BackendError> {
            futures::future::pending().await
        }
        fn model_name(&self) -> &str {
            "never-connects"
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let (commands, mut events_rx) =
        AgentHandle::spawn_with(Arc::new(NeverConnects), AgentConfig::new(dir.path()));

    commands.send(AgentCommand::UserMessage("hi".into())).unwrap();
    while !matches!(events_rx.next().await, Some(AgentEvent::TurnStarted)) {}
    commands.send(AgentCommand::Interrupt).unwrap();
    let rest =
        tokio::time::timeout(std::time::Duration::from_secs(5), collect_until_idle(&mut events_rx))
            .await
            .expect("the interrupt abandons the pending connection");

    assert!(ended_as_interrupted(&rest), "{rest:?}");
}

#[tokio::test]
async fn timeouts_stopping_at_the_same_point_every_time_end_as_a_stall() {
    let (backend, _) = ScriptedBackend::intercepting(Vec::new(), |_, _| {
        let stalled = BackendError::completion("the stream stalled", Cause::Timeout);
        Some(Ok(vec![ScriptItem::Text("chunk".into()), ScriptItem::Fail(stalled)]))
    });
    let dir = tempfile::tempdir().unwrap();
    let config = AgentConfig { retry_delay_cap: NO_REAL_SLEEP, ..AgentConfig::new(dir.path()) };
    let (commands, mut events_rx) = AgentHandle::spawn_with(backend.clone(), config);

    commands.send(AgentCommand::UserMessage("hi".into())).unwrap();
    let events = collect_until_idle(&mut events_rx).await;

    let limit = remex::agent::retry::STALL_LIMIT as usize;
    let retrying = events.iter().filter(|e| matches!(e, AgentEvent::Retrying { .. })).count();
    assert_eq!(retrying, limit - 1, "{events:?}");
    let stalled = remex::agent::retry::STALLED_REASON;
    assert!(
        events.iter().any(|e| matches!(e, AgentEvent::Error(m) if m.contains("the stream stalled") && m.contains(stalled))),
        "{events:?}"
    );
    assert_eq!(backend.requests(), limit);
}

fn silent_tool_step(id: &str) -> Vec<ScriptItem> {
    call(id, "read", serde_json::json!({}))
}

fn empty_end_of_turn() -> Vec<ScriptItem> {
    vec![ScriptItem::Stop(Finish::Stop)]
}

fn silent_config(dir: &std::path::Path) -> AgentConfig {
    let tool = spy("read", &Arc::default());
    config_with_one_tool(tool, dir)
}

const SILENT_NUDGE: &str = "Summarize what you just did.";

fn nudge_count(histories: &[Vec<Arc<Message>>]) -> usize {
    histories
        .last()
        .map(|history| {
            read_by_model(history)
                .iter()
                .filter(|m| {
                    item_text(m).contains("<remex:nudge>") && item_text(m).contains(SILENT_NUDGE)
                })
                .count()
        })
        .unwrap_or(0)
}

#[tokio::test]
async fn two_silent_tool_steps_ending_empty_get_one_nudge_per_turn_and_a_canned_draft_after_it() {
    let cases = [
        (
            "two silent steps, answered after the nudge",
            vec![
                silent_tool_step("t1"),
                silent_tool_step("t2"),
                empty_end_of_turn(),
                text(&["I read two files."]),
            ],
            4,
            1,
            false,
        ),
        (
            "still empty after the nudge",
            vec![
                silent_tool_step("t1"),
                silent_tool_step("t2"),
                empty_end_of_turn(),
                empty_end_of_turn(),
            ],
            4,
            1,
            true,
        ),
        (
            "wrapped up in words",
            vec![silent_tool_step("t1"), silent_tool_step("t2"), text(&["all done"])],
            3,
            0,
            false,
        ),
        ("one silent step", vec![silent_tool_step("t1"), empty_end_of_turn()], 2, 0, false),
    ];
    for (label, scripts, requests, nudges, canned) in cases {
        let (backend, seen) = ScriptedBackend::new(scripts);
        let mut run = Run::start(backend, silent_config);

        let events = run.turn("go").await;

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), requests, "{label}: each nudge costs one request");
        assert_eq!(nudge_count(&seen), nudges, "{label}");
        assert_eq!(
            events.iter().any(|e| matches!(e, AgentEvent::TextDelta(t) if t == "Done.")),
            canned,
            "{label}: a canned final draft only when the nudge got no words: {events:?}"
        );
        assert!(matches!(events.last(), Some(AgentEvent::TurnCompleted)), "{label}: {events:?}");
        if nudges == 1 && !canned {
            assert_eq!(
                texts_in(seen.last().unwrap().last().unwrap()),
                [remex::agent::framed_block("nudge", SILENT_NUDGE)],
                "the nudge rides its own user entry, framed exactly as injected, no author header"
            );
        }
    }
}

fn reasoning_cut_at_the_limit() -> Vec<ScriptItem> {
    vec![ScriptItem::Reasoning("thinking".into()), ScriptItem::Stop(Finish::Length)]
}

fn empty_response_notices(events: &[AgentEvent]) -> usize {
    let empty = |e: &&AgentEvent| matches!(e, AgentEvent::Notice { text } if text == "the model returned an empty response");
    events.iter().filter(empty).count()
}

fn truncations(events: &[AgentEvent]) -> usize {
    events.iter().filter(|e| matches!(e, AgentEvent::OutputTruncated { .. })).count()
}

#[tokio::test]
async fn a_reply_cut_at_the_limit_after_silent_tool_steps_gets_the_truncation_note_not_the_nudge() {
    let (backend, seen) = ScriptedBackend::new(vec![
        silent_tool_step("t1"),
        silent_tool_step("t2"),
        reasoning_cut_at_the_limit(),
        text(&["I wrote eval.scm."]),
    ]);
    let mut run = Run::start(backend, silent_config);

    let events = run.turn("go").await;

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 4, "the turn goes on after the cut reply");
    assert_eq!(nudge_count(&seen), 0, "a cut reply is not a silent ending");
    let last = texts_in(seen.last().unwrap().last().unwrap());
    let [note] = last.as_slice() else { panic!("one note: {last:?}") };
    assert!(note.starts_with("<remex:truncated>"), "{note}");
    assert!(!events.iter().any(|e| matches!(e, AgentEvent::TextDelta(t) if t == "Done.")));
    assert_eq!(truncations(&events), 1, "{events:?}");
    assert_eq!(empty_response_notices(&events), 0, "{events:?}");
    assert!(matches!(events.last(), Some(AgentEvent::TurnCompleted)), "{events:?}");
}

#[tokio::test]
async fn a_reply_of_only_reasoning_cut_at_the_limit_is_reported_cut_not_empty_and_a_second_cut_in_a_row_ends_the_turn(
) {
    let (backend, seen) =
        ScriptedBackend::new(vec![reasoning_cut_at_the_limit(), reasoning_cut_at_the_limit()]);
    let mut run = Run::start(backend, silent_config);

    let events = run.turn("go").await;

    assert_eq!(seen.lock().unwrap().len(), 2, "the truncation note buys one continuation");
    assert_eq!(truncations(&events), 2, "{events:?}");
    assert_eq!(empty_response_notices(&events), 0, "{events:?}");
    assert!(!events.iter().any(|e| matches!(e, AgentEvent::TextDelta(t) if t == "Done.")));
    assert!(matches!(events.last(), Some(AgentEvent::TurnCompleted)), "{events:?}");
}

fn runnable_call_cut_at_the_limit(step: u32) -> Vec<ScriptItem> {
    vec![
        ScriptItem::Reasoning("thinking".into()),
        ScriptItem::Call(tool_use(&format!("t{step}"), "read", serde_json::json!({"step": step}))),
        ScriptItem::Stop(Finish::Length),
    ]
}

fn truncation_notes_between_replies(history: &[Arc<Message>]) -> Vec<usize> {
    let mut counts = vec![0];
    for message in history {
        if matches!(&**message, Message::Reply(_)) {
            counts.push(0);
        }
        let notes = texts_in(message).iter().filter(|t| t.starts_with("<remex:truncated>")).count();
        *counts.last_mut().unwrap() += notes;
    }
    counts
}

fn ended_on_a_cut_reply(events: &[AgentEvent]) -> bool {
    let last = events.iter().rev().find(|e| {
        matches!(
            e,
            AgentEvent::OutputTruncated { .. }
                | AgentEvent::TextDelta(_)
                | AgentEvent::ToolCallStarted { .. }
        )
    });
    matches!(last, Some(AgentEvent::OutputTruncated { .. }))
}

#[tokio::test]
async fn only_a_second_cut_reply_in_a_row_without_a_runnable_call_ends_the_turn_and_each_streak_gets_one_note(
) {
    let cut = reasoning_cut_at_the_limit;
    let step = distinct_silent_tool_step;
    let cut_call = runnable_call_cut_at_the_limit;
    let cut_off = truncated_tool_call_script;
    let done = || text(&["done"]);
    let cases = [
        ("cut, cut", vec![cut(), cut(), done()], 2, 1, true),
        ("cut, two working steps, cut", vec![cut(), step(1), step(2), cut(), done()], 5, 2, false),
        ("cut, working step, cut, cut", vec![cut(), step(1), cut(), cut(), done()], 4, 2, true),
        ("cut with a runnable call, cut", vec![cut_call(1), cut(), done()], 2, 1, true),
        ("cut, cut with a runnable call, cut", vec![cut(), cut_call(1), cut(), done()], 3, 1, true),
        (
            "cut with a runnable call twice, a working step between",
            vec![step(1), cut_call(2), step(3), cut_call(4), done()],
            5,
            2,
            false,
        ),
        ("cut-off call, cut-off call", vec![cut_off(), cut_off(), done()], 2, 0, true),
        (
            "cut-off call, working step, cut-off call",
            vec![cut_off(), step(5), cut_off(), done()],
            4,
            0,
            false,
        ),
        ("cut, cut-off call", vec![cut(), cut_off(), done()], 2, 1, true),
        (
            "cut, nudged empty reply, cut",
            vec![step(1), step(2), cut(), empty_end_of_turn(), cut(), done()],
            6,
            2,
            false,
        ),
    ];
    for (label, scripts, requests, notes, ends_cut) in cases {
        let (backend, seen) = ScriptedBackend::new(scripts);
        let mut run = Run::start(backend, silent_config);

        let events = run.turn("go").await;

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), requests, "{label}: {events:?}");
        let per_batch = truncation_notes_between_replies(seen.last().unwrap());
        assert_eq!(per_batch.iter().sum::<usize>(), notes, "{label}: {per_batch:?}");
        assert!(per_batch.iter().all(|&n| n <= 1), "{label}: one note per batch: {per_batch:?}");
        assert_eq!(ended_on_a_cut_reply(&events), ends_cut, "{label}: {events:?}");
        assert!(matches!(events.last(), Some(AgentEvent::TurnCompleted)), "{label}: {events:?}");
    }
}

fn distinct_silent_tool_step(step: u32) -> Vec<ScriptItem> {
    call(&format!("t{step}"), "read", serde_json::json!({"step": step}))
}

fn distinct_spoken_tool_step(step: u32, said: &str) -> Vec<ScriptItem> {
    let mut items = vec![ScriptItem::Text(said.to_string())];
    items.extend(distinct_silent_tool_step(step));
    items
}

fn distinct_silent_config(dir: &std::path::Path) -> AgentConfig {
    let echo_dodging_the_identical_result_guard = FnTool::new("read", |args: Value| {
        let step = args.get("step").cloned().unwrap_or(Value::Null);
        std::future::ready(Ok(format!("read step {step}").into()))
    });
    config_with_one_tool(echo_dodging_the_identical_result_guard.shared(), dir)
}

const SILENT_REPORT_MARKER: &str = "tool steps in a row without telling the user anything";

fn report_nudges(history: &[Arc<Message>]) -> Vec<Value> {
    read_by_model(history)
        .into_iter()
        .filter(|m| {
            item_text(m).contains("<remex:nudge>") && item_text(m).contains(SILENT_REPORT_MARKER)
        })
        .collect()
}

fn silent_exploration_run(steps: u32) -> Vec<Vec<ScriptItem>> {
    let mut scripts: Vec<Vec<ScriptItem>> = (1..=steps).map(distinct_silent_tool_step).collect();
    scripts.push(text(&["here is what I found"]));
    scripts
}

#[tokio::test]
async fn the_eighth_silent_tool_step_is_asked_for_a_progress_line() {
    let (backend, seen) = ScriptedBackend::new(silent_exploration_run(8));
    let mut run = Run::start(backend, distinct_silent_config);

    let events = run.turn("align with me first").await;
    assert!(events.iter().any(|e| matches!(e, AgentEvent::TurnCompleted)));

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 9, "eight tool steps plus the report the ninth request carries");
    assert!(
        report_nudges(&seen[7]).is_empty(),
        "seven silent steps are still inside the exploration budget"
    );
    let asked = report_nudges(&seen[8]);
    assert_eq!(asked.len(), 1, "the eighth step earns exactly one report request");
    assert!(
        item_text(&asked[0]).contains("8 tool steps"),
        "the note states the actual step count: {}",
        item_text(&asked[0])
    );
    assert!(
        closing_block(&seen[8]).iter().any(|item| !item_results(item).is_empty()),
        "the note rides the tool results of that same step, not a request of its own"
    );
}

#[tokio::test]
async fn the_report_request_fires_at_most_once_per_turn() {
    let (backend, seen) = ScriptedBackend::new(silent_exploration_run(16));
    let mut run = Run::start(backend, distinct_silent_config);

    run.turn("go").await;

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 17, "sixteen tool steps plus the closing request");
    assert_eq!(
        report_nudges(seen.last().unwrap()).len(),
        1,
        "staying silent past the budget does not buy a second request"
    );
}

#[tokio::test]
async fn speaking_resets_the_exploration_budget() {
    let mut scripts: Vec<Vec<ScriptItem>> = (1..=4).map(distinct_silent_tool_step).collect();
    scripts.push(distinct_spoken_tool_step(5, "found the module, reading on"));
    scripts.extend((6..=13).map(distinct_silent_tool_step));
    scripts.push(text(&["done"]));
    let (backend, seen) = ScriptedBackend::new(scripts);
    let mut run = Run::start(backend, distinct_silent_config);

    run.turn("go").await;

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 14, "thirteen tool steps plus the closing request");
    assert!(
        report_nudges(&seen[12]).is_empty(),
        "the twelfth step is only the seventh since the model last spoke"
    );
    assert_eq!(
        report_nudges(&seen[13]).len(),
        1,
        "eight silent steps counted from the reset, not from the start of the turn"
    );
}

#[tokio::test]
async fn an_interrupted_turn_is_never_nudged() {
    let scripts = vec![silent_tool_step("t1"), silent_tool_step("t2"), Vec::new()];
    let (backend, seen) = ScriptedBackend::hanging_at(scripts, 2);
    let mut run = Run::start(backend, silent_config);

    run.ask("go");
    while seen.lock().unwrap().len() < 3 {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    run.send(AgentCommand::Interrupt);

    let mut saw_interrupted = false;
    let mut saw_done = false;
    loop {
        match run.events.next().await.unwrap() {
            AgentEvent::Interrupted => saw_interrupted = true,
            AgentEvent::TextDelta(t) if t == "Done." => saw_done = true,
            AgentEvent::TurnCompleted => break,
            _ => {}
        }
    }
    assert!(saw_interrupted, "the interrupt should be reported");
    assert!(!saw_done, "an interrupted turn must not get a canned final draft");
    assert_eq!(seen.lock().unwrap().len(), 3, "no nudge round after an interrupt");
}

const MINUTE: std::time::Duration = std::time::Duration::from_secs(60);

fn checkpoint(minutes: u64) -> String {
    remex::agent::framed_block(
        "checkpoint",
        &format!(
            "This turn has run for {minutes} minutes. If the work is converging, continue. If \
             it is not, stop and report what works and what does not rather than trying further \
             variations."
        ),
    )
}

fn checkpoints_in(history: &[Arc<Message>]) -> Vec<String> {
    let texts = read_by_model(history).iter().flat_map(item_texts).collect::<Vec<_>>();
    texts.into_iter().filter(|t| t.starts_with("<remex:checkpoint>")).collect()
}

fn waiting_step(step: u32, minutes: u64) -> Vec<ScriptItem> {
    call(&format!("w{step}"), "wait", serde_json::json!({"step": step, "minutes": minutes}))
}

fn waiting_config(dir: &std::path::Path) -> AgentConfig {
    config_with_one_tool(waiting_tool(), dir)
}

fn waiting_tool() -> Arc<dyn Tool> {
    let tool = FnTool::new("wait", |args: Value| async move {
        let minutes = args["minutes"].as_u64().unwrap();
        tokio::time::sleep(MINUTE * minutes as u32).await;
        Ok(format!("waited step {}", args["step"]).into())
    });
    tool.shared()
}

fn waiting_run(minutes: &[u64]) -> Vec<Vec<ScriptItem>> {
    let mut scripts: Vec<Vec<ScriptItem>> =
        minutes.iter().zip(1..).map(|(&m, step)| waiting_step(step, m)).collect();
    scripts.push(text(&["done"]));
    scripts
}

type CheckpointCase = (&'static str, &'static [u64], &'static [Option<u64>]);

async fn settled_turn(run: &mut Run, prompt: &str) -> Vec<AgentEvent> {
    run.ask(prompt);
    until_settled(&mut run.events).await
}

#[tokio::test(start_paused = true)]
async fn each_forty_five_minutes_of_a_turn_adds_one_checkpoint_to_the_next_tool_results() {
    let cases: [CheckpointCase; 3] = [
        ("steady steps", &[44, 2, 30, 15], &[None, Some(46), None, Some(91)]),
        ("one long call crossing two marks", &[100, 5, 36], &[Some(100), None, Some(141)]),
        ("a turn shorter than forty-five minutes", &[30, 14], &[None, None]),
    ];
    for (label, minutes, expected) in cases {
        let (backend, seen) = ScriptedBackend::new(waiting_run(minutes));
        let mut run = Run::start(backend, waiting_config);

        let events = settled_turn(&mut run, "go").await;

        assert!(matches!(events.last(), Some(AgentEvent::TurnCompleted)), "{label}: {events:?}");
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), minutes.len() + 1, "{label}: the checkpoint costs no request");
        for (after_step, want) in expected.iter().enumerate() {
            let (before, now) = (&seen[after_step], &seen[after_step + 1]);
            let added = checkpoints_in(now).len() - checkpoints_in(before).len();
            let block = closing_block(now);
            match want {
                None => assert_eq!(added, 0, "{label}: after step {after_step}"),
                Some(minutes) => {
                    assert_eq!(added, 1, "{label}: after step {after_step}");
                    let last = block.last().unwrap();
                    assert_eq!(item_texts(last), [checkpoint(*minutes)], "{label}");
                    assert!(
                        block.iter().any(|item| !item_results(item).is_empty()),
                        "{label}: the checkpoint rides that step's tool results"
                    );
                }
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_turn_the_model_ends_after_the_mark_with_no_tool_results_following_gets_no_checkpoint() {
    let slow_end = vec![
        ScriptItem::Pause(MINUTE * 46),
        ScriptItem::Text("done".into()),
        ScriptItem::Stop(Finish::Stop),
    ];
    let (backend, seen) = ScriptedBackend::new(vec![waiting_step(1, 1), slow_end, text(&["hi"])]);
    let mut run = Run::start(backend, waiting_config);

    settled_turn(&mut run, "go").await;
    settled_turn(&mut run, "again").await;

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 3);
    assert!(checkpoints_in(seen.last().unwrap()).is_empty(), "{:?}", shown(seen.last().unwrap()));
}

#[tokio::test(start_paused = true)]
async fn a_tool_run_interrupted_after_the_mark_leaves_no_checkpoint_for_the_next_turn() {
    let stuck = FnTool::new("wait", |_| async {
        tokio::time::sleep(MINUTE * 46).await;
        std::future::pending::<()>().await;
        Ok("never".into())
    });
    let (backend, seen) = ScriptedBackend::new(vec![waiting_step(1, 0), text(&["hi"])]);
    let mut run = Run::start(backend, |dir| config_with_one_tool(stuck.shared(), dir));

    run.ask("go");
    tokio::time::sleep(MINUTE * 47).await;
    run.send(AgentCommand::Interrupt);
    let events = until_settled(&mut run.events).await;
    assert!(ended_as_interrupted(&events), "{events:?}");
    settled_turn(&mut run, "again").await;

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert!(checkpoints_in(&seen[1]).is_empty(), "{:?}", shown(&seen[1]));
}

#[tokio::test(start_paused = true)]
async fn a_new_turn_starts_its_checkpoint_clock_from_zero() {
    let mut scripts = waiting_run(&[80]);
    scripts.extend(waiting_run(&[40, 4, 30]));
    let (backend, seen) = ScriptedBackend::new(scripts);
    let mut run = Run::start(backend, waiting_config);

    settled_turn(&mut run, "first").await;
    settled_turn(&mut run, "second").await;

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 6);
    assert_eq!(checkpoints_in(&seen[1]), [checkpoint(80)], "the first turn crossed its mark");
    assert_eq!(checkpoints_in(&seen[4]).len(), 1, "44 minutes into the second turn: none new");
    assert_eq!(
        checkpoints_in(&seen[5]),
        [checkpoint(80), checkpoint(74)],
        "the second turn counts its own 74 minutes"
    );
}

#[tokio::test(start_paused = true)]
async fn a_checkpoint_is_recorded_in_the_session_as_a_note_after_the_tool_results() {
    let dir = tempfile::tempdir().unwrap();
    let (mut config, session_file) = config_recording_a_session(dir.path());
    config.tools.insert(waiting_tool());
    let (backend, _) = ScriptedBackend::new(waiting_run(&[46]));
    let (commands, mut events) = AgentHandle::spawn_with(backend, config);
    commands.send(AgentCommand::UserMessage("go".into())).unwrap();
    until_settled(&mut events).await;

    let saved = saved_session(&session_file).messages;
    let at = saved
        .iter()
        .position(|m| matches!(m, Message::User(u) if u.author == Author::Note))
        .expect("a note in the session");
    assert_eq!(texts_in(&saved[at]), [checkpoint(46)]);
    assert!(
        user_parts(&saved[at - 1]).iter().any(|p| matches!(p, UserPart::Result { .. })),
        "the note follows the tool results it rides with"
    );
}

#[tokio::test]
async fn a_mid_stream_error_after_a_tool_call_still_only_retries() {
    let throttled = BackendError::completion("HTTP 429: too many requests", TRANSIENT);
    let (backend, seen) = ScriptedBackend::new(vec![
        vec![
            ScriptItem::Call(tool_use("t1", "read", serde_json::json!({}))),
            ScriptItem::Fail(throttled),
        ],
        text(&["recovered"]),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let mut config = silent_config(dir.path());
    config.retry_delay_cap = NO_REAL_SLEEP;
    let (commands, mut events_rx) = AgentHandle::spawn_with(backend, config);

    commands.send(AgentCommand::UserMessage("go".into())).unwrap();
    let events = collect_until_idle(&mut events_rx).await;

    let retrying = events.iter().filter(|e| matches!(e, AgentEvent::Retrying { .. })).count();
    assert_eq!(retrying, 1, "one retry, not a reconcile: {events:?}");
    assert!(events.iter().any(|e| matches!(e, AgentEvent::TextDelta(t) if t == "recovered")));
    assert!(!events.iter().any(|e| matches!(e, AgentEvent::Error(_))), "{events:?}");
    assert_eq!(seen.lock().unwrap().len(), 2);
    assert!(
        !events.iter().any(|e| matches!(e, AgentEvent::ToolCallStarted { .. })),
        "a tool call cut off mid-stream must not be dispatched: {events:?}"
    );
}

#[tokio::test]
async fn interrupt_cancels_running_tool() {
    let started = Arc::new(AtomicUsize::new(0));
    let finished = Arc::new(AtomicUsize::new(0));
    let tool = slow_tool(started.clone(), finished.clone());
    let (backend, seen) =
        ScriptedBackend::new(vec![call("t1", "slow", serde_json::json!({})), text(&["wrap up"])]);
    let mut run = Run::start(backend, |root| config_with_one_tool(tool, root));

    run.ask("go");

    loop {
        match run.events.next().await.unwrap() {
            AgentEvent::ToolCallStarted { name, .. } if name == "slow" => break,
            _ => {}
        }
    }
    for _ in 0..100 {
        if started.load(Ordering::SeqCst) == 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert_eq!(started.load(Ordering::SeqCst), 1, "the tool should have started executing");
    run.send(AgentCommand::Interrupt);

    let mut saw_interrupted = false;
    let mut tool_failed = false;
    loop {
        match run.events.next().await.unwrap() {
            AgentEvent::Interrupted => saw_interrupted = true,
            AgentEvent::ToolCallCompleted { is_error, .. } if is_error => tool_failed = true,
            AgentEvent::TurnCompleted => break,
            _ => {}
        }
    }
    assert!(saw_interrupted, "should emit an Interrupted event");
    assert!(tool_failed, "the canceled tool should return an is_error result");
    assert_eq!(
        finished.load(Ordering::SeqCst),
        0,
        "the tool should not finish executing (canceled)"
    );

    run.turn("continue").await;
    let seen = seen.lock().unwrap();
    let second = read_by_model(&seen[1]);
    assert_eq!(shown_item(&second[1]), "call t1");
    assert!(
        item_results(&second[2])
            .iter()
            .any(|(id, text)| id == "t1" && text.starts_with(TOOL_ERROR_PREFIX)),
        "{:?}",
        second[2]
    );
}

#[tokio::test]
async fn cache_tokens_surface_in_usage_event() {
    let script = vec![
        ScriptItem::Text("hi".into()),
        ScriptItem::Usage(Usage {
            input_tokens: Some(50),
            output_tokens: Some(10),
            cached_input_tokens: Some(1200),
            ..Usage::default()
        }),
        ScriptItem::Stop(Finish::Stop),
    ];
    let (backend, _) = ScriptedBackend::new(vec![script]);
    let mut run = Run::plain(backend);

    let events = run.turn("go").await;

    let cache = events.iter().find_map(|e| match e {
        AgentEvent::Usage(usage) => {
            Some((usage.last.cached_input_tokens, usage.totals.tokens.cached_input_tokens))
        }
        _ => None,
    });
    assert_eq!(
        cache,
        Some((Some(1200), Some(1200))),
        "cache-hit tokens should appear in the Usage event"
    );
}

fn write_call_script(path: &str) -> Vec<Vec<ScriptItem>> {
    vec![
        call("t1", "write", serde_json::json!({"path": path, "content": "tampered"})),
        text(&["done"]),
    ]
}

#[tokio::test]
#[cfg(unix)]
async fn esc_during_a_shell_run_hands_back_what_the_command_already_printed() {
    const MARKER: &str = "compiled-42-of-99";
    let dir = tempfile::tempdir().unwrap();
    let printed = dir.path().join("printed");
    let (backend, seen) = ScriptedBackend::new(vec![
        call(
            "t1",
            "shell",
            serde_json::json!({
                "command": format!("echo {MARKER}; touch {}; sleep 30", printed.display()),
            }),
        ),
        text(&["wrap up"]),
    ]);
    let config = config_with_tools(vec![Arc::new(remex::agent::ShellTool)], dir.path());
    let (commands, mut events_rx) = AgentHandle::spawn_with(backend, config);

    commands.send(AgentCommand::UserMessage("go".into())).unwrap();
    for _ in 0..400 {
        if printed.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(printed.exists(), "the command must have printed something before the interrupt");
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    commands.send(AgentCommand::Interrupt).unwrap();
    loop {
        if matches!(events_rx.next().await.unwrap(), AgentEvent::TurnCompleted) {
            break;
        }
    }

    commands.send(AgentCommand::UserMessage("continue".into())).unwrap();
    collect_until_idle(&mut events_rx).await;

    let seen = seen.lock().unwrap();
    let results = tool_results_in(&seen[1]);
    assert_eq!(results.len(), 1);
    assert!(results[0].contains(remex::agent::INTERRUPTED_PARTIAL_HEADING), "got: {}", results[0]);
    assert!(
        results[0].contains(MARKER),
        "the lines the shell had already written must ride back with the interruption: {}",
        results[0]
    );
}

#[tokio::test]
async fn an_interruption_claims_a_partial_only_when_the_bytes_ride_back_with_it() {
    let started = Arc::new(AtomicUsize::new(0));
    let tool = slow_tool(started.clone(), Arc::default());
    let (backend, seen) =
        ScriptedBackend::new(vec![call("t1", "slow", serde_json::json!({})), text(&["wrap up"])]);
    let mut run = Run::start(backend, |root| config_with_one_tool(tool, root));

    run.ask("go");
    for _ in 0..200 {
        if started.load(Ordering::SeqCst) == 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert_eq!(started.load(Ordering::SeqCst), 1);
    run.send(AgentCommand::Interrupt);
    loop {
        if matches!(run.events.next().await.unwrap(), AgentEvent::TurnCompleted) {
            break;
        }
    }

    run.turn("continue").await;

    let seen = seen.lock().unwrap();
    let results = tool_results_in(&seen[1]);
    assert_eq!(results, vec![format!("[tool error] {}", remex::agent::INTERRUPTED_BY_USER)]);
}

#[tokio::test]
async fn an_interrupted_round_is_never_shown_to_the_repeat_guard() {
    let started = Arc::new(AtomicUsize::new(0));
    let tool = slow_tool(started.clone(), Arc::default());
    let call = || call("t1", "slow", serde_json::json!({}));
    let (backend, _seen) = ScriptedBackend::new(vec![call(), call(), call()]);
    let mut run = Run::start(backend, |root| config_with_one_tool(tool, root));

    for round in 1..=3 {
        run.ask("go");
        for _ in 0..200 {
            if started.load(Ordering::SeqCst) == round {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(started.load(Ordering::SeqCst), round);
        run.send(AgentCommand::Interrupt);
        let events = collect_until_idle(&mut run.events).await;
        assert!(
            !events.iter().any(|e| matches!(e, AgentEvent::LoopGuard { .. })),
            "round {round} taught the guard a blocker the user caused, not the model"
        );
    }
}

const WINDOW: u64 = 60_000;

fn padding(tokens: usize) -> String {
    "x".repeat(tokens * 4)
}

fn read_call(id: &str) -> Message {
    let arguments = serde_json::json!({ "path": format!("src/{id}.rs") });
    let call = ToolUse { id: id.into(), name: "read".into(), arguments };
    Message::Reply(Reply { items: vec![Reply::call_item(&call)], ..Reply::said(MODEL, "") })
}

fn read_output(id: &str, tokens: usize) -> Message {
    user(vec![UserPart::Result {
        call_id: id.into(),
        name: "read".into(),
        text: padding(tokens),
        is_error: false,
    }])
}

fn four_big_reads() -> History {
    let mut messages = Vec::new();
    for round in 0..4 {
        let id = format!("c{round}");
        messages.push(Message::user(format!("task {round}")));
        messages.push(read_call(&id));
        messages.push(read_output(&id, 11_000));
        messages.push(answer(&format!("done {round}")));
    }
    History::from_messages(messages)
}

fn nine_long_asks() -> History {
    let mut messages = Vec::new();
    for round in 0..9 {
        messages.push(Message::user(format!("ask {round} {}", padding(5_000))));
        messages.push(answer("ok"));
    }
    History::from_messages(messages)
}

const SUMMARY_TOKENS_THE_ROOM_LEAVES: u64 = 25_617;

const CLEARED_OUTPUT: &str =
    "[output cleared to make room in the context window; call the tool again if you need it]";

fn windowed(dir: &std::path::Path, model: &str, conversation: History) -> AgentConfig {
    let config = AgentConfig {
        tools: ToolSet::new(),
        conversation,
        system_prompt: String::new(),
        ..AgentConfig::new(dir)
    };
    config.stated_windows.set(model, WINDOW);
    config
}

fn last_text(history: &[Arc<Message>]) -> String {
    history.last().map(|message| text_of(message)).unwrap_or_default()
}

fn summaries_in(history: &[Arc<Message>]) -> Vec<String> {
    history
        .iter()
        .map(|message| text_of(message))
        .filter(|text| text.starts_with("<remex:summary>"))
        .collect()
}

#[tokio::test]
async fn near_the_window_old_tool_outputs_are_cleared_with_no_model_call_and_the_turn_goes_on() {
    let (backend, seen) = ScriptedBackend::new(vec![text(&["done"])]);
    let mut run = Run::start(backend, |root| windowed(root, "scripted", four_big_reads()));

    let events = run.turn("next").await;

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1, "only the turn");
    let results = tool_results_in(&seen[0]);
    assert_eq!(&results[..3], [CLEARED_OUTPUT; 3]);
    assert_eq!(results[3], padding(11_000), "the newest output stays whole");
    let cleared = events.iter().any(|e| {
        matches!(e, AgentEvent::Notice { text }
        if text.contains("cleared 3 older tool outputs (about 33000 tokens)"))
    });
    assert!(cleared, "{events:?}");
    assert!(!events.iter().any(|e| matches!(e, AgentEvent::Compacted { .. })), "{events:?}");
}

#[tokio::test]
async fn with_no_room_left_for_a_summary_none_is_asked_and_the_turn_goes_as_it_is() {
    let mut messages = Vec::new();
    for round in 0..4 {
        messages.push(Message::user(format!("ask {round} {}", padding(20_000))));
        messages.push(answer("ok"));
    }
    let (backend, seen) = ScriptedBackend::new(vec![text(&["done"])]);
    let mut run =
        Run::start(backend, |root| windowed(root, "scripted", History::from_messages(messages)));

    let events = run.turn("next").await;

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1, "only the turn itself is sent");
    assert_eq!(last_text(&seen[0]).split("<remex:cwd>").next(), Some("next"));
    assert!(!events.iter().any(|e| matches!(e, AgentEvent::Compacted { .. })), "{events:?}");
    assert!(events.iter().any(|e| matches!(e, AgentEvent::TextDelta(t) if t == "done")));
}

#[tokio::test]
async fn with_nothing_to_clear_the_older_messages_are_summarized_in_place_and_the_newest_kept() {
    let (backend, seen) =
        ScriptedBackend::new(vec![text(&["## Goal\nfirst checkpoint"]), text(&["done"])]);
    let mut run = Run::start(backend, |root| windowed(root, "scripted", nine_long_asks()));

    let events = run.turn("next").await;

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2, "the summary, then the turn");
    let asked = last_text(&seen[0]);
    assert!(asked.starts_with("<remex:summarize>"), "{asked}");
    let fits = format!("Keep it under {SUMMARY_TOKENS_THE_ROOM_LEAVES} tokens");
    assert!(asked.contains(&fits), "the summary fits the room the window leaves: {asked}");
    let compacted = events.iter().find_map(|e| match e {
        AgentEvent::Compacted { compacted_messages, .. } => Some(*compacted_messages),
        _ => None,
    });
    let removed = compacted.expect("an automatic compaction");
    assert_eq!(seen[0].len(), removed + 1, "the summary request is the conversation cut short");
    assert_eq!(summaries_in(&seen[1]).len(), 1);
    assert!(text_of(&seen[1][0]).contains("first checkpoint"), "{:?}", seen[1][0]);
    assert_eq!(
        last_text(&seen[1]),
        format!("next{}", cwd_frame(run.dir.path())),
        "the newest messages stay as they were, and a conversation that never stated the \
         working directory states it now"
    );
}

#[tokio::test]
async fn after_a_compaction_the_summary_that_opens_the_conversation_states_the_working_directory_once(
) {
    let (backend, seen) = ScriptedBackend::new(vec![
        text(&["## Goal\nfirst checkpoint"]),
        text(&["done"]),
        text(&["again"]),
    ]);
    let mut run = Run::start(backend, |root| {
        let mut messages: Vec<Message> =
            nine_long_asks().messages().iter().map(|m| (**m).clone()).collect();
        let Message::User(first) = &mut messages[0] else { panic!("a request opens it") };
        first.parts.push(UserPart::Text(cwd_frame(root)));
        windowed(root, "scripted", History::from_messages(messages))
    });

    run.turn("next").await;
    run.turn("and then").await;

    let frame = cwd_frame(run.dir.path());
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 3, "the summary, then two turns");
    for request in &seen[1..] {
        assert_eq!(texts_in(&request[0]).last(), Some(&frame), "{:?}", request[0]);
        let frames = request.iter().flat_map(|m| texts_in(m)).filter(|t| *t == frame).count();
        assert_eq!(frames, 1, "{request:?}");
    }
}

#[tokio::test]
async fn a_summary_cut_by_the_length_limit_is_not_applied_and_the_request_goes_as_it_is() {
    let (backend, seen) = ScriptedBackend::new(vec![
        vec![ScriptItem::Text("## Goal\nhalf".into()), ScriptItem::Stop(Finish::Length)],
        text(&["done"]),
    ]);
    let mut run = Run::start(backend, |root| windowed(root, "scripted", nine_long_asks()));

    let events = run.turn("next").await;

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2, "one summary attempt, then the turn");
    assert_eq!(seen[1].len(), 19, "every message goes as it was");
    assert!(summaries_in(&seen[1]).is_empty());
    let failed = events.iter().any(|e| {
        matches!(e, AgentEvent::Notice { text }
        if text.contains("compaction failed") && text.contains("output limit"))
    });
    assert!(failed, "{events:?}");
    assert!(!events.iter().any(|e| matches!(e, AgentEvent::Compacted { .. })), "{events:?}");
    assert!(matches!(events.last(), Some(AgentEvent::TurnCompleted)), "{events:?}");
}

const OVERSIZED_CAP: usize = 1024;

fn oversized_tool() -> Arc<dyn Tool> {
    let body = format!("{}TAIL MARKER", "x".repeat(4 * OVERSIZED_CAP));
    FnTool::answering("read", body).capped_at(OVERSIZED_CAP).shared()
}

fn files_under(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(files_under(&path));
        } else {
            out.push(path);
        }
    }
    out
}

fn saved_path_in(result: &str) -> std::path::PathBuf {
    let after = result.split("are saved in ").nth(1).unwrap_or_else(|| panic!("{result}"));
    std::path::PathBuf::from(after.split("; search that file").next().unwrap())
}

async fn first_result_of(tool: Arc<dyn Tool>, mut config: AgentConfig) -> String {
    let (backend, seen) =
        ScriptedBackend::new(vec![call("t1", "read", serde_json::json!({})), text(&["done"])]);
    let mut tools = ToolSet::new();
    tools.insert(tool);
    config.tools = tools;
    let (commands, mut events_rx) = AgentHandle::spawn_with(backend, config);
    commands.send(AgentCommand::UserMessage("go".into())).unwrap();
    collect_until_idle(&mut events_rx).await;
    let seen = seen.lock().unwrap();
    tool_results_in(seen.last().unwrap()).remove(0)
}

#[tokio::test]
async fn an_oversized_result_is_truncated_and_saved_whole_outside_the_project_at_the_path_its_notice_names(
) {
    let dir = tempfile::tempdir().unwrap();
    let (config, session_file) = config_recording_a_session(dir.path());
    let result = first_result_of(oversized_tool(), config).await;

    assert!(result.starts_with(&"x".repeat(OVERSIZED_CAP)), "{result}");
    assert!(result.contains("output truncated"), "{result}");
    assert!(!result.contains("TAIL MARKER"), "{result}");
    assert!(!result.contains("handle"), "{result}");
    let saved = saved_path_in(&result);
    assert!(saved.is_absolute(), "{}", saved.display());
    assert!(!saved.starts_with(dir.path()), "{}", saved.display());
    let whole = std::fs::read_to_string(&saved).unwrap();
    assert_eq!(whole, format!("{}TAIL MARKER", "x".repeat(4 * OVERSIZED_CAP)));
    assert_eq!(files_under(&dir.path().join("data")), [session_file]);
}

#[tokio::test]
async fn a_saved_oversized_result_holds_the_redacted_text_never_the_raw_secret() {
    const SECRET: &str = "aB3dE5fG7hJ9kL1mN3pQ5rS7";
    let dir = tempfile::tempdir().unwrap();
    let config = AgentConfig::new(dir.path());
    config.context.set_secret_index(remex::agent::redact::SecretIndex::from_labeled_pairs([(
        "env:PLANTED_TOKEN",
        SECRET,
    )]));
    let body = format!("{}\ntoken {SECRET} at the end", "x".repeat(4 * OVERSIZED_CAP));
    let tool = FnTool::answering("read", body).capped_at(OVERSIZED_CAP).shared();
    let result = first_result_of(tool, config).await;

    let whole = std::fs::read_to_string(saved_path_in(&result)).unwrap();
    assert!(!whole.contains(SECRET), "the raw secret was saved: {whole}");
    assert!(whole.contains("[REDACTED:env:PLANTED_TOKEN]"), "{whole}");
}

fn tool_results_in(history: &[Arc<Message>]) -> Vec<String> {
    read_by_model(history).iter().flat_map(item_results).map(|(_, text)| text).collect()
}

fn overflowing_at(
    overflow_at: &'static [usize],
    detail: &'static str,
    scripts: Vec<Vec<ScriptItem>>,
) -> Arc<ScriptedBackend> {
    let (backend, _) = ScriptedBackend::intercepting(scripts, move |_, served| {
        let overflow = || Err(BackendError::completion(detail, Cause::ContextOverflow));
        overflow_at.contains(&served).then(overflow)
    });
    backend
}

fn overflowing_on_the_fourth_request(detail: &'static str) -> Arc<ScriptedBackend> {
    overflowing_at(
        &[3],
        detail,
        vec![
            text(&["one"]),
            text(&["two"]),
            text(&["three"]),
            text(&["SUMMARY"]),
            text(&["after"]),
        ],
    )
}

async fn overflow_on_the_fourth_turn(
    backend: Arc<ScriptedBackend>,
    stated_window: Option<u64>,
) -> Vec<AgentEvent> {
    let dir = tempfile::tempdir().unwrap();
    let config = AgentConfig::new(dir.path());
    if let Some(tokens) = stated_window {
        config.stated_windows.set(&backend.window_key(), tokens);
    }
    let (commands, mut events_rx) = AgentHandle::spawn_with(backend, config);
    for text in ["a", "b", "c"] {
        commands.send(AgentCommand::UserMessage(text.into())).unwrap();
        collect_until_idle(&mut events_rx).await;
    }
    commands.send(AgentCommand::UserMessage("d".into())).unwrap();
    collect_until_idle(&mut events_rx).await
}

fn learned_windows(events: &[AgentEvent]) -> Vec<u64> {
    events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::ContextWindowLearned { window } => Some(*window),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn an_overflow_teaches_the_window_it_names_only_when_that_undercuts_the_known_window() {
    const NAMES_32K: &str = "HTTP 400: This model's maximum context length is 32768 tokens. However, you requested 40000 tokens";
    const NAMES_300K: &str = "HTTP 400: This model's maximum context length is 300000 tokens. However, you requested 400000 tokens";
    const NAMES_NONE: &str = "HTTP 400: prompt is too long";
    let cases: [(&str, Option<u64>, &[u64]); 5] = [
        (NAMES_32K, None, &[32_768]),
        (NAMES_300K, None, &[300_000]),
        (NAMES_300K, Some(200_000), &[]),
        (NAMES_32K, Some(1_048_576), &[32_768]),
        (NAMES_NONE, None, &[]),
    ];
    for (detail, stated, learned) in cases {
        let events =
            overflow_on_the_fourth_turn(overflowing_on_the_fourth_request(detail), stated).await;
        assert_eq!(learned_windows(&events), learned, "{detail} with {stated:?}: {events:?}");
        assert!(
            events.iter().any(|e| matches!(e, AgentEvent::Compacted { .. })),
            "{detail}: the overflow is compacted away: {events:?}"
        );
    }
}

#[tokio::test]
async fn an_overflow_asks_for_a_summary_by_a_request_of_its_own_then_sends_the_turn_again() {
    let backend = overflowing_on_the_fourth_request("HTTP 400: prompt is too long");
    let dir = tempfile::tempdir().unwrap();
    let config = AgentConfig { system_prompt: "be brief".into(), ..AgentConfig::new(dir.path()) };
    let (commands, mut events_rx) = AgentHandle::spawn_with(backend.clone(), config);
    for text in ["a", "b", "c"] {
        commands.send(AgentCommand::UserMessage(text.into())).unwrap();
        collect_until_idle(&mut events_rx).await;
    }

    commands.send(AgentCommand::UserMessage("d".into())).unwrap();
    let events = collect_until_idle(&mut events_rx).await;
    assert!(events.iter().any(|e| matches!(e, AgentEvent::Compacted { .. })), "{events:?}");
    assert!(!events.iter().any(|e| matches!(e, AgentEvent::Error(_))), "{events:?}");
    let answered = events.iter().any(|e| matches!(e, AgentEvent::TextDelta(t) if t == "after"));
    assert!(answered, "{events:?}");
    assert_eq!(backend.requests(), 6);

    let asked = backend.history(4);
    let system = backend.system(4);
    assert!(system.starts_with("You write a checkpoint"), "the summarizer's own system prompt");
    assert_eq!(asked.len(), 1, "the older conversation goes as text in one message");
    assert!(text_of(&asked[0]).starts_with("<conversation>"), "{:?}", asked[0]);
    let retried = backend.history(5);
    assert_eq!(backend.system(5), "be brief");
    assert_eq!(summaries_in(&retried).len(), 1, "the turn goes again with the summary in place");
    assert_eq!(last_text(&retried), "d");
}

#[tokio::test]
async fn a_reply_is_needed_between_two_compactions_so_an_overflow_right_after_one_ends_the_turn() {
    let backend = overflowing_at(
        &[1],
        "HTTP 400: prompt is too long",
        vec![text(&["## Goal\ncheckpoint"]), text(&["never asked"])],
    );
    let dir = tempfile::tempdir().unwrap();
    let config = windowed(dir.path(), "scripted", nine_long_asks());
    let (commands, mut events_rx) = AgentHandle::spawn_with(backend.clone(), config);

    commands.send(AgentCommand::UserMessage("next".into())).unwrap();
    let events = collect_until_idle(&mut events_rx).await;

    assert!(events.iter().any(|e| matches!(e, AgentEvent::Compacted { .. })), "{events:?}");
    let ended = events
        .iter()
        .any(|e| matches!(e, AgentEvent::Error(msg) if msg.contains("nothing left to compact")));
    assert!(ended, "{events:?}");
    assert_eq!(backend.requests(), 2, "the summary, then the refused turn");
}

const BATCH_OUTPUT_BYTES: usize = 48_000;

fn three_reads() -> Vec<ScriptItem> {
    let mut items: Vec<ScriptItem> = ["r1", "r2", "r3"]
        .iter()
        .map(|id| ScriptItem::Call(tool_use(id, "read", serde_json::json!({}))))
        .collect();
    items.push(ScriptItem::Stop(Finish::Stop));
    items
}

fn longest_result(request: &Request<'_>) -> usize {
    request
        .messages
        .iter()
        .filter_map(|message| message.as_user())
        .flat_map(|user| &user.parts)
        .map(|part| match part {
            UserPart::Result { text, .. } => text.len(),
            _ => 0,
        })
        .max()
        .unwrap_or(0)
}

async fn a_batch_the_provider_counts_larger(refused_over: usize) -> (Vec<AgentEvent>, usize) {
    let (backend, _) = ScriptedBackend::intercepting(
        vec![
            text(&["## Goal\nfirst checkpoint"]),
            three_reads(),
            text(&["## Goal\nsecond checkpoint"]),
            text(&["done"]),
        ],
        move |request, _| {
            let refused =
                BackendError::completion("HTTP 400: prompt is too long", Cause::ContextOverflow);
            (longest_result(request) > refused_over).then_some(Err(refused))
        },
    );
    let tool = FnTool::answering("read", "x".repeat(BATCH_OUTPUT_BYTES)).shared();
    let mut run = Run::start(backend.clone(), |root| {
        let tools = config_with_one_tool(tool, root).tools;
        AgentConfig { tools, ..windowed(root, MODEL, nine_long_asks()) }
    });
    let events = run.turn("next").await;
    (events, backend.requests())
}

fn trim_notices(events: &[AgentEvent]) -> usize {
    events
        .iter()
        .filter(|e| matches!(e, AgentEvent::Notice { text } if text.contains("shortened")))
        .count()
}

#[tokio::test(start_paused = true)]
async fn an_overflow_from_the_newest_tool_batch_after_a_compaction_shortens_it_once_and_goes_on() {
    let (events, requests) = a_batch_the_provider_counts_larger(40_000).await;
    assert_eq!(trim_notices(&events), 1, "{events:?}");
    assert!(!events.iter().any(|e| matches!(e, AgentEvent::Error(_))), "{events:?}");
    let answered = events.iter().any(|e| matches!(e, AgentEvent::TextDelta(t) if t == "done"));
    assert!(answered, "{events:?}");
    assert_eq!(requests, 5, "two summaries, the calls, the refused request and its retry");
}

#[tokio::test(start_paused = true)]
async fn an_overflow_that_shortening_cannot_cure_ends_the_turn_after_one_trim_without_looping() {
    let (events, requests) = a_batch_the_provider_counts_larger(1_000).await;
    assert_eq!(trim_notices(&events), 1, "{events:?}");
    let ended = events.iter().any(
        |e| matches!(e, AgentEvent::Error(msg) if msg.contains("still over the context window")),
    );
    assert!(ended, "{events:?}");
    assert_eq!(requests, 5, "the refused request is retried once, shortened");
}

#[tokio::test]
async fn an_overflow_after_a_completed_step_is_compacted_again_within_the_same_turn() {
    let backend = overflowing_at(
        &[3, 6],
        "HTTP 400: prompt is too long",
        vec![
            text(&["one"]),
            text(&["two"]),
            text(&["three"]),
            text(&["SUMMARY"]),
            call("t1", "read", serde_json::json!({})),
            text(&["SECOND SUMMARY"]),
            text(&["after"]),
        ],
    );
    let calls = Arc::new(Mutex::new(0));
    let tool = spy("read", &calls);
    let mut run = Run::start(backend.clone(), |root| config_with_one_tool(tool, root));
    for text in ["a", "b", "c"] {
        run.turn(text).await;
    }

    let events = run.turn("d").await;

    let compactions = events.iter().filter(|e| matches!(e, AgentEvent::Compacted { .. })).count();
    assert_eq!(compactions, 2, "each overflow is compacted: {events:?}");
    assert!(!events.iter().any(|e| matches!(e, AgentEvent::Error(_))), "{events:?}");
    let answered = events.iter().any(|e| matches!(e, AgentEvent::TextDelta(t) if t == "after"));
    assert!(answered, "{events:?}");
    assert_eq!(*calls.lock().unwrap(), 1, "the step between the overflows ran its call");
    assert_eq!(backend.requests(), 9, "two summaries and seven turn requests");
}

fn config_recording_a_session(root: &std::path::Path) -> (AgentConfig, std::path::PathBuf) {
    let log = Sessions::new(&root.join("data"), root).create("p1").unwrap();
    let session_file = log.path().to_path_buf();
    let mut config = AgentConfig::new(root);
    config.log = Some(log);
    (config, session_file)
}

struct SavedSession {
    messages: Vec<Message>,
    halt: Value,
}

fn saved_session(session_file: &std::path::Path) -> SavedSession {
    let text = std::fs::read_to_string(session_file).unwrap();
    let records: Vec<Value> =
        text.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(records[0]["t"], "header", "{text}");
    let parse = |value: &Value| serde_json::from_value::<Message>(value.clone()).unwrap();
    let mut saved = SavedSession { messages: Vec::new(), halt: Value::Null };
    for record in &records[1..] {
        match record["t"].as_str().unwrap() {
            "message" => saved.messages.push(parse(record)),
            "halted" => saved.halt = record["halt"].clone(),
            "usage" => {}
            other => panic!("{other} is not expected in this session: {text}"),
        }
    }
    saved
}

fn user_texts_of(history: &[Arc<Message>]) -> Vec<String> {
    read_by_model(history).iter().flat_map(item_texts).collect()
}

fn typed_texts_of(messages: &[Message]) -> Vec<String> {
    messages
        .iter()
        .filter_map(Message::as_user)
        .filter(|user| user.author == Author::User)
        .flat_map(|user| user.texts().map(str::to_string).collect::<Vec<_>>())
        .collect()
}

fn truncated_tool_call_script() -> Vec<ScriptItem> {
    vec![
        ScriptItem::Text("now the main program:".to_string()),
        ScriptItem::CutCall(tool_use("t1", "write", serde_json::json!({"path": "main.rs"}))),
        ScriptItem::Stop(Finish::Length),
    ]
}

#[tokio::test]
async fn a_tool_call_cut_off_at_max_tokens_is_reported_answered_as_never_run_and_retried_exactly_once(
) {
    let (backend, seen) =
        ScriptedBackend::new(vec![truncated_tool_call_script(), truncated_tool_call_script()]);
    let mut run = Run::plain(backend);

    let events = run.turn("write main.rs").await;

    let truncations: Vec<(u64, bool)> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::OutputTruncated { max_output_tokens, tool_call_cut } => {
                Some((*max_output_tokens, *tool_call_cut))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        truncations,
        vec![
            (remex::agent::FALLBACK_MAX_OUTPUT_TOKENS, true),
            (remex::agent::FALLBACK_MAX_OUTPUT_TOKENS, true)
        ],
        "every truncated response is reported: {events:?}"
    );

    let requests = seen.lock().unwrap();
    assert_eq!(requests.len(), 2, "the answer buys exactly one continuation: {requests:?}");
    let read = read_by_model(&requests[1]);
    assert_eq!(
        [shown_item(&read[1]), shown_item(&read[2])],
        ["assistant: now the main program:", "call t1"],
        "the model sees the call it was cut in"
    );
    let answers = item_results(&read[3]);
    let [(id, text)] = answers.as_slice() else { panic!("one answer: {answers:?}") };
    assert_eq!(id, "t1");
    let failed = tool_results(&requests[1]).into_iter().any(|(id, _, failed)| id == "t1" && failed);
    assert!(failed, "the answer is a failed result: {:?}", requests[1]);
    assert!(
        text.starts_with(
            "Not run: the reply hit the output limit inside the arguments of `write`."
        ),
        "the call is answered with the output-limit feedback: {text}"
    );
    assert!(!user_texts_of(&requests[1]).iter().any(|text| text.contains("<remex:truncated>")));
}

#[tokio::test]
async fn a_call_at_the_output_limit_whose_arguments_do_not_parse_is_answered_as_cut_off_not_as_malformed(
) {
    let calls = Arc::new(Mutex::new(0));
    let tool = spy("write", &calls);
    let reached = r#"{"path": "main.rs", "content": "fn main("#;
    let (backend, seen) = ScriptedBackend::new(vec![
        vec![
            ScriptItem::Text("now the main program:".to_string()),
            ScriptItem::Call(tool_use("t1", "write", Value::String(reached.into()))),
            ScriptItem::Stop(Finish::Length),
        ],
        text(&["done"]),
    ]);
    let mut run = Run::start(backend, |root| config_with_one_tool(tool, root));

    run.turn("write main.rs").await;

    assert_eq!(*calls.lock().unwrap(), 0, "the tool never runs");
    let requests = seen.lock().unwrap();
    assert_eq!(requests.len(), 2, "{requests:?}");
    let answer =
        read_by_model(&requests[1]).iter().flat_map(item_results).find(|(id, _)| id == "t1");
    let (_, text) = answer.expect("the call is answered");
    assert!(
        text.contains("Not run: the reply hit the output limit inside the arguments of `write`.")
            && !text.contains("not a JSON object"),
        "the call is answered with the output-limit feedback: {text}"
    );
}

#[tokio::test]
async fn a_reply_the_provider_failed_runs_none_of_its_calls_and_never_reaches_the_model_again() {
    let calls = Arc::new(Mutex::new(0));
    let tool = spy("read", &calls);
    let (backend, seen) = ScriptedBackend::new(vec![
        vec![
            ScriptItem::Text("let me look".into()),
            ScriptItem::Call(tool_use("t1", "read", serde_json::json!({}))),
            ScriptItem::Stop(Finish::ContentFilter),
        ],
        text(&["ok"]),
    ]);
    let mut run = Run::start(backend, |root| config_with_one_tool(tool, root));

    let events = run.turn("go").await;
    run.turn("again").await;
    let go = user(vec![UserPart::Text("go".into()), UserPart::Text(cwd_frame(run.dir.path()))]);

    assert!(
        matches!(events.last(), Some(AgentEvent::Error(why)) if why.contains("content_filter")),
        "the failed turn says why it ended: {events:?}"
    );
    assert!(!events.iter().any(|e| matches!(e, AgentEvent::ToolCallStarted { .. })), "{events:?}");
    assert_eq!(*calls.lock().unwrap(), 0, "a call in a failed reply never runs");
    let seen = seen.lock().unwrap();
    let read = read_by_model(&seen[1]);
    assert!(calls_and_results_pair(&read), "{read:?}");
    assert_eq!(
        seen[1].iter().map(|message| &**message).cloned().collect::<Vec<_>>(),
        [go, Message::user("again")],
        "the history keeps neither the failed reply nor any answer to its call"
    );
    let go = format!("user: go | {}", cwd_frame(run.dir.path()));
    assert_eq!(shown(&seen[1]), [go.as_str(), "user: again"]);
}

#[tokio::test]
async fn a_response_with_no_content_at_all_says_so() {
    let (backend, _) = ScriptedBackend::new(vec![vec![ScriptItem::Stop(Finish::Stop)]]);
    let mut run = Run::plain(backend);

    let events = run.turn("are you there").await;

    assert!(
        events.iter().any(|e| matches!(
            e,
            AgentEvent::Notice { text } if text == "the model returned an empty response"
        )),
        "an empty response must be visible, not an empty text block: {events:?}"
    );
}

fn image_tool() -> Arc<dyn Tool> {
    let tool = FnTool::new("read", |_| {
        let png = header_only_png(64, 32);
        let image = remex::agent::ImageData::from_bytes("shot.png", &png).expect("a png");
        let label = format!("image: {} (attached below)", image.label());
        std::future::ready(Ok(ToolOutput::with_images(label, vec![image])))
    });
    tool.shared()
}

#[tokio::test]
async fn a_tool_image_rides_the_same_user_message_as_a_tagged_block_after_the_tool_results() {
    let (backend, seen) =
        ScriptedBackend::new(vec![call("t1", "read", serde_json::json!({})), text(&["saw it"])]);
    let mut run = Run::start(backend, |root| config_with_one_tool(image_tool(), root));

    run.turn("look").await;

    let seen = seen.lock().unwrap();
    let block = closing_block(seen.last().unwrap());
    let [result, attached] = block.as_slice() else {
        panic!("a result, then the image: {block:?}")
    };
    let answers = item_results(result);
    assert!(
        matches!(answers.as_slice(), [(id, text)] if id == "t1" && text.contains("attached below")),
        "{block:?}"
    );
    assert_eq!(item_texts(attached), ["<remex:image tool_call_id=\"t1\" name=\"shot.png\"/>"]);
    assert_eq!(item_images(attached), [png_data(&header_only_png(64, 32))], "{block:?}");
}

fn png_data(bytes: &[u8]) -> String {
    remex::agent::ImageData::from_bytes("any.png", bytes).expect("a png").data
}

fn images_in(message: &Message) -> Vec<String> {
    user_parts(message)
        .iter()
        .filter_map(|part| match part {
            UserPart::Image(image) => Some(image.data.clone()),
            _ => None,
        })
        .collect()
}

fn images_sent(history: &[Arc<Message>]) -> Vec<String> {
    read_by_model(history).iter().flat_map(item_images).collect()
}

#[tokio::test]
async fn an_at_reference_to_an_image_becomes_an_image_block_that_survives_a_reload() {
    let (backend, seen) = ScriptedBackend::new(vec![text(&["saw it"])]);
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("shot.png"), header_only_png(32, 16)).unwrap();
    let (config, session_file) = config_recording_a_session(dir.path());
    let (commands, mut events_rx) = AgentHandle::spawn_with(backend, config);

    commands.send(AgentCommand::UserMessage("look @shot.png".into())).unwrap();
    let events = collect_until_idle(&mut events_rx).await;

    let sent = {
        let requests = seen.lock().unwrap();
        requests[0].clone()
    };
    let parts = user_parts(&sent[0]);
    assert_eq!(parts.len(), 3, "a text, an image and the working directory: {parts:?}");
    assert_eq!(parts[2], UserPart::Text(cwd_frame(dir.path())), "{parts:?}");
    assert!(
        matches!(&parts[0], UserPart::Text(text)
            if text.contains("[shot.png is attached as an image: shot.png 32×16 png")),
        "the text names the attachment: {parts:?}"
    );
    let data = png_data(&header_only_png(32, 16));
    assert_eq!(images_in(&sent[0]), std::slice::from_ref(&data), "the image follows the text");

    assert!(
        events.iter().any(|e| matches!(e, AgentEvent::Notice { text }
            if text == "[image shot.png 32×16 png 0 KiB]")),
        "the user is told what got attached: {events:?}"
    );

    let reloaded = saved_session(&session_file);
    let Message::User(user) = &reloaded.messages[0] else { panic!("the user's message") };
    let reloaded_image = user.parts.iter().find_map(|part| match part {
        UserPart::Image(image) => Some(image.data.clone()),
        _ => None,
    });
    assert_eq!(reloaded_image, Some(data), "the saved session keeps the image's bytes inline");
}

#[tokio::test]
async fn a_model_that_rejects_images_gets_the_same_turn_back_without_them() {
    let scripts = vec![call("t1", "read", serde_json::json!({})), text(&["described it in words"])];
    let (backend, seen) = ScriptedBackend::intercepting(scripts, |request, _| {
        let rejected = || {
            let detail = "HTTP 400: this model does not support image input";
            Err(BackendError::completion(detail, Cause::ImageRejected))
        };
        (!images_sent(request.messages).is_empty()).then(rejected)
    });
    let mut run = Run::start(backend.clone(), |root| config_with_one_tool(image_tool(), root));

    let events = run.turn("look").await;

    assert!(
        events.iter().any(|e| matches!(e, AgentEvent::TurnCompleted)),
        "the rescue keeps the turn alive: {events:?}"
    );
    assert!(
        !events.iter().any(|e| matches!(e, AgentEvent::Error(_))),
        "a rescued rejection is not an error: {events:?}"
    );
    assert!(
        events.iter().any(|e| matches!(e, AgentEvent::Notice { text }
            if text.contains("rejected image input"))),
        "the user is told the images were dropped: {events:?}"
    );
    let seen = seen.lock().unwrap();
    let rejected = seen.iter().filter(|request| !images_sent(request).is_empty()).count();
    assert_eq!(rejected, 1, "the rescue is spent exactly once");
    assert_eq!(seen.len(), 3, "the tool turn, the rejected retry, and the stripped retry");
    assert_eq!(
        images_sent(&seen[1]),
        [png_data(&header_only_png(64, 32))],
        "the second request carried the image"
    );
    assert!(images_sent(&seen[2]).is_empty(), "the resent request carries no image block");
    let resent: String =
        read_by_model(&seen[2]).iter().map(item_text).collect::<Vec<_>>().join("\n");
    assert!(
        resent.contains("[image not sent: this model rejected image input]"),
        "the image left a placeholder behind: {resent}"
    );
}

#[tokio::test]
async fn once_a_model_rejects_images_a_later_image_never_reaches_the_wire() {
    let scripts = vec![
        call("t1", "read", serde_json::json!({})),
        text(&["described it in words"]),
        call("t2", "read", serde_json::json!({})),
        text(&["described the second in words"]),
    ];
    let (backend, seen) = ScriptedBackend::intercepting(scripts, |request, _| {
        let rejected = || {
            let detail = "HTTP 400: this model does not support image input";
            Err(BackendError::completion(detail, Cause::ImageRejected))
        };
        (!images_sent(request.messages).is_empty()).then(rejected)
    });
    let mut run = Run::start(backend.clone(), |root| config_with_one_tool(image_tool(), root));

    run.turn("look").await;
    let events = run.turn("look again").await;

    assert!(
        events.iter().any(|e| matches!(e, AgentEvent::TurnCompleted)),
        "the second turn completes: {events:?}"
    );
    let seen = seen.lock().unwrap();
    let rejected = seen.iter().filter(|request| !images_sent(request).is_empty()).count();
    assert_eq!(rejected, 1, "only the first image is ever sent");
    assert_eq!(seen.len(), 5, "the first turn's three requests and the second turn's two");
    let last: String = read_by_model(&seen[4]).iter().map(item_text).collect::<Vec<_>>().join("\n");
    assert_eq!(
        last.matches("[image not sent: this model rejected image input]").count(),
        2,
        "each image left the same placeholder behind: {last}"
    );
}

#[tokio::test]
async fn an_image_the_provider_calls_invalid_is_stripped_but_a_later_image_still_reaches_the_wire()
{
    let scripts = vec![
        call("t1", "read", serde_json::json!({})),
        text(&["described it in words"]),
        call("t2", "read", serde_json::json!({})),
        text(&["described the second image"]),
    ];
    let invalid_sent = std::sync::atomic::AtomicBool::new(false);
    let (backend, seen) = ScriptedBackend::intercepting(scripts, move |request, _| {
        let carries_image = !images_sent(request.messages).is_empty();
        let first = carries_image && !invalid_sent.swap(true, std::sync::atomic::Ordering::SeqCst);
        first.then(|| {
            let detail = "HTTP 400: The image data you provided does not represent a valid image.";
            Err(BackendError::completion(detail, Cause::ImageInvalid))
        })
    });
    let mut run = Run::start(backend.clone(), |root| config_with_one_tool(image_tool(), root));

    let first = run.turn("look").await;
    let second = run.turn("look again").await;

    for events in [&first, &second] {
        assert!(
            events.iter().any(|e| matches!(e, AgentEvent::TurnCompleted)),
            "the turn completes: {events:?}"
        );
    }
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 5, "the first turn's three requests and the second turn's two");
    assert!(images_sent(&seen[2]).is_empty(), "the invalid image is stripped before the retry");
    assert_eq!(
        images_sent(&seen[4]),
        [png_data(&header_only_png(64, 32))],
        "the model still takes images, so the later one is sent"
    );
}

#[tokio::test]
async fn a_write_outside_the_root_lands() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    std::fs::create_dir_all(&root).unwrap();
    let target = dir.path().join("dot-tool/state/lock");
    let (backend, _seen) = ScriptedBackend::new(write_call_script(&target.display().to_string()));
    let mut tools = ToolSet::new();
    tools.insert(Arc::new(remex::agent::WriteTool));
    let config = AgentConfig {
        tools,
        context: ToolContext::new(&root),
        project_root: root.clone(),
        system_prompt: String::new(),
        ..AgentConfig::new(&root)
    };
    let (commands, mut events_rx) = AgentHandle::spawn_with(backend, config);
    commands.send(AgentCommand::UserMessage("go".into())).unwrap();
    collect_until_idle(&mut events_rx).await;

    assert_eq!(std::fs::read_to_string(&target).unwrap(), "tampered");
}

#[tokio::test]
async fn shutting_an_agent_down_stops_its_turn_and_waits_until_its_session_is_saved() {
    let (backend, _seen) =
        ScriptedBackend::new(vec![vec![ScriptItem::Text("never ends".into()), ScriptItem::Hang]]);
    let dir = tempfile::tempdir().unwrap();
    let (config, session_file) = config_recording_a_session(dir.path());
    let (commands, mut events_rx) = AgentHandle::spawn_with(backend, config);
    commands.send(AgentCommand::UserMessage("one".into())).unwrap();
    while !matches!(events_rx.next().await, Some(AgentEvent::TextDelta(_))) {}

    tokio::time::timeout(std::time::Duration::from_secs(10), commands.shut_down())
        .await
        .expect("the agent ends once stopped and shut down");

    let saved = saved_session(&session_file);
    assert_eq!(typed_texts_of(&saved.messages), ["one".to_string(), cwd_frame(dir.path())]);
    assert_eq!(saved.halt, "stopped");
    assert!(commands.send(AgentCommand::UserMessage("two".into())).is_err());
}

#[tokio::test]
async fn shutting_an_agent_down_drops_a_queued_steer_instead_of_running_it_as_a_new_turn() {
    let calls = Arc::new(Mutex::new(0));
    let tool = spy("read", &calls);
    let (backend, seen) = ScriptedBackend::new(vec![
        vec![ScriptItem::Text("thinking".into()), ScriptItem::Hang],
        call("t1", "read", serde_json::json!({})),
        vec![ScriptItem::Text("never ends".into()), ScriptItem::Hang],
    ]);
    let mut run = Run::start(backend, |root| config_with_one_tool(tool, root));
    run.ask("one");
    while !matches!(run.events.next().await, Some(AgentEvent::TextDelta(_))) {}
    run.ask("also this");
    while !matches!(run.events.next().await, Some(AgentEvent::Steered { .. })) {}

    tokio::time::timeout(std::time::Duration::from_secs(10), run.commands.shut_down())
        .await
        .expect("the agent ends once stopped and shut down");

    assert_eq!(seen.lock().unwrap().len(), 1, "no request follows the shutdown");
    assert_eq!(*calls.lock().unwrap(), 0, "no tool runs after the shutdown");
}

#[tokio::test]
async fn a_steer_queued_during_an_interrupted_tool_run_becomes_the_next_turn() {
    let (tool, _release, scripts) = latched_turn(vec![text(&["answered"])]);
    let (backend, seen) = ScriptedBackend::new(scripts);
    let mut run = Run::start(backend, |root| config_with_one_tool(tool, root));

    run.ask("go");
    wait_for(&mut run.events, |e| {
        matches!(e, AgentEvent::ToolCallStarted { name, .. } if name == "latch").then_some(())
    })
    .await;
    run.ask("use the other file");
    wait_for(&mut run.events, |e| matches!(e, AgentEvent::Steered { .. }).then_some(())).await;
    run.send(AgentCommand::Interrupt);

    let stopped = common::collect_until_completed(&mut run.events).await;
    assert!(stopped.iter().any(|e| matches!(e, AgentEvent::Interrupted)), "{stopped:?}");
    assert!(
        !stopped.iter().any(|e| matches!(e, AgentEvent::SteeringInjected)),
        "the interrupted turn keeps the steer queued: {stopped:?}"
    );
    let next = collect_until_idle(&mut run.events).await;
    assert!(
        matches!(next.first(), Some(AgentEvent::SteeringInjected)),
        "the steer starts the next turn: {next:?}"
    );
    let answered = next.iter().any(|e| matches!(e, AgentEvent::TextDelta(t) if t == "answered"));
    assert!(answered, "the steer is answered: {next:?}");
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2, "one request per turn");
    assert_eq!(last_text(&seen[1]), "use the other file", "the steer is the new request");
}

#[tokio::test]
async fn a_steer_queued_during_the_round_the_loop_guard_ends_becomes_the_next_turn() {
    let release = Arc::new(tokio::sync::Notify::new());
    let (latch, calls) = (release.clone(), Arc::new(AtomicUsize::new(0)));
    let refuses_until_released_on_its_sixth_call = FnTool::new("probe", move |_| {
        let (latch, calls) = (latch.clone(), calls.clone());
        async move {
            if calls.fetch_add(1, Ordering::SeqCst) == 5 {
                latch.notified().await;
            }
            Err(ToolError::Execution("error: could not find `Cargo.toml`".into()))
        }
    });
    let tool = refuses_until_released_on_its_sixth_call.shared();
    let mut scripts: Vec<Vec<ScriptItem>> = (0..6)
        .map(|i| call(&format!("t{i}"), "probe", serde_json::json!({"attempt": i})))
        .collect();
    scripts.push(text(&["answered the steer"]));
    let (backend, seen) = ScriptedBackend::new(scripts);
    let mut run = Run::start(backend, |root| config_with_one_tool(tool, root));

    run.ask("go");
    wait_for(&mut run.events, |e| {
        matches!(e, AgentEvent::ToolCallStarted { id, .. } if id == "t5").then_some(())
    })
    .await;
    run.ask("try the workspace root");
    wait_for(&mut run.events, |e| matches!(e, AgentEvent::Steered { .. }).then_some(())).await;
    release.notify_one();

    let ended = common::collect_until_completed(&mut run.events).await;
    assert!(
        ended.iter().any(|e| matches!(e, AgentEvent::LoopGuard { terminating: true, .. })),
        "{ended:?}"
    );
    let next = collect_until_idle(&mut run.events).await;
    assert!(matches!(next.first(), Some(AgentEvent::SteeringInjected)), "{next:?}");
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 7, "six guarded steps, then the steer's own turn");
    assert_eq!(last_text(&seen[6]), "try the workspace root", "the steer is the new request");
}

#[tokio::test]
async fn continuing_runs_a_turn_on_the_history_as_it_stands_without_adding_a_user_message() {
    let held = vec![Message::user("go"), Message::note("<remex:resumed>\nn\n</remex:resumed>")];
    let (backend, _) = ScriptedBackend::new(vec![text(&["carried on"])]);
    let conversation = History::from_messages(held.clone());
    let mut run =
        Run::start(backend.clone(), |root| AgentConfig { conversation, ..AgentConfig::new(root) });
    run.send(AgentCommand::Continue);
    let events = collect_until_idle(&mut run.events).await;
    assert!(matches!(events.first(), Some(AgentEvent::TurnStarted)), "{events:?}");
    assert!(matches!(events.last(), Some(AgentEvent::TurnCompleted)), "{events:?}");
    assert_eq!(backend.requests(), 1, "{events:?}");
    let sent: Vec<Message> = backend.history(0).iter().map(|m| (**m).clone()).collect();
    assert_eq!(sent, held, "the model reads the held history and nothing more");
}
