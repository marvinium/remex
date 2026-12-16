use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;

use super::inert_text::inert;

const APP: &str = "remex";

pub(super) const MESSAGE_LIMIT: usize = 2048;

pub(super) const CLEAR: &str = "\x1b]7501;state=clear\x1b\\";

pub(super) const WORKING: &str = "working";

pub(super) const DONE: &str = "done";

pub(super) const IDLE: &str = "idle";

pub(super) fn report(state: &str) -> String {
    format!("\x1b]7501;state={state}:app={APP}\x1b\\")
}

pub(super) const BLOCKED_ON_A_QUESTION: &str = "blocked:kind=question";

pub(super) fn error_report(message: &str) -> String {
    report_with_msg("error", message)
}

pub(super) fn report_with_msg(state: &str, message: &str) -> String {
    let line = status_message(message);
    if line.is_empty() {
        return report(state);
    }
    format!("\x1b]7501;state={state}:app={APP}:msg={}\x1b\\", STANDARD.encode(line))
}

fn status_message(message: &str) -> String {
    let first = message.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or_default();
    let mut line = String::new();
    for c in inert(first).chars().filter(|c| *c != '\t') {
        if line.len() + c.len_utf8() > MESSAGE_LIMIT {
            break;
        }
        line.push(c);
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decoded_msg(report: &str) -> String {
        let field = report
            .strip_prefix("\x1b]7501;state=error:app=remex:msg=")
            .and_then(|r| r.strip_suffix("\x1b\\"))
            .expect("an error report carrying msg");
        String::from_utf8(STANDARD.decode(field).expect("standard base64")).expect("utf-8")
    }

    #[test]
    fn an_error_message_is_the_first_line_without_control_characters() {
        let cases = [
            ("boom", "boom"),
            ("first line\nsecond line", "first line"),
            ("\n\n  the cause\r\nmore", "the cause"),
            ("tab\there\x1b[31m red\x07", "tabhere[31m red"),
            ("caf\u{e9} \u{1f600}", "caf\u{e9} \u{1f600}"),
        ];
        for (message, expected) in cases {
            assert_eq!(decoded_msg(&error_report(message)), expected, "{message:?}");
        }
    }

    #[test]
    fn an_error_message_is_cut_on_a_char_boundary_at_2048_bytes() {
        let ascii = "a".repeat(MESSAGE_LIMIT + 10);
        assert_eq!(decoded_msg(&error_report(&ascii)).len(), MESSAGE_LIMIT);
        let wide = "\u{e9}".repeat(MESSAGE_LIMIT);
        let decoded = decoded_msg(&error_report(&wide));
        assert!(decoded.len() <= MESSAGE_LIMIT, "{}", decoded.len());
        assert_eq!(decoded.len(), MESSAGE_LIMIT, "two-byte chars fill the cap exactly");
        let odd = format!("a{wide}");
        assert_eq!(decoded_msg(&error_report(&odd)).len(), MESSAGE_LIMIT - 1);
    }

    #[test]
    fn a_msg_follows_the_app_for_any_state_and_is_left_out_when_nothing_is_printable() {
        let cases = [
            (
                "done",
                "already fixed",
                "\x1b]7501;state=done:app=remex:msg=YWxyZWFkeSBmaXhlZA==\x1b\\",
            ),
            (
                BLOCKED_ON_A_QUESTION,
                "which?\nmore",
                "\x1b]7501;state=blocked:kind=question:app=remex:msg=d2hpY2g/\x1b\\",
            ),
            (BLOCKED_ON_A_QUESTION, "", "\x1b]7501;state=blocked:kind=question:app=remex\x1b\\"),
            ("done", "\x07", "\x1b]7501;state=done:app=remex\x1b\\"),
        ];
        for (state, message, expected) in cases {
            assert_eq!(report_with_msg(state, message), expected, "{state} {message:?}");
        }
    }

    #[test]
    fn an_error_with_nothing_printable_reports_without_msg() {
        assert_eq!(error_report("\n\x1b\n"), "\x1b]7501;state=error:app=remex\x1b\\");
    }
}
