mod pty;

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Instant;

use pty::Launch;
use remex::agent::{
    AgentConfig, Config, Endpoint, KeyOrigin, ShellTool, Tool, LOGIN_SHELL_TIMEOUT,
};
use serde_json::json;

const KEY_ENV: &str = "DEEPSEEK_API_KEY";
const KEY: &str = "sk-loginShell7Key3Value9Abc";
const UNPATTERNED_ENV: &str = "REMEX_GATEWAY_AUTH";
const UNPATTERNED_KEY: &str = "lS7kQ2vN9xR4mT6pW8zY";

fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write the fake shell");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
        .expect("make the fake shell executable");
    path
}

fn login_shell_exporting(dir: &Path, name: &str, value: &str) -> PathBuf {
    script(
        dir,
        "login-shell",
        &format!(
            "if [ \"$1 $2 $3\" = \"-l -i -c\" ]; then\n  \
             echo 'Welcome, this profile prints a banner'\n  \
             export {name}={value}\n  exec /bin/sh -c \"$4\"\nfi\nexit 1"
        ),
    )
}

fn status(home: &Path, shell: &Path, key: Option<&str>) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_remex"));
    cmd.current_dir(home)
        .args(["status", "--json"])
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("SHELL", shell)
        .env_remove("OPENAI_API_KEY")
        .env_remove("REMEX_TEST_SCRIPT")
        .env_remove("REMEX_LOG")
        .stdin(Stdio::null());
    match key {
        Some(key) => cmd.env(KEY_ENV, key),
        None => cmd.env_remove(KEY_ENV),
    };
    cmd.output().expect("run remex status")
}

fn key_source(output: &Output) -> serde_json::Value {
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(0), "stdout: {stdout}");
    let value: serde_json::Value = serde_json::from_str(stdout.trim()).expect("one JSON line");
    value["api_key_source"].clone()
}

#[test]
fn a_key_missing_from_the_environment_comes_from_an_interactive_login_shell_and_status_names_only_its_source(
) {
    let home = tempfile::tempdir().expect("create home");
    let shell = login_shell_exporting(home.path(), KEY_ENV, KEY);
    let output = status(home.path(), &shell, None);
    assert_eq!(key_source(&output), "login-shell:DEEPSEEK_API_KEY");
    let printed = [output.stdout, output.stderr].concat();
    assert!(!String::from_utf8_lossy(&printed).contains(KEY), "status printed the key");
}

#[test]
fn the_login_shell_runs_without_a_controlling_terminal_so_an_interactive_one_never_waits_on_it() {
    let home = tempfile::tempdir().expect("create home");
    let shell = script(
        home.path(),
        "tty-shell",
        &format!(
            "if (exec </dev/tty) 2>/dev/null; then exec sleep 60; fi\n\
             export {KEY_ENV}={KEY}\nexec /bin/sh -c \"$4\""
        ),
    );
    let started = Instant::now();
    let mut console = Launch::new(home.path(), &["status"]).env("SHELL", &shell).spawn();
    assert_eq!(console.wait_for_exit(), 0, "status succeeds");
    let text = console.text();
    assert!(text.contains("login-shell:DEEPSEEK_API_KEY"), "{text:?}");
    assert!(started.elapsed() < LOGIN_SHELL_TIMEOUT, "{:?}", started.elapsed());
}

#[test]
fn a_key_in_the_environment_never_starts_the_login_shell() {
    let home = tempfile::tempdir().expect("create home");
    let started = home.path().join("login-shell-started");
    let shell = script(home.path(), "marking-shell", &format!("touch '{}'", started.display()));
    let output = status(home.path(), &shell, Some(KEY));
    assert_eq!(key_source(&output), "env:DEEPSEEK_API_KEY");
    assert!(!started.exists(), "the login shell ran although the key was set");
}

#[test]
fn a_shell_that_gives_no_key_leaves_the_key_not_found() {
    let home = tempfile::tempdir().expect("create home");
    let shell = script(home.path(), "keyless-shell", "exit 0");
    assert_eq!(key_source(&status(home.path(), &shell, None)), serde_json::Value::Null);
}

#[test]
fn a_login_shell_that_outlives_the_timeout_is_killed_and_the_missing_key_error_names_the_variable()
{
    let home = tempfile::tempdir().expect("create home");
    let pid_file = home.path().join("slow-shell.pid");
    let shell = script(
        home.path(),
        "slow-shell",
        &format!("echo $$ > '{}'\nexec sleep 60", pid_file.display()),
    );
    let started = Instant::now();
    let mut console = Launch::new(home.path(), &["hello"]).env("SHELL", &shell).spawn();
    assert_eq!(console.wait_for_exit(), 1, "a missing key fails startup");
    let waited = started.elapsed();
    assert!(waited >= LOGIN_SHELL_TIMEOUT, "remex gave up before the timeout: {waited:?}");
    let text = console.wait_for("the startup error", |t| t.contains("no API key"));
    assert!(text.contains("error: no API key found in DEEPSEEK_API_KEY"), "{text:?}");
    assert!(text.contains("login shell"), "{text:?}");

    let pid = std::fs::read_to_string(&pid_file).expect("the slow shell started");
    let alive = Command::new("kill").args(["-0", pid.trim()]).stderr(Stdio::null()).status();
    assert!(!alive.expect("run kill -0").success(), "the timed-out shell {pid} still runs");
}

#[tokio::test]
async fn a_login_shell_key_is_redacted_and_reaches_tool_shells_exactly_like_an_environment_key() {
    let dir = tempfile::tempdir().expect("create a project");
    std::env::remove_var(UNPATTERNED_ENV);
    std::env::set_var("SHELL", login_shell_exporting(dir.path(), UNPATTERNED_ENV, UNPATTERNED_KEY));
    let mut config = Config::default();
    config.endpoints.push(Endpoint::new("gw", "https://gw.example/v1", Some(UNPATTERNED_ENV)));
    assert!(config.select("gw", Some("m".into())));

    config.adopt_login_shell_key();
    assert_eq!(config.endpoint.key_origin, KeyOrigin::LoginShell);
    assert_eq!(config.endpoint.resolve_key().value(), Some(UNPATTERNED_KEY));

    let agent = AgentConfig::from_config(dir.path(), &config);
    let raw = ShellTool
        .execute(json!({"command": format!("printenv {UNPATTERNED_ENV}")}), &agent.context)
        .await
        .expect("run printenv")
        .content;
    assert_eq!(raw, format!("{UNPATTERNED_KEY}\n[exit code 0]"), "the tool shell inherits it");
    let (seen, _) = agent.context.redact_tool_output("shell", &raw);
    assert!(!seen.contains(UNPATTERNED_KEY), "the key reached the model: {seen}");
    assert!(seen.contains(&format!("[REDACTED:env:{UNPATTERNED_ENV}]")), "{seen}");
}
