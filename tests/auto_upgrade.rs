use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use remex::agent::install_tls_provider;
use remex::agent::upgrade::{upgrade_if_due, Install, Outcome, Source, Version};

const TARGET: &str = "aarch64-apple-darwin";
const ARCHIVE: &str = "remex-aarch64-apple-darwin.tar.gz";
const CURRENT: &str = "0.1.0";
const OLD_BINARY: &str = "old binary";
const NEW_BINARY: &str = "#!/bin/sh\necho new\n";
const OLD_SKILL: &str = "old skill";
const NEW_SKILL: &str = "new skill";
const DAY: Duration = Duration::from_secs(24 * 60 * 60);

fn version(text: &str) -> Version {
    Version::parse(text).expect("a plain version")
}

struct Release {
    latest: String,
    archive: Vec<u8>,
    sha_file: String,
}

fn release_archive(scratch: &Path) -> Vec<u8> {
    let stage = scratch.join("stage");
    std::fs::create_dir_all(stage.join("skills/remex/references")).unwrap();
    std::fs::write(stage.join("remex"), NEW_BINARY).unwrap();
    std::fs::write(stage.join("skills/remex/SKILL.md"), NEW_SKILL).unwrap();
    std::fs::write(stage.join("skills/remex/references/setup.md"), "setup").unwrap();
    let archive = scratch.join(ARCHIVE);
    let status = Command::new("/usr/bin/tar")
        .env("COPYFILE_DISABLE", "1")
        .arg("-czf")
        .arg(&archive)
        .arg("-C")
        .arg(&stage)
        .args(["remex", "skills"])
        .status()
        .unwrap();
    assert!(status.success(), "tar packs the fake release");
    std::fs::read(archive).unwrap()
}

fn sha_line(bytes: &[u8]) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, bytes);
    let hex: String = digest.as_ref().iter().map(|b| format!("{b:02x}")).collect();
    format!("{hex}  {ARCHIVE}\n")
}

fn read_path(stream: &mut TcpStream) -> String {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
        head.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&head).to_string();
    head.split_whitespace().nth(1).unwrap_or_default().to_string()
}

fn respond(stream: &mut TcpStream, status: &str, headers: &str, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 {status}\r\n{headers}content-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

fn serve(release: Release) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (url, log) = (base.clone(), seen.clone());
    std::thread::spawn(move || {
        let download = format!("/releases/download/v{}/{ARCHIVE}", release.latest);
        for mut stream in listener.incoming().map_while(Result::ok) {
            let path = read_path(&mut stream);
            log.lock().unwrap().push(path.clone());
            if path == "/releases/latest" {
                let to = format!("location: {base}/releases/tag/v{}\r\n", release.latest);
                respond(&mut stream, "302 Found", &to, b"");
            } else if path == download {
                respond(&mut stream, "302 Found", "location: /assets/archive\r\n", b"");
            } else if path == "/assets/archive" {
                respond(&mut stream, "200 OK", "", &release.archive);
            } else if path == format!("{download}.sha256") {
                respond(&mut stream, "200 OK", "", release.sha_file.as_bytes());
            } else {
                respond(&mut stream, "404 Not Found", "", b"");
            }
        }
    });
    (url, seen)
}

struct Home {
    dir: tempfile::TempDir,
    install: Install,
}

fn installed_home() -> Home {
    let dir = tempfile::tempdir().unwrap();
    let install = Install::for_home(dir.path(), None);
    std::fs::create_dir_all(install.binary.parent().unwrap()).unwrap();
    std::fs::write(&install.binary, OLD_BINARY).unwrap();
    for skill in &install.skill_dirs {
        std::fs::create_dir_all(skill.join("references")).unwrap();
        std::fs::write(skill.join("SKILL.md"), OLD_SKILL).unwrap();
        std::fs::write(skill.join("references/gone.md"), "gone").unwrap();
    }
    Home { dir, install }
}

fn source(repo_url: &str) -> Source {
    Source { repo_url: repo_url.to_string(), target: TARGET.to_string(), current: version(CURRENT) }
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn staging_left(home: &Home) -> Vec<PathBuf> {
    let parents = std::iter::once(&home.install.binary)
        .chain(&home.install.skill_dirs)
        .filter_map(|p| p.parent().map(Path::to_path_buf));
    parents
        .filter_map(|dir| std::fs::read_dir(dir).ok())
        .flat_map(|entries| entries.filter_map(Result::ok))
        .map(|entry| entry.path())
        .filter(|path| path.file_name().is_some_and(|n| n.to_string_lossy().starts_with(".remex")))
        .collect()
}

fn assert_untouched(home: &Home) {
    assert_eq!(read(&home.install.binary), OLD_BINARY, "the binary is the old one");
    for skill in &home.install.skill_dirs {
        assert_eq!(read(&skill.join("SKILL.md")), OLD_SKILL, "{}", skill.display());
        assert!(skill.join("references/gone.md").is_file(), "{}", skill.display());
    }
    assert_eq!(staging_left(home), Vec::<PathBuf>::new(), "no staging is left behind");
}

fn newer_release(scratch: &Path, sha_file: Option<String>) -> Release {
    let archive = release_archive(scratch);
    let sha_file = sha_file.unwrap_or_else(|| sha_line(&archive));
    Release { latest: "9.9.9".into(), archive, sha_file }
}

#[tokio::test]
async fn a_newer_release_replaces_the_binary_and_every_installed_skill_copy() {
    install_tls_provider();
    let home = installed_home();
    let leftover = home.install.binary.with_file_name(".remex-upgrade-from-a-killed-run");
    std::fs::create_dir_all(leftover.join("release")).unwrap();
    let (url, seen) = serve(newer_release(home.dir.path(), None));

    let outcome = upgrade_if_due(&home.install, &source(&url), SystemTime::now(), || None).await;

    assert_eq!(outcome, Outcome::Upgraded(version("9.9.9")), "requests: {seen:?}");
    assert_eq!(read(&home.install.binary), NEW_BINARY, "the binary is replaced");
    let mode = std::fs::metadata(&home.install.binary).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o755, "the new binary is executable");
    for skill in &home.install.skill_dirs {
        assert_eq!(read(&skill.join("SKILL.md")), NEW_SKILL, "{}", skill.display());
        assert!(skill.join("references/setup.md").is_file(), "{}", skill.display());
        assert!(!skill.join("references/gone.md").exists(), "{}", skill.display());
    }
    assert_eq!(staging_left(&home), Vec::<PathBuf>::new(), "staging, old and new, is gone");
    assert!(home.install.state_dir.join("upgrade-checked").is_file(), "the check is recorded");
    assert!(!home.install.state_dir.join("upgrade.lock").exists(), "the lock is released");
    let sha = format!("/releases/download/v9.9.9/{ARCHIVE}.sha256");
    assert!(seen.lock().unwrap().contains(&sha), "the versioned sha256 is fetched: {seen:?}");
}

#[tokio::test]
async fn a_skill_copy_that_is_missing_or_a_symlink_is_left_alone_while_real_copies_upgrade() {
    install_tls_provider();
    let home = installed_home();
    let [linked, real @ .., missing] = home.install.skill_dirs.as_slice() else { panic!() };
    std::fs::remove_dir_all(missing).unwrap();
    let checkout = home.dir.path().join("checkout/skills/remex");
    std::fs::create_dir_all(&checkout).unwrap();
    std::fs::write(checkout.join("SKILL.md"), OLD_SKILL).unwrap();
    std::fs::remove_dir_all(linked).unwrap();
    std::os::unix::fs::symlink(&checkout, linked).unwrap();
    let (url, _) = serve(newer_release(home.dir.path(), None));

    let outcome = upgrade_if_due(&home.install, &source(&url), SystemTime::now(), || None).await;

    assert_eq!(outcome, Outcome::Upgraded(version("9.9.9")), "the binary still upgrades");
    assert!(!missing.exists(), "a removed skill copy is not recreated");
    assert!(std::fs::symlink_metadata(linked).unwrap().is_symlink(), "the link stays a link");
    assert_eq!(read(&checkout.join("SKILL.md")), OLD_SKILL, "the linked checkout is not written");
    assert!(!real.is_empty(), "some copies are real directories");
    for skill in real {
        assert_eq!(read(&skill.join("SKILL.md")), NEW_SKILL, "{}", skill.display());
    }
}

#[tokio::test]
async fn a_sha256_mismatch_leaves_the_install_untouched() {
    install_tls_provider();
    let home = installed_home();
    let wrong = sha_line(b"some other archive");
    let (url, _) = serve(newer_release(home.dir.path(), Some(wrong)));

    let outcome = upgrade_if_due(&home.install, &source(&url), SystemTime::now(), || None).await;

    assert!(matches!(outcome, Outcome::Failed(ref why) if why.contains("sha256")), "{outcome:?}");
    assert_untouched(&home);
    assert!(!home.install.state_dir.join("upgrade.lock").exists(), "the lock is released");
}

#[tokio::test]
async fn an_equal_or_older_release_downloads_nothing() {
    install_tls_provider();
    for latest in [CURRENT, "0.0.9"] {
        let home = installed_home();
        let mut release = newer_release(home.dir.path(), None);
        release.latest = latest.to_string();
        let (url, seen) = serve(release);

        let outcome =
            upgrade_if_due(&home.install, &source(&url), SystemTime::now(), || None).await;

        assert_eq!(outcome, Outcome::UpToDate(version(latest)), "{latest}");
        assert_eq!(*seen.lock().unwrap(), ["/releases/latest"], "{latest}");
        assert_untouched(&home);
    }
}

#[tokio::test]
async fn a_check_within_a_day_of_the_last_one_makes_no_request() {
    install_tls_provider();
    let home = installed_home();
    let (url, seen) = serve(newer_release(home.dir.path(), None));
    std::fs::create_dir_all(&home.install.state_dir).unwrap();
    let stamp = home.install.state_dir.join("upgrade-checked");
    let checked = SystemTime::now() - DAY + Duration::from_secs(60);
    std::fs::File::create(&stamp).unwrap().set_modified(checked).unwrap();

    let not_asked = || -> Option<String> { panic!("the switch is read only when a check is due") };
    let outcome = upgrade_if_due(&home.install, &source(&url), SystemTime::now(), not_asked).await;

    assert_eq!(outcome, Outcome::NotDue, "a fresh stamp skips the check");
    assert!(seen.lock().unwrap().is_empty(), "no request: {seen:?}");
    assert_untouched(&home);

    std::fs::File::create(&stamp).unwrap().set_modified(SystemTime::now() - DAY).unwrap();
    let outcome = upgrade_if_due(&home.install, &source(&url), SystemTime::now(), || None).await;
    assert_eq!(outcome, Outcome::Upgraded(version("9.9.9")), "a day-old stamp is due");
}
