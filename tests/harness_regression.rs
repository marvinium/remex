use std::sync::Arc;
use std::time::Duration;

use remex::agent::{AgentCommand, AgentConfig, AgentEvent, AgentHandle, ScriptedBackend};

const TEST_BOUND: Duration = Duration::from_secs(10);

async fn run(dir: &std::path::Path, call: &str) -> Vec<AgentEvent> {
    let json = format!(
        r#"{{"model":"scripted","responses":[
            {{"items":[{call},{{"type":"stop","reason":"tool_use"}}]}},
            {{"items":[{{"type":"text_delta","text":"next turn"}},{{"type":"stop","reason":"end_turn"}}]}}
        ]}}"#
    );
    let backend = Arc::new(ScriptedBackend::from_json(&json).expect("script JSON should parse"));
    let (commands, mut events) = AgentHandle::spawn_with(backend, AgentConfig::new(dir));
    commands.send(AgentCommand::UserMessage("go".to_string())).unwrap();
    let mut out = Vec::new();
    loop {
        let event = tokio::time::timeout(TEST_BOUND, events.next())
            .await
            .expect("the agent loop must reach a terminal state within the bound (no hang)")
            .expect("the event channel stays open");
        let terminal = matches!(event, AgentEvent::TurnCompleted | AgentEvent::Error(_));
        out.push(event);
        if terminal {
            return out;
        }
    }
}

#[tokio::test]
async fn file_tool_calls_land_on_disk_and_a_failed_one_leaves_the_file_and_the_loop_intact() {
    let cases = [
        (
            "edit lands",
            Some("let x = 1;\n"),
            r#"{"type":"tool_use","id":"t1","name":"edit","arguments":{"path":"a.txt","edits":[{"old_text":"let x = 1;","new_text":"let x = 2;"}]}}"#,
            "let x = 2;\n",
            false,
        ),
        (
            "write creates",
            None,
            r#"{"type":"tool_use","id":"t1","name":"write","arguments":{"path":"a.txt","content":"hello\nworld\n"}}"#,
            "hello\nworld\n",
            false,
        ),
        (
            "edit without a match",
            Some("let x = 1;\n"),
            r#"{"type":"tool_use","id":"t1","name":"edit","arguments":{"path":"a.txt","edits":[{"old_text":"ABSENT_TEXT_NOT_IN_FILE","new_text":"whatever"}]}}"#,
            "let x = 1;\n",
            true,
        ),
    ];
    for (label, before, call, after, fails) in cases {
        let dir = tempfile::tempdir().unwrap();
        if let Some(before) = before {
            std::fs::write(dir.path().join("a.txt"), before).unwrap();
        }

        let events = run(dir.path(), call).await;

        assert_eq!(std::fs::read_to_string(dir.path().join("a.txt")).unwrap(), after, "{label}");
        assert!(
            events.iter().any(|e| matches!(
                e,
                AgentEvent::ToolCallCompleted { is_error, .. } if *is_error == fails
            )),
            "{label}: the call should complete with is_error={fails}: {events:?}"
        );
        assert!(
            events.iter().any(|e| matches!(e, AgentEvent::TextDelta(t) if t == "next turn")),
            "{label}: the loop continues to the next turn: {events:?}"
        );
        assert!(
            matches!(events.last(), Some(AgentEvent::TurnCompleted)),
            "{label}: the turn completes without an error: {events:?}"
        );
    }
}
