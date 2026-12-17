use std::collections::VecDeque;
use std::io::{IsTerminal, Read as _, Write};
use std::sync::{Arc, Mutex};

use rustix::termios::{
    tcgetattr, tcsetattr, InputModes, LocalModes, OptionalActions, SpecialCodeIndex, Termios,
};
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::agent::outcome::Outcome;
use crate::agent::{
    AgentCommand, AgentCommands, AgentConfig, AgentEvent, AgentEvents, AgentHandle,
    CompletionBackend,
};

use super::console_input::{Action, Reader, LONE_ESC_AFTER};
use super::line_start::{LineAware, LineTracked};
use super::program_resume::Resumable;
use super::program_status::{
    error_report, report, report_with_msg, BLOCKED_ON_A_QUESTION, CLEAR, DONE, IDLE, WORKING,
};
use super::stop_signals::{Signalled, StopRequest};
use super::turn_output::{print_turn, reprint, EventSource, TurnEnd};

const BRACKETED_PASTE_ON: &[u8] = b"\x1b[?2004h";
const BRACKETED_PASTE_OFF: &[u8] = b"\x1b[?2004l";
const EXIT_ON_A_STOP_SIGNAL: i32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Resumed {
    No,
    Settled,
    CutOff,
}

pub(super) const NEEDS_A_TERMINAL: &str =
    "Remex needs a terminal on stdin; run it in a terminal pane, for example in a Rex pane";

#[derive(Debug, Clone, PartialEq, Eq)]
enum Moment {
    Ready { turn_follows: bool },
    TurnStarted,
    TurnEnded(TurnEnd),
    Exit,
}

fn report_for(moment: &Moment) -> Option<String> {
    match moment {
        Moment::Ready { turn_follows: true } => None,
        Moment::Ready { turn_follows: false } => Some(report(IDLE)),
        Moment::TurnStarted => Some(report(WORKING)),
        Moment::TurnEnded(TurnEnd::Completed(outcome)) => Some(match outcome {
            Outcome::Done => report(DONE),
            Outcome::Dropped(detail) => report_with_msg(DONE, detail.as_deref().unwrap_or("")),
            Outcome::Blocked(detail) => {
                report_with_msg(BLOCKED_ON_A_QUESTION, detail.as_deref().unwrap_or(""))
            }
        }),
        Moment::TurnEnded(TurnEnd::Failed(message)) => Some(error_report(message)),
        Moment::TurnEnded(TurnEnd::Interrupted) => Some(report(IDLE)),
        Moment::Exit => Some(CLEAR.to_string()),
    }
}

fn erase_echo(columns: usize) -> Vec<u8> {
    let back = "\x08".repeat(columns);
    format!("{back}{}{back}", " ".repeat(columns)).into_bytes()
}

static SAVED_MODE: Mutex<Option<Termios>> = Mutex::new(None);

pub(super) fn restore_terminal() {
    let saved = SAVED_MODE.lock().map(|mut saved| saved.take()).unwrap_or_default();
    if let Some(saved) = saved {
        let _ = tcsetattr(std::io::stdin(), OptionalActions::Now, &saved);
        let mut out = std::io::stdout();
        let _ = out.write_all(BRACKETED_PASTE_OFF);
        let _ = out.flush();
    }
}

struct RawMode;

impl RawMode {
    fn enter() -> std::io::Result<Self> {
        let stdin = std::io::stdin();
        let saved = tcgetattr(&stdin)?;
        let mut raw = saved.clone();
        raw.local_modes.remove(LocalModes::ICANON | LocalModes::ECHO | LocalModes::ISIG);
        raw.local_modes.remove(LocalModes::IEXTEN);
        raw.input_modes.remove(InputModes::IXON | InputModes::ICRNL);
        raw.special_codes[SpecialCodeIndex::VMIN] = 1;
        raw.special_codes[SpecialCodeIndex::VTIME] = 0;
        if let Ok(mut slot) = SAVED_MODE.lock() {
            *slot = Some(saved);
        }
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            super::run_groups::kill_recorded_groups_now();
            restore_terminal();
            previous(info);
        }));
        tcsetattr(&stdin, OptionalActions::Now, &raw)?;
        let mut out = std::io::stdout();
        out.write_all(BRACKETED_PASTE_ON)?;
        out.flush()?;
        Ok(Self)
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        restore_terminal();
    }
}

fn read_stdin() -> mpsc::UnboundedReceiver<Vec<u8>> {
    let (tx, rx) = mpsc::unbounded_channel();
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin();
        let mut chunk = [0u8; 4096];
        loop {
            match stdin.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    if tx.send(chunk[..n].to_vec()).is_err() {
                        break;
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
    });
    rx
}

struct Keys {
    bytes: mpsc::UnboundedReceiver<Vec<u8>>,
    reader: Reader,
    queued: VecDeque<Action>,
    escape_due: Option<Instant>,
    closed: bool,
}

impl Keys {
    fn new(bytes: mpsc::UnboundedReceiver<Vec<u8>>) -> Self {
        Self {
            bytes,
            reader: Reader::default(),
            queued: VecDeque::new(),
            escape_due: None,
            closed: false,
        }
    }

    async fn next(&mut self) -> Option<Action> {
        loop {
            if let Some(action) = self.queued.pop_front() {
                return Some(action);
            }
            if self.closed {
                return std::future::pending().await;
            }
            let chunk = match self.escape_due {
                Some(due) => match tokio::time::timeout_at(due, self.bytes.recv()).await {
                    Ok(chunk) => chunk,
                    Err(_) => {
                        self.escape_due = None;
                        self.queued.extend(self.reader.escape_timed_out());
                        continue;
                    }
                },
                None => self.bytes.recv().await,
            };
            let Some(chunk) = chunk else {
                self.closed = true;
                return None;
            };
            self.queued.extend(self.reader.feed(&chunk));
            self.escape_due =
                self.reader.awaiting_escape().then(|| Instant::now() + LONE_ESC_AFTER);
        }
    }
}

struct Console {
    commands: AgentCommands,
    keys: Keys,
    stop: StopRequest,
    signalled: bool,
    reports: bool,
    echo_out: LineTracked<std::io::Stdout>,
    drafting: bool,
    resumable: Resumable,
    quit_by_key: bool,
    left_turn_ends: VecDeque<AgentEvent>,
}

enum Idle {
    Submit(String),
    Quit,
}

impl Console {
    fn echo(&mut self, action: &Action) {
        let out = &mut self.echo_out;
        match action {
            Action::Echo(text) => {
                if !self.drafting && !out.at_line_start() {
                    let _ = out.write_all(b"\n");
                }
                self.drafting = true;
                let _ = out.write_all(text.as_bytes());
            }
            Action::Erase(columns) => {
                self.drafting = !self.keys.reader.draft_is_empty();
                let _ = out.write_all(&erase_echo(*columns));
                if !self.drafting {
                    let _ = out.write_all(b"\r");
                }
            }
            Action::Submit(_) | Action::Discard => {
                self.drafting = false;
                let _ = out.write_all(b"\n");
            }
            _ => return,
        }
        let _ = out.flush();
    }

    fn emit(&self, moment: &Moment) {
        self.send(report_for(moment));
    }

    fn send(&self, report: Option<String>) {
        let Some(bytes) = report.filter(|_| self.reports) else { return };
        let mut out = std::io::stdout();
        let _ = out.write_all(bytes.as_bytes());
        let _ = out.flush();
    }

    fn report_resumable(&mut self) {
        if self.reports {
            let report = self.resumable.report_once_saved();
            self.send(report);
        }
    }

    fn leaving(&self) -> bool {
        self.signalled || self.keys.closed
    }

    async fn wait_while_idle(&mut self) -> Idle {
        loop {
            if self.leaving() {
                return Idle::Quit;
            }
            let action = tokio::select! {
                action = self.keys.next() => action,
                _ = self.stop.requested() => {
                    self.signalled = true;
                    continue;
                }
            };
            let Some(action) = action else { return Idle::Quit };
            self.echo(&action);
            match action {
                Action::Submit(text) => return Idle::Submit(text),
                Action::CtrlC | Action::Quit => {
                    self.quit_by_key = true;
                    return Idle::Quit;
                }
                Action::Echo(_) | Action::Erase(_) | Action::Discard | Action::Interrupt => {}
            }
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct FollowUps {
    unanswered: usize,
    queued: usize,
    in_turn: bool,
    popped: bool,
}

impl FollowUps {
    fn after_submitting() -> Self {
        Self { unanswered: 1, ..Self::default() }
    }

    fn sent(&mut self) {
        self.unanswered += 1;
    }

    fn observe(&mut self, event: Option<&AgentEvent>) {
        match event {
            None => *self = Self::default(),
            Some(AgentEvent::Steered { .. }) => {
                self.unanswered = self.unanswered.saturating_sub(1);
                self.queued += 1;
            }
            Some(AgentEvent::SteeringInjected) if self.in_turn => self.queued = 0,
            Some(AgentEvent::SteeringInjected) => {
                self.queued = self.queued.saturating_sub(1);
                self.popped = true;
            }
            Some(AgentEvent::TurnStarted) => self.in_turn = true,
            Some(AgentEvent::TurnCompleted | AgentEvent::Error(_)) => {
                if !self.popped {
                    self.unanswered = self.unanswered.saturating_sub(1);
                }
                self.popped = false;
                self.in_turn = false;
            }
            Some(_) => {}
        }
    }

    fn another_turn_follows(&self) -> bool {
        self.unanswered > 0 || self.queued > 0
    }
}

struct Turn<'a> {
    console: &'a mut Console,
    events: &'a mut AgentEvents,
    follow_ups: &'a mut FollowUps,
}

impl Turn<'_> {
    fn interrupt(&self) {
        let _ = self.console.commands.send(AgentCommand::Interrupt);
    }

    async fn leave(&mut self) {
        self.console.commands.abandon().await;
        self.console.left_turn_ends.extend([AgentEvent::Interrupted, AgentEvent::TurnCompleted]);
    }
}

impl EventSource for Turn<'_> {
    async fn next_event(&mut self) -> Option<AgentEvent> {
        loop {
            if let Some(end) = self.console.left_turn_ends.pop_front() {
                return Some(end);
            }
            let signalled = self.console.signalled;
            tokio::select! {
                event = self.events.next() => {
                    self.follow_ups.observe(event.as_ref());
                    if matches!(event, Some(AgentEvent::TurnStarted)) {
                        self.console.report_resumable();
                    }
                    return event;
                }
                action = self.console.keys.next() => match action {
                    None => self.leave().await,
                    Some(action) => {
                        self.console.echo(&action);
                        match action {
                            Action::Submit(text) => {
                                let message = AgentCommand::UserMessage(text);
                                if self.console.commands.send(message).is_ok() {
                                    self.follow_ups.sent();
                                }
                            }
                            Action::Interrupt | Action::CtrlC => self.interrupt(),
                            Action::Echo(_) | Action::Erase(_) | Action::Discard | Action::Quit => {}
                        }
                    }
                },
                how = self.console.stop.requested(), if !signalled => {
                    self.console.signalled = true;
                    match how {
                        Signalled::StopsTheTurn => self.interrupt(),
                        Signalled::LeavesTheTurn => self.leave().await,
                    }
                }
            }
        }
    }
}

pub(super) async fn run_console(
    backend: Arc<dyn CompletionBackend>,
    agent_config: AgentConfig,
    first_prompt: Option<String>,
    stop: StopRequest,
    resumable: Resumable,
    resumed: Resumed,
) -> i32 {
    let raw = match RawMode::enter() {
        Ok(raw) => raw,
        Err(err) => {
            restore_terminal();
            eprintln!("error: cannot put the terminal in raw mode: {err}");
            return 1;
        }
    };
    let transcript = (resumed != Resumed::No)
        .then(|| crate::agent::transcript(&agent_config.conversation, &agent_config.tools));
    let (commands, mut events) = AgentHandle::spawn_with(backend, agent_config);
    let mut out = LineTracked::new(std::io::stdout());
    let mut err = out.sharing(std::io::stderr());
    if let Some(transcript) = transcript {
        reprint(transcript, &mut out, &mut err).await;
    }
    let mut console = Console {
        commands,
        keys: Keys::new(read_stdin()),
        stop,
        signalled: false,
        reports: std::io::stdout().is_terminal(),
        echo_out: out.sharing(std::io::stdout()),
        drafting: false,
        resumable,
        quit_by_key: false,
        left_turn_ends: VecDeque::new(),
    };
    let mut cut_off = resumed == Resumed::CutOff;
    console.emit(&Moment::Ready { turn_follows: cut_off || first_prompt.is_some() });
    console.report_resumable();
    let mut pending = first_prompt;
    loop {
        let command = if std::mem::take(&mut cut_off) {
            AgentCommand::Continue
        } else if let Some(text) = pending.take().filter(|_| !console.leaving()) {
            AgentCommand::UserMessage(text)
        } else {
            match console.wait_while_idle().await {
                Idle::Submit(text) => AgentCommand::UserMessage(text),
                Idle::Quit => break,
            }
        };
        console.emit(&Moment::TurnStarted);
        let _ = console.commands.send(command);
        let mut follow_ups = FollowUps::after_submitting();
        let end = loop {
            let mut turn =
                Turn { console: &mut console, events: &mut events, follow_ups: &mut follow_ups };
            let end = print_turn(&mut turn, &mut out, &mut err).await;
            if console.leaving() || !follow_ups.another_turn_follows() {
                break end;
            }
        };
        console.emit(&Moment::TurnEnded(end));
    }
    if !console.echo_out.at_line_start() {
        let _ = console.echo_out.write_all(b"\n");
        let _ = console.echo_out.flush();
    }
    let quit_by_the_user = console.quit_by_key && !console.signalled;
    let resume_line = console.resumable.resume_line().filter(|_| quit_by_the_user);
    if let Some(line) = resume_line {
        let _ = writeln!(console.echo_out, "{line}");
        let _ = console.echo_out.flush();
    }
    console.emit(&Moment::Exit);
    if quit_by_the_user {
        console.send(console.resumable.clear());
    }
    console.commands.shut_down().await;
    drop(raw);
    if console.signalled {
        EXIT_ON_A_STOP_SIGNAL
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_moment_reports_its_program_status() {
        let cases = [
            (Moment::Ready { turn_follows: false }, Some("\x1b]7501;state=idle:app=remex\x1b\\")),
            (Moment::Ready { turn_follows: true }, None),
            (Moment::TurnStarted, Some("\x1b]7501;state=working:app=remex\x1b\\")),
            (
                Moment::TurnEnded(TurnEnd::Completed(Outcome::Done)),
                Some("\x1b]7501;state=done:app=remex\x1b\\"),
            ),
            (
                Moment::TurnEnded(TurnEnd::Completed(Outcome::Dropped(Some("boom".into())))),
                Some("\x1b]7501;state=done:app=remex:msg=Ym9vbQ==\x1b\\"),
            ),
            (
                Moment::TurnEnded(TurnEnd::Completed(Outcome::Dropped(None))),
                Some("\x1b]7501;state=done:app=remex\x1b\\"),
            ),
            (
                Moment::TurnEnded(TurnEnd::Completed(Outcome::Blocked(Some("boom\nstack".into())))),
                Some("\x1b]7501;state=blocked:kind=question:app=remex:msg=Ym9vbQ==\x1b\\"),
            ),
            (
                Moment::TurnEnded(TurnEnd::Completed(Outcome::Blocked(None))),
                Some("\x1b]7501;state=blocked:kind=question:app=remex\x1b\\"),
            ),
            (
                Moment::TurnEnded(TurnEnd::Failed("boom\nstack".into())),
                Some("\x1b]7501;state=error:app=remex:msg=Ym9vbQ==\x1b\\"),
            ),
            (Moment::TurnEnded(TurnEnd::Interrupted), Some("\x1b]7501;state=idle:app=remex\x1b\\")),
            (Moment::Exit, Some("\x1b]7501;state=clear\x1b\\")),
        ];
        for (moment, expected) in cases {
            assert_eq!(report_for(&moment).as_deref(), expected, "{moment:?}");
        }
    }

    #[test]
    fn an_erase_moves_back_over_the_columns_blanks_them_and_returns() {
        let cases = [(0, ""), (1, "\x08 \x08"), (2, "\x08\x08  \x08\x08")];
        for (columns, expected) in cases {
            assert_eq!(erase_echo(columns), expected.as_bytes(), "{columns}");
        }
    }

    enum Seen {
        Sent,
        Event(AgentEvent),
        Closed,
    }

    fn steered() -> Seen {
        Seen::Event(AgentEvent::Steered { text: "more".into() })
    }

    fn ev(event: AgentEvent) -> Seen {
        Seen::Event(event)
    }

    #[test]
    fn a_turn_end_is_final_only_when_the_core_holds_no_message_from_the_console() {
        use AgentEvent::{Interrupted, SteeringInjected, TurnCompleted, TurnStarted};
        let started = || ev(TurnStarted);
        let completed = || ev(TurnCompleted);
        let injected = || ev(SteeringInjected);
        let cases: Vec<(&str, Vec<Seen>, bool)> = vec![
            ("a lone turn is final", vec![started(), completed()], false),
            (
                "a steer injected at a step is final",
                vec![started(), Seen::Sent, steered(), injected(), completed()],
                false,
            ),
            (
                "a steer left uninjected starts another turn",
                vec![started(), Seen::Sent, steered(), completed()],
                true,
            ),
            (
                "the popped steer's own turn is final",
                vec![
                    started(),
                    Seen::Sent,
                    steered(),
                    completed(),
                    injected(),
                    started(),
                    completed(),
                ],
                false,
            ),
            (
                "a message the core never absorbed starts another turn",
                vec![started(), Seen::Sent, completed()],
                true,
            ),
            (
                "that message's own turn is final",
                vec![started(), Seen::Sent, completed(), started(), completed()],
                false,
            ),
            (
                "a message sent before the turn started is absorbed into it",
                vec![Seen::Sent, started(), steered(), injected(), completed()],
                false,
            ),
            (
                "of two queued steers the second still follows the first",
                vec![
                    started(),
                    Seen::Sent,
                    Seen::Sent,
                    steered(),
                    steered(),
                    completed(),
                    injected(),
                    started(),
                    completed(),
                ],
                true,
            ),
            (
                "a step drains every queued steer",
                vec![
                    started(),
                    Seen::Sent,
                    Seen::Sent,
                    steered(),
                    steered(),
                    completed(),
                    injected(),
                    started(),
                    injected(),
                    completed(),
                ],
                false,
            ),
            (
                "a queued steer survives an interrupt",
                vec![started(), Seen::Sent, steered(), ev(Interrupted), completed()],
                true,
            ),
            (
                "a failed turn with a queued steer is followed",
                vec![started(), Seen::Sent, steered(), ev(AgentEvent::Error("boom".into()))],
                true,
            ),
            (
                "a closed channel ends everything",
                vec![started(), Seen::Sent, steered(), Seen::Closed],
                false,
            ),
        ];
        for (name, seen, expected) in cases {
            let mut follow_ups = FollowUps::after_submitting();
            for step in &seen {
                match step {
                    Seen::Sent => follow_ups.sent(),
                    Seen::Event(event) => follow_ups.observe(Some(event)),
                    Seen::Closed => follow_ups.observe(None),
                }
            }
            assert_eq!(follow_ups.another_turn_follows(), expected, "{name}: {follow_ups:?}");
        }
    }

    struct Unreachable;

    #[async_trait::async_trait]
    impl CompletionBackend for Unreachable {
        async fn stream(
            &self,
            _request: crate::agent::Request<'_>,
        ) -> Result<crate::agent::BackendStream, crate::agent::BackendError> {
            Err(crate::agent::BackendError::completion(
                "503 overloaded",
                crate::agent::retry::Cause::Transient { retry_after: None },
            ))
        }

        fn model_name(&self) -> &str {
            "unreachable"
        }
    }

    fn status_msg(report: &str) -> String {
        use base64::Engine as _;
        let encoded = report
            .split_once(":msg=")
            .and_then(|(_, rest)| rest.strip_suffix("\x1b\\"))
            .unwrap_or_else(|| panic!("no msg in {report:?}"));
        let bytes = base64::engine::general_purpose::STANDARD.decode(encoded).unwrap();
        String::from_utf8(bytes).unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn a_provider_failing_past_the_recovery_window_ends_the_turn_in_error_naming_the_give_up_reason(
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (commands, mut events) =
            AgentHandle::spawn_with(Arc::new(Unreachable), AgentConfig::new(dir.path()));
        let started = Instant::now();
        commands.send(AgentCommand::UserMessage("hi".into())).unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let end = print_turn(&mut events, &mut out, &mut err).await;

        assert!(
            started.elapsed() >= crate::agent::retry::RECOVERY_WINDOW,
            "{:?}",
            started.elapsed()
        );
        let report = report_for(&Moment::TurnEnded(end)).expect("a failed turn reports");
        assert!(report.contains("state=error"), "{report:?}");
        assert_eq!(
            status_msg(&report),
            format!(
                "stream setup: {}: completion request failed: 503 overloaded",
                crate::agent::retry::GIVE_UP_REASON
            )
        );
    }
}
