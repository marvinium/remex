mod pty;

use std::path::Path;
use std::time::Duration;

use pty::{count, Console, Launch, CLEAR, CTRL_D, DONE, IDLE, REPORT, WORKING};

const BLOCKED: &str =
    "\x1b]7501;state=blocked:kind=question:app=remex:msg=V2hpY2ggZm9ybWF0Pw==\x1b\\";

fn steered_script() -> String {
    r#"{"model":"scripted-test","responses":[
        {"items":[
            {"type":"text_delta","text":"first-part"},
            {"type":"text_delta","text":" first-end","delay_ms":1500},
            {"type":"stop","reason":"end_turn"}
        ]},
        {"items":[{"type":"text_delta","text":"second-reply\nOUTCOME done"},{"type":"stop","reason":"end_turn"}]}
    ]}"#
    .to_string()
}

fn blocked_script() -> String {
    r#"{"model":"scripted-test","responses":[
        {"items":[
            {"type":"text_delta","text":"I need a decision."},
            {"type":"stop","reason":"end_turn"}
        ]},
        {"items":[
            {"type":"text_delta","text":"OUTCOME blocked Which format?"},
            {"type":"stop","reason":"end_turn"}
        ]},
        {"items":[{"type":"text_delta","text":"used iso\nOUTCOME done"},{"type":"stop","reason":"end_turn"}]}
    ]}"#
    .to_string()
}

fn script() -> String {
    r#"{"model":"scripted-test","responses":[
        {"items":[{"type":"text_delta","text":"reply-one\nOUTCOME done"},{"type":"stop","reason":"end_turn"}]},
        {"items":[{"type":"text_delta","text":"reply-two\nOUTCOME done"},{"type":"stop","reason":"end_turn"}]},
        {"items":[
            {"type":"text_delta","text":"partial-three"},
            {"type":"text_delta","text":"never-shown","delay_ms":60000},
            {"type":"stop","reason":"end_turn"}
        ]}
    ]}"#
    .to_string()
}

#[test]
fn the_console_runs_a_first_prompt_a_pasted_message_and_an_interrupt_then_quits_on_ctrl_d() {
    let mut console = Console::launch(&script(), &["first", "task"]);

    let text = console.wait_for("the first turn to finish", |t| count(t, DONE) == 1);
    let first_report = &text[text.find(REPORT).expect("a status report")..];
    assert!(first_report.starts_with(WORKING), "the first report is working: {text:?}");
    assert!(text.contains("\x1b[?2004h"), "bracketed paste is enabled: {text:?}");
    let reply_at = text.find("reply-one").expect("the reply is shown");
    assert!(reply_at < text.find(DONE).unwrap(), "the reply comes before done: {text:?}");
    assert_eq!(count(&text, IDLE), 0, "no idle report with a first prompt: {text:?}");

    console.send(b"\x1b[200~line one\nline two\x1b[201~");
    let text = console.wait_for("the paste echo", |t| t.contains("line two"));
    assert!(text.contains(&format!("{DONE}line one")), "idle typing adds no line: {text:?}");
    console.send(b"\r");
    let text = console.wait_for("the second turn to finish", |t| count(t, DONE) == 2);
    assert!(text.contains("reply-two"), "{text:?}");
    assert_eq!(count(&text, WORKING), 2, "a pasted multi-line message is one turn: {text:?}");

    console.send(b"go\r");
    let text = console.wait_for("the third turn to stream", |t| t.contains("partial-three"));
    assert_eq!(count(&text, WORKING), 3, "the paste consumed exactly one reply: {text:?}");
    console.send(b"\x1b");
    let text = console.wait_for("the interrupt to settle as idle", |t| count(t, IDLE) == 1);
    assert!(text.ends_with(IDLE), "nothing prints after the idle report: {text:?}");
    assert!(!text.contains("never-shown"), "{text:?}");
    std::thread::sleep(Duration::from_millis(100));
    assert!(console.child.try_wait().expect("poll remex").is_none(), "remex survives Esc");

    console.send(CTRL_D);
    assert_eq!(console.wait_for_exit(), 0, "ctrl d quits cleanly");
    let text = console.wait_for("the clear report", |t| t.contains(CLEAR));
    assert!(text.rfind(CLEAR) > text.rfind(IDLE), "clear is reported last: {text:?}");
    assert!(text.contains("\x1b[?2004l"), "bracketed paste is disabled: {text:?}");
}

#[test]
fn a_message_sent_during_the_final_reply_runs_under_the_same_working_report() {
    let mut console = Console::launch(&steered_script(), &["start"]);
    console.wait_for("the first reply to begin", |t| t.contains("first-part"));
    console.send(b"more\r");
    let text = console.wait_for("the follow-up turn to finish", |t| count(t, DONE) == 1);
    let follow_up_at = text.find("second-reply").expect("the follow-up reply is shown");
    assert!(follow_up_at < text.find(DONE).unwrap(), "done waits for the follow-up: {text:?}");
    assert!(text.contains("first-end"), "{text:?}");
    assert!(text.contains("first-part\r\nmore\r\n"), "a steer echo starts its own line: {text:?}");
    assert_eq!(count(&text, WORKING), 1, "one working report covers both turns: {text:?}");
    assert!(text.ends_with(DONE), "nothing prints after done: {text:?}");
    console.send(CTRL_D);
    assert_eq!(console.wait_for_exit(), 0, "ctrl d quits cleanly");
}

#[test]
fn a_reply_missing_its_outcome_line_is_asked_for_it_within_the_turn_and_a_message_to_a_blocked_console_starts_a_turn(
) {
    let mut console = Console::launch(&blocked_script(), &["start"]);
    let text = console.wait_for("the blocked report", |t| t.contains(BLOCKED));
    assert!(
        text.contains("I need a decision.\r\nOUTCOME blocked Which format?"),
        "the asked-for line follows the report on a line of its own: {text:?}"
    );
    assert_eq!(count(&text, WORKING), 1, "the extra step stays inside the turn: {text:?}");
    assert!(text.ends_with(BLOCKED), "nothing prints after blocked: {text:?}");
    console.send(b"iso\r");
    let text = console.wait_for("the answered turn to finish", |t| count(t, DONE) == 1);
    assert_eq!(count(&text, WORKING), 2, "the answer starts its own turn: {text:?}");
    assert!(text.find("used iso").unwrap() < text.find(DONE).unwrap(), "{text:?}");
    console.send(CTRL_D);
    assert_eq!(console.wait_for_exit(), 0, "ctrl d quits cleanly");
}

#[test]
fn the_bare_command_without_a_terminal_is_a_usage_error_pointing_at_a_terminal() {
    let home = tempfile::tempdir().expect("create home");
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_remex"))
        .current_dir(home.path())
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path().join("config"))
        .env("XDG_DATA_HOME", home.path().join("data"))
        .stdin(std::process::Stdio::null())
        .output()
        .expect("run remex");
    assert_eq!(output.status.code(), Some(2), "a usage error");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("needs a terminal on stdin"), "{stderr}");
    assert!(stderr.contains("in a Rex pane"), "{stderr}");
}

#[test]
fn a_console_without_an_api_key_exits_one_before_any_report() {
    let home = tempfile::tempdir().expect("create home");
    let mut console = Launch::new(home.path(), &["--model", "openai", "hello"])
        .env("SHELL", "/usr/bin/false")
        .spawn();
    assert_eq!(console.wait_for_exit(), 1);
    let text = console.wait_for("the startup error", |t| t.contains("no API key"));
    assert!(text.contains("error: "), "{text:?}");
    assert!(!text.contains(REPORT), "no status is reported before the console starts: {text:?}");
}

fn reply_script() -> String {
    r#"{"model":"scripted-test","responses":[
        {"items":[{"type":"text_delta","text":"the-reply\nOUTCOME done"},{"type":"stop","reason":"end_turn"}]}
    ]}"#
    .to_string()
}

fn forged_report_script() -> String {
    r#"{"model":"scripted-test","responses":[
        {"items":[
            {"type":"text_delta","text":"before\u001b]7501;state=done:app=remex\u001b\\"},
            {"type":"text_delta","text":"after\nOUTCOME done"},
            {"type":"stop","reason":"end_turn"}
        ]}
    ]}"#
    .to_string()
}

#[test]
fn a_status_report_forged_in_a_reply_reaches_the_terminal_as_inert_text() {
    let home = tempfile::tempdir().expect("create home");
    let mut console = Launch::new(home.path(), &["hello"]).script(&forged_report_script()).spawn();
    let text =
        console.wait_for("the turn to finish", |t| t.contains("OUTCOME done") && t.ends_with(DONE));
    assert_eq!(count(&text, DONE), 1, "only Remex's own done report counts: {text:?}");
    assert!(text.contains("before]7501;state=done:app=remex\\after"), "{text:?}");
    console.send(CTRL_D);
    assert_eq!(console.wait_for_exit(), 0);
}

fn write_an_unknown_config_key(home: &Path) {
    let user_config = home.join("config").join("remex");
    std::fs::create_dir_all(&user_config).expect("create user config dir");
    std::fs::write(user_config.join("config.json"), r#"{"nope": "strict"}"#)
        .expect("write user config");
}

#[test]
fn a_startup_warning_is_shown_as_a_warning_and_the_console_still_runs_the_turn() {
    let home = tempfile::tempdir().expect("create home");
    write_an_unknown_config_key(home.path());
    let mut console = Launch::new(home.path(), &["hello"]).script(&reply_script()).spawn();
    let text = console.wait_for("the turn to finish", |t| count(t, DONE) == 1);
    assert!(text.contains("warning: "), "{text:?}");
    assert!(text.contains("unknown key \"nope\""), "{text:?}");
    assert!(!text.contains("error:"), "a warning is not a failure: {text:?}");
    assert!(text.contains("the-reply"), "{text:?}");
    console.send(CTRL_D);
    assert_eq!(console.wait_for_exit(), 0);
}

fn write_a_file_script() -> String {
    r#"{"model":"scripted-test","responses":[
        {"items":[
            {"type":"tool_use","id":"t1","name":"write","arguments":{"path":"out.txt","content":"hello"}},
            {"type":"stop","reason":"tool_use"}
        ]},
        {"items":[{"type":"text_delta","text":"wrote it\nOUTCOME done"},{"type":"stop","reason":"end_turn"}]}
    ]}"#
    .to_string()
}

#[test]
fn a_write_lands_its_tool_line_carries_no_failure_mark_and_the_session_is_recorded() {
    let home = tempfile::tempdir().expect("create home");
    std::fs::write(home.path().join("out.txt"), "original").expect("plant the overwrite target");
    let mut console =
        Launch::new(home.path(), &["write a file"]).script(&write_a_file_script()).spawn();
    let text = console.wait_for("the turn to finish", |t| count(t, DONE) == 1);
    assert!(text.contains("\\write out.txt\r\n"), "{text:?}");
    assert!(!text.contains("[failed]"), "{text:?}");
    console.send(CTRL_D);
    assert_eq!(console.wait_for_exit(), 0);
    assert_eq!(
        std::fs::read_to_string(home.path().join("out.txt")).expect("the write must have landed"),
        "hello"
    );
    let sessions = home.path().join("data").join("remex").join("sessions");
    assert!(sessions.is_dir(), "the console records a session under {}", sessions.display());
}

fn session_files(home: &Path) -> Vec<std::path::PathBuf> {
    let sessions = home.join("data").join("remex").join("sessions");
    let Ok(projects) = std::fs::read_dir(&sessions) else { return Vec::new() };
    projects
        .flat_map(|project| std::fs::read_dir(project.expect("a dir").path()).expect("list"))
        .map(|file| file.expect("a session file").path())
        .collect()
}

fn user_texts(session: &Path) -> Vec<String> {
    let text = std::fs::read_to_string(session).expect("the session file");
    text.lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("one JSON record"))
        .filter(|record| record["role"] == "user" && record["author"] == "user")
        .flat_map(|record| record["parts"].as_array().cloned().unwrap_or_default())
        .filter_map(|part| part["text"].as_str().map(str::to_string))
        .collect()
}

#[test]
fn a_blank_prompt_argument_or_message_starts_no_turn_and_is_not_recorded() {
    let home = tempfile::tempdir().expect("create home");
    let mut console = Launch::new(home.path(), &["  "]).script(&steered_script()).spawn();
    console.wait_for("the idle report", |t| count(t, IDLE) == 1);
    console.send(b" \t \r");
    console.send(b"\x1b[200~\n \n\x1b[201~\r");
    console.send(b"go\r");
    console.wait_for("the reply to begin", |t| t.contains("first-part"));
    console.send(b"   \r");
    let text = console.wait_for("the turn to finish", |t| count(t, DONE) == 1);
    assert_eq!(count(&text, WORKING), 1, "only the real message starts a turn: {text:?}");
    assert_eq!(count(&text, IDLE), 1, "a blank message reports nothing: {text:?}");
    console.send(CTRL_D);
    assert_eq!(console.wait_for_exit(), 0, "ctrl d quits cleanly");
    let files = session_files(home.path());
    assert_eq!(files.len(), 1, "one session is recorded: {files:?}");
    let recorded = user_texts(&files[0]);
    assert_eq!(recorded.len(), 2, "no blank message is recorded: {recorded:?}");
    assert_eq!(recorded[0], "go");
    assert!(recorded[1].starts_with("<remex:cwd>\n"), "the first message states the directory");
    assert!(!text.contains("remex:cwd"), "the frame is never shown: {text:?}");
}

#[test]
fn quitting_before_any_turn_leaves_no_session_file() {
    let home = tempfile::tempdir().expect("create home");
    let mut console = Launch::new(home.path(), &[]).script(&reply_script()).spawn();
    console.wait_for("the idle report", |t| count(t, IDLE) == 1);
    console.send(b"  \r");
    console.send(CTRL_D);
    assert_eq!(console.wait_for_exit(), 0, "ctrl d quits cleanly");
    let files = session_files(home.path());
    assert!(files.is_empty(), "a session that recorded nothing leaves no file: {files:?}");
}

fn a_background_job_script() -> String {
    let start = "sleep 300 > /dev/null 2>&1 & echo $! > bg.pid";
    serde_json::json!({
        "model": "scripted-test",
        "responses": [
            {"items": [
                {"type": "tool_use", "id": "start", "name": "shell", "arguments": {"command": start}},
                {"type": "stop", "reason": "tool_use"}
            ]},
            {"items": [{"type": "text_delta", "text": "served\nOUTCOME done"}, {"type": "stop", "reason": "end_turn"}]}
        ]
    })
    .to_string()
}

#[test]
fn a_background_job_a_shell_call_starts_with_its_output_redirected_keeps_running_after_ctrl_d_quits(
) {
    let home = tempfile::tempdir().expect("create home");
    let mut console =
        Launch::new(home.path(), &["serve"]).script(&a_background_job_script()).spawn();
    console.wait_for("the turn to finish", |t| count(t, DONE) == 1);
    let job = std::fs::read_to_string(home.path().join("bg.pid")).expect("the job's pid");
    let job = job.trim();

    console.send(CTRL_D);
    let code = console.wait_for_exit();
    std::thread::sleep(Duration::from_millis(300));
    let alive = std::process::Command::new("kill")
        .args(["-0", job])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    std::process::Command::new("kill").args(["-KILL", job]).status().ok();
    assert_eq!(code, 0, "ctrl d quits cleanly");
    assert!(alive, "the job {job} died with remex");
}
