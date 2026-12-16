pub mod bridge;
pub mod capability_search;
mod docker;
pub mod handler;
pub mod mcp_call;
mod plan;
pub mod registry;
mod result;
mod search;
pub mod server;
mod spawn;

#[cfg(test)]
mod tests;

pub use bridge::{BridgeReply, BridgeRequest, McpBridge, EXECUTABLE_ENV, SOCKET_ENV};
pub use capability_search::{CapabilitySearchTool, CAPABILITY_SEARCH_TOOL_NAME};
pub use handler::RemexClientHandler;
pub use mcp_call::{McpCallTool, MCP_CALL_TOOL_NAME};
pub use plan::{plan_all, PlannedMcp};
pub use registry::{McpRegistry, RegistryServer, ServerState};
pub use server::{Limits, McpCallError};
