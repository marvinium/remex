use async_trait::async_trait;
use serde::Deserialize;

use crate::agent::error::ToolError;
use crate::agent::image::{ImageData, ImageMediaType};
use crate::agent::redact::SecretSpans;
use crate::agent::tool::{Tool, ToolContext, ToolOutput};
use crate::agent::tools::truncate::end_clear_of;
use crate::agent::tools::{arguments, files, first_chars, MAX_BYTES, MAX_LINES, MAX_LINE_CHARS};

const SNIFF_BYTES: u64 = 16;
const BINARY_SNIFF_BYTES: usize = 8 * 1024;
const BYTE_ORDER_MARK: char = '\u{feff}';
const READ_TOOL_NAME: &str = "read";

const DESCRIPTION: &str = "Read a text file of at most 16 MB, or an image (png, jpeg, gif, \
     webp), which you then see. Each line comes back as its number, a tab, then its text; the \
     number is not in the file. At most 2000 lines or 50 KB, lines cut at 2000 characters; if it \
     stops early it names the offset to go on from. To find a line, use `grep`. Use it, not \
     `cat`, `head` or `sed` in `shell`, and read several files by calling it several times in \
     one reply.";

#[derive(Deserialize)]
struct ReadArgs {
    path: String,
    offset: Option<usize>,
    limit: Option<usize>,
}

pub struct ReadTool;

#[async_trait]
impl Tool for ReadTool {
    fn name(&self) -> &str {
        READ_TOOL_NAME
    }

    fn description(&self) -> &str {
        DESCRIPTION
    }

    fn parameters(&self) -> serde_json::Value {
        crate::agent::tools::schema::READ.clone()
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(
        &self,
        args: serde_json::Value,
        ctx: &ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        let args: ReadArgs = arguments(args)?;
        let full = ctx.resolve(&args.path)?;
        let holds_an_image = files::head(ctx, &full, SNIFF_BYTES)
            .is_some_and(|head| ImageMediaType::sniff(&head).is_some());
        if holds_an_image {
            return match ImageData::load(&full) {
                Ok(image) => Ok(ToolOutput::with_images(
                    format!("image: {} (attached below)", image.label()),
                    vec![image],
                )),
                Err(err) => {
                    Err(ToolError::Execution(format!("cannot attach {}: {err}", full.display())))
                }
            };
        }
        let bytes = files::read_bytes(ctx, &full)?;
        let shown = files::shown(ctx.root(), &full);
        if bytes.iter().take(BINARY_SNIFF_BYTES).any(|b| *b == 0) {
            return Err(ToolError::Execution(format!(
                "{shown} looks binary: it holds a NUL byte, so `read` does not show it"
            )));
        }
        let text = std::str::from_utf8(&bytes)
            .map_err(|_| ToolError::Execution(format!("{shown} is not UTF-8 text")))?;
        let first = args.offset.unwrap_or(1).max(1);
        let limit = args.limit.filter(|l| *l > 0).unwrap_or(MAX_LINES).min(MAX_LINES);
        let secrets = ctx.secret_spans(READ_TOOL_NAME);
        Ok(ToolOutput::text(numbered(text, first, limit, &secrets)))
    }
}

fn file_lines(text: &str) -> Vec<&str> {
    let text = text.strip_prefix(BYTE_ORDER_MARK).unwrap_or(text);
    let text = text.strip_suffix('\n').unwrap_or(text);
    if text.is_empty() {
        return Vec::new();
    }
    text.split('\n').map(|line| line.strip_suffix('\r').unwrap_or(line)).collect()
}

fn width(number: usize) -> usize {
    number.to_string().len()
}

fn numbered(text: &str, first: usize, limit: usize, secrets: &SecretSpans) -> String {
    let lines = file_lines(text);
    let total = lines.len();
    if total == 0 {
        return "[the file is empty]\n".to_string();
    }
    if first > total {
        let noun = if total == 1 { "line" } else { "lines" };
        return format!("[offset {first} is past the end: the file has {total} {noun}]\n");
    }
    let last_wanted = (first + limit - 1).min(total);
    let widest = width(last_wanted);
    let mut kept: Vec<(usize, &str)> = Vec::new();
    let mut bytes = 0;
    let mut cut_lines = 0;
    let mut hit_byte_cap = false;
    for (index, line) in lines.iter().enumerate().take(last_wanted).skip(first - 1) {
        let body = match first_chars(line, MAX_LINE_CHARS) {
            Some(head) => {
                cut_lines += 1;
                &line[..end_clear_of(&secrets.find(line), head.len())]
            }
            None => line,
        };
        let cost = widest + 1 + body.len() + 1;
        if !kept.is_empty() && bytes + cost > MAX_BYTES {
            hit_byte_cap = true;
            break;
        }
        bytes += cost;
        kept.push((index + 1, body));
    }
    let last_shown = kept.last().map_or(first, |(n, _)| *n);
    let pad = width(last_shown);
    let mut out = String::with_capacity(bytes);
    for (number, body) in &kept {
        out.push_str(&format!("{number:>pad$}\t{body}\n"));
    }
    if cut_lines > 0 {
        let noun = if cut_lines == 1 { "line was" } else { "lines were" };
        out.push_str(&format!(
            "[{cut_lines} {noun} cut at {MAX_LINE_CHARS} characters; `cut -c` in `shell` shows \
             the rest]\n"
        ));
    }
    if last_shown < total {
        let left = total - last_shown;
        let noun = if left == 1 { "line" } else { "lines" };
        let why = if hit_byte_cap {
            format!(", as this read reached {} KB", MAX_BYTES / 1024)
        } else {
            String::new()
        };
        out.push_str(&format!(
            "[{left} more {noun}{why}; continue with offset {}]\n",
            last_shown + 1
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::image::png;
    use crate::agent::tools::files::temp_ctx;
    use serde_json::json;

    fn plain_numbered(text: &str, first: usize, limit: usize) -> String {
        numbered(text, first, limit, &SecretSpans::default())
    }

    async fn read(ctx: &ToolContext, args: serde_json::Value) -> Result<ToolOutput, ToolError> {
        ReadTool.execute(args, ctx).await
    }

    #[tokio::test]
    async fn a_text_file_comes_back_as_its_numbered_lines() {
        let (dir, ctx) = temp_ctx();
        std::fs::write(dir.path().join("a.txt"), "hello\nworld\n").unwrap();

        let out = read(&ctx, json!({"path": "a.txt"})).await.unwrap();
        assert_eq!(out.content, "1\thello\n2\tworld\n");
        assert!(out.images.is_empty());
    }

    fn lines(count: usize) -> String {
        (1..=count).map(|n| format!("l{n}\n")).collect()
    }

    #[test]
    fn line_numbers_are_right_aligned_to_the_widest_number_shown() {
        let cases: &[(&str, usize, usize, &str)] = &[
            ("one\ntwo", 1, 10, "1\tone\n2\ttwo\n"),
            ("a\r\nb\r\n", 1, 10, "1\ta\n2\tb\n"),
            ("\u{feff}first\n", 1, 10, "1\tfirst\n"),
            ("\n\nx\n", 2, 10, "2\t\n3\tx\n"),
        ];
        for (text, first, limit, expected) in cases {
            assert_eq!(plain_numbered(text, *first, *limit), *expected, "{text:?}");
        }
        let shown = plain_numbered(&lines(12), 8, 3);
        assert_eq!(shown, " 8\tl8\n 9\tl9\n10\tl10\n[2 more lines; continue with offset 11]\n");
        let shown = plain_numbered(&lines(12), 9, 1);
        assert_eq!(shown, "9\tl9\n[3 more lines; continue with offset 10]\n");
    }

    #[test]
    fn a_read_that_stops_early_says_which_offset_continues_it() {
        let many = plain_numbered(&lines(MAX_LINES + 5), 1, MAX_LINES);
        assert!(many.ends_with("[5 more lines; continue with offset 2001]\n"), "{many}");
        assert_eq!(many.lines().count(), MAX_LINES + 1);

        let wide: String = (0..100).map(|_| format!("{}\n", "x".repeat(1000))).collect();
        let capped = plain_numbered(&wide, 1, MAX_LINES);
        assert!(capped.len() <= MAX_BYTES + 100, "{}", capped.len());
        let note = capped.lines().last().unwrap();
        assert!(note.contains("as this read reached 50 KB; continue with offset "), "{note}");

        assert!(!plain_numbered(&lines(3), 1, MAX_LINES).contains("continue"));
    }

    #[test]
    fn an_empty_file_or_an_offset_past_the_end_is_said_in_words() {
        assert_eq!(plain_numbered("", 1, 10), "[the file is empty]\n");
        assert_eq!(plain_numbered("\u{feff}", 1, 10), "[the file is empty]\n");
        assert_eq!(
            plain_numbered("a\nb\n", 5, 10),
            "[offset 5 is past the end: the file has 2 lines]\n"
        );
        assert_eq!(
            plain_numbered("a\n", 2, 10),
            "[offset 2 is past the end: the file has 1 line]\n"
        );
    }

    #[test]
    fn a_line_over_the_character_limit_is_cut_and_a_note_says_so() {
        let long = "é".repeat(MAX_LINE_CHARS + 10);
        let shown = plain_numbered(&format!("short\n{long}\n"), 1, 10);
        let mut rows = shown.lines();
        assert_eq!(rows.next(), Some("1\tshort"));
        assert_eq!(rows.next(), Some(format!("2\t{}", "é".repeat(MAX_LINE_CHARS)).as_str()));
        assert_eq!(
            rows.next(),
            Some("[1 line was cut at 2000 characters; `cut -c` in `shell` shows the rest]")
        );
    }

    #[test]
    fn a_line_cut_ends_before_a_known_secret_it_would_split() {
        let secret = "aB3dE5fG7hJ9kL1mN3pQ5rS7tU9vW1xY";
        let index = crate::agent::redact::SecretIndex::from_labeled_pairs([("env:T", secret)]);
        let secrets =
            SecretSpans::new(std::sync::Arc::new(index), crate::agent::redact::RedactScope::Values);
        let x = |n: usize| "x".repeat(n);
        let cases = [
            (format!("{}{secret}{}", x(1990), x(100)), x(1990)),
            (format!("{}{secret}{}", x(1968), x(100)), format!("{}{secret}", x(1968))),
        ];
        for (line, kept) in cases {
            let shown = numbered(&line, 1, 10, &secrets);
            let first = shown.lines().next().unwrap();
            assert_eq!(first, format!("1\t{kept}"));
        }
    }

    #[tokio::test]
    async fn offset_and_limit_pick_the_lines_and_zero_reads_from_the_start() {
        let (dir, ctx) = temp_ctx();
        std::fs::write(dir.path().join("a.txt"), lines(5)).unwrap();
        let cases = [
            (
                json!({"path": "a.txt", "offset": 2, "limit": 2}),
                "2\tl2\n3\tl3\n[2 more lines; continue with offset 4]\n",
            ),
            (
                json!({"path": "a.txt", "offset": 0, "limit": 1}),
                "1\tl1\n[4 more lines; continue with offset 2]\n",
            ),
            (json!({"path": "a.txt", "offset": 4, "limit": null}), "4\tl4\n5\tl5\n"),
        ];
        for (args, expected) in cases {
            assert_eq!(read(&ctx, args.clone()).await.unwrap().content, expected, "{args}");
        }
    }

    #[tokio::test]
    async fn a_file_with_a_nul_byte_or_invalid_utf8_is_refused() {
        let (dir, ctx) = temp_ctx();
        std::fs::write(dir.path().join("nul.dat"), b"text\0more").unwrap();
        std::fs::write(dir.path().join("latin.txt"), [b'a', 0xe9, b'\n']).unwrap();
        let err = read(&ctx, json!({"path": "nul.dat"})).await.unwrap_err().to_string();
        assert!(err.contains("nul.dat looks binary"), "{err}");
        let err = read(&ctx, json!({"path": "latin.txt"})).await.unwrap_err().to_string();
        assert!(err.contains("latin.txt is not UTF-8 text"), "{err}");
    }

    #[tokio::test]
    async fn an_image_file_comes_back_as_an_attachment_instead_of_its_bytes() {
        let (dir, ctx) = temp_ctx();
        std::fs::write(dir.path().join("shot.png"), png(64, 32)).unwrap();

        let out = read(&ctx, json!({"path": "shot.png"})).await.unwrap();
        assert_eq!(out.images.len(), 1);
        assert_eq!(out.images[0].name, "shot.png");
        assert!(out.content.contains("attached below"), "{}", out.content);
        assert!(out.content.contains("64×32"), "{}", out.content);
    }

    #[tokio::test]
    async fn an_image_is_recognised_by_its_bytes_whatever_its_name() {
        let (dir, ctx) = temp_ctx();
        std::fs::write(dir.path().join("shot.png"), png(64, 32)).unwrap();
        std::fs::write(dir.path().join("shot.txt"), png(64, 32)).unwrap();

        for name in ["shot.png", "shot.txt"] {
            let out = read(&ctx, json!({"path": name})).await.unwrap();
            assert_eq!(out.images.len(), 1, "{name}");
            assert!(out.content.starts_with("image: "), "{name}: {}", out.content);
        }
    }

    #[tokio::test]
    async fn an_oversized_image_is_refused_by_name_and_limit_rather_than_read_as_text() {
        let (dir, ctx) = temp_ctx();
        let path = dir.path().join("huge.png");
        let mut bytes = png(64, 32);
        bytes.resize(crate::agent::image::MAX_IMAGE_BYTES + 1, 0);
        std::fs::write(&path, bytes).unwrap();

        let message = read(&ctx, json!({"path": "huge.png"})).await.unwrap_err().to_string();
        assert!(message.contains("cannot attach"), "{message}");
        assert!(message.contains("limit"), "{message}");
    }

    #[tokio::test]
    async fn a_credential_file_is_refused_whatever_name_reaches_it() {
        let (dir, ctx) = temp_ctx();
        std::fs::create_dir_all(dir.path().join("certs")).unwrap();
        std::fs::write(dir.path().join(".env"), "SECRET=hunter2\n").unwrap();
        std::fs::write(dir.path().join("certs/server.pem"), "KEY\n").unwrap();
        let mut names = vec![".env".to_string(), "certs/server.pem".to_string()];
        names.push(dir.path().join("certs/../.env").display().to_string());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(dir.path().join(".env"), dir.path().join("notes.txt"))
                .unwrap();
            names.push("notes.txt".to_string());
        }
        for name in names {
            let err = read(&ctx, json!({"path": name})).await.unwrap_err().to_string();
            assert!(err.contains("secret/credential"), "{name}: {err}");
            assert!(!err.contains("hunter2"), "{name}: {err}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_named_pipe_or_a_symlink_to_one_is_refused_without_waiting_for_a_writer() {
        use crate::agent::tools::fifo_fixture::{
            execute_promptly, make_pipe_and_link, LINK_TO_PIPE, PIPE,
        };

        let dir = tempfile::tempdir().unwrap();
        make_pipe_and_link(dir.path());
        for name in [PIPE, LINK_TO_PIPE] {
            let err = execute_promptly(ReadTool, json!({"path": name}), dir.path()).unwrap_err();
            assert!(err.contains(PIPE), "{err}");
            assert!(err.contains("not a regular file"), "{err}");
        }
    }
}
