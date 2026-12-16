use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;

const SCRIPT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/sandbox.sh");
const REV: &str = "0123456789abcdef0123456789abcdef01234567";

struct Fake {
    home: tempfile::TempDir,
    status: String,
    os: &'static str,
    profile_exists: bool,
}

impl Fake {
    fn new(base_url: &str, key_source: &str) -> Self {
        let status = format!(
            r#"{{"version":"0.1.0","provider":"gw_main","model":"m","base_url":"{base_url}","api_key_source":{key_source},"workspace":"/w","config_files":[],"warnings":[]}}"#
        );
        Self { home: tempfile::tempdir().unwrap(), status, os: "Darwin", profile_exists: false }
    }

    fn home(&self) -> &Path {
        self.home.path()
    }

    fn file(&self, rel: &str) -> String {
        std::fs::read_to_string(self.home().join(rel)).unwrap_or_default()
    }

    fn calls(&self) -> Vec<String> {
        self.file("calls.log").lines().map(str::to_string).collect()
    }

    fn run(&self) -> Output {
        let mut cmd = Command::new("/bin/sh");
        cmd.arg(SCRIPT)
            .env_clear()
            .env("HOME", self.home())
            .env("PATH", format!("{}:/usr/bin:/bin", stubs().display()))
            .env("FAKE_OS", self.os)
            .env("FAKE_STATUS", &self.status);
        if self.profile_exists {
            cmd.env("FAKE_PROFILE_EXISTS", "1");
        }
        cmd.output().expect("run the sandbox script")
    }
}

fn stubs() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("sandbox-script-stubs");
        std::fs::create_dir_all(&dir).unwrap();
        let docker =
            r#"case "$1" in context) echo "unix://$HOME/.colima/default/docker.sock" ;; esac"#;
        let openshell = r#"case "$1 $2" in
  'status ') echo 'Status: Connected' ;;
  'profile describe') [ -n "${FAKE_PROFILE_EXISTS:-}" ] ;;
esac"#;
        let curl = format!("echo {REV}");
        let bodies = [
            ("uname", r#"echo "$FAKE_OS""#),
            ("remex", r#"printf '%s\n' "$FAKE_STATUS""#),
            ("docker", docker),
            ("brew", ""),
            ("curl", curl.as_str()),
            ("openshell", openshell),
        ];
        for (name, body) in bodies {
            let path = dir.join(name);
            let script =
                format!("#!/bin/sh\nprintf '%s\\n' \"{name} $*\" >> \"$HOME/calls.log\"\n{body}\n");
            if std::fs::read_to_string(&path).ok().as_deref() != Some(script.as_str()) {
                std::fs::write(&path, script).unwrap();
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        dir
    })
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn position(calls: &[String], prefix: &str) -> usize {
    calls
        .iter()
        .position(|c| c.starts_with(prefix))
        .unwrap_or_else(|| panic!("no call starting with {prefix:?}: {calls:#?}"))
}

#[test]
fn a_fresh_mac_gets_every_file_and_a_provider_bound_to_the_remex_endpoint() {
    let fake = Fake::new("https://gw.example.com:8443/v1", r#""env:GW_TOKEN""#);
    let output = fake.run();
    assert!(output.status.success(), "{}", stderr(&output));

    let gateway = fake.file(".config/openshell/gateway.toml");
    let socket = fake.home().join(".colima/default/docker.sock");
    assert!(gateway.contains(&format!("socket_path = \"{}\"", socket.display())), "{gateway}");
    for line in [
        "compute_driver = \"docker\"",
        "grpc_endpoint = \"https://host.docker.internal:17670\"",
        "allow_driver_config = true",
        "enable_bind_mounts = true",
        "enabled = false",
    ] {
        assert!(gateway.contains(line), "{line} missing from {gateway}");
    }

    let profile = fake.file(".config/remex-sandbox/provider.yaml");
    for line in [
        "id: remex-gw-main",
        "env_vars: [GW_TOKEN]",
        "host: gw.example.com",
        "port: 8443",
        "enforcement: enforce",
    ] {
        assert!(profile.contains(line), "{line} missing from {profile}");
    }
    assert!(fake.file(".config/remex-sandbox/policy.yaml").contains("hard_requirement"));
    let dockerfile = fake.file(".config/remex-sandbox/Dockerfile");
    assert!(
        dockerfile.contains("https://github.com/marvinium/remex \"$REMEX_REV\""),
        "{dockerfile}"
    );
    assert!(dockerfile.contains("&& git -C /src checkout -q FETCH_HEAD"), "{dockerfile}");
    let run = fake.home().join(".config/remex-sandbox/run");
    assert_ne!(std::fs::metadata(&run).unwrap().permissions().mode() & 0o111, 0);
    assert!(fake.file(".config/remex-sandbox/run").contains("--provider remex"));

    let calls = fake.calls();
    let order = [
        position(&calls, "brew services restart nvidia/openshell/openshell"),
        position(&calls, "openshell profile import -f"),
        position(
            &calls,
            "openshell provider create --name remex --type remex-gw-main --from-existing",
        ),
        position(
            &calls,
            &format!("docker build -t remex-sandbox:local --build-arg REMEX_REV={REV}"),
        ),
    ];
    assert!(order.windows(2).all(|w| w[0] < w[1]), "{calls:#?}");
}

#[test]
fn the_endpoint_comes_from_the_base_url_with_the_scheme_default_port() {
    let cases = [
        ("https://api.deepseek.com/v1", "host: api.deepseek.com", "port: 443"),
        ("http://gw.internal/v1", "host: gw.internal", "port: 80"),
        ("https://10.0.0.5:9000", "host: 10.0.0.5", "port: 9000"),
    ];
    for (base_url, host, port) in cases {
        let fake = Fake::new(base_url, r#""env:K""#);
        let output = fake.run();
        assert!(output.status.success(), "{base_url}: {}", stderr(&output));
        let profile = fake.file(".config/remex-sandbox/provider.yaml");
        assert!(profile.contains(host) && profile.contains(port), "{base_url}: {profile}");
    }
}

#[test]
fn an_existing_gateway_file_is_never_rewritten_and_its_missing_lines_are_named() {
    let fake = Fake::new("https://api.deepseek.com/v1", r#""env:K""#);
    let path = fake.home().join(".config/openshell/gateway.toml");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mine = "[openshell]\nversion = 2\n[openshell.gateway]\ncompute_driver=\"docker\"\n";
    std::fs::write(&path, mine).unwrap();

    let output = fake.run();

    assert!(!output.status.success());
    let said = stderr(&output);
    assert!(said.contains("enable_bind_mounts = true"), "{said}");
    assert!(!said.contains("compute_driver"), "spacing differences still count as present: {said}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), mine);
    assert!(!fake.calls().iter().any(|c| c.starts_with("brew")), "{:?}", fake.calls());
}

#[test]
fn a_rerun_keeps_the_users_policy_and_dockerfile_and_updates_the_profile() {
    let mut fake = Fake::new("https://api.deepseek.com/v1", r#""env:K""#);
    assert!(fake.run().status.success());
    let dir = fake.home().join(".config/remex-sandbox");
    std::fs::write(dir.join("policy.yaml"), "edited policy\n").unwrap();
    std::fs::write(dir.join("Dockerfile"), "edited dockerfile\n").unwrap();
    fake.profile_exists = true;

    let output = fake.run();

    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(fake.file(".config/remex-sandbox/policy.yaml"), "edited policy\n");
    assert_eq!(fake.file(".config/remex-sandbox/Dockerfile"), "edited dockerfile\n");
    assert!(fake.calls().iter().any(|c| c.starts_with("openshell profile update -f")));
}

#[test]
fn it_stops_before_touching_anything_when_the_sandbox_could_not_work() {
    let mut linux = Fake::new("https://api.deepseek.com/v1", r#""env:K""#);
    linux.os = "Linux";
    let cases = [
        (
            Fake::new("http://localhost:8000/v1", r#""env:K""#),
            "cannot reach http://localhost:8000/v1",
        ),
        (Fake::new("http://127.0.0.1:8000/v1", r#""env:K""#), "cannot reach"),
        (Fake::new("https://api.deepseek.com/v1", "null"), "provider gw_main has no key"),
        (linux, "macOS only"),
    ];
    for (fake, reason) in cases {
        let output = fake.run();
        assert!(!output.status.success(), "{reason}");
        assert!(stderr(&output).contains(reason), "{reason}: {}", stderr(&output));
        assert!(!fake.home().join(".config/openshell").exists(), "{reason}");
        assert!(!fake.home().join(".config/remex-sandbox").exists(), "{reason}");
    }
}
