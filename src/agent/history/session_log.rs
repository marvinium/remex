use std::fs::OpenOptions;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::container::{splice_failures, Change, Failure, Halt, History};
use super::message::Message;
use super::usage::SessionUsage;
use crate::agent::session::{data_root, new_session_id, project_hash};

const SESSION_FORMAT_VERSION: u32 = 1;

const SESSION_FILE_EXTENSION: &str = "jsonl";

#[cfg(unix)]
const OWNER_ONLY_FILE: u32 = 0o600;

#[cfg(unix)]
const OWNER_ONLY_DIR: u32 = 0o700;

fn owner_only_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, OWNER_ONLY_DIR);
    builder.create(dir)
}

fn owner_only_new_file(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, OWNER_ONLY_FILE);
    options.open(path)
}

pub struct Sessions {
    dir: PathBuf,
    cwd: String,
}

impl Sessions {
    pub fn new(root: &Path, project: &Path) -> Self {
        Self {
            dir: root.join("sessions").join(project_hash(project)),
            cwd: project.to_string_lossy().into_owned(),
        }
    }

    pub fn for_project(project: &Path) -> Option<Self> {
        data_root().map(|root| Self::new(&root, project))
    }

    pub fn session_file(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.{SESSION_FILE_EXTENSION}"))
    }

    pub fn create(&self, provider: &str) -> std::io::Result<SessionLog> {
        owner_only_dir(&self.dir)?;
        let id = self.claim(new_session_id)?;
        Ok(SessionLog {
            path: self.session_file(&id),
            id,
            provider: provider.to_string(),
            cwd: self.cwd.clone(),
            created: crate::agent::wall_clock::now_iso8601(),
            started: false,
            usage: SessionUsage::default(),
            clock: crate::agent::wall_clock::now_iso8601,
        })
    }

    fn claim(&self, mut next_id: impl FnMut() -> String) -> std::io::Result<String> {
        loop {
            let id = next_id();
            match owner_only_new_file(&self.session_file(&id)) {
                Ok(_) => return Ok(id),
                Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            }
        }
    }
}

pub struct SessionLog {
    id: String,
    path: PathBuf,
    provider: String,
    cwd: String,
    created: String,
    started: bool,
    usage: SessionUsage,
    clock: fn() -> String,
}

#[derive(Serialize)]
struct Stamped<'a> {
    #[serde(flatten)]
    record: Record<'a>,
    time: &'a str,
}

#[derive(Serialize)]
#[serde(tag = "t", rename_all = "snake_case")]
enum Record<'a> {
    Header {
        v: u32,
        id: &'a str,
        provider: &'a str,
        model: &'a str,
        cwd: &'a str,
        created: &'a str,
    },
    Message(&'a Message),
    Spliced {
        from: usize,
        to: usize,
        with: Vec<&'a Message>,
    },
    Edited {
        at: usize,
        with: &'a Message,
    },
    Halted {
        halt: Option<Halt>,
    },
    Failed {
        error: &'a str,
    },
    Usage(&'a SessionUsage),
}

impl<'a> Record<'a> {
    fn of(change: &'a Change) -> Self {
        match change {
            Change::Pushed(message) => Self::Message(message),
            Change::Spliced { from, to, with } => {
                Self::Spliced { from: *from, to: *to, with: with.iter().map(Arc::as_ref).collect() }
            }
            Change::Edited { at, with } => Self::Edited { at: *at, with },
            Change::Halted(halt) => Self::Halted { halt: *halt },
            Change::Failed(error) => Self::Failed { error },
        }
    }
}

impl SessionLog {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn usage(&self) -> SessionUsage {
        self.usage
    }

    pub(crate) fn save(
        &mut self,
        model: &str,
        changes: &[Change],
        usage: &SessionUsage,
    ) -> std::io::Result<()> {
        let mut records: Vec<Record> = changes.iter().map(Record::of).collect();
        if *usage != self.usage {
            records.push(Record::Usage(usage));
        }
        if records.is_empty() {
            return Ok(());
        }
        let header = Record::Header {
            v: SESSION_FORMAT_VERSION,
            id: &self.id,
            provider: &self.provider,
            model,
            cwd: &self.cwd,
            created: &self.created,
        };
        let time = (self.clock)();
        let mut lines = Vec::new();
        if !self.started {
            serde_json::to_writer(&mut lines, &header)?;
            lines.push(b'\n');
        }
        for record in records {
            serde_json::to_writer(&mut lines, &Stamped { record, time: &time })?;
            lines.push(b'\n');
        }
        OpenOptions::new().append(true).open(&self.path)?.write_all(&lines)?;
        self.started = true;
        self.usage = *usage;
        Ok(())
    }
}

impl Drop for SessionLog {
    fn drop(&mut self) {
        if std::fs::metadata(&self.path).is_ok_and(|file| file.len() == 0) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

pub struct Reopened {
    pub log: SessionLog,
    pub provider: Option<String>,
    pub model: String,
    pub history: History,
}

impl Sessions {
    pub fn reopen(&self, id: &str) -> Result<Reopened, String> {
        let path = self.session_file(id);
        let named = |why: String| format!("{}: {why}", path.display());
        let bytes = std::fs::read(&path).map_err(|err| named(err.to_string()))?;
        let saved = load(&bytes).map_err(named)?;
        if saved.complete < bytes.len() {
            let file = OpenOptions::new().write(true).open(&path);
            file.and_then(|file| file.set_len(saved.complete as u64))
                .map_err(|err| named(err.to_string()))?;
        }
        let log = SessionLog {
            id: id.to_string(),
            path,
            provider: saved.provider.clone().unwrap_or_default(),
            cwd: self.cwd.clone(),
            created: saved.created,
            started: true,
            usage: saved.usage,
            clock: crate::agent::wall_clock::now_iso8601,
        };
        let history = History::restored(saved.messages, saved.halted, saved.failures);
        Ok(Reopened { log, provider: saved.provider, model: saved.model, history })
    }
}

#[derive(Debug, PartialEq)]
pub(crate) struct Saved {
    pub(crate) provider: Option<String>,
    pub(crate) model: String,
    created: String,
    pub(crate) messages: Vec<Arc<Message>>,
    pub(crate) halted: Option<Halt>,
    pub(crate) failures: Vec<Failure>,
    pub(crate) usage: SessionUsage,
    complete: usize,
}

#[derive(Deserialize)]
struct Header {
    v: u32,
    #[serde(default)]
    provider: Option<String>,
    model: String,
    created: String,
}

pub(crate) fn load(bytes: &[u8]) -> Result<Saved, String> {
    let complete = bytes.iter().rposition(|byte| *byte == b'\n').map_or(0, |at| at + 1);
    let text = std::str::from_utf8(&bytes[..complete]).map_err(|err| err.to_string())?;
    let mut lines = text.lines().enumerate().map(|(at, line)| (at + 1, line));
    let (_, first) = lines.next().ok_or("holds no saved session")?;
    let header = header(first).map_err(|why| format!("line 1: {why}"))?;
    if header.v != SESSION_FORMAT_VERSION {
        return Err(format!(
            "saved in session format {}; this Remex reads format {SESSION_FORMAT_VERSION}",
            header.v
        ));
    }
    let mut saved = Saved {
        provider: header.provider,
        model: header.model,
        created: header.created,
        messages: Vec::new(),
        halted: None,
        failures: Vec::new(),
        usage: SessionUsage::default(),
        complete,
    };
    for (number, line) in lines {
        apply(&mut saved, line).map_err(|why| format!("line {number}: {why}"))?;
    }
    Ok(saved)
}

fn header(line: &str) -> Result<Header, String> {
    let record: Value = serde_json::from_str(line).map_err(|err| err.to_string())?;
    if record.get(KIND) != Some(&Value::from(HEADER)) {
        return Err("the first record is not a header".to_string());
    }
    serde_json::from_value(record).map_err(|err| err.to_string())
}

const KIND: &str = "t";

const HEADER: &str = "header";

fn apply(saved: &mut Saved, line: &str) -> Result<(), String> {
    let mut record: Value = serde_json::from_str(line).map_err(|err| err.to_string())?;
    let kind = record.get(KIND).and_then(Value::as_str).unwrap_or_default().to_string();
    let messages = &mut saved.messages;
    match kind.as_str() {
        "message" => messages.push(message(record)?),
        "spliced" => {
            let (from, to) = (index(&record, "from")?, index(&record, "to")?);
            if from > to || to > messages.len() {
                return Err(format!("splices {from}..{to} of {} messages", messages.len()));
            }
            let with: Vec<Message> = parsed(record["with"].take())?;
            splice_failures(&mut saved.failures, from, to, with.len());
            messages.splice(from..to, with.into_iter().map(Arc::new));
        }
        "edited" => {
            let at = index(&record, "at")?;
            let len = messages.len();
            let held = messages.get_mut(at).ok_or(format!("edits {at} of {len} messages"))?;
            *held = message(record["with"].take())?;
        }
        "halted" => saved.halted = parsed(record["halt"].take())?,
        "failed" => {
            let error = parsed(record["error"].take())?;
            saved.failures.push(Failure { at: messages.len(), error });
        }
        "usage" => saved.usage = parsed(record)?,
        HEADER => return Err("a second header".to_string()),
        other => return Err(format!("an unknown record kind \"{other}\"")),
    }
    Ok(())
}

fn index(record: &Value, key: &str) -> Result<usize, String> {
    let index = record.get(key).and_then(Value::as_u64).ok_or(format!("no index {key}"))?;
    usize::try_from(index).map_err(|err| err.to_string())
}

fn message(value: Value) -> Result<Arc<Message>, String> {
    parsed(value).map(Arc::new)
}

fn parsed<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, String> {
    serde_json::from_value(value).map_err(|err| err.to_string())
}

#[cfg(test)]
mod tests {
    use serde_json::{json, Value};

    use super::*;
    use crate::agent::history::{Reply, Usage, UserPart};
    use crate::agent::image::ImageData;
    use crate::agent::session::project_hash;

    struct Fixture {
        root: tempfile::TempDir,
        project: tempfile::TempDir,
        sessions: Sessions,
    }

    fn fixture() -> Fixture {
        let root = tempfile::tempdir().expect("a temp dir");
        let project = tempfile::tempdir().expect("a temp dir");
        let sessions = Sessions::new(root.path(), project.path());
        Fixture { root, project, sessions }
    }

    fn records(log: &SessionLog) -> Vec<Value> {
        let text = std::fs::read_to_string(log.path()).expect("the session file");
        text.lines().map(|line| serde_json::from_str(line).expect("JSON")).collect()
    }

    fn usage() -> SessionUsage {
        let mut usage = SessionUsage::default();
        usage.record(&Usage { input_tokens: Some(10), output_tokens: Some(2), ..Usage::default() });
        usage
    }

    fn screenshot() -> ImageData {
        ImageData {
            media_type: crate::agent::image::ImageMediaType::Png,
            data: "iVBORw0K".into(),
            width: 8,
            height: 4,
            bytes: 6,
            name: "shot.png".into(),
        }
    }

    #[test]
    fn a_session_is_one_jsonl_file_named_by_its_id_under_the_project_hash() {
        let fx = fixture();
        let log = fx.sessions.create("p1").expect("a new session");
        let dir = fx.root.path().join("sessions").join(project_hash(fx.project.path()));
        assert_eq!(log.path(), dir.join(format!("{}.jsonl", log.id())));
        assert_eq!(fx.sessions.session_file(log.id()), log.path());
        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, [format!("{}.jsonl", log.id())]);
    }

    #[cfg(unix)]
    #[test]
    fn a_session_file_and_the_directories_made_for_it_are_readable_by_their_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let fx = fixture();
        let log = fx.sessions.create("p1").unwrap();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(log.path()), 0o600);
        assert_eq!(mode(&fx.sessions.dir), 0o700);
        assert_eq!(mode(&fx.root.path().join("sessions")), 0o700);
    }

    #[test]
    fn a_new_session_never_takes_an_id_whose_file_is_already_there() {
        let fx = fixture();
        std::fs::create_dir_all(&fx.sessions.dir).unwrap();
        std::fs::write(fx.sessions.session_file("taken"), "kept").unwrap();
        let mut ids = ["taken", "free"].into_iter().map(String::from);
        assert_eq!(fx.sessions.claim(|| ids.next().unwrap()).unwrap(), "free");
        assert_eq!(std::fs::read_to_string(fx.sessions.session_file("taken")).unwrap(), "kept");
    }

    #[test]
    fn a_session_that_recorded_nothing_leaves_no_file_once_dropped() {
        let fx = fixture();
        let log = fx.sessions.create("p1").unwrap();
        let path = log.path().to_path_buf();
        assert!(path.exists(), "the claimed name is held while the session runs");
        drop(log);
        assert!(!path.exists(), "{} is left behind", path.display());
    }

    #[test]
    fn a_session_that_recorded_something_keeps_its_file_once_dropped() {
        let fx = fixture();
        let mut log = fx.sessions.create("p1").unwrap();
        log.save("m", &[Change::Pushed(Arc::new(Message::user("hi")))], &usage()).unwrap();
        let path = log.path().to_path_buf();
        drop(log);
        let lines = std::fs::read_to_string(&path).unwrap().lines().count();
        assert_eq!(lines, 3, "header, message, usage");
    }

    #[test]
    fn the_header_comes_first_and_names_the_format_session_provider_model_and_project() {
        let fx = fixture();
        let mut log = fx.sessions.create("p1").unwrap();
        log.save("m1", &[Change::Pushed(Arc::new(Message::user("hi")))], &usage()).unwrap();
        log.save("m1", &[Change::Pushed(Arc::new(Message::user("again")))], &usage()).unwrap();
        let saved = records(&log);
        assert_eq!(
            saved[0],
            json!({"t": "header", "v": 1, "id": log.id(), "provider": "p1", "model": "m1",
                "cwd": fx.project.path().to_string_lossy(), "created": log.created})
        );
        assert_eq!(saved.iter().filter(|record| record["t"] == "header").count(), 1);
    }

    #[test]
    fn the_header_keeps_its_literal_json_with_the_provider_before_the_model() {
        let log = SessionLog {
            id: "1795543200_74877".into(),
            path: PathBuf::new(),
            provider: "bf".into(),
            cwd: "/p".into(),
            created: "2026-11-14T09:20:00.000Z".into(),
            started: false,
            usage: SessionUsage::default(),
            clock: nine_twenty,
        };
        let header = Record::Header {
            v: SESSION_FORMAT_VERSION,
            id: &log.id,
            provider: &log.provider,
            model: "inkling",
            cwd: &log.cwd,
            created: &log.created,
        };
        assert_eq!(
            serde_json::to_string(&header).unwrap(),
            r#"{"t":"header","v":1,"id":"1795543200_74877","provider":"bf","model":"inkling","cwd":"/p","created":"2026-11-14T09:20:00.000Z"}"#
        );
    }

    #[test]
    fn a_failed_turn_is_saved_as_a_failed_record_holding_its_error_line_literally() {
        let fx = fixture();
        let mut log = fx.sessions.create("p1").unwrap();
        log.clock = nine_twenty;
        let error = "stream error: HTTP 502: error code: 502";
        log.save("m", &[Change::Failed(error.into())], &SessionUsage::default()).unwrap();
        let text = std::fs::read_to_string(log.path()).unwrap();
        assert_eq!(
            text.lines().nth(1),
            Some(
                r#"{"t":"failed","error":"stream error: HTTP 502: error code: 502","time":"2026-11-14T09:20:00.000Z"}"#
            )
        );
    }

    #[test]
    fn a_failure_is_read_back_after_the_messages_saved_before_it_and_moved_by_later_splices() {
        let header = r#"{"t":"header","v":1,"model":"m","created":"c"}"#;
        let user = |text: &str| {
            format!(
                r#"{{"t":"message","role":"user","author":"user","parts":[{{"text":"{text}"}}]}}"#
            )
        };
        let failed = |error: &str| format!(r#"{{"t":"failed","error":"{error}"}}"#);
        let summary = r#"{"t":"spliced","from":1,"to":2,"with":[{"role":"user","author":"note","parts":[{"text":"s"}]}]}"#;
        let lines = [
            header.to_string(),
            user("a"),
            failed("first"),
            user("b"),
            failed("second"),
            user("c"),
            failed("third"),
            summary.to_string(),
        ];
        let saved = load(format!("{}\n", lines.join("\n")).as_bytes()).unwrap();
        let failure = |at: usize, error: &str| Failure { at, error: error.into() };
        assert_eq!(saved.failures, [failure(1, "first"), failure(3, "third")]);
        let before = load(format!("{header}\n{}\n", user("a")).as_bytes()).unwrap();
        assert!(before.failures.is_empty(), "a file without failed records holds no failures");
    }

    #[test]
    fn a_reopened_session_names_the_provider_its_header_saved_and_none_for_a_header_without_one() {
        let with = r#"{"t":"header","v":1,"id":"s","provider":"bf","model":"inkling","cwd":"/p","created":"c"}"#;
        let without = r#"{"t":"header","v":1,"id":"s","model":"inkling","cwd":"/p","created":"c"}"#;
        let cases = [(with, Some("bf")), (without, None)];
        for (header, provider) in cases {
            let saved = load(format!("{header}\n").as_bytes()).unwrap();
            assert_eq!(saved.provider.as_deref(), provider, "{header}");
            assert_eq!(saved.model, "inkling", "{header}");
        }
    }

    #[test]
    fn nothing_is_written_until_there_is_a_change_or_new_usage() {
        let fx = fixture();
        let mut log = fx.sessions.create("p1").unwrap();
        log.save("m", &[], &SessionUsage::default()).unwrap();
        assert_eq!(std::fs::read_to_string(log.path()).unwrap(), "");
        log.save("m", &[], &usage()).unwrap();
        log.save("m", &[], &usage()).unwrap();
        let kinds: Vec<Value> = records(&log).iter().map(|record| record["t"].clone()).collect();
        assert_eq!(kinds, ["header", "usage"], "unchanged usage is not written again");
    }

    #[test]
    fn every_record_kind_keeps_its_literal_json() {
        let image = screenshot();
        let user = Message::User(crate::agent::history::UserMessage {
            author: crate::agent::history::Author::User,
            parts: vec![UserPart::Text("look".into()), UserPart::Image(image)],
        });
        let note = Arc::new(Message::note("summary"));
        let reply = Arc::new(Message::Reply(Reply::said("m", "ok")));
        let result = Message::User(crate::agent::history::UserMessage {
            author: crate::agent::history::Author::User,
            parts: vec![UserPart::Result {
                call_id: "c1".into(),
                name: "read".into(),
                text: "cleared".into(),
                is_error: false,
            }],
        });
        let changes = [
            Change::Pushed(Arc::new(user)),
            Change::Spliced { from: 0, to: 2, with: vec![note, reply] },
            Change::Edited { at: 1, with: Arc::new(result) },
            Change::Halted(Some(Halt::Kept)),
            Change::Halted(None),
            Change::Failed("stream error: boom".into()),
        ];
        let table: [(&str, Value); 6] = [
            (
                "message",
                json!({"t": "message", "role": "user", "author": "user", "parts": [
                    {"text": "look"},
                    {"image": {"media_type": "png", "data": "iVBORw0K", "width": 8,
                        "height": 4, "bytes": 6, "name": "shot.png"}},
                ]}),
            ),
            (
                "spliced",
                json!({"t": "spliced", "from": 0, "to": 2, "with": [
                    {"role": "user", "author": "note", "parts": [{"text": "summary"}]},
                    {"role": "reply", "model": "m", "items": [{"type": "message",
                        "role": "assistant", "content": [{"type": "output_text",
                        "text": "ok", "annotations": []}]}], "stop": "done"},
                ]}),
            ),
            (
                "edited",
                json!({"t": "edited", "at": 1, "with": {"role": "user", "author": "user",
                    "parts": [{"result": {"call_id": "c1", "name": "read", "text": "cleared",
                        "is_error": false}}]}}),
            ),
            ("halted", json!({"t": "halted", "halt": "kept"})),
            ("halted again", json!({"t": "halted", "halt": null})),
            ("failed", json!({"t": "failed", "error": "stream error: boom"})),
        ];
        for (change, (label, want)) in changes.iter().zip(table) {
            let got = serde_json::to_value(Record::of(change)).unwrap();
            assert_eq!(got, want, "{label}");
        }
        let mut usage = SessionUsage::default();
        usage.record(&Usage { input_tokens: Some(7), ..Usage::default() });
        assert_eq!(
            serde_json::to_value(Record::Usage(&usage)).unwrap(),
            json!({"t": "usage", "last": {"input_tokens": 7},
                "totals": {"tokens": {"input_tokens": 7}, "calls": 1}})
        );
    }

    fn nine_twenty() -> String {
        "2026-11-14T09:20:00.000Z".into()
    }

    fn nine_twenty_four() -> String {
        "2026-11-14T09:24:30.500Z".into()
    }

    #[test]
    fn every_record_after_the_header_ends_with_its_write_time_under_the_literal_key_time() {
        let fx = fixture();
        let mut log = fx.sessions.create("p1").unwrap();
        log.clock = nine_twenty;
        log.save("m", &[Change::Pushed(Arc::new(Message::user("hi")))], &usage()).unwrap();
        let text = std::fs::read_to_string(log.path()).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert!(!lines[0].contains("\"time\""), "the header keeps only created: {}", lines[0]);
        for line in &lines[1..] {
            assert!(line.ends_with(r#","time":"2026-11-14T09:20:00.000Z"}"#), "{line}");
        }
        assert!(lines[1].starts_with(r#"{"t":"message","role":"user""#), "{}", lines[1]);
    }

    #[test]
    fn the_write_time_of_each_save_comes_from_the_session_clock() {
        let fx = fixture();
        let mut log = fx.sessions.create("p1").unwrap();
        log.clock = nine_twenty;
        log.save("m", &[Change::Pushed(Arc::new(Message::user("hi")))], &usage()).unwrap();
        log.clock = nine_twenty_four;
        log.save("m", &[Change::Halted(Some(Halt::Kept))], &usage()).unwrap();
        let times: Vec<Value> = records(&log).iter().map(|record| record["time"].clone()).collect();
        assert_eq!(
            times,
            [
                Value::Null,
                "2026-11-14T09:20:00.000Z".into(),
                "2026-11-14T09:20:00.000Z".into(),
                "2026-11-14T09:24:30.500Z".into()
            ]
        );
    }

    #[test]
    fn replaying_the_records_rebuilds_the_history_as_it_was_held() {
        let fx = fixture();
        let mut log = fx.sessions.create("p1").unwrap();
        let mut history = crate::agent::History::new();
        history.push(Message::user("one"));
        history.push(Message::Reply(Reply::said("m", "two")));
        history.fail("stream error: boom".into());
        history.push(Message::user("three"));
        history.halt(Halt::Stopped);
        log.save("m", &history.take_unsaved(), &usage()).unwrap();
        history.edit(|message| {
            matches!(message, Message::Reply(_)).then(|| Message::Reply(Reply::said("m", "2")))
        });
        history.splice(0..1, vec![Arc::new(Message::note("summary"))]);
        history.halt(Halt::Kept);
        log.save("m", &history.take_unsaved(), &usage()).unwrap();
        let reopened = fx.sessions.reopen(log.id()).unwrap();
        assert_eq!(reopened.history.messages(), history.messages());
        assert_eq!(reopened.history.halted(), history.halted());
        assert_eq!(reopened.history.failures(), history.failures());
        assert_eq!(reopened.history.failures().len(), 1);
        assert_eq!(reopened.model, "m");
        assert_eq!(reopened.provider.as_deref(), Some("p1"));
    }

    fn saved_session(fx: &Fixture) -> SessionLog {
        let mut log = fx.sessions.create("p1").unwrap();
        log.clock = nine_twenty;
        log.save("m1", &[Change::Pushed(Arc::new(Message::user("hi")))], &usage()).unwrap();
        log
    }

    #[test]
    fn a_reopened_session_appends_to_the_same_file_under_its_first_header() {
        let fx = fixture();
        let first = saved_session(&fx);
        let (id, created) = (first.id().to_string(), first.created.clone());
        drop(first);
        let mut reopened = fx.sessions.reopen(&id).unwrap().log;
        assert_eq!(reopened.created, created);
        assert_eq!(reopened.usage(), usage(), "the last usage is the baseline");
        reopened.save("m2", &[Change::Pushed(Arc::new(Message::user("more")))], &usage()).unwrap();
        let kinds: Vec<Value> = records(&reopened).iter().map(|r| r["t"].clone()).collect();
        assert_eq!(kinds, ["header", "message", "usage", "message"]);
        assert_eq!(records(&reopened)[0]["model"], "m1", "the header is never written again");
    }

    #[test]
    fn a_line_cut_short_at_the_end_is_dropped_and_cut_from_the_file_before_the_next_append() {
        let fx = fixture();
        let log = saved_session(&fx);
        let id = log.id().to_string();
        let whole = std::fs::read_to_string(log.path()).unwrap();
        let cut = format!("{whole}{{\"t\":\"message\",\"role\":\"us");
        std::fs::write(log.path(), &cut).unwrap();
        let mut reopened = fx.sessions.reopen(&id).unwrap();
        assert_eq!(reopened.history.messages(), [Arc::new(Message::user("hi"))]);
        assert_eq!(std::fs::read_to_string(log.path()).unwrap(), whole);
        reopened
            .log
            .save("m1", &[Change::Pushed(Arc::new(Message::user("on")))], &usage())
            .unwrap();
        let reread = fx.sessions.reopen(&id).unwrap().history;
        assert_eq!(reread.messages().len(), 2);
    }

    #[test]
    fn the_last_usage_record_is_the_one_restored() {
        let fx = fixture();
        let mut log = saved_session(&fx);
        let mut later = usage();
        later.record(&Usage { input_tokens: Some(99), ..Usage::default() });
        log.save("m1", &[], &later).unwrap();
        assert_eq!(fx.sessions.reopen(log.id()).unwrap().log.usage(), later);
    }

    #[test]
    fn a_session_file_that_cannot_be_read_back_is_refused_naming_the_file_and_the_reason() {
        let header = r#"{"t":"header","v":1,"id":"s","model":"m","cwd":"/p","created":"c"}"#;
        let user =
            r#"{"t":"message","role":"user","author":"user","parts":[{"text":"hi"}],"time":"c"}"#;
        let cases: [(String, &str); 11] = [
            (String::new(), "holds no saved session"),
            (header.to_string(), "holds no saved session"),
            (
                format!("{}\n", header.replace("\"v\":1", "\"v\":2")),
                "session format 2; this Remex reads format 1",
            ),
            (format!("{user}\n"), "line 1: the first record is not a header"),
            (format!("{header}\n{header}\n"), "line 2: a second header"),
            (
                format!("{header}\n{{\"t\":\"bookmark\"}}\n"),
                "line 2: an unknown record kind \"bookmark\"",
            ),
            (format!("{header}\n{{\"role\":\"user\"}}\n"), "line 2: an unknown record kind \"\""),
            (format!("{header}\nnot json\n{user}\n"), "line 2: expected ident"),
            (
                format!("{header}\n{{\"t\":\"edited\",\"at\":0,\"with\":{{}}}}\n"),
                "line 2: edits 0 of 0 messages",
            ),
            (
                format!(
                    "{header}\n{user}\n{{\"t\":\"spliced\",\"from\":0,\"to\":2,\"with\":[]}}\n"
                ),
                "line 3: splices 0..2 of 1 messages",
            ),
            (
                format!("{header}\n{{\"t\":\"message\",\"role\":\"robot\"}}\n"),
                "line 2: unknown variant",
            ),
        ];
        let fx = fixture();
        std::fs::create_dir_all(&fx.sessions.dir).unwrap();
        for (at, (text, why)) in cases.iter().enumerate() {
            let id = format!("case-{at}");
            let path = fx.sessions.session_file(&id);
            std::fs::write(&path, text).unwrap();
            let err = fx.sessions.reopen(&id).err().unwrap_or_else(|| panic!("{why}: accepted"));
            assert!(err.starts_with(&format!("{}: ", path.display())), "{err}");
            assert!(err.contains(why), "{why}: {err}");
        }
        let missing = fx.sessions.reopen("missing").err().expect("a missing file is refused");
        assert!(missing.starts_with(&fx.sessions.session_file("missing").display().to_string()));
    }

    #[test]
    fn every_record_kind_written_is_a_kind_read_back() {
        let header = r#"{"t":"header","v":1,"model":"m","created":"c"}"#;
        for kind in ["message", "spliced", "edited", "halted", "failed", "usage"] {
            let text = format!("{header}\n{{\"t\":\"{kind}\"}}\n");
            let read = load(text.as_bytes());
            assert!(!read.is_err_and(|why| why.contains("unknown record kind")), "{kind}");
        }
    }
}
