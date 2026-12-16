use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

pub const LOG_ENV: &str = "REMEX_LOG";

pub const MAX_FIELD_CHARS: usize = 500;

type Sink = Mutex<std::fs::File>;
static SINK: OnceLock<Option<Sink>> = OnceLock::new();

static SEQ: AtomicU64 = AtomicU64::new(0);

fn resolve_sink(path: &Path) -> Option<Sink> {
    OpenOptions::new().create(true).append(true).open(path).ok().map(Mutex::new)
}

fn init_sink_from_env() -> Option<Sink> {
    match std::env::var(LOG_ENV) {
        Ok(path) if !path.is_empty() => resolve_sink(Path::new(&path)),
        _ => None,
    }
}

fn sink() -> Option<&'static Sink> {
    SINK.get_or_init(init_sink_from_env).as_ref()
}

pub fn enabled() -> bool {
    sink().is_some()
}

fn format_line(ts: &str, seq: u64, category: &str, msg: &str) -> String {
    format!("{ts} [{seq}] {category} {msg}\n")
}

fn write_line(w: &mut dyn Write, seq: u64, category: &str, msg: &str) -> io::Result<()> {
    let ts = crate::agent::wall_clock::now_iso8601();
    w.write_all(format_line(&ts, seq, category, msg).as_bytes())
}

pub fn debug_log(category: &str, msg: &str) {
    if let Some(sink) = sink() {
        if let Ok(mut file) = sink.lock() {
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let _ = write_line(&mut *file, seq, category, msg);
        }
    }
}

pub fn trim(s: &str) -> String {
    let total = s.chars().count();
    if total <= MAX_FIELD_CHARS {
        return s.to_string();
    }
    let head: String = s.chars().take(MAX_FIELD_CHARS).collect();
    format!("{head}…[truncated, {total} chars]")
}

#[macro_export]
macro_rules! dbglog {
    ($category:expr, $($arg:tt)*) => {{
        if $crate::agent::debug_log::enabled() {
            $crate::agent::debug_log::debug_log($category, &format!($($arg)*));
        }
    }};
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn resolve_sink_opens_and_appends_to_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("remex.log");

        let sink = resolve_sink(&path).expect("a valid path yields a sink");
        {
            let mut file = sink.lock().unwrap();
            write_line(&mut *file, 0, "openai.raw", "ToolCall name=shell").unwrap();
        }
        drop(sink);

        let sink = resolve_sink(&path).unwrap();
        {
            let mut file = sink.lock().unwrap();
            write_line(&mut *file, 1, "agent.turn", "turn start").unwrap();
        }

        let mut contents = String::new();
        std::fs::File::open(&path).unwrap().read_to_string(&mut contents).unwrap();
        assert!(contents.contains("openai.raw ToolCall name=shell"));
        assert!(contents.contains("agent.turn turn start"));
        assert_eq!(contents.lines().count(), 2, "append must not truncate prior lines");
        assert!(contents.lines().all(|line| line.starts_with(char::is_numeric)), "{contents}");
    }

    #[test]
    fn format_line_is_stable() {
        let line = format_line("2026-07-28T10:15:03.123Z", 42, "cat", "hello");
        assert_eq!(line, "2026-07-28T10:15:03.123Z [42] cat hello\n");
    }

    #[test]
    fn trim_keeps_short_values_verbatim() {
        assert_eq!(trim("short"), "short");
    }

    #[test]
    fn trim_truncates_long_values_on_char_boundary() {
        let input = "x".repeat(MAX_FIELD_CHARS + 50);
        let out = trim(&input);
        assert!(out.starts_with(&"x".repeat(MAX_FIELD_CHARS)));
        assert!(out.contains(&format!("[truncated, {} chars]", MAX_FIELD_CHARS + 50)));
        let multibyte = "Ａ".repeat(MAX_FIELD_CHARS + 10);
        let _ = trim(&multibyte);
    }
}
