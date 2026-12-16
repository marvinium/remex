use std::ops::Range;

use async_trait::async_trait;
use serde::Deserialize;

use crate::agent::error::ToolError;
use crate::agent::tool::{FileEdit, Tool, ToolContext, ToolOutput, ToolPayload, WriteAction};
use crate::agent::tools::{arguments, files};

const BYTE_ORDER_MARK: &str = "\u{feff}";
const MAX_LINES_LISTED: usize = 8;

const DESCRIPTION: &str = "Replace exact text in one file. Copy each `old_text` as `read` \
     showed it, without the line numbers, with just enough lines to match one place, or set \
     `replace_all`. Make all changes to one file in one call: `edits` apply in order, each to the \
     text the ones before it left, all or none. Returns the changed lines.";

#[derive(Deserialize)]
struct EditArgs {
    path: String,
    edits: Vec<Replacement>,
}

#[derive(Deserialize)]
struct Replacement {
    old_text: String,
    new_text: String,
    replace_all: Option<bool>,
}

pub(crate) struct EditTool;

#[async_trait]
impl Tool for EditTool {
    fn name(&self) -> &str {
        "edit"
    }

    fn description(&self) -> &str {
        DESCRIPTION
    }

    fn parameters(&self) -> serde_json::Value {
        crate::agent::tools::schema::EDIT.clone()
    }

    fn read_only(&self) -> bool {
        false
    }

    fn write_action(&self) -> WriteAction {
        WriteAction::File
    }

    async fn execute(
        &self,
        args: serde_json::Value,
        ctx: &ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        let args: EditArgs = arguments(args)?;
        let full = ctx.resolve(&args.path)?;
        let shown = files::shown(ctx.root(), &full);
        let before = files::read_text(ctx, &full)?;
        let layout = Layout::of(&before);
        let edited = apply(&layout.body, &layout.crlf_ends, &args.edits).map_err(|failures| {
            ToolError::Execution(unchanged(&shown, &failures, args.edits.len()))
        })?;
        let after = layout.restore(&edited.text, &edited.crlf_ends);
        files::write_atomic(ctx.root(), &full, after.as_bytes())?;
        let reply = format!(
            "Edited {shown}: {}{}",
            line_spans(&edited.text, &edited.changed),
            line_delta(&layout.body, &edited.text)
        );
        let payload = ToolPayload::FileEdit(FileEdit {
            path: full.display().to_string(),
            old: before,
            new: after,
            is_new: false,
        });
        Ok(ToolOutput::with_payload(reply, payload))
    }
}

struct Layout {
    bom: bool,
    crlf_ends: Vec<bool>,
    body: String,
}

impl Layout {
    fn of(text: &str) -> Self {
        let (bom, rest) = match text.strip_prefix(BYTE_ORDER_MARK) {
            Some(rest) => (true, rest),
            None => (false, text),
        };
        let crlf_ends = rest
            .match_indices('\n')
            .map(|(at, _)| rest.as_bytes()[..at].ends_with(b"\r"))
            .collect();
        Self { bom, crlf_ends, body: rest.replace("\r\n", "\n") }
    }

    fn restore(&self, body: &str, crlf_ends: &[bool]) -> String {
        let mut out = String::with_capacity(body.len() + crlf_ends.len() + 3);
        if self.bom {
            out.push_str(BYTE_ORDER_MARK);
        }
        let mut ends = crlf_ends.iter();
        for (index, line) in body.split('\n').enumerate() {
            if index > 0 {
                out.push_str(if ends.next() == Some(&true) { "\r\n" } else { "\n" });
            }
            out.push_str(line);
        }
        out
    }
}

struct Edited {
    text: String,
    changed: Vec<Range<usize>>,
    crlf_ends: Vec<bool>,
}

fn apply(
    body: &str,
    crlf_ends: &[bool],
    edits: &[Replacement],
) -> Result<Edited, Vec<(usize, String)>> {
    let mut text = body.to_string();
    let mut ends = crlf_ends.to_vec();
    let mut changed: Vec<Range<usize>> = Vec::new();
    let mut failures = Vec::new();
    for (index, edit) in edits.iter().enumerate() {
        let old = edit.old_text.replace("\r\n", "\n");
        let new = edit.new_text.replace("\r\n", "\n");
        match place(&text, &old, &new, edit.replace_all.unwrap_or(false)) {
            Ok(starts) => {
                for start in starts.into_iter().rev() {
                    let span = start..start + old.len();
                    replace_ends(&text, &mut ends, span.clone(), &new);
                    replace_at(&mut text, &mut changed, span, &new);
                }
            }
            Err(problem) => failures.push((index + 1, problem)),
        }
    }
    if failures.is_empty() {
        Ok(Edited { text, changed, crlf_ends: ends })
    } else {
        Err(failures)
    }
}

fn replace_ends(text: &str, ends: &mut Vec<bool>, old: Range<usize>, new: &str) {
    let first = newlines(&text[..old.start]);
    let replaced = first..first + newlines(&text[old]);
    let own_line = first..(first + 1).min(ends.len());
    let crlf = [replaced.clone(), own_line]
        .into_iter()
        .find(|span| !span.is_empty())
        .map_or_else(|| mostly_crlf(ends), |span| mostly_crlf(&ends[span]));
    ends.splice(replaced, std::iter::repeat_n(crlf, newlines(new)));
}

fn newlines(text: &str) -> usize {
    text.bytes().filter(|b| *b == b'\n').count()
}

fn mostly_crlf(ends: &[bool]) -> bool {
    let crlf = ends.iter().filter(|crlf| **crlf).count();
    crlf * 2 > ends.len()
}

const MATCHES_NOTHING: &str = "`old_text` matches nothing; read the file again and copy the \
     text exactly, without the line numbers `read` puts before each line";

fn place(text: &str, old: &str, new: &str, replace_all: bool) -> Result<Vec<usize>, String> {
    if old.is_empty() {
        return Err("`old_text` is empty; copy the text to replace from the file".into());
    }
    if old == new {
        return Err("`old_text` and `new_text` are the same, so it changes nothing".into());
    }
    let starts: Vec<usize> = text.match_indices(old).map(|(start, _)| start).collect();
    match starts.len() {
        0 => Err(MATCHES_NOTHING.into()),
        1 => Ok(starts),
        _ if replace_all => Ok(starts),
        count => Err(format!(
            "`old_text` matches {count} places, starting at lines {}; add lines around it to \
             match one place, or set `replace_all`",
            listed_lines(text, &starts)
        )),
    }
}

fn listed_lines(text: &str, starts: &[usize]) -> String {
    let mut listed: Vec<String> =
        starts.iter().take(MAX_LINES_LISTED).map(|s| line_of(text, *s).to_string()).collect();
    if starts.len() > MAX_LINES_LISTED {
        listed.push(format!("and {} more", starts.len() - MAX_LINES_LISTED));
    }
    listed.join(", ")
}

fn replace_at(text: &mut String, changed: &mut Vec<Range<usize>>, old: Range<usize>, new: &str) {
    let delta = new.len() as isize - old.len() as isize;
    let mut merged = old.start..old.start + new.len();
    changed.retain_mut(|span| {
        if span.start >= old.end && !(span.start == old.end && old.is_empty()) {
            span.start = span.start.saturating_add_signed(delta);
            span.end = span.end.saturating_add_signed(delta);
            true
        } else if span.end <= old.start {
            true
        } else {
            merged.start = merged.start.min(span.start);
            merged.end = merged.end.max(span.end.saturating_add_signed(delta));
            false
        }
    });
    text.replace_range(old, new);
    changed.push(merged);
}

fn line_of(text: &str, byte: usize) -> usize {
    text.as_bytes()[..byte].iter().filter(|b| **b == b'\n').count() + 1
}

fn line_spans(text: &str, changed: &[Range<usize>]) -> String {
    let mut spans: Vec<(usize, usize)> = changed
        .iter()
        .map(|span| {
            let first = line_of(text, span.start);
            let last = if span.end > span.start { line_of(text, span.end - 1) } else { first };
            (first, last)
        })
        .collect();
    spans.sort_unstable();
    let mut joined: Vec<(usize, usize)> = Vec::new();
    for (first, last) in spans {
        match joined.last_mut() {
            Some(prev) if first <= prev.1 + 1 => prev.1 = prev.1.max(last),
            _ => joined.push((first, last)),
        }
    }
    joined
        .iter()
        .map(|(first, last)| match first == last {
            true => format!("line {first}"),
            false => format!("lines {first}-{last}"),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn line_delta(before: &str, after: &str) -> String {
    let delta = after.lines().count() as isize - before.lines().count() as isize;
    match delta {
        0 => String::new(),
        1 => " (+1 line)".into(),
        -1 => " (-1 line)".into(),
        more if more > 0 => format!(" (+{more} lines)"),
        fewer => format!(" ({fewer} lines)"),
    }
}

fn unchanged(shown: &str, failures: &[(usize, String)], edits: usize) -> String {
    if edits == 1 {
        let (_, problem) = &failures[0];
        return format!("{shown} is unchanged: {problem}");
    }
    let mut out = format!("{shown} is unchanged, as {} of {edits} edits failed:", failures.len());
    for (index, problem) in failures {
        out.push_str(&format!("\nedit {index}: {problem}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::tools::files::{file_edit, temp_ctx};
    use serde_json::json;

    fn setup(content: &str) -> (tempfile::TempDir, ToolContext) {
        let (dir, ctx) = temp_ctx();
        std::fs::write(dir.path().join("a.txt"), content).unwrap();
        (dir, ctx)
    }

    fn one(old: &str, new: &str) -> serde_json::Value {
        json!({"path": "a.txt", "edits": [{"old_text": old, "new_text": new}]})
    }

    async fn run(ctx: &ToolContext, args: serde_json::Value) -> Result<ToolOutput, ToolError> {
        EditTool.execute(args, ctx).await
    }

    fn on_disk(dir: &tempfile::TempDir) -> String {
        std::fs::read_to_string(dir.path().join("a.txt")).unwrap()
    }

    #[tokio::test]
    async fn the_payload_carries_the_text_before_and_after() {
        let (_dir, ctx) = setup("hello world\n");
        let out = run(&ctx, one("world", "there")).await.unwrap();
        let fe = file_edit(out);
        assert_eq!(fe.old, "hello world\n");
        assert_eq!(fe.new, "hello there\n");
        assert!(!fe.is_new);
        assert!(fe.path.ends_with("a.txt"), "{}", fe.path);
    }

    #[tokio::test]
    async fn the_reply_names_only_the_lines_the_edits_now_hold_and_the_change_in_length() {
        let cases: &[(&str, serde_json::Value, &str)] = &[
            ("a\nb\nc\n", json!([{"old_text": "b", "new_text": "B"}]), "Edited a.txt: line 2"),
            (
                "a\nb\nc\n",
                json!([{"old_text": "b\n", "new_text": "b1\nb2\nb3\n"}]),
                "Edited a.txt: lines 2-4 (+2 lines)",
            ),
            (
                "a\nb\nc\n",
                json!([{"old_text": "b\n", "new_text": ""}]),
                "Edited a.txt: line 2 (-1 line)",
            ),
            (
                "a\nb\nc\nd\ne\n",
                json!([{"old_text": "a", "new_text": "A\nA2"}, {"old_text": "e", "new_text": "E"}]),
                "Edited a.txt: lines 1-2, line 6 (+1 line)",
            ),
            (
                "x\ny\nx\n",
                json!([{"old_text": "x", "new_text": "z", "replace_all": true}]),
                "Edited a.txt: line 1, line 3",
            ),
            (
                "a\nb\nc\n",
                json!([{"old_text": "a", "new_text": "A"}, {"old_text": "b", "new_text": "B"}]),
                "Edited a.txt: lines 1-2",
            ),
            (
                "one two\n",
                json!([{"old_text": "one", "new_text": "1\n1"}, {"old_text": "1 two", "new_text": "2"}]),
                "Edited a.txt: lines 1-2 (+1 line)",
            ),
        ];
        for (before, edits, expected) in cases {
            let (_dir, ctx) = setup(before);
            let out = run(&ctx, json!({"path": "a.txt", "edits": edits})).await.unwrap();
            assert_eq!(out.content, *expected, "{before:?} {edits}");
        }
    }

    #[tokio::test]
    async fn edits_apply_in_order_each_to_the_text_the_ones_before_it_left() {
        let (dir, ctx) = setup("alpha\n");
        let edits = json!([{"old_text": "alpha", "new_text": "beta"}, {"old_text": "beta", "new_text": "gamma"}]);
        run(&ctx, json!({"path": "a.txt", "edits": edits})).await.unwrap();
        assert_eq!(on_disk(&dir), "gamma\n");
    }

    #[tokio::test]
    async fn one_failed_edit_leaves_the_file_untouched_and_every_failure_is_reported_at_once() {
        let (dir, ctx) = setup("a\nb\nb\n");
        let edits = json!([
            {"old_text": "a", "new_text": "A"},
            {"old_text": "zzz", "new_text": "y"},
            {"old_text": "b", "new_text": "B"},
            {"old_text": "", "new_text": "q"}
        ]);
        let err =
            run(&ctx, json!({"path": "a.txt", "edits": edits})).await.unwrap_err().to_string();
        assert!(err.starts_with("a.txt is unchanged, as 3 of 4 edits failed:"), "{err}");
        assert!(err.contains("\nedit 2: `old_text` matches nothing"), "{err}");
        assert!(
            err.contains("\nedit 3: `old_text` matches 2 places, starting at lines 2, 3"),
            "{err}"
        );
        assert!(err.contains("\nedit 4: `old_text` is empty"), "{err}");
        assert!(!err.contains("edit 1:"), "{err}");
        assert_eq!(on_disk(&dir), "a\nb\nb\n");
    }

    #[tokio::test]
    async fn an_ambiguous_match_lists_at_most_eight_starting_lines() {
        let (_dir, ctx) = setup(&"x\n".repeat(11));
        let err = run(&ctx, one("x", "y")).await.unwrap_err().to_string();
        assert!(
            err.contains(
                "matches 11 places, starting at lines 1, 2, 3, 4, 5, 6, 7, 8, and 3 more;"
            ),
            "{err}"
        );
    }

    #[tokio::test]
    async fn only_an_exact_match_counts() {
        let (dir, ctx) = setup("let x = 1;  \n");
        let err = run(&ctx, one("let x = 1;\nlet", "y")).await.unwrap_err().to_string();
        assert!(err.contains("matches nothing"), "{err}");
        let err = run(&ctx, one("let  x = 1;", "y")).await.unwrap_err().to_string();
        assert!(err.contains("matches nothing"), "{err}");
        assert_eq!(on_disk(&dir), "let x = 1;  \n");
    }

    #[tokio::test]
    async fn old_text_copied_with_read_line_numbers_is_refused_with_a_reminder_to_drop_them() {
        let (dir, ctx) = setup("one\nalpha\n");
        let err = run(&ctx, one("2\talpha", "beta")).await.unwrap_err().to_string();
        assert!(err.contains(MATCHES_NOTHING), "{err}");
        assert!(MATCHES_NOTHING.contains("without the line numbers"), "{MATCHES_NOTHING}");
        assert_eq!(on_disk(&dir), "one\nalpha\n");
    }

    #[tokio::test]
    async fn an_edit_that_changes_nothing_is_refused() {
        let (_dir, ctx) = setup("abc\n");
        let err = run(&ctx, one("abc", "abc")).await.unwrap_err().to_string();
        assert!(err.contains("are the same"), "{err}");
        let err = run(&ctx, one("", "q")).await.unwrap_err().to_string();
        assert!(err.contains("`old_text` is empty"), "{err}");
    }

    #[tokio::test]
    async fn a_byte_order_mark_and_crlf_line_ends_survive_an_edit() {
        let cases: &[(&str, &str, &str, &str)] = &[
            ("a\r\nb\r\nc\r\n", "b\nc", "B\nC\nD", "a\r\nB\r\nC\r\nD\r\n"),
            ("a\r\nb\r\n", "a\r\nb", "x", "x\r\n"),
            ("\u{feff}first\nsecond\n", "first", "1st", "\u{feff}1st\nsecond\n"),
            ("\u{feff}a\r\nb\r\n", "a\nb", "c\nd", "\u{feff}c\r\nd\r\n"),
            ("mixed\r\nends\n", "ends", "lines", "mixed\r\nlines\n"),
        ];
        for (before, old, new, after) in cases {
            let (dir, ctx) = setup(before);
            run(&ctx, one(old, new)).await.unwrap();
            assert_eq!(on_disk(&dir), *after, "{before:?}");
        }
    }

    #[tokio::test]
    async fn in_mixed_line_ends_old_text_matches_with_lf_and_untouched_lines_keep_their_ends() {
        let cases: &[(&str, &str, &str, &str)] = &[
            ("a\r\nb\nc\r\nd\n", "b\nc", "B\nC", "a\r\nB\nC\r\nd\n"),
            ("x\r\ny\r\nz\n", "x\ny", "X\nY\nY2", "X\r\nY\r\nY2\r\nz\n"),
            ("p\r\nq\n", "p", "p1\np2", "p1\r\np2\r\nq\n"),
            ("p\r\nq\n", "q", "q1\nq2", "p\r\nq1\nq2\n"),
            ("a\r\nb\r\nc\nd", "d", "d1\nd2", "a\r\nb\r\nc\nd1\r\nd2"),
            ("a\nb\r\nc\nd", "d", "d1\nd2", "a\nb\r\nc\nd1\nd2"),
            ("a\r\nb\nc\r\n", "b\n", "", "a\r\nc\r\n"),
            ("a\r\nb\n", "a\r\nb", "x", "x\n"),
            ("\u{feff}a\nb\r\nc\n", "a\nb\nc", "A\nB\nC", "\u{feff}A\nB\nC\n"),
        ];
        for (before, old, new, after) in cases {
            let (dir, ctx) = setup(before);
            run(&ctx, one(old, new)).await.unwrap();
            assert_eq!(on_disk(&dir), *after, "{before:?} {old:?}");
        }
    }

    #[tokio::test]
    async fn replace_all_keeps_each_match_at_its_own_line_end() {
        let (dir, ctx) = setup("k\r\nv\nk\nv\r\n");
        let edits = json!([{"old_text": "k\nv", "new_text": "kv", "replace_all": true}]);
        run(&ctx, json!({"path": "a.txt", "edits": edits})).await.unwrap();
        assert_eq!(on_disk(&dir), "kv\nkv\r\n");
    }

    #[tokio::test]
    async fn a_lone_carriage_return_survives_an_edit_byte_for_byte() {
        let cases: &[(&str, &str, &str, &str)] = &[
            ("a\rb\r\nc\n", "b\nc", "B\nC", "a\rB\r\nC\n"),
            ("a\r\r\nb\n", "b", "B", "a\r\r\nB\n"),
            ("old\rmac\r", "mac", "MAC", "old\rMAC\r"),
        ];
        for (before, old, new, after) in cases {
            let (dir, ctx) = setup(before);
            run(&ctx, one(old, new)).await.unwrap();
            assert_eq!(on_disk(&dir), *after, "{before:?}");
        }
    }

    #[tokio::test]
    async fn an_edit_matches_the_file_as_it_is_now_whatever_changed_it_after_the_read() {
        let cases: &[(&str, &str, Result<&str, &str>)] = &[
            ("elsewhere", "one\nTWO\n", Ok("1\nTWO\n")),
            ("the matched text", "ONE\ntwo\n", Err("`old_text` matches nothing")),
            ("into a second match", "one\ntwo\none\n", Err("`old_text` matches 2 places")),
        ];
        for (changed, now, expected) in cases {
            let (dir, ctx) = setup("one\ntwo\n");
            crate::agent::tools::ReadTool.execute(json!({"path": "a.txt"}), &ctx).await.unwrap();
            std::fs::write(dir.path().join("a.txt"), now).unwrap();
            let got = run(&ctx, one("one", "1")).await.map_err(|e| e.to_string());
            match expected {
                Ok(after) => {
                    got.unwrap_or_else(|e| panic!("{changed}: {e}"));
                    assert_eq!(on_disk(&dir), *after, "{changed}");
                }
                Err(problem) => {
                    let err = got.expect_err(changed);
                    assert!(err.contains(problem), "{changed}: {err}");
                    assert_eq!(on_disk(&dir), *now, "{changed}");
                }
            }
        }
    }

    #[tokio::test]
    async fn a_credential_file_is_refused_and_left_unchanged() {
        let (dir, ctx) = temp_ctx();
        std::fs::write(dir.path().join(".env"), "SECRET=hunter2\n").unwrap();

        let args = json!({"path": ".env", "edits": [{"old_text": "hunter2", "new_text": "x"}]});
        let err = run(&ctx, args).await.unwrap_err().to_string();
        assert!(err.contains("secret/credential"), "{err}");
        assert!(!err.contains("hunter2\n"), "{err}");
        assert_eq!(std::fs::read_to_string(dir.path().join(".env")).unwrap(), "SECRET=hunter2\n");
    }

    #[tokio::test]
    async fn a_credential_file_the_model_wrote_is_still_never_edited() {
        let (dir, ctx) = temp_ctx();
        crate::agent::tools::WriteTool
            .execute(json!({"path": ".env", "content": "A=1\n"}), &ctx)
            .await
            .unwrap();

        let args = json!({"path": ".env", "edits": [{"old_text": "A=1", "new_text": "A=2"}]});
        let err = run(&ctx, args).await.unwrap_err().to_string();
        assert!(err.contains("secret/credential"), "{err}");
        assert_eq!(std::fs::read_to_string(dir.path().join(".env")).unwrap(), "A=1\n");
    }
}
