use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;

use remex::agent::upgrade::Install as UpgradeInstall;

const ROOT: &str = env!("CARGO_MANIFEST_DIR");
const RELEASE_TARGET: &str = "aarch64-apple-darwin";
const SOURCE_INSTALL: &str = "cargo install --git https://github.com/marvinium/remex";
const REX_DMG: &str = "https://blob.superlogical.com/download/rex-app/stable/latest.dmg";
const REX_SETUP_CALL: &str = "rex skill setup";
const SYSTEM_PATH: &str = "/usr/bin:/bin";
const AGENT_HOMES: [&str; 6] =
    [".claude", ".codex", ".gemini", ".copilot", ".config/opencode", ".agents"];
const CROSS_AGENT_HOME: &str = ".agents";
const SKILLS_LINE: &str = "Installed the Remex skill in ";
const LATEST_URL: &str = "https://github.com/marvinium/remex/releases/latest/download";
const STUB_REMOTE: &str = "https://example.invalid/remex.git";
const RELEASE_USAGE: &str = "usage: scripts/release.sh [--publish vX.Y.Z]";
const WORKFLOW: &str = ".github/workflows/release.yml";

fn write_script(path: &Path, body: &str) {
    std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn tmp_dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn release_stubs() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let cargo = r#"echo "cargo $*" >> "$CARGO_TARGET_DIR/calls.log"
while [ "$#" -gt 0 ]; do [ "$1" = --target ] && target=$2; shift; done
mkdir -p "$CARGO_TARGET_DIR/$target/release"
printf '#!/bin/sh\necho remex-stub %s\n' "$target" > "$CARGO_TARGET_DIR/$target/release/remex"
chmod 755 "$CARGO_TARGET_DIR/$target/release/remex""#;
    write_script(&dir.path().join("cargo"), cargo);
    write_script(&dir.path().join("gh"), r#"echo "gh $*" >> "$CARGO_TARGET_DIR/calls.log""#);
    let curl = r#"echo "curl $*" >> "$CARGO_TARGET_DIR/calls.log"
while [ "$#" -gt 0 ]; do
  case "$1" in -o) out=$2; shift ;; https://*) url=$1 ;; esac
  shift
done
name=${url##*/}
cp "$CARGO_TARGET_DIR/dist/$name" "$out"
[ "$name" != "${FAKE_STALE:-}" ] || echo stale > "$out""#;
    write_script(&dir.path().join("curl"), curl);
    let git = format!(
        r#"echo "git $*" >> "$CARGO_TARGET_DIR/calls.log"
case "$1" in remote) echo {STUB_REMOTE} ;; rev-parse) echo abc1234 ;; esac"#
    );
    write_script(&dir.path().join("git"), &git);
    dir
}

fn release_command(stubs: &Path, target_dir: &Path) -> Command {
    let mut command = Command::new("/bin/bash");
    command
        .arg(Path::new(ROOT).join("scripts/release.sh"))
        .env_clear()
        .env("HOME", target_dir)
        .env("PATH", format!("{}:{SYSTEM_PATH}", stubs.display()))
        .env("CARGO_TARGET_DIR", target_dir);
    command
}

fn run_release(stubs: &Path, target_dir: &Path) -> Output {
    release_command(stubs, target_dir).output().expect("run the release script")
}

fn cargo_tag() -> String {
    format!("v{}", env!("CARGO_PKG_VERSION"))
}

fn release_calls(target_dir: &Path) -> Vec<String> {
    let log = std::fs::read_to_string(target_dir.join("calls.log")).unwrap_or_default();
    log.lines().map(String::from).collect()
}

fn publish(args: &[&str], stale: Option<&str>) -> (tempfile::TempDir, Output) {
    let stubs = release_stubs();
    let target_dir = tempfile::tempdir().unwrap();
    let mut command = release_command(stubs.path(), target_dir.path());
    command.args(args);
    if let Some(stale) = stale {
        command.env("FAKE_STALE", stale);
    }
    let output = command.output().expect("run the release script");
    (target_dir, output)
}

fn position(calls: &[String], prefix: &str) -> usize {
    calls
        .iter()
        .position(|c| c.starts_with(prefix))
        .unwrap_or_else(|| panic!("{prefix}: {calls:?}"))
}

fn release() -> &'static (PathBuf, String) {
    static RELEASE: OnceLock<(PathBuf, String)> = OnceLock::new();
    RELEASE.get_or_init(|| {
        let target_dir = tmp_dir("installer-release");
        let stubs = release_stubs();
        let output = run_release(stubs.path(), &target_dir);
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        (target_dir.join("dist"), String::from_utf8_lossy(&output.stdout).into_owned())
    })
}

fn install_stubs() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let dir = tmp_dir("installer-stubs");
        let curl = r#"echo "curl $*" >> "$HOME/calls.log"
for arg in "$@"; do
  case "$arg" in https://*) exit 22 ;; esac
done
exec /usr/bin/curl "$@""#;
        write_script(&dir.join("curl"), curl);
        write_script(
            &dir.join("uname"),
            r#"case "$1" in -s) echo "$FAKE_OS" ;; -m) echo "$FAKE_ARCH" ;; esac"#,
        );
        dir
    })
}

fn rex_stub() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let dir = tmp_dir("installer-rex");
        write_script(
            &dir.join("rex"),
            r#"echo "rex $*" >> "$HOME/calls.log"; exit "$FAKE_REX_EXIT""#,
        );
        dir
    })
}

struct Install {
    home: tempfile::TempDir,
    release: PathBuf,
    os: &'static str,
    arch: &'static str,
    rex: bool,
    rex_fails: bool,
    bin_on_path: bool,
}

impl Install {
    fn new() -> Self {
        Self {
            home: tempfile::tempdir().unwrap(),
            release: release().0.clone(),
            os: "Darwin",
            arch: "arm64",
            rex: true,
            rex_fails: false,
            bin_on_path: false,
        }
    }

    fn home(&self) -> &Path {
        self.home.path()
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.home().join(rel)
    }

    fn read(&self, rel: &str) -> String {
        std::fs::read_to_string(self.path(rel)).unwrap_or_default()
    }

    fn run(&self) -> Output {
        let mut path = vec![install_stubs().display().to_string()];
        if self.rex {
            path.push(rex_stub().display().to_string());
        }
        if self.bin_on_path {
            path.push(self.path(".local/bin").display().to_string());
        }
        path.push(SYSTEM_PATH.to_string());
        Command::new("/bin/sh")
            .arg(Path::new(ROOT).join("site/install.sh"))
            .env_clear()
            .env("HOME", self.home())
            .env("PATH", path.join(":"))
            .env("FAKE_OS", self.os)
            .env("FAKE_ARCH", self.arch)
            .env("FAKE_REX_EXIT", if self.rex_fails { "1" } else { "0" })
            .env("REMEX_RELEASE_URL", format!("file://{}", self.release.display()))
            .output()
            .expect("run the installer")
    }

    fn succeed(&self) -> String {
        let output = self.run();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    fn assert_nothing_installed(&self) {
        for rel in [".local/bin/remex", CROSS_AGENT_HOME] {
            assert!(!self.path(rel).exists(), "{rel} exists after a failed install");
        }
    }
}

fn repo_skill() -> String {
    std::fs::read_to_string(Path::new(ROOT).join("skills/remex/SKILL.md")).unwrap()
}

#[test]
fn a_build_writes_the_archive_and_its_checksum_and_names_the_tag_push_that_releases_it() {
    let (dist, stdout) = release();
    let tag = cargo_tag();
    assert!(stdout.contains(&format!("git tag {tag}; git push origin main {tag}\n")), "{stdout}");
    let calls = release_calls(dist.parent().unwrap());
    assert!(calls.iter().all(|c| c.starts_with("cargo ")), "a build publishes nothing: {calls:?}");
    let archive = format!("remex-{RELEASE_TARGET}.tar.gz");
    let checksum = std::fs::read_to_string(dist.join(format!("{archive}.sha256"))).unwrap();
    let (hash, name) = checksum.trim_end().split_once("  ").expect(&checksum);
    assert_eq!(name, archive, "the checksum names the bare archive file");
    assert!(hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit()), "{checksum}");
}

#[test]
fn a_release_invocation_other_than_none_or_publish_with_one_tag_fails_and_builds_nothing() {
    let cases: [&[&str]; 4] = [&["--publish"], &["--publish", "v1", "v2"], &["--build"], &["v1"]];
    for args in cases {
        let (target_dir, output) = publish(args, None);
        assert!(!output.status.success(), "{args:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(RELEASE_USAGE), "{args:?}: {stderr}");
        assert_eq!(release_calls(target_dir.path()), Vec::<String>::new(), "{args:?}");
        assert!(!target_dir.path().join("dist").exists(), "{args:?}");
    }
}

#[test]
fn a_tag_that_differs_from_the_cargo_version_fails_naming_both_and_builds_nothing() {
    let version = env!("CARGO_PKG_VERSION");
    for tag in ["v0.0.0", version, &format!("{}.1", cargo_tag()), ""] {
        let (target_dir, output) = publish(&["--publish", tag], None);
        assert!(!output.status.success(), "{tag}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(&format!("tag '{tag}' is not {}", cargo_tag())), "{tag}: {stderr}");
        assert_eq!(release_calls(target_dir.path()), Vec::<String>::new(), "{tag}");
        assert!(!target_dir.path().join("dist").exists(), "{tag}");
    }
}

#[test]
fn publish_creates_the_release_then_verifies_the_latest_download_then_publishes_the_site() {
    let tag = cargo_tag();
    let (target_dir, output) = publish(&["--publish", &tag], None);
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let calls = release_calls(target_dir.path());
    let dist = target_dir.path().join("dist");
    let archive = dist.join(format!("remex-{RELEASE_TARGET}.tar.gz"));
    let create = format!(
        "gh release create {tag} --repo marvinium/remex --verify-tag --title {tag} --generate-notes --latest {} {}.sha256",
        archive.display(),
        archive.display()
    );
    let download = "curl -fsSL --retry 5 --retry-all-errors ";
    let order = [
        "cargo build ".to_string(),
        create,
        format!("{download}{LATEST_URL}/remex-{RELEASE_TARGET}.tar.gz "),
        format!("{download}{LATEST_URL}/remex-{RELEASE_TARGET}.tar.gz.sha256 "),
        format!("git push -f {STUB_REMOTE} gh-pages"),
    ];
    let positions: Vec<usize> = order.iter().map(|prefix| position(&calls, prefix)).collect();
    assert!(positions.is_sorted(), "{positions:?}: {calls:?}");
    assert!(target_dir.path().join("site/index.html").exists(), "the site was not built");
    assert!(!dist.join("latest").exists(), "the verification downloads were left behind");
}

#[test]
fn a_latest_download_that_differs_from_the_local_build_fails_and_publishes_no_site() {
    let archive = format!("remex-{RELEASE_TARGET}.tar.gz");
    for stale in [archive.clone(), format!("{archive}.sha256")] {
        let (target_dir, output) = publish(&["--publish", &cargo_tag()], Some(&stale));
        assert!(!output.status.success(), "{stale}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("does not match"), "{stale}: {stderr}");
        let calls = release_calls(target_dir.path());
        assert!(calls.iter().any(|c| c.starts_with("gh release create")), "{stale}: {calls:?}");
        assert!(calls.iter().all(|c| !c.starts_with("git ")), "{stale}: {calls:?}");
        assert!(!target_dir.path().join("site").exists(), "{stale}");
    }
}

fn top_level_section(yaml: &str, key: &str) -> String {
    let header = format!("{key}:");
    let body: Vec<&str> = yaml
        .lines()
        .skip_while(|line| *line != header)
        .skip(1)
        .take_while(|line| line.is_empty() || line.starts_with(' '))
        .filter(|line| !line.is_empty())
        .collect();
    body.join("\n")
}

#[test]
fn the_release_workflow_runs_only_on_version_tags_with_write_access_and_no_actions() {
    let workflow = std::fs::read_to_string(Path::new(ROOT).join(WORKFLOW)).unwrap();
    assert_eq!(top_level_section(&workflow, "on"), "  push:\n    tags: ['v*']");
    assert_eq!(top_level_section(&workflow, "permissions"), "  contents: write");
    assert!(!workflow.contains("uses:"), "{WORKFLOW} runs no actions");
    assert!(workflow.contains("    runs-on: macos-15\n"), "{WORKFLOW} builds on Apple Silicon");
    let release = r#"run: bash scripts/release.sh --publish "$GITHUB_REF_NAME""#;
    assert!(workflow.lines().any(|line| line.trim() == release), "{WORKFLOW} must {release}");
}

#[test]
fn the_release_workflow_builds_before_any_step_holds_the_token() {
    let workflow = std::fs::read_to_string(Path::new(ROOT).join(WORKFLOW)).unwrap();
    let build = workflow.find("run: cargo build --release --locked").expect("a build step");
    let token = workflow.find("GH_TOKEN").expect("a step with the token");
    assert!(build < token, "{WORKFLOW} must build before any step holds GH_TOKEN");
    assert!(!workflow[..token].contains("secrets."), "no secret reaches the build");
}

#[test]
fn an_apple_silicon_mac_gets_the_binary_built_for_it() {
    let install = Install::new();
    let stdout = install.succeed();
    let binary = install.path(".local/bin/remex");
    let ran = Command::new(&binary).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&ran.stdout).trim(), format!("remex-stub {RELEASE_TARGET}"));
    assert!(
        stdout.contains(&format!("Installed Remex {RELEASE_TARGET} at ~/.local/bin/remex\n")),
        "{stdout}"
    );
}

fn installed_skill_roots(install: &Install) -> Vec<String> {
    AGENT_HOMES
        .iter()
        .map(|home| format!("{home}/skills"))
        .filter(|root| install.path(&format!("{root}/remex")).exists())
        .collect()
}

#[test]
fn skills_go_to_every_agent_home_that_exists_or_else_to_the_cross_agent_home() {
    let cases: [(&[&str], &[&str]); 4] = [
        (&[], &[CROSS_AGENT_HOME]),
        (&[".codex"], &[".codex"]),
        (&[".claude", ".config/opencode", ".agents"], &[".claude", ".config/opencode", ".agents"]),
        (&AGENT_HOMES, &AGENT_HOMES),
    ];
    for (present, expected) in cases {
        let install = Install::new();
        for home in present {
            std::fs::create_dir_all(install.path(home)).unwrap();
        }
        let stdout = install.succeed();
        let roots: Vec<String> = expected.iter().map(|home| format!("{home}/skills")).collect();
        assert_eq!(installed_skill_roots(&install), roots, "{present:?}");
        for root in &roots {
            assert_eq!(install.read(&format!("{root}/remex/SKILL.md")), repo_skill(), "{root}");
            let entries: Vec<_> = std::fs::read_dir(install.path(root))
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect();
            assert_eq!(entries, ["remex"], "{root} holds only the remex skill");
        }
        let listed = roots.iter().map(|root| format!("~/{root}")).collect::<Vec<_>>().join(", ");
        assert!(stdout.contains(&format!("{SKILLS_LINE}{listed}\n")), "{present:?}: {stdout}");
        for home in AGENT_HOMES.iter().filter(|home| !expected.contains(home)) {
            assert!(!install.path(home).exists(), "{present:?}: the installer created {home}");
        }
    }
}

#[test]
fn the_installer_and_the_self_upgrade_name_the_same_skill_directories() {
    let script = std::fs::read_to_string(Path::new(ROOT).join("site/install.sh")).unwrap();
    let homes = script
        .lines()
        .find_map(|line| line.strip_prefix("AGENT_HOMES=\""))
        .and_then(|rest| rest.strip_suffix('"'))
        .expect("site/install.sh sets AGENT_HOMES on one line");
    let home = Path::new("/h");
    let from_installer: Vec<PathBuf> =
        homes.split_whitespace().map(|h| home.join(h).join("skills/remex")).collect();
    let from_upgrade = UpgradeInstall::for_home(home, None).skill_dirs;
    assert_eq!(from_installer, from_upgrade);
    let listed: Vec<&str> = homes.split_whitespace().collect();
    assert_eq!(listed, AGENT_HOMES, "this test's table covers every agent home");
}

#[test]
fn a_checksum_mismatch_fails_and_installs_nothing() {
    let tampered = tempfile::tempdir().unwrap();
    for entry in std::fs::read_dir(&release().0).unwrap() {
        let entry = entry.unwrap();
        std::fs::copy(entry.path(), tampered.path().join(entry.file_name())).unwrap();
    }
    let checksum = tampered.path().join(format!("remex-{RELEASE_TARGET}.tar.gz.sha256"));
    let original = std::fs::read_to_string(&checksum).unwrap();
    let flipped = if original.starts_with('0') { "1" } else { "0" };
    std::fs::write(&checksum, format!("{flipped}{}", &original[1..])).unwrap();

    let install = Install { release: tampered.path().to_path_buf(), ..Install::new() };
    let output = install.run();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("does not match its sha256"), "{stderr}");
    install.assert_nothing_installed();
}

#[test]
fn a_rerun_replaces_the_binary_and_the_whole_skill_directory() {
    let install = Install::new();
    install.succeed();
    std::fs::write(install.path(".local/bin/remex"), "old").unwrap();
    std::fs::write(install.path(".agents/skills/remex/stale.md"), "stale").unwrap();
    install.succeed();
    assert!(!install.path(".agents/skills/remex/stale.md").exists(), "a stale skill file survived");
    assert_eq!(install.read(".agents/skills/remex/SKILL.md"), repo_skill());
    assert_ne!(install.read(".local/bin/remex"), "old", "the binary was not replaced");
    assert!(!install.path(".local/bin/.remex.new").exists(), "the staging copy was left behind");
}

#[test]
fn rex_skill_setup_runs_only_when_rex_is_on_path_and_otherwise_the_rex_download_is_named() {
    for rex in [true, false] {
        let install = Install { rex, ..Install::new() };
        let stdout = install.succeed();
        let ran = install.read("calls.log").contains(REX_SETUP_CALL);
        assert_eq!(ran, rex, "rex on PATH: {rex}");
        assert_eq!(stdout.contains(REX_DMG), !rex, "rex on PATH: {rex}: {stdout}");
        assert!(stdout.contains(REX_SETUP_CALL), "rex on PATH: {rex}: {stdout}");
        assert!(install.path(".local/bin/remex").exists(), "rex on PATH: {rex}");
    }
}

#[test]
fn a_failed_rex_skill_setup_is_reported_and_remex_still_installs() {
    let install = Install { rex_fails: true, ..Install::new() };
    let stdout = install.succeed();
    assert!(stdout.contains(&format!("{REX_SETUP_CALL} failed")), "{stdout}");
    assert!(install.path(".local/bin/remex").exists());
    assert_eq!(install.read(".agents/skills/remex/SKILL.md"), repo_skill());
}

#[test]
fn the_installer_downloads_only_the_release_archive_and_its_checksum() {
    for rex in [true, false] {
        let install = Install { rex, ..Install::new() };
        install.succeed();
        let calls = install.read("calls.log");
        let downloads: Vec<&str> = calls.lines().filter(|l| l.starts_with("curl ")).collect();
        assert_eq!(downloads.len(), 2, "{calls}");
        let release = format!("file://{}/remex-", install.release.display());
        assert!(downloads.iter().all(|l| l.contains(&release)), "{calls}");
    }
}

#[test]
fn a_platform_without_a_build_fails_naming_the_source_install_and_installs_nothing() {
    for (os, arch) in [("Linux", "x86_64"), ("Darwin", "x86_64")] {
        let install = Install { os, arch, ..Install::new() };
        let output = install.run();
        assert!(!output.status.success(), "{os} {arch}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(SOURCE_INSTALL), "{os} {arch}: {stderr}");
        install.assert_nothing_installed();
    }
}

#[test]
fn the_path_hint_appears_in_fish_and_sh_syntax_only_when_the_bin_directory_is_off_path() {
    let hints = ["fish_add_path ~/.local/bin", r#"export PATH="$HOME/.local/bin:$PATH""#];
    for bin_on_path in [false, true] {
        let stdout = Install { bin_on_path, ..Install::new() }.succeed();
        for hint in hints {
            assert_eq!(stdout.contains(hint), !bin_on_path, "{hint}, on PATH: {bin_on_path}");
        }
    }
}

#[test]
fn the_installer_output_stays_short() {
    let stdout = Install::new().succeed();
    assert!(stdout.lines().count() <= 12, "{stdout}");
}
