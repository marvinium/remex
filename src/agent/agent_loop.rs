use std::collections::VecDeque;
use std::sync::Arc;

use tokio::sync::mpsc;

use crate::agent::compactor::{Compactor, Limits};
use crate::agent::history::{Learned, SessionLog};
use crate::agent::{
    entries, mention, AgentCommand, AgentConfig, AgentEvent, CompletionBackend, Halt, History,
    LoopGuard, Message, SessionUsage,
};

pub(super) struct Session<'a> {
    pub(super) backend: &'a Arc<dyn CompletionBackend>,
    pub(super) config: &'a AgentConfig,
    events: &'a mpsc::UnboundedSender<AgentEvent>,
    pub(super) commands: &'a mut mpsc::UnboundedReceiver<AgentCommand>,
    pub(super) state: &'a mut LoopState,
}

pub(super) async fn agent_loop(
    backend: Arc<dyn CompletionBackend>,
    mut config: AgentConfig,
    mut commands: mpsc::UnboundedReceiver<AgentCommand>,
    events: mpsc::UnboundedSender<AgentEvent>,
) {
    let log = config.log.take();
    let mut state = LoopState {
        history: std::mem::take(&mut config.conversation),
        usage: log.as_ref().map(SessionLog::usage).unwrap_or_default(),
        log,
        ..LoopState::new()
    };
    loop {
        if commands.is_closed() && !state.pending_user.is_empty() {
            break;
        }
        let command = match state.pending_user.pop_front() {
            Some(text) => {
                let _ = events.send(AgentEvent::SteeringInjected);
                AgentCommand::UserMessage(text)
            }
            None => match commands.recv().await {
                Some(command) => command,
                None => break,
            },
        };
        let mut session = state.session(&backend, &config, &events, &mut commands);
        let ran = match command {
            AgentCommand::UserMessage(text) => session.handle_user_message(text).await,
            AgentCommand::Continue => session.continue_turn().await,
            AgentCommand::Interrupt => Ok(()),
        };
        if ran.is_err() {
            break;
        }
    }
}

pub(super) struct LoopState {
    pub(super) history: History,
    pub(super) pending_user: VecDeque<String>,
    pub(super) usage: SessionUsage,
    pub(super) compactor: Compactor,
    pub(super) log: Option<SessionLog>,
    pub(super) log_stopped: bool,
    pub(super) loop_guard: LoopGuard,
    pub(super) learned: Learned,
    pub(super) run_cache_key: String,
}

impl LoopState {
    pub(super) fn new() -> Self {
        Self {
            history: History::new(),
            pending_user: VecDeque::new(),
            usage: SessionUsage::default(),
            compactor: Compactor::default(),
            log: None,
            log_stopped: false,
            loop_guard: LoopGuard::default(),
            learned: Learned::default(),
            run_cache_key: crate::agent::session::random_hex::<RUN_CACHE_KEY_BYTES>(),
        }
    }

    pub(super) fn session<'a>(
        &'a mut self,
        backend: &'a Arc<dyn CompletionBackend>,
        config: &'a AgentConfig,
        events: &'a mpsc::UnboundedSender<AgentEvent>,
        commands: &'a mut mpsc::UnboundedReceiver<AgentCommand>,
    ) -> Session<'a> {
        Session { backend, config, events, commands, state: self }
    }
}

const RUN_CACHE_KEY_BYTES: usize = 16;

pub(super) struct Closed;

fn log_stopped_message(err: &str) -> String {
    format!("Session log stopped: {err}. Nothing from here on is saved.")
}

impl Session<'_> {
    pub(super) fn prompt_cache_key(&self) -> &str {
        self.state.log.as_ref().map_or(&self.state.run_cache_key, SessionLog::id)
    }

    pub(super) fn keyed_backend(&self) -> Arc<dyn CompletionBackend> {
        self.backend
            .with_cache_key(self.prompt_cache_key())
            .unwrap_or_else(|| Arc::clone(self.backend))
    }

    pub(super) fn emit(&self, event: AgentEvent) -> Result<(), Closed> {
        self.events.send(event).map_err(|_| Closed)
    }

    pub(super) fn save(&mut self) -> Result<(), Closed> {
        let changes = self.state.history.take_unsaved();
        let Some(log) = self.state.log.as_mut().filter(|_| !self.state.log_stopped) else {
            return Ok(());
        };
        match log.save(self.backend.model_name(), &changes, &self.state.usage) {
            Ok(()) => Ok(()),
            Err(err) => {
                self.state.log_stopped = true;
                self.emit(AgentEvent::LogStopped(log_stopped_message(&err.to_string())))
            }
        }
    }

    pub(super) fn record(&mut self, message: Message) {
        self.state.history.push(message);
    }

    pub(super) fn push_note(&mut self, text: String) {
        self.record(Message::note(text));
    }

    pub(super) async fn handle_user_message(&mut self, text: String) -> Result<(), Closed> {
        let expanded = mention::expand_at_references(&text, &self.config.context);
        let images = expanded.images;
        for image in &images {
            self.emit(AgentEvent::Notice { text: format!("[image {}]", image.label()) })?;
        }
        self.state.compactor.turn_started();
        let failed = self.state.history.halted() == Some(Halt::Kept);
        let mut request = entries::request(&expanded.text, &expanded.files, &images);
        let stated =
            self.state.history.messages().iter().any(|m| entries::cwd_frame_in(m).is_some());
        if let (Message::User(user), false) = (&mut request, stated) {
            user.parts.push(entries::cwd_frame(self.config.context.root()));
        }
        self.record(request);
        if failed {
            self.push_note(crate::agent::turn::failed_turn_note());
        }
        self.save()?;
        self.run_turn().await
    }

    async fn continue_turn(&mut self) -> Result<(), Closed> {
        self.state.compactor.turn_started();
        self.save()?;
        self.run_turn().await
    }

    pub(super) fn spec(&self) -> Limits {
        let key = self.backend.window_key();
        let window = self.state.learned.window(&key, self.config.stated_windows.get(&key));
        Limits::new(window, self.backend.max_output_tokens())
    }

    pub(super) fn emit_usage(&self) -> Result<(), Closed> {
        self.emit(AgentEvent::Usage(Box::new(self.state.usage)))
    }

    pub(super) fn interrupts(&mut self, command: AgentCommand) -> Result<bool, Closed> {
        match command {
            AgentCommand::UserMessage(text) => {
                self.emit(AgentEvent::Steered { text: text.clone() })?;
                self.state.pending_user.push_back(text);
                Ok(false)
            }
            AgentCommand::Continue => Ok(false),
            AgentCommand::Interrupt => Ok(true),
        }
    }
}
