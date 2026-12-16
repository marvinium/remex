use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;

use serde_json::{Map, Value};

use crate::agent::mcp::{BridgeReply, BridgeRequest, SOCKET_ENV};

const EXIT_FAILED: i32 = 1;

const OUTSIDE_A_SESSION: &str = "remex mcp_call only works inside a Remex session's shell \
                                 with an MCP server configured: REMEX_MCP_SOCKET is not set";

pub(super) fn run_mcp_call(server: &str, tool: &str, arguments: Option<&str>) -> i32 {
    let socket = std::env::var_os(SOCKET_ENV);
    let called = call(socket, server, tool, arguments, std::io::stdin().lock());
    match called {
        Ok(text) => match std::io::stdout().lock().write_all(with_newline(text).as_bytes()) {
            Ok(()) => 0,
            Err(_) => EXIT_FAILED,
        },
        Err(line) => {
            eprintln!("error: {line}");
            EXIT_FAILED
        }
    }
}

fn with_newline(mut text: String) -> String {
    if !text.ends_with('\n') {
        text.push('\n');
    }
    text
}

fn call(
    socket: Option<OsString>,
    server: &str,
    tool: &str,
    arguments: Option<&str>,
    stdin: impl Read,
) -> Result<String, String> {
    let socket = socket.filter(|socket| !socket.is_empty()).ok_or(OUTSIDE_A_SESSION)?;
    let arguments = parse_arguments(arguments, stdin)?;
    let mut request = serde_json::to_string(&BridgeRequest { server, tool, arguments })
        .map_err(|err| format!("could not encode the request: {err}"))?;
    request.push('\n');
    let reply = exchange(Path::new(&socket), &request)
        .map_err(|err| format!("could not reach the session at {}: {err}", socket.display()))?;
    let reply: BridgeReply = serde_json::from_str(&reply)
        .map_err(|err| format!("the session sent an unreadable reply: {err}"))?;
    if reply.ok {
        Ok(reply.text)
    } else {
        Err(reply.text)
    }
}

fn exchange(socket: &Path, request: &str) -> std::io::Result<String> {
    let mut stream = UnixStream::connect(socket)?;
    stream.write_all(request.as_bytes())?;
    let mut reply = String::new();
    BufReader::new(stream).read_line(&mut reply)?;
    Ok(reply)
}

fn parse_arguments(
    arguments: Option<&str>,
    mut stdin: impl Read,
) -> Result<Map<String, Value>, String> {
    let text = match arguments {
        Some(text) => text.to_string(),
        None => {
            let mut text = String::new();
            stdin
                .read_to_string(&mut text)
                .map_err(|err| format!("could not read ARGUMENTS from stdin: {err}"))?;
            text
        }
    };
    if text.trim().is_empty() {
        return Ok(Map::new());
    }
    serde_json::from_str(&text).map_err(|err| format!("ARGUMENTS is not a JSON object: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    type Object = Map<String, Value>;

    fn object(text: &str) -> Object {
        serde_json::from_str(text).expect("a JSON object")
    }

    #[test]
    fn arguments_come_from_argv_else_stdin_and_nothing_at_all_is_an_empty_object() {
        let cases: [(Option<&str>, &str, Result<Object, &str>); 7] = [
            (Some(r#"{"page":2}"#), "ignored", Ok(object(r#"{"page":2}"#))),
            (None, r#"{"q":"x"}"#, Ok(object(r#"{"q":"x"}"#))),
            (None, "", Ok(Map::new())),
            (None, " \n", Ok(Map::new())),
            (Some(""), r#"{"q":"x"}"#, Ok(Map::new())),
            (Some("[1]"), "", Err("ARGUMENTS is not a JSON object: invalid type: sequence")),
            (None, "{nope", Err("ARGUMENTS is not a JSON object: key must be a string")),
        ];
        for (argv, stdin, expected) in cases {
            let got = parse_arguments(argv, stdin.as_bytes());
            match expected {
                Ok(object) => assert_eq!(got, Ok(object), "{argv:?} {stdin:?}"),
                Err(start) => {
                    let err = got.expect_err("a refusal");
                    assert!(err.starts_with(start), "{argv:?} {stdin:?}: {err}");
                }
            }
        }
    }

    fn session(
        reply: &'static str,
    ) -> (tempfile::TempDir, OsString, std::thread::JoinHandle<String>) {
        let dir = tempfile::tempdir().expect("a tempdir");
        let path = dir.path().join("s.sock");
        let listener = UnixListener::bind(&path).expect("binds");
        let served = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("a caller");
            let mut request = String::new();
            BufReader::new(&stream).read_line(&mut request).expect("a request");
            (&stream).write_all(reply.as_bytes()).expect("a reply");
            request
        });
        (dir, path.into_os_string(), served)
    }

    #[test]
    fn a_call_sends_one_request_line_and_prints_the_reply_text() {
        let (_dir, socket, served) = session("{\"ok\":true,\"text\":\"page 2\"}\n");
        let text = call(Some(socket), "gh", "list", Some(r#"{"page":2}"#), "".as_bytes());
        assert_eq!(text, Ok("page 2".to_string()));
        let request = served.join().expect("the session ran");
        assert_eq!(request, "{\"server\":\"gh\",\"tool\":\"list\",\"arguments\":{\"page\":2}}\n");
    }

    #[test]
    fn every_failure_is_one_line_naming_what_went_wrong() {
        let missing = Some(OsString::from("/nonexistent/remex-1.sock"));
        let cases = [
            (None, Some("{}"), OUTSIDE_A_SESSION.to_string()),
            (Some(OsString::new()), Some("{}"), OUTSIDE_A_SESSION.to_string()),
            (missing.clone(), Some("[]"), "ARGUMENTS is not a JSON object".to_string()),
            (
                missing,
                Some("{}"),
                "could not reach the session at /nonexistent/remex-1.sock".into(),
            ),
        ];
        for (socket, arguments, start) in cases {
            let err = call(socket.clone(), "gh", "list", arguments, "".as_bytes())
                .expect_err("a failure");
            assert!(err.starts_with(&start), "{socket:?}: {err}");
            assert!(!err.contains('\n'), "{err}");
        }
        assert!(OUTSIDE_A_SESSION.contains("only works inside a Remex session's shell"));
    }

    #[test]
    fn a_failed_reply_is_an_error_carrying_the_sessions_words() {
        let (_dir, socket, _served) = session("{\"ok\":false,\"text\":\"no such tool\"}\n");
        let err = call(Some(socket), "gh", "nope", None, "".as_bytes());
        assert_eq!(err, Err("no such tool".to_string()));
    }

    #[test]
    fn an_unreadable_reply_is_named_as_such() {
        let (_dir, socket, _served) = session("garbage\n");
        let err = call(Some(socket), "gh", "list", None, "".as_bytes()).expect_err("a failure");
        assert!(err.starts_with("the session sent an unreadable reply"), "{err}");
    }

    #[test]
    fn printed_text_always_ends_with_one_newline() {
        assert_eq!(with_newline("a".into()), "a\n");
        assert_eq!(with_newline("a\n".into()), "a\n");
        assert_eq!(with_newline(String::new()), "\n");
    }
}
