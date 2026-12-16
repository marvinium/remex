use thiserror::Error;

use crate::agent::retry::Cause;

#[derive(Debug, Clone, Error)]
pub enum BackendError {
    #[error("environment variable {0} is not set")]
    MissingApiKey(String),

    #[error("failed to initialize backend: {0}")]
    Init(String),

    #[error("completion request failed: {msg}")]
    Completion { msg: String, cause: Cause, brief: Option<String> },
}

const RETRY_REASON_CHARS: usize = 160;

impl BackendError {
    pub fn completion(msg: impl Into<String>, cause: Cause) -> Self {
        BackendError::Completion { msg: msg.into(), cause, brief: None }
    }

    pub fn with_brief(self, brief: String) -> Self {
        match self {
            BackendError::Completion { msg, cause, .. } => {
                BackendError::Completion { msg, cause, brief: Some(brief) }
            }
            other => other,
        }
    }

    pub fn retry_reason(&self) -> String {
        let raw = match self {
            BackendError::Completion { brief: Some(brief), .. } => brief.clone(),
            BackendError::Completion { msg, .. } => msg.clone(),
            other => other.to_string(),
        };
        let line = raw.split_whitespace().collect::<Vec<_>>().join(" ");
        clip(&crate::agent::redact::redact_text(&line), RETRY_REASON_CHARS)
    }

    pub fn cause(&self) -> Cause {
        match self {
            BackendError::Completion { cause, .. } => *cause,
            BackendError::MissingApiKey(_) => Cause::AuthFailed,
            BackendError::Init(_) => Cause::InvalidRequest,
        }
    }
}

fn clip(text: &str, max_chars: usize) -> String {
    match text.char_indices().nth(max_chars) {
        Some((cut, _)) => format!("{}…", &text[..cut]),
        None => text.to_string(),
    }
}

#[derive(Debug, Error)]
pub enum ToolError {
    #[error("invalid arguments: {0}")]
    InvalidArguments(String),

    #[error("{0}")]
    Execution(String),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_retry_reason_is_one_redacted_line_clipped_to_its_budget() {
        let long = "x".repeat(RETRY_REASON_CHARS + 10);
        let clipped = format!("{}…", "x".repeat(RETRY_REASON_CHARS));
        let key = "sk-abcdefghijklmnopqrstuvwxyz012345";
        let cases = [
            (
                "brief wins",
                BackendError::completion("HTTP 502: noisy", Cause::Connect)
                    .with_brief("502 Bad Gateway: error code: 502".into()),
                "502 Bad Gateway: error code: 502".to_string(),
            ),
            (
                "message without a brief",
                BackendError::completion("upstream\n  fell over", Cause::Connect),
                "upstream fell over".to_string(),
            ),
            (
                "not a completion error",
                BackendError::Init("no client".into()),
                "failed to initialize backend: no client".to_string(),
            ),
            ("clipped", BackendError::completion(long, Cause::Connect), clipped),
        ];
        for (name, err, want) in cases {
            assert_eq!(err.retry_reason(), want, "{name}");
        }
        let secret = BackendError::completion(format!("bad key {key}"), Cause::Connect);
        assert!(!secret.retry_reason().contains(key), "{}", secret.retry_reason());
    }
}
