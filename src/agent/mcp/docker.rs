use std::path::{Path, PathBuf};
use std::time::Duration;

const RM_TIMEOUT: Duration = Duration::from_secs(15);

const ID_LEN: std::ops::RangeInclusive<usize> = 12..=64;

pub(crate) fn wants_cidfile(command: &str, args: &[String]) -> bool {
    if Path::new(command).file_stem().and_then(|s| s.to_str()) != Some("docker") {
        return false;
    }
    if args.iter().any(|a| a == "--cidfile" || a.starts_with("--cidfile=")) {
        return false;
    }
    run_position(args).is_some()
}

fn run_position(args: &[String]) -> Option<usize> {
    let at = args.iter().position(|a| a == "run")?;
    if at > 0 && args[at - 1] == "compose" {
        return None;
    }
    Some(at)
}

pub(crate) fn inject(args: &[String], cidfile: &Path) -> Vec<String> {
    let mut out = args.to_vec();
    let at = run_position(args).map(|at| at + 1).unwrap_or(out.len());
    out.splice(at..at, ["--cidfile".to_string(), cidfile.to_string_lossy().into_owned()]);
    out
}

pub(crate) fn fresh_cidfile_path() -> PathBuf {
    std::env::temp_dir().join(format!("remex-mcp-{}.cid", crate::agent::session::random_hex::<8>()))
}

pub(crate) async fn remove_container(cidfile: &Path) {
    let Ok(raw) = std::fs::read_to_string(cidfile) else {
        return;
    };
    let _ = std::fs::remove_file(cidfile);
    let Some(id) = container_id(&raw) else {
        crate::dbglog!("mcp", "cidfile {} holds no container id", cidfile.display());
        return;
    };
    let mut command = tokio::process::Command::new("docker");
    command.args(["rm", "-f", &id]);
    command.stdin(std::process::Stdio::null());
    command.stdout(std::process::Stdio::null());
    command.stderr(std::process::Stdio::null());
    match command.spawn() {
        Ok(mut child) => {
            if tokio::time::timeout(RM_TIMEOUT, child.wait()).await.is_err() {
                let _ = child.start_kill();
            }
        }
        Err(err) => crate::dbglog!("mcp", "docker rm -f {id} could not be started: {err}"),
    }
}

fn container_id(raw: &str) -> Option<String> {
    let id = raw.trim();
    (ID_LEN.contains(&id.len()) && id.chars().all(|c| c.is_ascii_hexdigit()))
        .then(|| id.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| w.to_string()).collect()
    }

    #[test]
    fn injection_applies_only_to_a_plain_docker_run() {
        let cases: [(&str, &[&str], bool); 8] = [
            ("docker", &["run", "-i", "img"], true),
            ("/usr/local/bin/docker", &["run", "img"], true),
            ("docker", &["run", "--cidfile", "/tmp/mine.cid", "img"], false),
            ("docker", &["run", "--cidfile=/tmp/mine.cid", "img"], false),
            ("docker", &["compose", "run", "svc"], false),
            ("docker", &["ps"], false),
            ("podman", &["run", "img"], false),
            ("npx", &["-y", "run"], false),
        ];
        for (command, args, expected) in cases {
            assert_eq!(wants_cidfile(command, &argv(args)), expected, "{command} {args:?}");
        }
    }

    #[test]
    fn the_cidfile_follows_run_as_docker_rejects_it_earlier_and_the_container_gets_it_later() {
        let args = argv(&["--log-level", "warn", "run", "-i", "--rm", "img", "serve"]);
        let out = inject(&args, Path::new("/tmp/a.cid"));
        assert_eq!(
            out,
            argv(&[
                "--log-level",
                "warn",
                "run",
                "--cidfile",
                "/tmp/a.cid",
                "-i",
                "--rm",
                "img",
                "serve",
            ])
        );
    }

    #[test]
    fn a_fresh_path_is_in_tmp_and_never_repeats() {
        let first = fresh_cidfile_path();
        let second = fresh_cidfile_path();
        assert_ne!(first, second);
        assert_eq!(first.parent(), Some(std::env::temp_dir().as_path()));
        let name = first.file_name().and_then(|n| n.to_str()).expect("a name");
        assert!(name.starts_with("remex-mcp-"), "{name}");
        assert!(name.ends_with(".cid"), "{name}");
        assert_eq!(name.len(), "remex-mcp-".len() + 16 + ".cid".len(), "{name}");
        assert!(!first.exists());
    }

    #[test]
    fn only_a_hex_container_id_is_accepted() {
        let full = "a".repeat(64);
        let too_long = "a".repeat(65);
        let cases: [(&str, Option<&str>); 8] = [
            ("0123456789ab", Some("0123456789ab")),
            ("0123456789ab\n", Some("0123456789ab")),
            (&full, Some(&full)),
            ("", None),
            ("0123456789a", None),
            (&too_long, None),
            ("0123456789ab; rm -rf /", None),
            ("Error: no such container", None),
        ];
        for (raw, expected) in cases {
            assert_eq!(container_id(raw).as_deref(), expected, "raw {raw:?}");
        }
    }

    #[tokio::test]
    async fn a_non_hex_cidfile_is_removed_and_never_reaches_docker() {
        let dir = tempfile::tempdir().expect("a tempdir");
        let cidfile = dir.path().join("a.cid");
        std::fs::write(&cidfile, "Error: no such container").expect("write it");
        remove_container(&cidfile).await;
        assert!(!cidfile.exists(), "the unusable cidfile is removed too");
    }

    #[tokio::test]
    async fn a_missing_cidfile_is_a_no_op() {
        let dir = tempfile::tempdir().expect("a tempdir");
        remove_container(&dir.path().join("never-written.cid")).await;
    }
}
