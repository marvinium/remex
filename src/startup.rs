use std::fs::File;
use std::io::{Read as _, Write as _};
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::agent::TEST_SCRIPT_ENV;

pub const MIB: f64 = 1024.0 * 1024.0;

const MEGA: f64 = 1_000_000.0;

pub const SAMPLES: usize = 20;

pub const WARMUP: usize = 3;

pub const FLOOR_SUBCOMMAND: &str = "status";

const FLOOR_PROBE_KEY: &str = "floor-probe-key";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Floor,
    Ready,
}

impl Phase {
    pub fn as_str(&self) -> &'static str {
        match self {
            Phase::Floor => "floor",
            Phase::Ready => "ready",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Stats {
    sorted: Vec<f64>,
}

impl Stats {
    pub fn new(samples: impl IntoIterator<Item = f64>) -> Self {
        let mut sorted: Vec<f64> = samples.into_iter().collect();
        sorted.sort_by(f64::total_cmp);
        Self { sorted }
    }

    pub fn len(&self) -> usize {
        self.sorted.len()
    }

    pub fn is_empty(&self) -> bool {
        self.sorted.is_empty()
    }

    pub fn median(&self) -> f64 {
        let n = self.sorted.len();
        match n {
            0 => 0.0,
            _ if n % 2 == 1 => self.sorted[n / 2],
            _ => (self.sorted[n / 2 - 1] + self.sorted[n / 2]) / 2.0,
        }
    }

    pub fn min(&self) -> f64 {
        self.sorted.first().copied().unwrap_or(0.0)
    }

    pub fn max(&self) -> f64 {
        self.sorted.last().copied().unwrap_or(0.0)
    }

    pub fn spread(&self) -> f64 {
        self.max() - self.min()
    }
}

const TIME: (&str, &str) = ("/usr/bin/time", "-l");

pub const PEAK_RSS: &str = "maximum resident set size";

pub const INSTRUCTIONS_RETIRED: &str = "instructions retired";

fn time_wrapper() -> Option<(&'static str, &'static str)> {
    (cfg!(target_os = "macos") && Path::new(TIME.0).exists()).then_some(TIME)
}

pub fn counter(stderr: &str, name: &str) -> Result<u64, String> {
    let found =
        stderr.lines().find_map(|line| line.trim().strip_suffix(name)?.trim().parse::<u64>().ok());
    found.ok_or_else(|| {
        format!("/usr/bin/time -l reported no {name}; its output was: {}", stderr.trim())
    })
}

pub fn check_exit(phase: Phase, code: Option<i32>, stderr: &str) -> Result<(), String> {
    match code {
        None => {
            Err(format!("the {} probe was killed by a signal (no exit status)", phase.as_str()))
        }
        Some(0) => Ok(()),
        Some(code) => Err(format!(
            "the {} probe must exit 0, got exit {code}: {}",
            phase.as_str(),
            stderr.trim()
        )),
    }
}

#[derive(Debug, Clone)]
pub struct Measurement {
    pub phase: Phase,
    pub wall_ms: Stats,
    pub rss_bytes: Option<Stats>,
    pub binary_bytes: u64,
}

impl Measurement {
    pub fn peak_rss_mib(&self) -> Option<f64> {
        self.rss_bytes.as_ref().filter(|s| !s.is_empty()).map(|s| s.median() / MIB)
    }

    pub fn binary_mib(&self) -> f64 {
        self.binary_bytes as f64 / MIB
    }
}

pub fn render_text(m: &Measurement) -> String {
    let rss = match m.peak_rss_mib() {
        Some(mib) => format!("{mib:.2} MiB"),
        None => "not measured (needs macOS /usr/bin/time -l)".to_string(),
    };
    [
        format!("phase: {}", m.phase.as_str()),
        format!(
            "{}, after {WARMUP} discarded warmups",
            spread_line("startup", &m.wall_ms, 1.0, "ms")
        ),
        format!("peak RSS median: {rss}"),
        format!("binary: {:.2} MiB", m.binary_mib()),
    ]
    .join("\n")
}

pub fn default_binary() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("target/release/remex")
}

pub const TURN_SAMPLES: usize = 5;

pub const MANY_TURNS: usize = 40;

pub const PROBE_MESSAGE: &[u8] = b"go\r";

const QUIT: &[u8] = b"\x04";

const IDLE_REPORT: &[u8] = b"\x1b]7501;state=idle:app=remex\x1b\\";

const DONE_REPORT: &[u8] = b"\x1b]7501;state=done:app=remex\x1b\\";

const PROBE_DEADLINE: Duration = Duration::from_secs(20);

const EXIT_POLL: Duration = Duration::from_millis(2);

const FIXTURE_PROVIDER: &str = "fixture";

const FIXTURE_MODEL: &str = "m";

const RESPONSES_FIXTURE: &str = "tests/fixtures/fake_responses_server.py";

pub fn instructions_per_request(one_turn: f64, many_turns: f64, turns: usize) -> f64 {
    let extra_turns = turns.saturating_sub(1).max(1) as f64;
    (many_turns - one_turn) / extra_turns
}

pub fn single_request_turns_script(turns: usize) -> String {
    let reply = serde_json::json!({"items": [
        {"type": "text_delta", "text": "ok\nOUTCOME done"},
        {"type": "stop", "reason": "end_turn"},
    ]});
    let script = serde_json::json!({"model": "scripted", "responses": vec![reply; turns]});
    script.to_string()
}

pub fn fixture_provider_config(base_url: &str) -> String {
    serde_json::json!({
        "providers": {FIXTURE_PROVIDER: {"base_url": base_url}},
        "model": format!("{FIXTURE_PROVIDER}/{FIXTURE_MODEL}"),
    })
    .to_string()
}

pub fn prefix_bytes(request_body: &[u8]) -> Option<usize> {
    let body: serde_json::Value = serde_json::from_slice(request_body).ok()?;
    let system_bytes = body.get("instructions")?.as_str()?.len();
    let tools_bytes = serde_json::to_string(body.get("tools")?).ok()?.len();
    Some(system_bytes + tools_bytes)
}

#[derive(Debug, Clone)]
pub struct WorkerMeasurement {
    pub instructions_one_turn: Stats,
    pub instructions_many_turns: Stats,
    pub rss_bytes_one_turn: Stats,
    pub rss_bytes_many_turns: Stats,
    pub prefix_bytes: usize,
}

impl WorkerMeasurement {
    pub fn least_disturbed_instructions_per_request(&self) -> f64 {
        instructions_per_request(
            self.instructions_one_turn.min(),
            self.instructions_many_turns.min(),
            MANY_TURNS,
        )
    }

    pub fn rss_mib_after_one_turn(&self) -> f64 {
        self.rss_bytes_one_turn.median() / MIB
    }

    pub fn rss_mib_after_many_turns(&self) -> f64 {
        self.rss_bytes_many_turns.median() / MIB
    }
}

fn spread_line(name: &str, stats: &Stats, scale: f64, unit: &str) -> String {
    format!(
        "{name}: median {:.2} {unit} (min {:.2}, max {:.2}, spread {:.2}; {} samples)",
        stats.median() / scale,
        stats.min() / scale,
        stats.max() / scale,
        stats.spread() / scale,
        stats.len()
    )
}

pub fn render_worker_text(m: &WorkerMeasurement) -> String {
    let many = format!("{MANY_TURNS} turns");
    [
        format!(
            "turn cost: {:.2}M instructions per request",
            m.least_disturbed_instructions_per_request() / MEGA
        ),
        spread_line("  instructions, scripted, 1 turn", &m.instructions_one_turn, MEGA, "M"),
        spread_line(
            &format!("  instructions, scripted, {many}"),
            &m.instructions_many_turns,
            MEGA,
            "M",
        ),
        format!(
            "worker RSS: {:.2} MiB after 1 turn, {:.2} after {many}",
            m.rss_mib_after_one_turn(),
            m.rss_mib_after_many_turns()
        ),
        spread_line("  rss, http, 1 turn", &m.rss_bytes_one_turn, MIB, "MiB"),
        spread_line(&format!("  rss, http, {many}"), &m.rss_bytes_many_turns, MIB, "MiB"),
        format!("prefix: {} bytes", m.prefix_bytes),
    ]
    .join("\n")
}

struct Rig {
    home: tempfile::TempDir,
    project: tempfile::TempDir,
}

impl Rig {
    fn new() -> Result<Self, String> {
        let home = tempfile::tempdir().map_err(|e| format!("cannot create a temp HOME: {e}"))?;
        let project =
            tempfile::tempdir().map_err(|e| format!("cannot create a temp project dir: {e}"))?;
        Ok(Self { home, project })
    }

    fn write(&self, relative: &str, contents: &str) -> Result<PathBuf, String> {
        let path = self.home.path().join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
        }
        std::fs::write(&path, contents)
            .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
        Ok(path)
    }

    fn scripted(&self, turns: usize) -> Result<PathBuf, String> {
        self.write(&format!("script-{turns}.json"), &single_request_turns_script(turns))
    }

    fn command(&self, bin: &Path, wrapper: Option<(&str, &str)>) -> Command {
        let mut cmd = match wrapper {
            Some((program, flag)) => {
                let mut c = Command::new(program);
                c.arg(flag).arg(bin);
                c
            }
            None => Command::new(bin),
        };
        cmd.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", self.home.path())
            .env("XDG_CONFIG_HOME", self.home.path().join("config"))
            .env("XDG_DATA_HOME", self.home.path().join("data"))
            .env("TERM", "dumb")
            .current_dir(self.project.path());
        cmd
    }
}

struct Pty {
    writer: File,
    chunks: mpsc::Receiver<Vec<u8>>,
    seen: Vec<u8>,
    cursor: usize,
}

fn open_pty() -> Result<(File, OwnedFd), String> {
    use rustix::fs::{Mode, OFlags};
    use rustix::pty::{grantpt, openpt, ptsname, unlockpt, OpenptFlags};
    let failed = |e: rustix::io::Errno| format!("cannot open a pty: {e}");
    let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).map_err(failed)?;
    grantpt(&master).map_err(failed)?;
    unlockpt(&master).map_err(failed)?;
    let name = ptsname(&master, Vec::new()).map_err(failed)?;
    let slave = rustix::fs::open(name.as_c_str(), OFlags::RDWR | OFlags::NOCTTY, Mode::empty())
        .map_err(failed)?;
    Ok((File::from(master), slave))
}

impl Pty {
    fn new(master: File) -> Result<Self, String> {
        let mut reader = master.try_clone().map_err(|e| format!("cannot clone the pty: {e}"))?;
        let (tx, chunks) = mpsc::channel();
        std::thread::spawn(move || {
            let mut chunk = [0u8; 8192];
            while let Ok(n) = reader.read(&mut chunk) {
                if n == 0 || tx.send(chunk[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
        Ok(Self { writer: master, chunks, seen: Vec::new(), cursor: 0 })
    }

    fn send(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.writer
            .write_all(bytes)
            .and_then(|()| self.writer.flush())
            .map_err(|e| format!("cannot write to the console: {e}"))
    }

    fn wait_for(&mut self, report: &[u8], deadline: Instant) -> Result<(), String> {
        loop {
            let unread = &self.seen[self.cursor..];
            if let Some(at) = unread.windows(report.len()).position(|w| w == report) {
                self.cursor += at + report.len();
                return Ok(());
            }
            let left = deadline.saturating_duration_since(Instant::now());
            match self.chunks.recv_timeout(left) {
                Ok(chunk) => self.seen.extend_from_slice(&chunk),
                Err(_) => {
                    return Err(format!(
                        "the console never reported {:?}; its output was: {:?}",
                        String::from_utf8_lossy(report),
                        String::from_utf8_lossy(&self.seen)
                    ))
                }
            }
        }
    }
}

struct ConsoleRun {
    ready_ms: f64,
    stderr: String,
}

fn wait_for_exit(child: &mut Child, deadline: Instant) -> Result<Option<i32>, String> {
    loop {
        if let Some(status) =
            child.try_wait().map_err(|e| format!("cannot poll the console: {e}"))?
        {
            return Ok(status.code());
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err("the console did not exit after Ctrl+D".to_string());
        }
        std::thread::sleep(EXIT_POLL);
    }
}

fn drive(pty: &mut Pty, turns: usize, started: Instant) -> Result<f64, String> {
    let deadline = Instant::now() + PROBE_DEADLINE;
    pty.wait_for(IDLE_REPORT, deadline)?;
    let ready_ms = started.elapsed().as_secs_f64() * 1000.0;
    for _ in 0..turns {
        pty.send(PROBE_MESSAGE)?;
        pty.wait_for(DONE_REPORT, deadline)?;
    }
    pty.send(QUIT)?;
    Ok(ready_ms)
}

fn run_console(
    rig: &Rig,
    bin: &Path,
    script: Option<&Path>,
    turns: usize,
    wrapper: Option<(&str, &str)>,
) -> Result<ConsoleRun, String> {
    let (master, slave) = open_pty()?;
    let stdin = slave.try_clone().map_err(|e| format!("cannot clone the pty: {e}"))?;
    let mut cmd = rig.command(bin, wrapper);
    cmd.stdin(Stdio::from(stdin)).stdout(Stdio::from(slave)).stderr(Stdio::piped());
    if let Some(script) = script {
        cmd.env(TEST_SCRIPT_ENV, script);
    }
    let mut pty = Pty::new(master)?;
    let started = Instant::now();
    let mut child = cmd.spawn().map_err(|e| format!("cannot run {}: {e}", bin.display()))?;
    drop(cmd);
    let mut stderr_pipe = child.stderr.take();
    let stderr = std::thread::spawn(move || {
        let mut text = String::new();
        if let Some(pipe) = stderr_pipe.as_mut() {
            let _ = pipe.read_to_string(&mut text);
        }
        text
    });
    let driven = drive(&mut pty, turns, started);
    if driven.is_err() {
        let _ = child.kill();
    }
    let code = wait_for_exit(&mut child, Instant::now() + PROBE_DEADLINE);
    let stderr = stderr.join().unwrap_or_default();
    let ready_ms = driven.map_err(|e| format!("{e}; stderr: {}", stderr.trim()))?;
    check_exit(Phase::Ready, code?, &stderr)?;
    Ok(ConsoleRun { ready_ms, stderr })
}

fn sample(
    rig: &Rig,
    bin: &Path,
    phase: Phase,
    wrapper: Option<(&str, &str)>,
) -> Result<(f64, String), String> {
    match phase {
        Phase::Floor => {
            let mut cmd = rig.command(bin, wrapper);
            if let Some(key_env) = crate::agent::Config::default().endpoint.api_key_env {
                cmd.env(key_env, FLOOR_PROBE_KEY);
            }
            cmd.arg(FLOOR_SUBCOMMAND)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped());
            let started = Instant::now();
            let out = cmd.output().map_err(|e| format!("cannot run {}: {e}", bin.display()))?;
            let elapsed = started.elapsed();
            let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
            check_exit(phase, out.status.code(), &stderr)?;
            Ok((elapsed.as_secs_f64() * 1000.0, stderr))
        }
        Phase::Ready => {
            let script = rig.scripted(0)?;
            let run = run_console(rig, bin, Some(&script), 0, wrapper)?;
            Ok((run.ready_ms, run.stderr))
        }
    }
}

pub fn measure(
    bin: &Path,
    phase: Phase,
    samples: usize,
    warmup: usize,
) -> Result<Measurement, String> {
    let binary_bytes =
        std::fs::metadata(bin).map_err(|e| format!("cannot stat {}: {e}", bin.display()))?.len();
    let rig = Rig::new()?;

    for _ in 0..warmup {
        sample(&rig, bin, phase, None)?;
    }
    let mut wall = Vec::with_capacity(samples);
    for _ in 0..samples {
        wall.push(sample(&rig, bin, phase, None)?.0);
    }

    let rss_bytes = match time_wrapper() {
        None => None,
        Some(wrapper) => {
            let mut values = Vec::with_capacity(samples);
            for _ in 0..samples {
                let (_, stderr) = sample(&rig, bin, phase, Some(wrapper))?;
                values.push(counter(&stderr, PEAK_RSS)? as f64);
            }
            Some(Stats::new(values))
        }
    };

    Ok(Measurement { phase, wall_ms: Stats::new(wall), rss_bytes, binary_bytes })
}

struct ResponsesFixture {
    child: Child,
    base_url: String,
    first_body: PathBuf,
}

impl ResponsesFixture {
    fn start(rig: &Rig) -> Result<Self, String> {
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join(RESPONSES_FIXTURE);
        let first_body = rig.home.path().join("first-request.json");
        let mut child = Command::new("python3")
            .arg("-I")
            .arg(&script)
            .arg(&first_body)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("cannot start {}: {e}", script.display()))?;
        let mut port = String::new();
        if let Some(stdout) = child.stdout.take() {
            let _ = std::io::BufRead::read_line(&mut std::io::BufReader::new(stdout), &mut port);
        }
        let port = port.trim().to_string();
        let fixture = Self { child, base_url: format!("http://127.0.0.1:{port}/v1"), first_body };
        if port.parse::<u16>().is_err() {
            return Err(format!("{} printed no port: {port:?}", script.display()));
        }
        Ok(fixture)
    }

    fn prefix_bytes(&self) -> Result<usize, String> {
        let body = std::fs::read(&self.first_body)
            .map_err(|e| format!("the fixture recorded no request: {e}"))?;
        prefix_bytes(&body).ok_or_else(|| "the first request had no instructions or tools".into())
    }
}

impl Drop for ResponsesFixture {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn console_samples(
    rig: &Rig,
    bin: &Path,
    script: Option<&Path>,
    turns: usize,
    wrapper: (&str, &str),
    name: &str,
) -> Result<Stats, String> {
    let wrapper = Some(wrapper);
    for _ in 0..WARMUP {
        run_console(rig, bin, script, turns, wrapper)?;
    }
    let mut values = Vec::with_capacity(TURN_SAMPLES);
    for _ in 0..TURN_SAMPLES {
        let run = run_console(rig, bin, script, turns, wrapper)?;
        values.push(counter(&run.stderr, name)? as f64);
    }
    Ok(Stats::new(values))
}

pub fn measure_worker(bin: &Path) -> Result<Option<WorkerMeasurement>, String> {
    let Some(time) = time_wrapper() else { return Ok(None) };
    let scripted = Rig::new()?;
    let one = scripted.scripted(1)?;
    let many = scripted.scripted(MANY_TURNS)?;
    let instructions_one_turn =
        console_samples(&scripted, bin, Some(&one), 1, time, INSTRUCTIONS_RETIRED)?;
    let instructions_many_turns =
        console_samples(&scripted, bin, Some(&many), MANY_TURNS, time, INSTRUCTIONS_RETIRED)?;

    let http = Rig::new()?;
    let fixture = ResponsesFixture::start(&http)?;
    http.write("config/remex/config.json", &fixture_provider_config(&fixture.base_url))?;
    let rss_bytes_one_turn = console_samples(&http, bin, None, 1, time, PEAK_RSS)?;
    let prefix_bytes = fixture.prefix_bytes()?;
    let rss_bytes_many_turns = console_samples(&http, bin, None, MANY_TURNS, time, PEAK_RSS)?;

    Ok(Some(WorkerMeasurement {
        instructions_one_turn,
        instructions_many_turns,
        rss_bytes_one_turn,
        rss_bytes_many_turns,
        prefix_bytes,
    }))
}
