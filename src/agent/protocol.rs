use crate::agent::tool::ToolPayload;

pub fn output_limit_error(max_output_tokens: u64) -> String {
    format!("the reply was cut at the {max_output_tokens}-token output limit")
}

#[derive(Debug, Clone)]
pub enum AgentCommand {
    UserMessage(String),
    Continue,
    Interrupt,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AgentEvent {
    TurnStarted,
    TextDelta(String),
    ReasoningDelta(String),
    Received {
        bytes: usize,
    },
    ToolCallStarted {
        id: String,
        name: String,
        summary: String,
        arguments: serde_json::Value,
    },
    ToolCallCompleted {
        id: String,
        summary: String,
        is_error: bool,
        payload: Option<ToolPayload>,
        images: Vec<crate::agent::image::ImageData>,
    },
    TurnCompleted,
    Interrupted,
    Steered {
        text: String,
    },
    SteeringInjected,
    Usage(Box<crate::agent::backend::SessionUsage>),
    ContextWindowLearned {
        window: u64,
    },
    Compacted {
        compacted_messages: usize,
        summary_preview: String,
    },
    Retrying {
        attempt: u32,
        delay_ms: u64,
        reason: Option<String>,
    },
    Notice {
        text: String,
    },
    Error(String),
    LogStopped(String),
    LoopGuard {
        message: String,
        terminating: bool,
    },
    OutputTruncated {
        max_output_tokens: u64,
        tool_call_cut: bool,
    },
}
