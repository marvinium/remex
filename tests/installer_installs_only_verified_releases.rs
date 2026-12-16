use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;

use remex::agent::upgrade::Install as UpgradeInstall;

const ROOT: &str = env!("CARGO_MANIFEST_DIR");
const RELEASE_TARGETS: [&str; 2] = ["aarch64-apple-darwin", "x86_64-apple-darwin"];
const SOURCE_INSTALL: &str = "cargo install --git https://github.com/marvinium/remex";
const REX_DMG: &str = "https://blob.superlogical.com/download/rex-app/stable/latest.dmg";
const REX_SETUP_CALL: &str = "rex skill setup";
const SYSTEM_PATH: &str = "/usr/bin:/bin";
const AGENT_HOMES: [&str; 6] =
    [".claude", ".codex", ".gemini", ".copilot", ".config/opencode", ".agents"];
const CROSS_AGENT_HOME: &str = ".agents";
const SKILLS_LINE: &str = "Installed the remex skill in ";

fn write_script(path: &Path, body: &str) {
    std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn tmp_dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn release_stubs(installed_targets: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let rustup = format!("printf '%s\\n' {installed_targets}");
    let cargo = r#"echo "cargo $*" >> "$CARGO_TARGET_DIR/calls.log"
while [ "$#" -gt 0 ]; do [ "$1" = --target ] && target=$2; shift; done
mkdir -p "$CARGO_TARGET_DIR/$target/release"
printf '#!/bin/sh\necho remex-stub %s\n' "$target" > "$CARGO_TARGET_DIR/$target/release/remex"
chmod 755 "$CARGO_TARGET_DIR/$target/release/remex""#;
    write_script(&dir.path().join("rustup"), &rustup);
    write_script(&dir.path().join("cargo"), cargo);
    dir
}

fn run_release(stubs: &Path, target_dir: &Path) -> Output {
    Command::new("/bin/bash")
        .arg(Path::new(ROOT).join("scripts/release.sh"))
        .env_clear()
        .env("HOME", target_dir)
        .env("PATH", format!("{}:{SYSTEM_PATH}", stubs.display()))
        .env("CARGO_TARGET_DIR", target_dir)
        .output()
        .expect("run the release script")
}

fn release() -> &'static (PathBuf, String) {
    static RELEASE: OnceLock<(PathBuf, String)> = OnceLock::new();
    RELEASE.get_or_init(|| {
        let target_dir = tmp_dir("installer-release");
        let stubs = release_stubs(&RELEASE_TARGETS.join(" "));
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
fn the_release_script_prints_an_upload_of_every_archive_and_checksum_for_the_cargo_version() {
    let (dist, stdout) = release();
    let command = stdout.lines().find(|l| l.starts_with("gh release create")).expect(stdout);
    let version = env!("CARGO_PKG_VERSION");
    assert!(command.contains(&format!("gh release create v{version} ")), "{command}");
    for target in RELEASE_TARGETS {
        let archive = format!("remex-{target}.tar.gz");
        assert!(command.contains(&format!("/dist/{archive} ")), "{command}");
        assert!(command.contains(&format!("/dist/{archive}.sha256")), "{command}");
        let checksum = std::fs::read_to_string(dist.join(format!("{archive}.sha256"))).unwrap();
        let (hash, name) = checksum.trim_end().split_once("  ").expect(&checksum);
        assert_eq!(name, archive, "the checksum names the bare archive file");
        assert!(hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit()), "{checksum}");
    }
}

#[test]
fn the_release_script_names_the_rustup_command_for_a_missing_target_and_builds_nothing() {
    let target_dir = tempfile::tempdir().unwrap();
    let stubs = release_stubs(RELEASE_TARGETS[0]);
    let output = run_release(stubs.path(), target_dir.path());
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(&format!("rustup target add {}", RELEASE_TARGETS[1])), "{stderr}");
    assert!(!target_dir.path().join("calls.log").exists(), "cargo ran despite a missing target");
}

#[test]
fn each_mac_architecture_gets_the_binary_built_for_it() {
    for (arch, target) in [("arm64", RELEASE_TARGETS[0]), ("x86_64", RELEASE_TARGETS[1])] {
        let install = Install { arch, ..Install::new() };
        let stdout = install.succeed();
        let binary = install.path(".local/bin/remex");
        let ran = Command::new(&binary).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&ran.stdout).trim(), format!("remex-stub {target}"));
        assert!(stdout.contains(&format!("Installed remex-stub {target}")), "{stdout}");
    }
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
    let checksum = tampered.path().join(format!("remex-{}.tar.gz.sha256", RELEASE_TARGETS[0]));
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
    for (os, arch) in [("Linux", "x86_64"), ("Darwin", "i386")] {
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
