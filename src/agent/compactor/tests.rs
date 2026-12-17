use std::sync::Arc;

use super::clear::{Clearing, CLEARED_OUTPUT};
use super::decide::{Compactor, Step};
use super::estimate::{message_tokens, Ledger, Prefix, IMAGE_TOKENS};
use super::flatten::flattened;
use super::limits::Limits;
use super::summary::{accepted, cut, previous, Ask, Refused, Summary, SYSTEM};
use super::trim::{cap_for, shortened};
use crate::agent::history::{Author, History, Message, Reply, Usage, UserMessage, UserPart};
use crate::agent::{Finish, ToolDefinition, ToolUse, Turn};

const WINDOW: u64 = 200_000;

const MAX_OUTPUT: u64 = 32_768;

fn limits() -> Limits {
    Limits::new(Some(WINDOW), MAX_OUTPUT)
}

fn padding(tokens: usize) -> String {
    "x".repeat(tokens * 4)
}

fn user(text: &str) -> Message {
    Message::user(text)
}

fn answer(text: &str) -> Message {
    Message::Reply(Reply::said("m", text))
}

fn call_to(id: &str, name: &str, path: &str) -> Message {
    let call = ToolUse {
        id: id.into(),
        name: name.into(),
        arguments: serde_json::json!({ "path": path }),
    };
    Message::Reply(Reply { items: vec![Reply::call_item(&call)], ..Reply::said("m", "") })
}

fn call(id: &str, path: &str) -> Message {
    call_to(id, "read", path)
}

fn result_of(id: &str, text: String, is_error: bool) -> Message {
    Message::User(UserMessage {
        author: Author::User,
        parts: vec![UserPart::Result { call_id: id.into(), name: "read".into(), text, is_error }],
    })
}

fn output(id: &str, tokens: usize) -> Message {
    result_of(id, padding(tokens), false)
}

fn arcs(messages: Vec<Message>) -> Vec<Arc<Message>> {
    messages.into_iter().map(Arc::new).collect()
}

fn tool_heavy(rounds: usize, tokens: usize) -> Vec<Arc<Message>> {
    let mut messages = Vec::new();
    for round in 0..rounds {
        let id = format!("c{round}");
        messages.push(user(&format!("task {round}")));
        messages.push(call(&id, &format!("src/f{round}.rs")));
        messages.push(output(&id, tokens));
        messages.push(answer(&format!("done {round}")));
    }
    messages.push(user("next"));
    arcs(messages)
}

fn text_heavy() -> Vec<Arc<Message>> {
    let mut messages = Vec::new();
    for _ in 0..10 {
        messages.push(user(&padding(20_000)));
        messages.push(answer("ok"));
    }
    messages.push(user("next"));
    arcs(messages)
}

fn small() -> Vec<Arc<Message>> {
    arcs(vec![user("hi"), answer("hello"), user("bye")])
}

fn prefix() -> Prefix {
    Prefix::of("m", "", &[])
}

fn results(messages: &[Arc<Message>]) -> Vec<String> {
    messages
        .iter()
        .filter_map(|message| message.as_user())
        .flat_map(|user| &user.parts)
        .filter_map(|part| match part {
            UserPart::Result { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

fn text_of(message: &Message) -> String {
    match message {
        Message::Reply(reply) => reply.text(),
        Message::User(user) => user.texts().collect::<Vec<_>>().join("\n"),
    }
}

fn turn(items: Vec<serde_json::Value>, finish: Finish, cut: Vec<ToolUse>) -> Turn {
    let reply = Reply { items, ..Reply::said("m", "") };
    Turn::ended(reply, None, finish, cut)
}

fn said(text: &str) -> Turn {
    turn(vec![Reply::text_item(text)], Finish::Stop, Vec::new())
}

#[test]
fn a_request_is_over_the_threshold_within_the_reserve_of_the_window_or_with_no_room_to_answer() {
    let cases: [(&str, Limits, u64, bool, u64); 5] = [
        ("well under", limits(), 100_000, false, MAX_OUTPUT),
        ("at the reserve", limits(), WINDOW - 16_384, false, 16_384 - 4_096),
        ("past the reserve", limits(), WINDOW - 16_383, true, 16_383 - 4_096),
        ("no room once the margin is taken", Limits::new(Some(10_000), 4_000), 6_000, true, 0),
        ("past the window", limits(), 300_000, true, 0),
    ];
    for (label, limits, estimate, over, room) in cases {
        assert_eq!(limits.over_threshold(estimate), over, "{label}");
        assert_eq!(limits.output_room(estimate), room, "{label}");
    }
    assert_eq!(Limits::new(None, MAX_OUTPUT).window, 1_000_000, "an unknown window is assumed");
}

#[test]
fn a_request_under_the_threshold_is_sent_with_its_output_room_or_else_the_model_limit() {
    let compactor = Compactor::default();
    let step = compactor.decide(&prefix(), &small(), limits());
    assert_eq!(step, Step::Send { max_tokens: MAX_OUTPUT });
    let tight = Limits::new(Some(30_000), MAX_OUTPUT);
    let step = compactor.decide(&prefix(), &small(), tight);
    assert!(matches!(step, Step::Send { max_tokens } if max_tokens < MAX_OUTPUT), "{step:?}");
}

#[test]
fn clearing_keeps_the_newest_outputs_errors_small_ones_and_the_last_message() {
    let big = |id: &str| output(id, 11_000);
    let cases: [(&str, Vec<Message>, Vec<bool>); 4] = [
        (
            "the newest 20k tokens of output stay",
            vec![
                call("a", "a"),
                big("a"),
                call("b", "b"),
                big("b"),
                call("c", "c"),
                big("c"),
                user("go"),
            ],
            vec![true, true, false],
        ),
        (
            "an output under 500 tokens is never cleared",
            vec![
                call("a", "a"),
                output("a", 499),
                call("b", "b"),
                big("b"),
                call("c", "c"),
                big("c"),
                user("go"),
            ],
            vec![false, true, false],
        ),
        (
            "an error stays",
            vec![
                call("a", "a"),
                result_of("a", padding(11_000), true),
                call("b", "b"),
                big("b"),
                call("c", "c"),
                big("c"),
                user("go"),
            ],
            vec![false, true, false],
        ),
        (
            "the last message is what the model answers and stays",
            vec![call("a", "a"), big("a"), call("b", "b"), big("b"), call("c", "c"), big("c")],
            vec![true, false, false],
        ),
    ];
    for (label, messages, cleared) in cases {
        let messages = arcs(messages);
        let plan = Clearing::plan(&messages, limits().keep_recent());
        assert_eq!(plan.results, cleared.iter().filter(|c| **c).count(), "{label}");
        let mut history = History::from_messages(messages.iter().map(|m| (**m).clone()));
        plan.apply(&mut history);
        let after: Vec<bool> =
            results(history.messages()).iter().map(|text| text == CLEARED_OUTPUT).collect();
        assert_eq!(after, cleared, "{label}");
        assert!(
            Clearing::plan(history.messages(), limits().keep_recent()).results == 0,
            "{label}: cleared once only"
        );
    }
}

#[test]
fn compaction_clears_first_and_summarizes_only_what_clearing_cannot_bring_under() {
    let cases: [(&str, Vec<Arc<Message>>, &str); 4] = [
        ("small", small(), "send"),
        ("tool outputs over the window", tool_heavy(5, 40_000), "clear"),
        ("text over the window", text_heavy(), "summarize"),
        ("tool outputs whose clearing is not enough", tool_heavy(10, 20_000), "clear"),
    ];
    for (label, messages, first) in cases {
        let mut compactor = Compactor::default();
        let step = compactor.decide(&prefix(), &messages, limits());
        let name = match &step {
            Step::Send { .. } => "send",
            Step::Clear(_) => "clear",
            Step::Summarize(_) => "summarize",
            Step::Trim(_) => "trim",
        };
        assert_eq!(name, first, "{label}");
        if let Step::Clear(clearing) = step {
            let mut history = History::from_messages(messages.iter().map(|m| (**m).clone()));
            compactor.clear(&mut history, &clearing);
            let next = compactor.decide(&prefix(), history.messages(), limits());
            assert!(!matches!(next, Step::Clear(_)), "{label}: one clearing frees all it can");
        }
    }
    let mut compactor = Compactor::default();
    let messages = tool_heavy(5, 40_000);
    let Step::Clear(clearing) = compactor.decide(&prefix(), &messages, limits()) else {
        panic!("a clearing")
    };
    let mut history = History::from_messages(messages.iter().map(|m| (**m).clone()));
    compactor.clear(&mut history, &clearing);
    let next = compactor.decide(&prefix(), history.messages(), limits());
    assert!(matches!(next, Step::Send { .. }), "cleared under the threshold, it sends: {next:?}");
}

#[test]
fn a_cut_keeps_the_newest_tokens_and_starts_the_kept_tail_at_a_reply_or_a_users_own_message() {
    let messages = arcs(vec![
        user(&padding(10)),
        call("a", "a"),
        output("a", 10),
        answer("seen"),
        user(&padding(10)),
        call("b", "b"),
        output("b", 30),
        user("next"),
    ]);
    let cases: [(&str, usize, u64, bool, Option<usize>); 6] = [
        ("enough kept at the newest message", 0, 1, false, Some(7)),
        ("a tool result never starts the tail", 0, 40, false, Some(5)),
        ("a reply may start it", 0, 62, false, Some(3)),
        ("not enough to keep and not forced", 0, 10_000, false, None),
        ("forced, the newest start is taken", 0, 10_000, true, Some(7)),
        ("a summary at the start is never cut into", 3, 10_000, true, Some(7)),
    ];
    for (label, from, keep, forced, want) in cases {
        assert_eq!(cut(&messages, from, keep, forced), want, "{label}");
    }
    let tokens: Vec<u64> = messages.iter().map(|m| message_tokens(m)).collect();
    assert_eq!(tokens[7], 1 + 4, "chars over four plus the message overhead");
}

#[test]
fn a_reasoning_item_counts_its_text_once_taking_the_longer_of_summary_and_content() {
    let parts =
        |kind: &str, tokens: usize| serde_json::json!([{ "type": kind, "text": padding(tokens) }]);
    let cases = [
        ("identical summary and content", Some(10), Some(10), 10),
        ("summary only", Some(10), None, 10),
        ("content only", None, Some(10), 10),
        ("a longer content", Some(3), Some(10), 10),
        ("a longer summary", Some(10), Some(3), 10),
    ];
    for (label, summary, content, want) in cases {
        let mut item = serde_json::json!({ "type": "reasoning" });
        if let Some(tokens) = summary {
            item["summary"] = parts("summary_text", tokens);
        }
        if let Some(tokens) = content {
            item["content"] = parts("reasoning_text", tokens);
        }
        let reply = Message::Reply(Reply { items: vec![item], ..Reply::said("m", "") });
        assert_eq!(message_tokens(&reply), want + 4, "{label}");
    }
}

#[test]
fn a_summary_is_taken_only_whole_as_text_with_no_tool_call() {
    let call = ToolUse { id: "c1".into(), name: "read".into(), arguments: serde_json::json!({}) };
    let cases: [(&str, Turn, Result<&str, Refused>); 6] = [
        ("text", said(" ## Goal\nx \n"), Ok("## Goal\nx")),
        (
            "cut by the limit",
            turn(vec![Reply::text_item("half")], Finish::Length, vec![]),
            Err(Refused::Truncated),
        ),
        (
            "a call",
            turn(vec![Reply::text_item("s"), Reply::call_item(&call)], Finish::Stop, vec![]),
            Err(Refused::CalledTool),
        ),
        (
            "a cut call",
            turn(vec![Reply::text_item("s")], Finish::Stop, vec![call.clone()]),
            Err(Refused::CalledTool),
        ),
        ("blank", said("  "), Err(Refused::Empty)),
        (
            "filtered",
            turn(vec![Reply::text_item("s")], Finish::ContentFilter, vec![]),
            Err(Refused::Failed("the provider ended the turn with content_filter".into())),
        ),
    ];
    for (label, turn, want) in cases {
        assert_eq!(accepted(&turn), want.map(str::to_owned), "{label}");
    }
}

#[test]
fn one_summary_per_reply_whether_applied_refused_or_unanswered_and_a_reply_or_a_turn_resets_it() {
    for answer in [Some(said("## Goal\ncheckpoint")), Some(said("")), None] {
        let messages = text_heavy();
        let mut compactor = Compactor::default();
        let Step::Summarize(summary) = compactor.decide(&prefix(), &messages, limits()) else {
            panic!("a summary")
        };
        let mut history = History::from_messages(messages.iter().map(|m| (**m).clone()));
        let _ = compactor.summarized(&mut history, summary, answer.as_ref());
        assert!(matches!(compactor.decide(&prefix(), &messages, limits()), Step::Send { .. }));
        assert_eq!(compactor.overflowed(&messages, limits()), None);
        compactor.turn_started();
        assert!(compactor.overflowed(&messages, limits()).is_some());
        let _ = compactor.summarized(
            &mut history,
            Summary::after_overflow(&messages, limits()).unwrap(),
            None,
        );
        compactor.replied(None, &prefix(), &messages);
        assert!(matches!(compactor.decide(&prefix(), &messages, limits()), Step::Summarize(_)));
    }
}

#[test]
fn an_in_place_summary_is_the_history_cut_short_plus_one_framed_instruction() {
    let messages = text_heavy();
    let Some(summary) = Summary::in_place(&messages, limits(), &prefix()) else {
        panic!("a summary")
    };
    let Ask::InPlace { messages: asked, max_tokens } = &summary.ask else { panic!("in place") };
    let sent: u64 = asked.iter().map(|m| message_tokens(m)).sum();
    assert!(*max_tokens > 15_000 && *max_tokens + sent <= WINDOW - 4_096, "{max_tokens}");
    let (instruction, cut_short) = asked.split_last().unwrap();
    assert!(cut_short.iter().zip(&messages).all(|(a, b)| Arc::ptr_eq(a, b)));
    let instruction = text_of(instruction);
    assert!(instruction.starts_with("<remex:summarize>"), "{instruction}");
    for section in [
        "## Goal",
        "## Constraints",
        "## Progress",
        "## Key decisions",
        "## Next steps",
        "## Critical context",
    ] {
        assert!(instruction.contains(section), "{section}");
    }
    assert!(!instruction.contains("earlier checkpoint"), "nothing to merge into yet");
}

#[test]
fn an_overflow_asks_apart_with_the_history_flattened_and_tool_results_cut_to_head_and_tail() {
    let (head, tail) = ("h".repeat(1_000), "t".repeat(1_000));
    let messages = arcs(vec![
        user("look"),
        call("a", "src/a.rs"),
        result_of("a", format!("{head}{}{tail}", "y".repeat(500)), false),
        answer("seen"),
        user("next"),
    ]);
    let Some(summary) = Summary::after_overflow(&messages, limits()) else { panic!("forced") };
    let Ask::Separate { system, prompt, .. } = &summary.ask else { panic!("apart") };
    assert_eq!(*system, SYSTEM);
    assert!(prompt.starts_with("<conversation>\n[User]: look\n\n[Assistant tool call]: read("));
    assert!(prompt.contains(&format!("[Tool result]: {head}\n[500 characters cut]\n{tail}\n")));
    assert!(!prompt.contains("<previous-summary>"));
    assert!(!prompt.contains("[User]: next"), "the newest message is kept, not summarized");
    let flat = flattened(&arcs(vec![Message::note("n"), result_of("b", "boom".into(), true)]));
    assert_eq!(flat, "[Note]: n\n\n[Tool error]: boom");
}

#[test]
fn an_overflow_ask_keeps_the_end_of_a_conversation_too_long_to_send_whole() {
    let mut messages = text_heavy();
    messages.insert(0, Arc::new(user(&padding(400_000))));
    let small_window = Limits::new(Some(100_000), MAX_OUTPUT);
    let Some(summary) = Summary::after_overflow(&messages, small_window) else { panic!("forced") };
    let Ask::Separate { prompt, max_tokens, .. } = &summary.ask else { panic!("apart") };
    assert_eq!(*max_tokens, 16_808);
    assert!(prompt.starts_with("<conversation>\n["), "{}", &prompt[..80]);
    assert!(prompt.contains("earlier characters cut]"));
    assert!(prompt.len() < 120_000, "{}", prompt.len());
}

#[test]
fn a_second_compaction_leaves_one_summary_that_merges_the_first_and_its_files() {
    let mut messages = vec![user("look")];
    messages.push(call_to("r", "read", "src/read.rs"));
    messages.push(output("r", 10));
    messages.push(call_to("w", "write", "src/both.rs"));
    messages.push(output("w", 10));
    messages.push(call_to("x", "read", "src/both.rs"));
    messages.push(output("x", 10));
    messages.push(call_to("f", "edit", "src/failed.rs"));
    messages.push(result_of("f", "no".into(), true));
    messages.push(answer("ok"));
    messages.push(user("next"));
    let mut history = History::from_messages(messages);
    let mut compactor = Compactor::default();
    let first = Summary::after_overflow(history.messages(), limits()).unwrap();
    let applied = compactor.summarized(&mut history, first, Some(&said("## Goal\nfirst"))).unwrap();
    assert_eq!(applied.removed, 10);
    let note = text_of(&history.messages()[0]);
    assert_eq!(
        note,
        "<remex:summary>\nThe conversation before this point was compacted into this checkpoint.\
         \n\n## Goal\nfirst\n\n## Files read\n- src/read.rs\n\n## Files modified\n- src/both.rs\
         \n</remex:summary>"
    );

    history.push(call_to("n", "read", "src/new.rs"));
    history.push(output("n", 10));
    history.push(answer("more"));
    history.push(user("last"));
    let held = previous(history.messages()).expect("the first summary");
    assert_eq!(held.checkpoint, "## Goal\nfirst");
    compactor.turn_started();
    let second = Summary::after_overflow(history.messages(), limits()).unwrap();
    let Ask::Separate { prompt, .. } = &second.ask else { panic!("apart") };
    assert!(prompt.contains("<previous-summary>\n## Goal\nfirst\n</previous-summary>"), "{prompt}");
    assert!(!prompt.contains("remex:summary"), "the old summary goes as the previous one only");
    let reply = said("## Goal\nsecond\n\n## Files read\n- copied.rs");
    compactor.summarized(&mut history, second, Some(&reply)).unwrap();
    let notes: Vec<String> = history.messages().iter().map(|m| text_of(m)).collect();
    assert_eq!(notes.iter().filter(|text| text.starts_with("<remex:summary>")).count(), 1);
    assert!(notes[0].contains("## Goal\nsecond\n\n## Files read\n- src/new.rs\n- src/read.rs\n\n## Files modified\n- src/both.rs"), "{}", notes[0]);
    assert_eq!(notes.last().map(String::as_str), Some("last"));
}

#[test]
fn a_summary_that_replaces_the_working_directory_frame_carries_it_after_its_checkpoint() {
    let frame = crate::agent::entries::cwd_frame(std::path::Path::new("/w/proj"));
    let mut messages: Vec<Message> = text_heavy().iter().map(|m| (**m).clone()).collect();
    let Message::User(first) = &mut messages[0] else { panic!("a request opens it") };
    first.parts.push(frame.clone());
    let mut history = History::from_messages(messages);
    let mut compactor = Compactor::default();
    for checkpoint in ["## Goal\nfirst", "## Goal\nsecond"] {
        let summary = Summary::in_place(history.messages(), limits(), &prefix()).unwrap();
        compactor.summarized(&mut history, summary, Some(&said(checkpoint))).unwrap();
        let Message::User(note) = &*history.messages()[0] else { panic!("a summary note") };
        assert_eq!(note.parts.len(), 2, "{checkpoint}");
        assert_eq!(note.parts[1], frame, "{checkpoint}");
        let frames = history
            .messages()
            .iter()
            .filter(|m| crate::agent::entries::cwd_frame_in(m).is_some())
            .count();
        assert_eq!(frames, 1, "{checkpoint}");
        assert_eq!(previous(history.messages()).unwrap().checkpoint, checkpoint);
        for _ in 0..9 {
            history.push(user(&padding(20_000)));
            history.push(answer("ok"));
        }
    }
}

#[test]
fn a_summary_of_a_conversation_without_a_working_directory_frame_adds_none() {
    let mut history = History::from_messages(text_heavy().iter().map(|m| (**m).clone()));
    let summary = Summary::in_place(history.messages(), limits(), &prefix()).unwrap();
    Compactor::default().summarized(&mut history, summary, Some(&said("## Goal\nx"))).unwrap();
    let Message::User(note) = &*history.messages()[0] else { panic!("a summary note") };
    assert_eq!(note.parts.len(), 1);
}

#[test]
fn an_in_place_summary_after_an_earlier_one_asks_to_merge_it() {
    let mut history = History::from_messages(text_heavy().iter().map(|m| (**m).clone()));
    let mut compactor = Compactor::default();
    let first = Summary::in_place(history.messages(), limits(), &prefix()).unwrap();
    compactor.summarized(&mut history, first, Some(&said("## Goal\nfirst"))).unwrap();
    for _ in 0..9 {
        history.push(user(&padding(20_000)));
        history.push(answer("ok"));
    }
    let second = Summary::in_place(history.messages(), limits(), &prefix()).unwrap();
    let Ask::InPlace { messages, .. } = &second.ask else { panic!("in place") };
    assert!(text_of(&messages[0]).starts_with("<remex:summary>"), "the cached prefix is kept");
    assert!(text_of(messages.last().unwrap()).contains("earlier checkpoint"));
}

#[test]
fn a_reply_anchors_the_estimate_at_its_reported_usage_plus_the_messages_after_it() {
    let tools = [ToolDefinition {
        name: "read".into(),
        description: "read a file".into(),
        parameters: serde_json::json!({"type": "object"}),
    }];
    let prefix = Prefix::of("m", "be brief", &tools);
    let mut history = History::from_messages([user("hello"), answer("hi")]);
    let mut ledger = Ledger::default();
    let whole = ledger.estimate(&prefix, history.messages());
    let (system, tool, hello, hi) = (2 + 4, 32 / 4 + 4, 2 + 4, 1 + 4);
    assert_eq!(whole, system + tool + hello + hi);

    let usage = Usage { input_tokens: Some(5_000), output_tokens: Some(100), ..Usage::default() };
    ledger.replied(Some(&usage), &prefix, history.messages());
    assert_eq!(ledger.estimate(&prefix, history.messages()), 5_100);
    history.push(user("12345678"));
    assert_eq!(ledger.estimate(&prefix, history.messages()), 5_100 + 2 + 4);

    let image = crate::agent::ImageData {
        media_type: crate::agent::image::ImageMediaType::Png,
        data: String::new(),
        width: 0,
        height: 0,
        bytes: 0,
        name: String::new(),
    };
    history.push(Message::User(UserMessage {
        author: Author::User,
        parts: vec![UserPart::Image(image)],
    }));
    assert_eq!(ledger.estimate(&prefix, history.messages()), 5_106 + IMAGE_TOKENS + 4);

    let total = Usage { total_tokens: Some(7_000), ..usage };
    ledger.replied(Some(&total), &prefix, history.messages());
    assert_eq!(ledger.estimate(&prefix, history.messages()), 7_000, "a reported total wins");
}

#[test]
fn reported_usage_near_the_top_of_u64_saturates_the_estimate_instead_of_wrapping() {
    let prefix = Prefix::of("m", "sys", &[]);
    let mut history = History::from_messages([user("hi")]);
    let cases = [
        Usage { input_tokens: Some(u64::MAX), output_tokens: Some(1), ..Usage::default() },
        Usage { total_tokens: Some(u64::MAX), ..Usage::default() },
    ];
    for usage in cases {
        let mut ledger = Ledger::default();
        ledger.replied(Some(&usage), &prefix, history.messages());
        assert_eq!(ledger.estimate(&prefix, history.messages()), u64::MAX, "{usage:?}");
        history.push(answer("more after the anchor"));
        assert_eq!(ledger.estimate(&prefix, history.messages()), u64::MAX, "{usage:?}");
        assert!(limits().over_threshold(u64::MAX), "{usage:?}");
    }
}

#[test]
fn another_model_prompt_or_tool_set_or_a_change_at_or_before_the_anchor_estimates_the_whole() {
    let prefix = Prefix::of("m", "", &[]);
    let history = History::from_messages([user("hello"), answer("hi"), user("more")]);
    let usage = Usage { total_tokens: Some(9_000), ..Usage::default() };
    let anchored = |history: &History| {
        let mut ledger = Ledger::default();
        ledger.replied(Some(&usage), &prefix, &history.messages()[..2]);
        ledger
    };
    let ledger = anchored(&history);
    assert_eq!(ledger.estimate(&prefix, history.messages()), 9_000 + 1 + 4);
    let whole =
        |prefix: &Prefix, messages: &[Arc<Message>]| Ledger::default().estimate(prefix, messages);

    for other in [Prefix::of("other", "", &[]), Prefix::of("m", "be brief", &[])] {
        assert_eq!(ledger.estimate(&other, history.messages()), whole(&other, history.messages()));
    }
    for at in [0, 1] {
        let mut edited = history.clone();
        let mut index = 0;
        edited.edit(|message| {
            index += 1;
            (index - 1 == at).then(|| message.clone())
        });
        assert_eq!(
            ledger.estimate(&prefix, edited.messages()),
            whole(&prefix, edited.messages()),
            "{at}"
        );
    }
    let mut after = history.clone();
    after.edit(|message| (text_of(message) == "more").then(|| user("MORE")));
    assert_eq!(
        ledger.estimate(&prefix, after.messages()),
        9_000 + 1 + 4,
        "a change after it keeps it"
    );
    let mut shorter = history.clone();
    shorter.splice(0..2, Vec::new());
    assert_eq!(ledger.estimate(&prefix, shorter.messages()), whole(&prefix, shorter.messages()));
    let mut unreported = Ledger::default();
    unreported.replied(None, &prefix, history.messages());
    assert_eq!(
        unreported.estimate(&prefix, history.messages()),
        whole(&prefix, history.messages())
    );
}

fn calls(ids: &[&str]) -> Message {
    let items = ids
        .iter()
        .map(|id| {
            let call = ToolUse {
                id: (*id).into(),
                name: "read".into(),
                arguments: serde_json::json!({ "path": id }),
            };
            Reply::call_item(&call)
        })
        .collect();
    Message::Reply(Reply { items, ..Reply::said("m", "") })
}

fn batch(sizes: &[(&str, usize)]) -> Message {
    let parts = sizes
        .iter()
        .map(|(id, tokens)| UserPart::Result {
            call_id: (*id).into(),
            name: "read".into(),
            text: padding(*tokens),
            is_error: false,
        })
        .collect();
    Message::User(UserMessage { author: Author::User, parts })
}

fn step_name(step: &Step) -> &'static str {
    match step {
        Step::Send { .. } => "send",
        Step::Clear(_) => "clear",
        Step::Summarize(_) => "summarize",
        Step::Trim(_) => "trim",
    }
}

fn result_ids(messages: &[Arc<Message>]) -> Vec<String> {
    messages
        .iter()
        .filter_map(|message| message.as_user())
        .flat_map(|user| &user.parts)
        .filter_map(|part| match part {
            UserPart::Result { call_id, .. } => Some(call_id.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn the_trim_cap_is_the_largest_that_frees_the_excess_and_never_under_500_tokens() {
    let cases: [(&str, Vec<u64>, u64, u64); 6] = [
        ("nothing to free", vec![3_000, 1_000], 0, 3_000),
        ("the largest alone pays", vec![10_000, 1_000], 4_000, 6_000),
        ("two share the cut evenly", vec![10_000, 8_000], 6_000, 6_000),
        ("a result under the cap is left whole", vec![10_000, 8_000, 700], 6_000, 6_000),
        ("too much to free stops at the floor", vec![2_000, 2_000], 10_000, 500),
        ("no results", vec![], 1_000, 500),
    ];
    for (label, sizes, excess, cap) in cases {
        assert_eq!(cap_for(&sizes, excess), cap, "{label}");
    }
}

#[test]
fn a_shortened_output_keeps_its_head_and_tail_names_the_cut_and_fits_its_cap() {
    let text = format!("HEAD{}TAIL", "\u{00e9}".repeat(10_000));
    let short = shortened(&text, 500);
    assert!(short.len() <= 500 * 4, "{}", short.len());
    assert!(short.starts_with("HEAD") && short.ends_with("TAIL"), "{short}");
    assert!(short.contains("bytes cut here to fit the context window"), "{short}");
    assert!(short.contains("call the tool again more narrowly"), "{short}");
    assert_eq!(shortened("small", 500), "small", "an output under its cap stays whole");
    assert_eq!(shortened(&short, 500), short, "a shortened output is not cut again");
}

#[test]
fn a_newest_tool_batch_that_does_not_fit_the_window_is_shortened_until_it_fits() {
    let messages = arcs(vec![
        user("read the three files"),
        calls(&["a", "b", "c"]),
        batch(&[("a", 99_000), ("b", 99_000), ("c", 1_000)]),
    ]);
    let mut history = History::from_messages(messages.iter().map(|m| (**m).clone()));
    let mut compactor = Compactor::default();
    let summary = Summary::in_place(history.messages(), limits(), &prefix());
    assert_eq!(summary, None, "a summary would replace less than it keeps");
    let step = compactor.decide(&prefix(), history.messages(), limits());
    let Step::Trim(trimming) = step else { panic!("a trim, not {}", step_name(&step)) };
    assert_eq!(trimming.results, 2, "only the two oversized outputs are shortened");
    compactor.trim(&mut history, &trimming);
    let next = compactor.decide(&prefix(), history.messages(), limits());
    assert!(matches!(next, Step::Send { .. }), "it fits once shortened: {}", step_name(&next));
    assert_eq!(result_ids(history.messages()), ["a", "b", "c"], "every call keeps its output");
    let texts = results(history.messages());
    assert!(texts[0].contains("bytes cut here") && texts[1].contains("bytes cut here"));
    assert_eq!(texts[2], padding(1_000), "a small output stays whole");
}

#[test]
fn a_newest_batch_followed_by_notes_is_still_the_one_shortened() {
    let messages = arcs(vec![
        user("go"),
        calls(&["a"]),
        batch(&[("a", 250_000)]),
        Message::note("<remex:nudge>say something</remex:nudge>"),
        user("and hurry"),
    ]);
    let step = Compactor::default().decide(&prefix(), &messages, limits());
    assert_eq!(step_name(&step), "trim");
}

#[test]
fn an_overflow_the_estimate_missed_gauges_the_rest_of_the_step_until_a_reply_reports_usage() {
    let messages = arcs(vec![user("read it"), calls(&["a"]), batch(&[("a", 150_000)])]);
    let mut compactor = Compactor::default();
    let step = compactor.decide(&prefix(), &messages, limits());
    assert_eq!(step_name(&step), "send", "150k tokens look under a 200k window");
    let mut history = History::from_messages(messages.iter().map(|m| (**m).clone()));
    let summary = compactor.overflowed(history.messages(), limits()).expect("a summary");
    compactor.summarized(&mut history, summary, Some(&said("## Goal\nread it"))).unwrap();
    let step = compactor.decide(&prefix(), history.messages(), limits());
    let Step::Trim(trimming) = step else { panic!("a trim, not {}", step_name(&step)) };
    compactor.trim(&mut history, &trimming);
    let step = compactor.decide(&prefix(), history.messages(), limits());
    assert_eq!(step_name(&step), "send", "it fits the gauged window once shortened");
    let kept = results(history.messages())[0].len() as u64 / 4;
    assert!(kept < 150_000 * 183_616 / 200_000, "cut below what the provider refused: {kept}");
    compactor.replied(None, &prefix(), &messages);
    assert_eq!(step_name(&compactor.decide(&prefix(), &messages, limits())), "send");
}

fn one_long_turn(request: Message) -> Vec<Arc<Message>> {
    let mut messages = vec![request];
    for round in 0..6 {
        let id = format!("c{round}");
        messages.push(calls(&[id.as_str()]));
        messages.push(batch(&[(id.as_str(), 15_000)]));
    }
    arcs(messages)
}

#[test]
fn the_latest_request_a_summary_replaces_comes_back_word_for_word_right_after_it() {
    let frame = crate::agent::entries::cwd_frame(std::path::Path::new("/w/proj"));
    let mut request = user("fix the bug in src/a.rs exactly as described");
    let Message::User(asked) = &mut request else { panic!("a request") };
    asked.parts.push(frame.clone());
    for overflowed in [false, true] {
        let messages = one_long_turn(request.clone());
        let mut history = History::from_messages(messages.iter().map(|m| (**m).clone()));
        let summary = match overflowed {
            false => Summary::in_place(history.messages(), limits(), &prefix()),
            true => Summary::after_overflow(history.messages(), limits()),
        };
        let mut compactor = Compactor::default();
        let reply = said("## Goal\nfix it");
        let applied = compactor.summarized(&mut history, summary.unwrap(), Some(&reply)).unwrap();
        let held = history.messages();
        assert!(text_of(&held[0]).starts_with("<remex:summary>"), "{overflowed}");
        assert_eq!(*held[1], request, "{overflowed}: the request follows the summary as it was");
        assert!(matches!(&*held[2], Message::Reply(_)), "{overflowed}: then the kept work");
        assert_eq!(applied.removed, messages.len() + 1 - held.len(), "{overflowed}: not counted");
        let frames = held.iter().filter(|m| crate::agent::entries::cwd_frame_in(m).is_some());
        assert_eq!(frames.count(), 1, "{overflowed}: the frame rides with the request only");
    }
}

#[test]
fn a_request_too_large_to_keep_or_already_in_the_kept_tail_is_not_carried() {
    let huge = one_long_turn(user(&padding(30_000)));
    let mut history = History::from_messages(huge.iter().map(|m| (**m).clone()));
    let summary = Summary::in_place(history.messages(), limits(), &prefix()).unwrap();
    Compactor::default().summarized(&mut history, summary, Some(&said("## Goal\nx"))).unwrap();
    assert!(matches!(&*history.messages()[1], Message::Reply(_)), "the summary holds it alone");

    let mut history = History::from_messages(text_heavy().iter().map(|m| (**m).clone()));
    let summary = Summary::in_place(history.messages(), limits(), &prefix()).unwrap();
    Compactor::default().summarized(&mut history, summary, Some(&said("## Goal\nx"))).unwrap();
    let requests = history.messages().iter().filter(|m| text_of(m) == "next").count();
    assert_eq!(requests, 1, "the newest request stays where it was, once");
}

#[test]
fn clearing_never_touches_outputs_the_model_has_not_answered_even_with_notes_after_them() {
    let mut messages = tool_heavy(4, 11_000).iter().map(|m| (**m).clone()).collect::<Vec<_>>();
    messages.push(calls(&["a", "b", "c"]));
    messages.push(batch(&[("a", 11_000), ("b", 11_000), ("c", 11_000)]));
    messages.push(Message::note("<remex:nudge>say something</remex:nudge>"));
    messages.push(user("and hurry"));
    let messages = arcs(messages);
    let plan = Clearing::plan(&messages, limits().keep_recent());
    let mut history = History::from_messages(messages.iter().map(|m| (**m).clone()));
    plan.apply(&mut history);
    let after = results(history.messages());
    assert_eq!(after.len(), 7);
    assert!(after[..4].iter().all(|text| text == CLEARED_OUTPUT), "older outputs go: {plan:?}");
    assert!(after[4..].iter().all(|text| text != CLEARED_OUTPUT), "the unanswered batch stays");
}

#[test]
fn after_an_overflow_a_trim_is_offered_only_when_the_newest_batch_has_output_to_shorten() {
    let read = |tokens: usize| vec![user("go"), calls(&["a"]), batch(&[("a", tokens)])];
    let cases: [(&str, Vec<Message>, bool, bool); 4] = [
        ("a large newest batch", read(30_000), true, true),
        ("no overflow seen yet", read(30_000), false, false),
        ("outputs too small to shorten", read(400), true, false),
        ("no tool output at all", vec![user(&padding(30_000))], true, false),
    ];
    for (label, messages, overflowed, offered) in cases {
        let messages = arcs(messages);
        let mut compactor = Compactor::default();
        if overflowed {
            let _ = compactor.overflowed(&messages, limits());
        }
        assert_eq!(compactor.trims_after_overflow(&messages, limits()), offered, "{label}");
    }
}

fn chat(rounds: usize, tokens: usize) -> Vec<Arc<Message>> {
    let mut messages = Vec::new();
    for _ in 0..rounds {
        messages.push(user(&padding(tokens)));
        messages.push(answer("ok"));
    }
    messages.push(user("next"));
    arcs(messages)
}

#[test]
fn an_in_place_summary_asks_for_32000_tokens_at_most_and_never_more_than_the_window_leaves() {
    let learned = Limits::new(Some(32_768), 64_000);
    let cases = [
        ("room for the whole summary", chat(10, 15_000), limits(), Some(32_000)),
        ("a window learned below the summary size", chat(10, 2_000), learned, Some(4_000)),
        ("no room left to answer in", chat(3, 30_000), learned, None),
    ];
    for (label, messages, limits, at_least) in cases {
        let summary = Summary::in_place(&messages, limits, &prefix());
        let Some(at_least) = at_least else {
            assert_eq!(summary, None, "{label}");
            continue;
        };
        let Some(Summary { ask: Ask::InPlace { messages: asked, max_tokens }, .. }) = summary
        else {
            panic!("{label}: an in-place summary")
        };
        let sent: u64 = asked.iter().map(|m| message_tokens(m)).sum();
        assert!(max_tokens >= at_least && max_tokens <= 32_000, "{label}: {max_tokens}");
        assert!(sent + max_tokens <= limits.window - 4_096, "{label}: {sent} + {max_tokens}");
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Compactions {
    summaries: usize,
    trims: usize,
    clears: usize,
}

fn reading_in_chunks(window: u64, chunks: usize, chunk_tokens: usize) -> Compactions {
    let limits = Limits::new(Some(window), MAX_OUTPUT);
    let mut history = History::from_messages([
        user("document every module"),
        calls(&["a", "b", "c"]),
        batch(&[("a", 6_000), ("b", 6_000), ("c", 6_000)]),
    ]);
    let mut compactor = Compactor::default();
    let mut seen = Compactions::default();
    for chunk in 0..chunks {
        for _ in 0..10 {
            match compactor.decide(&prefix(), history.messages(), limits) {
                Step::Send { .. } => break,
                Step::Clear(clearing) => {
                    seen.clears += 1;
                    compactor.clear(&mut history, &clearing);
                }
                Step::Trim(trimming) => {
                    seen.trims += 1;
                    compactor.trim(&mut history, &trimming);
                }
                Step::Summarize(summary) => {
                    seen.summaries += 1;
                    let _ = compactor.summarized(&mut history, summary, Some(&said("## Goal\nx")));
                }
            }
        }
        let id = format!("r{chunk}");
        history.push(calls(&[id.as_str()]));
        compactor.replied(None, &prefix(), history.messages());
        history.push(batch(&[(id.as_str(), chunk_tokens)]));
    }
    seen
}

#[test]
fn reading_in_chunks_clears_old_output_and_never_trims_a_request_that_fits_the_window() {
    let runs = [(32_000, 12, 2_000), (24_000, 12, 2_000), (200_000, 40, 6_000)];
    for (window, chunks, tokens) in runs {
        let seen = reading_in_chunks(window, chunks, tokens);
        assert_eq!((seen.summaries, seen.trims), (0, 0), "{window}: {seen:?}");
        assert!(seen.clears > 0, "{window}: {seen:?}");
    }
}

#[test]
fn a_request_that_fits_the_window_or_would_free_under_500_tokens_is_not_trimmed() {
    let cases = [("fits the window", 180_000, "send"), ("over the window", 196_000, "trim")];
    for (label, tokens, want) in cases {
        let messages = arcs(vec![user("go"), calls(&["a"]), batch(&[("a", tokens)])]);
        let step = Compactor::default().decide(&prefix(), &messages, limits());
        assert_eq!(step_name(&step), want, "{label}");
    }
    let small = Limits::new(Some(2_000), 100);
    let messages = arcs(vec![user("go"), calls(&["a"]), batch(&[("a", 1_950)])]);
    let step = Compactor::default().decide(&prefix(), &messages, small);
    assert_eq!(step_name(&step), "send", "a trim that frees under 500 tokens is skipped");
}
