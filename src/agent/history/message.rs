use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::agent::backend::ToolUse;
use crate::agent::image::ImageData;

const TYPE: &str = "type";
const MESSAGE: &str = "message";
const FUNCTION_CALL: &str = "function_call";
const OUTPUT_TEXT: &str = "output_text";
const ASSISTANT: &str = "assistant";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "snake_case")]
pub enum Message {
    User(UserMessage),
    Reply(Reply),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UserMessage {
    pub author: Author,
    pub parts: Vec<UserPart>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Author {
    User,
    Note,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UserPart {
    Text(String),
    Image(ImageData),
    Result { call_id: String, name: String, text: String, is_error: bool },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Reply {
    pub model: String,
    pub items: Vec<Value>,
    pub stop: Stop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stop {
    Done,
    Truncated,
    Aborted,
}

impl Message {
    pub fn user(text: impl Into<String>) -> Self {
        Self::User(UserMessage { author: Author::User, parts: vec![UserPart::Text(text.into())] })
    }

    pub fn note(text: impl Into<String>) -> Self {
        Self::User(UserMessage { author: Author::Note, parts: vec![UserPart::Text(text.into())] })
    }

    pub fn as_user(&self) -> Option<&UserMessage> {
        match self {
            Self::User(user) => Some(user),
            Self::Reply(_) => None,
        }
    }
}

impl UserMessage {
    pub fn texts(&self) -> impl Iterator<Item = &str> {
        self.parts.iter().filter_map(|part| match part {
            UserPart::Text(text) => Some(text.as_str()),
            UserPart::Image(_) | UserPart::Result { .. } => None,
        })
    }
}

impl Reply {
    pub fn said(model: impl Into<String>, text: &str) -> Self {
        Self { model: model.into(), items: vec![Self::text_item(text)], stop: Stop::Done }
    }

    pub fn text_item(text: &str) -> Value {
        json!({TYPE: MESSAGE, "role": ASSISTANT,
            "content": [{TYPE: OUTPUT_TEXT, "text": text, "annotations": []}]})
    }

    pub fn call_item(call: &ToolUse) -> Value {
        let arguments = arguments_text(&call.arguments);
        json!({TYPE: FUNCTION_CALL, "call_id": call.id, "name": call.name, "arguments": arguments})
    }

    pub fn text(&self) -> String {
        self.items.iter().filter_map(item_text).collect()
    }

    pub fn calls(&self) -> Vec<ToolUse> {
        self.items.iter().filter_map(item_call).collect()
    }
}

pub(crate) fn item_text(item: &Value) -> Option<String> {
    (kind(item) == Some(MESSAGE)).then(|| part_texts(item, "content").concat())
}

pub(crate) fn item_call(item: &Value) -> Option<ToolUse> {
    if kind(item) != Some(FUNCTION_CALL) {
        return None;
    }
    let text = |key: &str| item.get(key).and_then(Value::as_str).unwrap_or_default().to_owned();
    let arguments = match item.get("arguments") {
        Some(Value::String(raw)) => arguments_of(raw),
        Some(Value::Object(arguments)) => Value::Object(arguments.clone()),
        _ => Value::Object(Map::new()),
    };
    Some(ToolUse { id: text("call_id"), name: text("name"), arguments })
}

pub(crate) fn raw_arguments(item: &Value) -> String {
    match item.get("arguments") {
        Some(Value::Null) | None => String::new(),
        Some(arguments) => arguments_text(arguments),
    }
}

pub(crate) fn arguments_text(arguments: &Value) -> String {
    match arguments {
        Value::String(raw) => raw.clone(),
        arguments => arguments.to_string(),
    }
}

pub(crate) fn part_texts<'a>(item: &'a Value, key: &str) -> Vec<&'a str> {
    let parts = item.get(key).and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    parts
        .iter()
        .filter_map(|part| {
            let text = |key: &str| part.get(key).and_then(Value::as_str);
            text("text").or_else(|| text("refusal"))
        })
        .filter(|text| !text.is_empty())
        .collect()
}

fn kind(item: &Value) -> Option<&str> {
    item.get(TYPE).and_then(Value::as_str)
}

fn arguments_of(raw: &str) -> Value {
    if raw.trim().is_empty() {
        return Value::Object(Map::new());
    }
    match serde_json::from_str::<Value>(raw) {
        Ok(Value::Object(arguments)) => Value::Object(arguments),
        Ok(Value::Null) => Value::Object(Map::new()),
        Ok(Value::String(inner)) => match serde_json::from_str::<Value>(&inner) {
            Ok(Value::Object(arguments)) => Value::Object(arguments),
            _ => Value::String(raw.to_owned()),
        },
        _ => Value::String(raw.to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(arguments: Value) -> Value {
        json!({"type": "function_call", "id": "fc_1", "call_id": "c1", "name": "read",
            "arguments": arguments, "status": "completed"})
    }

    #[test]
    fn a_calls_arguments_read_as_an_object_or_as_their_raw_text_when_they_are_not_one() {
        let cases = [
            ("an object in a string", json!("{\"path\":\"a\"}"), json!({"path": "a"})),
            ("an object", json!({"path": "a"}), json!({"path": "a"})),
            ("an empty string", json!(""), json!({})),
            ("null", Value::Null, json!({})),
            (
                "a string holding an object",
                json!("\"{\\\"path\\\":\\\"a\\\"}\""),
                json!({"path": "a"}),
            ),
            ("broken JSON", json!("{\"path\": a"), json!("{\"path\": a")),
            ("an array", json!("[1]"), json!("[1]")),
        ];
        for (label, arguments, expected) in cases {
            let reply = Reply { model: "m".into(), items: vec![call(arguments)], stop: Stop::Done };
            let calls = reply.calls();
            assert_eq!(calls.len(), 1, "{label}");
            assert_eq!(calls[0].arguments, expected, "{label}");
            assert_eq!((calls[0].id.as_str(), calls[0].name.as_str()), ("c1", "read"), "{label}");
        }
    }

    #[test]
    fn the_text_of_a_reply_joins_its_message_items_and_skips_everything_else() {
        let reply = Reply {
            model: "m".into(),
            items: vec![
                json!({"type": "reasoning", "summary": [{"type": "summary_text", "text": "hm"}]}),
                Reply::text_item("I can't "),
                json!({"type": "message", "content": [{"type": "refusal", "refusal": "help."}]}),
                call(json!("{}")),
            ],
            stop: Stop::Done,
        };
        assert_eq!(reply.text(), "I can't help.");
    }

    #[test]
    fn canonical_items_are_the_shapes_the_wire_takes_without_an_id_or_a_status() {
        let call =
            ToolUse { id: "c1".into(), name: "read".into(), arguments: json!({"path": "a"}) };
        assert_eq!(
            Reply::call_item(&call).to_string(),
            r#"{"type":"function_call","call_id":"c1","name":"read","arguments":"{\"path\":\"a\"}"}"#
        );
        let raw = ToolUse { arguments: json!("{\"path\": a"), ..call };
        assert_eq!(Reply::call_item(&raw)["arguments"], "{\"path\": a");
        assert_eq!(
            Reply::text_item("hi").to_string(),
            r#"{"type":"message","role":"assistant","content":[{"type":"output_text","text":"hi","annotations":[]}]}"#
        );
    }

    #[test]
    fn a_canonical_call_reads_back_as_the_call_it_was_built_from() {
        let call =
            ToolUse { id: "c1".into(), name: "read".into(), arguments: json!({"path": "a"}) };
        let reply =
            Reply { model: "m".into(), items: vec![Reply::call_item(&call)], stop: Stop::Done };
        assert_eq!(reply.calls(), vec![call]);
    }
}
