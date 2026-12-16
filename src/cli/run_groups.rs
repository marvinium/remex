use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::agent::process::{self, Ledger, STOP_GRACE};

const RECHECK: Duration = Duration::from_millis(20);

#[derive(Clone)]
pub(super) struct RunGroups {
    run: Option<PathBuf>,
}

impl RunGroups {
    pub(super) fn record() -> Self {
        let made = tempfile::Builder::new().prefix("remex-run-").tempdir();
        let run = made.ok().map(tempfile::TempDir::keep);
        if let Some(run) = &run {
            process::record_groups_in(run);
        }
        Self { run }
    }

    pub(super) async fn sweep(&self) {
        let deadline = Instant::now() + STOP_GRACE;
        while !self.listed().is_empty() && Instant::now() < deadline {
            tokio::time::sleep(RECHECK).await;
        }
        self.kill_left();
    }

    pub(super) fn kill_left(&self) {
        if let Some(run) = &self.run {
            Ledger::at(run).kill_left();
            let _ = std::fs::remove_dir_all(run);
        }
    }

    fn listed(&self) -> Vec<u32> {
        self.run.as_ref().map(|run| Ledger::at(run).leaders()).unwrap_or_default()
    }
}

pub(super) fn kill_recorded_groups_now() {
    if let Some(ledger) = process::global_ledger_without_waiting() {
        ledger.kill_left();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::{CommandExt, ExitStatusExt};

    #[tokio::test]
    async fn sweep_returns_at_once_when_no_group_is_listed_and_removes_the_run_directory() {
        let dir = tempfile::tempdir().unwrap().keep();
        let groups = RunGroups { run: Some(dir.clone()) };
        let started = Instant::now();
        groups.sweep().await;
        assert!(started.elapsed() < STOP_GRACE / 2, "{:?}", started.elapsed());
        assert!(!dir.exists(), "{} is left behind", dir.display());
    }

    #[tokio::test]
    async fn sweep_kills_a_group_still_listed_after_the_grace() {
        let dir = tempfile::tempdir().unwrap().keep();
        let mut child =
            std::process::Command::new("sleep").arg("30").process_group(0).spawn().unwrap();
        std::fs::write(dir.join(child.id().to_string()), "").unwrap();
        let groups = RunGroups { run: Some(dir.clone()) };
        let started = Instant::now();
        groups.sweep().await;
        assert!(started.elapsed() >= STOP_GRACE, "{:?}", started.elapsed());
        assert_eq!(child.wait().unwrap().signal(), Some(9));
        assert!(!dir.exists(), "{} is left behind", dir.display());
    }
}
