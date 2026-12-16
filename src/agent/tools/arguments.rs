use crate::agent::error::ToolError;

pub(crate) fn arguments<A: serde::de::DeserializeOwned>(
    args: serde_json::Value,
) -> Result<A, ToolError> {
    serde_json::from_value(args).map_err(|e| ToolError::InvalidArguments(e.to_string()))
}
