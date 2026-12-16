#![allow(dead_code)]

use std::collections::VecDeque;
use std::future::Future;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::future::BoxFuture;
use remex::agent::{
    AgentCommand, AgentCommands, AgentConfig, AgentEvent, AgentEvents, AgentHandle, BackendError,
    BackendStream, CompletionBackend, Finish, Message, Request, ScriptItem, Tool, ToolContext,
    ToolError, ToolOutput, ToolSet, ToolUse, UserPart, WriteAction,
};
use serde_json::Value;

pub(crate) const TURN_BOUND: Duration = Duration::from_secs(20);

pub(crate) type SeenHistories = Arc<Mutex<Vec<Vec<Arc<Message>>>>>;

pub(crate) type Served = Option<Result<Vec<ScriptItem>, BackendError>>;

type Intercept = Box<dyn Fn(&Request<'_>, usize) -> Served + Send + Sync>;

pub(crate) struct ScriptedBackend {
    seen: SeenHistories,
    systems: Mutex<Vec<String>>,
    scripts: Mutex<VecDeque<Vec<ScriptItem>>>,
    max_output_tokens: u64,
    hang_at: Option<usize>,
    intercept: Option<Intercept>,
    served: AtomicUsize,
}

impl ScriptedBackend {
    pub(crate) fn new(scripts: Vec<Vec<ScriptItem>>) -> (Arc<Self>, SeenHistories) {
        Self::build(scripts, remex::agent::FALLBACK_MAX_OUTPUT_TOKENS, None, None)
    }

    pub(crate) fn with_max_output(
        scripts: Vec<Vec<ScriptItem>>,
        max_output_tokens: u64,
    ) -> (Arc<Self>, SeenHistories) {
        Self::build(scripts, max_output_tokens, None, None)
    }

    pub(crate) fn hanging_at(
        scripts: Vec<Vec<ScriptItem>>,
        hang_at: usize,
    ) -> (Arc<Self>, SeenHistories) {
        Self::build(scripts, remex::agent::FALLBACK_MAX_OUTPUT_TOKENS, Some(hang_at), None)
    }

    pub(crate) fn intercepting(
        scripts: Vec<Vec<ScriptItem>>,
        intercept: impl Fn(&Request<'_>, usize) -> Served + Send + Sync + 'static,
    ) -> (Arc<Self>, SeenHistories) {
        let intercept: Intercept = Box::new(intercept);
        Self::build(scripts, remex::agent::FALLBACK_MAX_OUTPUT_TOKENS, None, Some(intercept))
    }

    fn build(
        scripts: Vec<Vec<ScriptItem>>,
        max_output_tokens: u64,
        hang_at: Option<usize>,
        intercept: Option<Intercept>,
    ) -> (Arc<Self>, SeenHistories) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let backend = Arc::new(Self {
            seen: seen.clone(),
            systems: Mutex::new(Vec::new()),
            scripts: Mutex::new(scripts.into()),
            max_output_tokens,
            hang_at,
            intercept,
            served: AtomicUsize::new(0),
        });
        (backend, seen)
    }

    pub(crate) fn requests(&self) -> usize {
        self.served.load(Ordering::SeqCst)
    }

    pub(crate) fn history(&self, nth: usize) -> Vec<Arc<Message>> {
        self.seen.lock().unwrap()[nth].clone()
    }

    pub(crate) fn system(&self, nth: usize) -> String {
        self.systems.lock().unwrap()[nth].clone()
    }
}

#[async_trait]
impl CompletionBackend for ScriptedBackend {
    async fn stream(&self, request: Request<'_>) -> Result<BackendStream, BackendError> {
        self.seen.lock().unwrap().push(request.messages.to_vec());
        self.systems.lock().unwrap().push(request.system.to_string());
        let served = self.served.fetch_add(1, Ordering::SeqCst);
        let mut script = match self.intercept.as_ref().and_then(|take| take(&request, served)) {
            Some(Err(error)) => return Err(error),
            Some(Ok(script)) => script,
            None => self.scripts.lock().unwrap().pop_front().unwrap_or_default(),
        };
        if self.hang_at == Some(served) {
            script.push(ScriptItem::Hang);
        }
        Ok(BackendStream::script(script))
    }

    fn model_name(&self) -> &str {
        "scripted"
    }

    fn max_output_tokens(&self) -> u64 {
        self.max_output_tokens
    }
}

pub(crate) fn tool_use(id: &str, name: &str, args: serde_json::Value) -> ToolUse {
    ToolUse { id: id.into(), name: name.into(), arguments: args }
}

pub(crate) fn call(id: &str, name: &str, args: serde_json::Value) -> Vec<ScriptItem> {
    vec![ScriptItem::Call(tool_use(id, name, args)), ScriptItem::Stop(Finish::Stop)]
}

pub(crate) fn text(parts: &[&str]) -> Vec<ScriptItem> {
    let mut items: Vec<ScriptItem> =
        parts.iter().map(|p| ScriptItem::Text((*p).to_string())).collect();
    items.push(ScriptItem::Stop(Finish::Stop));
    items
}

pub(crate) fn config_with_tools(
    tools_list: Vec<Arc<dyn Tool>>,
    root: &std::path::Path,
) -> AgentConfig {
    let mut tools = ToolSet::new();
    for tool in tools_list {
        tools.insert(tool);
    }
    AgentConfig {
        tools,
        context: ToolContext::new(root),
        project_root: root.to_path_buf(),
        system_prompt: String::new(),
        ..AgentConfig::new(root)
    }
}

async fn next_event(events: &mut AgentEvents) -> AgentEvent {
    tokio::time::timeout(TURN_BOUND, events.next())
        .await
        .expect("the agent should finish the turn well inside the bound")
        .expect("the event channel should stay open")
}

pub(crate) async fn collect_until_idle(events: &mut AgentEvents) -> Vec<AgentEvent> {
    collect_until(events, |event| matches!(event, AgentEvent::TurnCompleted | AgentEvent::Error(_)))
        .await
}

pub(crate) async fn collect_until_completed(events: &mut AgentEvents) -> Vec<AgentEvent> {
    collect_until(events, |event| matches!(event, AgentEvent::TurnCompleted)).await
}

async fn collect_until(
    events: &mut AgentEvents,
    done: impl Fn(&AgentEvent) -> bool,
) -> Vec<AgentEvent> {
    let mut out = Vec::new();
    loop {
        let event = next_event(events).await;
        let last = done(&event);
        out.push(event);
        if last {
            return out;
        }
    }
}

pub(crate) async fn wait_for<T>(
    events: &mut AgentEvents,
    mut pick: impl FnMut(AgentEvent) -> Option<T>,
) -> T {
    loop {
        if let Some(found) = pick(next_event(events).await) {
            return found;
        }
    }
}

pub(crate) async fn run_turn(
    commands: &AgentCommands,
    events: &mut AgentEvents,
    prompt: &str,
) -> Vec<AgentEvent> {
    commands.send(AgentCommand::UserMessage(prompt.to_string())).unwrap();
    collect_until_completed(events).await
}

pub(crate) fn completed_summary(events: &[AgentEvent], id: &str) -> String {
    events
        .iter()
        .find_map(|e| match e {
            AgentEvent::ToolCallCompleted { id: eid, summary, .. } if eid == id => {
                Some(summary.clone())
            }
            _ => None,
        })
        .expect("the call should complete")
}

pub(crate) fn tool_results(history: &[Arc<Message>]) -> Vec<(String, String, bool)> {
    history
        .iter()
        .flat_map(|message| match &**message {
            Message::User(user) => user.parts.clone(),
            Message::Reply(_) => Vec::new(),
        })
        .filter_map(|part| match part {
            UserPart::Result { call_id, text, is_error, .. } => Some((call_id, text, is_error)),
            _ => None,
        })
        .collect()
}

pub(crate) fn latest_tool_results(history: &[Arc<Message>]) -> Vec<(String, String, bool)> {
    let replied = history.iter().rposition(|message| matches!(&**message, Message::Reply(_)));
    tool_results(&history[replied.map_or(0, |at| at + 1)..])
}

pub(crate) fn header_only_png(width: u32, height: u32) -> Vec<u8> {
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    out.extend_from_slice(&13u32.to_be_bytes());
    out.extend_from_slice(b"IHDR");
    out.extend_from_slice(&width.to_be_bytes());
    out.extend_from_slice(&height.to_be_bytes());
    out.extend_from_slice(&[8, 6, 0, 0, 0]);
    out
}

type Execute =
    Box<dyn Fn(Value) -> BoxFuture<'static, Result<ToolOutput, ToolError>> + Send + Sync>;

pub(crate) struct FnTool {
    name: &'static str,
    read_only: bool,
    write_action: WriteAction,
    parameters: Value,
    max_result_bytes: Option<usize>,
    execute: Execute,
}

impl FnTool {
    pub(crate) fn new<F, Fut>(name: &'static str, execute: F) -> Self
    where
        F: Fn(Value) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<ToolOutput, ToolError>> + Send + 'static,
    {
        Self {
            name,
            read_only: true,
            write_action: WriteAction::None,
            parameters: serde_json::json!({"type": "object"}),
            max_result_bytes: None,
            execute: Box::new(move |args| Box::pin(execute(args))),
        }
    }

    pub(crate) fn answering(name: &'static str, output: impl Into<String>) -> Self {
        let output = output.into();
        Self::new(name, move |_| std::future::ready(Ok(output.clone().into())))
    }

    pub(crate) fn writer(self, write_action: WriteAction) -> Self {
        Self { read_only: false, write_action, ..self }
    }

    pub(crate) fn taking(self, parameters: Value) -> Self {
        Self { parameters, ..self }
    }

    pub(crate) fn capped_at(self, max_result_bytes: usize) -> Self {
        Self { max_result_bytes: Some(max_result_bytes), ..self }
    }

    pub(crate) fn shared(self) -> Arc<dyn Tool> {
        Arc::new(self)
    }
}

#[async_trait]
impl Tool for FnTool {
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self) -> &str {
        "a test double"
    }
    fn parameters(&self) -> Value {
        self.parameters.clone()
    }
    fn read_only(&self) -> bool {
        self.read_only
    }
    fn write_action(&self) -> WriteAction {
        self.write_action
    }
    fn max_result_bytes(&self) -> usize {
        self.max_result_bytes.unwrap_or_else(|| ToolSet::new().max_result_bytes(self.name))
    }
    async fn execute(&self, args: Value, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        (self.execute)(args).await
    }
}

pub(crate) fn echo_tool() -> Arc<dyn Tool> {
    FnTool::answering("echo", "echoed").shared()
}

pub(crate) fn latch_tool(release: Arc<tokio::sync::Notify>) -> Arc<dyn Tool> {
    let tool = FnTool::new("latch", move |_| {
        let release = release.clone();
        async move {
            release.notified().await;
            Ok("released".into())
        }
    });
    tool.writer(WriteAction::None).shared()
}

pub(crate) struct Run {
    pub(crate) commands: AgentCommands,
    pub(crate) events: AgentEvents,
    pub(crate) dir: tempfile::TempDir,
}

impl Run {
    pub(crate) fn start(
        backend: Arc<dyn CompletionBackend>,
        config: impl FnOnce(&Path) -> AgentConfig,
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let (commands, events) = AgentHandle::spawn_with(backend, config(dir.path()));
        Self { commands, events, dir }
    }

    pub(crate) fn plain(backend: Arc<dyn CompletionBackend>) -> Self {
        Self::start(backend, |root| AgentConfig::new(root))
    }

    pub(crate) fn send(&self, command: AgentCommand) {
        self.commands.send(command).unwrap();
    }

    pub(crate) fn ask(&self, prompt: &str) {
        self.send(AgentCommand::UserMessage(prompt.to_string()));
    }

    pub(crate) async fn turn(&mut self, prompt: &str) -> Vec<AgentEvent> {
        self.ask(prompt);
        collect_until_idle(&mut self.events).await
    }
}
