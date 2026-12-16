mod common;

use std::sync::Arc;

use common::{
    call, config_with_tools, text, tool_results, FnTool, Run, ScriptedBackend, SeenHistories,
};
use remex::agent::{AgentEvent, ScriptItem, Tool, ToolError};

fn always_refusing(message: &'static str) -> Arc<dyn Tool> {
    let refusal = move |_| std::future::ready(Err(ToolError::Execution(message.to_string())));
    FnTool::new("probe", refusal).shared()
}

fn looping(rounds: usize) -> Vec<Vec<ScriptItem>> {
    let calls = reworded_arguments(rounds).into_iter().enumerate();
    let mut scripts: Vec<Vec<ScriptItem>> =
        calls.map(|(i, arguments)| call(&format!("t{}", i + 1), "probe", arguments)).collect();
    scripts.push(text(&["giving up"]));
    scripts
}

fn guard_events(events: &[AgentEvent]) -> Vec<(String, bool)> {
    events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::LoopGuard { message, terminating } => Some((message.clone(), *terminating)),
            _ => None,
        })
        .collect()
}

fn tool_calls(events: &[AgentEvent]) -> usize {
    events.iter().filter(|e| matches!(e, AgentEvent::ToolCallStarted { .. })).count()
}

fn all_result_texts(seen: &SeenHistories) -> Vec<String> {
    let seen = seen.lock().unwrap();
    let last = seen.last().map(Vec::as_slice).unwrap_or_default();
    tool_results(last).into_iter().map(|(_, text, _)| text).collect()
}

fn reworded_arguments(n: usize) -> Vec<serde_json::Value> {
    (0..n)
        .map(|i| serde_json::json!({"attempt": i, "note": format!("trying variation {i}")}))
        .collect()
}

#[tokio::test]
async fn a_genuine_loop_is_caught_and_the_model_is_told_to_change_approach() {
    let (backend, seen) = ScriptedBackend::new(looping(4));
    let tool = always_refusing("Refused: this operation is not permitted here.");
    let mut run = Run::start(backend, |root| config_with_tools(vec![tool], root));

    let events = run.turn("go").await;

    let fired = guard_events(&events);
    assert_eq!(fired.len(), 1, "the guard should fire once in four rounds: {events:?}");
    let (message, terminating) = &fired[0];
    assert!(!terminating, "the first trigger is advisory");
    assert!(message.contains("Loop guard"), "got: {message}");
    assert!(message.contains("3 times in a row"), "got: {message}");

    let texts = all_result_texts(&seen);
    let directed: Vec<&String> = texts.iter().filter(|t| t.contains("[loop guard]")).collect();
    assert_eq!(directed.len(), 1, "exactly one result carries the directive: {texts:?}");
    assert!(
        directed[0].starts_with("[tool error] Refused:"),
        "the original result is kept, not replaced: {}",
        directed[0]
    );
    assert!(directed[0].contains("Change approach"), "got: {}", directed[0]);
    assert!(directed[0].contains("this turn will be ended"), "got: {}", directed[0]);
}

#[tokio::test]
async fn a_second_trigger_ends_the_turn_cleanly() {
    let (backend, seen) = ScriptedBackend::new(looping(6));
    let tool = always_refusing("error: could not find `Cargo.toml`");
    let mut run = Run::start(backend, |root| config_with_tools(vec![tool], root));

    let events = run.turn("go").await;

    let fired = guard_events(&events);
    assert_eq!(fired.len(), 2, "warn once, then terminate: {fired:?}");
    assert!(!fired[0].1);
    assert!(fired[1].1, "the second trigger is terminating");
    assert!(fired[1].0.contains("Ending the turn"), "got: {}", fired[1].0);

    assert_eq!(seen.lock().unwrap().len(), 6, "the loop is bounded at 2 x threshold");
    assert_eq!(tool_calls(&events), 6);
    assert!(events.iter().any(|e| matches!(e, AgentEvent::TurnCompleted)));
    assert!(!events.iter().any(|e| matches!(e, AgentEvent::Interrupted)));

    run.turn("what happened?").await;
    let texts = all_result_texts(&seen);
    assert_eq!(texts.len(), 6, "every tool_use got a tool_result: {texts:?}");
    assert!(texts[5].contains("turn is ending here"), "got: {}", texts[5]);
}

#[tokio::test]
async fn the_guard_resets_for_the_next_user_turn() {
    let (backend, _seen) = ScriptedBackend::new(looping(3));
    let tool = always_refusing("Refused: nope.");
    let mut run = Run::start(backend, |root| config_with_tools(vec![tool], root));

    let first = run.turn("first").await;
    assert_eq!(guard_events(&first).len(), 1);
    assert!(!guard_events(&first)[0].1);

    let second = run.turn("second").await;
    assert!(guard_events(&second).is_empty(), "a new turn starts from zero: {second:?}");
}
