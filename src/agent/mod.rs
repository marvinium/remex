mod agent_loop;
mod agents;
mod backend;
mod backend_factory;
mod compaction;
mod compactor;
mod config;
pub mod debug_log;
mod dispatch;
mod entries;
mod error;
pub(crate) mod fnv;
mod handle;
mod history;
pub mod image;
mod injection;
mod login_shell;
pub mod loop_guard;
pub mod mcp;
pub mod mcp_startup;
pub(crate) mod mention;
pub mod model_catalog;
mod openai;
pub mod outcome;
pub mod output;
mod partial;
mod prompt;
mod protocol;
pub mod redact;
mod responses;
mod result_file;
mod resume;
pub mod retry;
mod scripted;
mod session;
mod skills;
mod stream;
mod system_prompt;
#[cfg(test)]
mod tests;
mod tool;
mod tool_batch;
mod tool_summary;
mod tools;
mod transcript;
mod turn;
pub mod upgrade;
pub(crate) mod wall_clock;

pub use backend::{
    input_items, BackendStream, CompletionBackend, Finish, Live, Request, SessionUsage,
    ToolDefinition, ToolResult, ToolUse, Turn, FALLBACK_MAX_OUTPUT_TOKENS,
};
pub use backend_factory::{build_backend, install_tls_provider};
pub use config::{user_config_path, ApiKey, Config, Endpoint, KeyOrigin, McpServerConfig};
pub use debug_log::{debug_log, LOG_ENV};
pub use error::{BackendError, ToolError};
pub use handle::{AgentCommands, AgentConfig, AgentEvents, AgentHandle};
pub use history::{
    Author, Failure, Halt, History, Message, Reopened, Reply, SessionLog, Sessions, Stop, Usage,
    UserMessage, UserPart,
};
pub use image::ImageData;
pub use injection::{escape_block_body, framed_block};
pub use login_shell::LOGIN_SHELL_TIMEOUT;
pub use loop_guard::{CallObservation, LoopGuard};
pub use mcp_startup::start_mcp;
pub use model_catalog::{
    default_model as default_model_from_catalog, fetch as fetch_model_catalog, StatedWindows,
};
pub use prompt::build_system_prompt;
pub use protocol::{output_limit_error, AgentCommand, AgentEvent};
pub use resume::resume;
pub use scripted::{ScriptItem, ScriptedBackend, TEST_SCRIPT_ENV};
pub use system_prompt::SYSTEM_PROMPT;
pub use tool::{FileEdit, Tool, ToolContext, ToolOutput, ToolPayload, ToolSet, WriteAction};
pub use tool_batch::{DISPATCH_MAX_CONCURRENCY, INTERRUPTED_BY_USER, INTERRUPTED_PARTIAL_HEADING};
pub(crate) use tools::process;
pub use tools::{builtin_tools, ReadTool, ShellTool, WriteTool, SHELL_TOOL_NAME};
pub use transcript::{transcript, Reprinted};
