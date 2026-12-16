pub const OUTCOME_PREFIX: &str = "OUTCOME ";

pub const DONE: &str = "done";
pub const BLOCKED: &str = "blocked";
pub const DROPPED: &str = "dropped";

pub const DETAIL_SEPARATORS: [char; 4] = [':', '\u{2014}', '\u{2013}', '-'];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Done,
    Blocked(Option<String>),
    Dropped(Option<String>),
}

pub fn stated_outcome(final_message: &str) -> Outcome {
    parse(final_message).unwrap_or(Outcome::Done)
}

pub fn well_formed(final_message: &str) -> bool {
    parse(final_message).is_some()
}

fn parse(final_message: &str) -> Option<Outcome> {
    let last = final_message.lines().map(str::trim).rfind(|l| !l.is_empty())?;
    let rest = last.strip_prefix(OUTCOME_PREFIX)?;
    let word_end = rest
        .find(|c: char| c.is_whitespace() || DETAIL_SEPARATORS.contains(&c))
        .unwrap_or(rest.len());
    let (word, tail) = rest.split_at(word_end);
    let tail = tail.trim_start();
    let detail = tail.strip_prefix(DETAIL_SEPARATORS).unwrap_or(tail).trim();
    let detail = Some(detail).filter(|d| !d.is_empty()).map(str::to_string);
    match word {
        DONE => Some(Outcome::Done),
        BLOCKED => Some(Outcome::Blocked(detail)),
        DROPPED => Some(Outcome::Dropped(detail)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn some(text: &str) -> Option<String> {
        Some(text.to_string())
    }

    #[test]
    fn the_last_non_empty_line_states_the_outcome_and_anything_else_is_done_without_detail() {
        let question = "Which of the two date formats should the parser accept?";
        let cases = [
            ("all good\nOUTCOME done", Outcome::Done),
            ("OUTCOME done", Outcome::Done),
            ("OUTCOME done and more words", Outcome::Done),
            (
                &format!("report\nOUTCOME blocked {question}") as &str,
                Outcome::Blocked(some(question)),
            ),
            (
                "report\nOUTCOME dropped The test already passes on this checkout.",
                Outcome::Dropped(some("The test already passes on this checkout.")),
            ),
            ("OUTCOME dropped   padded reason  ", Outcome::Dropped(some("padded reason"))),
            ("OUTCOME blocked\twhich one?", Outcome::Blocked(some("which one?"))),
            ("OUTCOME blocked", Outcome::Blocked(None)),
            ("OUTCOME blocked    ", Outcome::Blocked(None)),
            (
                "report\nOUTCOME dropped no change needed\n\n  \n",
                Outcome::Dropped(some("no change needed")),
            ),
            ("report\r\nOUTCOME blocked which?\r\n", Outcome::Blocked(some("which?"))),
            ("  OUTCOME dropped indented", Outcome::Dropped(some("indented"))),
            ("OUTCOME blocked which?\nthen a trailing line", Outcome::Done),
            ("OUTCOME  blocked two spaces", Outcome::Done),
            ("OUTCOME blockedly", Outcome::Done),
            ("OUTCOME nope", Outcome::Done),
            ("outcome blocked lowercase", Outcome::Done),
            ("OUTCOME: blocked colon", Outcome::Done),
            ("OUTCOME blocked: which format?", Outcome::Blocked(some("which format?"))),
            ("OUTCOME blocked:which format?", Outcome::Blocked(some("which format?"))),
            ("OUTCOME dropped \u{2014} already there.", Outcome::Dropped(some("already there."))),
            ("OUTCOME dropped\u{2014}already there.", Outcome::Dropped(some("already there."))),
            ("OUTCOME dropped \u{2013} already there.", Outcome::Dropped(some("already there."))),
            ("OUTCOME dropped - already there.", Outcome::Dropped(some("already there."))),
            ("OUTCOME blocked:", Outcome::Blocked(None)),
            ("OUTCOME done.", Outcome::Done),
            ("OUTCOME blocked; which?", Outcome::Done),
            ("OUTCOME : blocked", Outcome::Done),
            ("`OUTCOME blocked: quoted`", Outcome::Done),
            ("`OUTCOME blocked quoted`", Outcome::Done),
            ("OUTCOME", Outcome::Done),
            ("just a report", Outcome::Done),
            ("", Outcome::Done),
            ("\n \n", Outcome::Done),
        ];
        for (message, expected) in cases {
            assert_eq!(stated_outcome(message), expected, "{message:?}");
        }
    }

    #[test]
    fn only_a_last_line_in_the_stated_format_is_well_formed() {
        let cases = [
            ("report\nOUTCOME done", true),
            ("OUTCOME done and more words", true),
            ("report\nOUTCOME blocked which?", true),
            ("OUTCOME blocked", true),
            ("report\nOUTCOME dropped already there\n\n", true),
            ("report", false),
            ("", false),
            ("report. OUTCOME done", false),
            ("OUTCOME done\nAssumption: lowercase first.", false),
            ("```text\nOUTCOME done\n```", false),
            ("`OUTCOME done`", false),
            ("OUTCOME blocked: which?", true),
            ("OUTCOME dropped \u{2014} already there", true),
            ("OUTCOME done: checked", true),
            ("OUTCOME done.", false),
            ("```text\nOUTCOME blocked: which?\n```", false),
            ("report; OUTCOME dropped \u{2014} none", false),
            ("OUTCOME  done", false),
            ("OUTCOME nope", false),
            ("OUTCOME", false),
        ];
        for (message, expected) in cases {
            assert_eq!(well_formed(message), expected, "{message:?}");
        }
    }

    #[test]
    fn each_outcome_names_its_wire_word() {
        assert_eq!([DONE, BLOCKED, DROPPED], ["done", "blocked", "dropped"]);
        assert_eq!(OUTCOME_PREFIX, "OUTCOME ");
    }
}
