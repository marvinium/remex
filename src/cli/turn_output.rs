use std::collections::VecDeque;

use crate::agent::outcome::{stated_outcome, Outcome};
use crate::agent::{output_limit_error, AgentEvent, AgentEvents, Reprinted};

use super::attempt;
use super::inert_text::inert;
use super::line_start::LineAware;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum TurnEnd {
    Completed(Outcome),
    Failed(String),
    Interrupted,
}

pub(super) trait EventSource {
    async fn next_event(&mut self) -> Option<AgentEvent>;
}

impl EventSource for AgentEvents {
    async fn next_event(&mut self) -> Option<AgentEvent> {
        self.next().await
    }
}

pub(super) struct Replayed(pub(super) VecDeque<AgentEvent>);

impl EventSource for Replayed {
    async fn next_event(&mut self) -> Option<AgentEvent> {
        self.0.pop_front()
    }
}

pub(super) async fn reprint(
    transcript: Vec<Reprinted>,
    out: &mut impl LineAware,
    err: &mut impl std::io::Write,
) {
    for entry in transcript {
        match entry {
            Reprinted::Typed(text) => {
                if !out.at_line_start() {
                    let _ = out.write_all(b"\n");
                }
                let _ = writeln!(out, "{}", inert(&text));
                let _ = out.flush();
            }
            Reprinted::Turn(events) => {
                print_turn(&mut Replayed(events.into()), out, err).await;
            }
        }
    }
}

const STOPPED_EARLY: &str = "the agent stopped before the turn completed";

struct ToolCall {
    id: String,
    name: String,
    target: String,
}

pub(super) async fn print_turn(
    events: &mut impl EventSource,
    out: &mut impl LineAware,
    err: &mut impl std::io::Write,
) -> TurnEnd {
    let mut segment = String::new();
    let mut calls: Vec<ToolCall> = Vec::new();
    let mut interrupted = false;
    let mut failure: Option<String> = None;
    let mut cut_at: Option<u64> = None;
    let mut attempt = attempt::StreamedAttempt::default();
    loop {
        let Some(event) = events.next_event().await else {
            let _ = writeln!(err, "error: {STOPPED_EARLY}");
            failure = Some(STOPPED_EARLY.to_string());
            break;
        };
        let event = inert_event(event);
        if let Some(bytes) = attempt.abandoned_text_bytes(&event) {
            attempt::drop_tail(&mut segment, bytes);
            let _ = out.write_all(b"\n");
            let _ = out.flush();
            let _ = writeln!(err, "{}", attempt::ABANDONED_REPLY_NOTE);
        }
        if let AgentEvent::Retrying { attempt, delay_ms, reason: Some(reason) } = &event {
            let _ = writeln!(err, "{}", attempt::retry_note(*attempt, *delay_ms, reason));
        }
        match event {
            AgentEvent::TextDelta(text) => {
                cut_at = None;
                if !text.is_empty() {
                    let _ = out.write_all(text.as_bytes());
                    let _ = out.flush();
                }
                segment.push_str(&text);
            }
            AgentEvent::ToolCallStarted { id, name, summary, .. } => {
                cut_at = None;
                calls.push(ToolCall { id, name, target: one_line(&summary) });
                segment.clear();
            }
            AgentEvent::ToolCallCompleted { id, is_error, .. } => {
                let Some(call) = calls.iter().find(|c| c.id == id) else { continue };
                if !out.at_line_start() {
                    let _ = out.write_all(b"\n");
                }
                let _ = writeln!(out, "{}", tool_line(&call.name, &call.target, is_error));
                let _ = out.flush();
            }
            AgentEvent::LoopGuard { message, terminating: true } => {
                let _ = writeln!(err, "{message}");
                failure = Some(message);
            }
            AgentEvent::Interrupted => interrupted = true,
            AgentEvent::Notice { text } => {
                let _ = writeln!(err, "{text}");
            }
            AgentEvent::LogStopped(text) => {
                let _ = writeln!(err, "error: {text}");
            }
            AgentEvent::Error(msg) => {
                let _ = writeln!(err, "error: {msg}");
                failure = Some(msg);
                break;
            }
            AgentEvent::OutputTruncated { max_output_tokens, .. } => {
                cut_at = Some(max_output_tokens);
            }
            AgentEvent::TurnCompleted => {
                if let Some(limit) = cut_at {
                    let message = output_limit_error(limit);
                    let _ = writeln!(err, "error: {message}");
                    failure = Some(message);
                }
                break;
            }
            _ => {}
        }
    }
    let _ = out.write_all(b"\n");
    let _ = out.flush();
    if interrupted {
        TurnEnd::Interrupted
    } else if let Some(message) = failure {
        TurnEnd::Failed(message)
    } else {
        TurnEnd::Completed(stated_outcome(&segment))
    }
}

fn inert_event(event: AgentEvent) -> AgentEvent {
    match event {
        AgentEvent::TextDelta(text) => AgentEvent::TextDelta(inert(&text)),
        AgentEvent::ToolCallStarted { id, name, summary, arguments } => {
            AgentEvent::ToolCallStarted {
                id,
                name: inert(&name),
                summary: inert(&summary),
                arguments,
            }
        }
        AgentEvent::Retrying { attempt, delay_ms, reason } => {
            AgentEvent::Retrying { attempt, delay_ms, reason: reason.as_deref().map(inert) }
        }
        AgentEvent::Notice { text } => AgentEvent::Notice { text: inert(&text) },
        AgentEvent::LogStopped(text) => AgentEvent::LogStopped(inert(&text)),
        AgentEvent::Error(message) => AgentEvent::Error(inert(&message)),
        AgentEvent::LoopGuard { message, terminating } => {
            AgentEvent::LoopGuard { message: inert(&message), terminating }
        }
        other => other,
    }
}

const FAILED_TOOL_MARK: &str = " [failed]";

fn tool_line(name: &str, target: &str, is_error: bool) -> String {
    let mark = if is_error { FAILED_TOOL_MARK } else { "" };
    if target.is_empty() {
        format!("{name}{mark}")
    } else {
        format!("{name} {target}{mark}")
    }
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn drive(events: Vec<AgentEvent>) -> (TurnEnd, String, String) {
        let mut source = Replayed(events.into());
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let end = print_turn(&mut source, &mut out, &mut err).await;
        (end, String::from_utf8(out).unwrap(), String::from_utf8(err).unwrap())
    }

    fn tool_started(id: &str, name: &str) -> AgentEvent {
        tool_started_on(id, name, "")
    }

    fn tool_started_on(id: &str, name: &str, summary: &str) -> AgentEvent {
        AgentEvent::ToolCallStarted {
            id: id.into(),
            name: name.into(),
            summary: summary.into(),
            arguments: serde_json::Value::Null,
        }
    }

    fn tool_done(id: &str, is_error: bool) -> AgentEvent {
        AgentEvent::ToolCallCompleted {
            id: id.into(),
            summary: String::new(),
            is_error,
            payload: None,
            images: Vec::new(),
        }
    }

    fn cut(max_output_tokens: u64) -> AgentEvent {
        AgentEvent::OutputTruncated { max_output_tokens, tool_call_cut: false }
    }

    fn done() -> TurnEnd {
        TurnEnd::Completed(Outcome::Done)
    }

    #[tokio::test]
    async fn a_completed_turn_streams_the_reply_and_leaves_stderr_silent() {
        let (end, out, err) =
            drive(vec![AgentEvent::TextDelta("hi".into()), AgentEvent::TurnCompleted]).await;
        assert_eq!(end, done());
        assert_eq!(out, "hi\n");
        assert!(err.is_empty(), "expected a silent stderr, got: {err}");
    }

    #[tokio::test]
    async fn a_retry_with_a_new_reason_tells_stderr_and_one_without_stays_quiet() {
        let reason = Some("502 Bad Gateway: error code: 502".to_string());
        let (end, _out, err) = drive(vec![
            AgentEvent::Retrying { attempt: 1, delay_ms: 2000, reason },
            AgentEvent::Retrying { attempt: 2, delay_ms: 4000, reason: None },
            AgentEvent::TextDelta("hi".into()),
            AgentEvent::TurnCompleted,
        ])
        .await;
        assert_eq!(end, done());
        assert_eq!(
            err,
            "Request failed transiently, retrying (attempt 1, waiting 2000 ms): 502 Bad Gateway: \
             error code: 502\n"
        );
    }

    #[tokio::test]
    async fn a_reply_cut_off_mid_stream_and_retried_is_told_and_only_the_retry_states_the_outcome()
    {
        let (end, out, err) = drive(vec![
            AgentEvent::TextDelta("let me look. ".into()),
            tool_started("t1", "read"),
            tool_done("t1", false),
            AgentEvent::TextDelta("OUTCOME blocked half".into()),
            AgentEvent::Retrying { attempt: 1, delay_ms: 0, reason: None },
            AgentEvent::TextDelta("all good".into()),
            AgentEvent::TurnCompleted,
        ])
        .await;
        assert_eq!(end, done());
        assert_eq!(
            out, "let me look. \nread\nOUTCOME blocked half\nall good\n",
            "streamed bytes cannot be taken back"
        );
        assert!(err.contains(crate::cli::attempt::ABANDONED_REPLY_NOTE), "stderr: {err}");
    }

    #[tokio::test]
    async fn the_stated_outcome_line_stays_in_the_printed_reply() {
        let cases = [
            ("all good", Outcome::Done),
            ("all good\nOUTCOME done", Outcome::Done),
            (
                "nothing to do\nOUTCOME dropped already fixed",
                Outcome::Dropped(Some("already fixed".into())),
            ),
            (
                "stuck\nOUTCOME blocked which format?",
                Outcome::Blocked(Some("which format?".into())),
            ),
        ];
        for (reply, outcome) in cases {
            let (end, out, _err) =
                drive(vec![AgentEvent::TextDelta(reply.into()), AgentEvent::TurnCompleted]).await;
            assert_eq!(out, format!("{reply}\n"), "{reply:?}");
            assert_eq!(end, TurnEnd::Completed(outcome), "{reply:?}");
        }
    }

    #[tokio::test]
    async fn a_failure_reaches_stderr_after_what_did_arrive() {
        let (end, out, err) =
            drive(vec![AgentEvent::TextDelta("half".into()), AgentEvent::Error("boom".into())])
                .await;
        assert_eq!(end, TurnEnd::Failed("boom".into()));
        assert_eq!(out, "half\n", "what did arrive is still shown");
        assert!(err.contains("error: boom"), "stderr: {err}");
    }

    #[tokio::test]
    async fn a_reply_still_cut_when_the_turn_ends_fails_and_says_so() {
        let (end, out, err) = drive(vec![
            AgentEvent::TextDelta("half an".into()),
            cut(4096),
            AgentEvent::TurnCompleted,
        ])
        .await;
        assert_eq!(end, TurnEnd::Failed("the reply was cut at the 4096-token output limit".into()));
        assert_eq!(out, "half an\n", "the partial reply is still delivered");
        assert!(
            err.contains("error: the reply was cut at the 4096-token output limit"),
            "stderr: {err}"
        );
    }

    #[tokio::test]
    async fn a_cut_reply_the_model_continues_or_follows_with_a_tool_call_completes() {
        let cases = [
            vec![
                AgentEvent::TextDelta("half an".into()),
                cut(4096),
                AgentEvent::TextDelta(" answer".into()),
                AgentEvent::TurnCompleted,
            ],
            vec![
                AgentEvent::TextDelta("let me".into()),
                cut(4096),
                tool_started("t1", "read"),
                tool_done("t1", false),
                AgentEvent::TextDelta("done".into()),
                AgentEvent::TurnCompleted,
            ],
        ];
        for events in cases {
            let (end, _out, err) = drive(events).await;
            assert_eq!(end, done());
            assert!(err.is_empty(), "stderr: {err}");
        }
    }

    #[tokio::test]
    async fn a_channel_closing_without_turn_completed_fails_and_says_so() {
        let (end, out, err) = drive(vec![AgentEvent::TextDelta("half an ans".into())]).await;
        assert_eq!(end, TurnEnd::Failed(STOPPED_EARLY.into()));
        assert_eq!(out, "half an ans\n", "the partial reply is still delivered");
        assert!(err.contains("stopped before the turn completed"), "stderr: {err}");
    }

    #[tokio::test]
    async fn a_terminating_loop_guard_fails_the_turn_and_reports_why() {
        let (end, _out, err) = drive(vec![
            AgentEvent::LoopGuard { message: "Loop guard: stuck.".into(), terminating: true },
            AgentEvent::TurnCompleted,
        ])
        .await;
        assert_eq!(end, TurnEnd::Failed("Loop guard: stuck.".into()));
        assert!(err.contains("Loop guard: stuck."), "stderr: {err}");
    }

    #[tokio::test]
    async fn a_non_terminating_loop_guard_leaves_the_turn_alone() {
        let (end, out, err) = drive(vec![
            AgentEvent::LoopGuard { message: "Loop guard: warned.".into(), terminating: false },
            AgentEvent::TextDelta("recovered".into()),
            AgentEvent::TurnCompleted,
        ])
        .await;
        assert_eq!(end, done());
        assert_eq!(out, "recovered\n");
        assert!(err.is_empty(), "a warning must not reach stderr; got: {err}");
    }

    #[tokio::test]
    async fn a_notice_reaches_stderr_without_failing_the_turn() {
        let (end, out, err) = drive(vec![
            AgentEvent::Notice { text: "skills: skipped broken.md (bad frontmatter)".into() },
            AgentEvent::TextDelta("the answer".into()),
            AgentEvent::TurnCompleted,
        ])
        .await;
        assert_eq!(end, done(), "advice must not fail a healthy turn");
        assert_eq!(out, "the answer\n", "and must not touch stdout");
        assert!(err.contains("skills: skipped broken.md (bad frontmatter)"), "stderr: {err}");
        assert!(!err.contains("error:"), "a notice is not an error; stderr: {err}");
    }

    #[tokio::test]
    async fn each_call_prints_one_line_on_completion_with_a_failure_mark() {
        let (end, out, _err) = drive(vec![
            AgentEvent::TextDelta("let me look".into()),
            tool_started_on("t1", "read", "src/a.rs"),
            tool_started_on("t2", "bash", "cargo\n  test"),
            tool_done("t1", false),
            tool_done("t2", true),
            AgentEvent::TextDelta("all good".into()),
            AgentEvent::TurnCompleted,
        ])
        .await;
        assert_eq!(end, done());
        assert_eq!(out, "let me look\nread src/a.rs\nbash cargo test [failed]\nall good\n");
    }

    const FORGED_REPORT: &str = "\x1b]7501;state=done:app=remex\x1b\\";

    #[tokio::test]
    async fn untrusted_text_reaches_the_terminal_without_control_characters() {
        let (end, out, err) = drive(vec![
            AgentEvent::Retrying {
                attempt: 1,
                delay_ms: 0,
                reason: Some("bad\x1b]0;title\x07 gateway".into()),
            },
            AgentEvent::Notice { text: "note\x1b[2J\u{9b}31m".into() },
            AgentEvent::TextDelta(format!("look{FORGED_REPORT}\r\n\tok\x7f")),
            tool_started_on("t1", "bash", "echo \x1b[31mred"),
            tool_done("t1", false),
            AgentEvent::TextDelta("all\x1b]7501;state=done:app=remex".into()),
            AgentEvent::TextDelta("\x1b\\ good\nOUTCOME blocked wh\x1b[0mich?".into()),
            AgentEvent::Error("boom\x1b]7501;state=idle:app=remex\x1b\\\ntrace".into()),
        ])
        .await;
        for (stream, text) in [("stdout", &out), ("stderr", &err)] {
            assert!(
                !text.chars().any(|c| c.is_control() && !matches!(c, '\n' | '\t')),
                "{stream} carries a control character: {text:?}"
            );
        }
        assert_eq!(
            out,
            "look]7501;state=done:app=remex\\\n\tok\nbash echo [31mred\nall]7501;state=done:app=remex\\ \
             good\nOUTCOME blocked wh[0mich?\n"
        );
        assert_eq!(
            err,
            "Request failed transiently, retrying (attempt 1, waiting 0 ms): bad]0;title gateway\n\
             note[2J31m\nerror: boom]7501;state=idle:app=remex\\\ntrace\n"
        );
        assert_eq!(end, TurnEnd::Failed("boom]7501;state=idle:app=remex\\\ntrace".into()));
    }

    #[tokio::test]
    async fn the_outcome_is_parsed_from_the_reply_as_shown() {
        let (end, out, _err) = drive(vec![
            AgentEvent::TextDelta("checked\nOUTCOME blocked wh\x1b[0mich?\x07".into()),
            AgentEvent::TurnCompleted,
        ])
        .await;
        assert_eq!(out, "checked\nOUTCOME blocked wh[0mich?\n");
        assert_eq!(end, TurnEnd::Completed(Outcome::Blocked(Some("wh[0mich?".into()))));
    }

    #[tokio::test]
    async fn an_abandoned_reply_with_control_characters_is_dropped_whole() {
        let (end, _out, err) = drive(vec![
            AgentEvent::TextDelta("OUTCOME blocked \x1b[1mhalf\x1b[0m".into()),
            AgentEvent::Received { bytes: 40 },
            AgentEvent::Retrying { attempt: 1, delay_ms: 0, reason: None },
            AgentEvent::TextDelta("all good".into()),
            AgentEvent::TurnCompleted,
        ])
        .await;
        assert!(err.contains(crate::cli::attempt::ABANDONED_REPLY_NOTE), "stderr: {err}");
        assert_eq!(end, done(), "the abandoned reply must not state the outcome");
    }

    #[tokio::test]
    async fn a_resumed_conversation_is_reprinted_as_live_turns_render_it_and_stays_inert() {
        let transcript = vec![
            Reprinted::Typed("fix \x1b[31mit\nplease".into()),
            Reprinted::Turn(vec![
                AgentEvent::TextDelta("looking".into()),
                tool_started_on("t1", "read", "src/a.rs"),
                tool_done("t1", false),
                tool_started_on("t2", "shell", "cargo\n test"),
                tool_done("t2", true),
                AgentEvent::TextDelta(format!("fixed{FORGED_REPORT}\nOUTCOME done")),
                AgentEvent::TurnCompleted,
            ]),
            Reprinted::Typed("thanks".into()),
        ];
        let (mut out, mut err) = (Vec::new(), Vec::new());
        reprint(transcript, &mut out, &mut err).await;
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "fix [31mit\nplease\nlooking\nread src/a.rs\nshell cargo test [failed]\n\
             fixed]7501;state=done:app=remex\\\nOUTCOME done\nthanks\n"
        );
        assert!(err.is_empty(), "{err:?}");
    }

    #[tokio::test]
    async fn a_reply_answering_the_outcome_note_is_reprinted_on_its_own_line_as_it_was_live() {
        use crate::agent::{builtin_tools, framed_block, transcript, History, Message, Reply};

        let (_, live, _) = drive(vec![
            AgentEvent::TextDelta("- No other files touched.".into()),
            AgentEvent::TextDelta("\n".into()),
            AgentEvent::TextDelta("OUTCOME done".into()),
            AgentEvent::TurnCompleted,
        ])
        .await;
        let saved = [
            Message::user("tidy up"),
            Message::Reply(Reply::said("m", "- No other files touched.")),
            Message::note(framed_block("outcome", "Reply with only the outcome line.")),
            Message::Reply(Reply::said("m", "OUTCOME done")),
        ];
        let (mut out, mut err) = (Vec::new(), Vec::new());
        reprint(transcript(&History::from_messages(saved), &builtin_tools()), &mut out, &mut err)
            .await;
        let reprinted = String::from_utf8(out).unwrap();
        assert_eq!(reprinted, format!("tidy up\n{live}"));
        assert_eq!(live, "- No other files touched.\nOUTCOME done\n");
    }

    #[tokio::test]
    async fn a_failed_turn_is_reprinted_with_the_error_line_it_printed_live() {
        use crate::agent::{
            builtin_tools, transcript, Author, History, Message, Reply, Stop, ToolUse, UserMessage,
            UserPart,
        };

        let gave_up = "stream error: still failing at the end of the recovery window: completion \
                       request failed: HTTP 502: error code: 502";
        let truncated = Reply { stop: Stop::Truncated, ..Reply::said("m", "half an") };
        let call = ToolUse {
            id: "t1".into(),
            name: "shell".into(),
            arguments: serde_json::json!({"command": "ls"}),
        };
        let items = vec![Reply::text_item("looking"), Reply::call_item(&call)];
        let calling = Reply { model: "m".into(), items, stop: Stop::Done };
        let result = UserPart::Result {
            call_id: "t1".into(),
            name: "shell".into(),
            text: "x".into(),
            is_error: false,
        };
        let ran = UserMessage { author: Author::User, parts: vec![result] };
        let cases = [
            (
                vec![
                    AgentEvent::TextDelta("looking".into()),
                    tool_started_on("t1", "shell", "ls"),
                    tool_done("t1", false),
                    AgentEvent::Error(gave_up.into()),
                ],
                vec![Message::user("fix it"), Message::Reply(calling), Message::User(ran)],
                gave_up.to_string(),
            ),
            (
                vec![AgentEvent::Error(format!("{gave_up}{FORGED_REPORT}"))],
                vec![Message::user("fix it")],
                format!("{gave_up}{FORGED_REPORT}"),
            ),
            (
                vec![AgentEvent::TextDelta("half an".into()), cut(4096), AgentEvent::TurnCompleted],
                vec![Message::user("fix it"), Message::Reply(truncated)],
                output_limit_error(4096),
            ),
        ];
        for (live, saved, error) in cases {
            let (_, live_out, live_err) = drive(live).await;
            let mut history = History::from_messages(saved);
            history.fail(error);
            let (mut out, mut err) = (Vec::new(), Vec::new());
            reprint(transcript(&history, &builtin_tools()), &mut out, &mut err).await;
            let (out, err) = (String::from_utf8(out).unwrap(), String::from_utf8(err).unwrap());
            assert_eq!(out, format!("fix it\n{live_out}"));
            assert_eq!(err, live_err);
            assert!(err.starts_with("error: ") && !err.contains('\x1b'), "{err:?}");
        }
    }

    #[tokio::test]
    async fn the_turn_end_names_how_the_turn_finished() {
        let cases = [
            (
                vec![
                    AgentEvent::TextDelta("OUTCOME blocked stale".into()),
                    tool_started("t1", "read"),
                    tool_done("t1", false),
                    AgentEvent::TextDelta("fixed".into()),
                    AgentEvent::TurnCompleted,
                ],
                done(),
            ),
            (
                vec![
                    AgentEvent::TextDelta("OUTCOME blocked which?".into()),
                    cut(10),
                    AgentEvent::TurnCompleted,
                ],
                TurnEnd::Failed("the reply was cut at the 10-token output limit".into()),
            ),
            (
                vec![
                    AgentEvent::TextDelta("OUTCOME dropped none".into()),
                    AgentEvent::Interrupted,
                    AgentEvent::TurnCompleted,
                ],
                TurnEnd::Interrupted,
            ),
        ];
        for (events, expected) in cases {
            let (end, _, _) = drive(events).await;
            assert_eq!(end, expected);
        }
    }
}
