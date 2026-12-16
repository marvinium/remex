use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use ring::digest::{digest, SHA256};

pub(super) const TOKEN_ENV: &str = "OSC7577_TOKEN";

const SEQUENCE_LIMIT: usize = 2048;

const TOKEN_LENGTHS: std::ops::RangeInclusive<usize> = 22..=64;

const BARE_COMMAND: &str = "remex";

const RESUME_FLAG: &str = "--resume";

const MAC_KEY: &str = ":mac=";

pub(super) struct Token(String);

impl Token {
    fn parse(value: &str) -> Option<Self> {
        let allowed = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
        let valid = TOKEN_LENGTHS.contains(&value.len()) && value.chars().all(allowed);
        valid.then(|| Self(value.to_string()))
    }
}

pub(super) fn take_token() -> Option<Token> {
    let value = std::env::var_os(TOKEN_ENV);
    std::env::remove_var(TOKEN_ENV);
    value?.to_str().and_then(Token::parse)
}

pub(super) struct Reporter {
    token: Token,
    command: String,
    cwd: String,
}

impl Reporter {
    pub(super) fn new(token: Token, command: String, cwd: &Path) -> Option<Self> {
        Some(Self { token, command, cwd: cwd.to_str()?.to_string() })
    }

    pub(super) fn resume(&self, id: &str) -> Option<String> {
        resume_report(&self.token, std::process::id(), unix_now(), &self.command, id, &self.cwd)
    }

    pub(super) fn clear(&self) -> Option<String> {
        clear_report(&self.token, std::process::id(), unix_now())
    }
}

pub(super) struct Resumable {
    reporter: Option<Reporter>,
    session: Option<(String, PathBuf)>,
    reported: bool,
}

impl Resumable {
    pub(super) fn new(reporter: Option<Reporter>, session: Option<(String, PathBuf)>) -> Self {
        Self { reporter, session, reported: false }
    }

    pub(super) fn report_once_saved(&mut self) -> Option<String> {
        if self.reported {
            return None;
        }
        let reporter = self.reporter.as_ref()?;
        let (id, _) = self.saved()?;
        let report = reporter.resume(id)?;
        self.reported = true;
        Some(report)
    }

    pub(super) fn clear(&self) -> Option<String> {
        self.reporter.as_ref().filter(|_| self.reported)?.clear()
    }

    pub(super) fn resume_line(&self) -> Option<String> {
        self.saved().map(|(id, _)| format!("resume: {BARE_COMMAND} {RESUME_FLAG} {id}"))
    }

    fn saved(&self) -> Option<&(String, PathBuf)> {
        let saved = |path: &Path| std::fs::metadata(path).is_ok_and(|file| file.len() > 0);
        self.session.as_ref().filter(|(_, path)| saved(path))
    }
}

pub(super) fn command_name(
    invoked: Option<&OsStr>,
    current_exe: impl FnOnce() -> Option<PathBuf>,
) -> Option<String> {
    let invoked = invoked?.to_str()?;
    if !invoked.contains('/') {
        return Some(BARE_COMMAND.to_string());
    }
    let exe = current_exe()?;
    exe.is_absolute().then(|| exe.to_str().map(str::to_string)).flatten()
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

fn resume_report(
    token: &Token,
    pid: u32,
    time: u64,
    command: &str,
    id: &str,
    cwd: &str,
) -> Option<String> {
    let texts = [command, RESUME_FLAG, id, cwd];
    if texts.iter().any(|text| text.is_empty() || text.chars().any(char::is_control)) {
        return None;
    }
    if !Path::new(cwd).is_absolute() {
        return None;
    }
    let argv: Vec<String> = [command, RESUME_FLAG, id].iter().map(|a| STANDARD.encode(a)).collect();
    let cwd = STANDARD.encode(cwd);
    sealed(&format!("pid={pid}:time={time}:argv={}:cwd={cwd}", argv.join(",")), token)
}

fn clear_report(token: &Token, pid: u32, time: u64) -> Option<String> {
    sealed(&format!("pid={pid}:time={time}:clear=1"), token)
}

fn sealed(body: &str, token: &Token) -> Option<String> {
    let sequence = format!("\x1b]7577;{body}{MAC_KEY}{}\x1b\\", mac(body, token));
    (sequence.len() <= SEQUENCE_LIMIT).then_some(sequence)
}

fn mac(body: &str, token: &Token) -> String {
    let hashed = digest(&SHA256, format!("{body}:{}", token.0).as_bytes());
    hashed.as_ref().iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPEC_TOKEN: &str = "dummy-token-replace-me";

    fn token() -> Token {
        Token::parse(SPEC_TOKEN).expect("the spec's token is valid")
    }

    #[test]
    fn the_spec_example_clear_report_carries_its_sha256_digest() {
        assert_eq!(
            clear_report(&token(), 74877, 1795543200).as_deref(),
            Some(
                "\x1b]7577;pid=74877:time=1795543200:clear=1\
                 :mac=c30603369f98fef581a4098be889175b0c74f0641e49f8b25f4326cb38f97c93\x1b\\"
            )
        );
    }

    #[test]
    fn a_resume_report_names_remex_resume_and_the_id_then_the_project_in_base64() {
        let report =
            resume_report(&token(), 42, 1795543200, "remex", "1795543200-74877", "/work/project");
        assert_eq!(
            report.as_deref(),
            Some(
                "\x1b]7577;pid=42:time=1795543200:argv=cmVtZXg=,LS1yZXN1bWU=,MTc5NTU0MzIwMC03NDg3Nw==\
                 :cwd=L3dvcmsvcHJvamVjdA==\
                 :mac=a64451423c525cfa64f3fd22e2986c3ee1fd30171ef1daa99e9d479d7136dc4c\x1b\\"
            )
        );
    }

    #[test]
    fn a_report_that_breaks_the_encoding_rules_is_not_sent() {
        let cases = [
            ("remex", "s1", "relative/dir"),
            ("", "s1", "/work"),
            ("remex", "s1", "/work/\x1b[31m"),
            ("/bin/re\nmex", "s1", "/work"),
        ];
        for (command, id, cwd) in cases {
            let report = resume_report(&token(), 1, 2, command, id, cwd);
            assert_eq!(report, None, "{command:?} {id:?} {cwd:?}");
        }
    }

    #[test]
    fn a_report_longer_than_2048_bytes_is_not_sent() {
        let framing = "\x1b]7577;".len() + MAC_KEY.len() + 64 + "\x1b\\".len();
        let body = |len: usize| "p".repeat(len - framing);
        assert_eq!(sealed(&body(2048), &token()).map(|report| report.len()), Some(2048));
        assert_eq!(sealed(&body(2049), &token()), None);
        let deep = format!("/{}", "d".repeat(2048));
        assert_eq!(resume_report(&token(), 1, 2, "remex", "s1", &deep), None);
    }

    #[test]
    fn a_token_is_22_to_64_letters_digits_underscores_or_dashes() {
        let cases = [
            ("a".repeat(21), false),
            ("a".repeat(22), true),
            ("a".repeat(64), true),
            ("a".repeat(65), false),
            (SPEC_TOKEN.to_string(), true),
            ("Az09_-".repeat(4), true),
            (format!("{SPEC_TOKEN}+"), false),
            (format!("{SPEC_TOKEN}:"), false),
            (format!("{SPEC_TOKEN} "), false),
            (format!("{SPEC_TOKEN}\u{e9}"), false),
        ];
        for (value, valid) in cases {
            assert_eq!(Token::parse(&value).is_some(), valid, "{value:?}");
        }
    }

    #[test]
    fn the_command_is_bare_remex_unless_invoked_by_a_path_then_the_absolute_executable() {
        let exe = || Some(PathBuf::from("/opt/remex/bin/remex"));
        let cases: [(Option<&str>, Option<&str>); 5] = [
            (Some("remex"), Some("remex")),
            (Some("my-remex"), Some("remex")),
            (Some("./remex"), Some("/opt/remex/bin/remex")),
            (Some("/usr/local/bin/remex"), Some("/opt/remex/bin/remex")),
            (None, None),
        ];
        for (invoked, want) in cases {
            assert_eq!(command_name(invoked.map(OsStr::new), exe).as_deref(), want, "{invoked:?}");
        }
        assert_eq!(command_name(Some(OsStr::new("./remex")), || None), None);
        assert_eq!(command_name(Some(OsStr::new("./remex")), || Some("rel/remex".into())), None);
    }

    #[test]
    fn the_resume_record_is_reported_once_the_session_file_has_content_and_cleared_only_after() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s1.jsonl");
        std::fs::write(&path, "").unwrap();
        let reporter = Reporter::new(token(), "remex".into(), dir.path());
        let mut resumable = Resumable::new(reporter, Some(("s1".into(), path.clone())));
        assert_eq!(resumable.report_once_saved(), None, "an empty file is nothing to resume");
        assert_eq!(resumable.clear(), None, "nothing reported, nothing to clear");
        assert_eq!(resumable.resume_line(), None);
        std::fs::write(&path, "{}\n").unwrap();
        let report = resumable.report_once_saved().expect("a report once saved");
        assert!(report.starts_with("\x1b]7577;pid="), "{report:?}");
        assert_eq!(resumable.report_once_saved(), None, "reported once");
        assert!(resumable.clear().is_some_and(|clear| clear.contains(":clear=1:mac=")));
        assert_eq!(resumable.resume_line().as_deref(), Some("resume: remex --resume s1"));
        let silent = Resumable::new(None, Some(("s1".into(), path)));
        assert_eq!(silent.resume_line().as_deref(), Some("resume: remex --resume s1"));
    }

    #[test]
    fn taking_the_token_removes_it_so_no_child_inherits_it() {
        std::env::set_var(TOKEN_ENV, SPEC_TOKEN);
        assert!(take_token().is_some());
        assert_eq!(std::env::var_os(TOKEN_ENV), None);
        let child = std::process::Command::new("sh")
            .args(["-c", &format!("printf %s \"${TOKEN_ENV}\"")])
            .output()
            .expect("run sh");
        assert_eq!(child.stdout, b"", "a child sees no token");
        std::env::set_var(TOKEN_ENV, "short");
        assert!(take_token().is_none(), "an invalid token is not used");
        assert_eq!(std::env::var_os(TOKEN_ENV), None, "and still removed");
    }
}
