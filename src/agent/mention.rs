use std::path::{Path, PathBuf};

use crate::agent::image::{ImageData, ImageMediaType};
use crate::agent::tool::ToolContext;
use crate::agent::tools::files;

const MAX_IMAGE_FILE_BYTES: u64 = 5 * 1024 * 1024 / 4 * 3;
const MAX_TEXT_LINES: usize = 2000;
const MAX_TEXT_BYTES: usize = 32 * 1024;
const IMAGE_EXTENSIONS: [&str; 5] = ["png", "jpg", "jpeg", "gif", "webp"];
const SNIFF_BYTES: u64 = 12;
const LEADING_PUNCTUATION: [char; 4] = ['(', '"', '\'', '`'];
const TRAILING_PUNCTUATION: [char; 10] = [',', '.', ';', ':', '!', '?', ')', '"', '\'', '`'];
const FILE_OPEN: &str = "<file path=\"";
const FILE_CLOSE: &str = "</file>";
const READ_TOOL: &str = "read";

#[derive(Debug, Default, PartialEq)]
pub(crate) struct Expanded {
    pub text: String,
    pub files: Vec<String>,
    pub images: Vec<ImageData>,
}

enum Attachment {
    Text(String),
    Image(ImageData),
}

pub(crate) fn expand_at_references(message: &str, ctx: &ToolContext) -> Expanded {
    let mut expanded = Expanded { text: message.to_string(), ..Expanded::default() };
    let mut notes = Vec::new();
    let mut missing: Vec<&str> = Vec::new();
    let mut attached: Vec<PathBuf> = Vec::new();
    for reference in message.split_whitespace().filter_map(mentioned) {
        let trimmed = reference.trim_end_matches(TRAILING_PUNCTUATION);
        let Some((label, full)) =
            [reference, trimmed].into_iter().find_map(|named| found(ctx, named))
        else {
            if looks_like_a_path(trimmed) && !missing.contains(&trimmed) {
                missing.push(trimmed);
            }
            continue;
        };
        if attached.contains(&full) {
            continue;
        }
        match attach(ctx, &full, &label) {
            Ok(Attachment::Text(text)) => expanded.files.push(text),
            Ok(Attachment::Image(image)) => {
                notes.push(format!("{label} is attached as an image: {}", image.label()));
                expanded.images.push(image);
            }
            Err(why) => notes.push(format!("{label} is not attached: {why}")),
        }
        attached.push(full);
    }
    notes.extend(missing.iter().map(|path| format!("{path} is not attached: no file is there")));
    for note in notes {
        expanded.text.push_str(&format!("\n\n[{}]", note.trim_end_matches('.')));
    }
    expanded
}

fn mentioned(token: &str) -> Option<&str> {
    token.trim_start_matches(LEADING_PUNCTUATION).strip_prefix('@')
}

fn found(ctx: &ToolContext, named: &str) -> Option<(String, PathBuf)> {
    let label = home_expanded(named).unwrap_or_else(|| PathBuf::from(named));
    let full = ctx.root().join(&label);
    std::fs::metadata(&full).ok()?.is_file().then(|| (label.display().to_string(), full))
}

fn home_expanded(named: &str) -> Option<PathBuf> {
    files::home_expanded(crate::agent::config::home_dir().as_deref(), Path::new(named))
}

fn looks_like_a_path(reference: &str) -> bool {
    reference.contains('/')
        || reference.rsplit_once('.').is_some_and(|(name, extension)| {
            !name.is_empty()
                && (1..=4).contains(&extension.len())
                && extension.chars().all(|c| c.is_ascii_alphanumeric())
        })
}

fn is_image_path(full: &Path) -> bool {
    full.extension().and_then(|extension| extension.to_str()).is_some_and(|extension| {
        IMAGE_EXTENSIONS.iter().any(|known| extension.eq_ignore_ascii_case(known))
    })
}

fn holds_an_image(ctx: &ToolContext, full: &Path) -> bool {
    files::head(ctx, full, SNIFF_BYTES).is_some_and(|head| ImageMediaType::sniff(&head).is_some())
}

fn attach(ctx: &ToolContext, full: &Path, label: &str) -> Result<Attachment, String> {
    if is_image_path(full) || holds_an_image(ctx, full) {
        image(ctx, full, label).map(Attachment::Image)
    } else {
        text(ctx, full, label).map(Attachment::Text)
    }
}

fn image(ctx: &ToolContext, full: &Path, label: &str) -> Result<ImageData, String> {
    let size = files::regular_file(ctx, full).map_err(|e| e.to_string())?.len();
    let bytes = files::head(ctx, full, MAX_IMAGE_FILE_BYTES)
        .ok_or_else(|| "it cannot be read".to_string())?;
    ImageMediaType::sniff(&bytes)
        .ok_or_else(|| "it is not a PNG, JPEG, GIF or WebP image".to_string())?;
    if size > MAX_IMAGE_FILE_BYTES {
        return Err(format!(
            "it is an image of {} KB, more than the {} KB a provider takes",
            size.div_ceil(1024),
            MAX_IMAGE_FILE_BYTES / 1024
        ));
    }
    let name = Path::new(label)
        .file_name()
        .map_or_else(|| label.to_string(), |name| name.to_string_lossy().into_owned());
    ImageData::from_bytes(name, &bytes).map_err(|e| e.to_string())
}

fn text(ctx: &ToolContext, full: &Path, label: &str) -> Result<String, String> {
    let text = files::read_text(ctx, full).map_err(|e| e.to_string())?;
    if text.contains('\0') {
        return Err("it is not a text file".to_string());
    }
    let (text, report) = ctx.redact_tool_output(READ_TOOL, &text);
    let trailer = report.trailer().map(|trailer| format!("{trailer}\n")).unwrap_or_default();
    Ok(format!("{FILE_OPEN}{label}\">\n{}{trailer}{FILE_CLOSE}", head_of(&text)))
}

fn head_of(text: &str) -> String {
    let total = text.lines().count();
    let mut out = String::new();
    let mut shown = 0;
    for line in text.lines().take(MAX_TEXT_LINES) {
        if out.len() + line.len() + 1 > MAX_TEXT_BYTES {
            if shown == 0 {
                let note = format!(
                    "[line 1 is cut at {} KB; read the file for the rest]\n",
                    MAX_TEXT_BYTES / 1024
                );
                let room = MAX_TEXT_BYTES - note.len() - 1;
                out.push_str(&line[..line.floor_char_boundary(room)]);
                out.push('\n');
                out.push_str(&note);
                shown = 1;
            }
            break;
        }
        out.push_str(line);
        out.push('\n');
        shown += 1;
    }
    if shown < total {
        out.push_str(&format!("[{} more lines; read the file for the rest]\n", total - shown));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::image::png;
    use crate::agent::tools::files::temp_ctx;

    fn nothing_leaks(expanded: &Expanded, secret: &str) {
        assert!(!expanded.text.contains(secret), "{}", expanded.text);
        assert!(expanded.files.iter().all(|file| !file.contains(secret)), "{:?}", expanded.files);
    }

    #[test]
    fn a_message_without_references_is_unchanged() {
        let (_dir, ctx) = temp_ctx();
        assert_eq!(
            expand_at_references("plain message, no references", &ctx),
            Expanded { text: "plain message, no references".into(), ..Expanded::default() }
        );
    }

    #[test]
    fn a_text_file_goes_with_the_message_as_its_own_part() {
        let (dir, ctx) = temp_ctx();
        std::fs::write(dir.path().join("a.rs"), "fn main() {}\n").unwrap();
        let expanded = expand_at_references("look @a.rs", &ctx);
        assert_eq!(expanded.text, "look @a.rs");
        assert_eq!(expanded.files.len(), 1, "{:?}", expanded.files);
        assert!(expanded.files[0].starts_with("<file path=\"a.rs\">"), "{:?}", expanded.files);
        assert!(expanded.files[0].contains("fn main() {}"), "{:?}", expanded.files);
    }

    #[cfg(unix)]
    #[test]
    fn a_credential_file_is_refused_with_a_note_however_it_is_named() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("proj");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(parent.path().join(".env"), "SECRET=1").unwrap();
        std::fs::write(root.join(".env"), "SECRET=1").unwrap();
        std::os::unix::fs::symlink(root.join(".env"), root.join("notes.txt")).unwrap();
        let ctx = ToolContext::new(&root);
        for name in [".env", "notes.txt", "../.env"] {
            let expanded = expand_at_references(&format!("look @{name}"), &ctx);
            let note = format!("[{name} is not attached: ");
            assert!(expanded.text.contains(&note), "{name}: {}", expanded.text);
            nothing_leaks(&expanded, "SECRET=1");
        }
    }

    #[test]
    fn remex_own_config_is_refused_with_a_note() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("proj");
        std::fs::create_dir_all(&root).unwrap();
        let config = home.path().join("remex/config.json");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(&config, "--token hunter2").unwrap();
        let ctx = ToolContext::new(&root).protecting(&config);
        for name in ["../remex/config.json".to_string(), config.display().to_string()] {
            let expanded = expand_at_references(&format!("look @{name}"), &ctx);
            let note = format!("[{name} is not attached: ");
            assert!(expanded.text.contains(&note), "{name}: {}", expanded.text);
            nothing_leaks(&expanded, "hunter2");
        }
    }

    #[test]
    fn an_attached_text_gets_the_redaction_the_read_tool_output_gets() {
        let secret = "aB3dE5fG7hJ9kL1mN3pQ5rS7";
        let (dir, ctx) = temp_ctx();
        std::fs::create_dir(dir.path().join("logs")).unwrap();
        let body = format!("deploy started\nauth with {secret}\ndone\n");
        std::fs::write(dir.path().join("logs/deploy.log"), &body).unwrap();
        ctx.set_secret_index(crate::agent::redact::SecretIndex::from_labeled_pairs([(
            "env:DEPLOY_TOKEN",
            secret,
        )]));

        let expanded = expand_at_references("why did @logs/deploy.log fail", &ctx);
        nothing_leaks(&expanded, secret);
        let (read_output, report) = ctx.redact_tool_output("read", &body);
        let trailer = report.trailer().expect("the planted value is redacted");
        assert_eq!(expanded.files.len(), 1, "{:?}", expanded.files);
        assert!(expanded.files[0].contains(&read_output), "{:?}", expanded.files);
        assert!(expanded.files[0].contains(&trailer), "{:?}", expanded.files);
    }

    #[test]
    fn a_clean_attached_text_carries_no_redaction_trailer() {
        let (dir, ctx) = temp_ctx();
        std::fs::write(dir.path().join("a.rs"), "fn main() {}\n").unwrap();
        let expanded = expand_at_references("@a.rs", &ctx);
        assert_eq!(
            expanded.files,
            vec!["<file path=\"a.rs\">\nfn main() {}\n</file>".to_string()],
            "a file with nothing to redact is attached as it is"
        );
    }

    #[test]
    fn a_path_with_no_file_there_is_reported_as_missing() {
        let (_dir, ctx) = temp_ctx();
        let expanded = expand_at_references("look @nope.rs", &ctx);
        assert_eq!(expanded.text, "look @nope.rs\n\n[nope.rs is not attached: no file is there]");
    }

    #[test]
    fn a_relative_path_outside_the_project_is_attached() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("proj");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(parent.path().join("sibling.txt"), "external content").unwrap();
        let ctx = ToolContext::new(&root);
        let expanded = expand_at_references("look @../sibling.txt", &ctx);
        assert!(expanded.files[0].contains("external content"), "{:?}", expanded.files);
    }

    #[test]
    fn an_absolute_path_outside_the_project_is_attached() {
        let outside = tempfile::tempdir().unwrap();
        let abs = outside.path().join("notes.md");
        std::fs::write(&abs, "notes").unwrap();
        let root = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(root.path());
        let expanded = expand_at_references(&format!("look @{}", abs.display()), &ctx);
        assert!(expanded.files[0].contains("notes"), "{:?}", expanded.files);
    }

    #[test]
    fn several_files_are_attached_in_the_order_they_are_mentioned() {
        let (dir, ctx) = temp_ctx();
        std::fs::write(dir.path().join("a.rs"), "AAA").unwrap();
        std::fs::write(dir.path().join("b.rs"), "BBB").unwrap();
        let expanded = expand_at_references("@b.rs @a.rs", &ctx);
        assert_eq!(expanded.files.len(), 2, "{:?}", expanded.files);
        assert!(expanded.files[0].contains("BBB") && expanded.files[1].contains("AAA"));
    }

    #[test]
    fn a_directory_reference_attaches_nothing() {
        let (dir, ctx) = temp_ctx();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        let expanded = expand_at_references("look @src", &ctx);
        assert_eq!(expanded, Expanded { text: "look @src".into(), ..Expanded::default() });
    }

    #[cfg(unix)]
    #[test]
    fn a_named_pipe_reference_or_a_symlink_to_one_attaches_nothing_without_waiting_for_a_writer() {
        use crate::agent::tools::fifo_fixture::{
            make_pipe_and_link, returns_promptly, LINK_TO_PIPE, PIPE,
        };

        let dir = tempfile::tempdir().unwrap();
        make_pipe_and_link(dir.path());
        for name in [PIPE, LINK_TO_PIPE] {
            let root = dir.path().to_path_buf();
            let expanded = returns_promptly(move || {
                expand_at_references(&format!("look @{name}"), &ToolContext::new(&root))
            });
            assert!(expanded.files.is_empty() && expanded.images.is_empty(), "{expanded:?}");
        }
    }

    #[test]
    fn a_reference_is_tried_as_typed_and_without_trailing_punctuation_and_attaches_once() {
        let (dir, ctx) = temp_ctx();
        std::fs::write(dir.path().join("a.rs"), "AAA").unwrap();
        std::fs::write(dir.path().join("odd."), "ODD").unwrap();
        let expanded = expand_at_references("see @a.rs, then (@a.rs) and @a.rs! also @odd.", &ctx);
        assert_eq!(expanded.files.len(), 2, "{:?}", expanded.files);
        assert!(expanded.files[0].contains("AAA") && expanded.files[1].contains("ODD"));
        assert_eq!(expanded.text, "see @a.rs, then (@a.rs) and @a.rs! also @odd.");
    }

    #[test]
    fn a_reference_wrapped_in_parentheses_quotes_or_backticks_is_attached() {
        for message in ["see (@a.rs)", "see \"@a.rs\"", "see '@a.rs',", "see `@a.rs`."] {
            let (dir, ctx) = temp_ctx();
            std::fs::write(dir.path().join("a.rs"), "AAA").unwrap();
            let expanded = expand_at_references(message, &ctx);
            assert_eq!(expanded.files.len(), 1, "{message}: {:?}", expanded.files);
            assert_eq!(expanded.text, message, "{message}");
        }
    }

    #[test]
    fn an_email_address_or_a_word_with_an_inner_at_is_no_reference() {
        let (dir, ctx) = temp_ctx();
        std::fs::write(dir.path().join("a.rs"), "AAA").unwrap();
        let expanded = expand_at_references("mail me@a.rs or x(@a.rs", &ctx);
        assert_eq!(
            expanded,
            Expanded { text: "mail me@a.rs or x(@a.rs".into(), ..Expanded::default() }
        );
    }

    #[test]
    fn an_image_is_attached_as_an_image_whatever_its_file_name_says() {
        let (dir, ctx) = temp_ctx();
        std::fs::write(dir.path().join("screenshot"), png(4, 3)).unwrap();
        std::fs::write(dir.path().join("shot.dat"), png(5, 6)).unwrap();
        let expanded = expand_at_references("look @screenshot and @shot.dat", &ctx);
        let names: Vec<&str> = expanded.images.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, vec!["screenshot", "shot.dat"], "{}", expanded.text);
        assert!(expanded.files.is_empty(), "{:?}", expanded.files);
    }

    #[test]
    fn a_line_cut_at_the_byte_limit_is_said_to_be_cut() {
        let one_huge = "x".repeat(MAX_TEXT_BYTES * 2);
        let shown = head_of(&one_huge);
        assert!(shown.len() <= MAX_TEXT_BYTES, "{}", shown.len());
        assert!(
            shown.ends_with("[line 1 is cut at 32 KB; read the file for the rest]\n"),
            "{}",
            &shown[shown.len() - 80..]
        );
        let then_more = format!("{one_huge}\nnext\n");
        let shown = head_of(&then_more);
        assert!(shown.len() <= MAX_TEXT_BYTES + 64, "{}", shown.len());
        assert!(
            shown.ends_with(
                "[line 1 is cut at 32 KB; read the file for the rest]\n[1 more lines; read the file for the rest]\n"
            ),
            "{}",
            &shown[shown.len() - 120..]
        );
    }

    #[test]
    fn a_missing_reference_is_noted_once_and_only_when_it_looks_like_a_path() {
        let cases = [
            ("src/x", true),
            ("nope.rs", true),
            ("a.b1c2", true),
            ("v1.0.tar.gz", true),
            ("user", false),
            (".bashrc", false),
            ("x.toolong", false),
            ("x.r-s", false),
            ("trailing.", false),
        ];
        for (reference, noted) in cases {
            assert_eq!(looks_like_a_path(reference), noted, "{reference}");
        }
        let (_dir, ctx) = temp_ctx();
        let expanded = expand_at_references("@nope.rs and @nope.rs. ping @alice", &ctx);
        assert_eq!(
            expanded.text,
            "@nope.rs and @nope.rs. ping @alice\n\n[nope.rs is not attached: no file is there]"
        );
    }

    #[test]
    fn a_tilde_reference_names_a_file_under_home() {
        let home = crate::agent::config::home_dir().unwrap();
        assert_eq!(home_expanded("~"), Some(home.clone()));
        assert_eq!(home_expanded("~/notes.md"), Some(home.join("notes.md")));
        assert_eq!(home_expanded("notes.md"), None);
        assert_eq!(home_expanded("~other/x"), None);
    }

    #[test]
    fn a_file_with_a_nul_byte_is_not_attached_as_text() {
        let (dir, ctx) = temp_ctx();
        std::fs::write(dir.path().join("blob.dat"), "a\0b").unwrap();
        let expanded = expand_at_references("@blob.dat", &ctx);
        assert_eq!(expanded.text, "@blob.dat\n\n[blob.dat is not attached: it is not a text file]");
        assert!(expanded.files.is_empty());
    }

    #[test]
    fn an_attached_text_shows_whole_lines_up_to_its_line_and_byte_limits_and_counts_the_rest() {
        let many: String = (1..=MAX_TEXT_LINES + 5).map(|n| format!("{n}\n")).collect();
        let wide = format!("{}\n", "x".repeat(MAX_TEXT_BYTES / 2)).repeat(3);
        let one_huge = "é".repeat(MAX_TEXT_BYTES);
        let shown = head_of(&many);
        assert!(shown.ends_with("2000\n[5 more lines; read the file for the rest]\n"), "{shown}");
        let shown = head_of(&wide);
        assert_eq!(shown.lines().count(), 2, "one wide line and the note");
        assert!(shown.ends_with("[2 more lines; read the file for the rest]\n"));
        let shown = head_of(&one_huge);
        assert!(shown.len() <= MAX_TEXT_BYTES, "{}", shown.len());
        assert!(shown.starts_with('é') && shown.contains("é\n[line 1 is cut"), "{shown}");
        assert_eq!(head_of("a\nb\n"), "a\nb\n");
        assert_eq!(head_of(""), "");
    }

    #[test]
    fn an_image_lands_only_in_the_images_and_a_rejected_one_only_in_a_note() {
        use crate::agent::image::{MAX_IMAGE_BYTES, MAX_IMAGE_EDGE};

        let mut oversized = png(2, 2);
        oversized.resize(MAX_IMAGE_BYTES + 1024 * 1024, 0);
        let cases: Vec<(&str, Vec<u8>, &str, usize)> = vec![
            ("shot.png", png(1024, 768), "[shot.png is attached as an image: shot.png 1024×768 png", 1),
            ("huge.png", oversized, "[huge.png is not attached: it is an image of 6144 KB", 0),
            (
                "wide.png",
                png(MAX_IMAGE_EDGE + 1, 10),
                "[wide.png is not attached: image is 8001×10, the limit is 8000 px on either edge; \
                 save a smaller copy to a new file and use that, leaving the original untouched]",
                0,
            ),
            ("liar.png", b"not a png at all".to_vec(), "[liar.png is not attached: it is not a PNG", 0),
            (".env", png(4, 4), "[.env is not attached: ", 0),
            (
                "id_rsa.png",
                png(4, 4),
                "[id_rsa.png is not attached: id_rsa.png: looks like a secret/credential file",
                0,
            ),
        ];

        let (dir, ctx) = temp_ctx();
        for (name, bytes, want, images) in cases {
            std::fs::write(dir.path().join(name), &bytes).unwrap();
            let expanded = expand_at_references(&format!("look @{name}"), &ctx);
            assert!(expanded.text.contains(want), "{name}: {}", expanded.text);
            assert_eq!(expanded.images.len(), images, "{name}");
            assert!(expanded.files.is_empty(), "{name}: {:?}", expanded.files);
        }
    }

    #[test]
    fn several_images_are_collected_in_the_order_they_are_mentioned() {
        let (dir, ctx) = temp_ctx();
        std::fs::write(dir.path().join("a.png"), png(2, 2)).unwrap();
        std::fs::write(dir.path().join("b.png"), png(3, 3)).unwrap();
        let expanded = expand_at_references("@b.png then @a.png", &ctx);
        let names: Vec<&str> = expanded.images.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, vec!["b.png", "a.png"]);
    }
}
