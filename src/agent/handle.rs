use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc;

use crate::agent::agent_loop::agent_loop;
use crate::agent::history::SessionLog;
use crate::agent::{
    builtin_tools, AgentCommand, AgentEvent, CompletionBackend, History, StatedWindows,
    ToolContext, ToolSet, SYSTEM_PROMPT,
};

pub struct AgentConfig {
    pub tools: ToolSet,
    pub context: ToolContext,
    pub project_root: PathBuf,
    pub system_prompt: String,
    pub conversation: History,
    pub log: Option<SessionLog>,
    pub retry_delay_cap: Option<Duration>,
    pub stated_windows: StatedWindows,
    pub reask_missing_outcome: bool,
}

impl AgentConfig {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        let context = ToolContext::new(root.clone());
        Self::base(root, context, builtin_tools())
    }

    fn base(root: PathBuf, context: ToolContext, tools: ToolSet) -> Self {
        Self {
            tools,
            context,
            project_root: root,
            system_prompt: SYSTEM_PROMPT.to_string(),
            conversation: History::new(),
            log: None,
            retry_delay_cap: None,
            stated_windows: StatedWindows::default(),
            reask_missing_outcome: false,
        }
    }

    pub fn from_config(root: impl Into<PathBuf>, config: &crate::agent::config::Config) -> Self {
        let root = root.into();
        let context = ToolContext::new(root.clone());
        context.set_key_env_always(&config.key_env_names());
        Self { reask_missing_outcome: true, ..Self::base(root, context, builtin_tools()) }
    }
}

type Shared<T> = Arc<std::sync::Mutex<Option<T>>>;

fn shared<T>(value: Option<T>) -> Shared<T> {
    Arc::new(std::sync::Mutex::new(value))
}

fn taken<T>(slot: &Shared<T>) -> Option<T> {
    slot.lock().expect("no panic holds this lock").take()
}

#[derive(Clone)]
pub struct AgentCommands {
    tx: Shared<mpsc::UnboundedSender<AgentCommand>>,
    task: Shared<tokio::task::JoinHandle<()>>,
    model_name: String,
}

impl AgentCommands {
    pub fn send(&self, command: AgentCommand) -> Result<(), AgentCommand> {
        let tx = self.tx.lock().expect("no panic holds this lock");
        match tx.as_ref() {
            Some(tx) => tx.send(command).map_err(|e| e.0),
            None => Err(command),
        }
    }

    pub async fn shut_down(&self) {
        let _ = self.send(AgentCommand::Interrupt);
        drop(taken(&self.tx));
        if let Some(task) = taken(&self.task) {
            let _ = task.await;
        }
    }

    pub async fn abandon(&self) {
        drop(taken(&self.tx));
        if let Some(task) = taken(&self.task) {
            task.abort();
            let _ = task.await;
        }
    }

    pub fn model_name(&self) -> &str {
        &self.model_name
    }
}

pub struct AgentEvents {
    rx: mpsc::UnboundedReceiver<AgentEvent>,
}

impl AgentEvents {
    pub async fn next(&mut self) -> Option<AgentEvent> {
        self.rx.recv().await
    }
}

pub struct AgentHandle;

impl AgentHandle {
    pub fn spawn_with(
        backend: Arc<dyn CompletionBackend>,
        config: AgentConfig,
    ) -> (AgentCommands, AgentEvents) {
        let model_name = backend.model_name().to_string();
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (evt_tx, evt_rx) = mpsc::unbounded_channel();

        let task = tokio::spawn(agent_loop(backend, config, cmd_rx, evt_tx));

        let commands =
            AgentCommands { tx: shared(Some(cmd_tx)), task: shared(Some(task)), model_name };
        (commands, AgentEvents { rx: evt_rx })
    }
}
