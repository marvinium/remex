use std::borrow::Cow;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use async_trait::async_trait;
use regex::{Regex, RegexBuilder};

use crate::agent::error::ToolError;
use crate::agent::redact::SecretSpans;
use crate::agent::tool::{Tool, ToolContext, ToolOutput};
use crate::agent::tools::files::{read_text, resolve, shown};
use crate::agent::tools::glob::walk;
use crate::agent::tools::schema::GREP;
use crate::agent::tools::truncate::{end_clear_of, start_clear_of};
use crate::agent::tools::{arguments, MAX_BYTES};

const MAX_MATCHES: usize = 200;
const MAX_FILES: usize = 1000;
const MAX_LINE_CHARS: usize = 300;
const GREP_TOOL_NAME: &str = "grep";
const NO_MATCHES: &str = "No matches.";
const CUT: &str = "…";
const NOTE_ROOM: usize = 128;
const SPANS_LINES: &str = "bad pattern: it holds a line break, but grep matches one line at a \
     time, so it could never match; search for one of its lines";
static DESCRIPTION: LazyLock<String> = LazyLock::new(|| {
    format!(
        "Search file contents with a Rust regex. Skips files git ignores, target directories, \
         credential files, and hidden paths unless hidden is set or the glob names one. Returns \
         `path:line: text`, at most {MAX_MATCHES} matches; with files, at most {MAX_FILES} \
         paths. Use it, not `grep` or `rg` in `shell`."
    )
});

#[derive(serde::Deserialize)]
struct GrepArgs {
    pattern: String,
    path: Option<String>,
    glob: Option<String>,
    #[serde(default)]
    hidden: bool,
    #[serde(default)]
    files: bool,
}

#[derive(Default)]
struct Found {
    lines: Vec<String>,
    bytes: usize,
    stopped: bool,
}

fn whole_text_prefilter(pattern: &str) -> Option<Regex> {
    let flag_groups = pattern.split("(?").skip(1);
    let clears_a_flag = flag_groups
        .filter_map(|group| group.split([')', ':']).next())
        .any(|flags| flags.contains('-'));
    if clears_a_flag || pattern.contains("\\A") || pattern.contains("\\z") {
        return None;
    }
    RegexBuilder::new(pattern).multi_line(true).crlf(true).build().ok()
}

fn skipped_by(whole: &Regex, text: &str) -> bool {
    !has_a_lone_carriage_return(text) && !whole.is_match(text)
}

fn has_a_lone_carriage_return(text: &str) -> bool {
    text.match_indices('\r').any(|(at, _)| !text[at + 1..].starts_with('\n'))
}

fn names_a_line_break(pattern: &str) -> bool {
    let mut chars = pattern.chars();
    let mut classes = 0usize;
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                if chars.next() == Some('n') && classes == 0 {
                    return true;
                }
            }
            '[' => classes += 1,
            ']' if classes > 0 => classes -= 1,
            '\n' if classes == 0 => return true,
            _ => {}
        }
    }
    false
}

fn search(ctx: &ToolContext, args: &GrepArgs) -> Result<String, ToolError> {
    let pattern =
        Regex::new(&args.pattern).map_err(|e| ToolError::Execution(format!("bad pattern: {e}")))?;
    if names_a_line_break(&args.pattern) {
        return Err(ToolError::Execution(SPANS_LINES.into()));
    }
    let given = args.path.as_deref().unwrap_or(".");
    let root = resolve(ctx.root(), given);
    let display = |file: &Path| match Path::new(given).is_relative() {
        true => shown(ctx.root(), file),
        false => file.display().to_string(),
    };
    let named_file = root.exists() && !root.is_dir() && args.glob.is_none();
    let files = match named_file {
        true => vec![root.clone()],
        false => walk(ctx, &root, args.glob.as_deref(), args.hidden)?,
    };
    let found = match args.files && args.pattern.is_empty() {
        true => every_file(&files, display),
        false => matches(ctx, &files, &pattern, args.files, named_file, display)?,
    };
    Ok(render(found, args.files))
}

fn every_file(files: &[PathBuf], display: impl Fn(&Path) -> String) -> Found {
    Found {
        lines: files.iter().take(MAX_FILES).map(|file| display(file)).collect(),
        bytes: 0,
        stopped: files.len() > MAX_FILES,
    }
}

fn matches(
    ctx: &ToolContext,
    files: &[PathBuf],
    pattern: &Regex,
    names_only: bool,
    named_file: bool,
    display: impl Fn(&Path) -> String,
) -> Result<Found, ToolError> {
    let prefilter = whole_text_prefilter(pattern.as_str());
    let secrets = ctx.secret_spans(GREP_TOOL_NAME);
    let mut found = Found::default();
    for file in files {
        let text = match read_text(ctx, file) {
            Ok(text) => text,
            Err(refused) if named_file => return Err(refused),
            Err(_) => continue,
        };
        if text.contains('\0') {
            match named_file {
                true => {
                    return Err(ToolError::Execution(format!(
                        "{} looks binary: it holds a NUL byte, so `grep` does not search it",
                        display(file)
                    )))
                }
                false => continue,
            }
        }
        if prefilter.as_ref().is_some_and(|whole| skipped_by(whole, &text)) {
            continue;
        }
        let mut hits =
            text.lines().enumerate().filter(|(_, line)| pattern.is_match(line)).peekable();
        if hits.peek().is_none() {
            continue;
        }
        let path = display(file);
        if names_only {
            if found.lines.len() == MAX_FILES {
                found.stopped = true;
                return Ok(found);
            }
            found.lines.push(path);
            continue;
        }
        for (index, line) in hits {
            if found.lines.len() == MAX_MATCHES {
                found.stopped = true;
                return Ok(found);
            }
            let hit = pattern.find(line).map_or(0..0, |hit| hit.range());
            let shown = format!("{path}:{}: {}", index + 1, window(line, hit, &secrets));
            if found.bytes + shown.len() + 1 > MAX_BYTES - NOTE_ROOM {
                found.stopped = true;
                return Ok(found);
            }
            found.bytes += shown.len() + 1;
            found.lines.push(shown);
        }
    }
    Ok(found)
}

fn window<'a>(line: &'a str, hit: Range<usize>, secrets: &SecretSpans) -> Cow<'a, str> {
    let total = line.chars().count();
    if total <= MAX_LINE_CHARS {
        return Cow::Borrowed(line);
    }
    let hit_start = line[..hit.start].chars().count();
    let hit_chars = line[hit].chars().count().min(MAX_LINE_CHARS);
    let lead = (MAX_LINE_CHARS - hit_chars) / 2;
    let first = hit_start.saturating_sub(lead).min(total - MAX_LINE_CHARS);
    let byte = |chars: usize| line.char_indices().nth(chars).map_or(line.len(), |(at, _)| at);
    let spans = secrets.find(line);
    let from = start_clear_of(&spans, byte(first));
    let to = end_clear_of(&spans, byte(first + MAX_LINE_CHARS)).max(from);
    let before = if from > 0 { CUT } else { "" };
    let after = if to < line.len() { CUT } else { "" };
    Cow::Owned(format!("{before}{}{after}", &line[from..to]))
}

fn render(mut found: Found, names_only: bool) -> String {
    if found.lines.is_empty() {
        return NO_MATCHES.to_string();
    }
    if found.stopped {
        found.lines.push(match names_only {
            true => format!("[stopped at {MAX_FILES} files; narrow the search with path or glob]"),
            false => format!(
                "[stopped at {} matches; narrow the search with path, glob or a tighter pattern]",
                found.lines.len()
            ),
        });
    }
    found.lines.join("\n")
}

pub(crate) struct GrepTool;

#[async_trait]
impl Tool for GrepTool {
    fn name(&self) -> &str {
        GREP_TOOL_NAME
    }

    fn description(&self) -> &str {
        &DESCRIPTION
    }

    fn parameters(&self) -> serde_json::Value {
        GREP.clone()
    }

    fn read_only(&self) -> bool {
        true
    }

    fn summarize(&self, args: &serde_json::Value) -> Option<String> {
        args["pattern"].as_str().map(str::to_string)
    }

    async fn execute(
        &self,
        args: serde_json::Value,
        ctx: &ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        let args: GrepArgs = arguments(args)?;
        let ctx = ctx.clone();
        let text = tokio::task::spawn_blocking(move || search(&ctx, &args))
            .await
            .map_err(|e| ToolError::Execution(e.to_string()))??;
        Ok(text.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    async fn grep(dir: &tempfile::TempDir, args: serde_json::Value) -> String {
        let ctx = ToolContext::new(dir.path());
        GrepTool.execute(args, &ctx).await.unwrap().content
    }

    #[tokio::test]
    async fn a_hit_is_shown_as_path_line_and_text_with_the_path_from_the_root() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/a.rs"), "one\nfn foo() {}\nthree\nfn bar() {}\n")
            .unwrap();

        assert_eq!(
            grep(&dir, json!({"pattern": "fn (foo|bar)"})).await,
            "src/a.rs:2: fn foo() {}\nsrc/a.rs:4: fn bar() {}"
        );
        assert_eq!(
            grep(&dir, json!({"pattern": "foo", "path": "src"})).await,
            "src/a.rs:2: fn foo() {}"
        );
    }

    #[tokio::test]
    async fn an_absolute_path_gives_absolute_paths() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "needle\n").unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();

        let out =
            grep(&dir, json!({"pattern": "needle", "path": root.display().to_string()})).await;
        assert_eq!(out, format!("{}:1: needle", root.join("a.txt").display()));
    }

    #[tokio::test]
    async fn files_ignored_by_git_and_target_directories_are_not_searched() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        std::fs::create_dir_all(dir.path().join("target")).unwrap();
        std::fs::write(dir.path().join(".gitignore"), "ignored.txt\n").unwrap();
        std::fs::write(dir.path().join("ignored.txt"), "needle\n").unwrap();
        std::fs::write(dir.path().join("target/out.rs"), "needle\n").unwrap();
        std::fs::write(dir.path().join("kept.txt"), "needle\n").unwrap();

        assert_eq!(grep(&dir, json!({"pattern": "needle"})).await, "kept.txt:1: needle");
    }

    #[tokio::test]
    async fn hidden_files_are_searched_only_when_asked() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".github")).unwrap();
        std::fs::write(dir.path().join(".github/ci.yml"), "needle\n").unwrap();

        assert_eq!(grep(&dir, json!({"pattern": "needle"})).await, "No matches.");
        assert_eq!(
            grep(&dir, json!({"pattern": "needle", "hidden": true})).await,
            ".github/ci.yml:1: needle"
        );
        assert_eq!(
            grep(&dir, json!({"pattern": "needle", "glob": ".github/*.yml"})).await,
            ".github/ci.yml:1: needle"
        );
    }

    #[tokio::test]
    async fn a_credential_file_git_does_not_ignore_is_never_searched() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("certs")).unwrap();
        std::fs::write(dir.path().join("certs/server.pem"), "needle-secret\n").unwrap();
        std::fs::write(dir.path().join("app.txt"), "needle-plain\n").unwrap();

        let out = grep(&dir, json!({"pattern": "needle"})).await;
        assert_eq!(out, "app.txt:1: needle-plain");
        let names = grep(&dir, json!({"pattern": "needle", "files": true})).await;
        assert_eq!(names, "app.txt");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_link_to_a_file_is_searched_under_its_own_path_and_a_directory_link_is_not_entered() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("real")).unwrap();
        std::fs::write(dir.path().join("real/a.txt"), "needle\n").unwrap();
        std::fs::write(dir.path().join(".env"), "needle=hunter2\n").unwrap();
        for (target, name) in [
            ("real/a.txt", "file_link.txt"),
            ("real", "dir_link"),
            ("nowhere", "dangling"),
            ("loop", "loop"),
            ("..", "real/up"),
            (".env", "notes.txt"),
        ] {
            std::os::unix::fs::symlink(target, dir.path().join(name)).unwrap();
        }

        let out = grep(&dir, json!({"pattern": "needle"})).await;
        assert_eq!(out, "file_link.txt:1: needle\nreal/a.txt:1: needle");
        let names = grep(&dir, json!({"pattern": "needle", "files": true, "hidden": true})).await;
        assert_eq!(names, "file_link.txt\nreal/a.txt");
    }

    #[tokio::test]
    async fn remex_own_config_is_never_searched_and_a_named_search_of_it_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("remex")).unwrap();
        let config = dir.path().join("remex/config.json");
        std::fs::write(&config, "needle --token hunter2\n").unwrap();
        std::fs::write(dir.path().join("config.json"), "needle-plain\n").unwrap();
        let ctx = ToolContext::new(dir.path()).protecting(&config);

        let out = GrepTool.execute(json!({"pattern": "needle"}), &ctx).await.unwrap().content;
        assert_eq!(out, "config.json:1: needle-plain");
        let named = json!({"pattern": "needle", "path": "remex/config.json"});
        let err = GrepTool.execute(named, &ctx).await.unwrap_err().to_string();
        assert!(err.contains("secret/credential"), "{err}");
        assert!(!err.contains("hunter2"), "{err}");
    }

    #[tokio::test]
    async fn a_file_that_is_not_utf8_is_skipped_silently() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("blob.bin"), b"needle\n\xff\xfe\n").unwrap();
        std::fs::write(dir.path().join("a.txt"), "needle\n").unwrap();

        assert_eq!(grep(&dir, json!({"pattern": "needle"})).await, "a.txt:1: needle");
    }

    #[tokio::test]
    async fn a_named_file_that_cannot_be_read_as_text_is_an_error_saying_why() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("data")).unwrap();
        std::fs::write(dir.path().join("data/customers.csv"), b"caf\xe9 needle\n").unwrap();
        std::fs::write(dir.path().join(".env"), "needle=hunter2\n").unwrap();
        let big = std::fs::File::create(dir.path().join("big.txt")).unwrap();
        big.set_len(crate::agent::tools::files::MAX_FILE_BYTES + 1).unwrap();
        let ctx = ToolContext::new(dir.path());
        let cases = [
            ("data/customers.csv", "data/customers.csv is not UTF-8 text"),
            (".env", ".env: looks like a secret/credential file"),
            ("big.txt", "big.txt is 16 MiB, over the 16 MiB a file read takes"),
        ];
        for (path, expected) in cases {
            let args = json!({"pattern": "needle", "path": path});
            let err = GrepTool.execute(args, &ctx).await.unwrap_err().to_string();
            assert!(err.starts_with(expected), "{path}: {err}");
            assert!(!err.contains("hunter2"), "{path}: {err}");
        }
        let out = grep(&dir, json!({"pattern": "needle", "path": "data"})).await;
        assert_eq!(out, "No matches.");
    }

    #[tokio::test]
    async fn a_long_line_shows_a_window_around_its_first_match_with_cut_markers() {
        let dir = tempfile::tempdir().unwrap();
        let line = format!("{}billing{}", "é".repeat(400), "x".repeat(400));
        std::fs::write(dir.path().join("a.txt"), &line).unwrap();

        let out = grep(&dir, json!({"pattern": "billing"})).await;
        let text = out.strip_prefix("a.txt:1: ").unwrap();
        let inner = text.strip_prefix(CUT).and_then(|t| t.strip_suffix(CUT)).unwrap();
        assert_eq!(inner.chars().count(), MAX_LINE_CHARS);
        assert!(inner.contains("billing"), "{text}");
        assert!(line.contains(inner));
    }

    #[test]
    fn a_window_holds_the_match_within_the_cap_and_marks_each_cut_side() {
        let cap = MAX_LINE_CHARS;
        let short = "a needle here";
        let head = format!("needle{}", "x".repeat(cap));
        let tail = format!("{}needle", "x".repeat(cap));
        let middle = format!("{}needle{}", "é".repeat(cap), "é".repeat(cap));
        let huge = format!("{}{}", "x".repeat(cap), "n".repeat(cap * 2));
        let cases: Vec<(&str, &str, bool, bool)> = vec![
            (short, "needle", false, false),
            (&head, "needle", false, true),
            (&tail, "needle", true, false),
            (&middle, "needle", true, true),
            (&huge, "n+", true, true),
        ];
        for (line, pattern, cut_before, cut_after) in cases {
            let hit = Regex::new(pattern).unwrap().find(line).unwrap().range();
            let shown = window(line, hit.clone(), &SecretSpans::default());
            if line.chars().count() <= cap {
                assert_eq!(shown, line);
                continue;
            }
            assert_eq!(shown.starts_with(CUT), cut_before, "{shown}");
            assert_eq!(shown.ends_with(CUT), cut_after, "{shown}");
            let inner = shown.strip_prefix(CUT).unwrap_or(&shown);
            let inner = inner.strip_suffix(CUT).unwrap_or(inner);
            assert_eq!(inner.chars().count(), cap, "{pattern}");
            let wanted: String = line[hit].chars().take(cap).collect();
            assert!(inner.contains(&wanted), "{pattern}");
        }
    }

    #[test]
    fn a_window_edge_never_splits_a_known_secret() {
        let secret = "aB3dE5fG7hJ9kL1mN3pQ5rS7tU9vW1xY";
        let around = format!("{}needle{}", "aB3dE5fG7h".repeat(20), "aB3dE5fG7h".repeat(19));
        let index = crate::agent::redact::SecretIndex::from_labeled_pairs([
            ("env:T", secret),
            ("env:AROUND", around.as_str()),
        ]);
        let secrets =
            SecretSpans::new(std::sync::Arc::new(index), crate::agent::redact::RedactScope::Values);
        let x = |n: usize| "x".repeat(n);
        let cases = [
            (format!("needle{}{secret}{}", x(278), x(500)), format!("needle{}{CUT}", x(278))),
            (format!("{}{secret}{}needle", x(500), x(284)), format!("{CUT}{}needle", x(284))),
            (format!("{}{around}{}", x(500), x(500)), format!("{CUT}{CUT}")),
        ];
        let needle = Regex::new("needle").unwrap();
        for (line, expected) in cases {
            let hit = needle.find(&line).unwrap().range();
            assert_eq!(window(&line, hit, &secrets), expected);
        }
    }

    #[tokio::test]
    async fn matches_stop_at_their_cap_with_a_note() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "needle\n".repeat(MAX_MATCHES + 1)).unwrap();

        let out = grep(&dir, json!({"pattern": "needle"})).await;
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), MAX_MATCHES + 1);
        assert_eq!(lines[MAX_MATCHES - 1], format!("a.txt:{MAX_MATCHES}: needle"));
        assert_eq!(
            lines[MAX_MATCHES],
            "[stopped at 200 matches; narrow the search with path, glob or a tighter pattern]"
        );
    }

    #[tokio::test]
    async fn matches_stop_before_the_shared_byte_cap_and_the_note_counts_the_matches_shown() {
        let dir = tempfile::tempdir().unwrap();
        let line = format!("needle {}\n", "x".repeat(MAX_LINE_CHARS - 7));
        std::fs::write(dir.path().join("a.txt"), line.repeat(MAX_MATCHES)).unwrap();

        let out = grep(&dir, json!({"pattern": "needle"})).await;
        assert!(out.len() <= MAX_BYTES, "{}", out.len());
        let lines: Vec<&str> = out.lines().collect();
        let shown = lines.len() - 1;
        assert!(shown < MAX_MATCHES && shown > MAX_MATCHES / 2, "{shown}");
        assert!(lines[shown - 1].starts_with(&format!("a.txt:{shown}: needle x")));
        assert!(lines[shown - 1].ends_with('x'), "a line was cut");
        assert_eq!(
            lines[shown],
            format!("[stopped at {shown} matches; narrow the search with path, glob or a tighter pattern]")
        );
    }

    #[tokio::test]
    async fn files_mode_lists_paths_up_to_its_cap_and_an_empty_pattern_lists_every_file() {
        let dir = tempfile::tempdir().unwrap();
        for n in 0..MAX_FILES + 1 {
            let body = if n % 2 == 0 { "needle\n" } else { "hay\n" };
            std::fs::write(dir.path().join(format!("{n:04}.txt")), body).unwrap();
        }
        std::fs::write(dir.path().join("server.pem"), "needle\n").unwrap();
        let note = "[stopped at 1000 files; narrow the search with path or glob]";

        let every = grep(&dir, json!({"pattern": "", "files": true})).await;
        let every: Vec<&str> = every.lines().collect();
        assert_eq!(every.len(), MAX_FILES + 1);
        assert_eq!((every[0], every[MAX_FILES]), ("0000.txt", note));

        let hits = grep(&dir, json!({"pattern": "needle", "files": true})).await;
        let hits: Vec<&str> = hits.lines().collect();
        assert_eq!(hits.len(), MAX_FILES / 2 + 1);
        assert_eq!((hits[0], hits[1]), ("0000.txt", "0002.txt"));
        assert!(!hits.contains(&"server.pem"));
    }

    #[tokio::test]
    async fn an_invalid_pattern_is_refused() {
        let (_dir, ctx) = crate::agent::tools::files::temp_ctx();
        let err = GrepTool.execute(json!({"pattern": "("}), &ctx).await.unwrap_err();
        assert!(err.to_string().contains("bad pattern"), "{err}");
    }

    #[test]
    fn a_line_match_always_implies_a_prefilter_match_on_the_whole_text() {
        let cases = [
            ("^foo$", "x\r\nfoo\r\ny"),
            ("^foo$", "x\nfoo"),
            ("o$", "fo\ro\n"),
            ("^b", "a\rb\nb\n"),
            ("\\bfoo\\b", "x foo\n"),
            ("[^x]+", "\n\nx\ny"),
            ("(?i)FOO", "foo\n"),
        ];
        for (pattern, text) in cases {
            let line = Regex::new(pattern).unwrap();
            if !text.lines().any(|l| line.is_match(l)) {
                continue;
            }
            let whole = whole_text_prefilter(pattern);
            assert!(whole.is_none_or(|w| !skipped_by(&w, text)), "{pattern:?} on {text:?}");
        }
    }

    #[tokio::test]
    async fn a_line_holding_a_lone_carriage_return_is_matched_across_it() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("log.txt"), "50%\rdone\n").unwrap();

        assert_eq!(grep(&dir, json!({"pattern": "%.done"})).await, "log.txt:1: 50%\rdone");
    }

    fn joins_of_up_to(pieces: &[&str], most: usize) -> Vec<String> {
        let mut all = vec![String::new()];
        let mut last = all.clone();
        for _ in 0..most {
            last =
                last.iter().flat_map(|s| pieces.iter().map(move |p| format!("{s}{p}"))).collect();
            all.extend(last.iter().cloned());
        }
        all.sort();
        all.dedup();
        all
    }

    #[test]
    fn no_file_the_line_pass_matches_is_skipped_by_the_prefilter() {
        let patterns = joins_of_up_to(&[".", "^", "$", "\\r", "\\S", "\\pL", "(?m)", "a", "é"], 3);
        let texts = joins_of_up_to(&["a", "\n", "\r", "\r\n", "é"], 4);
        for pattern in &patterns {
            let Ok(line) = Regex::new(pattern) else { continue };
            let Some(whole) = whole_text_prefilter(pattern) else { continue };
            for text in &texts {
                if text.lines().any(|l| line.is_match(l)) {
                    assert!(!skipped_by(&whole, text), "{pattern:?} on {text:?}");
                }
            }
        }
    }

    #[test]
    fn a_pattern_that_clears_a_flag_or_anchors_the_whole_text_has_no_prefilter() {
        for pattern in ["(?-m)^foo", "(?i-s:a.b)", "\\Afoo", "foo\\z"] {
            assert!(whole_text_prefilter(pattern).is_none(), "{pattern}");
        }
        for pattern in ["foo", "(?:a|b)", "(?i)foo", "(?P<x>a)"] {
            assert!(whole_text_prefilter(pattern).is_some(), "{pattern}");
        }
    }

    #[test]
    fn a_pattern_names_a_line_break_only_outside_a_character_class() {
        let cases = [
            ("a\nb", true),
            ("a\\nb", true),
            ("end$\\n", true),
            ("(?s)a\\n.*", true),
            ("[^\\n]+", false),
            ("[[:alpha:]\\n]x", false),
            ("\\\\n", false),
            ("\\[\\n", true),
            ("plain", false),
            ("a\\sb", false),
        ];
        for (pattern, expected) in cases {
            assert_eq!(names_a_line_break(pattern), expected, "{pattern:?}");
        }
    }

    #[tokio::test]
    async fn a_pattern_spanning_lines_is_refused_instead_of_matching_nothing() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "alpha\nbeta\n").unwrap();
        let ctx = ToolContext::new(dir.path());
        for pattern in ["alpha\nbeta", "alpha\\nbeta"] {
            let err = GrepTool.execute(json!({"pattern": pattern}), &ctx).await.unwrap_err();
            assert_eq!(err.to_string(), SPANS_LINES, "{pattern:?}");
        }
        assert_eq!(grep(&dir, json!({"pattern": "alpha[^\\n]*"})).await, "a.txt:1: alpha");
    }

    #[tokio::test]
    async fn a_file_holding_a_nul_byte_is_skipped_in_a_walk_and_refused_by_name() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("wide.txt"), b"n\0e\0e\0d\0needle\n").unwrap();
        std::fs::write(dir.path().join("a.txt"), "needle\n").unwrap();
        let ctx = ToolContext::new(dir.path());

        assert_eq!(grep(&dir, json!({"pattern": "needle"})).await, "a.txt:1: needle");
        let named = json!({"pattern": "needle", "path": "wide.txt"});
        let err = GrepTool.execute(named, &ctx).await.unwrap_err().to_string();
        assert_eq!(err, "wide.txt looks binary: it holds a NUL byte, so `grep` does not search it");
    }

    #[test]
    fn the_call_is_summarized_by_its_pattern() {
        assert_eq!(GrepTool.summarize(&json!({"pattern": "needle"})).as_deref(), Some("needle"));
        assert_eq!(GrepTool.summarize(&json!({})), None);
    }
}
