use std::io::{Read as _, Write as _};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::agent::error::ToolError;
use crate::agent::tool::ToolContext;

pub(crate) const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_LINKS_FOLLOWED: usize = 40;

static TEMP_FILES_MADE: AtomicU64 = AtomicU64::new(0);

const HOME: &str = "~";

pub(crate) fn resolve(root: &Path, path: impl AsRef<Path>) -> PathBuf {
    resolve_in(root, crate::agent::config::home_dir().as_deref(), path.as_ref())
}

pub(crate) fn resolve_in(root: &Path, home: Option<&Path>, path: &Path) -> PathBuf {
    match home_expanded(home, path) {
        Some(expanded) => resolved(&expanded),
        None => resolved(&root.join(path)),
    }
}

pub(crate) fn home_expanded(home: Option<&Path>, path: &Path) -> Option<PathBuf> {
    let mut parts = path.components();
    if parts.next()? != Component::Normal(HOME.as_ref()) {
        return None;
    }
    let rest = parts.as_path();
    let home = home?;
    Some(if rest.as_os_str().is_empty() { home.to_path_buf() } else { home.join(rest) })
}

fn resolved(joined: &Path) -> PathBuf {
    let parts: Vec<Component<'_>> = joined.components().collect();
    for kept in (1..=parts.len()).rev() {
        let prefix: PathBuf = parts[..kept].iter().collect();
        if let Ok(canonical) = std::fs::canonicalize(&prefix) {
            return normalized(canonical, &parts[kept..]);
        }
    }
    normalized(PathBuf::new(), &parts)
}

fn normalized(mut path: PathBuf, rest: &[Component<'_>]) -> PathBuf {
    for part in rest {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                path.pop();
            }
            other => path.push(other.as_os_str()),
        }
    }
    path
}

pub(crate) fn shown(root: &Path, full: &Path) -> String {
    full.strip_prefix(root).unwrap_or(full).display().to_string()
}

fn failed(root: &Path, full: &Path, error: &std::io::Error) -> ToolError {
    let shown = shown(root, full);
    match error.kind() {
        std::io::ErrorKind::NotFound => ToolError::Execution(format!("{shown}: no such file")),
        _ => ToolError::Execution(format!("{shown}: {error}")),
    }
}

fn not_regular(root: &Path, full: &Path) -> ToolError {
    ToolError::Execution(format!("{} is not a regular file", shown(root, full)))
}

pub(crate) fn regular_file(ctx: &ToolContext, full: &Path) -> Result<std::fs::Metadata, ToolError> {
    let meta = std::fs::metadata(full).map_err(|e| failed(ctx.root(), full, &e))?;
    ctx.ensure_readable(full)?;
    if let Ok(canonical) = std::fs::canonicalize(full) {
        ctx.ensure_readable(&canonical)?;
    }
    if !meta.is_file() {
        return Err(not_regular(ctx.root(), full));
    }
    Ok(meta)
}

pub(crate) fn head(ctx: &ToolContext, full: &Path, bytes: u64) -> Option<Vec<u8>> {
    regular_file(ctx, full).ok()?;
    let mut head = Vec::new();
    std::fs::File::open(full).ok()?.take(bytes).read_to_end(&mut head).ok()?;
    Some(head)
}

pub(crate) fn read_bytes(ctx: &ToolContext, full: &Path) -> Result<Vec<u8>, ToolError> {
    let meta = regular_file(ctx, full)?;
    if meta.len() > MAX_FILE_BYTES {
        return Err(too_large(ctx.root(), full, meta.len()));
    }
    let mut bytes = Vec::new();
    std::fs::File::open(full)
        .and_then(|file| file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes))
        .map_err(|e| failed(ctx.root(), full, &e))?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(too_large(ctx.root(), full, bytes.len() as u64));
    }
    Ok(bytes)
}

fn too_large(root: &Path, full: &Path, bytes: u64) -> ToolError {
    ToolError::Execution(format!(
        "{} is {}, over the {} a file read takes",
        shown(root, full),
        crate::agent::image::human_bytes(usize::try_from(bytes).unwrap_or(usize::MAX)),
        crate::agent::image::human_bytes(MAX_FILE_BYTES as usize)
    ))
}

pub(crate) fn read_text(ctx: &ToolContext, full: &Path) -> Result<String, ToolError> {
    let bytes = read_bytes(ctx, full)?;
    String::from_utf8(bytes)
        .map_err(|_| ToolError::Execution(format!("{} is not UTF-8 text", shown(ctx.root(), full))))
}

pub(crate) fn write_atomic(root: &Path, full: &Path, bytes: &[u8]) -> Result<(), ToolError> {
    let target = written_path(full);
    let fail = |e: std::io::Error| failed(root, &target, &e);
    let existing = match std::fs::metadata(&target) {
        Ok(meta) if !meta.is_file() => return Err(not_regular(root, &target)),
        Ok(meta) if meta.permissions().readonly() => {
            return Err(ToolError::Execution(format!("{} is read-only", shown(root, &target))));
        }
        Ok(meta) => Some(meta),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(fail(e)),
    };
    let dir = target.parent().unwrap_or(Path::new("/"));
    std::fs::create_dir_all(dir).map_err(fail)?;
    if existing.as_ref().is_some_and(|meta| meta.nlink() > 1) {
        return std::fs::write(&target, bytes).map_err(fail);
    }
    let made = TEMP_FILES_MADE.fetch_add(1, Ordering::Relaxed);
    let temp = dir.join(format!(".remex-{}-{made}.tmp", std::process::id()));
    let permissions = existing.as_ref().map(std::fs::Metadata::permissions);
    let written = fill(&temp, bytes, permissions).and_then(|()| std::fs::rename(&temp, &target));
    match written {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = std::fs::remove_file(&temp);
            match e.kind() == std::io::ErrorKind::PermissionDenied && existing.is_some() {
                true => std::fs::write(&target, bytes).map_err(fail),
                false => Err(fail(e)),
            }
        }
    }
}

fn written_path(full: &Path) -> PathBuf {
    let mut path = full.to_path_buf();
    for _ in 0..MAX_LINKS_FOLLOWED {
        if let Ok(canonical) = std::fs::canonicalize(&path) {
            return canonical;
        }
        let Ok(link) = std::fs::read_link(&path) else {
            return path;
        };
        path = resolved(&path.parent().unwrap_or(Path::new("/")).join(link));
    }
    path
}

fn fill(
    temp: &Path,
    bytes: &[u8],
    permissions: Option<std::fs::Permissions>,
) -> std::io::Result<()> {
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(temp)?;
    file.write_all(bytes)?;
    if let Some(permissions) = permissions {
        file.set_permissions(permissions)?;
    }
    file.sync_all()
}

#[cfg(test)]
pub(crate) fn temp_ctx() -> (tempfile::TempDir, ToolContext) {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ToolContext::new(dir.path());
    (dir, ctx)
}

#[cfg(test)]
pub(crate) fn file_edit(out: crate::agent::tool::ToolOutput) -> crate::agent::tool::FileEdit {
    match out.payload {
        Some(crate::agent::tool::ToolPayload::FileEdit(edit)) => edit,
        other => panic!("expected a file edit payload, got {other:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_resolves_through_its_existing_prefix_and_normalizes_the_missing_rest() {
        let (dir, ctx) = temp_ctx();
        let root = ctx.root().to_path_buf();
        std::fs::create_dir(dir.path().join("real")).unwrap();
        std::os::unix::fs::symlink(root.join("real"), root.join("link")).unwrap();
        let parent = root.parent().unwrap().to_path_buf();
        let cases: Vec<(String, PathBuf)> = vec![
            ("a.txt".into(), root.join("a.txt")),
            ("./sub/./b.txt".into(), root.join("sub/b.txt")),
            ("sub/../c.txt".into(), root.join("c.txt")),
            ("../sibling.txt".into(), parent.join("sibling.txt")),
            ("sub/../../sibling.txt".into(), parent.join("sibling.txt")),
            ("link/not/yet.txt".into(), root.join("real/not/yet.txt")),
            ("link".into(), root.join("real")),
            (root.join("real").display().to_string(), root.join("real")),
            ("/no/such/root/../x".into(), PathBuf::from("/no/such/x")),
        ];
        for (spelled, expected) in cases {
            assert_eq!(resolve(&root, &spelled), expected, "{spelled}");
        }
    }

    #[test]
    fn only_a_leading_tilde_component_names_the_home_directory() {
        let (_dir, ctx) = temp_ctx();
        let root = ctx.root().to_path_buf();
        let home = tempfile::tempdir().unwrap();
        let home = std::fs::canonicalize(home.path()).unwrap();
        let cases: Vec<(&str, Option<&Path>, PathBuf)> = vec![
            ("~", Some(&home), home.clone()),
            ("~/", Some(&home), home.clone()),
            ("~/x", Some(&home), home.join("x")),
            ("~/a/../x", Some(&home), home.join("x")),
            ("~user/x", Some(&home), root.join("~user/x")),
            ("./~/x", Some(&home), root.join("~/x")),
            ("a/~/x", Some(&home), root.join("a/~/x")),
            ("~x", Some(&home), root.join("~x")),
            ("~/x", None, root.join("~/x")),
        ];
        for (spelled, home, expected) in cases {
            assert_eq!(resolve_in(&root, home, Path::new(spelled)), expected, "{spelled}");
        }
    }

    #[test]
    fn a_text_read_through_a_tilde_path_reads_under_home_and_still_refuses_a_secret() {
        let (_dir, ctx) = temp_ctx();
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join("notes.md"), "hello\n").unwrap();
        std::fs::write(home.path().join(".env"), "SECRET=hunter2\n").unwrap();
        let read = |name: &str| {
            let full = resolve_in(ctx.root(), Some(home.path()), Path::new(name));
            read_text(&ctx, &full).map_err(|e| e.to_string())
        };
        assert_eq!(read("~/notes.md").as_deref(), Ok("hello\n"));
        let err = read("~/.env").expect_err("a credential file under home");
        assert!(err.contains("secret/credential") && !err.contains("hunter2"), "{err}");
    }

    #[test]
    fn a_text_read_refuses_what_is_missing_irregular_secret_oversized_or_not_utf8() {
        let (dir, ctx) = temp_ctx();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join(".env"), "SECRET=hunter2\n").unwrap();
        std::fs::write(dir.path().join("blob.bin"), [0xff, 0xfe]).unwrap();
        std::fs::write(dir.path().join("ok.txt"), "fine\n").unwrap();
        let big = std::fs::File::create(dir.path().join("big.txt")).unwrap();
        big.set_len(MAX_FILE_BYTES + 1).unwrap();
        let cases = [
            ("nope.txt", Err("nope.txt: no such file")),
            ("sub", Err("sub is not a regular file")),
            (".env", Err(".env: looks like a secret/credential file")),
            ("gone.pem", Err("gone.pem: no such file")),
            ("big.txt", Err("big.txt is 16 MiB, over the 16 MiB a file read takes")),
            ("blob.bin", Err("blob.bin is not UTF-8 text")),
            ("ok.txt", Ok("fine\n")),
        ];
        for (name, expected) in cases {
            let got = read_text(&ctx, &resolve(ctx.root(), name)).map_err(|e| e.to_string());
            match expected {
                Ok(text) => assert_eq!(got.as_deref(), Ok(text), "{name}"),
                Err(prefix) => {
                    let err = got.expect_err(name);
                    assert!(err.starts_with(prefix), "{name}: {err}");
                    assert!(!err.contains("hunter2"), "{name}: {err}");
                }
            }
        }
    }

    #[test]
    fn a_text_read_refuses_remex_own_config_from_inside_or_outside_the_root() {
        let home = tempfile::tempdir().unwrap();
        let config = home.path().join("remex/config.json");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        let body = r#"{"providers": {"gw": {"base_url": "https://u:hunter2@gw/v1"}}}"#;
        std::fs::write(&config, body).unwrap();
        let cases = [
            (home.path().to_path_buf(), "remex/config.json"),
            (home.path().join("remex"), "../remex/config.json"),
        ];
        for (root, relative) in cases {
            let ctx = ToolContext::new(&root).protecting(&config);
            for name in [config.display().to_string(), relative.to_string()] {
                let got = read_text(&ctx, &resolve(ctx.root(), &name)).map_err(|e| e.to_string());
                let err = got.expect_err(&name);
                assert!(err.contains("secret/credential"), "{name}: {err}");
                assert!(!err.contains("hunter2"), "{name}: {err}");
            }
        }
    }

    #[test]
    fn the_head_of_a_file_is_its_first_bytes_and_nothing_for_a_secret_or_a_directory() {
        let (dir, ctx) = temp_ctx();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("a.txt"), "0123456789").unwrap();
        std::fs::write(dir.path().join("id_rsa"), "KEY").unwrap();
        let head = |name: &str| head(&ctx, &resolve(ctx.root(), name), 4);
        assert_eq!(head("a.txt").as_deref(), Some(&b"0123"[..]));
        assert_eq!(head("id_rsa"), None);
        assert_eq!(head("sub"), None);
        assert_eq!(head("nope"), None);
    }

    #[test]
    fn an_atomic_write_creates_parents_keeps_permissions_follows_links_and_leaves_no_temp_file() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, ctx) = temp_ctx();
        let root = ctx.root().to_path_buf();
        write_atomic(&root, &root.join("new/deep/a.txt"), b"one").unwrap();
        assert_eq!(std::fs::read(dir.path().join("new/deep/a.txt")).unwrap(), b"one");

        let script = root.join("run.sh");
        std::fs::write(&script, "old").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o750)).unwrap();
        std::os::unix::fs::symlink(&script, root.join("alias.sh")).unwrap();
        write_atomic(&root, &root.join("alias.sh"), b"new").unwrap();
        assert_eq!(std::fs::read(&script).unwrap(), b"new");
        assert!(std::fs::symlink_metadata(root.join("alias.sh")).unwrap().is_symlink());
        assert_eq!(std::fs::metadata(&script).unwrap().permissions().mode() & 0o777, 0o750);

        let names: Vec<String> = std::fs::read_dir(&root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(names.iter().all(|name| !name.ends_with(".tmp")), "{names:?}");
    }

    #[test]
    fn an_atomic_write_through_a_dangling_link_creates_its_target_and_keeps_the_link() {
        let (_dir, ctx) = temp_ctx();
        let root = ctx.root().to_path_buf();
        let cases: &[(&str, &str, &str)] = &[
            ("plain", "made.txt", "made.txt"),
            ("into_missing_dir", "new/dir/deep.txt", "new/dir/deep.txt"),
            ("hop", "plain", "made.txt"),
        ];
        for (link, points_to, lands_in) in cases {
            std::os::unix::fs::symlink(points_to, root.join(link)).unwrap();
            write_atomic(&root, &resolve(&root, link), link.as_bytes()).unwrap();
            assert!(std::fs::symlink_metadata(root.join(link)).unwrap().is_symlink(), "{link}");
            assert_eq!(std::fs::read(root.join(lands_in)).unwrap(), link.as_bytes(), "{link}");
        }
    }

    #[test]
    fn an_atomic_write_through_a_link_loop_is_refused_and_leaves_the_links_alone() {
        let (_dir, ctx) = temp_ctx();
        let root = ctx.root().to_path_buf();
        std::os::unix::fs::symlink("b", root.join("a")).unwrap();
        std::os::unix::fs::symlink("a", root.join("b")).unwrap();
        let err = write_atomic(&root, &resolve(&root, "a"), b"x").unwrap_err().to_string();
        assert!(err.to_lowercase().contains("too many levels of symbolic links"), "{err}");
        for link in ["a", "b"] {
            assert!(std::fs::symlink_metadata(root.join(link)).unwrap().is_symlink(), "{link}");
        }
    }

    #[test]
    fn an_atomic_write_refuses_a_read_only_file_or_a_directory_and_leaves_it_alone() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, ctx) = temp_ctx();
        let root = ctx.root().to_path_buf();
        let locked = root.join("locked.txt");
        std::fs::write(&locked, "keep").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o444)).unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        let cases =
            [("locked.txt", "locked.txt is read-only"), ("sub", "sub is not a regular file")];
        for (name, expected) in cases {
            let err = write_atomic(&root, &root.join(name), b"x").unwrap_err().to_string();
            assert_eq!(err, expected);
        }
        assert_eq!(std::fs::read_to_string(&locked).unwrap(), "keep");
    }

    #[test]
    fn an_atomic_write_to_a_name_at_the_length_limit_succeeds() {
        let (_dir, ctx) = temp_ctx();
        let root = ctx.root().to_path_buf();
        let longest = root.join("x".repeat(255));
        std::fs::write(&longest, "old").unwrap();
        write_atomic(&root, &longest, b"new").unwrap();
        assert_eq!(std::fs::read(&longest).unwrap(), b"new");
    }

    #[test]
    fn an_atomic_write_to_a_hard_linked_file_changes_every_name_of_it() {
        let (_dir, ctx) = temp_ctx();
        let root = ctx.root().to_path_buf();
        std::fs::write(root.join("one"), "old").unwrap();
        std::fs::hard_link(root.join("one"), root.join("two")).unwrap();
        write_atomic(&root, &root.join("one"), b"new").unwrap();
        for name in ["one", "two"] {
            assert_eq!(std::fs::read(root.join(name)).unwrap(), b"new", "{name}");
        }
    }

    #[test]
    fn a_writable_file_in_a_read_only_directory_is_written_in_place_and_a_new_one_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let (_dir, ctx) = temp_ctx();
        let root = ctx.root().to_path_buf();
        let locked = root.join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::write(locked.join("a.txt"), "old").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
        let edited = write_atomic(&root, &locked.join("a.txt"), b"new");
        let created = write_atomic(&root, &locked.join("b.txt"), b"new");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        edited.unwrap();
        assert_eq!(std::fs::read(locked.join("a.txt")).unwrap(), b"new");
        let err = created.unwrap_err().to_string();
        assert!(err.starts_with("locked/b.txt: ") && err.contains("ermission denied"), "{err}");
    }

    #[test]
    fn a_named_pipe_or_a_symlink_to_one_is_refused_at_once_instead_of_waiting_for_a_writer() {
        use crate::agent::tools::fifo_fixture::{
            make_pipe_and_link, returns_promptly, LINK_TO_PIPE, PIPE,
        };
        let (dir, ctx) = temp_ctx();
        make_pipe_and_link(dir.path());
        for name in [PIPE, LINK_TO_PIPE] {
            let full = resolve(ctx.root(), name);
            let ctx = ctx.clone();
            let err = returns_promptly(move || read_text(&ctx, &full)).unwrap_err().to_string();
            assert_eq!(err, format!("{PIPE} is not a regular file"), "{name}");
        }
        let full = resolve(ctx.root(), PIPE);
        let root = ctx.root().to_path_buf();
        let err = returns_promptly(move || write_atomic(&root, &full, b"x")).unwrap_err();
        assert_eq!(err.to_string(), format!("{PIPE} is not a regular file"));
    }
}
