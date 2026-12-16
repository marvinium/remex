#![allow(dead_code)]

use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use portable_pty::{Child, CommandBuilder, MasterPty, PtySize};

pub(crate) const DEADLINE: Duration = Duration::from_secs(20);
pub(crate) const WORKING: &str = "\x1b]7501;state=working:app=remex\x1b\\";
pub(crate) const DONE: &str = "\x1b]7501;state=done:app=remex\x1b\\";
pub(crate) const IDLE: &str = "\x1b]7501;state=idle:app=remex\x1b\\";
pub(crate) const CLEAR: &str = "\x1b]7501;state=clear\x1b\\";
pub(crate) const REPORT: &str = "\x1b]7501;";
pub(crate) const ERROR_REPORT: &str = "\x1b]7501;state=error";
pub(crate) const CTRL_D: &[u8] = b"\x04";

pub(crate) struct Launch {
    cmd: CommandBuilder,
    home: PathBuf,
    read_output: bool,
}

impl Launch {
    pub(crate) fn new(home: &Path, args: &[&str]) -> Self {
        let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_remex"));
        cmd.args(args);
        cmd.cwd(home);
        cmd.env("HOME", home);
        cmd.env("XDG_CONFIG_HOME", home.join("config"));
        cmd.env("XDG_DATA_HOME", home.join("data"));
        cmd.env("TERM", "xterm-256color");
        cmd.env_remove("OPENAI_API_KEY");
        cmd.env_remove("DEEPSEEK_API_KEY");
        cmd.env_remove("REMEX_LOG");
        cmd.env_remove("REMEX_TEST_SCRIPT");
        cmd.env_remove("OSC7577_TOKEN");
        Self { cmd, home: home.to_path_buf(), read_output: true }
    }

    pub(crate) fn script(mut self, json: &str) -> Self {
        let path = self.home.join("script.json");
        std::fs::write(&path, json).expect("write script");
        self.cmd.env("REMEX_TEST_SCRIPT", &path);
        self
    }

    pub(crate) fn env(mut self, key: &str, value: impl AsRef<std::ffi::OsStr>) -> Self {
        self.cmd.env(key, value);
        self
    }

    pub(crate) fn cwd(mut self, dir: &Path) -> Self {
        self.cmd.cwd(dir);
        self
    }

    pub(crate) fn leave_output_unread(mut self) -> Self {
        self.read_output = false;
        self
    }

    pub(crate) fn spawn(self) -> Console {
        let pair = portable_pty::native_pty_system()
            .openpty(PtySize { rows: 120, cols: 200, pixel_width: 0, pixel_height: 0 })
            .expect("allocate pty");
        let child = pair.slave.spawn_command(self.cmd).expect("spawn remex");
        drop(pair.slave);
        let writer = pair.master.take_writer().expect("take pty writer");
        let output = Arc::new(Mutex::new(Vec::new()));
        if self.read_output {
            let mut reader = pair.master.try_clone_reader().expect("clone pty reader");
            let sink = output.clone();
            std::thread::spawn(move || {
                let mut chunk = [0u8; 8192];
                while let Ok(n) = reader.read(&mut chunk) {
                    if n == 0 {
                        break;
                    }
                    sink.lock().unwrap().extend_from_slice(&chunk[..n]);
                }
            });
        }
        Console { _master: pair.master, writer, child, output, _home: None }
    }
}

pub(crate) struct Console {
    _master: Box<dyn MasterPty + Send>,
    writer: Box<dyn std::io::Write + Send>,
    pub(crate) child: Box<dyn Child + Send + Sync>,
    output: Arc<Mutex<Vec<u8>>>,
    _home: Option<tempfile::TempDir>,
}

impl Console {
    pub(crate) fn launch(script: &str, args: &[&str]) -> Self {
        let home = tempfile::tempdir().expect("create home");
        let mut console = Launch::new(home.path(), args).script(script).spawn();
        console._home = Some(home);
        console
    }

    pub(crate) fn pid(&self) -> String {
        self.child.process_id().expect("remex has a pid").to_string()
    }

    pub(crate) fn text(&self) -> String {
        String::from_utf8_lossy(&self.output.lock().unwrap()).into_owned()
    }

    pub(crate) fn send(&mut self, bytes: &[u8]) {
        self.writer.write_all(bytes).expect("write to pty");
        self.writer.flush().expect("flush pty");
    }

    pub(crate) fn wait_for(&self, what: &str, cond: impl Fn(&str) -> bool) -> String {
        let deadline = Instant::now() + DEADLINE;
        loop {
            let text = self.text();
            if cond(&text) {
                return text;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {what}; output: {text:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub(crate) fn exit_code_within(&mut self, within: Duration) -> Option<u32> {
        let deadline = Instant::now() + within;
        loop {
            if let Some(status) = self.child.try_wait().expect("poll remex") {
                return Some(status.exit_code());
            }
            if Instant::now() > deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub(crate) fn wait_for_exit(&mut self) -> u32 {
        match self.exit_code_within(DEADLINE) {
            Some(code) => code,
            None => panic!("remex did not exit; output: {:?}", self.text()),
        }
    }
}

impl Drop for Console {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

pub(crate) fn count(text: &str, needle: &str) -> usize {
    text.matches(needle).count()
}
