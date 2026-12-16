use std::ffi::OsString;
use std::path::{Path, PathBuf};

pub(crate) fn data_root() -> Option<PathBuf> {
    data_root_from(std::env::var_os("XDG_DATA_HOME"), crate::agent::config::home_dir())
}

fn data_root_from(xdg_data_home: Option<OsString>, home: Option<PathBuf>) -> Option<PathBuf> {
    use crate::agent::config::absolute_dir;
    absolute_dir(xdg_data_home)
        .map(|xdg| xdg.join("remex"))
        .or_else(|| absolute_dir(home).map(|home| home.join(".local/share/remex")))
}

pub(crate) fn project_hash(path: &Path) -> String {
    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let hash = crate::agent::fnv::fnv1a(canonical.to_string_lossy().as_bytes());
    format!("{hash:016x}")
}

static SESSION_IDS_MADE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

const SESSION_ID_JOIN: char = '_';

pub(crate) fn new_session_id() -> String {
    let made = SESSION_IDS_MADE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    session_id(secs, std::process::id(), made)
}

fn session_id(secs: u64, pid: u32, made: u64) -> String {
    let first = format!("{secs}{SESSION_ID_JOIN}{pid}");
    match made {
        0 => first,
        n => format!("{first}{SESSION_ID_JOIN}{n}"),
    }
}

pub(crate) fn random_hex<const N: usize>() -> String {
    use ring::rand::{SecureRandom, SystemRandom};
    let mut buf = [0u8; N];
    SystemRandom::new().fill(&mut buf).expect("system random number generator failed");
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_id_keeps_its_literal_shape() {
        let cases = [
            ((1764577000, 12345, 0), "1764577000_12345"),
            ((1764577000, 12345, 2), "1764577000_12345_2"),
        ];
        for ((secs, pid, made), want) in cases {
            assert_eq!(session_id(secs, pid, made), want);
        }
    }

    #[test]
    fn a_session_id_is_the_unix_second_then_the_process_id_then_a_count_after_the_first() {
        let pid = std::process::id().to_string();
        for id in (0..3).map(|_| new_session_id()) {
            assert!(!id.contains('-'), "{id}");
            let parts: Vec<&str> = id.split('_').collect();
            assert!(parts[0].parse::<u64>().is_ok_and(|secs| secs > 1_700_000_000), "{id}");
            assert_eq!(parts[1], pid, "{id}");
            assert!(parts.len() == 2 || parts[2].parse::<u64>().is_ok_and(|n| n > 0), "{id}");
            assert!(parts.len() <= 3, "{id}");
        }
    }

    #[test]
    fn session_ids_from_one_process_are_unique_and_only_letters_digits_and_underscores() {
        let ids: Vec<String> = (0..1000).map(|_| new_session_id()).collect();
        let unique: std::collections::HashSet<&String> = ids.iter().collect();
        assert_eq!(unique.len(), ids.len());
        for id in &ids {
            let safe = |c: char| c.is_ascii_alphanumeric() || c == '_';
            assert!(!id.is_empty() && id.chars().all(safe), "{id}");
        }
    }

    #[test]
    fn project_hash_is_stable_and_path_specific() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        assert_eq!(project_hash(&a), project_hash(&a));
        assert_ne!(project_hash(&a), project_hash(&b));
    }

    #[test]
    fn project_hash_keeps_its_on_disk_value() {
        assert_eq!(project_hash(Path::new("/nonexistent/remex/project")), "29e108200fb3cadd");
    }

    #[test]
    fn the_data_root_is_an_absolute_xdg_data_home_then_an_absolute_home_and_never_relative() {
        let home = Some("/home/u/.local/share/remex");
        let cases: [(Option<&str>, Option<&str>, Option<&str>); 10] = [
            (Some("/xdg"), Some("/home/u"), Some("/xdg/remex")),
            (None, Some("/home/u"), home),
            (Some(""), Some("/home/u"), home),
            (Some("rel"), Some("/home/u"), home),
            (None, None, None),
            (None, Some(""), None),
            (Some(""), Some(""), None),
            (Some(""), None, None),
            (Some("rel/xdg"), Some("."), None),
            (None, Some("relative/home"), None),
        ];
        for (xdg, home, expected) in cases {
            assert_eq!(
                data_root_from(xdg.map(OsString::from), home.map(PathBuf::from)),
                expected.map(PathBuf::from),
                "xdg={xdg:?} home={home:?}"
            );
        }
    }
}
