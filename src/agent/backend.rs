use std::sync::Arc;

use crate::agent::error::BackendError;
use crate::agent::history::Message;
pub use crate::agent::history::SessionUsage;
pub use crate::agent::stream::{BackendStream, Finish, Live, Turn};
use async_trait::async_trait;

pub const FALLBACK_MAX_OUTPUT_TOKENS: u64 = 32_768;

pub fn input_items(messages: &[Arc<Message>], model: &str) -> Vec<serde_json::Value> {
    crate::agent::responses::encode::input_items(messages, model)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolUse {
    pub id: String,
    pub name: String,
    pub arguments: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolResult {
    pub id: String,
    pub content: String,
    pub is_error: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
}

#[derive(Clone, Copy)]
pub struct Request<'a> {
    pub system: &'a str,
    pub messages: &'a [Arc<Message>],
    pub tools: &'a [ToolDefinition],
    pub max_output_tokens: u64,
}

#[async_trait]
pub trait CompletionBackend: Send + Sync {
    async fn stream(&self, request: Request<'_>) -> Result<BackendStream, BackendError>;

    fn model_name(&self) -> &str;

    fn window_key(&self) -> String {
        self.model_name().to_string()
    }

    fn max_output_tokens(&self) -> u64 {
        FALLBACK_MAX_OUTPUT_TOKENS
    }

    fn with_cache_key(&self, _key: &str) -> Option<std::sync::Arc<dyn CompletionBackend>> {
        None
    }

    fn without_tool_calls(&self) -> Option<std::sync::Arc<dyn CompletionBackend>> {
        None
    }
}
