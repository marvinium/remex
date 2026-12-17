mod pty;

use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc::{channel, Receiver};

use pty::{count, Launch, CTRL_D, DONE, IDLE, REPORT, WORKING};

const TOKEN: &str = "dummy-token-replace-me";

const RESUME_REPORT: &str = "\x1b]7577;pid=";

const CLEAR: &str = ":clear=1:mac=";

fn first_session_script() -> String {
    r#"{"model":"scripted-test","responses":[
        {"items":[
            {"type":"text_delta","text":"looking"},
            {"type":"tool_use","id":"t1","name":"shell","arguments":{"command":"echo hi"}},
            {"type":"stop","reason":"tool_use"}
        ]},
        {"items":[{"type":"text_delta","text":"fixed\nOUTCOME done"},{"type":"stop","reason":"end_turn"}]}
    ]}"#
    .to_string()
}

fn later_script() -> String {
    r#"{"model":"scripted-test","responses":[
        {"items":[{"type":"text_delta","text":"more done\nOUTCOME done"},{"type":"stop","reason":"end_turn"}]}
    ]}"#
    .to_string()
}

fn resume_id(text: &str) -> String {
    let (_, after) = text
        .split_once("resume: remex --resume ")
        .unwrap_or_else(|| panic!("the exit line names how to resume: {text:?}"));
    after.lines().next().unwrap_or_default().trim().to_string()
}

fn base64(text: &str) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(text)
}

#[test]
fn a_quit_session_names_its_resume_command_and_resuming_reprints_it_reports_idle_and_continues() {
    let home = tempfile::tempdir().expect("create home");
    let mut first = Launch::new(home.path(), &["fix", "it"])
        .script(&first_session_script())
        .env("OSC7577_TOKEN", TOKEN)
        .spawn();
    let text = first.wait_for("the turn to finish", |t| count(t, DONE) == 1);
    assert_eq!(count(&text, RESUME_REPORT), 1, "reported once the session is saved: {text:?}");
    assert!(text.find(RESUME_REPORT) > text.find(WORKING), "{text:?}");
    first.send(CTRL_D);
    assert_eq!(first.wait_for_exit(), 0);
    let text = first.wait_for("the clear report", |t| t.contains(CLEAR));
    let id = resume_id(&text);
    let exe = base64(env!("CARGO_BIN_EXE_remex"));
    let argv = format!(":argv={exe},LS1yZXN1bWU=,{}:cwd=", base64(&id));
    assert!(text.contains(&argv), "{text:?}");
    assert!(!text.contains(TOKEN), "the token is never shown: {text:?}");

    let mut resumed = Launch::new(home.path(), &["--resume", &id])
        .script(&later_script())
        .env("OSC7577_TOKEN", TOKEN)
        .spawn();
    let text = resumed.wait_for("the idle report", |t| t.contains(IDLE));
    assert!(
        text.contains("fix it\r\nlooking\r\nshell echo hi\r\nfixed\r\nOUTCOME done\r\n"),
        "the conversation is reprinted as it ran: {text:?}"
    );
    assert!(text.find("OUTCOME done") < text.find(REPORT), "reprint comes first: {text:?}");
    assert!(text.contains(&argv), "the resumed id is reported again: {text:?}");
    resumed.send(b"more\r");
    let text = resumed.wait_for("the next turn", |t| count(t, DONE) == 1);
    assert!(text.contains("more done"), "{text:?}");
    resumed.send(CTRL_D);
    assert_eq!(resumed.wait_for_exit(), 0);
    let text = resumed.wait_for("the clear report", |t| t.contains(CLEAR));
    assert_eq!(resume_id(&text), id, "the session keeps its id");

    let saved = std::fs::read_dir(home.path().join("data/remex/sessions"))
        .unwrap()
        .flat_map(|dir| std::fs::read_dir(dir.unwrap().path()).unwrap())
        .map(|file| std::fs::read_to_string(file.unwrap().path()).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(saved.len(), 1, "one file for both runs");
    assert_eq!(count(&saved[0], r#""t":"header""#), 1, "{}", saved[0]);
    assert!(saved[0].contains("more done"), "{}", saved[0]);
}

#[test]
fn a_session_ended_by_a_signal_keeps_its_resume_record() {
    for signal in ["-TERM", "-HUP"] {
        let home = tempfile::tempdir().expect("create home");
        let mut console = Launch::new(home.path(), &["fix", "it"])
            .script(&first_session_script())
            .env("OSC7577_TOKEN", TOKEN)
            .spawn();
        console.wait_for("the turn to finish", |t| count(t, DONE) == 1);
        let killed = std::process::Command::new("kill").args([signal, &console.pid()]).status();
        assert!(killed.is_ok_and(|status| status.success()), "{signal}");
        assert_ne!(console.wait_for_exit(), 0, "{signal}");
        let text = console.text();
        assert!(text.contains(RESUME_REPORT), "{signal}: {text:?}");
        assert!(!text.contains(CLEAR), "{signal}: the record must survive: {text:?}");
        assert!(!text.contains("resume: remex"), "{signal}: {text:?}");
    }
}

const STARTED: &str = "started";

fn hanging_script() -> String {
    let command = format!("echo go > {STARTED}; exec sleep 600");
    let call = serde_json::json!({
        "type": "tool_use", "id": "hang", "name": "shell", "arguments": {"command": command}
    });
    format!(
        r#"{{"model":"scripted-test","responses":[{{"items":[{call},{{"type":"stop","reason":"tool_use"}}]}}]}}"#
    )
}

fn ended_mid_command_by(signal: &str, home: &std::path::Path) -> (String, String) {
    let mut first = Launch::new(home, &["hang"]).script(&hanging_script()).spawn();
    let started = home.join(STARTED);
    let deadline = std::time::Instant::now() + pty::DEADLINE;
    while !started.exists() {
        assert!(std::time::Instant::now() < deadline, "{signal}: the command never started");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let killed = std::process::Command::new("kill").args([signal, &first.pid()]).status();
    assert!(killed.is_ok_and(|status| status.success()), "{signal}");
    assert_ne!(first.wait_for_exit(), 0, "{signal}");
    std::fs::remove_file(&started).expect("remove the start marker");
    saved_session(home)
}

fn saved_session(home: &std::path::Path) -> (String, String) {
    let files: Vec<std::path::PathBuf> = std::fs::read_dir(home.join("data/remex/sessions"))
        .unwrap()
        .flat_map(|dir| std::fs::read_dir(dir.unwrap().path()).unwrap())
        .map(|file| file.unwrap().path())
        .collect();
    assert_eq!(files.len(), 1, "{files:?}");
    let id = files[0].file_stem().unwrap().to_string_lossy().into_owned();
    (id, std::fs::read_to_string(&files[0]).unwrap())
}

#[test]
fn a_turn_cut_off_by_sigterm_or_sighup_continues_on_resume_and_its_command_is_not_run_again() {
    for signal in ["-TERM", "-HUP"] {
        let home = tempfile::tempdir().expect("create home");
        let (id, saved) = ended_mid_command_by(signal, home.path());
        assert!(!saved.contains("<remex:stopped>"), "{signal}: no stop is recorded: {saved}");
        let mut resumed =
            Launch::new(home.path(), &["--resume", &id]).script(&later_script()).spawn();
        let text = resumed.wait_for("the continued turn", |t| count(t, DONE) == 1);
        assert!(text.contains("more done"), "{signal}: {text:?}");
        assert!(text.find(WORKING) < text.find(DONE), "{signal}: {text:?}");
        assert!(!text.contains(IDLE), "{signal}: it never reports idle first: {text:?}");
        resumed.send(CTRL_D);
        assert_eq!(resumed.wait_for_exit(), 0, "{signal}");
        assert!(!home.path().join(STARTED).exists(), "{signal}: the cut-off command is not rerun");
        let (_, saved) = saved_session(home.path());
        assert!(saved.contains("<remex:resumed>"), "{signal}: {saved}");
        assert!(saved.contains("the session ended before this call finished"), "{signal}: {saved}");
    }
}

#[test]
fn a_turn_stopped_by_sigint_resumes_idle_and_does_not_continue() {
    let home = tempfile::tempdir().expect("create home");
    let (id, saved) = ended_mid_command_by("-INT", home.path());
    assert!(saved.contains("<remex:stopped>"), "{saved}");
    let mut resumed = Launch::new(home.path(), &["--resume", &id]).script(&later_script()).spawn();
    let text = resumed.wait_for("the idle report", |t| t.contains(IDLE));
    assert!(!text.contains(WORKING), "{text:?}");
    resumed.send(CTRL_D);
    assert_eq!(resumed.wait_for_exit(), 0);
    let (_, saved) = saved_session(home.path());
    assert!(!saved.contains("<remex:resumed>"), "{saved}");
    assert!(!home.path().join(STARTED).exists(), "the stopped command is not rerun");
}

#[test]
fn without_a_valid_token_nothing_is_reported_but_the_exit_line_still_names_the_resume() {
    for token in [None, Some("short")] {
        let home = tempfile::tempdir().expect("create home");
        let mut launch = Launch::new(home.path(), &["fix", "it"]).script(&first_session_script());
        if let Some(token) = token {
            launch = launch.env("OSC7577_TOKEN", token);
        }
        let mut console = launch.spawn();
        console.wait_for("the turn to finish", |t| count(t, DONE) == 1);
        console.send(CTRL_D);
        assert_eq!(console.wait_for_exit(), 0);
        let text = console.wait_for("the exit line", |t| t.contains("resume: remex --resume "));
        assert!(!text.contains("\x1b]7577;"), "{token:?}: {text:?}");
    }
}

#[test]
fn resuming_a_session_that_is_not_there_fails_naming_the_file() {
    let home = tempfile::tempdir().expect("create home");
    let mut console =
        Launch::new(home.path(), &["--resume", "1795543200_74877"]).script(&later_script()).spawn();
    assert_eq!(console.wait_for_exit(), 1);
    let text = console.wait_for("the startup error", |t| t.contains("1795543200_74877.jsonl"));
    assert!(text.contains("error: cannot resume: "), "{text:?}");
    assert!(!text.contains(REPORT), "{text:?}");
}

fn provider_listening() -> (String, Receiver<(String, String)>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a loopback port");
    let url = format!("http://{}/v1", listener.local_addr().expect("a bound address"));
    let (requests_tx, requests) = channel();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().map_while(Result::ok) {
            let Some(request) = read_request(&mut stream) else { continue };
            let _ = stream.write_all(
                b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
            );
            if requests_tx.send(request).is_err() {
                return;
            }
        }
    });
    (url, requests)
}

fn read_request(stream: &mut TcpStream) -> Option<(String, String)> {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte).ok()?;
        head.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&head).into_owned();
    let length = head
        .to_ascii_lowercase()
        .lines()
        .find_map(|line| line.strip_prefix("content-length:"))
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0u8; length];
    stream.read_exact(&mut body).ok()?;
    let line = head.lines().next().unwrap_or_default().to_string();
    Some((line, String::from_utf8_lossy(&body).into_owned()))
}

fn with_providers(home: &std::path::Path, providers: &str) {
    let dir = home.join("config/remex");
    std::fs::create_dir_all(&dir).expect("create the user config dir");
    let config = format!(r#"{{"providers": {providers}}}"#);
    std::fs::write(dir.join("config.json"), config).expect("write the user config");
}

fn session_on_a_named_provider(home: &std::path::Path, url: &str) -> (String, String) {
    with_providers(home, &format!(r#"{{"local": {{"base_url": "{url}"}}}}"#));
    let mut first = Launch::new(home, &["--model", "local/first", "fix", "it"])
        .script(&first_session_script())
        .spawn();
    first.wait_for("the turn to finish", |t| count(t, DONE) == 1);
    first.send(CTRL_D);
    assert_eq!(first.wait_for_exit(), 0, "the first run quits cleanly");
    let text = first.wait_for("the exit line", |t| t.contains("resume: remex --resume "));
    let id = resume_id(&text);
    let file = std::fs::read_dir(home.join("data/remex/sessions"))
        .unwrap()
        .flat_map(|dir| std::fs::read_dir(dir.unwrap().path()).unwrap())
        .map(|file| file.unwrap().path())
        .next()
        .expect("the session file");
    let saved = std::fs::read_to_string(&file).unwrap();
    assert!(saved.contains(r#""provider":"local","model":"scripted-test""#), "{saved}");
    (id, file.display().to_string())
}

#[test]
fn a_session_started_on_a_named_provider_resumes_against_that_provider_and_its_saved_model() {
    let home = tempfile::tempdir().expect("create home");
    let (url, requests) = provider_listening();
    let (id, _) = session_on_a_named_provider(home.path(), &url);

    let mut resumed = Launch::new(home.path(), &["--resume", &id])
        .env("REMEX_AUTO_UPGRADE", "0")
        .env("SHELL", "/usr/bin/false")
        .spawn();
    resumed.wait_for("the reprint", |t| t.contains("OUTCOME done"));
    resumed.send(b"more\r");
    let deadline = std::time::Instant::now() + pty::DEADLINE;
    let body = loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        let (line, body) = requests
            .recv_timeout(left)
            .unwrap_or_else(|_| panic!("no request reached the provider: {:?}", resumed.text()));
        if line.starts_with("POST /v1/responses ") {
            break body;
        }
    };
    let request: serde_json::Value = serde_json::from_str(&body).expect("a JSON request");
    assert_eq!(request["model"], "scripted-test", "{body}");
}

#[test]
fn resuming_a_session_whose_provider_the_config_no_longer_names_fails_naming_both() {
    let home = tempfile::tempdir().expect("create home");
    let (url, _requests) = provider_listening();
    let (id, file) = session_on_a_named_provider(home.path(), &url);
    with_providers(home.path(), "{}");

    let mut resumed = Launch::new(home.path(), &["--resume", &id]).script(&later_script()).spawn();
    assert_eq!(resumed.wait_for_exit(), 1);
    let text = resumed.wait_for("the startup error", |t| t.contains("no longer names"));
    let line = text.lines().find(|line| line.contains("error: ")).unwrap_or_default();
    assert!(line.contains(&format!("cannot resume: {file}: ")), "{text:?}");
    assert!(line.contains("provider \"local\""), "{text:?}");
    assert!(!text.contains(REPORT), "{text:?}");
}
