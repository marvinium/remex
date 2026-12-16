use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use async_trait::async_trait;
use ignore::overrides::OverrideBuilder;
use ignore::WalkBuilder;

use crate::agent::error::ToolError;
use crate::agent::tool::{Tool, ToolContext, ToolOutput};
use crate::agent::tools::files::{resolve, shown};
use crate::agent::tools::schema::GLOB;
use crate::agent::tools::{arguments, MAX_BYTES, MAX_LINES};

const NO_FILES: &str = "No files.\n";
const BUILD_OUTPUT_DIR: &str = "target";
const GIT_DIR: &str = ".git";

static DESCRIPTION: LazyLock<String> = LazyLock::new(|| {
    format!(
        "List the files under a directory, sorted, one path per line. Skips files git ignores, \
         and hidden paths and target directories unless hidden is set or the pattern names a \
         hidden path. With depth, deeper directories show once as `dir/`. At most {MAX_LINES} \
         lines or {} KB. Use it, not `ls` or `find` in `shell`.",
        MAX_BYTES / 1024
    )
});

#[derive(serde::Deserialize)]
struct GlobArgs {
    path: Option<String>,
    depth: Option<usize>,
    pattern: Option<String>,
    #[serde(default)]
    hidden: bool,
}

fn names_a_hidden_path(pattern: &str) -> bool {
    pattern.split('/').any(|part| part.starts_with('.') && part != "." && part != "..")
}

fn listed_by_name(name: &str, hidden: bool) -> bool {
    match hidden {
        true => name != GIT_DIR,
        false => name != BUILD_OUTPUT_DIR && !name.starts_with('.'),
    }
}

fn anchored(root: &Path, pattern: &str) -> String {
    let below_root = Path::new(pattern).strip_prefix(root).ok().and_then(Path::to_str);
    let mut rest = below_root.unwrap_or(pattern);
    let mut anchor = below_root.is_some();
    while let Some(stripped) = rest.strip_prefix("./") {
        rest = stripped.trim_start_matches('/');
        anchor = true;
    }
    match anchor && !rest.starts_with('/') {
        true => format!("/{rest}"),
        false => rest.to_string(),
    }
}

pub(crate) fn walk(
    ctx: &ToolContext,
    root: &Path,
    pattern: Option<&str>,
    hidden: bool,
) -> Result<Vec<PathBuf>, ToolError> {
    if !root.exists() {
        return Err(ToolError::Execution(format!(
            "{}: no such file or directory",
            shown(ctx.root(), root)
        )));
    }
    let pattern = pattern.map(|pattern| anchored(root, pattern));
    let pattern = pattern.as_deref();
    let hidden = hidden || pattern.is_some_and(names_a_hidden_path);
    let mut walker = WalkBuilder::new(root);
    walker.hidden(false).filter_entry(move |entry| {
        entry.depth() == 0 || listed_by_name(&entry.file_name().to_string_lossy(), hidden)
    });
    if let Some(pattern) = pattern {
        let whitelist = OverrideBuilder::new(root)
            .add(pattern)
            .and_then(|builder| builder.build())
            .map_err(|e| ToolError::Execution(format!("bad glob: {e}")))?;
        walker.overrides(whitelist);
    }
    let mut files: Vec<PathBuf> = walker
        .build()
        .flatten()
        .filter(|entry| entry.file_type().is_some_and(|kind| kind.is_file() || kind.is_symlink()))
        .map(ignore::DirEntry::into_path)
        .collect();
    files.sort();
    Ok(files)
}

fn entry(ctx: &ToolContext, root: &Path, file: &Path, depth: usize) -> String {
    let below = match file.strip_prefix(root) {
        Ok(below) if !below.as_os_str().is_empty() => below,
        _ => return shown(ctx.root(), file),
    };
    let parts: Vec<_> = below.iter().collect();
    match parts.len() > depth {
        true => format!("{}/", parts[..depth].iter().collect::<PathBuf>().display()),
        false => below.display().to_string(),
    }
}

fn render(entries: BTreeSet<String>) -> String {
    if entries.is_empty() {
        return NO_FILES.to_string();
    }
    let total = entries.len();
    let mut text = String::new();
    let mut kept = 0;
    for entry in entries {
        if kept == MAX_LINES || text.len() + entry.len() + 1 > MAX_BYTES {
            break;
        }
        text.push_str(&entry);
        text.push('\n');
        kept += 1;
    }
    if kept < total {
        text.push_str(&format!(
            "[{} more entries; narrow the listing with path, depth or pattern]\n",
            total - kept
        ));
    }
    text
}

fn list(ctx: &ToolContext, args: &GlobArgs) -> Result<String, ToolError> {
    let root = resolve(ctx.root(), args.path.as_deref().unwrap_or("."));
    let files = walk(ctx, &root, args.pattern.as_deref(), args.hidden)?;
    let depth = args.depth.unwrap_or(usize::MAX).max(1);
    Ok(render(files.iter().map(|file| entry(ctx, &root, file, depth)).collect()))
}

pub(crate) struct GlobTool;

#[async_trait]
impl Tool for GlobTool {
    fn name(&self) -> &str {
        "glob"
    }

    fn description(&self) -> &str {
        &DESCRIPTION
    }

    fn parameters(&self) -> serde_json::Value {
        GLOB.clone()
    }

    fn read_only(&self) -> bool {
        true
    }

    fn summarize(&self, args: &serde_json::Value) -> Option<String> {
        args["pattern"].as_str().or_else(|| args["path"].as_str()).map(str::to_string)
    }

    async fn execute(
        &self,
        args: serde_json::Value,
        ctx: &ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        let args: GlobArgs = arguments(args)?;
        let ctx = ctx.clone();
        let text = tokio::task::spawn_blocking(move || list(&ctx, &args))
            .await
            .map_err(|e| ToolError::Execution(e.to_string()))??;
        Ok(text.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    async fn glob(dir: &tempfile::TempDir, args: serde_json::Value) -> String {
        let ctx = ToolContext::new(dir.path());
        GlobTool.execute(args, &ctx).await.unwrap().content
    }

    async fn glob_err(dir: &tempfile::TempDir, args: serde_json::Value) -> String {
        let ctx = ToolContext::new(dir.path());
        GlobTool.execute(args, &ctx).await.unwrap_err().to_string()
    }

    fn touch(dir: &tempfile::TempDir, names: &[&str]) {
        for name in names {
            let full = dir.path().join(name);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, "").unwrap();
        }
    }

    #[tokio::test]
    async fn a_glob_lists_the_matching_files_at_every_depth_sorted() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/a.rs"), "").unwrap();
        std::fs::write(dir.path().join("b.rs"), "").unwrap();
        std::fs::write(dir.path().join("c.txt"), "").unwrap();

        assert_eq!(glob(&dir, json!({"pattern": "*.rs"})).await, "b.rs\nsrc/a.rs\n");
        assert_eq!(glob(&dir, json!({"path": "src"})).await, "a.rs\n");
    }

    #[tokio::test]
    async fn the_visible_listing_drops_target_and_dot_names_and_the_hidden_one_drops_only_git() {
        let dir = tempfile::tempdir().unwrap();
        touch(
            &dir,
            &[
                "a.txt",
                ".env.example",
                ".github/ci.yml",
                ".git/HEAD",
                "target/out.rs",
                "x/target/y",
            ],
        );
        let cases = [
            (json!({}), "a.txt\n"),
            (
                json!({"hidden": true}),
                ".env.example\n.github/ci.yml\na.txt\ntarget/out.rs\nx/target/y\n",
            ),
            (json!({"pattern": ".github/*"}), ".github/ci.yml\n"),
            (json!({"pattern": "**/.env*"}), ".env.example\n"),
        ];
        for (args, want) in cases {
            assert_eq!(glob(&dir, args.clone()).await, want, "{args}");
        }
    }

    #[tokio::test]
    async fn files_git_ignores_are_not_listed() {
        let dir = tempfile::tempdir().unwrap();
        touch(&dir, &[".git/HEAD", "kept.txt", "ignored.txt", "build/out.txt"]);
        std::fs::write(dir.path().join(".gitignore"), "ignored.txt\nbuild/\n").unwrap();

        assert_eq!(glob(&dir, json!({})).await, "kept.txt\n");
        assert_eq!(glob(&dir, json!({"hidden": true})).await, ".gitignore\nkept.txt\n");
    }

    #[tokio::test]
    async fn depth_folds_deeper_entries_into_their_directory_and_zero_counts_as_one() {
        let dir = tempfile::tempdir().unwrap();
        touch(&dir, &["a.txt", "src/b.rs", "src/deep/c.rs", "src/deep/d.rs"]);
        let cases = [
            (json!({"depth": 1}), "a.txt\nsrc/\n"),
            (json!({"depth": 0}), "a.txt\nsrc/\n"),
            (json!({"depth": 2}), "a.txt\nsrc/b.rs\nsrc/deep/\n"),
            (json!({"depth": 1, "path": "src"}), "b.rs\ndeep/\n"),
        ];
        for (args, want) in cases {
            assert_eq!(glob(&dir, args.clone()).await, want, "{args}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_symlink_is_listed_under_its_own_path_and_a_directory_link_is_never_entered() {
        let dir = tempfile::tempdir().unwrap();
        touch(&dir, &["real/a.txt", "ignored/x.txt"]);
        let link = |target: &str, name: &str| {
            std::os::unix::fs::symlink(target, dir.path().join(name)).unwrap();
        };
        link("real/a.txt", "file_link.txt");
        link("real", "dir_link");
        link("nowhere", "dangling");
        link("loop", "loop");
        link("..", "real/up");
        link("real", ".hidden_link");
        link("real", "skipped");
        std::fs::write(dir.path().join(".gitignore"), "ignored\nskipped\n").unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        let cases = [
            (json!({}), "dangling\ndir_link\nfile_link.txt\nloop\nreal/a.txt\nreal/up\n"),
            (json!({"pattern": "*link*"}), "dir_link\nfile_link.txt\n"),
            (json!({"depth": 1}), "dangling\ndir_link\nfile_link.txt\nloop\nreal/\n"),
            (
                json!({"hidden": true, "pattern": "*link*"}),
                ".hidden_link\ndir_link\nfile_link.txt\n",
            ),
        ];
        for (args, want) in cases {
            assert_eq!(glob(&dir, args.clone()).await, want, "{args}");
        }
    }

    #[tokio::test]
    async fn a_long_listing_stops_at_its_line_budget_with_a_note_to_narrow_it() {
        let dir = tempfile::tempdir().unwrap();
        for n in 0..MAX_LINES + 5 {
            std::fs::write(dir.path().join(format!("{n:05}.txt")), "").unwrap();
        }
        let out = glob(&dir, json!({})).await;
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), MAX_LINES + 1);
        assert_eq!(
            lines[MAX_LINES],
            "[5 more entries; narrow the listing with path, depth or pattern]"
        );
    }

    #[test]
    fn a_listing_stops_at_its_byte_budget() {
        let name = "x".repeat(1000);
        let entries: BTreeSet<String> = (0..60).map(|n| format!("{n:02}{name}")).collect();
        let out = render(entries);
        let (kept, note) = out.rsplit_once("[").unwrap();
        let line = name.len() + 3;
        assert_eq!(kept.len(), (MAX_BYTES / line) * line);
        assert_eq!(note, "9 more entries; narrow the listing with path, depth or pattern]\n");
    }

    #[tokio::test]
    async fn a_bad_glob_and_a_missing_root_are_errors() {
        let dir = tempfile::tempdir().unwrap();
        let cases = [
            (json!({"pattern": "a[b"}), "bad glob: "),
            (json!({"path": "nope"}), "nope: no such file or directory"),
        ];
        for (args, want) in cases {
            let err = glob_err(&dir, args.clone()).await;
            assert!(err.starts_with(want), "{args}: {err}");
        }
    }

    #[test]
    fn a_pattern_spelled_from_the_root_or_with_a_leading_dot_slash_is_anchored_at_the_root() {
        let root = Path::new("/r/proj");
        let cases = [
            ("*.rs", "*.rs"),
            ("src/*.rs", "src/*.rs"),
            ("/src/*.rs", "/src/*.rs"),
            ("./src/*.rs", "/src/*.rs"),
            ("././*.rs", "/*.rs"),
            (".//a/*.rs", "/a/*.rs"),
            ("/r/proj/src/*.rs", "/src/*.rs"),
            ("/r/proj/**/*.rs", "/**/*.rs"),
            ("/r/project/*.rs", "/r/project/*.rs"),
            ("/elsewhere/*.rs", "/elsewhere/*.rs"),
            (".github/*", ".github/*"),
        ];
        for (pattern, expected) in cases {
            assert_eq!(anchored(root, pattern), expected, "{pattern}");
        }
    }

    #[tokio::test]
    async fn a_pattern_with_a_leading_dot_slash_or_the_root_path_lists_what_it_names() {
        let dir = tempfile::tempdir().unwrap();
        touch(&dir, &["a.rs", "src/b.rs", "src/deep/c.rs"]);
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let absolute = format!("{}/src/*.rs", root.display());
        let hidden_above = format!("{}/**/*.rs", root.display());
        let cases = [
            (json!({"pattern": "./src/*.rs"}), "src/b.rs\n"),
            (json!({"pattern": "./*.rs"}), "a.rs\n"),
            (json!({"pattern": absolute}), "src/b.rs\n"),
            (json!({"pattern": hidden_above}), "a.rs\nsrc/b.rs\nsrc/deep/c.rs\n"),
            (json!({"path": "src", "pattern": "./*.rs"}), "b.rs\n"),
        ];
        for (args, want) in cases {
            assert_eq!(glob(&dir, args.clone()).await, want, "{args}");
        }
    }

    #[test]
    fn a_pattern_names_a_hidden_path_when_a_segment_starts_with_a_dot() {
        let cases = [
            (".github/**", true),
            ("**/.env*", true),
            ("src/.hidden/*.rs", true),
            ("./*.rs", false),
            ("../x/*.rs", false),
            ("**/*.rs", false),
        ];
        for (pattern, want) in cases {
            assert_eq!(names_a_hidden_path(pattern), want, "{pattern}");
        }
    }

    #[tokio::test]
    async fn credential_paths_are_listed_as_the_only_way_to_learn_such_a_file_exists() {
        let (dir, ctx) = crate::agent::tools::files::temp_ctx();
        std::fs::create_dir_all(dir.path().join("certs")).unwrap();
        std::fs::write(dir.path().join("certs/server.pem"), "KEY").unwrap();

        let out = GlobTool.execute(json!({"pattern": "**/*.pem"}), &ctx).await.unwrap().content;
        assert_eq!(out, "certs/server.pem\n");

        let err = ctx.ensure_readable(&ctx.resolve("certs/server.pem").unwrap()).unwrap_err();
        assert!(
            err.to_string().contains("secret/credential"),
            "listing the path must not make the contents readable: {err}"
        );
    }

    #[tokio::test]
    async fn no_match_reports_no_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "").unwrap();

        assert_eq!(glob(&dir, json!({"pattern": "*.rs"})).await, "No files.\n");
    }

    #[test]
    fn the_call_is_summarized_by_its_pattern_then_its_path() {
        let cases = [
            (json!({"pattern": "**/*.rs", "path": "src"}), Some("**/*.rs")),
            (json!({"path": "src"}), Some("src")),
            (json!({}), None),
        ];
        for (args, want) in cases {
            assert_eq!(GlobTool.summarize(&args).as_deref(), want, "{args}");
        }
    }

    #[tokio::test]
    async fn the_filter_argument_is_pattern_and_glob_is_refused_as_unknown() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "").unwrap();
        std::fs::write(dir.path().join("b.txt"), "").unwrap();
        let cases = [
            (json!({"pattern": "*.rs"}), Ok("a.rs\n")),
            (json!({"pattern": "*.txt", "path": ".", "depth": 1}), Ok("b.txt\n")),
            (
                json!({"glob": "*.rs"}),
                Err("`glob` does not take `glob`. It takes `path`, `depth`, `pattern`, `hidden`."),
            ),
        ];
        for (args, want) in cases {
            let call = crate::agent::backend::ToolUse {
                id: "t1".into(),
                name: "glob".into(),
                arguments: args.clone(),
            };
            match want {
                Ok(listing) => {
                    assert_eq!(crate::agent::tool::arguments_refusal(&GlobTool, &call), None);
                    assert_eq!(glob(&dir, args).await, listing);
                }
                Err(refusal) => {
                    let got =
                        crate::agent::tool::arguments_refusal(&GlobTool, &call).expect("refused");
                    assert!(got.contains(refusal), "{got}");
                }
            }
        }
    }
}
