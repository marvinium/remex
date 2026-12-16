use std::path::Path;
use std::process::{Command, Output, Stdio};

fn status(args: &[&str], prepare: impl FnOnce(&Path)) -> Output {
    status_with(args, prepare, &[])
}

fn status_with(args: &[&str], prepare: impl FnOnce(&Path), env: &[(&str, &str)]) -> Output {
    let home = tempfile::tempdir().expect("create temp home");
    prepare(home.path());
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_remex"));
    cmd.current_dir(home.path());
    cmd.arg("status");
    cmd.args(args);
    cmd.env("HOME", home.path());
    cmd.env("XDG_CONFIG_HOME", home.path().join("config"));
    cmd.env("XDG_DATA_HOME", home.path().join("data"));
    cmd.env_remove("OPENAI_API_KEY");
    cmd.env_remove("DEEPSEEK_API_KEY");
    cmd.env("SHELL", "/usr/bin/false");
    cmd.env_remove("REMEX_TEST_SCRIPT");
    cmd.env_remove("REMEX_LOG");
    cmd.env_remove("REMEX_AUTO_UPGRADE");
    cmd.envs(env.iter().copied());
    cmd.stdin(Stdio::null());
    cmd.output().expect("spawn remex")
}

fn json_line(output: &Output) -> serde_json::Value {
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(0), "stdout: {stdout}");
    serde_json::from_str(stdout.trim()).expect("one JSON line")
}

#[test]
fn status_reports_the_resolved_settings() {
    let value = json_line(&status(&["--json"], |_| {}));
    assert!(value["version"].as_str().is_some_and(|v| !v.is_empty()), "{value}");
    for key in [
        "provider",
        "model",
        "base_url",
        "api_key_source",
        "workspace",
        "config_files",
        "warnings",
        "auto_upgrade",
        "auto_upgrade_reason",
    ] {
        assert!(value.get(key).is_some(), "{key} missing from {value}");
    }
}

#[test]
fn status_needs_no_api_key_and_no_terminal() {
    let output = status(&["--model", "openai"], |_| {});
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(0), "stdout: {stdout}");
    assert!(stdout.contains("openai"), "stdout: {stdout}");
    assert!(stdout.contains("api key          not found"), "stdout: {stdout}");
}

fn with_local_provider(home: &Path) {
    let user = home.join("config/remex");
    std::fs::create_dir_all(&user).expect("create the user config dir");
    std::fs::write(
        user.join("config.json"),
        r#"{"providers": {"local": {"base_url": "http://127.0.0.1:9/v1"}}, "model": "deepseek/v4"}"#,
    )
    .expect("write user config");
}

#[test]
fn status_names_the_provider_its_url_model_and_key_source_chosen_by_model_flag() {
    let value = json_line(&status(&["--json", "--model", "local/Qwen/Q3"], with_local_provider));
    assert_eq!(value["provider"], "local", "{value}");
    assert_eq!(value["base_url"], "http://127.0.0.1:9/v1", "{value}");
    assert_eq!(value["model"], "Qwen/Q3", "{value}");
    assert_eq!(value["api_key_source"], "none (this provider sets no api_key_env)", "{value}");
}

#[test]
fn status_says_auto_upgrade_is_off_for_a_binary_the_installer_did_not_place_and_why() {
    let value = json_line(&status(&["--json"], |_| {}));
    assert_eq!(value["auto_upgrade"], false, "{value}");
    let reason = value["auto_upgrade_reason"].as_str().unwrap_or_default();
    let expected = if cfg!(target_os = "macos") {
        "not installed by the installer at ~/.local/bin/remex"
    } else {
        "no prebuilt release for this platform"
    };
    assert_eq!(reason, expected, "{value}");

    let off = json_line(&status_with(&["--json"], |_| {}, &[("REMEX_AUTO_UPGRADE", "0")]));
    assert_eq!(off["auto_upgrade"], false, "{off}");
    assert_eq!(off["auto_upgrade_reason"], "disabled by REMEX_AUTO_UPGRADE=0", "{off}");

    let text = status_with(&[], |_| {}, &[("REMEX_AUTO_UPGRADE", "0")]);
    let stdout = String::from_utf8_lossy(&text.stdout);
    assert!(
        stdout.contains("auto-upgrade     off (disabled by REMEX_AUTO_UPGRADE=0)"),
        "stdout: {stdout}"
    );
}
