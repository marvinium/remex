use std::path::Path;

use crate::agent::config::Config;
use crate::agent::tool::ToolSet;

#[derive(Default)]
pub struct McpStartup {
    pub warnings: Vec<String>,
    registry: crate::agent::mcp::McpRegistry,
    callable: bool,
}

impl McpStartup {
    #[cfg(test)]
    pub(crate) fn registry(&self) -> &crate::agent::mcp::McpRegistry {
        &self.registry
    }

    pub fn open_bridge(
        &self,
        executable: impl FnOnce() -> std::path::PathBuf,
    ) -> Option<std::io::Result<crate::agent::mcp::McpBridge>> {
        self.callable
            .then(|| crate::agent::mcp::McpBridge::open(self.registry.clone(), executable()))
    }

    pub async fn shutdown(&self) {
        for server in self.registry.snapshot() {
            if let crate::agent::mcp::ServerState::Connected(handle) = server.state {
                handle.shutdown().await;
            }
        }
    }
}

pub async fn start_mcp(tools: &mut ToolSet, config: &Config, project_root: &Path) -> McpStartup {
    let planned = crate::agent::mcp::plan_all(
        &config.mcp,
        project_root,
        |name| std::env::var(name).ok(),
        crate::agent::mcp::Limits::default(),
    );

    let registry = crate::agent::mcp::McpRegistry::default();
    registry.install(planned.servers);

    tools.insert(std::sync::Arc::new(crate::agent::mcp::CapabilitySearchTool::new(
        registry.clone(),
    )));
    let callable = !config.mcp.servers.is_empty();
    if callable {
        tools.insert(std::sync::Arc::new(crate::agent::mcp::McpCallTool::new(registry.clone())));
    }

    McpStartup { warnings: planned.warnings, registry, callable }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::config::{McpConfig, McpServerConfig};

    fn fixed_tool_names(tools: &ToolSet) -> Vec<String> {
        tools.iter().map(|t| t.name().to_string()).collect()
    }

    fn section(name: &str) -> McpConfig {
        let mut mcp = McpConfig::default();
        mcp.servers.insert(
            name.to_string(),
            McpServerConfig {
                command: Some("npx".to_string()),
                args: vec!["-y".to_string(), "@modelcontextprotocol/server-github".to_string()],
                ..McpServerConfig::default()
            },
        );
        mcp
    }

    #[tokio::test]
    async fn an_empty_section_touches_nothing_and_registers_no_mcp_call() {
        let project = tempfile::tempdir().unwrap();
        let config = Config::default();
        let mut tools = ToolSet::new();

        let started = start_mcp(&mut tools, &config, project.path()).await;
        assert!(started.warnings.is_empty(), "{:?}", started.warnings);
        assert_eq!(fixed_tool_names(&tools), ["capability_search"]);
        assert!(started.registry().snapshot().is_empty());
        assert!(started.open_bridge(|| "remex".into()).is_none(), "no server, no socket");
    }

    #[tokio::test]
    async fn a_configured_server_is_registered_but_its_process_and_handshake_wait_for_first_use() {
        let project = tempfile::tempdir().unwrap();
        let config = Config { mcp: section("github"), ..Config::default() };
        let mut tools = ToolSet::new();

        let started = start_mcp(&mut tools, &config, project.path()).await;
        assert_eq!(fixed_tool_names(&tools), ["capability_search", "mcp_call"]);
        let servers = started.registry().snapshot();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].name, "github");
        assert!(matches!(servers[0].state, crate::agent::mcp::ServerState::NotConnected(_)));
    }

    #[tokio::test]
    async fn the_shell_bridge_opens_exactly_when_mcp_call_is_registered() {
        let project = tempfile::tempdir().unwrap();
        let config = Config { mcp: section("github"), ..Config::default() };
        let started = start_mcp(&mut ToolSet::new(), &config, project.path()).await;
        let bridge = started.open_bridge(|| "remex".into()).expect("a server is configured");
        let bridge = bridge.expect("the socket binds");
        assert!(bridge.path().exists());
        let servers = started.registry().snapshot();
        assert!(matches!(servers[0].state, crate::agent::mcp::ServerState::NotConnected(_)));
    }
}
