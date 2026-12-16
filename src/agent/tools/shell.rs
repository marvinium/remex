use std::collections::VecDeque;
use std::os::unix::process::ExitStatusExt;
use std::process::ExitStatus;
use std::sync::LazyLock;
use std::time::Duration;

use async_trait::async_trait;
use rustix::process::Signal;
use serde::Deserialize;

use crate::agent::error::ToolError;
use crate::agent::redact::SecretSpans;
use crate::agent::tool::{Tool, ToolContext, ToolOutput};
use crate::agent::tools::process::{Ended, Running};
use crate::agent::tools::truncate::{end_clear_of, start_clear_of};
use crate::agent::tools::{
    arguments, files, first_chars, schema, MAX_BYTES, MAX_LINES, MAX_LINE_CHARS,
};

pub const SHELL_TOOL_NAME: &str = "shell";

const STOP_PAST_BYTES: usize = 10 * 1024 * 1024;
const SHORTEST_TIMEOUT: Duration = Duration::from_secs(1);
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const ESC: char = '\x1b';
const BEL: char = '\x07';

const LEFT_HOLDING_OUTPUT: &str = "[processes it left holding its output were killed; a \
                                   background job must redirect its output, as in \
                                   `cmd > log 2>&1 &`, to keep running]";

const PRINTED_NOTHING: &str = ". It printed nothing: a program whose output is not a terminal may \
                               hold it back (`python3 -u` or `stdbuf -oL` print as they go), or \
                               it needs a larger timeout_secs";

const UNSENT_SIGNALS: [(Signal, &str, &str); 12] = [
    (Signal::HUP, "SIGHUP", "its terminal or session went away"),
    (Signal::INT, "SIGINT", "something on this machine interrupted it"),
    (Signal::QUIT, "SIGQUIT", "something on this machine told it to quit"),
    (Signal::ILL, "SIGILL", "it crashed"),
    (Signal::TRAP, "SIGTRAP", "it crashed, or a debugger stopped it"),
    (Signal::ABORT, "SIGABRT", "it aborted itself, as a failed assertion does"),
    (Signal::BUS, "SIGBUS", "it crashed"),
    (Signal::FPE, "SIGFPE", "it crashed on an arithmetic error"),
    (
        Signal::KILL,
        "SIGKILL",
        "something on this machine killed it, such as the out-of-memory killer or a `kill`",
    ),
    (Signal::SEGV, "SIGSEGV", "it crashed"),
    (Signal::PIPE, "SIGPIPE", "it wrote to a pipe nothing read any more"),
    (Signal::TERM, "SIGTERM", "something on this machine told it to stop"),
];

static DESCRIPTION: LazyLock<String> = LazyLock::new(|| {
    format!(
        "Run a command with `sh -c` in the working directory or cwd and wait until it ends, {} \
         minutes at most unless timeout_secs sets another limit. Returns stdout and stderr \
         interleaved, then how it ended; past {} lines or {} KB the middle is cut. Each \
         call is a fresh `sh` with empty stdin. Never run what does not end, such as a server, \
         in the foreground. Do not assume a git repository. Install nothing outside the \
         working directory, such as a global or user-level package, and remove temporary files \
         you create outside it before you finish. Do not chain fallbacks with `||` or `&&`: the \
         output does not show which branch ran. Run the check, read the result, then decide.",
        DEFAULT_TIMEOUT.as_secs() / 60,
        MAX_LINES,
        MAX_BYTES / 1024
    )
});

#[derive(Deserialize)]
struct ShellArgs {
    command: String,
    timeout_secs: Option<u64>,
    cwd: Option<String>,
}

pub struct ShellTool;

#[async_trait]
impl Tool for ShellTool {
    fn name(&self) -> &str {
        SHELL_TOOL_NAME
    }

    fn description(&self) -> &str {
        &DESCRIPTION
    }

    fn parameters(&self) -> serde_json::Value {
        schema::SHELL.clone()
    }

    fn read_only(&self) -> bool {
        false
    }

    async fn execute(
        &self,
        args: serde_json::Value,
        ctx: &ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        shell(arguments(args)?, ctx, DEFAULT_TIMEOUT).await
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Limit {
    Default(Duration),
    Set(Duration),
}

impl Limit {
    fn of(timeout_secs: Option<u64>, default: Duration) -> Self {
        match timeout_secs {
            Some(secs) => Limit::Set(Duration::from_secs(secs).max(SHORTEST_TIMEOUT)),
            None => Limit::Default(default),
        }
    }

    fn duration(self) -> Duration {
        match self {
            Limit::Default(duration) | Limit::Set(duration) => duration,
        }
    }
}

async fn shell(
    args: ShellArgs,
    ctx: &ToolContext,
    default: Duration,
) -> Result<ToolOutput, ToolError> {
    let cwd = match &args.cwd {
        Some(dir) => files::resolve(ctx.root(), dir),
        None => ctx.root().to_path_buf(),
    };
    let limit = Limit::of(args.timeout_secs, default);
    let mut produced = Produced::default();
    produced.kept.secrets = ctx.secret_spans(SHELL_TOOL_NAME);
    let mut running = Running::spawn(&args.command, &cwd).map_err(|err| {
        ToolError::Execution(format!("could not run sh in {}: {err}", cwd.display()))
    })?;
    let mut received = 0;
    let ended = running
        .run(Some(limit.duration()), |piece| {
            received += piece.len();
            produced.take(piece);
            received <= STOP_PAST_BYTES
        })
        .await
        .map_err(|err| ToolError::Execution(format!("waiting for the command failed: {err}")))?;
    produced.settle();
    let silent = received == 0;
    let mut output = produced.kept.text();
    output.push_str(&status_line(ended, limit, silent));
    Ok(ToolOutput::text(output))
}

fn status_line(ended: Ended, limit: Limit, silent: bool) -> String {
    match ended {
        Ended::Exited(status) => exit_line(status),
        Ended::ExitedLeavingOutputHeld(status) => {
            format!("{}\n{LEFT_HOLDING_OUTPUT}", exit_line(status))
        }
        Ended::TimedOut => {
            let secs = limit.duration().as_secs();
            let (at, otherwise) = match limit {
                Limit::Default(_) => (", the default limit,", "; set timeout_secs to allow longer"),
                Limit::Set(_) => ("", ""),
            };
            let hint = if silent { PRINTED_NOTHING } else { otherwise };
            format!("[timed out after {secs}s{at} and stopped{hint}]")
        }
        Ended::Halted => {
            format!("[stopped after printing more than {} MB]", STOP_PAST_BYTES / 1024 / 1024)
        }
    }
}

fn exit_line(status: ExitStatus) -> String {
    if let Some(code) = status.code() {
        return format!("[exit code {code}]");
    }
    let Some(number) = status.signal() else { return "[killed by a signal]".to_string() };
    let (name, why) = UNSENT_SIGNALS
        .iter()
        .find(|(signal, _, _)| signal.as_raw() == number)
        .map_or(("a signal", "something on this machine sent it"), |&(_, name, why)| (name, why));
    format!(
        "[killed by {name} (signal {number}), which this tool did not send: {why}. When the last \
         program `sh` ran was a client of another machine, such as a remote shell, the command \
         there may still be running or may have finished; check there before running it again]"
    )
}

pub(crate) fn plain(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != ESC {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('[') => {
                chars.by_ref().find(|c| ('@'..='~').contains(c));
            }
            Some(']' | 'P' | 'X' | '^' | '_') => {
                while let Some(c) = chars.next() {
                    let ends = c == BEL || (c == ESC && chars.next_if_eq(&'\\').is_some());
                    if ends {
                        break;
                    }
                }
            }
            Some(' '..='/') => {
                chars.by_ref().find(|c| !(' '..='/').contains(c));
            }
            _ => {}
        }
    }
    out
}

fn shown(raw: &str) -> String {
    let plain = plain(raw);
    let mut line = plain.rsplit('\r').find(|segment| !segment.is_empty()).unwrap_or("").to_string();
    line.push('\n');
    line
}

fn clipped(line: String, secrets: &SecretSpans) -> String {
    let body = line.strip_suffix('\n').unwrap_or(&line);
    if first_chars(body, MAX_LINE_CHARS).is_none() {
        return line;
    }
    let keep = MAX_LINE_CHARS / 2;
    let chars = body.chars().count();
    let spans = secrets.find(body);
    let head_end = end_clear_of(&spans, first_chars(body, keep).map_or(body.len(), str::len));
    let tail_start = body.char_indices().nth(chars - keep).map_or(body.len(), |(at, _)| at);
    let tail_start = start_clear_of(&spans, tail_start);
    let cut = body[head_end..tail_start].chars().count();
    format!("{}[{cut} characters cut here]{}\n", &body[..head_end], &body[tail_start..])
}

#[derive(Default)]
struct Lines {
    lines: VecDeque<String>,
    bytes: usize,
    dropped: usize,
}

impl Lines {
    fn push(&mut self, line: String) {
        self.bytes += line.len();
        self.lines.push_back(line);
    }

    fn keep_last(&mut self, lines: usize, bytes: usize) {
        while self.lines.len() > lines || self.bytes > bytes {
            let Some(line) = self.lines.pop_front() else { break };
            self.bytes -= line.len();
            self.dropped += 1;
        }
    }

    fn joined(&self) -> String {
        self.lines.iter().map(String::as_str).collect()
    }
}

#[derive(Default)]
struct Kept {
    head: Vec<String>,
    head_bytes: usize,
    tail: Lines,
    cutting: bool,
    secrets: SecretSpans,
}

impl Kept {
    fn push(&mut self, line: String) {
        if self.cutting {
            self.tail.push(clipped(line, &self.secrets));
        } else {
            self.tail.push(line);
            if self.tail.lines.len() <= MAX_LINES && self.tail.bytes <= MAX_BYTES {
                return;
            }
            self.start_cutting();
        }
        self.tail.keep_last(MAX_LINES - self.head.len(), MAX_BYTES - self.head_bytes);
    }

    fn start_cutting(&mut self) {
        self.cutting = true;
        let mut rest = Lines::default();
        let lines = std::mem::take(&mut self.tail.lines);
        for line in lines.into_iter().map(|line| clipped(line, &self.secrets)) {
            let fits =
                self.head.len() < MAX_LINES / 2 && self.head_bytes + line.len() <= MAX_BYTES / 2;
            if rest.lines.is_empty() && fits {
                self.head_bytes += line.len();
                self.head.push(line);
            } else {
                rest.push(line);
            }
        }
        self.tail = rest;
    }

    fn text(&self) -> String {
        let mut text = self.head.concat();
        let cut = self.tail.dropped;
        if cut > 0 {
            let first = self.head.len() + 1;
            let last = self.head.len() + cut;
            let total = last + self.tail.lines.len();
            text.push_str(&format!("[{cut} lines cut here: lines {first}-{last} of {total}]\n"));
        }
        text.push_str(&self.tail.joined());
        text
    }
}

#[derive(Default)]
struct Produced {
    kept: Kept,
    recent: Lines,
    line: String,
    settled: bool,
}

impl Produced {
    fn take(&mut self, piece: &str) {
        let mut rest = piece;
        while let Some(newline) = rest.find('\n') {
            self.line.push_str(&rest[..newline]);
            self.end_line();
            rest = &rest[newline + 1..];
        }
        self.line.push_str(rest);
    }

    fn end_line(&mut self) {
        let line = shown(&std::mem::take(&mut self.line));
        self.recent.push(clipped(line.clone(), &self.kept.secrets));
        self.recent.keep_last(MAX_LINES, MAX_BYTES);
        self.kept.push(line);
    }

    fn settle(&mut self) {
        if shown(&self.line) == "\n" {
            self.line.clear();
        } else {
            self.end_line();
        }
        self.settled = true;
    }

    fn so_far(&self) -> String {
        let mut text = match self.recent.dropped {
            0 => self.recent.joined(),
            n => format!("[{n} earlier lines left out]\n{}", self.recent.joined()),
        };
        let current = shown(&self.line);
        if current != "\n" {
            text.push_str(&clipped(current, &self.kept.secrets));
        }
        text
    }
}

impl Drop for Produced {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        let text = self.so_far();
        if !text.trim().is_empty() {
            crate::agent::partial::report_partial(text);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::tools::files::temp_ctx;
    use serde_json::json;

    async fn run(ctx: &ToolContext, args: serde_json::Value) -> String {
        ShellTool.execute(args, ctx).await.unwrap().content
    }

    #[test]
    fn the_tool_is_named_shell_and_sends_its_schema_literal() {
        assert_eq!(ShellTool.name(), "shell");
        let properties = ShellTool.parameters()["properties"].as_object().unwrap().clone();
        let names: Vec<&str> = properties.keys().map(String::as_str).collect();
        assert_eq!(names, ["command", "timeout_secs", "cwd"]);
        assert_eq!(ShellTool.parameters()["required"], json!(["command"]));
    }

    #[test]
    fn the_description_installs_nothing_outside_the_working_directory_and_chains_no_fallbacks() {
        for phrase in [
            "Install nothing outside the working directory",
            "remove temporary files you create outside it before you finish",
            "Do not chain fallbacks with `||` or `&&`",
            "the output does not show which branch ran",
        ] {
            assert!(ShellTool.description().contains(phrase), "the description lost `{phrase}`");
        }
    }

    #[tokio::test]
    async fn a_command_returns_its_output_and_its_exit_code() {
        let (_dir, ctx) = temp_ctx();
        let out = run(&ctx, json!({"command": "echo hello"})).await;
        assert_eq!(out, "hello\n[exit code 0]");
    }

    #[tokio::test]
    async fn a_nonzero_exit_is_reported_as_the_commands_exit_code_not_a_tool_error() {
        let (_dir, ctx) = temp_ctx();
        let out = run(&ctx, json!({"command": "echo nope >&2; exit 3"})).await;
        assert_eq!(out, "nope\n[exit code 3]");
    }

    #[tokio::test]
    async fn a_last_line_without_a_newline_gets_one_before_the_status_line() {
        let (_dir, ctx) = temp_ctx();
        let out = run(&ctx, json!({"command": "printf done"})).await;
        assert_eq!(out, "done\n[exit code 0]");
    }

    #[tokio::test]
    async fn a_command_runs_in_the_project_root_or_in_the_cwd_it_names() {
        let (dir, ctx) = temp_ctx();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        let root = run(&ctx, json!({"command": "pwd -P"})).await;
        assert!(root.starts_with(&format!("{}\n", ctx.root().display())), "{root}");
        let sub = run(&ctx, json!({"command": "pwd -P", "cwd": "sub"})).await;
        assert!(sub.starts_with(&format!("{}\n", ctx.root().join("sub").display())), "{sub}");
    }

    #[tokio::test]
    async fn a_cwd_under_the_home_directory_may_start_with_a_tilde_as_the_file_tools_accept() {
        let (_dir, ctx) = temp_ctx();
        let home = crate::agent::config::home_dir().unwrap().canonicalize().unwrap();
        let out = run(&ctx, json!({"command": "pwd -P", "cwd": "~"})).await;
        assert_eq!(out, format!("{}\n[exit code 0]", home.display()));
    }

    #[tokio::test]
    async fn a_cwd_that_does_not_exist_is_a_tool_error() {
        let (_dir, ctx) = temp_ctx();
        let err =
            ShellTool.execute(json!({"command": "pwd", "cwd": "missing"}), &ctx).await.unwrap_err();
        assert!(matches!(err, ToolError::Execution(_)), "{err}");
    }

    #[tokio::test]
    async fn timeout_secs_stops_a_command_that_hangs() {
        let (_dir, ctx) = temp_ctx();
        let started = std::time::Instant::now();
        let out = run(&ctx, json!({"command": "echo begun; sleep 30", "timeout_secs": 1})).await;
        assert!(started.elapsed() < std::time::Duration::from_secs(10), "{out}");
        assert!(out.starts_with("begun\n[timed out after 1s and stopped"), "{out}");
        assert!(!out.contains("printed nothing"), "{out}");
    }

    #[tokio::test]
    async fn a_timeout_too_large_for_a_deadline_lets_a_short_command_run_normally() {
        let (_dir, ctx) = temp_ctx();
        let out = run(&ctx, json!({"command": "echo hello", "timeout_secs": u64::MAX})).await;
        assert_eq!(out, "hello\n[exit code 0]", "an unrepresentable deadline is no deadline");
    }

    #[tokio::test]
    async fn a_zero_timeout_waits_one_second_and_a_silent_command_is_told_why_it_may_be_silent() {
        let (_dir, ctx) = temp_ctx();
        let out = run(&ctx, json!({"command": "sleep 30", "timeout_secs": 0})).await;
        assert!(out.starts_with("[timed out after 1s and stopped. It printed nothing"), "{out}");
        assert!(out.ends_with("timeout_secs]"), "{out}");
    }

    async fn run_with_default(ctx: &ToolContext, args: serde_json::Value, default: u64) -> String {
        let args: ShellArgs = arguments(args).unwrap();
        shell(args, ctx, Duration::from_secs(default)).await.unwrap().content
    }

    #[test]
    fn a_call_without_timeout_secs_gets_the_default_limit_and_an_explicit_one_is_honoured() {
        let default = Duration::from_secs(600);
        let cases = [
            (None, Limit::Default(default)),
            (Some(0), Limit::Set(SHORTEST_TIMEOUT)),
            (Some(5), Limit::Set(Duration::from_secs(5))),
            (Some(3600), Limit::Set(Duration::from_secs(3600))),
        ];
        for (timeout_secs, want) in cases {
            assert_eq!(Limit::of(timeout_secs, default), want, "{timeout_secs:?}");
        }
        assert_eq!(DEFAULT_TIMEOUT, Duration::from_secs(10 * 60));
    }

    #[test]
    fn the_description_states_the_default_limit_in_minutes() {
        assert!(ShellTool.description().contains("10 minutes at most"), "{}", *DESCRIPTION);
        assert!(!ShellTool.description().contains("however long"), "{}", *DESCRIPTION);
    }

    #[tokio::test]
    async fn a_command_that_outlives_the_default_limit_is_stopped_with_a_hint_to_allow_longer() {
        let (_dir, ctx) = temp_ctx();
        let started = std::time::Instant::now();
        let out = run_with_default(&ctx, json!({"command": "echo begun; sleep 30"}), 1).await;
        assert!(started.elapsed() < Duration::from_secs(10), "{out}");
        assert_eq!(
            out,
            "begun\n[timed out after 1s, the default limit, and stopped; set timeout_secs to allow \
             longer]"
        );
    }

    #[tokio::test]
    async fn a_silent_command_stopped_at_the_default_limit_is_told_why_it_may_be_silent() {
        let (_dir, ctx) = temp_ctx();
        let out = run_with_default(&ctx, json!({"command": "sleep 30"}), 1).await;
        let opening = "[timed out after 1s, the default limit, and stopped. It printed nothing";
        assert!(out.starts_with(opening), "{out}");
        assert!(out.ends_with("timeout_secs]"), "{out}");
    }

    #[tokio::test]
    async fn an_explicit_timeout_longer_than_the_default_is_not_cut_at_the_default() {
        let (_dir, ctx) = temp_ctx();
        let args = json!({"command": "sleep 2; echo done", "timeout_secs": 30});
        assert_eq!(run_with_default(&ctx, args, 1).await, "done\n[exit code 0]");
    }

    #[tokio::test]
    async fn an_explicit_timeout_shorter_than_the_default_keeps_its_status_line() {
        let (_dir, ctx) = temp_ctx();
        let args = json!({"command": "echo begun; sleep 30", "timeout_secs": 1});
        let out = run_with_default(&ctx, args, 60).await;
        assert_eq!(out, "begun\n[timed out after 1s and stopped]");
    }

    #[tokio::test]
    async fn a_command_that_ends_within_the_default_limit_is_unchanged() {
        let (_dir, ctx) = temp_ctx();
        let out = run_with_default(&ctx, json!({"command": "echo hello"}), 5).await;
        assert_eq!(out, "hello\n[exit code 0]");
    }

    #[tokio::test]
    async fn a_command_killed_by_a_signal_this_tool_did_not_send_names_the_signal() {
        let (_dir, ctx) = temp_ctx();
        let out = run(&ctx, json!({"command": "echo going; kill -9 $$"})).await;
        assert!(
            out.starts_with("going\n[killed by SIGKILL (signal 9), which this tool did not send: "),
            "{out}"
        );
        assert!(out.ends_with(']'), "{out}");
    }

    #[tokio::test]
    async fn a_command_printing_past_ten_megabytes_is_stopped() {
        let (_dir, ctx) = temp_ctx();
        let out = run(&ctx, json!({"command": "yes"})).await;
        assert!(out.ends_with("\n[stopped after printing more than 10 MB]"), "{}", out.len());
        assert!(out.len() <= MAX_BYTES + 200, "{}", out.len());
    }

    #[tokio::test]
    async fn a_long_output_keeps_its_first_and_last_halves_and_says_which_lines_were_cut() {
        let (_dir, ctx) = temp_ctx();
        let out = run(&ctx, json!({"command": "seq 1 5000"})).await;
        let head: String = (1..=1000).map(|n| format!("{n}\n")).collect();
        let tail: String = (4001..=5000).map(|n| format!("{n}\n")).collect();
        let marker = "[3000 lines cut here: lines 1001-4000 of 5000]\n";
        assert_eq!(out, format!("{head}{marker}{tail}[exit code 0]"));
    }

    #[test]
    fn a_long_output_stays_within_the_byte_limit_and_marks_lines_it_shortened() {
        let mut kept = Kept::default();
        let long = format!("{}\n", "x".repeat(MAX_LINE_CHARS + 10));
        for _ in 0..100 {
            kept.push(long.clone());
        }
        let text = kept.text();
        assert!(text.len() <= MAX_BYTES + 100, "{}", text.len());
        let half = "x".repeat(MAX_LINE_CHARS / 2);
        let shortened = format!("{half}[10 characters cut here]{half}\n");
        assert!(text.starts_with(&shortened), "{}", &text[..100]);
        assert!(text.ends_with(&shortened), "{}", &text[text.len() - 100..]);
        assert!(text.contains(" lines cut here: lines "), "the cut is marked");
    }

    #[test]
    fn an_output_within_the_limits_is_kept_whole() {
        let mut kept = Kept::default();
        let long = format!("{}\n", "y".repeat(MAX_LINE_CHARS + 10));
        let lines = [long.clone(), "short\n".to_string(), long];
        for line in &lines {
            kept.push(line.clone());
        }
        assert_eq!(kept.text(), lines.concat());
    }

    #[test]
    fn terminal_escape_sequences_are_dropped_and_the_text_between_them_stays() {
        let cases = [
            ("plain\n", "plain\n"),
            ("\x1b[31mred\x1b[0m\n", "red\n"),
            ("\x1b[1;32mbold green\x1b[m\n", "bold green\n"),
            ("\x1b]8;;https://x.test\x1b\\link\x1b]8;;\x1b\\\n", "link\n"),
            ("\x1b]0;title\x07after\n", "after\n"),
            ("\x1b(Bcharset\n", "charset\n"),
            ("\x1b=keypad\n", "keypad\n"),
            ("\x1b[2K\x1b[1G", ""),
        ];
        for (raw, expected) in cases {
            assert_eq!(plain(raw), expected, "{raw:?}");
        }
    }

    #[tokio::test]
    async fn a_commands_colours_do_not_reach_its_output() {
        let (_dir, ctx) = temp_ctx();
        let out = run(&ctx, json!({"command": r"printf '\033[31mred\033[0m\n'"})).await;
        assert_eq!(out, "red\n[exit code 0]");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dropping_a_running_call_reports_what_it_printed_and_kills_its_process_group() {
        fn alive(pid: i32) -> bool {
            rustix::process::test_kill_process(rustix::process::Pid::from_raw(pid).unwrap()).is_ok()
        }
        let (dir, ctx) = temp_ctx();
        let pidfile = dir.path().join("child.pid");
        let command =
            format!("sleep 30 & echo $! > {}; echo compiled-42-of-99; wait", pidfile.display());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let call = crate::agent::partial::scope(tx, async move {
            ShellTool.execute(json!({"command": command}), &ctx).await
        });
        let mut call = Box::pin(call);
        let mut grandchild = None;
        for _ in 0..400 {
            assert!(futures::poll!(&mut call).is_pending(), "the command must still be running");
            let printed = std::fs::read_to_string(&pidfile).ok();
            if let Some(pid) = printed.and_then(|s| s.trim().parse::<i32>().ok()) {
                grandchild = Some(pid);
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        let grandchild = grandchild.expect("the shell recorded its background child");
        assert!(futures::poll!(&mut call).is_pending(), "the command must still be running");
        drop(call);

        let partial = rx.try_recv().expect("the dropped call reports what it had printed");
        assert_eq!(partial, "compiled-42-of-99\n");
        let mut dead = false;
        for _ in 0..100 {
            if !alive(grandchild) {
                dead = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(dead, "the background child {grandchild} dies with the process group");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn interrupting_a_later_call_leaves_an_earlier_background_job_running() {
        let alive = |pid: i32| {
            rustix::process::test_kill_process(rustix::process::Pid::from_raw(pid).unwrap()).is_ok()
        };
        let (dir, ctx) = temp_ctx();
        let pidfile = dir.path().join("bg.pid");
        let start = format!("sleep 300 > /dev/null 2>&1 & echo $! > {}", pidfile.display());
        assert_eq!(run(&ctx, json!({"command": start})).await, "[exit code 0]");
        let job: i32 = std::fs::read_to_string(&pidfile).unwrap().trim().parse().unwrap();

        let mut call = Box::pin(ShellTool.execute(json!({"command": "sleep 30"}), &ctx));
        for _ in 0..4 {
            assert!(futures::poll!(&mut call).is_pending(), "the later call is still running");
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        drop(call);
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;

        let survived = alive(job);
        let _ = rustix::process::kill_process(
            rustix::process::Pid::from_raw(job).unwrap(),
            rustix::process::Signal::KILL,
        );
        assert!(survived, "the earlier background job {job} died with the interrupt");
    }

    #[tokio::test]
    async fn a_call_that_ends_reports_no_partial() {
        let (_dir, ctx) = temp_ctx();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        crate::agent::partial::scope(tx, async move {
            ShellTool.execute(json!({"command": "echo done"}), &ctx).await.unwrap()
        })
        .await;
        assert!(rx.try_recv().is_err(), "only an interrupted call hands back a partial");
    }

    #[tokio::test]
    async fn a_carriage_return_keeps_only_the_text_after_it_as_a_terminal_shows_it() {
        let (_dir, ctx) = temp_ctx();
        let cases = [
            (r"printf 'syncing 1\rsyncing 2\rdone 42\n'", "done 42\n"),
            (r"printf 'a\r\nb\r\n'", "a\nb\n"),
            (r"printf 'first\rlast\r'", "last\n"),
            (r"printf 'kept\r\r\nnext\n'", "kept\nnext\n"),
        ];
        for (command, shown) in cases {
            let out = run(&ctx, json!({"command": command})).await;
            assert_eq!(out, format!("{shown}[exit code 0]"), "{command}");
        }
    }

    #[test]
    fn a_line_shows_its_last_nonempty_segment_after_a_carriage_return() {
        let cases = [
            ("plain", "plain\n"),
            ("", "\n"),
            ("\r", "\n"),
            ("a\rb", "b\n"),
            ("a\rb\r", "b\n"),
            ("a\r\r", "a\n"),
            ("\x1b[2Kdone\r", "done\n"),
            ("é 1\ré 2", "é 2\n"),
        ];
        for (raw, expected) in cases {
            assert_eq!(shown(raw), expected, "{raw:?}");
        }
    }

    #[test]
    fn a_clipped_line_keeps_whole_characters_from_both_ends_and_counts_the_ones_cut() {
        let keep = MAX_LINE_CHARS / 2;
        let fits = format!("{}\n", "é".repeat(MAX_LINE_CHARS));
        let long = format!("{}{}{}\n", "é".repeat(keep), "ü".repeat(7), "ø".repeat(keep));
        let cases = [
            ("short\n".to_string(), "short\n".to_string()),
            (fits.clone(), fits),
            (long, format!("{}[7 characters cut here]{}\n", "é".repeat(keep), "ø".repeat(keep))),
        ];
        for (line, expected) in cases {
            assert_eq!(
                clipped(line.clone(), &SecretSpans::default()),
                expected,
                "{} chars",
                line.chars().count()
            );
        }
    }

    #[test]
    fn a_clipped_line_drops_a_secret_its_cut_would_split_and_counts_it_as_cut() {
        let secret = "aB3dE5fG7hJ9kL1mN3pQ5rS7tU9vW1xY";
        let token = "ghp_016C7e42F292c6912E7710c838347Ae178B4a";
        let index = crate::agent::redact::SecretIndex::from_labeled_pairs([("env:T", secret)]);
        let secrets = SecretSpans::new(
            std::sync::Arc::new(index),
            crate::agent::redact::RedactScope::ValuesAndShapes,
        );
        let x = |n: usize| "x".repeat(n);
        let cases = [
            (format!("{}{secret}{}", x(986), x(3000)), x(986), 2032, x(1000)),
            (format!("{}{secret}{}", x(3000), x(991)), x(1000), 2032, x(991)),
            (format!("{} {token} {}", x(985), x(3000)), format!("{} ", x(985)), 2042, x(1000)),
            (format!("{} {token} {}", x(3000), x(990)), x(1000), 2042, format!(" {}", x(990))),
        ];
        for (line, head, cut, tail) in cases {
            let expected = format!("{head}[{cut} characters cut here]{tail}\n");
            assert_eq!(clipped(format!("{line}\n"), &secrets), expected);
        }
    }

    #[tokio::test]
    async fn a_progress_counter_of_megabytes_collapses_to_its_final_line() {
        let (_dir, ctx) = temp_ctx();
        let command = r#"awk 'BEGIN { for (i = 0; i < 200000; i++) printf "\rsyncing %d", i; printf "\rmanifest M-42\n" }'"#;
        let out = run(&ctx, json!({"command": command})).await;
        assert_eq!(out, "manifest M-42\n[exit code 0]");
    }

    #[tokio::test]
    async fn one_enormous_line_keeps_its_head_and_tail_and_counts_the_characters_cut() {
        let (_dir, ctx) = temp_ctx();
        let command = r#"awk 'BEGIN { printf "HEAD"; for (i = 0; i < 300000; i++) printf "x"; printf "TAIL" }'"#;
        let out = run(&ctx, json!({"command": command})).await;
        let keep = MAX_LINE_CHARS / 2;
        let head = format!("HEAD{}", "x".repeat(keep - 4));
        let tail = format!("{}TAIL", "x".repeat(keep - 4));
        let cut = 300_008 - 2 * keep;
        assert_eq!(out, format!("{head}[{cut} characters cut here]{tail}\n[exit code 0]"));
    }

    #[tokio::test]
    async fn an_enormous_last_line_survives_and_the_marker_counts_real_lines() {
        let (_dir, ctx) = temp_ctx();
        let command = r#"seq 1 5000; awk 'BEGIN { for (i = 0; i < 300000; i++) printf "y"; printf "END\n" }'"#;
        let out = run(&ctx, json!({"command": command})).await;
        assert!(out.ends_with("yyyEND\n[exit code 0]"), "{}", &out[out.len() - 100..]);
        assert!(out.contains(" lines cut here: lines 1001-"), "{}", out.len());
        assert!(out.contains(" of 5001]\n"), "{}", out.len());
        assert!(out.len() <= MAX_BYTES + 200, "{}", out.len());
    }

    #[tokio::test]
    async fn a_background_job_left_holding_the_output_is_killed_and_the_result_says_so() {
        let (_dir, ctx) = temp_ctx();
        let out = run(&ctx, json!({"command": "sleep 30 & echo started"})).await;
        assert!(out.starts_with("started\n[exit code 0]\n["), "{out}");
        assert!(out.contains("a background job must redirect its output"), "{out}");
    }

    #[tokio::test]
    async fn a_background_job_that_redirects_its_output_adds_no_note() {
        let (_dir, ctx) = temp_ctx();
        let out = run(&ctx, json!({"command": "sleep 1 > /dev/null 2>&1 & echo started"})).await;
        assert_eq!(out, "started\n[exit code 0]");
    }

    #[tokio::test]
    async fn a_git_commit_that_would_open_an_editor_ends_at_once_instead_of_waiting_on_it() {
        let (_dir, ctx) = temp_ctx();
        let git = "git -c user.name=t -c user.email=t@t.test -c core.editor=vi";
        let command = format!("git init -q && {git} commit -q --allow-empty");
        let out = run(&ctx, json!({"command": command, "timeout_secs": 60})).await;
        assert!(out.contains("Aborting commit due to empty commit message"), "{out}");
        assert!(out.ends_with("[exit code 1]"), "{out}");
    }

    #[test]
    fn a_partial_shows_the_line_in_progress_as_a_terminal_would() {
        let mut produced = Produced::default();
        produced.settled = true;
        produced.take("built\n");
        produced.take("compiling 1\rcompiling 2");
        assert_eq!(produced.so_far(), "built\ncompiling 2\n");
    }

    #[test]
    fn a_partial_past_the_output_limit_keeps_its_last_lines_and_counts_the_rest() {
        let mut produced = Produced::default();
        produced.settled = true;
        let lines = MAX_LINES + 3;
        for i in 0..lines {
            produced.take(&format!("line {i}\n"));
        }
        let partial = produced.so_far();
        assert!(partial.starts_with("[3 earlier lines left out]\nline 3\n"), "{partial}");
        assert!(partial.ends_with(&format!("line {}\n", lines - 1)), "{partial}");
    }
}
