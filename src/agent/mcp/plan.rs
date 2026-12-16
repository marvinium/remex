use std::path::Path;

use super::registry::RegistryServer;
use super::server::Limits;
use super::spawn::SpawnRecipe;
use crate::agent::config::McpConfig;

#[derive(Default)]
pub struct PlannedMcp {
    pub servers: Vec<RegistryServer>,
    pub warnings: Vec<String>,
}

pub fn plan_all<F>(mcp: &McpConfig, project_root: &Path, get_env: F, limits: Limits) -> PlannedMcp
where
    F: Fn(&str) -> Option<String>,
{
    let mut out = PlannedMcp::default();
    for (name, server) in &mcp.servers {
        match SpawnRecipe::from_config_with_env(server, project_root, &get_env) {
            Ok((recipe, recipe_warnings)) => {
                out.warnings.extend(
                    recipe_warnings.into_iter().map(|w| format!("MCP server '{name}': {w}")),
                );
                out.servers.push(RegistryServer::pending(
                    name,
                    recipe,
                    server.tools.clone(),
                    limits,
                ));
            }
            Err(message) => {
                out.warnings.push(format!("MCP server '{name}' was not started: {message}"));
                out.servers.push(RegistryServer::unavailable(name, message, server.tools.clone()));
            }
        }
    }
    out
}
