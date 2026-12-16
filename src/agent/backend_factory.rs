use std::sync::Arc;
use std::time::Duration;

use crate::agent::backend::CompletionBackend;
use crate::agent::config::{ApiKey, Config, Endpoint};
use crate::agent::error::BackendError;
use crate::agent::openai::OpenAiBackend;

pub fn install_tls_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(600);

const READ_TIMEOUT: Duration = STREAM_IDLE_TIMEOUT.saturating_add(Duration::from_secs(30));

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HttpTimeouts {
    pub(crate) connect: Duration,
    pub(crate) read: Duration,
}

impl Default for HttpTimeouts {
    fn default() -> Self {
        Self { connect: CONNECT_TIMEOUT, read: READ_TIMEOUT }
    }
}

pub(crate) fn http_client(timeouts: HttpTimeouts) -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(timeouts.connect)
        .read_timeout(timeouts.read)
        .build()
        .expect("install_tls_provider must run before any reqwest client is built")
}

pub(crate) async fn read_capped(
    mut resp: reqwest::Response,
    cap: usize,
) -> Result<(Vec<u8>, bool), reqwest::Error> {
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        let room = cap - body.len();
        if chunk.len() > room {
            body.extend_from_slice(&chunk[..room]);
            return Ok((body, true));
        }
        body.extend_from_slice(&chunk);
    }
    Ok((body, false))
}

pub fn build_backend(config: &Config) -> Result<Arc<dyn CompletionBackend>, BackendError> {
    build_with_key(&config.endpoint, &config.model(), config.endpoint.resolve_key())
}

fn build_with_key(
    endpoint: &Endpoint,
    model: &str,
    key: ApiKey,
) -> Result<Arc<dyn CompletionBackend>, BackendError> {
    install_tls_provider();
    let api_key = match key {
        ApiKey::Missing(env) => return Err(BackendError::MissingApiKey(env)),
        ApiKey::NotNeeded => None,
        ApiKey::Found(key) => Some(key),
    };
    let backend = OpenAiBackend::new(&endpoint.base_url, model, api_key, HttpTimeouts::default())
        .on_provider(&endpoint.name);
    Ok(Arc::new(backend))
}

#[cfg(test)]
pub(crate) mod test_endpoints {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::time::Duration;

    const SSE_HEADERS: &[u8] =
        b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n";

    const RESPONSE_COMPLETED: &[u8] = br#"data: {"type":"response.completed","sequence_number":1,"response":{"id":"resp_1","object":"response","created_at":0,"status":"completed","model":"m","output":[],"tools":[],"usage":null}}

"#;

    pub(crate) const REASONING_THEN_CALL_SSE: &str = concat!(
        r#"data: {"type":"response.output_item.added","sequence_number":1,"output_index":0,"item":{"type":"reasoning","id":"rs_1","summary":[]}}"#,
        "\n\n",
        r#"data: {"type":"response.output_item.done","sequence_number":2,"output_index":0,"item":{"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"look at the file first"}],"encrypted_content":"enc_1"}}"#,
        "\n\n",
        r#"data: {"type":"response.output_item.added","sequence_number":3,"output_index":1,"item":{"type":"message","id":"msg_1","role":"assistant","status":"in_progress","content":[],"phase":"commentary"}}"#,
        "\n\n",
        r#"data: {"type":"response.output_text.delta","sequence_number":4,"item_id":"msg_1","output_index":1,"content_index":0,"delta":"Reading it."}"#,
        "\n\n",
        r#"data: {"type":"response.output_item.done","sequence_number":5,"output_index":1,"item":{"type":"message","id":"msg_1","role":"assistant","status":"completed","content":[{"type":"output_text","text":"Reading it.","annotations":[]}],"phase":"commentary"}}"#,
        "\n\n",
        r#"data: {"type":"response.output_item.added","sequence_number":6,"output_index":2,"item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"read_file","arguments":"","status":"in_progress"}}"#,
        "\n\n",
        r#"data: {"type":"response.function_call_arguments.delta","sequence_number":7,"output_index":2,"item_id":"fc_1","delta":"{\"path\":\"a.txt\"}"}"#,
        "\n\n",
        r#"data: {"type":"response.output_item.done","sequence_number":8,"output_index":2,"item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"read_file","arguments":"{\"path\":\"a.txt\"}","status":"completed"}}"#,
        "\n\n",
        r#"data: {"type":"response.completed","sequence_number":9,"response":{"id":"resp_1","object":"response","created_at":0,"status":"completed","model":"m","output":[{"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"look at the file first"}],"encrypted_content":"enc_1"},{"type":"message","id":"msg_1","role":"assistant","status":"completed","content":[{"type":"output_text","text":"Reading it.","annotations":[]}],"phase":"commentary"},{"type":"function_call","id":"fc_1","call_id":"call_1","name":"read_file","arguments":"{\"path\":\"a.txt\"}","status":"completed"}],"tools":[],"usage":null}}"#,
        "\n\n",
    );

    pub(crate) const DEEPSEEK_REASONING_THEN_CALL_SSE: &str = concat!(
        r#"data: {"type":"response.output_item.added","sequence_number":1,"output_index":0,"item":{"type":"reasoning","id":"8f0c1d2e-3b4a-4c5d-9e6f-708192a3b4c5","status":"in_progress","content":[],"summary":[]}}"#,
        "\n\n",
        r#"data: {"type":"response.reasoning_text.delta","sequence_number":2,"item_id":"8f0c1d2e-3b4a-4c5d-9e6f-708192a3b4c5","output_index":0,"content_index":0,"delta":"I should read "}"#,
        "\n\n",
        r#"data: {"type":"response.reasoning_text.delta","sequence_number":3,"item_id":"8f0c1d2e-3b4a-4c5d-9e6f-708192a3b4c5","output_index":0,"content_index":0,"delta":"the file."}"#,
        "\n\n",
        r#"data: {"type":"response.output_item.done","sequence_number":4,"output_index":0,"item":{"type":"reasoning","id":"8f0c1d2e-3b4a-4c5d-9e6f-708192a3b4c5","status":"completed","content":[{"type":"reasoning_text","text":"I should read the file."}],"summary":[],"encrypted_content":"0b1c2d3e-resp-0"}}"#,
        "\n\n",
        r#"data: {"type":"response.output_item.added","sequence_number":5,"output_index":1,"item":{"type":"function_call","id":"fc_9","call_id":"call_1","name":"read_file","arguments":"","status":"in_progress"}}"#,
        "\n\n",
        r#"data: {"type":"response.function_call_arguments.delta","sequence_number":6,"output_index":1,"item_id":"fc_9","delta":"{\"path\":\"a.txt\"}"}"#,
        "\n\n",
        r#"data: {"type":"response.output_item.done","sequence_number":7,"output_index":1,"item":{"type":"function_call","id":"fc_9","call_id":"call_1","name":"read_file","arguments":"{\"path\":\"a.txt\"}","status":"completed"}}"#,
        "\n\n",
        r#"data: {"type":"response.completed","sequence_number":8,"response":{"id":"0b1c2d3e-resp","object":"response","created_at":0,"status":"completed","model":"deepseek-flash","output":[{"type":"reasoning","id":"8f0c1d2e-3b4a-4c5d-9e6f-708192a3b4c5","status":"completed","content":[{"type":"reasoning_text","text":"I should read the file."}],"summary":[],"encrypted_content":"0b1c2d3e-resp-0"},{"type":"function_call","id":"fc_9","call_id":"call_1","name":"read_file","arguments":"{\"path\":\"a.txt\"}","status":"completed"}],"tools":[],"usage":null}}"#,
        "\n\n",
    );

    pub(crate) fn loopback() -> (TcpListener, String) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a loopback port");
        let addr = listener.local_addr().expect("a bound address");
        (listener, format!("http://{addr}"))
    }

    pub(crate) fn read_head(stream: &mut TcpStream) -> String {
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
            head.push(byte[0]);
        }
        String::from_utf8_lossy(&head).to_string()
    }

    pub(crate) fn accepts_and_stays_silent() -> String {
        let (listener, url) = loopback();
        std::thread::spawn(move || {
            let _held: Vec<_> = listener.incoming().filter_map(Result::ok).collect();
        });
        url
    }

    pub(crate) fn trickles_sse_keepalives(gap: Duration, beats: usize) -> String {
        let (listener, url) = loopback();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().filter_map(Result::ok) {
                read_head(&mut stream);
                let _ = stream.write_all(SSE_HEADERS);
                for _ in 0..beats {
                    std::thread::sleep(gap);
                    let _ = stream.write_all(b": keep-alive\n\n");
                }
                let _ = stream.write_all(RESPONSE_COMPLETED);
                let _ = stream.shutdown(std::net::Shutdown::Write);
                let _ = stream.read_to_end(&mut Vec::new());
            }
        });
        url
    }

    pub(crate) fn records_requests() -> (String, std::sync::mpsc::Receiver<(String, String)>) {
        let (listener, url) = loopback();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().map_while(Result::ok) {
                let head = read_head(&mut stream);
                let length = head
                    .lines()
                    .find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|v| v.trim().to_string())
                    })
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(0);
                let mut body = vec![0u8; length];
                let _ = stream.read_exact(&mut body);
                if tx.send((head, String::from_utf8_lossy(&body).to_string())).is_err() {
                    return;
                }
                let _ = stream.write_all(SSE_HEADERS);
                let _ = stream.shutdown(std::net::Shutdown::Write);
            }
        });
        (url, rx)
    }

    pub(crate) fn answers_with_sse(events: &'static str) -> String {
        answers_with(SSE_HEADERS, events)
    }

    pub(crate) fn answers_with(head: &'static [u8], body: &'static str) -> String {
        answers(head, body, true)
    }

    pub(crate) fn answers_and_stays_silent(body: &'static str) -> String {
        answers(SSE_HEADERS, body, false)
    }

    fn answers(head: &'static [u8], body: &'static str, closes: bool) -> String {
        let (listener, url) = loopback();
        std::thread::spawn(move || {
            let Some(Ok(mut stream)) = listener.incoming().next() else { return };
            read_head(&mut stream);
            let _ = stream.write_all(head);
            let _ = stream.write_all(body.as_bytes());
            if closes {
                let _ = stream.shutdown(std::net::Shutdown::Write);
            }
            let _ = stream.read_to_end(&mut Vec::new());
        });
        url
    }

    pub(crate) fn nobody_listening() -> String {
        let (listener, url) = loopback();
        drop(listener);
        url
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_provider_backend_keys_its_learned_window_by_the_provider_name() {
        for endpoint in Endpoint::builtins() {
            let backend = build_with_key(&endpoint, "m", ApiKey::Found("dummy-key".into()))
                .expect("construction makes no network call");
            assert_eq!(backend.window_key(), format!("{}/m", endpoint.name));
        }
    }

    #[test]
    fn an_unset_or_empty_key_is_refused_naming_the_env_var_it_was_read_from_for_every_provider() {
        for endpoint in Endpoint::builtins() {
            for value in [None, Some(String::new())] {
                let key = endpoint.resolve_key_with(|_| value.clone());
                match build_with_key(&endpoint, "m", key) {
                    Err(BackendError::MissingApiKey(env)) => {
                        assert_eq!(Some(env), endpoint.api_key_env, "{}", endpoint.name)
                    }
                    _ => panic!("{} accepted an empty key", endpoint.name),
                }
            }
        }
    }

    #[test]
    fn a_provider_without_api_key_env_builds_without_a_key() {
        let local = Endpoint::new("local", "http://127.0.0.1:1/v1", None);
        let config = Config { endpoint: local, model: Some("m".into()), ..Config::default() };
        assert!(build_backend(&config).is_ok(), "no key is looked up, so none can be missing");
    }

    #[test]
    fn installing_the_tls_provider_twice_leaves_exactly_one_default() {
        install_tls_provider();
        install_tls_provider();
        assert!(rustls::crypto::CryptoProvider::get_default().is_some());
    }
}
