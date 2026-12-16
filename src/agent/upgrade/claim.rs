use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use super::eligibility::is_due;

pub(crate) const STAMP_NAME: &str = "upgrade-checked";

pub(crate) const LOCK_NAME: &str = "upgrade.lock";

#[derive(Debug)]
pub(crate) struct Claim {
    lock: PathBuf,
}

impl Drop for Claim {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.lock);
    }
}

#[derive(Debug)]
pub(crate) enum Claimed {
    NotDue,
    Busy,
    Mine(Claim),
}

fn modified(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

fn create_lock(lock: &Path) -> io::Result<Option<File>> {
    match OpenOptions::new().write(true).create_new(true).open(lock) {
        Ok(file) => Ok(Some(file)),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Ok(None),
        Err(err) => Err(err),
    }
}

fn take_lock(lock: &Path, now: SystemTime, stale_after: Duration) -> io::Result<Option<File>> {
    if let Some(file) = create_lock(lock)? {
        return Ok(Some(file));
    }
    let stale = modified(lock)
        .and_then(|at| now.duration_since(at).ok())
        .is_some_and(|age| age >= stale_after);
    if !stale {
        return Ok(None);
    }
    let _ = std::fs::remove_file(lock);
    create_lock(lock)
}

pub(crate) fn is_check_due(state_dir: &Path, now: SystemTime) -> bool {
    is_due(modified(&state_dir.join(STAMP_NAME)), now)
}

pub(crate) fn claim(
    state_dir: &Path,
    now: SystemTime,
    stale_after: Duration,
) -> io::Result<Claimed> {
    let stamp = state_dir.join(STAMP_NAME);
    if !is_check_due(state_dir, now) {
        return Ok(Claimed::NotDue);
    }
    std::fs::create_dir_all(state_dir)?;
    let lock = state_dir.join(LOCK_NAME);
    let Some(lock_file) = take_lock(&lock, now, stale_after)? else {
        return Ok(Claimed::Busy);
    };
    lock_file.set_modified(now)?;
    let claim = Claim { lock };
    if !is_check_due(state_dir, now) {
        return Ok(Claimed::NotDue);
    }
    File::create(&stamp)?.set_modified(now)?;
    Ok(Claimed::Mine(claim))
}

#[cfg(test)]
mod tests {
    use super::*;

    const STALE: Duration = Duration::from_secs(180);

    fn now() -> SystemTime {
        SystemTime::now()
    }

    fn touch(path: &Path, at: SystemTime) {
        File::create(path).unwrap().set_modified(at).unwrap();
    }

    #[test]
    fn the_on_disk_names_stay_fixed() {
        assert_eq!(STAMP_NAME, "upgrade-checked", "an older binary reads this stamp");
        assert_eq!(LOCK_NAME, "upgrade.lock", "an older binary honours this lock");
    }

    #[test]
    fn the_first_claim_records_the_check_and_holds_the_lock_until_dropped() {
        let state = tempfile::tempdir().unwrap();
        let dir = state.path().join("nested/remex");
        let Claimed::Mine(claim) = claim(&dir, now(), STALE).unwrap() else {
            panic!("an empty state dir is claimed")
        };
        assert!(dir.join(STAMP_NAME).is_file(), "the check is recorded before any network call");
        assert!(dir.join(LOCK_NAME).is_file(), "the lock is held");
        assert!(
            matches!(super::claim(&dir, now(), STALE).unwrap(), Claimed::NotDue),
            "a second process sees the fresh stamp"
        );
        drop(claim);
        assert!(!dir.join(LOCK_NAME).exists(), "dropping the claim releases the lock");
    }

    #[test]
    fn a_held_lock_turns_away_a_due_check_until_it_goes_stale() {
        let state = tempfile::tempdir().unwrap();
        let dir = state.path();
        let long_ago = now() - Duration::from_secs(3 * 24 * 60 * 60);
        touch(&dir.join(STAMP_NAME), long_ago);
        touch(&dir.join(LOCK_NAME), now() - Duration::from_secs(10));
        assert!(matches!(claim(dir, now(), STALE).unwrap(), Claimed::Busy), "a live lock");
        touch(&dir.join(LOCK_NAME), now() - STALE - Duration::from_secs(1));
        assert!(
            matches!(claim(dir, now(), STALE).unwrap(), Claimed::Mine(_)),
            "a lock left by a process that died is taken over"
        );
    }

    #[test]
    fn a_fresh_stamp_skips_without_touching_the_lock() {
        let state = tempfile::tempdir().unwrap();
        touch(&state.path().join(STAMP_NAME), now() - Duration::from_secs(60));
        assert!(matches!(claim(state.path(), now(), STALE).unwrap(), Claimed::NotDue), "fresh");
        assert!(!state.path().join(LOCK_NAME).exists(), "no lock was taken");
    }
}
