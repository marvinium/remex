use std::sync::{Arc, RwLock};

use super::server::McpHandle;
use super::spawn::SpawnRecipe;
use super::Limits;

#[derive(Debug, Clone)]
pub struct RegistryServer {
    pub name: String,
    pub allowed: Vec<String>,
    pub tools: Vec<rmcp::model::Tool>,
    pub state: ServerState,
}

#[derive(Debug, Clone)]
pub enum ServerState {
    Connected(McpHandle),
    NotConnected(Arc<Pending>),
    Failed { pending: Arc<Pending>, reason: String, attempts: u64 },
    Unavailable(String),
}

impl RegistryServer {
    pub(crate) fn pending(
        name: &str,
        recipe: SpawnRecipe,
        allowed: Vec<String>,
        limits: Limits,
    ) -> Self {
        Self {
            name: name.to_string(),
            tools: Vec::new(),
            state: ServerState::NotConnected(Arc::new(Pending {
                recipe,
                limits,
                wanted: allowed.clone(),
                attempts: tokio::sync::Mutex::new(0),
            })),
            allowed,
        }
    }

    pub fn unavailable(name: &str, reason: String, allowed: Vec<String>) -> Self {
        Self {
            name: name.to_string(),
            allowed,
            tools: Vec::new(),
            state: ServerState::Unavailable(reason),
        }
    }

    fn retain_allowed(&mut self) {
        if self.allowed.is_empty() {
            return;
        }
        self.tools.retain(|tool| self.allowed.iter().any(|w| w == tool.name.as_ref()));
    }
}

#[derive(Debug)]
pub struct Pending {
    recipe: SpawnRecipe,
    limits: Limits,
    wanted: Vec<String>,
    attempts: tokio::sync::Mutex<u64>,
}

#[derive(Debug)]
pub(crate) enum Outcome {
    Connected { handle: McpHandle, tools: Vec<rmcp::model::Tool>, notes: Vec<String> },
    Failed { reason: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailedStart {
    Retry,
    Report,
}

impl Pending {
    async fn attempt(&self, name: &str) -> Outcome {
        match super::server::connect(name, self.recipe.clone(), self.limits).await {
            Ok((handle, tools)) => Outcome::Connected {
                notes: warn_about_unadvertised_tools(name, &self.wanted, &tools),
                handle,
                tools,
            },
            Err(err) => {
                self.recipe.cleanup_containers().await;
                Outcome::Failed { reason: err.reason() }
            }
        }
    }
}

fn warn_about_unadvertised_tools(
    name: &str,
    wanted: &[String],
    tools: &[rmcp::model::Tool],
) -> Vec<String> {
    wanted
        .iter()
        .filter(|wanted| !tools.iter().any(|tool| tool.name == wanted.as_str()))
        .map(|wanted| {
            format!(
                "MCP server '{name}' does not advertise a tool named '{wanted}', which its \
                 `tools` list asks for"
            )
        })
        .collect()
}

#[derive(Clone, Default)]
pub struct McpRegistry(Arc<RwLock<Vec<RegistryServer>>>);

impl std::fmt::Debug for McpRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpRegistry").field("servers", &self.server_names()).finish()
    }
}

pub enum Resolved {
    Ready(McpHandle),
    Rejected(String),
}

impl McpRegistry {
    pub fn install(&self, servers: Vec<RegistryServer>) {
        let mut servers = servers;
        for server in &mut servers {
            server.retain_allowed();
        }
        *self.write() = servers;
    }

    pub fn server_names(&self) -> Vec<String> {
        self.read().iter().map(|s| s.name.clone()).collect()
    }

    pub fn snapshot(&self) -> Vec<RegistryServer> {
        self.read().clone()
    }

    pub async fn ensure_connected(&self, server: &str) -> Result<Vec<String>, String> {
        self.connect(server, FailedStart::Retry).await
    }

    pub async fn connect(&self, server: &str, failed: FailedStart) -> Result<Vec<String>, String> {
        let (pending, seen) = match self.state_of(server)? {
            ServerState::Connected(_) => return Ok(Vec::new()),
            ServerState::Unavailable(reason) => return Err(not_available(server, &reason)),
            ServerState::Failed { reason, .. } if failed == FailedStart::Report => {
                return Err(failed_to_start(server, &reason))
            }
            ServerState::Failed { pending, attempts, .. } => (pending, attempts),
            ServerState::NotConnected(pending) => (pending, 0),
        };
        let mut attempts = pending.attempts.lock().await;
        if *attempts != seen {
            return match self.state_of(server)? {
                ServerState::Failed { reason, .. } => Err(failed_to_start(server, &reason)),
                _ => Ok(Vec::new()),
            };
        }
        let outcome = pending.attempt(server).await;
        *attempts += 1;
        let mut guard = self.write();
        let Some(entry) = guard.iter_mut().find(|s| s.name == server) else {
            drop(guard);
            return Err(self.unknown_server(server));
        };
        match outcome {
            Outcome::Connected { handle, tools, notes } => {
                entry.state = ServerState::Connected(handle);
                entry.tools = tools;
                entry.retain_allowed();
                Ok(notes)
            }
            Outcome::Failed { reason } => {
                let message = failed_to_start(server, &reason);
                entry.state =
                    ServerState::Failed { pending: pending.clone(), reason, attempts: *attempts };
                Err(message)
            }
        }
    }

    fn state_of(&self, server: &str) -> Result<ServerState, String> {
        let found = self.read().iter().find(|s| s.name == server).map(|s| s.state.clone());
        found.ok_or_else(|| self.unknown_server(server))
    }

    #[cfg(test)]
    pub fn tool_names(&self, server: &str) -> Vec<String> {
        self.read()
            .iter()
            .find(|s| s.name == server)
            .map(|s| s.tools.iter().map(|t| t.name.to_string()).collect())
            .unwrap_or_default()
    }

    pub fn resolve(&self, server: &str, tool: &str) -> Resolved {
        let guard = self.read();
        let Some(entry) = guard.iter().find(|s| s.name == server) else {
            drop(guard);
            return Resolved::Rejected(self.unknown_server(server));
        };
        let handle = match &entry.state {
            ServerState::Connected(handle) => handle.clone(),
            ServerState::NotConnected(_) => {
                return Resolved::Rejected(format!(
                    "MCP server '{server}' is configured but has not been connected yet"
                ))
            }
            ServerState::Unavailable(reason) => {
                return Resolved::Rejected(not_available(server, reason))
            }
            ServerState::Failed { reason, .. } => {
                return Resolved::Rejected(failed_to_start(server, reason))
            }
        };
        if !entry.tools.iter().any(|t| t.name.as_ref() == tool) {
            let available =
                entry.tools.iter().map(|t| t.name.as_ref()).collect::<Vec<_>>().join(", ");
            return Resolved::Rejected(if available.is_empty() {
                format!("MCP server '{server}' offers no tools in this session")
            } else {
                format!(
                    "MCP server '{server}' does not offer a tool named '{tool}'; it offers: \
                     {available}. Use capability_search to read a tool's schema before calling it"
                )
            });
        }
        Resolved::Ready(handle)
    }

    pub(crate) fn unknown_server(&self, server: &str) -> String {
        let known = self.server_names().join(", ");
        if known.is_empty() {
            format!(
                "no MCP server named '{server}' is configured; no MCP server is configured at all"
            )
        } else {
            format!(
                "no MCP server named '{server}' is configured; the configured servers are: {known}"
            )
        }
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, Vec<RegistryServer>> {
        self.0.read().expect("no panic holds this lock")
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, Vec<RegistryServer>> {
        self.0.write().expect("no panic holds this lock")
    }
}

fn not_available(server: &str, reason: impl std::fmt::Display) -> String {
    format!("MCP server '{server}' is not available: {reason}")
}

fn failed_to_start(server: &str, reason: &str) -> String {
    format!(
        "MCP server '{server}' failed to start: {reason}. Each call that names this server \
         tries to start it again"
    )
}

#[cfg(test)]
pub(crate) fn disconnected_handle(server: &str) -> McpHandle {
    McpHandle::disconnected(server, never_spawned_recipe(), super::Limits::default())
}

#[cfg(test)]
fn never_spawned_recipe() -> SpawnRecipe {
    let config = crate::agent::config::McpServerConfig {
        command: Some("this-command-is-never-spawned".to_string()),
        ..crate::agent::config::McpServerConfig::default()
    };
    let (recipe, warnings) =
        SpawnRecipe::from_config_with_env(&config, std::path::Path::new("."), |_| None)
            .expect("a recipe with a command");
    assert!(warnings.is_empty(), "{warnings:?}");
    recipe
}

#[cfg(test)]
pub(crate) fn connected(name: &str, tools: Vec<rmcp::model::Tool>) -> RegistryServer {
    RegistryServer {
        name: name.to_string(),
        allowed: Vec::new(),
        tools,
        state: ServerState::Connected(disconnected_handle(name)),
    }
}

#[cfg(test)]
pub(crate) fn advertised(name: &str) -> rmcp::model::Tool {
    rmcp::model::Tool::new(
        name.to_string(),
        format!("does {name}"),
        std::sync::Arc::new(
            serde_json::json!({"type": "object", "properties": {"q": {"type": "string"}}})
                .as_object()
                .cloned()
                .expect("an object"),
        ),
    )
}

#[cfg(test)]
pub(crate) fn connected_registry(servers: &[(&str, &[&str])]) -> McpRegistry {
    let registry = McpRegistry::default();
    registry.install(
        servers
            .iter()
            .map(|(name, tools)| connected(name, tools.iter().map(|t| advertised(t)).collect()))
            .collect(),
    );
    registry
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(name: &str, allowed: &[&str], tools: &[&str]) -> RegistryServer {
        RegistryServer {
            name: name.to_string(),
            allowed: allowed.iter().map(|s| s.to_string()).collect(),
            tools: tools.iter().map(|t| advertised(t)).collect(),
            state: ServerState::Unavailable("it was never started".to_string()),
        }
    }

    fn pending(name: &str) -> RegistryServer {
        RegistryServer::pending(name, never_spawned_recipe(), Vec::new(), super::Limits::default())
    }

    #[test]
    fn install_applies_the_configured_narrowing() {
        let registry = McpRegistry::default();
        registry.install(vec![server("fake", &["echo"], &["echo", "ping"])]);
        assert_eq!(registry.tool_names("fake"), vec!["echo".to_string()]);
    }

    #[test]
    fn resolve_names_the_reason_it_refused() {
        let registry = McpRegistry::default();
        let reject = |server: &str, tool: &str| match registry.resolve(server, tool) {
            Resolved::Rejected(message) => message,
            Resolved::Ready(_) => panic!("expected a rejection"),
        };
        assert!(reject("fake", "echo").contains("no MCP server is configured at all"));

        registry.install(vec![server("fake", &["echo"], &["echo", "ping"])]);
        assert!(reject("other", "echo").contains("the configured servers are: fake"));
        assert!(reject("fake", "echo").contains("is not available: it was never started"));

        registry.install(vec![pending("fake")]);
        assert!(reject("fake", "echo").contains("has not been connected yet"));
    }

    #[test]
    fn a_narrowed_away_tool_is_refused_not_merely_hidden_with_a_real_never_connected_handle() {
        let registry = McpRegistry::default();
        let mut entry = connected("fake", vec![advertised("echo"), advertised("ping")]);
        entry.allowed = vec!["echo".to_string()];
        registry.install(vec![entry]);
        assert!(matches!(registry.resolve("fake", "echo"), Resolved::Ready(_)));
        match registry.resolve("fake", "ping") {
            Resolved::Rejected(message) => assert!(message.contains("does not offer"), "{message}"),
            Resolved::Ready(_) => panic!("a narrowed-away tool must never resolve"),
        }
    }

    #[tokio::test]
    async fn ensure_connected_on_an_unavailable_server_never_reaches_a_process() {
        let registry = McpRegistry::default();
        registry.install(vec![RegistryServer::unavailable(
            "broken",
            "no command is configured".to_string(),
            Vec::new(),
        )]);
        let err = registry.ensure_connected("broken").await.expect_err("it stays unavailable");
        assert!(err.contains("'broken' is not available"), "{err}");
        assert!(err.contains("no command is configured"), "{err}");
    }

    #[tokio::test]
    async fn ensure_connected_on_an_unknown_server_says_which_ones_exist() {
        let registry = McpRegistry::default();
        registry.install(vec![pending("fake")]);
        let err = registry.ensure_connected("fkae").await.expect_err("no such server");
        assert!(err.contains("the configured servers are: fake"), "{err}");
    }
}
