use std::fmt;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use reqwest::redirect::Policy;
use reqwest::Client;

use super::claim::{claim, is_check_due, Claimed};
use super::eligibility::{is_switched_off, Install};
use super::release::{
    archive_name, download_url, expected_sha256, latest_url, version_from_location, Version,
};

pub const UPGRADE_DEADLINE: Duration = Duration::from_secs(120);

const STALE_LOCK_AGE: Duration = UPGRADE_DEADLINE.saturating_add(Duration::from_secs(60));

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

const MAX_ARCHIVE_BYTES: u64 = 64 * 1024 * 1024;

const MAX_SHA_FILE_BYTES: usize = 4096;

const TAR: &str = "/usr/bin/tar";

pub(crate) const STAGING_PREFIX: &str = ".remex-upgrade-";

const UNPACKED: &str = "release";

const SKILL_IN_ARCHIVE: &str = "skills/remex";

const SKILL_MANIFEST: &str = "SKILL.md";

const REPLACED: &str = "old";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    pub repo_url: String,
    pub target: String,
    pub current: Version,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    NotDue,
    Disabled,
    Busy,
    UpToDate(Version),
    Upgraded(Version),
    Failed(String),
}

#[derive(Debug)]
struct Failure(String);

impl<E: fmt::Display> From<E> for Failure {
    fn from(err: E) -> Self {
        Self(err.to_string())
    }
}

fn fail<T>(why: impl Into<String>) -> Result<T, Failure> {
    Err(Failure(why.into()))
}

pub async fn upgrade_if_due(
    install: &Install,
    source: &Source,
    now: SystemTime,
    switch: impl FnOnce() -> Option<String>,
) -> Outcome {
    if !is_check_due(&install.state_dir, now) {
        return Outcome::NotDue;
    }
    if is_switched_off(switch().as_deref()) {
        return Outcome::Disabled;
    }
    let _claim = match claim(&install.state_dir, now, STALE_LOCK_AGE) {
        Ok(Claimed::Mine(claim)) => claim,
        Ok(Claimed::NotDue) => return Outcome::NotDue,
        Ok(Claimed::Busy) => return Outcome::Busy,
        Err(err) => return Outcome::Failed(format!("recording the check: {err}")),
    };
    match tokio::time::timeout(UPGRADE_DEADLINE, attempt(install, source)).await {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(Failure(why))) => Outcome::Failed(why),
        Err(_) => Outcome::Failed(format!("gave up after {}s", UPGRADE_DEADLINE.as_secs())),
    }
}

struct Staging(PathBuf);

impl Staging {
    fn next_to(dest: &Path) -> Result<Self, Failure> {
        let Some(parent) = dest.parent() else { return fail("the destination has no parent") };
        let name = format!("{STAGING_PREFIX}{}", crate::agent::session::random_hex::<8>());
        let dir = parent.join(name);
        std::fs::create_dir(&dir)?;
        Ok(Self(dir))
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn sweep_stale_staging(dest: &Path) {
    let Some(entries) = dest.parent().and_then(|p| std::fs::read_dir(p).ok()) else { return };
    for entry in entries.filter_map(Result::ok) {
        if entry.file_name().to_string_lossy().starts_with(STAGING_PREFIX) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

fn is_real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
}

fn client(redirects: Policy) -> Result<Client, Failure> {
    Ok(Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .redirect(redirects)
        .user_agent(concat!("remex/", env!("CARGO_PKG_VERSION")))
        .build()?)
}

async fn latest_version(repo_url: &str) -> Result<Version, Failure> {
    let resp = client(Policy::none())?.get(latest_url(repo_url)).send().await?;
    if !resp.status().is_redirection() {
        return fail(format!("the latest release answered {}", resp.status()));
    }
    let location = resp.headers().get(reqwest::header::LOCATION).and_then(|v| v.to_str().ok());
    match location.and_then(version_from_location) {
        Some(version) => Ok(version),
        None => fail(format!("the latest release names no version tag: {location:?}")),
    }
}

async fn download(client: &Client, url: &str, into: &Path) -> Result<[u8; 32], Failure> {
    let mut resp = client.get(url).send().await?.error_for_status()?;
    let mut file = std::fs::File::create(into)?;
    let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
    let mut size = 0u64;
    while let Some(chunk) = resp.chunk().await? {
        size += chunk.len() as u64;
        if size > MAX_ARCHIVE_BYTES {
            return fail(format!("{url} is larger than {MAX_ARCHIVE_BYTES} bytes"));
        }
        digest.update(&chunk);
        file.write_all(&chunk)?;
    }
    file.sync_all()?;
    let mut sha = [0u8; 32];
    sha.copy_from_slice(digest.finish().as_ref());
    Ok(sha)
}

async fn download_text(client: &Client, url: &str) -> Result<String, Failure> {
    let resp = client.get(url).send().await?.error_for_status()?;
    let (body, cut) = crate::agent::backend_factory::read_capped(resp, MAX_SHA_FILE_BYTES).await?;
    if cut {
        return fail(format!("{url} is larger than {MAX_SHA_FILE_BYTES} bytes"));
    }
    Ok(String::from_utf8(body)?)
}

async fn untar(archive: &Path, into: &Path, members: &[&str]) -> Result<(), Failure> {
    std::fs::create_dir_all(into)?;
    let status = tokio::process::Command::new(TAR)
        .arg("-xzf")
        .arg(archive)
        .arg("-C")
        .arg(into)
        .args(members)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .status()
        .await?;
    if !status.success() {
        return fail(format!("{TAR} could not unpack {}: {status}", archive.display()));
    }
    Ok(())
}

fn require_file(path: &Path) -> Result<(), Failure> {
    if !std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file()) {
        return fail(format!("the release lacks {}", path.display()));
    }
    Ok(())
}

struct StagedSkill {
    dest: PathBuf,
    staging: Staging,
}

impl StagedSkill {
    fn new_copy(&self) -> PathBuf {
        self.staging.0.join(SKILL_IN_ARCHIVE)
    }

    fn replaced(&self) -> PathBuf {
        self.staging.0.join(REPLACED)
    }

    fn swap_in(&self) -> std::io::Result<()> {
        std::fs::rename(&self.dest, self.replaced())?;
        std::fs::rename(self.new_copy(), &self.dest).inspect_err(|_| {
            let _ = std::fs::rename(self.replaced(), &self.dest);
        })
    }

    fn swap_back(&self) {
        if std::fs::rename(&self.dest, self.new_copy()).is_ok() {
            let _ = std::fs::rename(self.replaced(), &self.dest);
        }
    }
}

async fn stage_skill(archive: &Path, dest: &Path) -> Result<StagedSkill, Failure> {
    let staging = Staging::next_to(dest)?;
    untar(archive, &staging.0, &[SKILL_IN_ARCHIVE]).await?;
    let staged = StagedSkill { dest: dest.to_path_buf(), staging };
    require_file(&staged.new_copy().join(SKILL_MANIFEST))?;
    Ok(staged)
}

async fn attempt(install: &Install, source: &Source) -> Result<Outcome, Failure> {
    let skills: Vec<&PathBuf> = install.skill_dirs.iter().filter(|d| is_real_dir(d)).collect();
    for dest in std::iter::once(&install.binary).chain(skills.iter().copied()) {
        sweep_stale_staging(dest);
    }
    let latest = latest_version(&source.repo_url).await?;
    if latest <= source.current {
        return Ok(Outcome::UpToDate(latest));
    }

    let staging = Staging::next_to(&install.binary)?;
    let archive_file = archive_name(&source.target);
    let archive = staging.0.join(&archive_file);
    let downloads = client(Policy::default())?;
    let url = |file: &str| download_url(&source.repo_url, latest, file);
    let sha_file = download_text(&downloads, &url(&format!("{archive_file}.sha256"))).await?;
    let Some(expected) = expected_sha256(&sha_file, &archive_file) else {
        return fail(format!("{archive_file}.sha256 states no digest for {archive_file}"));
    };
    if download(&downloads, &url(&archive_file), &archive).await? != expected {
        return fail(format!("{archive_file} does not match its sha256"));
    }

    let unpacked = staging.0.join(UNPACKED);
    untar(&archive, &unpacked, &[]).await?;
    let binary = unpacked.join("remex");
    require_file(&binary)?;
    require_file(&unpacked.join(SKILL_IN_ARCHIVE).join(SKILL_MANIFEST))?;
    let mut staged = Vec::new();
    for dest in skills {
        staged.push(stage_skill(&archive, dest).await?);
    }

    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755))?;
    swap_all(&staged, &binary, &install.binary)?;
    Ok(Outcome::Upgraded(latest))
}

fn swap_all(skills: &[StagedSkill], binary: &Path, dest: &Path) -> Result<(), Failure> {
    for (done, skill) in skills.iter().enumerate() {
        if let Err(err) = skill.swap_in() {
            skills[..done].iter().for_each(StagedSkill::swap_back);
            return fail(format!("replacing {}: {err}", skill.dest.display()));
        }
    }
    if let Err(err) = std::fs::rename(binary, dest) {
        skills.iter().for_each(StagedSkill::swap_back);
        return fail(format!("replacing {}: {err}", dest.display()));
    }
    Ok(())
}
