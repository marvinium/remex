mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use common::{
    call, collect_until_completed, config_with_tools, echo_tool, latch_tool, run_turn, text, Run,
};
use remex::agent::{
    AgentCommand, AgentConfig, AgentEvent, AgentHandle, Author, BackendError, BackendStream,
    CompletionBackend, Finish, History, Message, Reply, Request, ScriptItem, Sessions, Tool,
    ToolDefinition, ToolUse, UserMessage, UserPart,
};

#[derive(Debug, Clone, PartialEq, Eq)]
struct Prefix {
    system: String,
    tools: Vec<ToolDefinition>,
    cache_key: Option<String>,
}

type Captured = Arc<Mutex<Vec<Prefix>>>;

struct Recorder {
    captured: Captured,
    histories: Arc<Mutex<Vec<Vec<Arc<Message>>>>>,
    forbids_tool_calls: Arc<Mutex<Vec<bool>>>,
    scripts: Mutex<std::collections::VecDeque<Vec<ScriptItem>>>,
}

struct RecordingBackend {
    recorder: Arc<Recorder>,
    cache_key: Option<String>,
    forbids_tool_calls: bool,
}

impl RecordingBackend {
    fn new(scripts: Vec<Vec<ScriptItem>>) -> (Arc<Self>, Captured) {
        let backend = Self::recording(scripts);
        let captured = backend.recorder.captured.clone();
        (backend, captured)
    }

    #[allow(clippy::type_complexity)]
    fn recording_history(
        scripts: Vec<Vec<ScriptItem>>,
    ) -> (Arc<Self>, Captured, Arc<Mutex<Vec<Vec<Arc<Message>>>>>) {
        let backend = Self::recording(scripts);
        let captured = backend.recorder.captured.clone();
        let histories = backend.recorder.histories.clone();
        (backend, captured, histories)
    }

    fn recording(scripts: Vec<Vec<ScriptItem>>) -> Arc<Self> {
        Arc::new(Self {
            recorder: Arc::new(Recorder {
                captured: Arc::new(Mutex::new(Vec::new())),
                histories: Arc::new(Mutex::new(Vec::new())),
                forbids_tool_calls: Arc::new(Mutex::new(Vec::new())),
                scripts: Mutex::new(scripts.into()),
            }),
            cache_key: None,
            forbids_tool_calls: false,
        })
    }

    fn derived(
        &self,
        cache_key: Option<String>,
        forbids_tool_calls: bool,
    ) -> Arc<dyn CompletionBackend> {
        Arc::new(Self { recorder: self.recorder.clone(), cache_key, forbids_tool_calls })
    }
}

#[async_trait]
impl CompletionBackend for RecordingBackend {
    async fn stream(&self, request: Request<'_>) -> Result<BackendStream, BackendError> {
        let recorder = &self.recorder;
        recorder.captured.lock().unwrap().push(Prefix {
            system: request.system.to_string(),
            tools: request.tools.to_vec(),
            cache_key: self.cache_key.clone(),
        });
        recorder.histories.lock().unwrap().push(request.messages.to_vec());
        recorder.forbids_tool_calls.lock().unwrap().push(self.forbids_tool_calls);
        let script = recorder.scripts.lock().unwrap().pop_front().unwrap_or_default();
        Ok(BackendStream::script(script))
    }

    fn model_name(&self) -> &str {
        "recording"
    }

    fn with_cache_key(&self, key: &str) -> Option<Arc<dyn CompletionBackend>> {
        Some(self.derived(Some(key.to_string()), self.forbids_tool_calls))
    }

    fn without_tool_calls(&self) -> Option<Arc<dyn CompletionBackend>> {
        Some(self.derived(self.cache_key.clone(), true))
    }
}

const PARENT_SYSTEM: &str = "parent system prompt";

fn config(tools_list: Vec<Arc<dyn Tool>>, root: &std::path::Path) -> AgentConfig {
    AgentConfig { system_prompt: PARENT_SYSTEM.to_string(), ..config_with_tools(tools_list, root) }
}

fn describe_prefix_drift(prev: &Prefix, next: &Prefix) -> String {
    let mut notes = Vec::new();

    if prev.system != next.system {
        let offset = prev
            .system
            .as_bytes()
            .iter()
            .zip(next.system.as_bytes())
            .position(|(a, b)| a != b)
            .unwrap_or_else(|| prev.system.len().min(next.system.len()));
        let window = |s: &str| {
            let end = (offset + 40).min(s.len());
            s.get(offset..end).unwrap_or("<end>").to_string()
        };
        notes.push(format!(
            "system prompt diverges at byte {offset}: was {:?}, now {:?}",
            window(&prev.system),
            window(&next.system)
        ));
    }

    let names = |p: &Prefix| p.tools.iter().map(|t| t.name.clone()).collect::<Vec<_>>();
    let (before, after) = (names(prev), names(next));
    if before != after {
        notes.push(format!("tool list changed: {before:?} -> {after:?}"));
    }
    for tool in &next.tools {
        if let Some(old) = prev.tools.iter().find(|t| t.name == tool.name) {
            if old.description != tool.description {
                notes.push(format!("tool `{}` description changed", tool.name));
            }
            if old.parameters != tool.parameters {
                notes.push(format!("tool `{}` parameter schema changed", tool.name));
            }
        }
    }

    if prev.cache_key != next.cache_key {
        notes.push(format!(
            "prompt cache key changed: {:?} -> {:?}",
            prev.cache_key, next.cache_key
        ));
    }

    if notes.is_empty() {
        notes.push("prefixes differ in a way this diff did not classify".to_string());
    }
    notes.join("; ")
}

fn assert_prefix_stable(label: &str, prefixes: &[Prefix]) {
    assert!(
        prefixes.len() >= 2,
        "{label}: need at least 2 requests to compare, got {}",
        prefixes.len()
    );
    let first = &prefixes[0];
    assert!(first.cache_key.is_some(), "{label}: the conversation sends no prompt cache key");

    for (i, prefix) in prefixes.iter().enumerate().skip(1) {
        assert!(
            prefix == first,
            "{label}: request #{i} broke prefix byte-stability — {}",
            describe_prefix_drift(first, prefix)
        );
    }
}

fn parent_conversation_requests(captured: &Captured) -> Vec<Prefix> {
    captured
        .lock()
        .unwrap()
        .iter()
        .filter(|p| p.system == PARENT_SYSTEM && !p.tools.is_empty())
        .cloned()
        .collect()
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "the test reads the panic message of the assertion it checks"
)]
fn drift_is_detected_and_named() {
    fn tool(name: &str, description: &str, parameters: serde_json::Value) -> ToolDefinition {
        ToolDefinition { name: name.to_string(), description: description.to_string(), parameters }
    }
    let base = Prefix {
        system: "you are Remex\nrules follow".to_string(),
        tools: vec![tool("echo", "echo something back", serde_json::json!({"type": "object"}))],
        cache_key: Some("session-a".to_string()),
    };
    let message = |drifted: Prefix| {
        let panic = std::panic::catch_unwind(|| {
            assert_prefix_stable("negative control", &[base.clone(), drifted])
        })
        .expect_err("drift must fail the assertion");
        panic.downcast_ref::<String>().cloned().expect("assertion messages are formatted Strings")
    };

    let with_timestamp =
        Prefix { system: "you are Remex\nnow: 12:04:31\nrules follow".into(), ..base.clone() };
    let msg = message(with_timestamp);
    assert!(msg.contains("system"), "should name the system prompt: {msg}");
    assert!(msg.contains("diverges at byte 14"), "should locate the divergence: {msg}");

    let mut extra_tool = base.clone();
    extra_tool.tools.push(tool("shell", "run a command", serde_json::json!({"type": "object"})));
    let msg = message(extra_tool);
    assert!(msg.contains("tool list changed"), "should name the tool list: {msg}");
    assert!(msg.contains("shell"), "should name the added tool: {msg}");

    let mut reschemaed = base.clone();
    reschemaed.tools[0].parameters = serde_json::json!({"type": "object", "properties": {"n": {}}});
    let msg = message(reschemaed);
    assert!(
        msg.contains("tool `echo` parameter schema changed"),
        "should name the tool and the field: {msg}"
    );

    let rekeyed = Prefix { cache_key: Some("session-b".into()), ..base.clone() };
    let msg = message(rekeyed);
    assert!(msg.contains("prompt cache key changed"), "should name the cache key: {msg}");

    let mut redescribed = base.clone();
    redescribed.tools[0].description = "echo something back (timeout 120s)".into();
    let msg = message(redescribed);
    assert!(
        msg.contains("tool `echo` description changed"),
        "should name the tool and the field: {msg}"
    );
}

#[tokio::test]
async fn prefix_holds_across_plain_turns() {
    let (backend, captured) =
        RecordingBackend::new(vec![text(&["one"]), text(&["two"]), text(&["three"])]);
    let mut run = Run::start(backend, |root| config(vec![echo_tool()], root));

    run.turn("first").await;
    run.turn("second").await;
    run.turn("third").await;

    let prefixes = parent_conversation_requests(&captured);
    assert_eq!(prefixes.len(), 3, "one request per turn");
    assert_prefix_stable("plain turns", &prefixes);
}

#[tokio::test]
async fn the_whole_builtin_tool_set_is_byte_stable_within_a_session() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, captured) = RecordingBackend::new(vec![text(&["one"]), text(&["two"])]);
    let mut cfg = config(vec![], dir.path());
    cfg.tools = remex::agent::builtin_tools();
    let (commands, mut events) = AgentHandle::spawn_with(backend, cfg);

    run_turn(&commands, &mut events, "first").await;
    run_turn(&commands, &mut events, "second").await;

    let prefixes = parent_conversation_requests(&captured);
    assert_eq!(prefixes.len(), 2);
    let names: Vec<&String> = prefixes[0].tools.iter().map(|t| &t.name).collect();
    assert!(
        names.iter().any(|n| *n == remex::agent::SHELL_TOOL_NAME),
        "the shell tool is a fixed builtin: {names:?}"
    );
    assert_prefix_stable("the builtin tool set", &prefixes);
}

#[tokio::test]
async fn wingmen_in_different_working_and_home_directories_send_the_same_prefix() {
    let mut sent = Vec::new();
    for name in ["a", "b"] {
        let home = tempfile::tempdir().unwrap();
        let skill = home.path().join(".agents/skills/shared");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(skill.join("SKILL.md"), "---\nname: shared\ndescription: d\n---\n").unwrap();
        let cwd = home.path().join(format!("work-{name}"));
        std::fs::create_dir_all(&cwd).unwrap();
        let held = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());
        let system = remex::agent::build_system_prompt(&cwd).text;
        match held {
            Some(held) => std::env::set_var("HOME", held),
            None => std::env::remove_var("HOME"),
        }
        let (backend, captured, histories) =
            RecordingBackend::recording_history(vec![text(&["one"])]);
        let mut cfg = AgentConfig { system_prompt: system, ..config_with_tools(vec![], &cwd) };
        cfg.tools = remex::agent::builtin_tools();
        let (commands, mut events) = AgentHandle::spawn_with(backend, cfg);
        run_turn(&commands, &mut events, "go").await;
        let prefix = captured.lock().unwrap()[0].clone();
        let first = histories.lock().unwrap()[0][0].clone();
        let Message::User(first) = &*first else { panic!("a request") };
        let frame = first.texts().last().unwrap_or_default().to_string();
        assert!(frame.contains(&format!("work-{name}")), "{frame}");
        assert!(prefix.system.contains("(SKILL.md: ~/.agents/skills/shared/SKILL.md"));
        assert!(!prefix.system.contains(&home.path().display().to_string()));
        sent.push((prefix.system, prefix.tools));
    }
    assert!(sent[0] == sent[1], "the prefix names neither directory");
}

#[tokio::test]
async fn mcp_call_is_registered_only_with_a_configured_server_and_either_set_is_byte_stable() {
    for with_server in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let mut remex_config = remex::agent::Config::default();
        if with_server {
            remex_config.mcp.servers.insert(
                "fake".to_string(),
                remex::agent::McpServerConfig {
                    command: Some("never-started".to_string()),
                    ..Default::default()
                },
            );
        }
        let (backend, captured) = RecordingBackend::new(vec![text(&["one"]), text(&["two"])]);
        let mut cfg = config(vec![], dir.path());
        cfg.tools = remex::agent::builtin_tools();
        let mcp = remex::agent::start_mcp(&mut cfg.tools, &remex_config, dir.path()).await;
        let (commands, mut events) = AgentHandle::spawn_with(backend, cfg);

        run_turn(&commands, &mut events, "first").await;
        run_turn(&commands, &mut events, "second").await;

        let prefixes = parent_conversation_requests(&captured);
        let names: Vec<&str> = prefixes[0].tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names.contains(&"mcp_call"), with_server, "{names:?}");
        assert!(names.contains(&"capability_search"), "{names:?}");
        assert_prefix_stable(&format!("tools with_server={with_server}"), &prefixes);
        mcp.shutdown().await;
    }
}

#[tokio::test]
async fn a_steer_note_sent_while_a_tool_runs_lands_in_the_user_tail() {
    let (backend, captured, histories) = RecordingBackend::recording_history(vec![
        call("t1", "latch", serde_json::json!({})),
        text(&["understood"]),
    ]);
    let release = Arc::new(tokio::sync::Notify::new());
    let mut run = Run::start(backend, |root| config(vec![latch_tool(release.clone())], root));

    run.ask("do it");
    let note =
        remex::agent::framed_block("steer", &remex::agent::escape_block_body("commit it first"));
    let mut steered = false;
    loop {
        let event = tokio::time::timeout(Duration::from_secs(10), run.events.next())
            .await
            .expect("the turn should complete well before the timeout")
            .expect("the event channel should stay open");
        match event {
            AgentEvent::ToolCallStarted { .. } if !steered => {
                steered = true;
                run.ask(&note.clone());
            }
            AgentEvent::Steered { .. } => release.notify_one(),
            AgentEvent::TurnCompleted => break,
            _ => {}
        }
    }

    let histories = histories.lock().unwrap().clone();
    let last = histories.last().expect("a request follows the tool result");
    let tail = match last.last().map(|message| &**message) {
        Some(Message::User(user)) => user.texts().map(str::to_owned).collect::<Vec<_>>(),
        other => panic!("the steering entry is the last one: {other:?}"),
    };
    assert_eq!(tail, [note], "the note reaches the model exactly as framed, after the tool result");

    let prefixes = parent_conversation_requests(&captured);
    assert_eq!(prefixes.len(), 2, "one request for the tool call, one after the result");
    assert_prefix_stable("a steer note sent mid-tool", &prefixes);
}

#[tokio::test]
async fn prefix_holds_across_tool_calls_within_a_turn() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, captured) = RecordingBackend::new(vec![
        call("t1", "echo", serde_json::json!({})),
        call("t2", "echo", serde_json::json!({})),
        text(&["done"]),
        text(&["and again"]),
    ]);
    let (commands, mut events) =
        AgentHandle::spawn_with(backend, config(vec![echo_tool()], dir.path()));

    run_turn(&commands, &mut events, "use the tool twice").await;
    run_turn(&commands, &mut events, "now just talk").await;

    let prefixes = parent_conversation_requests(&captured);
    assert_eq!(prefixes.len(), 4, "3 requests in the tool-calling turn + 1 for the plain turn");
    assert_prefix_stable("tool calls", &prefixes);
}

#[tokio::test]
async fn a_resumed_session_sends_the_live_conversation_byte_for_byte_under_the_same_cache_key() {
    let root = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let sessions = Sessions::new(root.path(), project.path());
    let arguments = serde_json::json!({"z": [3, {"b": 1.5, "a": "\u{e9} \u{1f600}"}], "a": null});
    let (backend, captured, histories) = RecordingBackend::recording_history(vec![
        call("t1", "echo", arguments),
        text(&["done\nOUTCOME done"]),
        text(&["and again"]),
        text(&["after resuming"]),
    ]);
    let mut live = config(vec![echo_tool()], project.path());
    live.log = Some(sessions.create("p1").unwrap());
    let (commands, mut events) = AgentHandle::spawn_with(backend.clone(), live);
    run_turn(&commands, &mut events, "use the tool").await;
    run_turn(&commands, &mut events, "now talk").await;
    commands.shut_down().await;

    let id = captured.lock().unwrap()[0].cache_key.clone().expect("the session id keys the cache");
    let (reopened, cut_off) = remex::agent::resume(&sessions, &id).unwrap();
    assert!(!cut_off, "both turns ended, so nothing carries on");
    let mut resumed = config(vec![echo_tool()], project.path());
    resumed.conversation = reopened.history;
    resumed.log = Some(reopened.log);
    let (commands, mut events) = AgentHandle::spawn_with(backend, resumed);
    run_turn(&commands, &mut events, "go on").await;
    commands.shut_down().await;

    let histories = histories.lock().unwrap().clone();
    assert_eq!(histories.len(), 4, "three live requests and one after resuming");
    let bytes = |messages: &[Arc<Message>]| -> Vec<String> {
        let items = remex::agent::input_items(messages, "recording");
        items.iter().map(|item| serde_json::to_string(item).unwrap()).collect()
    };
    let live_last = bytes(&histories[2]);
    let after = bytes(&histories[3]);
    assert_eq!(after[..live_last.len()], live_last[..], "the live request is the resumed prefix");
    assert!(after.len() > live_last.len() + 1, "the reply and the new message follow");
    assert_prefix_stable("a resumed session", &parent_conversation_requests(&captured));
}

const NEAR_WINDOW: u64 = 60_000;

fn padding(tokens: usize) -> String {
    "x".repeat(tokens * 4)
}

fn answer(text: &str) -> Message {
    Message::Reply(Reply::said("recording", text))
}

fn echo_message(id: &str) -> Message {
    let call = ToolUse { id: id.into(), name: "echo".into(), arguments: serde_json::json!({}) };
    Message::Reply(Reply { items: vec![Reply::call_item(&call)], ..Reply::said("recording", "") })
}

fn echo_output(id: &str, tokens: usize) -> Message {
    let result = UserPart::Result {
        call_id: id.into(),
        name: "echo".into(),
        text: padding(tokens),
        is_error: false,
    };
    Message::User(UserMessage { author: Author::User, parts: vec![result] })
}

fn near_the_window(root: &std::path::Path, messages: Vec<Message>) -> (AgentConfig, Vec<Message>) {
    let config = AgentConfig {
        conversation: History::from_messages(messages.clone()),
        ..config(vec![echo_tool()], root)
    };
    config.stated_windows.set("recording", NEAR_WINDOW);
    (config, messages)
}

fn shared_start(histories: &[Vec<Arc<Message>>], earlier: usize, later: usize) -> bool {
    let (earlier, later) = (&histories[earlier], &histories[later]);
    later.len() > earlier.len() && later[..earlier.len()] == earlier[..]
}

async fn compacted_near_the_window(messages: Vec<Message>, label: &str) -> Vec<Vec<Arc<Message>>> {
    let dir = tempfile::tempdir().unwrap();
    let backend = RecordingBackend::recording(vec![
        text(&["## Goal\nnoted or summarized"]),
        text(&["after"]),
        text(&["and after that"]),
    ]);
    let captured = backend.recorder.captured.clone();
    let histories = backend.recorder.histories.clone();
    let forbids = backend.recorder.forbids_tool_calls.clone();
    let (config, held) = near_the_window(dir.path(), messages);
    let (commands, mut events) = AgentHandle::spawn_with(backend, config);

    run_turn(&commands, &mut events, "next").await;
    run_turn(&commands, &mut events, "and then").await;

    let prefixes = captured.lock().unwrap().clone();
    assert_eq!(prefixes.len(), 3, "{label}: the compaction request, then two turns");
    assert_prefix_stable(label, &prefixes);
    assert_eq!(*forbids.lock().unwrap(), vec![true, false, false], "{label}");
    let histories = histories.lock().unwrap().clone();
    let asked = &histories[0];
    let read: Vec<Message> =
        asked[..asked.len() - 1].iter().map(|message| Message::clone(message)).collect();
    assert_eq!(
        read[..],
        held[..read.len()],
        "{label}: the compaction reads the conversation as cached"
    );
    assert!(
        shared_start(&histories, 1, 2),
        "{label}: the turn after it starts the next cached prefix"
    );
    histories
}

#[tokio::test]
async fn clearing_old_tool_outputs_near_the_window_keeps_the_prefix() {
    let mut messages = Vec::new();
    for round in 0..4 {
        let id = format!("t{round}");
        messages.push(Message::user(format!("task {round}")));
        messages.push(echo_message(&id));
        messages.push(echo_output(&id, 11_000));
        messages.push(answer(&format!("done {round}")));
    }
    let dir = tempfile::tempdir().unwrap();
    let backend = RecordingBackend::recording(vec![text(&["after"]), text(&["and after that"])]);
    let captured = backend.recorder.captured.clone();
    let histories = backend.recorder.histories.clone();
    let (config, _) = near_the_window(dir.path(), messages);
    let (commands, mut events) = AgentHandle::spawn_with(backend, config);

    run_turn(&commands, &mut events, "next").await;
    run_turn(&commands, &mut events, "and then").await;

    let prefixes = captured.lock().unwrap().clone();
    assert_eq!(prefixes.len(), 2, "clearing asks the model nothing; two turns");
    assert_prefix_stable("after clearing", &prefixes);
    let histories = histories.lock().unwrap().clone();
    assert_eq!(histories[0].len(), 17, "clearing keeps every message");
    assert!(shared_start(&histories, 0, 1), "the turn after it starts the next cached prefix");
}

#[tokio::test]
async fn an_in_place_summary_near_the_window_keeps_the_prefix() {
    let mut messages = Vec::new();
    for round in 0..9 {
        messages.push(Message::user(format!("ask {round} {}", padding(5_000))));
        messages.push(answer("ok"));
    }
    let histories = compacted_near_the_window(messages, "after an in-place summary").await;
    assert!(histories[1].len() < 19, "the summary replaced the older messages");
}

#[tokio::test]
async fn the_silent_nudge_does_not_move_the_request_prefix() {
    let (backend, captured) = RecordingBackend::new(vec![
        call("t1", "echo", serde_json::json!({})),
        call("t2", "echo", serde_json::json!({})),
        vec![ScriptItem::Stop(Finish::Stop)],
        text(&["I echoed twice."]),
    ]);
    let mut run = Run::start(backend, |root| config(vec![echo_tool()], root));

    run.turn("go quiet on me").await;

    let prefixes = parent_conversation_requests(&captured);
    assert_eq!(prefixes.len(), 4, "the nudge costs one extra request, not a new prefix");
    assert_prefix_stable("silent nudge", &prefixes);
}

#[tokio::test]
async fn the_report_request_after_the_exploration_budget_does_not_move_the_request_prefix() {
    let mut scripts: Vec<Vec<ScriptItem>> =
        (1..=8).map(|i| call(&format!("t{i}"), "echo", serde_json::json!({}))).collect();
    scripts.push(text(&["here is what I found"]));
    let (backend, captured) = RecordingBackend::new(scripts);
    let mut run = Run::start(backend, |root| config(vec![echo_tool()], root));

    run.turn("align with me first").await;

    let prefixes = parent_conversation_requests(&captured);
    assert_eq!(prefixes.len(), 9, "the report request rides a user message, not a new prefix");
    assert_prefix_stable("silent exploration budget", &prefixes);
}

#[tokio::test(start_paused = true)]
async fn the_checkpoint_does_not_move_the_request_prefix() {
    let an_interval_then_call = |id: &str| {
        let mut items = vec![ScriptItem::Pause(Duration::from_secs(46 * 60))];
        items.extend(call(id, "echo", serde_json::json!({ "id": id })));
        items
    };
    let (backend, captured) = RecordingBackend::new(vec![
        an_interval_then_call("t1"),
        an_interval_then_call("t2"),
        text(&["still at it"]),
    ]);
    let run = Run::start(backend, |root| config(vec![echo_tool()], root));

    run.ask("take your time");
    let mut events = run.events;
    while !matches!(events.next().await, Some(AgentEvent::TurnCompleted) | None) {}

    let prefixes = parent_conversation_requests(&captured);
    assert_eq!(prefixes.len(), 3, "each checkpoint rides tool results, not a request of its own");
    assert_prefix_stable("checkpoint", &prefixes);
}

#[tokio::test]
async fn asking_for_a_missing_outcome_line_does_not_move_the_request_prefix() {
    let (backend, captured) = RecordingBackend::new(vec![
        call("t1", "echo", serde_json::json!({})),
        text(&["I echoed once."]),
        text(&["OUTCOME done"]),
    ]);
    let mut run = Run::start(backend, |root| AgentConfig {
        reask_missing_outcome: true,
        ..config(vec![echo_tool()], root)
    });

    run.turn("echo and report").await;

    let prefixes = parent_conversation_requests(&captured);
    assert_eq!(prefixes.len(), 3, "the outcome request is one more step, not a new prefix");
    assert_prefix_stable("outcome re-ask", &prefixes);
}

enum Answer {
    Whole(String),
    Hangs(String),
}

struct Wire {
    url: String,
    bodies: std::sync::mpsc::Receiver<serde_json::Value>,
}

impl Wire {
    fn body(&self) -> serde_json::Value {
        self.bodies.recv_timeout(Duration::from_secs(10)).expect("a request reached the wire")
    }

    fn backend(&self, model: &str) -> Arc<dyn CompletionBackend> {
        std::env::set_var("OPENAI_API_KEY", "test-key");
        let mut config = remex::agent::Config::default();
        assert!(config.select("openai", Some(model.to_string())), "openai is built in");
        config.endpoint.base_url = self.url.clone();
        remex::agent::build_backend(&config).expect("an OpenAI backend pointed at the wire")
    }
}

fn read_request(stream: &mut std::net::TcpStream) -> Option<serde_json::Value> {
    use std::io::Read;
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if stream.read(&mut byte).ok()? == 0 {
            return None;
        }
        head.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&head).to_ascii_lowercase();
    let length = head
        .lines()
        .find_map(|line| line.strip_prefix("content-length:"))
        .and_then(|value| value.trim().parse::<usize>().ok())?;
    let mut body = vec![0u8; length];
    stream.read_exact(&mut body).ok()?;
    serde_json::from_slice(&body).ok()
}

fn wire(answers: Vec<Answer>) -> Wire {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a loopback port");
    let url = format!("http://{}", listener.local_addr().expect("a bound address"));
    let (bodies_tx, bodies) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut answers = answers.into_iter();
        for mut stream in listener.incoming().map_while(Result::ok) {
            let Some(body) = read_request(&mut stream) else { continue };
            if bodies_tx.send(body).is_err() {
                return;
            }
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n",
            );
            let mut rest = Vec::new();
            match answers.next() {
                Some(Answer::Whole(events)) => {
                    let _ = stream.write_all(events.as_bytes());
                    let _ = stream.shutdown(std::net::Shutdown::Write);
                    let _ = stream.read_to_end(&mut rest);
                }
                Some(Answer::Hangs(events)) => {
                    let _ = stream.write_all(events.as_bytes());
                    let _ = stream.flush();
                    let _ = stream.read_to_end(&mut rest);
                }
                None => return,
            }
        }
    });
    Wire { url, bodies }
}

fn opened(item: &serde_json::Value) -> serde_json::Value {
    let mut opened = item.clone();
    match item["type"].as_str() {
        Some("message") => {
            opened["status"] = serde_json::json!("in_progress");
            opened["content"] = serde_json::json!([]);
        }
        Some("function_call") => {
            opened["status"] = serde_json::json!("in_progress");
            opened["arguments"] = serde_json::json!("");
        }
        Some("reasoning") => {
            opened = serde_json::json!({"type": "reasoning", "id": item["id"], "summary": []});
        }
        _ => {}
    }
    opened
}

fn item_events(index: usize, item: &serde_json::Value, done: bool) -> Vec<serde_json::Value> {
    let mut events = vec![serde_json::json!({
        "type": "response.output_item.added", "output_index": index, "item": opened(item),
    })];
    match item["type"].as_str() {
        Some("message") => events.push(serde_json::json!({
            "type": "response.output_text.delta", "item_id": item["id"], "output_index": index,
            "content_index": 0, "delta": item["content"][0]["text"],
        })),
        Some("function_call") => events.push(serde_json::json!({
            "type": "response.function_call_arguments.delta", "item_id": item["id"],
            "output_index": index, "delta": item["arguments"],
        })),
        _ => {}
    }
    if done {
        events.push(serde_json::json!({
            "type": "response.output_item.done", "output_index": index, "item": item,
        }));
    }
    events
}

fn sse(events: Vec<serde_json::Value>) -> String {
    events
        .into_iter()
        .enumerate()
        .map(|(at, mut event)| {
            event["sequence_number"] = serde_json::json!(at + 1);
            format!("data: {event}\n\n")
        })
        .collect()
}

fn reply(output: &[serde_json::Value]) -> Answer {
    let mut events: Vec<serde_json::Value> =
        output.iter().enumerate().flat_map(|(at, item)| item_events(at, item, true)).collect();
    events.push(serde_json::json!({
        "type": "response.completed",
        "response": {
            "id": "resp_1", "object": "response", "created_at": 0, "status": "completed",
            "model": "m", "output": output, "tools": [], "usage": null,
        },
    }));
    Answer::Whole(sse(events))
}

fn said(id: &str, text: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "message", "id": id, "role": "assistant", "status": "completed",
        "content": [{"type": "output_text", "text": text, "annotations": []}],
    })
}

fn sealed_reasoning() -> serde_json::Value {
    serde_json::json!({
        "type": "reasoning", "id": "rs_1",
        "summary": [{"type": "summary_text", "text": "look before answering"}],
        "encrypted_content": "enc_1",
    })
}

fn echo_call() -> serde_json::Value {
    serde_json::json!({
        "type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "echo",
        "arguments": "{}", "status": "completed",
    })
}

fn input_of(body: &serde_json::Value) -> Vec<serde_json::Value> {
    body["input"].as_array().expect("an input list").clone()
}

fn input_texts(input: &[serde_json::Value]) -> Vec<String> {
    input
        .iter()
        .flat_map(|item| item["content"].as_array().cloned().unwrap_or_default())
        .filter_map(|part| part["text"].as_str().map(str::to_string))
        .collect()
}

fn the_prefix_of(
    body: &serde_json::Value,
) -> (serde_json::Value, serde_json::Value, serde_json::Value) {
    (body["instructions"].clone(), body["tools"].clone(), body["prompt_cache_key"].clone())
}

#[tokio::test]
async fn every_provider_item_of_a_reply_goes_back_verbatim_from_the_conversation_on_every_later_request(
) {
    let first = [sealed_reasoning(), said("msg_1", "Checking."), echo_call()];
    let second = [said("msg_2", "done")];
    let wire = wire(vec![reply(&first), reply(&second), reply(&[said("msg_3", "ok")])]);
    let mut run = Run::start(wire.backend("m"), |root| config(vec![echo_tool()], root));

    run.turn("use the tool").await;
    run.turn("again").await;
    let bodies = [wire.body(), wire.body(), wire.body()];

    let after_call = input_of(&bodies[1]);
    assert_eq!(after_call[1..1 + first.len()], first[..], "the reply goes back as it came");
    let later = input_of(&bodies[2]);
    assert_eq!(
        later[..after_call.len()],
        after_call[..],
        "a later request starts with the same items"
    );
    assert_eq!(later[after_call.len()], second[0], "and the next reply goes back as it came too");
    for body in &bodies {
        assert_eq!(body["store"], serde_json::json!(false), "{body}");
        assert_eq!(the_prefix_of(body), the_prefix_of(&bodies[0]), "{body}");
    }
}

#[tokio::test]
async fn a_reply_stopped_mid_stream_is_replayed_as_its_text_and_the_next_request_says_it_was_stopped(
) {
    let partial = sse(item_events(0, &said("msg_1", "partial answer"), false));
    let wire = wire(vec![Answer::Hangs(partial), reply(&[said("msg_2", "ok")])]);
    let mut run = Run::start(wire.backend("m"), |root| config(vec![echo_tool()], root));

    run.ask("go");
    loop {
        let event = tokio::time::timeout(Duration::from_secs(10), run.events.next())
            .await
            .expect("the partial reply streams")
            .expect("the event channel stays open");
        if matches!(&event, AgentEvent::TextDelta(text) if text == "partial answer") {
            break;
        }
    }
    run.send(AgentCommand::Interrupt);
    collect_until_completed(&mut run.events).await;
    run.turn("continue").await;
    let _stopped_request = wire.body();
    let next = input_of(&wire.body());

    let texts = input_texts(&next);
    let [go, cwd, partial, stopped, next_ask] = texts.as_slice() else { panic!("{next:?}") };
    assert!(cwd.starts_with("<remex:cwd>\n"), "the first request states the directory: {cwd}");
    assert_eq!(
        [go.as_str(), partial.as_str(), next_ask.as_str()],
        ["go", "partial answer", "continue"],
        "the stopped reply goes back as the text it had written: {next:?}"
    );
    assert!(
        stopped.starts_with("<remex:stopped>\n") && stopped.ends_with("\n</remex:stopped>"),
        "the loop's note says why, right after the stopped reply: {stopped}"
    );
    assert_eq!(next.iter().filter(|item| item["role"] == "assistant").count(), 1, "{next:?}");
}
