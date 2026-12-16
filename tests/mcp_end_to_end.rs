mod pty;

use pty::{count, Launch, CTRL_D, DONE, ERROR_REPORT};

const FAKE_SERVER: &str = include_str!("fixtures/fake_mcp_server.py");

const ECHOED: &str = "hello-from-remex-t5";

fn servers(entries: serde_json::Value) -> String {
    serde_json::to_string_pretty(&serde_json::json!({"mcp_servers": entries}))
        .expect("a config serializes")
}

struct Rig {
    home: tempfile::TempDir,
    project: tempfile::TempDir,
}

impl Rig {
    fn new(mode: &str) -> Self {
        let home = tempfile::tempdir().expect("temp home");
        let project = tempfile::tempdir().expect("temp project");
        let script = home.path().join("fake_mcp_server.py");
        std::fs::write(&script, FAKE_SERVER).expect("write the fake server");

        let section = servers(serde_json::json!({
            "fake": {
                "command": "python3",
                "args": [
                    script.to_string_lossy(),
                    mode,
                    Self::log_path(&home).to_string_lossy(),
                ],
            }
        }));
        let rig = Self { home, project };
        rig.write_user_config(&section);
        rig
    }

    fn log_path(home: &tempfile::TempDir) -> std::path::PathBuf {
        home.path().join("fake.log")
    }

    fn write_user_config(&self, body: &str) {
        let dir = self.home.path().join("config/remex");
        std::fs::create_dir_all(&dir).expect("create the user config dir");
        std::fs::write(dir.join("config.json"), body).expect("write the user config");
    }

    fn server_log(&self) -> String {
        std::fs::read_to_string(Self::log_path(&self.home)).unwrap_or_default()
    }

    fn debug_log(&self) -> String {
        std::fs::read_to_string(self.home.path().join("remex.log")).unwrap_or_default()
    }

    fn script() -> String {
        format!(
            r#"{{"model":"scripted","responses":[
                {{"items":[
                    {{"type":"tool_use","id":"t1","name":"mcp_call","arguments":{{"server":"fake","tool":"echo","arguments":{{"text":"{ECHOED}"}}}}}},
                    {{"type":"stop","reason":"tool_use"}}
                ]}},
                {{"items":[{{"type":"text_delta","text":"answered\nOUTCOME done"}},{{"type":"stop","reason":"end_turn"}}]}}
            ]}}"#
        )
    }

    fn shell_script(command: &str) -> String {
        let call = serde_json::json!({
            "type": "tool_use", "id": "s1", "name": "shell", "arguments": {"command": command}
        });
        serde_json::json!({"model": "scripted", "responses": [
            {"items": [call, {"type": "stop", "reason": "tool_use"}]},
            {"items": [
                {"type": "text_delta", "text": "answered\nOUTCOME done"},
                {"type": "stop", "reason": "end_turn"}
            ]}
        ]})
        .to_string()
    }

    fn run(&self) -> String {
        self.run_with(&[])
    }

    fn run_with(&self, env: &[(&str, &str)]) -> String {
        self.run_script(&Self::script(), env)
    }

    fn run_script(&self, script: &str, env: &[(&str, &str)]) -> String {
        let mut launch = Launch::new(self.home.path(), &["call the remote tool"])
            .script(script)
            .cwd(self.project.path())
            .env("REMEX_LOG", self.home.path().join("remex.log"));
        for (key, value) in env {
            launch = launch.env(key, value);
        }
        let mut console = launch.spawn();
        let text =
            console.wait_for("the turn to settle", |t| count(t, DONE) + count(t, ERROR_REPORT) > 0);
        console.send(CTRL_D);
        assert_eq!(console.wait_for_exit(), 0, "{text:?}");
        text
    }
}

fn assert_one_mcp_call(screen: &str, failed: bool) {
    assert_eq!(count(screen, DONE), 1, "the turn ends done: {screen:?}");
    assert_eq!(count(screen, ERROR_REPORT), 0, "{screen:?}");
    let lines = screen.split("\r\n").flat_map(|line| line.split("\x1b\\"));
    let calls: Vec<&str> = lines.filter(|l| l.starts_with("mcp_call ")).collect();
    assert_eq!(calls.len(), 1, "one call is shown: {screen:?}");
    assert_eq!(calls[0].ends_with(" [failed]"), failed, "{:?}", calls[0]);
}

fn exec_end(log: &str) -> String {
    log.lines().filter(|l| l.contains("exec end")).collect::<Vec<_>>().join("\n")
}

#[test]
fn a_user_declared_server_is_connected_registered_called_and_answers_the_model() {
    let rig = Rig::new("roundtrip");
    let screen = rig.run();
    assert_one_mcp_call(&screen, false);
    assert!(!screen.contains("warning:"), "an unclaimed server must start silently: {screen:?}");

    let server_log = rig.server_log();
    assert!(server_log.contains("handshake"), "server log: {server_log}");
    assert!(
        server_log.contains("tools/call #1 echo"),
        "the call must reach the server under its remote name, not the prefixed one; \
         server log: {server_log}"
    );

    let executed = exec_end(&rig.debug_log());
    assert!(executed.contains("is_error=false"), "exec end: {executed}");
    assert!(
        executed.contains(&format!("fake-mcp echoes: {ECHOED}")),
        "the server's own words must come back to the model; exec end: {executed}"
    );
}

#[test]
fn with_nothing_configured_mcp_call_is_an_unknown_tool_and_spawns_nothing() {
    let rig = Rig::new("roundtrip");
    rig.write_user_config("{}");
    assert_one_mcp_call(&rig.run(), true);

    assert!(rig.server_log().is_empty(), "nothing may be spawned: {}", rig.server_log());
    let executed = exec_end(&rig.debug_log());
    assert!(
        executed.contains("is_error=true"),
        "with no server the same call must fail; exec end: {executed}"
    );
    assert!(
        executed.contains("unknown tool: mcp_call"),
        "with no server mcp_call is not registered; exec end: {executed}"
    );
}

#[test]
fn an_oversized_mcp_result_reaches_the_loop_uncut_so_the_cap_leaves_a_handle() {
    let rig = Rig::new("huge");
    assert_one_mcp_call(&rig.run(), false);

    let log = rig.debug_log();
    assert!(log.contains("result truncated id=t1 cap=65536 of 100011"), "{log}");
}

fn alive(pid: u32) -> bool {
    i32::try_from(pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
        .is_some_and(|pid| rustix::process::test_kill_process(pid).is_ok())
}

#[test]
fn an_mcp_server_and_every_process_it_started_are_gone_after_the_console_quits() {
    let rig = Rig::new("roundtrip");
    let script = rig.home.path().join("fake_mcp_server.py");
    let pids = rig.home.path().join("server.pids");
    let launch = format!(
        "sleep 600 </dev/null >/dev/null 2>&1 & echo $! >> {pids}; echo $$ >> {pids}; \
         exec python3 {script} roundtrip {log}",
        pids = pids.display(),
        script = script.display(),
        log = Rig::log_path(&rig.home).display(),
    );
    rig.write_user_config(&servers(serde_json::json!({
        "fake": {"command": "sh", "args": ["-c", launch]}
    })));
    assert_one_mcp_call(&rig.run(), false);

    let started: Vec<u32> = std::fs::read_to_string(&pids)
        .unwrap_or_default()
        .split_whitespace()
        .filter_map(|pid| pid.parse().ok())
        .collect();
    assert_eq!(started.len(), 2, "the server and its child: {started:?}");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while started.iter().any(|&pid| alive(pid)) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let left: Vec<u32> = started.into_iter().filter(|&pid| alive(pid)).collect();
    assert!(left.is_empty(), "still running after the console quit: {left:?}");
}

#[test]
fn what_a_server_writes_on_stderr_reaches_the_debug_log_redacted() {
    let token = "ghp_016C7e42F292c6912E7710c838347Ae178B4a";
    let named = "fake-service-9xKq2mWvT4bYnZ7rLpD8";
    let rig = Rig::new("roundtrip");
    let script = rig.home.path().join("fake_mcp_server.py");
    let launch = format!(
        "echo \"connecting with {token} and $FAKE_SERVICE_TOKEN\" >&2; \
         exec python3 {script} roundtrip {log}",
        script = script.display(),
        log = Rig::log_path(&rig.home).display(),
    );
    rig.write_user_config(&servers(serde_json::json!({
        "fake": {"command": "sh", "args": ["-c", launch], "env": ["FAKE_SERVICE_TOKEN"]}
    })));
    assert_one_mcp_call(&rig.run_with(&[("FAKE_SERVICE_TOKEN", named)]), false);

    let log = rig.debug_log();
    assert!(log.contains("connecting with"), "the stderr line is logged: {log}");
    assert!(!log.contains(token), "a token shape reached the debug log: {log}");
    assert!(!log.contains(named), "a named env value reached the debug log: {log}");
}

fn shell_wrote(rig: &Rig, command: &str, env: &[(&str, &str)]) -> String {
    let out = rig.project.path().join("out.txt");
    let command = format!("{{ {command}; }} > {} 2>&1", out.display());
    let screen = rig.run_script(&Rig::shell_script(&command), env);
    assert_eq!(count(&screen, DONE), 1, "the turn ends done: {screen:?}");
    std::fs::read_to_string(&out).unwrap_or_else(|err| panic!("{err}: {screen:?}"))
}

#[test]
fn a_shell_command_calls_an_mcp_tool_through_the_running_session() {
    let rig = Rig::new("roundtrip");
    let wrote = shell_wrote(
        &rig,
        r#""$REMEX" mcp_call fake echo '{"text":"one"}'; echo "exit=$?"; echo "socket=$REMEX_MCP_SOCKET""#,
        &[],
    );
    let mut lines = wrote.lines();
    assert_eq!(lines.next(), Some("fake-mcp echoes: one"), "{wrote}");
    assert_eq!(lines.next(), Some("exit=0"), "{wrote}");
    let socket = lines.next().and_then(|l| l.strip_prefix("socket=")).expect("a socket line");
    assert!(socket.ends_with(".sock"), "{socket}");
    assert!(!std::path::Path::new(socket).exists(), "the socket outlived the session: {socket}");
    assert!(rig.debug_log().contains("mcp.bridge call server=fake tool=echo ok=true"));
}

#[test]
fn a_shell_loop_and_a_pipe_drive_several_calls_from_one_shell_command() {
    let rig = Rig::new("roundtrip");
    let wrote = shell_wrote(
        &rig,
        r#"for page in 1 2 3; do "$REMEX" mcp_call fake echo "{\"text\":\"page-$page\"}"; done; printf '{"text":"piped"}' | "$REMEX" mcp_call fake echo -"#,
        &[],
    );
    assert_eq!(
        wrote,
        "fake-mcp echoes: page-1\nfake-mcp echoes: page-2\nfake-mcp echoes: page-3\n\
         fake-mcp echoes: piped\n"
    );
    assert_eq!(rig.server_log().matches("tools/call").count(), 4, "{}", rig.server_log());
    assert_eq!(rig.server_log().matches("handshake").count(), 1, "{}", rig.server_log());
}

#[test]
fn a_failed_call_from_the_shell_exits_non_zero_with_one_line_on_stderr() {
    let rig = Rig::new("roundtrip");
    let wrote = shell_wrote(
        &rig,
        r#""$REMEX" mcp_call fake nope 2>err.txt; echo "exit=$?"; cat err.txt"#,
        &[],
    );
    let lines: Vec<&str> = wrote.lines().collect();
    assert_eq!(lines.len(), 2, "{wrote}");
    assert_eq!(lines[0], "exit=1");
    assert!(lines[1].starts_with("error: MCP server 'fake' does not offer a tool named 'nope'"));
}

#[test]
fn with_no_mcp_server_configured_a_shell_child_has_neither_variable() {
    let rig = Rig::new("roundtrip");
    rig.write_user_config("{}");
    let inherited = [("REMEX", "/stale/remex"), ("REMEX_MCP_SOCKET", "/stale/remex-1.sock")];
    let wrote = shell_wrote(
        &rig,
        r#"printf '%s|%s\n' "${REMEX-unset}" "${REMEX_MCP_SOCKET-unset}"; "$REMEX" mcp_call fake echo"#,
        &inherited,
    );
    assert!(wrote.starts_with("unset|unset\n"), "{wrote}");
    assert!(rig.server_log().is_empty(), "nothing may be spawned: {}", rig.server_log());
}

#[test]
fn outside_a_session_the_subcommand_refuses_without_reading_any_config() {
    let home = tempfile::tempdir().expect("temp home");
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_remex"))
        .args(["mcp_call", "fake", "echo", "{}"])
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path().join("missing"))
        .env_remove("REMEX_MCP_SOCKET")
        .output()
        .expect("remex runs");
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(stderr.lines().count(), 1, "{stderr}");
    assert!(stderr.contains("only works inside a Remex session's shell"), "{stderr}");
}
