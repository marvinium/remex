mod pty;

use std::process::{Command, Stdio};
use std::time::Duration;

use pty::{Console, Launch};

const SHELL_PID_FILE: &str = "shell.pid";

const MORE_THAN_A_PTY_HOLDS: usize = 1 << 18;

fn a_command_that_ignores_sigterm_script(reply_first: &str) -> String {
    let command = format!("trap '' TERM; echo $$ > {SHELL_PID_FILE}; exec sleep 600");
    let reply = serde_json::json!({"type": "text_delta", "text": reply_first});
    let call = serde_json::json!({
        "type": "tool_use", "id": "hang", "name": "shell", "arguments": {"command": command}
    });
    format!(
        r#"{{"model":"scripted-test","responses":[{{"items":[{reply},{call},{{"type":"stop","reason":"tool_use"}}]}}]}}"#
    )
}

struct Hanging {
    console: Console,
    shell_pid: String,
    _home: tempfile::TempDir,
}

fn a_console_running_a_hanging_command() -> Hanging {
    a_console_running_a_hanging_command_after("", false)
}

fn a_console_running_a_hanging_command_after(reply_first: &str, stall_output: bool) -> Hanging {
    let home = tempfile::tempdir().expect("create temp home");
    let mut launch = Launch::new(home.path(), &["hang"])
        .script(&a_command_that_ignores_sigterm_script(reply_first));
    if stall_output {
        launch = launch.leave_output_unread();
    }
    let console = launch.spawn();
    let pid_file = home.path().join(SHELL_PID_FILE);
    let shell_pid = poll(Duration::from_secs(20), || {
        std::fs::read_to_string(&pid_file).ok().filter(|pid| pid.ends_with('\n'))
    })
    .expect("the command never started")
    .trim()
    .to_string();
    Hanging { console, shell_pid, _home: home }
}

fn poll<T>(within: Duration, mut probe: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = std::time::Instant::now() + within;
    loop {
        if let Some(found) = probe() {
            return Some(found);
        }
        if std::time::Instant::now() > deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn send(signal: &str, pid: &str) -> bool {
    Command::new("kill")
        .args([signal, pid])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn command_gone_within(shell_pid: &str, within: Duration) -> bool {
    let gone = poll(within, || (!send("-0", shell_pid)).then_some(())).is_some();
    if !gone {
        send("-KILL", shell_pid);
    }
    gone
}

#[test]
fn a_stop_signal_ends_the_console_with_one_and_kills_a_command_that_ignores_sigterm() {
    let stop = |signal: &str| {
        let mut hanging = a_console_running_a_hanging_command();
        assert!(send(signal, &hanging.console.pid()), "{signal}");
        let code = hanging.console.exit_code_within(Duration::from_secs(15));
        let gone = command_gone_within(&hanging.shell_pid, Duration::from_secs(5));
        (code, gone)
    };
    let ended = std::thread::scope(|scope| {
        let stopped = ["-TERM", "-INT", "-HUP"].map(|signal| scope.spawn(move || stop(signal)));
        stopped.map(|stopped| stopped.join().expect("no panic"))
    });
    assert_eq!(ended, [(Some(1), true); 3], "exit code and whether the command is gone");
}

#[test]
fn signals_within_two_seconds_of_the_first_ask_for_the_same_clean_exit() {
    let mut hanging = a_console_running_a_hanging_command();
    let remex = hanging.console.pid();
    assert!(send("-TERM", &remex));
    std::thread::sleep(Duration::from_millis(300));
    assert!(send("-HUP", &remex));

    let code = hanging.console.exit_code_within(Duration::from_secs(15));
    let gone = command_gone_within(&hanging.shell_pid, Duration::from_secs(5));
    assert_eq!(code, Some(1));
    assert!(gone, "the command outlived remex");
}

#[test]
fn a_signal_after_the_clean_exit_had_two_seconds_forces_the_exit_with_130() {
    let stalls_on_output = "x".repeat(MORE_THAN_A_PTY_HOLDS);
    let mut hanging = a_console_running_a_hanging_command_after(&stalls_on_output, true);
    let remex = hanging.console.pid();
    assert!(send("-TERM", &remex));
    std::thread::sleep(Duration::from_millis(2300));
    let running = hanging.console.child.try_wait().ok().flatten().is_none();
    assert!(running, "unread output holds the exit");
    assert!(send("-TERM", &remex));

    let code = hanging.console.exit_code_within(Duration::from_secs(2));
    let gone = command_gone_within(&hanging.shell_pid, Duration::from_secs(5));
    assert_eq!(code, Some(130));
    assert!(gone, "the command outlived remex");
}

#[test]
fn a_stop_still_running_ten_seconds_after_the_only_signal_is_forced_with_130() {
    let stalls_on_output = "x".repeat(MORE_THAN_A_PTY_HOLDS);
    let mut hanging = a_console_running_a_hanging_command_after(&stalls_on_output, true);
    assert!(send("-HUP", &hanging.console.pid()));

    let code = hanging.console.exit_code_within(Duration::from_secs(15));
    let gone = command_gone_within(&hanging.shell_pid, Duration::from_secs(5));
    assert_eq!(code, Some(130), "a closed terminal sends no further signal to force the exit");
    assert!(gone, "the command outlived remex");
}
