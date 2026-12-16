use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustix::process::Signal;
use tokio::process::{Child, ChildStdin, ChildStdout};

use crate::agent::config::McpServerConfig;
use crate::agent::process::{self, Group};
use crate::agent::redact::{RedactScope, SecretIndex};

#[derive(Debug, Clone)]
pub(crate) struct SpawnRecipe {
    command: String,
    args: Vec<String>,
    env: Vec<(String, String)>,
    cwd: Option<PathBuf>,
    cidfiles: Option<Arc<Mutex<Vec<PathBuf>>>>,
    stderr: StderrTail,
    secrets: Arc<SecretIndex>,
}

const ALWAYS_FORWARDED: [&str; 10] =
    ["PATH", "HOME", "LANG", "LC_ALL", "LOGNAME", "SHELL", "TERM", "TMPDIR", "TZ", "USER"];

impl SpawnRecipe {
    pub(crate) fn from_config_with_env<F>(
        server: &McpServerConfig,
        project_root: &Path,
        get_env: F,
    ) -> Result<(Self, Vec<String>), String>
    where
        F: Fn(&str) -> Option<String>,
    {
        let Some(command) = server.command.as_deref().filter(|c| !c.is_empty()) else {
            return Err("no command is configured".to_string());
        };

        let mut warnings = Vec::new();

        let mut env = Vec::with_capacity(ALWAYS_FORWARDED.len() + server.env.len());
        for name in ALWAYS_FORWARDED {
            if let Some(value) = get_env(name) {
                env.push((name.to_string(), value));
            }
        }
        for name in &server.env {
            match get_env(name) {
                Some(value) => env.push((name.clone(), value)),
                None => warnings.push(format!(
                    "environment variable '{name}' is named in its `env` list but is not set, so \
                     the server starts without it"
                )),
            }
        }

        let named = env.iter().filter(|(name, _)| server.env.contains(name));
        let secrets = SecretIndex::from_labeled_pairs(
            named.map(|(name, value)| (format!("env:{name}"), value.as_str())),
        );

        let cidfiles = super::docker::wants_cidfile(command, &server.args)
            .then(|| Arc::new(Mutex::new(Vec::new())));

        Ok((
            Self {
                command: command.to_string(),
                args: server.args.clone(),
                cwd: server.cwd.as_ref().map(|cwd| project_root.join(cwd)),
                env,
                cidfiles,
                stderr: StderrTail::default(),
                secrets: Arc::new(secrets),
            },
            warnings,
        ))
    }

    pub(crate) fn spawn(&self) -> std::io::Result<(ServerProcess, ServerPipes)> {
        let mut command = tokio::process::Command::new(&self.command);
        command.args(self.args_for_spawn());
        command.env_clear();
        for (name, value) in &self.env {
            command.env(name, value);
        }
        if let Some(cwd) = &self.cwd {
            command.current_dir(cwd);
        }
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        command.process_group(0);

        let mut child = command.spawn()?;
        let leader = child.id().ok_or_else(|| std::io::Error::other("the server ended at once"))?;
        let ledger = process::global_ledger();
        if let Some(ledger) = &ledger {
            ledger.record(leader);
        }
        let group = Group { leader, ledger, live: true };
        let pipes = child.stdout.take().zip(child.stdin.take());
        let stderr = child.stderr.take();
        let server = ServerProcess { child, group };
        let pipes = pipes.ok_or_else(|| std::io::Error::other("the server has no stdio pipes"))?;

        if let Some(stderr) = stderr {
            let label = self.command.clone();
            let tail = self.stderr.clone();
            let secrets = self.secrets.clone();
            let generation = tail.begin();
            tokio::spawn(async move {
                use tokio::io::AsyncBufReadExt;
                let mut reader = tokio::io::BufReader::new(stderr);
                let mut raw = Vec::new();
                while matches!(reader.read_until(b'\n', &mut raw).await, Ok(n) if n > 0) {
                    let line = String::from_utf8_lossy(&raw);
                    let line = line.trim_end_matches(['\n', '\r']);
                    if crate::agent::debug_log::enabled() {
                        let (line, _) = crate::agent::redact::output(
                            line,
                            RedactScope::ValuesAndShapes,
                            &secrets,
                        );
                        crate::dbglog!("mcp", "[{label} stderr] {line}");
                    }
                    tail.append(generation, line);
                    raw.clear();
                }
                tail.close(generation);
            });
        }

        Ok((server, pipes))
    }

    pub(crate) fn stderr_tail(&self) -> Option<String> {
        self.stderr.render()
    }

    pub(crate) async fn settled_stderr_tail(&self) -> Option<String> {
        self.stderr.settle(STDERR_SETTLE).await;
        self.stderr.render()
    }

    fn args_for_spawn(&self) -> Vec<String> {
        let Some(cidfiles) = &self.cidfiles else {
            return self.args.clone();
        };
        let cidfile = super::docker::fresh_cidfile_path();
        let args = super::docker::inject(&self.args, &cidfile);
        cidfiles.lock().expect("no panic holds this lock").push(cidfile);
        args
    }

    pub(crate) async fn cleanup_containers(&self) {
        let Some(cidfiles) = &self.cidfiles else {
            return;
        };
        let pending = std::mem::take(&mut *cidfiles.lock().expect("no panic holds this lock"));
        for cidfile in pending {
            super::docker::remove_container(&cidfile).await;
        }
    }
}

pub(crate) type ServerPipes = (ChildStdout, ChildStdin);

#[derive(Debug)]
pub(crate) struct ServerProcess {
    child: Child,
    group: Group,
}

impl ServerProcess {
    pub(crate) async fn stop(mut self, grace: Duration) {
        let _ = tokio::time::timeout(grace, self.child.wait()).await;
        process::signal_group(self.group.leader, Signal::KILL);
        let _ = self.child.wait().await;
        self.group.settle();
    }
}

const STDERR_TAIL_BYTES: usize = 4096;

const STDERR_SETTLE: Duration = Duration::from_millis(250);

#[derive(Debug, Default)]
struct TailState {
    generation: u64,
    text: String,
    closed: bool,
}

#[derive(Debug, Clone, Default)]
struct StderrTail(Arc<(Mutex<TailState>, tokio::sync::Notify)>);

impl StderrTail {
    fn state(&self) -> std::sync::MutexGuard<'_, TailState> {
        self.0 .0.lock().expect("no panic holds this lock")
    }

    fn begin(&self) -> u64 {
        let mut state = self.state();
        state.generation += 1;
        state.text.clear();
        state.closed = false;
        state.generation
    }

    fn append(&self, generation: u64, line: &str) {
        let mut state = self.state();
        if state.generation != generation {
            return;
        }
        state.text.push_str(line);
        state.text.push('\n');
        if state.text.len() > STDERR_TAIL_BYTES {
            state.text = tail_on_line_boundary(&state.text, STDERR_TAIL_BYTES).to_string();
        }
    }

    fn close(&self, generation: u64) {
        let mut state = self.state();
        if state.generation == generation {
            state.closed = true;
            drop(state);
            self.0 .1.notify_waiters();
        }
    }

    async fn settle(&self, within: Duration) {
        let notified = self.0 .1.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.state().closed {
            return;
        }
        let _ = tokio::time::timeout(within, notified).await;
    }

    fn render(&self) -> Option<String> {
        render_stderr(&self.state().text)
    }
}

fn render_stderr(raw: &str) -> Option<String> {
    let cleaned = crate::agent::redact::redact_text(&strip_terminal_escapes(raw));
    let tail = tail_on_line_boundary(cleaned.trim_end(), STDERR_TAIL_BYTES).trim();
    (!tail.is_empty()).then(|| tail.to_string())
}

fn strip_terminal_escapes(text: &str) -> String {
    crate::agent::tools::plain(text)
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect()
}

fn tail_on_line_boundary(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let search_from = text.len() - max - 1;
    match text.as_bytes()[search_from..].iter().position(|&b| b == b'\n') {
        Some(offset) => &text[search_from + offset + 1..],
        None => "",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recipe(command: &str, args: &[&str]) -> SpawnRecipe {
        let config = McpServerConfig {
            command: Some(command.to_string()),
            args: args.iter().map(|a| a.to_string()).collect(),
            ..McpServerConfig::default()
        };
        let (recipe, warnings) =
            SpawnRecipe::from_config_with_env(&config, Path::new("."), |_| None)
                .expect("a recipe with a command");
        assert!(warnings.is_empty(), "{warnings:?}");
        recipe
    }

    #[test]
    fn a_server_gets_the_basic_environment_its_named_variables_and_nothing_unset() {
        let config = McpServerConfig {
            command: Some("npx".to_string()),
            env: vec!["API_TOKEN".to_string()],
            ..McpServerConfig::default()
        };
        let all_but_tz = |name: &str| (name != "TZ").then(|| format!("{name}-value"));
        let (recipe, warnings) =
            SpawnRecipe::from_config_with_env(&config, Path::new("."), all_but_tz)
                .expect("a recipe with a command");
        assert!(warnings.is_empty(), "{warnings:?}");
        let names: Vec<&str> = recipe.env.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            names.join(" "),
            "PATH HOME LANG LC_ALL LOGNAME SHELL TERM TMPDIR USER API_TOKEN"
        );
        assert!(recipe.env.iter().all(|(name, value)| *value == format!("{name}-value")));
    }

    #[test]
    fn a_docker_run_server_gets_a_fresh_cidfile_per_spawn() {
        let recipe = recipe("docker", &["run", "-i", "--rm", "img"]);
        let first = recipe.args_for_spawn();
        let second = recipe.args_for_spawn();
        assert_eq!(first[0], "run");
        assert_eq!(first[1], "--cidfile");
        assert_ne!(first[2], second[2], "each spawn needs its own cidfile path");
        assert_eq!(
            recipe.cidfiles.as_ref().expect("a docker recipe").lock().expect("lock").len(),
            2
        );
    }

    #[test]
    fn a_non_docker_server_carries_no_cidfile_machinery() {
        let recipe = recipe("npx", &["-y", "server"]);
        assert!(recipe.cidfiles.is_none());
        assert_eq!(recipe.args_for_spawn(), recipe.args);
    }

    #[test]
    fn the_stderr_tail_keeps_only_whole_lines_that_fit_the_budget() {
        let cases: &[(&str, usize, &str)] = &[
            ("short\n", 64, "short\n"),
            ("first line\nsecond\nthird\n", 13, "second\nthird\n"),
            ("first line\nsecond\nthird\n", 14, "second\nthird\n"),
            ("aaaa\nbbbb\n", 5, "bbbb\n"),
            ("aaaa\nbbbb\n", 4, ""),
            ("one enormous line without a break", 8, ""),
            ("ééé\nok\n", 4, "ok\n"),
        ];
        for (text, max, want) in cases {
            assert_eq!(tail_on_line_boundary(text, *max), *want, "{text:?} within {max}");
        }
    }

    #[test]
    fn rendered_stderr_drops_terminal_escapes_and_is_absent_when_blank() {
        assert_eq!(
            render_stderr("\x1b[31merror:\x1b[0m boom\r\n\x1b]0;title\x07done\n").as_deref(),
            Some("error: boom\ndone")
        );
        assert_eq!(render_stderr(" \n\x1b[0m\n"), None);
    }

    #[test]
    fn a_stale_spawn_cannot_write_into_the_tail_of_a_newer_one() {
        let tail = StderrTail::default();
        let old = tail.begin();
        let new = tail.begin();
        tail.append(old, "from the first attempt");
        tail.append(new, "from the second attempt");
        assert_eq!(tail.render().as_deref(), Some("from the second attempt"));
    }

    #[test]
    fn the_stderr_tail_stays_within_its_byte_budget_while_draining() {
        let tail = StderrTail::default();
        let generation = tail.begin();
        for n in 0..1000 {
            tail.append(generation, &format!("line {n}"));
        }
        let text = tail.render().expect("some tail");
        assert!(text.len() <= STDERR_TAIL_BYTES, "{}", text.len());
        assert!(text.starts_with("line "), "{text}");
        assert!(text.ends_with("line 999"), "{text}");
    }
}
