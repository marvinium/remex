use serde_json::{json, Value};

use super::failure;
use super::reply::{Event, Part, Piece};
use crate::agent::backend::{Finish, Live};
use crate::agent::history::{item_call, part_texts, Reply, Usage};

const COMPLETED: &str = "completed";
const INCOMPLETE: &str = "incomplete";
const FAILED: &str = "failed";
const CANCELLED: &str = "cancelled";
const MAX_OUTPUT_TOKENS: &str = "max_output_tokens";
const CONTENT_FILTER: &str = "content_filter";
const SUMMARY_SEPARATOR: &str = "\n\n";

pub(crate) const INCOMPLETE_BECAUSE: &str = "incomplete: ";
pub(crate) const NO_REASON: &str = "no reason given";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Message,
    Reasoning,
    Call,
    Other,
}

impl Kind {
    fn of(item: &Value) -> Self {
        match text_at(item, "type") {
            Some("message") => Self::Message,
            Some("reasoning") => Self::Reasoning,
            Some("function_call") => Self::Call,
            _ => Self::Other,
        }
    }

    fn live(self, text: String) -> Event {
        match self {
            Self::Message => Event::Live(Live::Text(text)),
            _ => Event::Live(Live::Reasoning(text)),
        }
    }
}

struct Item {
    at: Option<usize>,
    id: Option<String>,
    kind: Kind,
    announced: Value,
    streamed: String,
    arguments: String,
    closed: bool,
    piece: Option<Piece>,
}

impl Item {
    fn new(at: Option<usize>, announced: Value) -> Self {
        Self {
            at,
            id: item_id(&announced).map(str::to_owned),
            kind: Kind::of(&announced),
            announced,
            streamed: String::new(),
            arguments: String::new(),
            closed: false,
            piece: None,
        }
    }
}

pub(crate) struct Decoder {
    tag: &'static str,
    items: Vec<Item>,
    ended: bool,
}

impl Decoder {
    pub(crate) fn new(tag: &'static str) -> Self {
        Self { tag, items: Vec::new(), ended: false }
    }

    pub(crate) fn decode(&mut self, payload: &str) -> Vec<Event> {
        let mut events = Vec::new();
        match serde_json::from_str::<Value>(payload) {
            Ok(frame) if !self.ended => self.read(frame, &mut events),
            Ok(_) => crate::dbglog!(self.tag, "after the terminal event, ignored"),
            Err(_) => crate::dbglog!(
                self.tag,
                "not JSON, ignored: {}",
                crate::agent::debug_log::trim(payload)
            ),
        }
        if events.is_empty() {
            events.push(Event::Live(Live::Progress { bytes: 0 }));
        }
        events
    }

    fn read(&mut self, frame: Value, events: &mut Vec<Event>) {
        let kind = text_at(&frame, "type").unwrap_or_default().to_owned();
        let errored = frame.get("error").is_some_and(|error| !error.is_null());
        if errored || kind == "error" {
            events.push(Event::Failed(failure::from_stream_payload(&frame)));
            return;
        }
        if let Some(status) = failed_status(&kind, &frame) {
            events.push(Event::Failed(failure::from_ended_response(&frame, status)));
            return;
        }
        match kind.as_str() {
            "response.output_item.added" => {
                let at = output_index(&frame);
                if let Some(item) = frame.get("item").filter(|item| item.is_object()) {
                    if self.known(at, item).is_none() {
                        self.items.push(Item::new(at, item.clone()));
                    }
                }
            }
            "response.output_text.delta" | "response.refusal.delta" => {
                self.delta(&frame, Kind::Message, events);
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                self.delta(&frame, Kind::Reasoning, events);
            }
            "response.reasoning_summary_part.added" => self.summary_part(&frame, events),
            "response.function_call_arguments.delta" => self.arguments(&frame, events),
            "response.output_item.done" => self.done(frame, events),
            "response.completed" | "response.incomplete" => self.terminal(&kind, frame, events),
            _ => crate::dbglog!(self.tag, "unmapped {}", kind),
        }
    }

    fn find(&self, frame: &Value, kind: Kind) -> Option<usize> {
        let index = output_index(frame);
        let id = frame
            .pointer("/item/id")
            .or_else(|| frame.get("item_id"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty());
        let by_index = index.and_then(|at| self.items.iter().rposition(|item| item.at == Some(at)));
        let by_id =
            || id.and_then(|id| self.items.iter().rposition(|i| i.id.as_deref() == Some(id)));
        let by_kind = || {
            let unkeyed = index.is_none() && id.is_none();
            let open = |item: &Item| !item.closed && item.kind == kind;
            unkeyed.then(|| self.items.iter().rposition(open)).flatten()
        };
        by_index.or_else(by_id).or_else(by_kind)
    }

    fn open(&mut self, frame: &Value, kind: Kind) -> usize {
        if let Some(found) = self.find(frame, kind) {
            return found;
        }
        let mut item = json!({"type": if kind == Kind::Message { "message" } else { "reasoning" }});
        if let Some(id) = text_at(frame, "item_id") {
            item["id"] = json!(id);
        }
        self.items.push(Item::new(output_index(frame), item));
        self.items.len() - 1
    }

    fn delta(&mut self, frame: &Value, kind: Kind, events: &mut Vec<Event>) {
        let Some(delta) = text_at(frame, "delta").filter(|delta| !delta.is_empty()) else {
            return;
        };
        let found = self.open(frame, kind);
        let item = &mut self.items[found];
        if !item.closed && item.kind == kind {
            item.streamed.push_str(delta);
            events.push(kind.live(delta.to_owned()));
        }
    }

    fn summary_part(&mut self, frame: &Value, events: &mut Vec<Event>) {
        let found = self.open(frame, Kind::Reasoning);
        let item = &mut self.items[found];
        if !item.closed && item.kind == Kind::Reasoning && !item.streamed.is_empty() {
            item.streamed.push_str(SUMMARY_SEPARATOR);
            events.push(Event::Live(Live::Reasoning(SUMMARY_SEPARATOR.to_owned())));
        }
    }

    fn arguments(&mut self, frame: &Value, events: &mut Vec<Event>) {
        let delta = text_at(frame, "delta").unwrap_or_default();
        if let Some(item) = self.find(frame, Kind::Call).map(|found| &mut self.items[found]) {
            if !item.closed && item.kind == Kind::Call {
                item.arguments.push_str(delta);
            }
        }
        events.push(Event::Live(Live::Progress { bytes: delta.len() }));
    }

    fn done(&mut self, mut frame: Value, events: &mut Vec<Event>) {
        let Some(item) = frame.get_mut("item").filter(|item| item.is_object()).map(Value::take)
        else {
            return;
        };
        let kind = Kind::of(&item);
        let found = self.find(&frame, kind).filter(|found| self.items[*found].kind == kind);
        let found = match found.or_else(|| self.known(output_index(&frame), &item)) {
            Some(found) if self.items[found].closed => return,
            Some(found) => found,
            None => {
                self.items.push(Item::new(output_index(&frame), item.clone()));
                self.items.len() - 1
            }
        };
        self.close(found, item, events);
    }

    fn close(&mut self, found: usize, mut item: Value, events: &mut Vec<Event>) {
        let slot = &mut self.items[found];
        slot.closed = true;
        slot.id = slot.id.take().or_else(|| item_id(&item).map(str::to_owned));
        slot.piece = match slot.kind {
            Kind::Message | Kind::Reasoning => {
                let stated = stated_text(slot.kind, &item);
                let text = if stated.is_empty() { slot.streamed.clone() } else { stated.clone() };
                if slot.streamed.is_empty() && !text.is_empty() {
                    events.push(slot.kind.live(text.clone()));
                }
                Some(Piece::Item(match slot.kind {
                    Kind::Message if stated.is_empty() && !text.is_empty() => {
                        item["content"] = Reply::text_item(&text)["content"].take();
                        item
                    }
                    Kind::Message => item,
                    _ => normalized(item),
                }))
            }
            Kind::Call => call_item(slot, item).map(|(item, finished)| match finished {
                true => Piece::Item(item),
                false => Piece::Cut(item_call(&item).expect("a call item reads as a call")),
            }),
            Kind::Other => None,
        };
    }

    fn close_unfinished(&mut self, found: usize) {
        let slot = &mut self.items[found];
        slot.closed = true;
        let text = slot.streamed.clone();
        slot.piece = match slot.kind {
            Kind::Message if !text.is_empty() => Some(Piece::Item(Reply::text_item(&text))),
            Kind::Call => call_item(slot, slot.announced.clone())
                .and_then(|(item, _)| item_call(&item))
                .map(Piece::Cut),
            _ => None,
        };
    }

    fn known(&self, at: Option<usize>, item: &Value) -> Option<usize> {
        let kind = Kind::of(item);
        let id = item_id(item);
        let call = call_id(item).filter(|_| kind == Kind::Call);
        self.items.iter().position(|slot| {
            slot.kind == kind
                && (call.is_some() && call == call_id(&slot.announced)
                    || match (id, slot.id.as_deref()) {
                        (Some(id), Some(known)) => id == known,
                        _ => at.is_some() && slot.at == at,
                    })
        })
    }

    fn terminal(&mut self, kind: &str, mut frame: Value, events: &mut Vec<Event>) {
        self.ended = true;
        let mut response = frame.get_mut("response").map(Value::take).unwrap_or_default();
        let incomplete =
            kind == "response.incomplete" || text_at(&response, "status") == Some(INCOMPLETE);
        let output = match response.get_mut("output").map(Value::take) {
            Some(Value::Array(output)) => output,
            _ => Vec::new(),
        };
        for (index, item) in output.into_iter().enumerate().filter(|(_, item)| item.is_object()) {
            let found = match self.known(Some(index), &item) {
                Some(found) => found,
                None => {
                    self.items.push(Item::new(Some(index), item.clone()));
                    self.items.len() - 1
                }
            };
            let slot = &mut self.items[found];
            slot.at = slot.at.or(Some(index));
            if !slot.closed {
                self.close(found, item, events);
            }
        }
        for found in 0..self.items.len() {
            if !self.items[found].closed {
                self.close_unfinished(found);
            }
        }
        let parts = self
            .items
            .iter_mut()
            .filter_map(|item| Some(Event::Part(Part { piece: item.piece.take()?, at: item.at })));
        events.extend(parts);
        if let Some(usage) = response.get("usage").filter(|usage| usage.is_object()) {
            events.push(Event::Usage(usage_of(usage)));
        }
        events.push(Event::Ended(finish_reason(incomplete, &response)));
    }
}

fn failed_status<'a>(kind: &str, frame: &'a Value) -> Option<&'a str> {
    match kind {
        "response.failed" => Some(FAILED),
        "response.cancelled" => Some(CANCELLED),
        "response.completed" | "response.incomplete" => frame
            .pointer("/response/status")
            .and_then(Value::as_str)
            .filter(|status| [FAILED, CANCELLED].contains(status)),
        _ => None,
    }
}

fn call_item(slot: &Item, mut item: Value) -> Option<(Value, bool)> {
    let name = [&item, &slot.announced]
        .into_iter()
        .find_map(|stated| text_at(stated, "name"))
        .filter(|name| !name.is_empty())?
        .to_owned();
    let id = [text_at(&item, "call_id"), text_at(&slot.announced, "call_id"), item_id(&item)]
        .into_iter()
        .chain([slot.id.as_deref()])
        .flatten()
        .find(|id| !id.is_empty())
        .unwrap_or_default()
        .to_owned();
    let finished = text_at(&item, "status").is_none_or(|status| status == COMPLETED);
    let stated = match item.get("arguments") {
        Some(Value::String(arguments)) => !arguments.is_empty(),
        Some(Value::Object(_)) => true,
        _ => false,
    };
    if !stated {
        item["arguments"] = json!(slot.arguments);
    }
    if text_at(&item, "call_id") != Some(id.as_str()) {
        item["call_id"] = json!(id);
    }
    if text_at(&item, "name") != Some(name.as_str()) {
        item["name"] = json!(name);
    }
    Some((item, finished))
}

fn normalized(item: Value) -> Value {
    let texts = part_texts(&item, "content");
    if texts.is_empty() {
        return item;
    }
    let summary: Vec<Value> =
        texts.into_iter().map(|text| json!({"type": "summary_text", "text": text})).collect();
    let mut kept = json!({"type": "reasoning"});
    if let Some(id) = item.get("id") {
        kept["id"] = id.clone();
    }
    kept["content"] = item["content"].clone();
    kept["summary"] = Value::Array(summary);
    kept
}

fn stated_text(kind: Kind, item: &Value) -> String {
    if kind == Kind::Message {
        return part_texts(item, "content").concat();
    }
    let summary = part_texts(item, "summary");
    let parts = if summary.is_empty() { part_texts(item, "content") } else { summary };
    parts.join(SUMMARY_SEPARATOR)
}

fn finish_reason(incomplete: bool, response: &Value) -> Finish {
    if !incomplete {
        return Finish::Stop;
    }
    let reason = response
        .pointer("/incomplete_details/reason")
        .and_then(Value::as_str)
        .filter(|reason| !reason.is_empty());
    match reason {
        Some(MAX_OUTPUT_TOKENS) => Finish::Length,
        Some(CONTENT_FILTER) => Finish::ContentFilter,
        reason => Finish::Other(format!("{INCOMPLETE_BECAUSE}{}", reason.unwrap_or(NO_REASON))),
    }
}

fn usage_of(usage: &Value) -> Usage {
    let count = |pointer: &str| usage.pointer(pointer).and_then(Value::as_u64);
    Usage {
        input_tokens: count("/input_tokens"),
        output_tokens: count("/output_tokens"),
        total_tokens: count("/total_tokens"),
        cached_input_tokens: count("/input_tokens_details/cached_tokens"),
        cache_creation_input_tokens: count("/input_tokens_details/cache_write_tokens"),
        reasoning_tokens: count("/output_tokens_details/reasoning_tokens"),
    }
}

fn output_index(frame: &Value) -> Option<usize> {
    frame.get("output_index").and_then(Value::as_u64).and_then(|index| usize::try_from(index).ok())
}

fn item_id(item: &Value) -> Option<&str> {
    text_at(item, "id").filter(|id| !id.is_empty())
}

fn call_id(item: &Value) -> Option<&str> {
    text_at(item, "call_id").filter(|id| !id.is_empty())
}

fn text_at<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::backend::{Live, ToolUse, Turn};
    use crate::agent::backend_factory::test_endpoints::{
        DEEPSEEK_REASONING_THEN_CALL_SSE, REASONING_THEN_CALL_SSE,
    };
    use crate::agent::error::BackendError;
    use crate::agent::history::Stop;
    use crate::agent::responses::reply::Fold;
    use crate::agent::retry::Cause;

    const TAG: &str = "test.raw";

    const CUT_CALL_SSE: &str = concat!(
        r#"data: {"type":"response.output_item.added","sequence_number":1,"output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"write_file","arguments":"","status":"in_progress"}}"#,
        "\n\n",
        r#"data: {"type":"response.function_call_arguments.delta","sequence_number":2,"output_index":0,"item_id":"fc_1","delta":"{\"path\":\"main.rs\",\"content\":\"fn main("}"#,
        "\n\n",
        r#"data: {"type":"response.incomplete","sequence_number":3,"response":{"id":"resp_1","object":"response","created_at":0,"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"model":"m","output":[{"type":"function_call","id":"fc_1","call_id":"call_1","name":"write_file","arguments":"{\"path\":\"main.rs\",\"content\":\"fn main(","status":"incomplete"}],"tools":[],"usage":null}}"#,
        "\n\n",
    );

    struct Read {
        live: Vec<Live>,
        ended: Result<Turn, BackendError>,
    }

    impl Read {
        fn turn(self) -> Turn {
            self.ended.expect("this fixture ends its reply")
        }

        fn texts(&self) -> Vec<&str> {
            self.live
                .iter()
                .filter_map(|item| match item {
                    Live::Text(text) => Some(text.as_str()),
                    Live::Reasoning(_) | Live::Progress { .. } => None,
                })
                .collect()
        }

        fn reasoning(&self) -> Vec<&str> {
            self.live
                .iter()
                .filter_map(|item| match item {
                    Live::Reasoning(text) => Some(text.as_str()),
                    Live::Text(_) | Live::Progress { .. } => None,
                })
                .collect()
        }
    }

    fn payloads(sse: &str) -> impl Iterator<Item = &str> {
        sse.split("\n\n").filter_map(|frame| frame.trim().strip_prefix("data: "))
    }

    fn read(sse: &str) -> Read {
        let mut decoder = Decoder::new(TAG);
        let mut reply = Fold::new("m", TAG);
        let mut live = Vec::new();
        for payload in payloads(sse) {
            for event in decoder.decode(payload) {
                match reply.push(event) {
                    Ok(item) => live.push(item),
                    Err(err) => return Read { live, ended: Err(err) },
                }
            }
        }
        Read { live, ended: reply.finish() }
    }

    fn sse(frames: &[Value]) -> String {
        frames.iter().map(|frame| format!("data: {frame}\n\n")).collect()
    }

    fn completed(output: Value, usage: Value) -> Value {
        json!({"type": "response.completed", "response": {
            "id": "resp_1", "status": "completed", "model": "m", "output": output, "usage": usage,
        }})
    }

    fn incomplete(reason: &str, output: Value) -> Value {
        json!({"type": "response.incomplete", "response": {
            "id": "resp_1", "status": "incomplete", "incomplete_details": {"reason": reason},
            "model": "m", "output": output, "usage": null,
        }})
    }

    fn added(index: usize, item: Value) -> Value {
        json!({"type": "response.output_item.added", "output_index": index, "item": item})
    }

    fn done(index: usize, item: Value) -> Value {
        json!({"type": "response.output_item.done", "output_index": index, "item": item})
    }

    fn text_delta(index: usize, delta: &str) -> Value {
        json!({"type": "response.output_text.delta", "output_index": index, "delta": delta})
    }

    fn arguments_delta(index: usize, delta: &str) -> Value {
        json!({"type": "response.function_call_arguments.delta", "output_index": index, "delta": delta})
    }

    fn message(id: &str, text: &str) -> Value {
        json!({"type": "message", "id": id, "role": "assistant", "status": "completed",
            "content": [{"type": "output_text", "text": text, "annotations": []}]})
    }

    fn call(id: &str, call_id: &str, arguments: Value, status: &str) -> Value {
        json!({"type": "function_call", "id": id, "call_id": call_id, "name": "read_file",
            "arguments": arguments, "status": status})
    }

    fn usage(input: u64, output: u64, cached: u64) -> Usage {
        Usage {
            input_tokens: Some(input),
            output_tokens: Some(output),
            cached_input_tokens: Some(cached),
            ..Usage::default()
        }
    }

    fn read_a_txt() -> ToolUse {
        ToolUse {
            id: "call_1".to_string(),
            name: "read_file".to_string(),
            arguments: json!({"path": "a.txt"}),
        }
    }

    fn native_ids(turn: &Turn) -> Vec<&Value> {
        turn.reply.items.iter().map(|item| &item["id"]).filter(|id| !id.is_null()).collect()
    }

    fn held(turn: Turn) -> (Reply, Vec<ToolUse>, Finish) {
        (turn.reply, turn.cut_calls, turn.finish)
    }

    fn reasoning_of(turn: &Turn) -> String {
        let reasoning = turn.reply.items.iter().filter(|item| item["type"] == "reasoning");
        let texts = reasoning.map(|item| super::stated_text(Kind::Reasoning, item));
        texts.collect()
    }

    #[test]
    fn text_deltas_go_live_in_order_and_the_turn_holds_them_as_one_block_with_usage() {
        let read = read(&sse(&[
            added(0, json!({"type": "message", "id": "msg_1", "content": []})),
            text_delta(0, "Hel"),
            text_delta(0, "lo, "),
            text_delta(0, "world"),
            done(0, message("msg_1", "Hello, world")),
            completed(
                json!([message("msg_1", "Hello, world")]),
                json!({"input_tokens": 130, "output_tokens": 7,
                    "input_tokens_details": {"cached_tokens": 96}}),
            ),
        ]));

        assert_eq!(read.texts(), vec!["Hel", "lo, ", "world"]);
        let turn = read.turn();
        assert_eq!(turn.reply.items.len(), 1);
        assert_eq!(turn.reply.text(), "Hello, world");
        assert_eq!(native_ids(&turn), vec!["msg_1"]);
        assert_eq!(turn.usage(), Some(usage(130, 7, 96)));
        assert_eq!((turn.finish.clone(), turn.reply.stop), (Finish::Stop, Stop::Done));
        assert!(!turn.truncated());
    }

    #[test]
    fn a_completed_reply_with_a_call_stops_for_tools_after_the_text_before_it() {
        let turn = read(&sse(&[
            text_delta(0, "let me look"),
            done(0, message("msg_1", "let me look")),
            added(1, call("fc_1", "call_1", json!(""), "in_progress")),
            done(1, call("fc_1", "call_1", json!("{\"path\":\"a.txt\"}"), "completed")),
            completed(json!([]), Value::Null),
        ]))
        .turn();

        assert_eq!(turn.reply.items[0]["id"], json!("msg_1"));
        assert_eq!(turn.reply.text(), "let me look");
        assert_eq!(turn.tool_uses(), vec![read_a_txt()]);
        assert_eq!(turn.finish, Finish::Stop);
        assert_eq!(turn.failure(), None);
        assert_eq!(turn.usage(), None, "nothing was reported, so nothing is recorded");
    }

    #[test]
    fn a_closed_call_is_stored_with_the_call_id_and_arguments_it_left_out_written_in() {
        let turn = read(&sse(&[
            added(0, json!({"type": "function_call", "id": "fc_1", "name": "read_file"})),
            arguments_delta(0, "{\"path\":\"a.txt\"}"),
            done(
                0,
                json!({"type": "function_call", "id": "fc_1", "name": "read_file",
                "arguments": "", "status": "completed"}),
            ),
            completed(json!([]), Value::Null),
        ]))
        .turn();

        assert_eq!(
            turn.reply.items,
            vec![json!({"type": "function_call", "id": "fc_1", "name": "read_file",
                "arguments": "{\"path\":\"a.txt\"}", "status": "completed", "call_id": "fc_1"})]
        );
    }

    #[test]
    fn a_call_is_keyed_by_its_call_id_and_by_its_item_id_only_when_it_states_none() {
        let cases = [
            (
                json!({"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "read_file",
                "arguments": "{}"}),
                "call_1",
            ),
            (
                json!({"type": "function_call", "id": "fc_1", "name": "read_file", "arguments": "{}"}),
                "fc_1",
            ),
            (
                json!({"type": "function_call", "id": "fc_1", "call_id": "", "name": "read_file",
                "arguments": "{}"}),
                "fc_1",
            ),
        ];
        for (item, id) in cases {
            let turn =
                read(&sse(&[done(0, item.clone()), completed(json!([]), Value::Null)])).turn();
            let ids: Vec<String> = turn.tool_uses().into_iter().map(|call| call.id).collect();
            assert_eq!(ids, vec![id.to_string()], "{item}");
        }
    }

    #[test]
    fn a_call_that_never_closed_is_cut_without_a_provider_item() {
        let turn = read(&sse(&[
            added(0, call("fc_1", "call_1", json!(""), "in_progress")),
            arguments_delta(0, "{\"path\":\"a.txt\"}"),
            completed(json!([]), Value::Null),
        ]))
        .turn();

        assert!(turn.reply.items.is_empty(), "{turn:?}");
        assert!(turn.tool_uses().is_empty(), "an unfinished call must not run: {turn:?}");
        assert_eq!(turn.cut_calls(), vec![read_a_txt()]);
    }

    #[test]
    fn a_closed_call_with_unparsable_arguments_reaches_the_loop_as_their_raw_text() {
        let malformed = r#"{"path": main.rs}"#;
        let turn = read(&sse(&[
            added(0, call("fc_1", "call_1", json!(""), "in_progress")),
            arguments_delta(0, malformed),
            done(0, call("fc_1", "call_1", json!(malformed), "completed")),
            completed(json!([]), Value::Null),
        ]))
        .turn();

        let raw = ToolUse { arguments: json!(malformed), ..read_a_txt() };
        assert_eq!(turn.tool_uses(), vec![raw]);
        assert_eq!(turn.failure(), None);
        assert!(turn.cut_calls().is_empty());
    }

    #[test]
    fn argument_fragments_of_a_call_whose_closed_item_states_none_become_one_tool_use() {
        for stated in [json!(""), Value::Null] {
            let turn = read(&sse(&[
                added(0, call("fc_1", "call_1", json!(""), "in_progress")),
                arguments_delta(0, "{\"path\":"),
                arguments_delta(0, "\"a.txt\"}"),
                done(0, call("fc_1", "call_1", stated.clone(), "completed")),
                completed(json!([]), Value::Null),
            ]))
            .turn();

            assert_eq!(turn.tool_uses(), vec![read_a_txt()], "{stated}");
            assert!(turn.cut_calls().is_empty(), "{stated}");
        }
    }

    #[test]
    fn arguments_in_the_closed_item_override_the_streamed_deltas() {
        let turn = read(&sse(&[
            added(0, call("fc_1", "call_1", json!(""), "in_progress")),
            arguments_delta(0, "{\"path\":\"b.txt\"}"),
            done(0, call("fc_1", "call_1", json!("{\"path\":\"a.txt\"}"), "completed")),
            completed(json!([]), Value::Null),
        ]))
        .turn();

        assert_eq!(turn.tool_uses(), vec![read_a_txt()]);
    }

    #[test]
    fn arguments_that_arrive_as_a_json_object_are_the_calls_arguments() {
        let turn = read(&sse(&[
            done(0, call("fc_1", "call_1", json!({"path": "a.txt"}), "completed")),
            completed(json!([]), Value::Null),
        ]))
        .turn();

        assert_eq!(turn.tool_uses(), vec![read_a_txt()]);
    }

    #[test]
    fn streamed_tool_arguments_count_as_received_bytes() {
        let read = read(&sse(&[
            added(0, call("fc_1", "call_1", json!(""), "in_progress")),
            arguments_delta(0, r#"{"path":"#),
            arguments_delta(0, r#""a.txt"}"#),
            done(0, call("fc_1", "call_1", json!(r#"{"path":"a.txt"}"#), "completed")),
            completed(json!([]), Value::Null),
        ]));
        let received: usize = read
            .live
            .iter()
            .map(|item| match item {
                Live::Progress { bytes } => *bytes,
                Live::Text(_) | Live::Reasoning(_) => 0,
            })
            .sum();
        assert_eq!(received, r#"{"path":"a.txt"}"#.len());
    }

    #[test]
    fn a_call_with_no_name_is_dropped() {
        let nameless = json!({"type": "function_call", "id": "fc_1", "call_id": "call_1",
            "arguments": "{}", "status": "completed"});
        let turn = read(&sse(&[
            done(0, message("msg_1", "hi")),
            done(1, nameless),
            completed(json!([]), Value::Null),
        ]))
        .turn();

        assert_eq!(turn.reply.items.len(), 1, "{turn:?}");
        assert!(turn.tool_uses().is_empty() && turn.cut_calls().is_empty());
    }

    fn reasoning_delta(index: usize, delta: &str) -> Value {
        json!({"type": "response.reasoning_summary_text.delta", "output_index": index, "delta": delta})
    }

    fn summarised(id: &str, text: &str) -> Value {
        json!({"type": "reasoning", "id": id, "summary": [{"type": "summary_text", "text": text}],
            "encrypted_content": "enc"})
    }

    #[test]
    fn reasoning_deltas_go_live_without_disturbing_the_text() {
        let read = read(&sse(&[
            added(0, json!({"type": "reasoning", "id": "rs_1", "summary": []})),
            reasoning_delta(0, "hmm, "),
            reasoning_delta(0, "the file"),
            done(0, summarised("rs_1", "hmm, the file")),
            text_delta(1, "answer"),
            done(1, message("msg_1", "answer")),
            completed(json!([]), Value::Null),
        ]));

        assert_eq!(
            read.reasoning(),
            vec!["hmm, ", "the file"],
            "a closed item adds no second copy"
        );
        assert_eq!(read.texts(), vec!["answer"]);
        let turn = read.turn();
        assert_eq!(reasoning_of(&turn), "hmm, the file");
        assert_eq!(turn.reply.text(), "answer");
    }

    #[test]
    fn a_closed_reasoning_item_alone_is_the_only_copy_there_is() {
        let read = read(&sse(&[
            done(0, summarised("rs_1", "decided to read the file")),
            done(1, message("msg_1", "answer")),
            completed(json!([]), Value::Null),
        ]));

        assert_eq!(read.reasoning(), vec!["decided to read the file"]);
        assert_eq!(read.texts(), vec!["answer"]);
    }

    #[test]
    fn every_summary_part_but_the_first_goes_live_after_a_blank_line() {
        let part_added = |index: u64| {
            json!({"type": "response.reasoning_summary_part.added", "output_index": 0,
                "summary_index": index, "part": {"type": "summary_text", "text": ""}})
        };
        let read = read(&sse(&[
            added(0, json!({"type": "reasoning", "id": "rs_1", "summary": []})),
            part_added(0),
            reasoning_delta(0, "first"),
            part_added(1),
            reasoning_delta(0, "second"),
            done(
                0,
                json!({"type": "reasoning", "id": "rs_1", "summary": [
                    {"type": "summary_text", "text": "first"}, {"type": "summary_text", "text": "second"},
                ]}),
            ),
            completed(json!([]), Value::Null),
        ]));

        assert_eq!(read.reasoning(), vec!["first", "\n\n", "second"]);
        assert_eq!(reasoning_of(&read.turn()), "first\n\nsecond");
    }

    fn done_items(sse: &str) -> Vec<String> {
        payloads(sse)
            .filter_map(|payload| {
                let rest = payload.strip_prefix(r#"{"type":"response.output_item.done""#)?;
                let item = &rest[rest.find(r#""item":"#)? + r#""item":"#.len()..];
                Some(item.strip_suffix('}')?.to_owned())
            })
            .collect()
    }

    #[test]
    fn closed_items_keep_their_raw_items_byte_for_byte_in_server_order() {
        let read = read(REASONING_THEN_CALL_SSE);

        assert_eq!(read.reasoning(), vec!["look at the file first"]);
        assert_eq!(read.texts(), vec!["Reading it."]);
        let turn = read.turn();
        assert_eq!(turn.tool_uses(), vec![read_a_txt()]);
        let natives: Vec<String> = turn.reply.items.iter().map(Value::to_string).collect();
        assert_eq!(natives, done_items(REASONING_THEN_CALL_SSE));
        assert_eq!(natives.len(), 3);
    }

    #[test]
    fn reasoning_with_plaintext_content_is_normalized_while_reasoning_without_it_is_kept() {
        let plaintext = json!({"type": "reasoning", "id": "r-1", "status": "completed", "summary": [],
            "content": [{"type": "reasoning_text", "text": "first"}], "encrypted_content": "handle-0"});
        let ciphertext =
            json!({"type": "reasoning", "id": "rs_2", "summary": [], "encrypted_content": "gAAA"});
        let empty = json!({"type": "reasoning", "id": "r-3", "content": [],
            "encrypted_content": "handle-1"});
        let read = read(&sse(&[
            done(0, plaintext),
            done(1, ciphertext.clone()),
            done(2, empty.clone()),
            done(3, message("msg_1", "done")),
            completed(json!([]), Value::Null),
        ]));

        assert_eq!(read.reasoning(), vec!["first"]);
        let normalized = json!({
            "type": "reasoning",
            "id": "r-1",
            "content": [{"type": "reasoning_text", "text": "first"}],
            "summary": [{"type": "summary_text", "text": "first"}],
        });
        let items = read.turn().reply.items;
        assert_eq!(items[0], normalized);
        assert_eq!(items[1], ciphertext);
        assert_eq!(items[2], empty);
        assert_eq!(items.len(), 4);
    }

    #[test]
    fn deepseek_plaintext_reasoning_goes_live_and_its_item_holds_the_text_in_content_and_summary() {
        let read = read(DEEPSEEK_REASONING_THEN_CALL_SSE);

        assert_eq!(read.reasoning(), vec!["I should read ", "the file."]);
        let turn = read.turn();
        assert_eq!(reasoning_of(&turn), "I should read the file.");
        let item = &turn.reply.items[0];
        assert_eq!(
            item.to_string(),
            concat!(
                r#"{"type":"reasoning","id":"8f0c1d2e-3b4a-4c5d-9e6f-708192a3b4c5","#,
                r#""content":[{"type":"reasoning_text","text":"I should read the file."}],"#,
                r#""summary":[{"type":"summary_text","text":"I should read the file."}]}"#,
            )
        );
        assert_eq!(turn.tool_uses(), vec![read_a_txt()]);
        assert_eq!(turn.reply.model, "m");
    }

    #[test]
    fn unknown_items_and_events_are_dropped_without_disturbing_the_text() {
        let search = json!({"type": "web_search_call", "id": "ws_1", "status": "completed"});
        let read = read(&sse(&[
            added(0, search.clone()),
            done(0, search.clone()),
            json!({"type": "response.container_file_citation", "output_index": 1}),
            text_delta(1, "answer"),
            done(1, message("msg_1", "answer")),
            json!({"type": "keepalive"}),
            completed(json!([search, message("msg_1", "answer")]), Value::Null),
        ]));

        assert_eq!(read.texts(), vec!["answer"]);
        let items = read.turn().reply.items;
        assert_eq!(items.len(), 1, "{items:?}");
        assert_eq!(items[0]["id"], json!("msg_1"));
    }

    #[test]
    fn a_payload_that_is_not_json_is_ignored() {
        let with_noise = REASONING_THEN_CALL_SSE.replacen("data: ", "data: {not json\n\ndata: ", 1);

        assert_eq!(held(read(&with_noise).turn()), held(read(REASONING_THEN_CALL_SSE).turn()));
    }

    #[test]
    fn a_message_with_a_refusal_joins_its_parts_and_goes_live_once_when_no_delta_came() {
        let item = json!({"type": "message", "id": "msg_1", "status": "completed", "content": [
            {"type": "output_text", "text": "I can't ", "annotations": []},
            {"type": "refusal", "refusal": "help with that."},
        ]});
        let read = read(&sse(&[done(0, item), completed(json!([]), Value::Null)]));

        assert_eq!(read.texts(), vec!["I can't help with that."]);
        assert_eq!(read.turn().reply.text(), "I can't help with that.");
    }

    #[test]
    fn a_message_whose_closed_item_states_no_text_keeps_its_item_with_the_streamed_text_written_in()
    {
        let closed =
            json!({"type": "message", "id": "msg_1", "status": "completed", "content": []});
        let read = read(&sse(&[
            text_delta(0, "streamed"),
            done(0, closed.clone()),
            completed(json!([]), Value::Null),
        ]));

        assert_eq!(read.texts(), vec!["streamed"]);
        let turn = read.turn();
        assert_eq!(turn.reply.text(), "streamed");
        let mut written = closed;
        written["content"] =
            json!([{"type": "output_text", "text": "streamed", "annotations": []}]);
        assert_eq!(turn.reply.items, vec![written]);
    }

    #[test]
    fn on_response_incomplete_a_call_not_completed_is_cut_without_its_item_and_a_completed_one_runs(
    ) {
        let finished = call("fc_1", "call_1", json!("{\"path\":\"a.txt\"}"), "completed");
        let cut = call("fc_2", "call_2", json!("{\"path\":"), "incomplete");
        let turn = read(&sse(&[
            done(0, finished.clone()),
            done(1, cut.clone()),
            done(2, message("msg_1", "after")),
            incomplete("max_output_tokens", json!([finished, cut, message("msg_1", "after")])),
        ]))
        .turn();

        assert_eq!(turn.tool_uses(), vec![read_a_txt()]);
        let cut = ToolUse { id: "call_2".into(), arguments: json!("{\"path\":"), ..read_a_txt() };
        assert_eq!(turn.cut_calls(), vec![cut], "a cut call keeps the raw text it reached");
        assert_eq!(native_ids(&turn), vec!["fc_1", "msg_1"], "{turn:?}");
        assert!(turn.truncated());
    }

    #[test]
    fn at_the_output_limit_a_last_call_whose_arguments_do_not_parse_is_cut_whatever_its_status() {
        let reached = r#"{"path": "/app/eval.scm", "content": "(define (prim-ge args) (>="#;
        let write = |arguments: &str, status: &str| {
            json!({"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "write",
                "arguments": arguments, "status": status})
        };
        let thought = summarised("rs_1", "Let me create the file.");
        let said = message("msg_1", "Let me write a first version.");
        let turn = read(&sse(&[
            done(0, thought.clone()),
            done(1, said.clone()),
            added(2, write("", "in_progress")),
            arguments_delta(2, reached),
            done(2, write(reached, "completed")),
            incomplete("max_output_tokens", json!([thought, said, write(reached, "completed")])),
        ]))
        .turn();

        assert!(turn.tool_uses().is_empty(), "a cut call must not run: {turn:?}");
        let cut = ToolUse { id: "call_1".into(), name: "write".into(), arguments: json!(reached) };
        assert_eq!(turn.cut_calls(), vec![cut]);
        assert_eq!(native_ids(&turn), vec!["rs_1", "msg_1"], "{turn:?}");
        assert!(turn.truncated());
    }

    #[test]
    fn only_the_output_limit_cuts_a_call_and_only_the_last_one_whose_arguments_do_not_parse() {
        let whole = "{\"path\":\"a.txt\"}";
        let broken = "{\"path\":";
        let cases = [
            (None, [whole, broken], vec!["call_1", "call_2"], vec![]),
            (Some("max_output_tokens"), [whole, whole], vec!["call_1", "call_2"], vec![]),
            (Some("max_output_tokens"), [whole, broken], vec!["call_1"], vec!["call_2"]),
            (Some("max_output_tokens"), [broken, whole], vec!["call_1", "call_2"], vec![]),
            (Some("content_filter"), [whole, broken], vec!["call_1", "call_2"], vec![]),
        ];
        for (reason, [first, last], ran, cut) in cases {
            let terminal = match reason {
                Some(reason) => incomplete(reason, json!([])),
                None => completed(json!([]), Value::Null),
            };
            let turn = read(&sse(&[
                done(0, call("fc_1", "call_1", json!(first), "completed")),
                done(1, call("fc_2", "call_2", json!(last), "completed")),
                terminal,
            ]))
            .turn();

            let ids =
                |calls: Vec<ToolUse>| calls.into_iter().map(|call| call.id).collect::<Vec<_>>();
            let case = format!("{reason:?}, {first}, {last}");
            assert_eq!(ids(turn.tool_uses()), ran, "{case}");
            assert_eq!(ids(turn.cut_calls()), cut, "{case}");
        }
    }

    #[test]
    fn each_terminal_state_maps_to_its_finish_reason() {
        let terminal = |kind: &str, status: Option<&str>, reason: Option<&str>| {
            let mut response = json!({"output": [message("msg_1", "hi")]});
            if let Some(status) = status {
                response["status"] = json!(status);
            }
            if let Some(reason) = reason {
                response["incomplete_details"] = json!({"reason": reason});
            }
            json!({"type": kind, "response": response})
        };
        let other = |reason: &str| Finish::Other(format!("{INCOMPLETE_BECAUSE}{reason}"));
        let cases = [
            (terminal("response.completed", Some("completed"), None), Finish::Stop),
            (terminal("response.completed", None, None), Finish::Stop),
            (terminal("response.incomplete", None, Some("max_output_tokens")), Finish::Length),
            (
                terminal("response.incomplete", Some("incomplete"), Some("content_filter")),
                Finish::ContentFilter,
            ),
            (
                terminal("response.incomplete", Some("incomplete"), Some("max_tool_calls")),
                other("max_tool_calls"),
            ),
            (terminal("response.incomplete", Some("incomplete"), None), other(NO_REASON)),
            (terminal("response.completed", Some("incomplete"), Some("")), other(NO_REASON)),
        ];
        for (frame, reason) in cases {
            let turn = read(&sse(std::slice::from_ref(&frame))).turn();
            assert_eq!(turn.finish, reason, "{frame}");
        }
    }

    #[test]
    fn every_usage_field_is_read_from_its_wire_name() {
        let wire = json!({
            "input_tokens": 1000, "output_tokens": 50, "total_tokens": 1050,
            "input_tokens_details": {"cached_tokens": 800, "cache_write_tokens": 120},
            "output_tokens_details": {"reasoning_tokens": 30},
        });
        let expected = Usage {
            input_tokens: Some(1000),
            output_tokens: Some(50),
            total_tokens: Some(1050),
            cached_input_tokens: Some(800),
            cache_creation_input_tokens: Some(120),
            reasoning_tokens: Some(30),
        };

        assert_eq!(usage_of(&wire), expected);
    }

    #[test]
    fn usage_arrives_from_response_incomplete_as_well_as_completed_and_null_usage_is_none() {
        let reported = json!({"input_tokens": 130, "output_tokens": 7,
            "input_tokens_details": {"cached_tokens": 96}});
        let mut cut = incomplete("max_output_tokens", json!([message("msg_1", "hi")]));
        cut["response"]["usage"] = reported.clone();
        for terminal in [completed(json!([message("msg_1", "hi")]), reported.clone()), cut] {
            let turn = read(&sse(std::slice::from_ref(&terminal))).turn();
            assert_eq!(turn.usage(), Some(usage(130, 7, 96)), "{terminal}");
        }
        let unreported = completed(json!([message("msg_1", "hi")]), Value::Null);
        assert_eq!(read(&sse(&[unreported])).turn().usage(), None);
    }

    fn stripped(sse: &str) -> String {
        payloads(sse)
            .map(|payload| {
                let mut frame: Value = serde_json::from_str(payload).expect("fixture JSON");
                for key in ["created_at", "output_index", "sequence_number"] {
                    if let Some(fields) = frame.as_object_mut() {
                        fields.remove(key);
                    }
                    if let Some(fields) = frame.get_mut("response").and_then(Value::as_object_mut) {
                        fields.remove(key);
                    }
                }
                format!("data: {frame}\n\n")
            })
            .collect()
    }

    #[test]
    fn a_stream_with_no_created_at_output_index_or_sequence_number_decodes_to_the_same_turn() {
        for fixture in [REASONING_THEN_CALL_SSE, DEEPSEEK_REASONING_THEN_CALL_SSE, CUT_CALL_SSE] {
            let bare = stripped(fixture);
            assert!(!bare.contains("output_index"), "{bare}");
            let (whole, bare) = (read(fixture), read(&bare));
            assert_eq!(bare.live, whole.live, "{fixture}");
            assert_eq!(held(bare.turn()), held(whole.turn()), "{fixture}");
        }
    }

    #[test]
    fn an_empty_output_on_the_terminal_event_keeps_the_streamed_items() {
        let mut terminal: Value = serde_json::from_str(
            payloads(REASONING_THEN_CALL_SSE).last().expect("the fixture ends"),
        )
        .expect("fixture JSON");
        terminal["response"]["output"] = json!([]);
        let mut items: Vec<&str> = payloads(REASONING_THEN_CALL_SSE).collect();
        items.pop();
        let rest: String = items.iter().map(|payload| format!("data: {payload}\n\n")).collect();
        let emptied = format!("{rest}{}", sse(&[terminal]));

        let turn = read(&emptied).turn();
        assert_eq!(native_ids(&turn), ["rs_1", "msg_1", "fc_1"], "{turn:?}");
        assert_eq!(held(turn), held(read(REASONING_THEN_CALL_SSE).turn()));
    }

    #[test]
    fn an_item_only_in_the_terminal_output_appears_in_the_reply_and_goes_live_once() {
        let read = read(&sse(&[
            text_delta(0, "streamed"),
            done(0, message("msg_1", "streamed")),
            completed(
                json!([message("msg_1", "streamed"), message("msg_2", " and stated")]),
                Value::Null,
            ),
        ]));

        assert_eq!(read.texts(), vec!["streamed", " and stated"]);
        let turn = read.turn();
        assert_eq!(native_ids(&turn), ["msg_1", "msg_2"]);
        assert_eq!(turn.reply.text(), "streamed and stated");
    }

    fn unindexed(frames: Vec<Value>) -> Vec<Value> {
        frames
            .into_iter()
            .map(|mut frame| {
                if let Some(fields) = frame.as_object_mut() {
                    fields.remove("output_index");
                }
                frame
            })
            .collect()
    }

    #[test]
    fn a_call_appears_once_in_the_reply_however_often_the_stream_repeats_its_added_or_done() {
        let open = call("fc_1", "call_1", json!(""), "in_progress");
        let closed = call("fc_1", "call_1", json!("{\"path\":\"a.txt\"}"), "completed");
        let closed_bare = call("fc_1", "call_1", json!(""), "completed");
        let whole = arguments_delta(0, "{\"path\":\"a.txt\"}");
        let cases: [(&str, Vec<Value>); 4] = [
            (
                "added twice",
                vec![
                    added(0, open.clone()),
                    added(0, open.clone()),
                    whole.clone(),
                    done(0, closed.clone()),
                ],
            ),
            (
                "added, delta, added, delta, done",
                vec![
                    added(0, open.clone()),
                    arguments_delta(0, "{\"path\":"),
                    added(0, open.clone()),
                    arguments_delta(0, "\"a.txt\"}"),
                    done(0, closed_bare),
                ],
            ),
            (
                "done twice",
                vec![
                    added(0, open.clone()),
                    whole.clone(),
                    done(0, closed.clone()),
                    done(0, closed.clone()),
                ],
            ),
            (
                "added again after done",
                vec![added(0, open.clone()), whole, done(0, closed.clone()), added(0, open)],
            ),
        ];
        for (name, frames) in cases {
            for keyed in [true, false] {
                let mut frames = frames.clone();
                frames.push(completed(json!([closed.clone()]), Value::Null));
                let frames = if keyed { frames } else { unindexed(frames) };
                let turn = read(&sse(&frames)).turn();
                assert_eq!(turn.tool_uses(), vec![read_a_txt()], "{name}, keyed {keyed}");
                assert_eq!(native_ids(&turn), vec!["fc_1"], "{name}, keyed {keyed}");
            }
        }
    }

    #[test]
    fn a_repeated_added_for_a_message_or_reasoning_item_opens_no_second_item() {
        let opened_message = json!({"type": "message", "id": "msg_1", "content": []});
        let message_frames = vec![
            added(0, opened_message.clone()),
            text_delta(0, "Hel"),
            added(0, opened_message),
            text_delta(0, "lo"),
            done(0, message("msg_1", "Hello")),
            completed(json!([message("msg_1", "Hello")]), Value::Null),
        ];
        let opened_reasoning = json!({"type": "reasoning", "id": "rs_1", "summary": []});
        let reasoning_frames = vec![
            added(0, opened_reasoning.clone()),
            reasoning_delta(0, "hmm, "),
            added(0, opened_reasoning),
            reasoning_delta(0, "the file"),
            done(0, summarised("rs_1", "hmm, the file")),
            done(1, message("msg_1", "Hello")),
            completed(
                json!([summarised("rs_1", "hmm, the file"), message("msg_1", "Hello")]),
                Value::Null,
            ),
        ];
        let cases = [
            ("message", message_frames, vec!["msg_1"]),
            ("reasoning", reasoning_frames, vec!["rs_1", "msg_1"]),
        ];
        for (name, frames, ids) in cases {
            for keyed in [true, false] {
                let frames = if keyed { frames.clone() } else { unindexed(frames.clone()) };
                let turn = read(&sse(&frames)).turn();
                assert_eq!(native_ids(&turn), ids, "{name}, keyed {keyed}");
                assert_eq!(turn.reply.text(), "Hello", "{name}, keyed {keyed}");
            }
        }
    }

    #[test]
    fn a_payload_with_an_error_and_no_type_fails_the_stream() {
        let read = read(&sse(&[
            text_delta(0, "partial"),
            json!({"error": {"message": "upstream fell over"}}),
            text_delta(0, "never delivered"),
        ]));

        assert_eq!(read.texts(), vec!["partial"]);
        let err = read.ended.expect_err("the error ends the stream");
        assert_eq!(err.cause(), Cause::Transient { retry_after: None });
        assert!(err.to_string().contains("upstream fell over"), "{err}");
    }

    #[test]
    fn a_failed_response_or_an_error_event_fails_the_stream() {
        for frame in [
            json!({"type": "response.failed", "response": {"status": "failed",
                "error": {"code": "server_error", "message": "boom"}}}),
            json!({"type": "error", "code": "server_error", "message": "boom"}),
        ] {
            let read = read(&sse(&[frame.clone(), completed(json!([]), Value::Null)]));
            let err = read.ended.expect_err("the failure ends the stream");
            assert!(err.to_string().contains("server_error"), "{frame}: {err}");
            assert!(err.to_string().contains("boom"), "{frame}: {err}");
        }
    }

    #[test]
    fn a_terminal_response_whose_status_is_failed_or_cancelled_fails_the_turn_by_its_error() {
        let ended = |kind: &str, status: Option<&str>, error: Value| {
            let mut response = json!({"output": [message("msg_1", "hi")], "error": error});
            if let Some(status) = status {
                response["status"] = json!(status);
            }
            json!({"type": kind, "response": response})
        };
        let stated = |code: &str, message: &str| json!({"code": code, "message": message});
        let retry = Cause::Transient { retry_after: None };
        let table = [
            (
                ended("response.completed", Some("failed"), stated("server_error", "boom")),
                retry,
                "server_error: boom",
            ),
            (
                ended("response.completed", Some("failed"), stated("invalid_prompt", "flagged")),
                Cause::InvalidRequest,
                "invalid_prompt: flagged",
            ),
            (
                ended(
                    "response.completed",
                    Some("failed"),
                    stated("context_length_exceeded", "too long"),
                ),
                Cause::ContextOverflow,
                "context_length_exceeded: too long",
            ),
            (
                ended("response.completed", Some("failed"), Value::Null),
                retry,
                "the response ended as failed",
            ),
            (
                ended("response.completed", Some("cancelled"), Value::Null),
                retry,
                "the response ended as cancelled",
            ),
            (
                ended("response.incomplete", Some("cancelled"), Value::Null),
                retry,
                "the response ended as cancelled",
            ),
            (
                ended(
                    "response.completed",
                    Some("cancelled"),
                    json!({"code": "content_policy_violation"}),
                ),
                Cause::InvalidRequest,
                "the response ended as cancelled: content_policy_violation",
            ),
            (
                ended("response.cancelled", None, Value::Null),
                retry,
                "the response ended as cancelled",
            ),
            (ended("response.failed", None, Value::Null), retry, "the response ended as failed"),
            (
                ended("response.failed", Some("failed"), stated("server_is_overloaded", "busy")),
                retry,
                "server_is_overloaded: busy",
            ),
        ];
        for (frame, cause, message) in table {
            let read = read(&sse(std::slice::from_ref(&frame)));
            let err = read.ended.expect_err("a failed or cancelled response is no turn");
            assert_eq!(err.cause(), cause, "{frame}");
            assert_eq!(err.retry_reason(), message, "{frame}");
        }
    }

    #[test]
    fn nothing_after_the_terminal_event_changes_the_turn() {
        let after = format!("{REASONING_THEN_CALL_SSE}{}", sse(&[text_delta(5, "late")]));

        let read = read(&after);
        assert!(!read.texts().contains(&"late"));
        assert_eq!(held(read.turn()), held(super::tests::read(REASONING_THEN_CALL_SSE).turn()));
    }
}
