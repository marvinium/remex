use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

pub(crate) const SAVED_RESULT_HEAD_BYTES: usize = 4 * 1024;

const DIR_PREFIX: &str = "remex-results-";
const MAX_STEM_CHARS: usize = 64;

static DIR: Mutex<Option<PathBuf>> = Mutex::new(None);
static SAVED: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn cap(tool: &str, call_id: &str, content: &str, cap: usize) -> Option<String> {
    if content.len() <= cap {
        return None;
    }
    let saved = process_dir().and_then(|dir| save_in(&dir, call_id, content));
    if let Err(err) = &saved {
        crate::dbglog!("agent.tool", "result not saved id={call_id}: {err}");
        *DIR.lock().expect("no panic holds this lock") = None;
    }
    Some(capped(tool, content, cap, saved.ok().as_deref()))
}

fn capped(tool: &str, content: &str, cap: usize, saved: Option<&Path>) -> String {
    let total = content.len();
    let (head, rest) = match saved {
        Some(path) => (
            SAVED_RESULT_HEAD_BYTES.min(cap),
            format!(
                "all {total} are saved in {}; search that file, do not read it whole",
                path.display()
            ),
        ),
        None => (cap, "the rest could not be saved; narrow the call to see it".to_string()),
    };
    let end = content.floor_char_boundary(head);
    format!(
        "{}\n[remex: {tool} output truncated to its first {end} of {total} bytes; {rest}]",
        &content[..end]
    )
}

fn process_dir() -> std::io::Result<PathBuf> {
    let mut dir = DIR.lock().expect("no panic holds this lock");
    if let Some(path) = dir.as_ref() {
        return Ok(path.clone());
    }
    let path = owner_only_dir(&std::env::temp_dir())?;
    *dir = Some(path.clone());
    Ok(path)
}

fn owner_only_dir(parent: &Path) -> std::io::Result<PathBuf> {
    let mut builder = tempfile::Builder::new();
    let prefix = format!("{DIR_PREFIX}{}-", std::process::id());
    builder.prefix(&prefix);
    #[cfg(unix)]
    builder.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700));
    Ok(builder.tempdir_in(parent)?.keep())
}

fn save_in(dir: &Path, call_id: &str, content: &str) -> std::io::Result<PathBuf> {
    let n = SAVED.fetch_add(1, Ordering::Relaxed) + 1;
    let path = dir.join(format!("{n}-{}.txt", file_stem(call_id)));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(&path)?.write_all(content.as_bytes())?;
    Ok(path)
}

fn file_stem(call_id: &str) -> String {
    call_id
        .chars()
        .take(MAX_STEM_CHARS)
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_oversized_result_keeps_its_head_on_a_char_boundary_and_names_the_file_or_says_it_was_not_saved(
    ) {
        let file = Path::new("/tmp/remex-results-1-x/1-call_1.txt");
        let cases: &[(&str, usize, Option<&Path>, &str)] = &[
            ("abcdef", 4, Some(file), "abcd\n[remex: shell output truncated to its first 4 of 6 bytes; all 6 are saved in /tmp/remex-results-1-x/1-call_1.txt; search that file, do not read it whole]"),
            ("aé", 2, Some(file), "a\n[remex: shell output truncated to its first 1 of 3 bytes; all 3 are saved in /tmp/remex-results-1-x/1-call_1.txt; search that file, do not read it whole]"),
            ("abcdef", 4, None, "abcd\n[remex: shell output truncated to its first 4 of 6 bytes; the rest could not be saved; narrow the call to see it]"),
            ("aé", 2, None, "a\n[remex: shell output truncated to its first 1 of 3 bytes; the rest could not be saved; narrow the call to see it]"),
        ];
        for (content, cap, saved, expected) in cases {
            assert_eq!(capped("shell", content, *cap, *saved), *expected, "{content:?} at {cap}");
        }
    }

    #[test]
    fn a_result_within_its_cap_is_left_alone() {
        assert_eq!(cap("shell", "call_1", "short", 5), None);
    }

    #[test]
    fn the_saved_head_never_exceeds_the_tools_cap() {
        let content = "x".repeat(SAVED_RESULT_HEAD_BYTES * 2);
        let small = capped("shell", &content, 10, Some(Path::new("/f")));
        assert!(small.starts_with(&format!("{}\n[remex:", "x".repeat(10))), "{small}");
        let large = capped("shell", &content, SAVED_RESULT_HEAD_BYTES + 10, Some(Path::new("/f")));
        let kept = format!("first {SAVED_RESULT_HEAD_BYTES} of");
        assert!(large.contains(&kept), "{}", &large[large.len() - 200..]);
    }

    #[test]
    fn a_call_id_becomes_a_file_stem_of_safe_characters_only() {
        let long = "a".repeat(MAX_STEM_CHARS + 5);
        let cases = [
            ("call_1", "call_1".to_string()),
            ("fc-9Ab", "fc-9Ab".to_string()),
            ("../../etc/passwd", "______etc_passwd".to_string()),
            ("a b:c/é", "a_b_c__".to_string()),
            ("", String::new()),
            (long.as_str(), "a".repeat(MAX_STEM_CHARS)),
        ];
        for (id, stem) in cases {
            assert_eq!(file_stem(id), stem, "{id:?}");
        }
    }

    #[test]
    fn two_saves_of_one_call_id_land_in_two_files_that_each_hold_the_whole_text() {
        let dir = tempfile::tempdir().unwrap();
        let first = save_in(dir.path(), "call/1", "first body").unwrap();
        let second = save_in(dir.path(), "call/1", "second body").unwrap();
        assert_ne!(first, second);
        assert_eq!(first.parent(), Some(dir.path()));
        assert_eq!(std::fs::read_to_string(&first).unwrap(), "first body");
        assert_eq!(std::fs::read_to_string(&second).unwrap(), "second body");
    }

    #[test]
    fn a_save_into_a_missing_directory_fails_instead_of_creating_it() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("gone");
        assert!(save_in(&missing, "call_1", "body").is_err());
        assert!(!missing.exists());
    }

    #[cfg(unix)]
    #[test]
    fn the_results_directory_and_each_saved_file_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let parent = tempfile::tempdir().unwrap();
        let dir = owner_only_dir(parent.path()).unwrap();
        let name = dir.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with(&format!("{DIR_PREFIX}{}-", std::process::id())), "{name}");
        let file = save_in(&dir, "call_1", "body").unwrap();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&file), 0o600);
    }
}
