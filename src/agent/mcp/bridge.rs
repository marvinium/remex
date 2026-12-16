use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use rmcp::model::JsonObject;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::task::JoinHandle;

use super::mcp_call::{call, McpCallArgs};
use super::registry::McpRegistry;
use super::result::render_text;

pub const EXECUTABLE_ENV: &str = "REMEX";
pub const SOCKET_ENV: &str = "REMEX_MCP_SOCKET";

const LONGEST_SOCKET_PATH: usize = 103;
const FALLBACK_SOCKET_DIR: &str = "/tmp";
const OWNER_ONLY: u32 = 0o600;

#[derive(Debug, Serialize)]
pub struct BridgeRequest<'a> {
    pub server: &'a str,
    pub tool: &'a str,
    pub arguments: JsonObject,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct BridgeReply {
    pub ok: bool,
    pub text: String,
}

impl BridgeReply {
    fn failed(text: String) -> Self {
        Self { ok: false, text }
    }

    fn line(&self) -> String {
        let mut line = serde_json::to_string(self).unwrap_or_else(|_| {
            r#"{"ok":false,"text":"the reply could not be encoded"}"#.to_string()
        });
        line.push('\n');
        line
    }
}

pub struct McpBridge {
    path: PathBuf,
    executable: PathBuf,
    accept: JoinHandle<()>,
}

impl McpBridge {
    pub fn open(registry: McpRegistry, executable: PathBuf) -> std::io::Result<Self> {
        Self::open_in(&std::env::temp_dir(), registry, executable)
    }

    fn open_in(dir: &Path, registry: McpRegistry, executable: PathBuf) -> std::io::Result<Self> {
        let path = socket_path(dir, std::process::id());
        match std::fs::remove_file(&path) {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => return Err(err),
            _ => {}
        }
        let listener = UnixListener::bind(&path)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(OWNER_ONLY))?;
        let accept = tokio::spawn(accept_calls(listener, registry));
        Ok(Self { path, executable, accept })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn child_env(&self) -> Vec<(&'static str, OsString)> {
        vec![
            (EXECUTABLE_ENV, self.executable.clone().into_os_string()),
            (SOCKET_ENV, self.path.clone().into_os_string()),
        ]
    }
}

impl Drop for McpBridge {
    fn drop(&mut self) {
        self.accept.abort();
        let _ = std::fs::remove_file(&self.path);
    }
}

fn socket_path(temp_dir: &Path, pid: u32) -> PathBuf {
    let name = format!("remex-{pid}.sock");
    let preferred = temp_dir.join(&name);
    if preferred.as_os_str().len() <= LONGEST_SOCKET_PATH {
        preferred
    } else {
        Path::new(FALLBACK_SOCKET_DIR).join(name)
    }
}

async fn accept_calls(listener: UnixListener, registry: McpRegistry) {
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                tokio::spawn(serve(stream, registry.clone()));
            }
            Err(err) => {
                crate::dbglog!("mcp.bridge", "accept failed: {}", err);
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        }
    }
}

async fn serve(stream: UnixStream, registry: McpRegistry) {
    let (read, mut write) = stream.into_split();
    let mut line = String::new();
    let reply = match BufReader::new(read).read_line(&mut line).await {
        Ok(_) => answer(&registry, &line).await,
        Err(err) => BridgeReply::failed(format!("could not read the request: {err}")),
    };
    let _ = write.write_all(reply.line().as_bytes()).await;
    let _ = write.shutdown().await;
}

async fn answer(registry: &McpRegistry, line: &str) -> BridgeReply {
    let request: McpCallArgs = match serde_json::from_str(line) {
        Ok(request) => request,
        Err(err) => {
            return BridgeReply::failed(format!(
                "the request is not one JSON object with server, tool and arguments: {err}"
            ))
        }
    };
    let (server, tool) = (request.server.clone(), request.tool.clone());
    let reply = match call(registry, request).await.map_err(|err| err.to_string()) {
        Ok(result) => match render_text(result) {
            Ok(text) => BridgeReply { ok: true, text },
            Err(text) => BridgeReply::failed(text),
        },
        Err(text) => BridgeReply::failed(text),
    };
    crate::dbglog!(
        "mcp.bridge",
        "call server={} tool={} ok={} bytes={}",
        server,
        tool,
        reply.ok,
        reply.text.len()
    );
    reply
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::mcp::registry::connected_registry;

    #[test]
    fn the_wire_names_its_fields_server_tool_arguments_and_ok_text() {
        let mut arguments = JsonObject::new();
        arguments.insert("page".to_string(), serde_json::json!(2));
        let request = BridgeRequest { server: "gh", tool: "list", arguments };
        let wire = serde_json::to_string(&request).expect("a request encodes");
        assert_eq!(wire, r#"{"server":"gh","tool":"list","arguments":{"page":2}}"#);
        let read: McpCallArgs = serde_json::from_str(&wire).expect("the server reads it");
        assert_eq!((read.server.as_str(), read.tool.as_str()), ("gh", "list"));
        assert_eq!(read.arguments.and_then(|a| a.get("page").cloned()), Some(2.into()));

        let reply = BridgeReply { ok: true, text: "done".to_string() };
        assert_eq!(reply.line(), "{\"ok\":true,\"text\":\"done\"}\n");
        let read: BridgeReply =
            serde_json::from_str(r#"{"ok":false,"text":"no"}"#).expect("a reply decodes");
        assert_eq!(read, BridgeReply::failed("no".to_string()));
    }

    #[test]
    fn the_socket_lives_in_the_temp_dir_unless_its_path_would_overflow_sun_path() {
        let long = format!("/{}", "d".repeat(90));
        let cases = [
            ("/var/folders/ab/cd/T/", 4242, "/var/folders/ab/cd/T/remex-4242.sock"),
            ("/tmp", 7, "/tmp/remex-7.sock"),
            (long.as_str(), 4242, "/tmp/remex-4242.sock"),
        ];
        for (dir, pid, expected) in cases {
            let path = socket_path(Path::new(dir), pid);
            assert_eq!(path, Path::new(expected), "{dir}");
            assert!(path.as_os_str().len() <= LONGEST_SOCKET_PATH);
        }
    }

    #[tokio::test]
    async fn every_refusal_reaches_the_caller_as_a_failed_reply() {
        let registry = connected_registry(&[("fake", &["echo"])]);
        let cases = [
            ("not json", "is not one JSON object"),
            (r#"{"server":"fake","tool":"echo","arguments":3}"#, "is not one JSON object"),
            (r#"{"tool":"echo"}"#, "non-empty 'server'"),
            (r#"{"server":"other","tool":"echo"}"#, "the configured servers are: fake"),
            (r#"{"server":"fake","tool":"nope"}"#, "does not offer a tool named 'nope'"),
        ];
        for (line, expected) in cases {
            let reply = answer(&registry, line).await;
            assert!(!reply.ok, "{line}");
            assert!(reply.text.contains(expected), "{line}: {}", reply.text);
        }
    }

    #[tokio::test]
    async fn an_open_bridge_is_owner_only_answers_each_connection_and_is_gone_once_dropped() {
        let dir = tempfile::tempdir().expect("a tempdir");
        let registry = connected_registry(&[("fake", &["echo"])]);
        let bridge =
            McpBridge::open_in(dir.path(), registry, PathBuf::from("/bin/remex")).expect("opens");
        let path = bridge.path().to_path_buf();
        let mode = std::fs::metadata(&path).expect("the socket exists").permissions().mode();
        assert_eq!(mode & 0o777, OWNER_ONLY);
        assert_eq!(
            bridge.child_env(),
            vec![
                (EXECUTABLE_ENV, OsString::from("/bin/remex")),
                (SOCKET_ENV, path.clone().into_os_string()),
            ]
        );
        assert_eq!((EXECUTABLE_ENV, SOCKET_ENV), ("REMEX", "REMEX_MCP_SOCKET"));

        let ask = |path: PathBuf| async move {
            let mut stream = UnixStream::connect(path).await.expect("it accepts");
            stream.write_all(b"{\"server\":\"fake\",\"tool\":\"nope\"}\n").await.expect("sent");
            let mut reply = String::new();
            BufReader::new(stream).read_line(&mut reply).await.expect("a reply");
            serde_json::from_str::<BridgeReply>(&reply).expect("one JSON line")
        };
        let (first, second) = tokio::join!(ask(path.clone()), ask(path.clone()));
        assert!(!first.ok && !second.ok);
        assert!(first.text.contains("does not offer a tool named 'nope'"), "{}", first.text);

        drop(bridge);
        assert!(!path.exists(), "the socket file outlived the bridge");
    }

    #[tokio::test]
    async fn a_stale_socket_file_left_at_the_same_path_does_not_block_opening() {
        let dir = tempfile::tempdir().expect("a tempdir");
        let path = socket_path(dir.path(), std::process::id());
        std::fs::write(&path, "stale").expect("a stale file");
        let registry = connected_registry(&[("fake", &["echo"])]);
        let bridge =
            McpBridge::open_in(dir.path(), registry, PathBuf::from("remex")).expect("it opens");
        assert_eq!(bridge.path(), path);
    }
}
