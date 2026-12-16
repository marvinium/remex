mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use common::{
    collect_until_idle, config_with_tools, latest_tool_results, text, tool_use, FnTool, Run,
    ScriptedBackend, SeenHistories,
};
use remex::agent::{
    AgentCommand, AgentEvent, AgentHandle, Finish, ScriptItem, ToolError, ToolOutput, ToolUse,
    WriteAction,
};

fn batch_script(calls: Vec<ToolUse>) -> Vec<Vec<ScriptItem>> {
    let mut items: Vec<ScriptItem> = calls.into_iter().map(ScriptItem::Call).collect();
    items.push(ScriptItem::Stop(Finish::Stop));
    vec![items, text(&["done"])]
}

#[derive(Default)]
struct Probes {
    in_flight: AtomicUsize,
    max_in_flight: AtomicUsize,
    finished: AtomicUsize,
}

impl Probes {
    fn peak(&self) -> usize {
        self.max_in_flight.load(Ordering::SeqCst)
    }

    async fn probe(&self, args: serde_json::Value) -> Result<ToolOutput, ToolError> {
        let id = args.get("id").and_then(|v| v.as_str()).unwrap_or("?").to_string();
        let sleep_ms = args.get("sleep_ms").and_then(|v| v.as_u64()).unwrap_or(60);
        let fail = args.get("fail").and_then(|v| v.as_bool()).unwrap_or(false);
        let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_in_flight.fetch_max(now, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(sleep_ms)).await;
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        self.finished.fetch_add(1, Ordering::SeqCst);
        if fail {
            return Err(ToolError::Execution(format!("probe {id} failed on purpose")));
        }
        Ok(format!("probe {id} ok").into())
    }
}

fn probe_tool(name: &'static str, probes: &Arc<Probes>) -> FnTool {
    let probes = probes.clone();
    FnTool::new(name, move |args| {
        let probes = probes.clone();
        async move { probes.probe(args).await }
    })
}

fn started_ids(events: &[AgentEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::ToolCallStarted { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect()
}

fn completed_ids(events: &[AgentEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::ToolCallCompleted { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect()
}

fn result_ids(seen: &SeenHistories, nth: usize) -> Vec<String> {
    latest_tool_results(&seen.lock().unwrap()[nth]).into_iter().map(|(id, _, _)| id).collect()
}

fn result_contents(seen: &SeenHistories, nth: usize) -> Vec<String> {
    latest_tool_results(&seen.lock().unwrap()[nth]).into_iter().map(|(_, text, _)| text).collect()
}

#[tokio::test]
async fn an_interrupted_parallel_batch_keeps_the_results_of_the_calls_that_finished() {
    let probes = Arc::new(Probes::default());
    let tool = probe_tool("probe", &probes).shared();
    let (backend, seen) = ScriptedBackend::new(batch_script(vec![
        tool_use("t1", "probe", serde_json::json!({"id": "t1", "sleep_ms": 5})),
        tool_use("t2", "probe", serde_json::json!({"id": "t2", "sleep_ms": 30000})),
    ]));
    let mut run = Run::start(backend, |root| config_with_tools(vec![tool], root));

    run.ask("go");
    for _ in 0..400 {
        if probes.finished.load(Ordering::SeqCst) == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(probes.finished.load(Ordering::SeqCst), 1, "the fast probe should be done by now");
    run.send(AgentCommand::Interrupt);
    loop {
        if matches!(run.events.next().await.unwrap(), AgentEvent::TurnCompleted) {
            break;
        }
    }

    run.turn("continue").await;

    assert_eq!(result_ids(&seen, 1), vec!["t1", "t2"]);
    assert_eq!(
        result_contents(&seen, 1),
        vec![
            "probe t1 ok".to_string(),
            format!("[tool error] {}", remex::agent::INTERRUPTED_BY_USER)
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn a_run_of_read_only_calls_executes_concurrently() {
    let probes = Arc::new(Probes::default());
    let tool = probe_tool("probe", &probes).shared();
    let (backend, _seen) = ScriptedBackend::new(batch_script(vec![
        tool_use("t1", "probe", serde_json::json!({"id": "t1"})),
        tool_use("t2", "probe", serde_json::json!({"id": "t2"})),
        tool_use("t3", "probe", serde_json::json!({"id": "t3"})),
    ]));
    let mut run = Run::start(backend, |root| config_with_tools(vec![tool], root));

    run.turn("go").await;

    assert_eq!(probes.peak(), 3, "all three read-only calls should have overlapped");
}

#[tokio::test(start_paused = true)]
async fn read_only_calls_in_flight_never_exceed_the_dispatch_cap() {
    let probes = Arc::new(Probes::default());
    let tool = probe_tool("probe", &probes).shared();
    let calls: Vec<ToolUse> = (0..remex::agent::DISPATCH_MAX_CONCURRENCY + 2)
        .map(|i| {
            tool_use(
                &format!("t{i}"),
                "probe",
                serde_json::json!({"id": format!("t{i}"), "sleep_ms": 20}),
            )
        })
        .collect();
    let (backend, _seen) = ScriptedBackend::new(batch_script(calls));
    let mut run = Run::start(backend, |root| config_with_tools(vec![tool], root));

    run.turn("go").await;

    assert_eq!(
        probes.peak(),
        remex::agent::DISPATCH_MAX_CONCURRENCY,
        "never more than the in-flight cap"
    );
}

#[tokio::test(start_paused = true)]
async fn a_writer_forces_a_serial_boundary() {
    let probes = Arc::new(Probes::default());
    let reader = probe_tool("probe", &probes).shared();
    let writer = probe_tool("writer", &probes).writer(WriteAction::None).shared();
    let (backend, _seen) = ScriptedBackend::new(batch_script(vec![
        tool_use("r1", "probe", serde_json::json!({"id": "r1"})),
        tool_use("r2", "probe", serde_json::json!({"id": "r2"})),
        tool_use("w1", "writer", serde_json::json!({"id": "w1"})),
        tool_use("r3", "probe", serde_json::json!({"id": "r3"})),
        tool_use("r4", "probe", serde_json::json!({"id": "r4"})),
    ]));
    let dir = tempfile::tempdir().unwrap();
    let cfg = config_with_tools(vec![reader, writer], dir.path());
    let (commands, mut events_rx) = AgentHandle::spawn_with(backend, cfg);

    commands.send(AgentCommand::UserMessage("go".into())).unwrap();
    let events = collect_until_idle(&mut events_rx).await;

    assert_eq!(probes.peak(), 2, "the writer must not join either surrounding run");
    let order: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::ToolCallStarted { id, .. } => Some(("start", id.as_str())),
            AgentEvent::ToolCallCompleted { id, .. } => Some(("done", id.as_str())),
            _ => None,
        })
        .map(|(kind, id)| if kind == "start" { id } else { "|" })
        .collect();
    assert_eq!(order, vec!["r1", "r2", "|", "|", "w1", "|", "r3", "r4", "|", "|"]);
}

#[tokio::test(start_paused = true)]
async fn declared_order_is_preserved_in_events_and_results() {
    let probes = Arc::new(Probes::default());
    let tool = probe_tool("probe", &probes).shared();
    let (backend, seen) = ScriptedBackend::new(batch_script(vec![
        tool_use("t1", "probe", serde_json::json!({"id": "t1", "sleep_ms": 120})),
        tool_use("t2", "probe", serde_json::json!({"id": "t2", "sleep_ms": 60})),
        tool_use("t3", "probe", serde_json::json!({"id": "t3", "sleep_ms": 5})),
    ]));
    let mut run = Run::start(backend, |root| config_with_tools(vec![tool], root));

    let events = run.turn("go").await;

    assert_eq!(started_ids(&events), vec!["t1", "t2", "t3"], "Started events in declared order");
    assert_eq!(
        completed_ids(&events),
        vec!["t1", "t2", "t3"],
        "Completed events in declared order despite the reversed finishing order"
    );
    assert_eq!(result_ids(&seen, 1), vec!["t1", "t2", "t3"], "history in declared order");

    let kinds: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::ToolCallStarted { .. } => Some("s"),
            AgentEvent::ToolCallCompleted { .. } => Some("c"),
            _ => None,
        })
        .collect();
    assert_eq!(kinds, vec!["s", "s", "s", "c", "c", "c"]);
}

#[tokio::test(start_paused = true)]
async fn one_failure_does_not_abort_its_siblings() {
    let probes = Arc::new(Probes::default());
    let tool = probe_tool("probe", &probes).shared();
    let (backend, seen) = ScriptedBackend::new(batch_script(vec![
        tool_use("t1", "probe", serde_json::json!({"id": "t1"})),
        tool_use("t2", "probe", serde_json::json!({"id": "t2", "fail": true})),
        tool_use("t3", "probe", serde_json::json!({"id": "t3"})),
        tool_use("t4", "nope", serde_json::json!({})),
    ]));
    let mut run = Run::start(backend, |root| config_with_tools(vec![tool], root));

    let events = run.turn("go").await;

    let errors: Vec<(String, bool)> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::ToolCallCompleted { id, is_error, .. } => Some((id.clone(), *is_error)),
            _ => None,
        })
        .collect();
    assert_eq!(
        errors,
        vec![
            ("t1".to_string(), false),
            ("t2".to_string(), true),
            ("t3".to_string(), false),
            ("t4".to_string(), true),
        ]
    );
    assert_eq!(
        probes.finished.load(Ordering::SeqCst),
        3,
        "the three real probes all ran to completion"
    );
    assert_eq!(result_ids(&seen, 1), vec!["t1", "t2", "t3", "t4"]);
}

#[tokio::test(start_paused = true)]
async fn interrupt_cancels_the_whole_batch() {
    let probes = Arc::new(Probes::default());
    let tool = probe_tool("probe", &probes).shared();
    let (backend, seen) = ScriptedBackend::new(batch_script(vec![
        tool_use("t1", "probe", serde_json::json!({"id": "t1", "sleep_ms": 30000})),
        tool_use("t2", "probe", serde_json::json!({"id": "t2", "sleep_ms": 30000})),
        tool_use("t3", "probe", serde_json::json!({"id": "t3", "sleep_ms": 30000})),
    ]));
    let mut run = Run::start(backend, |root| config_with_tools(vec![tool], root));

    run.ask("go");
    for _ in 0..200 {
        if probes.in_flight.load(Ordering::SeqCst) == 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(probes.in_flight.load(Ordering::SeqCst), 3, "all three should be running");
    run.send(AgentCommand::Interrupt);

    let mut saw_interrupted = false;
    let mut errors = 0;
    loop {
        match run.events.next().await.unwrap() {
            AgentEvent::Interrupted => saw_interrupted = true,
            AgentEvent::ToolCallCompleted { is_error: true, .. } => errors += 1,
            AgentEvent::TurnCompleted => break,
            _ => {}
        }
    }
    assert!(saw_interrupted, "Esc during a parallel batch must emit Interrupted");
    assert_eq!(errors, 3, "every canceled call reports an error result");
    assert_eq!(
        probes.finished.load(Ordering::SeqCst),
        0,
        "no call may run to completion after Esc"
    );

    run.turn("continue").await;
    assert_eq!(result_ids(&seen, 1), vec!["t1", "t2", "t3"]);
}

#[tokio::test]
#[cfg(unix)]
async fn interrupt_in_a_shell_call_after_a_parallel_run_kills_its_process_tree_on_the_real_clock() {
    fn pid_alive(pid: i32) -> bool {
        rustix::process::test_kill_process(rustix::process::Pid::from_raw(pid).unwrap()).is_ok()
    }

    let dir = tempfile::tempdir().unwrap();
    let pidfile = dir.path().join("child.pid");
    let probes = Arc::new(Probes::default());
    let reader = probe_tool("probe", &probes).shared();
    let command = format!("sleep 30 & echo $! > {}; wait", pidfile.display());
    let (backend, seen) = ScriptedBackend::new(batch_script(vec![
        tool_use("r1", "probe", serde_json::json!({"id": "r1", "sleep_ms": 5})),
        tool_use("r2", "probe", serde_json::json!({"id": "r2", "sleep_ms": 5})),
        tool_use("b1", "shell", serde_json::json!({"command": command})),
    ]));
    let cfg = config_with_tools(vec![reader, Arc::new(remex::agent::ShellTool)], dir.path());
    let (commands, mut events_rx) = AgentHandle::spawn_with(backend, cfg);

    commands.send(AgentCommand::UserMessage("go".into())).unwrap();
    let mut grandchild: Option<i32> = None;
    for _ in 0..200 {
        if let Ok(s) = std::fs::read_to_string(&pidfile) {
            if let Ok(pid) = s.trim().parse::<i32>() {
                grandchild = Some(pid);
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let Some(grandchild) = grandchild else {
        eprintln!("skipping: the shell never recorded a grandchild pid in this environment");
        return;
    };
    assert!(pid_alive(grandchild), "the grandchild should be running before the interrupt");
    commands.send(AgentCommand::Interrupt).unwrap();

    let mut saw_interrupted = false;
    loop {
        match events_rx.next().await.unwrap() {
            AgentEvent::Interrupted => saw_interrupted = true,
            AgentEvent::TurnCompleted => break,
            _ => {}
        }
    }
    assert!(saw_interrupted);

    let mut alive = true;
    for _ in 0..50 {
        if !pid_alive(grandchild) {
            alive = false;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!alive, "grandchild {grandchild} should die with the interrupted shell process group");
    commands.send(AgentCommand::UserMessage("continue".into())).unwrap();
    collect_until_idle(&mut events_rx).await;
    assert_eq!(result_ids(&seen, 1), vec!["r1", "r2", "b1"]);
}
