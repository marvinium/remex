use std::path::Path;

use async_trait::async_trait;
use serde::Deserialize;

use crate::agent::error::ToolError;
use crate::agent::tool::{FileEdit, Tool, ToolContext, ToolOutput, ToolPayload, WriteAction};
use crate::agent::tools::{arguments, files};

const DESCRIPTION: &str = "Create a file or replace all of it with `content`, making missing \
     parent directories. To change part of a file, use `edit`.";

#[derive(Deserialize)]
struct WriteArgs {
    path: String,
    content: String,
}

enum Before {
    Absent,
    Text(String),
    Unread,
}

pub struct WriteTool;

#[async_trait]
impl Tool for WriteTool {
    fn name(&self) -> &str {
        "write"
    }

    fn description(&self) -> &str {
        DESCRIPTION
    }

    fn parameters(&self) -> serde_json::Value {
        crate::agent::tools::schema::WRITE.clone()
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
        let args: WriteArgs = arguments(args)?;
        let full = ctx.resolve(&args.path)?;
        let before = before(ctx, &full);
        files::write_atomic(ctx.root(), &full, args.content.as_bytes())?;
        let shown = files::shown(ctx.root(), &full);
        let (reply, is_new, old) = match before {
            Before::Absent => (format!("Created {shown}."), true, String::new()),
            Before::Text(old) => {
                let reply = match old.lines().count() {
                    1 => format!("Replaced {shown}, which had 1 line."),
                    lines => format!("Replaced {shown}, which had {lines} lines."),
                };
                (reply, false, old)
            }
            Before::Unread => (format!("Replaced {shown}."), false, String::new()),
        };
        let payload = ToolPayload::FileEdit(FileEdit {
            path: full.display().to_string(),
            old,
            new: args.content,
            is_new,
        });
        Ok(ToolOutput::with_payload(reply, payload))
    }
}

fn before(ctx: &ToolContext, full: &Path) -> Before {
    match std::fs::metadata(full) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Before::Absent,
        Ok(meta) if meta.is_file() => {
            files::read_text(ctx, full).map_or(Before::Unread, Before::Text)
        }
        _ => Before::Unread,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::tools::files::{file_edit, temp_ctx};
    use serde_json::json;

    async fn write(ctx: &ToolContext, args: serde_json::Value) -> Result<ToolOutput, ToolError> {
        WriteTool.execute(args, ctx).await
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
            let err =
                execute_promptly(WriteTool, json!({"path": name, "content": "hi"}), dir.path())
                    .unwrap_err();
            assert!(err.contains(PIPE), "{err}");
            assert!(err.contains("not a regular file"), "{err}");
        }
    }

    #[tokio::test]
    async fn writes_and_creates_parent_dirs() {
        let (dir, ctx) = temp_ctx();

        let out = write(&ctx, json!({"path": "sub/a.txt", "content": "hi"})).await.unwrap();

        assert_eq!(std::fs::read_to_string(dir.path().join("sub/a.txt")).unwrap(), "hi");
        assert_eq!(out.content, "Created sub/a.txt.");
        let edit = file_edit(out);
        assert!(edit.is_new);
        assert_eq!((edit.old.as_str(), edit.new.as_str()), ("", "hi"));
        assert!(edit.path.ends_with("sub/a.txt"), "{}", edit.path);
    }

    #[tokio::test]
    async fn the_reply_counts_the_lines_the_replaced_file_had_and_no_overwrite_is_new() {
        let cases: &[(&[u8], &str)] = &[
            (b"", "Replaced a.txt, which had 0 lines."),
            (b"one", "Replaced a.txt, which had 1 line."),
            (b"one\ntwo\nthree\n", "Replaced a.txt, which had 3 lines."),
            (&[0xff, 0xfe, 0x00, 0x80], "Replaced a.txt."),
        ];
        for (old, expected) in cases {
            let (dir, ctx) = temp_ctx();
            std::fs::write(dir.path().join("a.txt"), old).unwrap();
            let out = write(&ctx, json!({"path": "a.txt", "content": "x"})).await.unwrap();
            assert_eq!(out.content, *expected, "{old:?}");
            assert!(!file_edit(out).is_new, "{old:?}: an overwrite is not new");
        }
    }

    #[tokio::test]
    async fn an_overwrite_shows_the_old_text_in_its_payload() {
        let (dir, ctx) = temp_ctx();
        std::fs::write(dir.path().join("a.txt"), "old\n").unwrap();

        let out = write(&ctx, json!({"path": "a.txt", "content": "new\n"})).await.unwrap();

        assert_eq!(std::fs::read_to_string(dir.path().join("a.txt")).unwrap(), "new\n");
        assert_eq!(out.content, "Replaced a.txt, which had 1 line.");
        let edit = file_edit(out);
        assert_eq!((edit.old.as_str(), edit.new.as_str()), ("old\n", "new\n"));
    }

    #[tokio::test]
    async fn writing_a_credential_file_never_reads_its_old_contents() {
        let (dir, ctx) = temp_ctx();
        std::fs::write(dir.path().join(".env"), "SECRET=hunter2\n").unwrap();

        let out = write(&ctx, json!({"path": ".env", "content": "A=1\n"})).await.unwrap();

        assert_eq!(std::fs::read_to_string(dir.path().join(".env")).unwrap(), "A=1\n");
        assert!(!out.content.contains("hunter2"), "{}", out.content);
        let edit = file_edit(out);
        assert!(!edit.is_new);
        assert!(edit.old.is_empty(), "{}", edit.old);
    }

    #[tokio::test]
    async fn a_new_credential_file_is_reported_created() {
        let (dir, ctx) = temp_ctx();

        let out = write(&ctx, json!({"path": ".npmrc", "content": "registry=x\n"})).await.unwrap();

        assert_eq!(out.content, "Created .npmrc.");
        assert_eq!(std::fs::read_to_string(dir.path().join(".npmrc")).unwrap(), "registry=x\n");
    }
}
