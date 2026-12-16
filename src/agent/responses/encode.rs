use std::sync::Arc;

use serde::Serialize;
use serde_json::Value;

use crate::agent::backend::ToolUse;
use crate::agent::backend::{Request, ToolDefinition};
use crate::agent::history::{
    item_call, item_text, raw_arguments, Message, Reply as Held, Stop, UserPart,
};
use crate::agent::image::ImageData;

const CIPHERTEXT: &str = "reasoning.encrypted_content";
const TOOL_CHOICE_NONE: &str = "none";
const EMPTY_OUTPUT: &str = "(empty)";
const USER: &str = "user";

#[derive(Clone, Copy)]
pub(crate) struct Wire<'a> {
    pub(crate) model: &'a str,
    pub(crate) cache_key: Option<&'a str>,
    pub(crate) tool_calls_off: bool,
}

pub(crate) fn body(request: Request<'_>, wire: Wire<'_>) -> Vec<u8> {
    let body = Body {
        model: wire.model,
        instructions: Some(request.system.trim()).filter(|system| !system.is_empty()),
        tool_choice: wire.tool_calls_off.then_some(TOOL_CHOICE_NONE),
        tools: request.tools.iter().map(Tool::from).collect(),
        store: false,
        prompt_cache_key: wire.cache_key,
        stream: true,
        include: [CIPHERTEXT],
        input: items(request.messages, wire.model),
        max_output_tokens: request.max_output_tokens,
    };
    serde_json::to_vec(&body).expect("a body of strings and JSON values always serializes")
}

pub(crate) fn input_items(messages: &[Arc<Message>], model: &str) -> Vec<Value> {
    items(messages, model)
        .iter()
        .map(|item| serde_json::to_value(item).expect("an item always serializes"))
        .collect()
}

fn items<'a>(messages: &'a [Arc<Message>], model: &str) -> Vec<Item<'a>> {
    let mut items = Vec::with_capacity(messages.len());
    for message in messages {
        match &**message {
            Message::User(user) => user_items(&user.parts, &mut items),
            Message::Reply(reply) if reply.model == model && reply.stop != Stop::Aborted => {
                items.extend(reply.items.iter().map(Item::Native));
            }
            Message::Reply(reply) => rebuilt(reply, &mut items),
        }
    }
    items
}

fn user_items<'a>(content: &'a [UserPart], items: &mut Vec<Item<'a>>) {
    let mut parts = Vec::new();
    for part in content {
        match part {
            UserPart::Result { call_id, text, .. } => items.push(Item::Output(CallOutput {
                kind: "function_call_output",
                call_id,
                output: if text.trim().is_empty() { EMPTY_OUTPUT } else { text },
            })),
            UserPart::Text(text) if text.trim().is_empty() => {}
            UserPart::Text(text) => parts.push(Part::Text { text }),
            UserPart::Image(image) => parts.push(image_part(image)),
        }
    }
    if !parts.is_empty() {
        items.push(Item::Input(InputMessage { kind: "message", role: USER, content: parts }));
    }
}

fn image_part(image: &ImageData) -> Part<'_> {
    Part::Image { image_url: format!("data:{};base64,{}", image.media_type.mime(), image.data) }
}

fn rebuilt<'a>(reply: &'a Held, items: &mut Vec<Item<'a>>) {
    for item in &reply.items {
        if let Some(text) = item_text(item).filter(|text| !text.trim().is_empty()) {
            items.push(Item::Rebuilt(Held::text_item(&text)));
        } else if let Some(call) = item_call(item) {
            let raw = ToolUse { arguments: Value::String(raw_arguments(item)), ..call };
            items.push(Item::Rebuilt(Held::call_item(&raw)));
        }
    }
}

#[derive(Serialize)]
struct Body<'a> {
    model: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    instructions: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<&'static str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<Tool<'a>>,
    store: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_key: Option<&'a str>,
    stream: bool,
    include: [&'static str; 1],
    input: Vec<Item<'a>>,
    max_output_tokens: u64,
}

#[derive(Serialize)]
struct Tool<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    name: &'a str,
    parameters: &'a Value,
    strict: bool,
    #[serde(skip_serializing_if = "str::is_empty")]
    description: &'a str,
}

impl<'a> From<&'a ToolDefinition> for Tool<'a> {
    fn from(tool: &'a ToolDefinition) -> Self {
        Tool {
            kind: "function",
            name: &tool.name,
            parameters: &tool.parameters,
            strict: false,
            description: &tool.description,
        }
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum Item<'a> {
    Native(&'a Value),
    Rebuilt(Value),
    Input(InputMessage<'a>),
    Output(CallOutput<'a>),
}

#[derive(Serialize)]
struct InputMessage<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    role: &'static str,
    content: Vec<Part<'a>>,
}

#[derive(Serialize)]
#[serde(tag = "type")]
enum Part<'a> {
    #[serde(rename = "input_text")]
    Text { text: &'a str },
    #[serde(rename = "input_image")]
    Image { image_url: String },
}

#[derive(Serialize)]
struct CallOutput<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    call_id: &'a str,
    output: &'a str,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::agent::backend::FALLBACK_MAX_OUTPUT_TOKENS;
    use crate::agent::history::{Author, UserMessage};

    const MODEL: &str = "m";
    const UNKEYED_BODY: &str = r#"{"model":"local-model","instructions":"be terse","tools":[{"type":"function","name":"read_file","parameters":{"type":"object"},"strict":false,"description":"read a file"}],"store":false,"stream":true,"include":["reasoning.encrypted_content"],"input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}],"max_output_tokens":32768}"#;
    const KEYED_BODY: &str = r#"{"model":"local-model","instructions":"be terse","tools":[{"type":"function","name":"read_file","parameters":{"type":"object"},"strict":false,"description":"read a file"}],"store":false,"prompt_cache_key":"session-7","stream":true,"include":["reasoning.encrypted_content"],"input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}],"max_output_tokens":32768}"#;
    const NO_CALLS_BODY: &str = r#"{"model":"local-model","instructions":"be terse","tool_choice":"none","tools":[{"type":"function","name":"read_file","parameters":{"type":"object"},"strict":false,"description":"read a file"}],"store":false,"prompt_cache_key":"session-7","stream":true,"include":["reasoning.encrypted_content"],"input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}],"max_output_tokens":32768}"#;
    const RAW_REASONING: &str = r#"{"type":"reasoning","id":"rs_1","zeta":1,"summary":[],"encrypted_content":"c1pher","alpha":{"b":2,"a":1}}"#;

    fn result(call: &str, text: &str) -> UserPart {
        UserPart::Result {
            call_id: call.into(),
            name: "read_file".into(),
            text: text.into(),
            is_error: false,
        }
    }

    fn user(parts: Vec<UserPart>) -> Message {
        Message::User(UserMessage { author: Author::User, parts })
    }

    fn text(text: &str) -> UserPart {
        UserPart::Text(text.into())
    }

    fn turn(model: &str, stop: Stop, items: Vec<Value>) -> Message {
        Message::Reply(Held { model: model.into(), items, stop })
    }

    fn native_text(text: &str) -> Value {
        json!({
            "type": "message", "id": "msg_1", "status": "completed", "role": "assistant",
            "content": [{"type": "output_text", "text": text, "annotations": [], "logprobs": []}]
        })
    }

    fn native_call() -> Value {
        json!({
            "type": "function_call", "id": "fc_1", "status": "completed",
            "call_id": "c1", "name": "read_file", "arguments": "{\"path\":\"a\"}"
        })
    }

    fn reasoning_item() -> Value {
        serde_json::from_str(RAW_REASONING).expect("valid JSON")
    }

    fn rebuilt_text(text: &str) -> Value {
        json!({"type": "message", "role": "assistant",
            "content": [{"type": "output_text", "text": text, "annotations": []}]})
    }

    fn rebuilt_call() -> Value {
        json!({"type": "function_call", "call_id": "c1", "name": "read_file",
            "arguments": "{\"path\":\"a\"}"})
    }

    fn user_text(text: &str) -> Value {
        json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": text}]})
    }

    fn rules() -> Vec<(&'static str, Vec<Message>, Vec<Value>)> {
        let output = |call: &str, text: &str| json!({"type": "function_call_output", "call_id": call, "output": text});
        let image = ImageData {
            media_type: crate::agent::image::ImageMediaType::Png,
            data: "AAAA".into(),
            width: 1,
            height: 1,
            bytes: 3,
            name: "a.png".into(),
        };
        vec![
            (
                "each tool result is its own item, written before the user's other parts",
                vec![user(vec![text("see"), result("c1", "one"), result("c2", "two")])],
                vec![output("c1", "one"), output("c2", "two"), user_text("see")],
            ),
            (
                "a blank result goes out as empty",
                vec![user(vec![result("c1", "  ")])],
                vec![output("c1", EMPTY_OUTPUT)],
            ),
            (
                "text and images form one user message with an image as a data URL",
                vec![user(vec![text("look"), UserPart::Image(image)])],
                vec![json!({"type": "message", "role": "user", "content": [
                    {"type": "input_text", "text": "look"},
                    {"type": "input_image", "image_url": "data:image/png;base64,AAAA"}
                ]})],
            ),
            (
                "blank user text is skipped and a message left with no parts writes no item",
                vec![user(vec![text(" \n")])],
                vec![],
            ),
            (
                "a note goes out as user text",
                vec![Message::note("<remex:stopped>")],
                vec![user_text("<remex:stopped>")],
            ),
            (
                "a reply from the requests model goes back as its items, in order",
                vec![turn(
                    MODEL,
                    Stop::Done,
                    vec![reasoning_item(), native_text("hi"), native_call()],
                )],
                vec![reasoning_item(), native_text("hi"), native_call()],
            ),
            (
                "a truncated reply from the requests model goes back as its items too",
                vec![turn(MODEL, Stop::Truncated, vec![native_text("cut")])],
                vec![native_text("cut")],
            ),
            (
                "a reply built from text and a call writes their canonical items",
                vec![Message::Reply(Held {
                    items: vec![
                        Held::text_item("hi"),
                        Held::call_item(&crate::agent::backend::ToolUse {
                            id: "c1".into(),
                            name: "read_file".into(),
                            arguments: json!({"path": "a"}),
                        }),
                    ],
                    ..Held::said(MODEL, "")
                })],
                vec![rebuilt_text("hi"), rebuilt_call()],
            ),
            (
                "a rebuilt call with unparsable arguments sends their raw text",
                vec![turn(
                    "other",
                    Stop::Done,
                    vec![json!({"type": "function_call", "id": "fc_1", "call_id": "c1",
                        "name": "read_file", "arguments": "{\"path\": a"})],
                )],
                vec![json!({"type": "function_call", "call_id": "c1", "name": "read_file",
                    "arguments": "{\"path\": a"})],
            ),
            (
                "a reply from another model is rebuilt from its text and calls alone",
                vec![turn(
                    "other",
                    Stop::Done,
                    vec![reasoning_item(), native_text("hi"), native_call()],
                )],
                vec![rebuilt_text("hi"), rebuilt_call()],
            ),
            (
                "an aborted reply is rebuilt as its text alone and blank text writes nothing",
                vec![turn(
                    MODEL,
                    Stop::Aborted,
                    vec![reasoning_item(), native_text("partial"), Held::text_item(" ")],
                )],
                vec![rebuilt_text("partial")],
            ),
            (
                "a result follows its call whatever the message before it",
                vec![
                    turn(MODEL, Stop::Done, vec![native_call()]),
                    user(vec![result("c1", "kept"), text("again")]),
                ],
                vec![native_call(), output("c1", "kept"), user_text("again")],
            ),
        ]
    }

    fn history() -> Vec<Arc<Message>> {
        rules().into_iter().flat_map(|(_, messages, _)| messages).map(Arc::new).collect()
    }

    #[test]
    fn each_history_rule_writes_its_items() {
        for (rule, messages, expected) in rules() {
            let messages: Vec<Arc<Message>> = messages.into_iter().map(Arc::new).collect();
            assert_eq!(input_items(&messages, MODEL), expected, "{rule}");
        }
    }

    #[test]
    fn the_input_for_each_prefix_of_a_history_is_a_byte_prefix_of_the_input_for_the_whole() {
        let history = history();
        let bytes = |messages: &[Arc<Message>]| {
            serde_json::to_string(&items(messages, MODEL)).expect("items serialize")
        };
        let whole = bytes(&history);
        for end in 0..=history.len() {
            let prefix = bytes(&history[..end]);
            let open = prefix.strip_suffix(']').expect("an array");
            assert!(whole.starts_with(open), "prefix of {end} messages: {prefix}");
        }
    }

    #[test]
    fn a_native_item_goes_back_byte_identical() {
        let messages = [Arc::new(turn(MODEL, Stop::Done, vec![reasoning_item()]))];
        let request = Request { system: "", messages: &messages, tools: &[], max_output_tokens: 1 };
        let wire = Wire { model: MODEL, cache_key: None, tool_calls_off: false };
        let body = String::from_utf8(body(request, wire)).expect("UTF-8");
        assert!(body.contains(&format!(r#""input":[{RAW_REASONING}]"#)), "{body}");
    }

    fn pinned(cache_key: Option<&str>, tool_calls_off: bool) -> String {
        let messages = [Arc::new(Message::user("hi"))];
        let tools = [ToolDefinition {
            name: "read_file".into(),
            description: "read a file".into(),
            parameters: json!({"type": "object"}),
        }];
        let request = Request {
            system: "be terse",
            messages: &messages,
            tools: &tools,
            max_output_tokens: FALLBACK_MAX_OUTPUT_TOKENS,
        };
        let wire = Wire { model: "local-model", cache_key, tool_calls_off };
        String::from_utf8(body(request, wire)).expect("UTF-8")
    }

    #[test]
    fn the_body_for_each_wire_setting_is_pinned() {
        assert_eq!(pinned(None, false), UNKEYED_BODY);
        assert_eq!(pinned(Some("session-7"), false), KEYED_BODY);
        assert_eq!(pinned(Some("session-7"), true), NO_CALLS_BODY);
    }

    #[test]
    fn blank_instructions_and_an_empty_tool_list_are_omitted_and_a_blank_description_too() {
        let tools = [ToolDefinition {
            name: "t".into(),
            description: String::new(),
            parameters: json!({}),
        }];
        let messages = [Arc::new(Message::user("hi"))];
        let wire = Wire { model: MODEL, cache_key: None, tool_calls_off: false };
        let encode = |tools: &[ToolDefinition]| {
            let request =
                Request { system: " \n", messages: &messages, tools, max_output_tokens: 1 };
            serde_json::from_slice::<Value>(&body(request, wire)).expect("JSON")
        };
        let bare = encode(&[]);
        assert!(bare.get("instructions").is_none() && bare.get("tools").is_none(), "{bare}");
        let described = encode(&tools);
        assert_eq!(
            described["tools"],
            json!([{"type": "function", "name": "t", "parameters": {}, "strict": false}])
        );
    }

    #[test]
    fn instructions_are_trimmed() {
        let messages = [Arc::new(Message::user("hi"))];
        let request = Request {
            system: "\n be terse \n",
            messages: &messages,
            tools: &[],
            max_output_tokens: 1,
        };
        let wire = Wire { model: MODEL, cache_key: None, tool_calls_off: false };
        let body: Value = serde_json::from_slice(&body(request, wire)).expect("JSON");
        assert_eq!(body["instructions"], "be terse");
    }
}
