use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::SystemTime;

use remex::agent::install_tls_provider;
use remex::agent::upgrade::{
    auto_upgrade_switch, upgrade_if_due, Install, Outcome, Source, Version, AUTO_UPGRADE_ENV,
};

fn login_shell_exporting(dir: &Path, assignment: &str) -> PathBuf {
    let path = dir.join("login-shell");
    let body = format!(
        "#!/bin/sh\nif [ \"$1 $2 $3\" = \"-l -i -c\" ]; then\n  \
         echo 'Welcome, this profile prints a banner'\n  \
         {assignment}\n  exec /bin/sh -c \"$4\"\nfi\nexit 1\n"
    );
    std::fs::write(&path, body).expect("write the fake shell");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
        .expect("make the fake shell executable");
    path
}

fn counts_connections() -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a loopback port");
    let url = format!("http://{}", listener.local_addr().expect("a bound address"));
    let seen = Arc::new(AtomicUsize::new(0));
    let count = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().map_while(Result::ok) {
            count.fetch_add(1, Ordering::SeqCst);
            drop(stream);
        }
    });
    (url, seen)
}

#[tokio::test]
async fn a_zero_from_the_login_shell_stops_a_due_check_before_any_request_or_stamp() {
    install_tls_provider();
    let home = tempfile::tempdir().expect("a temp home");
    let shell = login_shell_exporting(home.path(), &format!("export {AUTO_UPGRADE_ENV}=0"));
    std::env::remove_var(AUTO_UPGRADE_ENV);
    std::env::set_var("SHELL", &shell);
    let install = Install::for_home(home.path(), None);
    let (url, seen) = counts_connections();
    let source = Source {
        repo_url: url,
        target: "aarch64-apple-darwin".into(),
        current: Version::parse("0.1.0").expect("a version"),
    };

    let outcome = upgrade_if_due(&install, &source, SystemTime::now(), auto_upgrade_switch).await;

    assert_eq!(outcome, Outcome::Disabled, "the login shell's opt-out is honoured");
    assert_eq!(seen.load(Ordering::SeqCst), 0, "no request is made");
    assert!(!install.state_dir.exists(), "a disabled check records nothing");
}

fn installed_status(home: &Path, shell: &Path) -> serde_json::Value {
    let binary = home.join(".local/bin/remex");
    std::fs::create_dir_all(binary.parent().expect("a bin dir")).expect("create ~/.local/bin");
    std::fs::copy(env!("CARGO_BIN_EXE_remex"), &binary).expect("install the binary");
    let output = Command::new(&binary)
        .current_dir(home)
        .args(["status", "--json"])
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_STATE_HOME", home.join("state"))
        .env("SHELL", shell)
        .env("DEEPSEEK_API_KEY", "sk-status-test")
        .env_remove(AUTO_UPGRADE_ENV)
        .env_remove("REMEX_TEST_SCRIPT")
        .env_remove("REMEX_LOG")
        .stdin(Stdio::null())
        .output()
        .expect("run the installed remex");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(0), "stdout: {stdout}");
    serde_json::from_str(stdout.trim()).expect("one JSON line")
}

#[test]
fn status_of_the_installers_binary_reports_the_login_shells_opt_out() {
    let home = tempfile::tempdir().expect("a temp home");
    let off = login_shell_exporting(home.path(), &format!("export {AUTO_UPGRADE_ENV}=0"));
    let value = installed_status(home.path(), &off);
    assert_eq!(value["auto_upgrade"], false, "{value}");
    let expected = if cfg!(target_os = "macos") {
        "disabled by REMEX_AUTO_UPGRADE=0"
    } else {
        "no prebuilt release for this platform"
    };
    assert_eq!(value["auto_upgrade_reason"], expected, "{value}");

    let silent = tempfile::tempdir().expect("a second temp home");
    let value = installed_status(silent.path(), Path::new("/usr/bin/false"));
    assert_eq!(value["auto_upgrade"], cfg!(target_os = "macos"), "{value}");
    assert!(!silent.path().join("state/remex").exists(), "status never checks for a release");
}
