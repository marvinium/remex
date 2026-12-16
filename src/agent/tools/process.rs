use std::any::Any;
use std::ffi::OsString;
use std::io::PipeWriter;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::{Mutex, RwLock};
use std::time::{Duration, Instant};

use process_wrap::tokio::{CommandWrap, ProcessSession};
use rustix::process::{kill_process_group, test_kill_process_group, Pid, Signal};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, ChildStdout};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::agent::mcp::{EXECUTABLE_ENV, SOCKET_ENV};

const RUN_BY_AN_AGENT: (&str, &str) = ("AI_AGENT", "remex");
const NONINTERACTIVE: [(&str, &str); 5] = [
    ("GIT_TERMINAL_PROMPT", "0"),
    ("GIT_EDITOR", "true"),
    ("GIT_SEQUENCE_EDITOR", "true"),
    ("VISUAL", "true"),
    ("EDITOR", "true"),
];
pub(crate) const STOP_GRACE: Duration = Duration::from_secs(2);
const PIPE_GRACE: Duration = Duration::from_millis(100);
const RECHECK: Duration = Duration::from_millis(20);
const MAX_PIECE: usize = 64 * 1024;
const READ_CHUNK: usize = 8 * 1024;
const PIECES_IN_FLIGHT: usize = 256;
const LONGEST_TIMEOUT: Duration = Duration::from_secs(365 * 24 * 60 * 60);

static LEDGER: Mutex<Option<Ledger>> = Mutex::new(None);

static SESSION_ENV: RwLock<Vec<(&str, OsString)>> = RwLock::new(Vec::new());

pub(crate) fn pass_to_every_child(vars: Vec<(&'static str, OsString)>) {
    *SESSION_ENV.write().expect("no panic holds this lock") = vars;
}

fn session_env() -> Vec<(&'static str, OsString)> {
    SESSION_ENV.read().expect("no panic holds this lock").clone()
}

pub(crate) fn record_groups_in(dir: &Path) {
    if std::fs::create_dir_all(dir).is_ok() {
        *LEDGER.lock().expect("no panic holds this lock") = Some(Ledger::at(dir));
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Ledger {
    dir: PathBuf,
}

impl Ledger {
    pub(crate) fn at(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub(crate) fn record(&self, leader: u32) {
        let _ = std::fs::File::create(self.dir.join(leader.to_string()));
    }

    fn remove(&self, leader: u32) {
        let _ = std::fs::remove_file(self.dir.join(leader.to_string()));
    }

    pub(crate) fn leaders(&self) -> Vec<u32> {
        let Ok(entries) = std::fs::read_dir(&self.dir) else { return Vec::new() };
        let mut leaders: Vec<u32> = entries
            .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<u32>().ok())
            .filter(|&leader| leader > 1)
            .collect();
        leaders.sort_unstable();
        leaders
    }

    pub(crate) fn kill_left(&self) {
        for leader in self.leaders() {
            signal_group(leader, Signal::KILL);
            self.remove(leader);
        }
    }
}

pub(crate) fn global_ledger() -> Option<Ledger> {
    LEDGER.lock().expect("no panic holds this lock").clone()
}

pub(crate) fn global_ledger_without_waiting() -> Option<Ledger> {
    ledger_without_waiting(&LEDGER)
}

fn ledger_without_waiting(slot: &Mutex<Option<Ledger>>) -> Option<Ledger> {
    slot.try_lock().ok()?.clone()
}

pub(crate) fn signal_group(leader: u32, signal: Signal) {
    if let Some(pid) = group_pid(leader) {
        let _ = kill_process_group(pid, signal);
    }
}

fn group_pid(leader: u32) -> Option<Pid> {
    i32::try_from(leader).ok().filter(|&id| id > 1).and_then(Pid::from_raw)
}

pub(crate) fn group_lives(leader: u32) -> bool {
    group_pid(leader).is_some_and(|pid| test_kill_process_group(pid).is_ok())
}

#[derive(Debug)]
pub(crate) struct Group {
    pub(crate) leader: u32,
    pub(crate) ledger: Option<Ledger>,
    pub(crate) live: bool,
}

impl Group {
    pub(crate) fn settle(&mut self) {
        self.live = false;
        if let Some(ledger) = &self.ledger {
            ledger.remove(self.leader);
        }
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        if !self.live {
            return;
        }
        signal_group(self.leader, Signal::TERM);
        let (leader, ledger) = (self.leader, self.ledger.take());
        let stop = move || {
            let deadline = Instant::now() + STOP_GRACE;
            while group_lives(leader) && Instant::now() < deadline {
                std::thread::sleep(RECHECK);
            }
            signal_group(leader, Signal::KILL);
            if let Some(ledger) = ledger {
                ledger.remove(leader);
            }
        };
        if std::thread::Builder::new().name("remex-stop-group".into()).spawn(stop).is_err() {
            signal_group(self.leader, Signal::KILL);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ended {
    Exited(ExitStatus),
    ExitedLeavingOutputHeld(ExitStatus),
    TimedOut,
    Halted,
}

#[derive(Debug)]
pub(crate) struct Running {
    child: Child,
    pieces: mpsc::Receiver<String>,
    reader: JoinHandle<()>,
    group: Group,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

impl Running {
    pub(crate) fn spawn(script: &str, cwd: &Path) -> std::io::Result<Self> {
        Self::spawn_with(script, cwd, global_ledger(), session_env())
    }

    fn spawn_with(
        script: &str,
        cwd: &Path,
        ledger: Option<Ledger>,
        env: Vec<(&'static str, OsString)>,
    ) -> std::io::Result<Self> {
        let (output, writer) = std::io::pipe()?;
        let output = ChildStdout::from_std(std::process::ChildStdout::from(OwnedFd::from(output)))?;
        let child = spawn_in_own_session(script, cwd, writer, env)?;
        let leader = child.id().ok_or_else(|| std::io::Error::other("the shell ended at once"))?;
        if let Some(ledger) = &ledger {
            ledger.record(leader);
        }
        let group = Group { leader, ledger, live: true };
        let (tx, pieces) = mpsc::channel(PIECES_IN_FLIGHT);
        let reader = tokio::spawn(forward(output, tx));
        Ok(Self { child, pieces, reader, group })
    }

    pub(crate) async fn run(
        &mut self,
        timeout: Option<Duration>,
        mut sink: impl FnMut(&str) -> bool,
    ) -> std::io::Result<Ended> {
        let deadline = deadline_after(timeout);
        let mut open = true;
        let ended = loop {
            tokio::select! {
                status = self.child.wait() => break Ended::Exited(status?),
                piece = self.pieces.recv(), if open => match piece {
                    Some(piece) if !sink(&piece) => break Ended::Halted,
                    Some(_) => {}
                    None => open = false,
                },
                () = sleep_until(deadline), if deadline.is_some() => break Ended::TimedOut,
            }
        };
        let ended = match ended {
            Ended::Exited(status) if !self.drain(&mut sink).await => {
                signal_group(self.group.leader, Signal::KILL);
                self.drain(&mut sink).await;
                Ended::ExitedLeavingOutputHeld(status)
            }
            Ended::TimedOut | Ended::Halted => {
                self.stop().await;
                self.drain(&mut sink).await;
                ended
            }
            _ => ended,
        };
        self.group.settle();
        Ok(ended)
    }

    async fn stop(&mut self) {
        signal_group(self.group.leader, Signal::TERM);
        let _ = tokio::time::timeout(STOP_GRACE, self.child.wait()).await;
        signal_group(self.group.leader, Signal::KILL);
        let _ = self.child.wait().await;
    }

    async fn drain(&mut self, sink: &mut impl FnMut(&str) -> bool) -> bool {
        let cap = tokio::time::Instant::now() + STOP_GRACE;
        loop {
            let now = tokio::time::Instant::now();
            let wait_until = match group_lives(self.group.leader) {
                true if now >= cap => return false,
                true => (now + PIPE_GRACE).min(cap),
                false if now >= cap => return true,
                false => cap,
            };
            match tokio::time::timeout_at(wait_until, self.pieces.recv()).await {
                Ok(Some(piece)) => {
                    sink(&piece);
                }
                Ok(None) => return true,
                Err(_) if group_lives(self.group.leader) => return false,
                Err(_) => {}
            }
        }
    }
}

fn spawn_in_own_session(
    script: &str,
    cwd: &Path,
    output: PipeWriter,
    env: Vec<(&'static str, OsString)>,
) -> std::io::Result<Child> {
    let stdout = output.try_clone()?;
    let mut command = CommandWrap::with_new("sh", |command| {
        command
            .arg("-c")
            .arg(script)
            .current_dir(cwd)
            .env(RUN_BY_AN_AGENT.0, RUN_BY_AN_AGENT.1)
            .envs(NONINTERACTIVE)
            .env_remove(EXECUTABLE_ENV)
            .env_remove(SOCKET_ENV)
            .envs(env.iter().map(|(key, value)| (key, value)))
            .stdin(Stdio::null())
            .stdout(stdout)
            .stderr(output);
    });
    let leader: Box<dyn Any> = command.wrap(ProcessSession).spawn()?.into_inner();
    leader
        .downcast::<Child>()
        .map(|child| *child)
        .map_err(|_| std::io::Error::other("the session leader is not a plain child"))
}

fn deadline_after(timeout: Option<Duration>) -> Option<tokio::time::Instant> {
    timeout.map(|timeout| tokio::time::Instant::now() + timeout.min(LONGEST_TIMEOUT))
}

async fn sleep_until(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

async fn forward(mut pipe: impl AsyncRead + Unpin, pieces: mpsc::Sender<String>) {
    let mut pending = Vec::new();
    let mut chunk = vec![0u8; READ_CHUNK];
    loop {
        let read = match pipe.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(read) => read,
        };
        pending.extend_from_slice(&chunk[..read]);
        while let Some(end) = piece_end(&pending) {
            let piece: Vec<u8> = pending.drain(..end).collect();
            if pieces.send(String::from_utf8_lossy(&piece).into_owned()).await.is_err() {
                return;
            }
        }
    }
    if !pending.is_empty() {
        let _ = pieces.send(String::from_utf8_lossy(&pending).into_owned()).await;
    }
}

fn piece_end(bytes: &[u8]) -> Option<usize> {
    if let Some(newline) = bytes.iter().position(|&byte| byte == b'\n') {
        return Some(newline + 1);
    }
    let head = bytes.get(..MAX_PIECE)?;
    match std::str::from_utf8(head) {
        Err(cut) if cut.error_len().is_none() && cut.valid_up_to() > 0 => Some(cut.valid_up_to()),
        _ => Some(MAX_PIECE),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alive(pid: i32) -> bool {
        rustix::process::test_kill_process(Pid::from_raw(pid).unwrap()).is_ok()
    }

    async fn dies_soon(pid: i32) -> bool {
        for _ in 0..200 {
            if !alive(pid) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        false
    }

    async fn pid_in(file: &Path) -> i32 {
        for _ in 0..400 {
            let written = std::fs::read_to_string(file).ok();
            if let Some(pid) = written.and_then(|text| text.trim().parse().ok()) {
                return pid;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{} never named a process", file.display());
    }

    #[test]
    fn every_timeout_however_large_sets_a_deadline_no_later_than_the_longest() {
        let cases = [
            (None, None),
            (Some(Duration::ZERO), Some(Duration::ZERO)),
            (Some(Duration::from_secs(5)), Some(Duration::from_secs(5))),
            (Some(Duration::from_secs(u64::MAX)), Some(LONGEST_TIMEOUT)),
            (Some(Duration::MAX), Some(LONGEST_TIMEOUT)),
        ];
        for (timeout, want) in cases {
            let before = tokio::time::Instant::now();
            let deadline = deadline_after(timeout);
            let after = tokio::time::Instant::now();
            match (deadline, want) {
                (None, None) => {}
                (Some(deadline), Some(want)) => {
                    assert!(deadline >= before + want, "{timeout:?}");
                    assert!(deadline <= after + want, "{timeout:?}");
                }
                (got, _) => panic!("{timeout:?} gave {got:?}"),
            }
        }
    }

    async fn ran(script: &str, cwd: &Path, timeout: Option<Duration>) -> (Ended, String, Duration) {
        let started = Instant::now();
        let mut running = Running::spawn_with(script, cwd, None, Vec::new()).unwrap();
        let mut text = String::new();
        let ended = running
            .run(timeout, |piece| {
                text.push_str(piece);
                true
            })
            .await
            .unwrap();
        (ended, text, started.elapsed())
    }

    fn exit_code(ended: Ended) -> Option<i32> {
        match ended {
            Ended::Exited(status) | Ended::ExitedLeavingOutputHeld(status) => status.code(),
            _ => None,
        }
    }

    #[test]
    fn a_piece_ends_at_a_newline_or_at_the_cap_on_a_char_boundary() {
        let long = "a".repeat(MAX_PIECE + 5);
        let mut split = "a".repeat(MAX_PIECE - 1);
        split.push('é');
        let cases: [(&[u8], Option<usize>); 6] = [
            (b"", None),
            (b"no newline yet", None),
            (b"one\ntwo\n", Some(4)),
            (b"\n", Some(1)),
            (long.as_bytes(), Some(MAX_PIECE)),
            (split.as_bytes(), Some(MAX_PIECE - 1)),
        ];
        for (bytes, expected) in cases {
            assert_eq!(piece_end(bytes), expected, "{} bytes", bytes.len());
        }
    }

    #[tokio::test]
    async fn stdout_and_stderr_arrive_interleaved_in_the_order_they_were_written() {
        let dir = tempfile::tempdir().unwrap();
        let script = "echo a; sleep 0.1; echo b >&2; sleep 0.1; printf c; exit 3";
        let (ended, text, _) = ran(script, dir.path(), None).await;
        assert_eq!(text, "a\nb\nc");
        assert_eq!(exit_code(ended), Some(3));
    }

    #[tokio::test]
    async fn stdout_and_stderr_written_back_to_back_keep_the_order_they_were_written_in() {
        let dir = tempfile::tempdir().unwrap();
        let script = "for i in $(seq 1 100); do echo out$i; echo err$i >&2; done";
        let (ended, text, _) = ran(script, dir.path(), None).await;
        let expected: String = (1..=100).map(|i| format!("out{i}\nerr{i}\n")).collect();
        assert_eq!(text, expected);
        assert_eq!(exit_code(ended), Some(0));
    }

    #[tokio::test]
    async fn a_line_split_between_stdout_and_stderr_reads_as_a_terminal_shows_it() {
        let dir = tempfile::tempdir().unwrap();
        let (_, text, _) = ran("printf 'out '; echo err >&2; echo out", dir.path(), None).await;
        assert_eq!(text, "out err\nout\n");
    }

    #[tokio::test]
    async fn every_editor_a_program_may_open_is_one_that_exits_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let script =
            r#"printf '%s %s %s %s\n' "$GIT_EDITOR" "$GIT_SEQUENCE_EDITOR" "$VISUAL" "$EDITOR""#;
        let (_, text, _) = ran(script, dir.path(), None).await;
        assert_eq!(text, "true true true true\n");
    }

    #[tokio::test]
    async fn the_command_runs_in_its_cwd_with_no_stdin_and_is_told_remex_runs_it() {
        let dir = tempfile::tempdir().unwrap();
        let script = "pwd -P; cat; printf '%s %s\\n' \"$AI_AGENT\" \"$GIT_TERMINAL_PROMPT\"";
        let (ended, text, _) = ran(script, dir.path(), None).await;
        let cwd = dir.path().canonicalize().unwrap();
        assert_eq!(text, format!("{}\nremex 0\n", cwd.display()));
        assert_eq!(exit_code(ended), Some(0));
    }

    #[tokio::test]
    async fn the_session_env_reaches_the_command_beside_the_agent_marker() {
        let dir = tempfile::tempdir().unwrap();
        let env = vec![("REMEX_MCP_SOCKET", OsString::from("/tmp/remex-1.sock"))];
        let script = r#"printf '%s %s\n' "$AI_AGENT" "$REMEX_MCP_SOCKET""#;
        let mut running = Running::spawn_with(script, dir.path(), None, env).unwrap();
        let mut text = String::new();
        running
            .run(None, |piece| {
                text.push_str(piece);
                true
            })
            .await
            .unwrap();
        assert_eq!(text, "remex /tmp/remex-1.sock\n");
    }

    #[tokio::test]
    async fn a_timeout_stops_the_whole_group_and_keeps_what_was_printed() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("child.pid");
        let script = format!("sleep 30 & echo $! > {}; echo begun; wait", pidfile.display());
        let (ended, text, took) = ran(&script, dir.path(), Some(Duration::from_millis(300))).await;
        assert_eq!(ended, Ended::TimedOut);
        assert_eq!(text, "begun\n");
        assert!(took < STOP_GRACE + Duration::from_secs(2), "{took:?}");
        let grandchild = pid_in(&pidfile).await;
        assert!(dies_soon(grandchild).await, "{grandchild} outlived the timeout");
    }

    #[tokio::test]
    async fn a_command_that_ignores_sigterm_is_killed_after_the_grace() {
        let dir = tempfile::tempdir().unwrap();
        let script = "trap '' TERM; echo begun; while :; do sleep 0.05; done";
        let (ended, text, took) = ran(script, dir.path(), Some(Duration::from_millis(100))).await;
        assert_eq!(ended, Ended::TimedOut);
        assert_eq!(text, "begun\n");
        assert!(took >= STOP_GRACE, "{took:?}");
    }

    #[tokio::test]
    async fn a_sink_that_has_enough_halts_the_command() {
        let dir = tempfile::tempdir().unwrap();
        let mut running = Running::spawn_with("yes", dir.path(), None, Vec::new()).unwrap();
        let mut seen = 0;
        let ended = running
            .run(None, |_| {
                seen += 1;
                seen < 10
            })
            .await
            .unwrap();
        assert_eq!(ended, Ended::Halted);
        assert!(running.child.try_wait().unwrap().is_some(), "the halted command was reaped");
    }

    #[tokio::test]
    async fn what_a_finished_command_left_running_on_its_output_is_killed_with_its_group() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("child.pid");
        let script = format!("sleep 30 & echo $! > {}; echo done", pidfile.display());
        let (ended, text, took) = ran(&script, dir.path(), None).await;
        assert!(matches!(ended, Ended::ExitedLeavingOutputHeld(_)), "{ended:?}");
        assert_eq!(exit_code(ended), Some(0));
        assert_eq!(text, "done\n");
        assert!(took < Duration::from_secs(5), "{took:?}");
        let grandchild = pid_in(&pidfile).await;
        assert!(dies_soon(grandchild).await, "{grandchild} outlived its command");
    }

    #[tokio::test]
    async fn a_slow_reader_gets_all_the_output_and_no_held_verdict_when_nothing_outlives_the_command(
    ) {
        let dir = tempfile::tempdir().unwrap();
        let script = r#"awk 'BEGIN { s = sprintf("%99s", ""); gsub(/ /, "a", s); for (i = 0; i < 4000; i++) print s }'"#;
        let mut running = Running::spawn_with(script, dir.path(), None, Vec::new()).unwrap();
        let mut text = String::new();
        let ended = running
            .run(None, |piece| {
                std::thread::sleep(Duration::from_micros(200));
                text.push_str(piece);
                true
            })
            .await
            .unwrap();
        assert!(matches!(ended, Ended::Exited(_)), "{ended:?}");
        assert_eq!(exit_code(ended), Some(0));
        assert_eq!(text.len(), 4000 * 100);
    }

    #[tokio::test]
    async fn a_background_job_that_keeps_writing_to_the_output_is_killed_within_a_bound() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("child.pid");
        let script = format!(
            "(while :; do echo tick; sleep 0.01; done) & echo $! > {}; echo done",
            pidfile.display()
        );
        let (ended, text, took) = ran(&script, dir.path(), None).await;
        assert!(matches!(ended, Ended::ExitedLeavingOutputHeld(_)), "{ended:?}");
        assert!(text.contains("done\n"), "{text:?}");
        assert!(took < STOP_GRACE * 2 + Duration::from_secs(1), "{took:?}");
        let job = pid_in(&pidfile).await;
        assert!(dies_soon(job).await, "{job} outlived its command");
    }

    #[tokio::test]
    async fn dropping_a_running_command_stops_its_group_and_takes_it_off_the_ledger() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::at(dir.path().join("groups"));
        std::fs::create_dir(dir.path().join("groups")).unwrap();
        let pidfile = dir.path().join("child.pid");
        let script = format!("sleep 30 & echo $! > {}; wait", pidfile.display());
        let running =
            Running::spawn_with(&script, dir.path(), Some(ledger.clone()), Vec::new()).unwrap();
        assert_eq!(ledger.leaders(), [running.group.leader]);
        let grandchild = pid_in(&pidfile).await;
        drop(running);
        assert!(dies_soon(grandchild).await, "{grandchild} outlived the drop");
        for _ in 0..200 {
            if ledger.leaders().is_empty() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("the ledger still lists {:?}", ledger.leaders());
    }

    #[tokio::test]
    async fn a_ledger_lists_a_group_while_it_runs_and_drops_it_once_reaped() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::at(dir.path());
        let mut running =
            Running::spawn_with("sleep 0.2", dir.path(), Some(ledger.clone()), Vec::new()).unwrap();
        assert_eq!(ledger.leaders(), [running.group.leader]);
        let ended = running.run(None, |_| true).await.unwrap();
        assert_eq!(exit_code(ended), Some(0));
        assert!(ledger.leaders().is_empty(), "{:?}", ledger.leaders());
    }

    #[tokio::test]
    async fn the_command_leads_its_own_session_and_group_apart_from_remex() {
        let dir = tempfile::tempdir().unwrap();
        let mut running = Running::spawn_with("sleep 5", dir.path(), None, Vec::new()).unwrap();
        let leader = Pid::from_raw(running.group.leader as i32);
        assert_eq!(rustix::process::getsid(leader).unwrap(), leader.unwrap());
        assert_eq!(rustix::process::getpgid(leader).unwrap(), leader.unwrap());
        assert_ne!(rustix::process::getsid(None).unwrap(), leader.unwrap());
        running.stop().await;
    }

    #[test]
    fn a_ledger_entry_names_a_leader_only_when_it_is_a_process_id_above_one() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["0", "1", "4242", "4343", "nope", "12.tmp"] {
            std::fs::write(dir.path().join(name), "").unwrap();
        }
        assert_eq!(Ledger::at(dir.path()).leaders(), [4242, 4343]);
        assert!(Ledger::at(dir.path().join("missing")).leaders().is_empty());
    }

    #[test]
    fn kill_left_kills_every_listed_group_and_clears_its_entry() {
        use std::os::unix::process::{CommandExt, ExitStatusExt};
        let dir = tempfile::tempdir().unwrap();
        let mut child =
            std::process::Command::new("sleep").arg("30").process_group(0).spawn().unwrap();
        let ledger = Ledger::at(dir.path());
        ledger.record(child.id());

        ledger.kill_left();

        let status = crate::agent::tools::fifo_fixture::returns_promptly(move || child.wait());
        assert_eq!(status.unwrap().signal(), Some(9));
        assert!(ledger.leaders().is_empty());
    }

    #[test]
    fn reading_the_ledger_without_waiting_yields_nothing_while_another_holder_has_the_lock() {
        let empty = Mutex::new(None);
        assert!(ledger_without_waiting(&empty).is_none());
        let slot = Mutex::new(Some(Ledger::at("/run/groups")));
        assert_eq!(
            ledger_without_waiting(&slot).map(|ledger| ledger.dir),
            Some("/run/groups".into())
        );
        let held = slot.lock().unwrap();
        assert!(ledger_without_waiting(&slot).is_none());
        drop(held);
    }
}
