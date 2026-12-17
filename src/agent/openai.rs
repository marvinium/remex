use std::collections::VecDeque;
use std::time::Duration;

use async_trait::async_trait;
use reqwest::header::{ACCEPT, CONTENT_TYPE};

use crate::agent::backend::{BackendStream, CompletionBackend, Request};
use crate::agent::backend_factory::{http_client, read_capped, HttpTimeouts, STREAM_IDLE_TIMEOUT};
use crate::agent::error::BackendError;
use crate::agent::responses::decode::Decoder;
use crate::agent::responses::encode::{self, Wire};
use crate::agent::responses::failure;
use crate::agent::responses::reply::{Event, Fold};
use crate::agent::responses::sse::{Oversized, SseParser, FRAME_CAP};
use crate::agent::retry::Cause;

const TAG: &str = "openai.raw";

const RESPONSES_PATH: &str = "/responses";
const JSON_BODY: &str = "application/json";
const EVENT_STREAM: &str = "text/event-stream";
const FAILED_BODY_CAP: usize = 64 * 1024;

const EMPTY_HISTORY: &str = "message history is empty";
const NOT_AN_EVENT_STREAM: &str = "the provider answered with a content type other than ";
const NO_CONTENT_TYPE: &str = "no content type";
const SILENT_FOR: &str = "the stream stalled: no data arrived for ";
const OVERSIZED: &str = "the stream sent a line or event larger than ";
const BYTES: &str = " bytes";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OpenAiPreset {
    pub(crate) base_url: &'static str,
    pub(crate) default_model: &'static str,
    pub(crate) api_key_env: &'static str,
}

pub(crate) const OPENAI_PRESET: OpenAiPreset = OpenAiPreset {
    base_url: "https://api.openai.com/v1",
    default_model: "gpt-5.1",
    api_key_env: "OPENAI_API_KEY",
};

pub(crate) const DEEPSEEK_PRESET: OpenAiPreset = OpenAiPreset {
    base_url: "https://api.deepseek.com",
    default_model: "deepseek-flash",
    api_key_env: "DEEPSEEK_API_KEY",
};

#[derive(Clone)]
pub(crate) struct OpenAiBackend {
    client: reqwest::Client,
    url: String,
    api_key: Option<String>,
    model_name: String,
    window_key: String,
    cache_key: Option<String>,
    tool_calls_off: bool,
    idle: Duration,
    frame_cap: usize,
}

impl OpenAiBackend {
    pub(crate) fn new(
        base_url: impl AsRef<str>,
        model_name: impl Into<String>,
        api_key: Option<String>,
        timeouts: HttpTimeouts,
    ) -> Self {
        let model_name = model_name.into();
        Self {
            client: http_client(timeouts),
            url: format!("{}{RESPONSES_PATH}", base_url.as_ref().trim_end_matches('/')),
            api_key,
            window_key: model_name.clone(),
            model_name,
            cache_key: None,
            tool_calls_off: false,
            idle: STREAM_IDLE_TIMEOUT,
            frame_cap: FRAME_CAP,
        }
    }

    pub(crate) fn on_provider(mut self, provider: &str) -> Self {
        self.window_key = format!("{provider}/{}", self.model_name);
        self
    }

    #[cfg(test)]
    fn idle_for(mut self, idle: Duration) -> Self {
        self.idle = idle;
        self
    }

    #[cfg(test)]
    fn frames_capped_at(mut self, cap: usize) -> Self {
        self.frame_cap = cap;
        self
    }
}

#[async_trait]
impl CompletionBackend for OpenAiBackend {
    async fn stream(&self, request: Request<'_>) -> Result<BackendStream, BackendError> {
        if request.messages.is_empty() {
            return Err(BackendError::completion(EMPTY_HISTORY, Cause::InvalidRequest));
        }
        let wire = Wire {
            model: &self.model_name,
            cache_key: self.cache_key.as_deref(),
            tool_calls_off: self.tool_calls_off,
        };
        let mut post = self
            .client
            .post(&self.url)
            .header(CONTENT_TYPE, JSON_BODY)
            .header(ACCEPT, EVENT_STREAM)
            .body(encode::body(request, wire));
        if let Some(key) = &self.api_key {
            post = post.bearer_auth(key);
        }
        crate::dbglog!(TAG, "POST {RESPONSES_PATH} model={}", self.model_name);
        let source = Source {
            wire: Phase::Unsent(post),
            frames: SseParser::capped_at(self.frame_cap),
            decoder: Decoder::new(TAG),
            queue: VecDeque::new(),
            idle: self.idle,
            quiet_until: tokio::time::Instant::now() + self.idle,
        };
        let events = futures::stream::unfold(source, Source::next);
        let reply = Fold::new(&self.model_name, TAG);
        Ok(BackendStream::new(Box::pin(events), reply))
    }

    fn with_cache_key(&self, key: &str) -> Option<std::sync::Arc<dyn CompletionBackend>> {
        Some(std::sync::Arc::new(Self { cache_key: Some(key.to_string()), ..self.clone() }))
    }

    fn without_tool_calls(&self) -> Option<std::sync::Arc<dyn CompletionBackend>> {
        Some(std::sync::Arc::new(Self { tool_calls_off: true, ..self.clone() }))
    }

    fn model_name(&self) -> &str {
        &self.model_name
    }

    fn window_key(&self) -> String {
        self.window_key.clone()
    }
}

enum Phase {
    Unsent(reqwest::RequestBuilder),
    Reading(reqwest::Response),
    Closed,
}

struct Source {
    wire: Phase,
    frames: SseParser,
    decoder: Decoder,
    queue: VecDeque<Event>,
    idle: Duration,
    quiet_until: tokio::time::Instant,
}

impl Source {
    async fn next(mut self) -> Option<(Event, Self)> {
        loop {
            if let Some(event) = self.queue.pop_front() {
                return Some((event, self));
            }
            self.wire = match std::mem::replace(&mut self.wire, Phase::Closed) {
                Phase::Closed => return None,
                Phase::Unsent(post) => match tokio::time::timeout(self.idle, opened(post)).await {
                    Ok(Ok(response)) => {
                        self.quiet_until = tokio::time::Instant::now() + self.idle;
                        Phase::Reading(response)
                    }
                    Ok(Err(err)) => return Some((Event::Failed(err), self)),
                    Err(_) => return Some((Event::Failed(silent(self.idle)), self)),
                },
                Phase::Reading(mut response) => {
                    match tokio::time::timeout_at(self.quiet_until, response.chunk()).await {
                        Ok(Ok(Some(chunk))) => {
                            let payloads = match self.frames.push(&chunk) {
                                Ok(payloads) => payloads,
                                Err(oversized) => {
                                    return Some((Event::Failed(too_large(oversized)), self));
                                }
                            };
                            if !payloads.is_empty() {
                                self.quiet_until = tokio::time::Instant::now() + self.idle;
                            }
                            for payload in payloads {
                                self.queue.extend(self.decoder.decode(&payload));
                            }
                            Phase::Reading(response)
                        }
                        Ok(Ok(None)) => Phase::Closed,
                        Ok(Err(err)) => {
                            return Some((Event::Failed(failure::from_transport(&err)), self));
                        }
                        Err(_) => return Some((Event::Failed(silent(self.idle)), self)),
                    }
                }
            };
        }
    }
}

async fn opened(post: reqwest::RequestBuilder) -> Result<reqwest::Response, BackendError> {
    let response = post.send().await.map_err(|err| failure::from_transport(&err))?;
    let status = response.status();
    crate::dbglog!(TAG, "HTTP {}", status.as_u16());
    if !status.is_success() {
        let headers = response.headers().clone();
        let body = failed_body(response).await;
        return Err(failure::from_status(status.as_u16(), &headers, &body));
    }
    let content_type = response.headers().get(CONTENT_TYPE).and_then(|value| value.to_str().ok());
    let streamed = content_type
        .is_some_and(|value| value.trim().to_ascii_lowercase().starts_with(EVENT_STREAM));
    if !streamed {
        let named = content_type.unwrap_or(NO_CONTENT_TYPE);
        let stated = format!("{NOT_AN_EVENT_STREAM}{EVENT_STREAM}: {named}");
        return Err(failure::from_unstreamed(stated, &failed_body(response).await));
    }
    Ok(response)
}

async fn failed_body(response: reqwest::Response) -> String {
    let body = read_capped(response, FAILED_BODY_CAP).await.map(|(body, _)| body);
    String::from_utf8_lossy(&body.unwrap_or_default()).into_owned()
}

fn silent(idle: Duration) -> BackendError {
    BackendError::completion(format!("{SILENT_FOR}{idle:?}"), Cause::Timeout)
}

fn too_large(oversized: Oversized) -> BackendError {
    BackendError::completion(format!("{OVERSIZED}{}{BYTES}", oversized.cap), Cause::Connect)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::backend::{Live, ToolDefinition, Turn};
    use crate::agent::backend_factory::{install_tls_provider, test_endpoints};
    use crate::agent::history::{Author, Message, Reply, UserMessage, UserPart};
    use std::sync::Arc;
    use std::time::Instant;

    const IDLE: Duration = Duration::from_millis(300);

    const TEXT_THEN_NOTHING_SSE: &str = concat!(
        r#"data: {"type":"response.output_text.delta","output_index":0,"delta":"par"}"#,
        "\n\n",
    );

    const COMPLETED_SSE: &str = concat!(
        r#"data: {"type":"response.completed","response":{"status":"completed","output":[]}}"#,
        "\n\n",
    );

    const SSE_HEADERS: &[u8] =
        b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n";

    fn request<'a>(
        system: &'a str,
        messages: &'a [Arc<Message>],
        tools: &'a [ToolDefinition],
    ) -> Request<'a> {
        Request {
            system,
            messages,
            tools,
            max_output_tokens: crate::agent::backend::FALLBACK_MAX_OUTPUT_TOKENS,
        }
    }

    fn said(text: &str) -> Vec<Arc<Message>> {
        vec![Arc::new(Message::user(text))]
    }

    fn impatient() -> HttpTimeouts {
        HttpTimeouts { connect: Duration::from_secs(1), read: Duration::from_millis(300) }
    }

    fn pointed_at(base_url: String, timeouts: HttpTimeouts) -> OpenAiBackend {
        install_tls_provider();
        OpenAiBackend::new(base_url, "local-model", Some("k".into()), timeouts)
    }

    async fn sent(
        backend: &dyn CompletionBackend,
        request: Request<'_>,
    ) -> (Vec<Live>, Result<Turn, BackendError>) {
        backend.stream(request).await.expect("the request is deferred").drain().await
    }

    async fn drain_live(backend: &OpenAiBackend) -> (Vec<Live>, Result<Turn, BackendError>) {
        sent(backend, request("", &said("hi"), &[])).await
    }

    #[test]
    fn the_two_known_endpoints_keep_distinct_presets() {
        assert_eq!(OPENAI_PRESET.base_url, "https://api.openai.com/v1");
        assert_eq!(OPENAI_PRESET.default_model, "gpt-5.1");
        assert_eq!(OPENAI_PRESET.api_key_env, "OPENAI_API_KEY");

        assert_eq!(DEEPSEEK_PRESET.base_url, "https://api.deepseek.com");
        assert_eq!(DEEPSEEK_PRESET.default_model, "deepseek-flash");
        assert_eq!(DEEPSEEK_PRESET.api_key_env, "DEEPSEEK_API_KEY");
    }

    #[test]
    fn every_backend_waits_ten_minutes_of_silence_before_it_calls_its_stream_stalled() {
        let backend = pointed_at("http://localhost:1234/v1".into(), HttpTimeouts::default());
        assert_eq!(STREAM_IDLE_TIMEOUT, Duration::from_secs(600));
        assert_eq!(backend.idle, STREAM_IDLE_TIMEOUT);
    }

    async fn sent_authorization(api_key: Option<String>) -> Option<String> {
        install_tls_provider();
        let (url, heads) = test_endpoints::records_requests();
        let backend = OpenAiBackend::new(url, "m", api_key, impatient());
        let _ = sent(&backend, request("", &said("hi"), &[])).await;
        let (head, _) = heads.recv_timeout(Duration::from_secs(2)).expect("one request");
        head.lines()
            .find_map(|l| l.to_ascii_lowercase().strip_prefix("authorization:").map(str::to_string))
            .map(|v| v.trim().to_string())
    }

    #[tokio::test]
    async fn a_keyed_backend_sends_its_bearer_and_a_keyless_one_sends_no_authorization_header() {
        let keyed = sent_authorization(Some("k-1".into())).await;
        assert_eq!(keyed.as_deref(), Some("bearer k-1"));
        assert_eq!(sent_authorization(None).await, None);
    }

    #[test]
    fn the_window_key_names_the_provider_so_two_providers_never_share_a_learned_window() {
        let backend = pointed_at("http://localhost:1234/v1".into(), HttpTimeouts::default());
        assert_eq!(backend.window_key(), "local-model");
        assert_eq!(backend.on_provider("gw").window_key(), "gw/local-model");
    }

    fn read_file_tool() -> ToolDefinition {
        ToolDefinition {
            name: "read_file".into(),
            description: "read a file".into(),
            parameters: serde_json::json!({"type": "object"}),
        }
    }

    #[tokio::test]
    async fn each_backend_variant_posts_to_responses_the_body_its_wire_settings_encode() {
        let (url, requests) = test_endpoints::records_requests();
        let plain = pointed_at(url, impatient());
        let keyed = plain.with_cache_key("session-7").expect("openai can");
        let barred = keyed.without_tool_calls().expect("openai can");
        let variants: [(&dyn CompletionBackend, Option<&str>, bool); 3] = [
            (&plain, None, false),
            (keyed.as_ref(), Some("session-7"), false),
            (barred.as_ref(), Some("session-7"), true),
        ];
        let messages = said("hi");
        let tools = [read_file_tool()];
        for (backend, cache_key, tool_calls_off) in variants {
            let wire = Wire { model: "local-model", cache_key, tool_calls_off };
            let want = encode::body(request("be terse", &messages, &tools), wire);
            let _ = sent(backend, request("be terse", &messages, &tools)).await;
            let (head, body) = requests.recv_timeout(Duration::from_secs(2)).expect("one request");
            assert!(head.starts_with("POST /responses "), "{head}");
            assert_eq!(
                body,
                String::from_utf8(want).expect("UTF-8"),
                "{cache_key:?} {tool_calls_off}"
            );
        }
    }

    async fn collect(backend: &OpenAiBackend, messages: &[Arc<Message>]) -> Turn {
        sent(backend, request("", messages, &[])).await.1.expect("this fixture ends its reply")
    }

    fn recorded_body(requests: &std::sync::mpsc::Receiver<(String, String)>) -> serde_json::Value {
        let (_, body) = requests.recv_timeout(Duration::from_secs(2)).expect("one request");
        serde_json::from_str(&body).expect("a JSON body")
    }

    async fn sent_input(messages: &[Arc<Message>]) -> (Vec<serde_json::Value>, serde_json::Value) {
        let (url, requests) = test_endpoints::records_requests();
        let backend = pointed_at(url, impatient());
        let _ = sent(&backend, request("", messages, &[read_file_tool()])).await;
        let body = recorded_body(&requests);
        (body["input"].as_array().expect("an input list").clone(), body)
    }

    fn reply_of(turn: &Turn) -> Arc<Message> {
        Arc::new(Message::Reply(turn.reply().expect("the turn said something")))
    }

    fn read_result() -> Arc<Message> {
        let result = UserPart::Result {
            call_id: "call_1".into(),
            name: "read_file".into(),
            text: "hello".into(),
            is_error: false,
        };
        Arc::new(Message::User(UserMessage { author: Author::User, parts: vec![result] }))
    }

    fn streamed_output(sse: &str) -> Vec<serde_json::Value> {
        let completed = sse
            .split("data: ")
            .filter_map(|event| serde_json::from_str::<serde_json::Value>(event.trim()).ok())
            .find(|event| event["type"] == "response.completed")
            .expect("the fixture completes");
        completed["response"]["output"].as_array().expect("an output list").clone()
    }

    #[tokio::test]
    async fn every_item_of_a_reply_is_replayed_verbatim_and_its_encrypted_reasoning_precedes_its_call(
    ) {
        let url = test_endpoints::answers_with_sse(test_endpoints::REASONING_THEN_CALL_SSE);
        let backend = pointed_at(url, impatient());
        let first = collect(&backend, &said("read a.txt")).await;

        let messages = [said("read a.txt"), vec![reply_of(&first), read_result()]].concat();
        let (input, body) = sent_input(&messages).await;

        assert_eq!(body["include"], serde_json::json!(["reasoning.encrypted_content"]), "{body}");
        let output = streamed_output(test_endpoints::REASONING_THEN_CALL_SSE);
        assert_eq!(
            input[1..1 + output.len()],
            output[..],
            "the reply goes back as it came: {body}"
        );
        let at = |kind: &str| input.iter().position(|item| item["type"] == kind);
        assert!(at("reasoning") < at("function_call"), "reasoning precedes its call: {body}");
    }

    #[tokio::test]
    async fn deepseek_reasoning_replays_as_its_plaintext_on_every_later_request_and_never_as_its_handle(
    ) {
        let url =
            test_endpoints::answers_with_sse(test_endpoints::DEEPSEEK_REASONING_THEN_CALL_SSE);
        let backend = pointed_at(url, impatient());
        let turn = collect(&backend, &said("read a.txt")).await;

        let mut messages = [said("read a.txt"), vec![reply_of(&turn), read_result()]].concat();
        let mut inputs = Vec::new();
        for _ in 0..2 {
            inputs.push(sent_input(&messages).await.0);
            messages.push(Arc::new(Message::Reply(Reply::said("m", "it says hello"))));
            messages.push(Arc::new(Message::user("thanks")));
        }

        let input = &inputs[0];
        let at = |kind: &str| input.iter().position(|item| item["type"] == kind);
        let reasoning = at("reasoning").expect("the reasoning item is replayed");
        assert_eq!(
            input[reasoning],
            serde_json::json!({
                "type": "reasoning",
                "id": "8f0c1d2e-3b4a-4c5d-9e6f-708192a3b4c5",
                "summary": [{"type": "summary_text", "text": "I should read the file."}],
                "content": [{"type": "reasoning_text", "text": "I should read the file."}],
            })
        );
        let call = at("function_call").expect("the call is replayed");
        assert!(reasoning < call, "reasoning precedes its call: {input:?}");
        assert_eq!(
            inputs[1][..input.len()],
            input[..],
            "a later request starts with the same items"
        );
    }

    #[tokio::test]
    async fn an_endpoint_that_accepts_and_never_answers_fails_at_the_read_timeout() {
        let backend = pointed_at(test_endpoints::accepts_and_stays_silent(), impatient());
        let started = Instant::now();
        let (_, ended) = drain_live(&backend).await;
        assert_eq!(ended.expect_err("silence is no answer").cause(), Cause::Connect);
        let elapsed = started.elapsed();
        assert!(elapsed < Duration::from_secs(1), "the read timeout fires first: {elapsed:?}");
    }

    #[tokio::test]
    async fn keepalives_alone_do_not_reset_the_idle_timer_so_a_dead_upstream_times_out() {
        let endpoint = test_endpoints::trickles_sse_keepalives(Duration::from_millis(100), 12);
        let backend = pointed_at(endpoint, HttpTimeouts::default()).idle_for(IDLE);
        let started = Instant::now();
        let (live, ended) = drain_live(&backend).await;
        let err = ended.expect_err("keepalives are no answer");
        assert_eq!(err.cause(), Cause::Timeout);
        assert_eq!(err.to_string(), format!("completion request failed: {SILENT_FOR}{IDLE:?}"));
        assert!(started.elapsed() < Duration::from_millis(1200), "the idle timer bounds it");
        assert!(live.is_empty(), "{live:?}");
    }

    fn trickles_sse_text(gap: Duration, beats: usize) -> String {
        use std::io::{Read, Write};
        let (listener, url) = test_endpoints::loopback();
        std::thread::spawn(move || {
            let Some(Ok(mut stream)) = listener.incoming().next() else { return };
            test_endpoints::read_head(&mut stream);
            let _ = stream.write_all(SSE_HEADERS);
            for _ in 0..beats {
                std::thread::sleep(gap);
                let _ = stream.write_all(TEXT_THEN_NOTHING_SSE.as_bytes());
            }
            let _ = stream.write_all(COMPLETED_SSE.as_bytes());
            let _ = stream.shutdown(std::net::Shutdown::Write);
            let _ = stream.read_to_end(&mut Vec::new());
        });
        url
    }

    #[tokio::test]
    async fn a_data_frame_resets_the_idle_timer_so_a_slow_but_live_answer_completes() {
        let backend =
            pointed_at(trickles_sse_text(Duration::from_millis(100), 6), HttpTimeouts::default())
                .idle_for(IDLE);
        let started = Instant::now();
        let (live, ended) = drain_live(&backend).await;
        assert!(ended.is_ok(), "a gap timeout must not cut a slow but live answer: {ended:?}");
        assert!(started.elapsed() > Duration::from_millis(500), "the trickle outlasts {IDLE:?}");
        let texts = live.iter().filter(|item| **item == Live::Text("par".into())).count();
        assert_eq!(texts, 6, "{live:?}");
    }

    #[tokio::test]
    async fn a_line_past_the_frame_cap_fails_the_stream_as_a_broken_connection() {
        let backend =
            pointed_at(test_endpoints::answers_with_sse(TEXT_THEN_NOTHING_SSE), impatient())
                .frames_capped_at(16);
        let (live, ended) = drain_live(&backend).await;
        assert!(live.is_empty(), "{live:?}");
        let err = ended.expect_err("an oversized line is no turn");
        assert_eq!(err.cause(), Cause::Connect);
        assert_eq!(err.to_string(), format!("completion request failed: {OVERSIZED}16{BYTES}"));
    }

    #[tokio::test]
    async fn silence_past_the_idle_timer_fails_with_a_timeout() {
        let endpoint = test_endpoints::accepts_and_stays_silent();
        let backend = pointed_at(endpoint, HttpTimeouts::default()).idle_for(IDLE);
        let started = Instant::now();
        let (_, ended) = drain_live(&backend).await;
        assert_eq!(ended.expect_err("silence is no answer").cause(), Cause::Timeout);
        assert!(started.elapsed() < Duration::from_secs(2), "the idle timer bounds it");
    }

    #[tokio::test]
    async fn silence_after_the_headers_fails_with_a_timeout_after_the_text_that_came() {
        let endpoint = test_endpoints::answers_and_stays_silent(TEXT_THEN_NOTHING_SSE);
        let backend = pointed_at(endpoint, HttpTimeouts::default()).idle_for(IDLE);
        let (live, ended) = drain_live(&backend).await;
        assert!(live.contains(&Live::Text("par".into())), "{live:?}");
        assert_eq!(ended.expect_err("silence is no answer").cause(), Cause::Timeout);
    }

    #[tokio::test]
    async fn a_stream_cut_after_partial_text_fails_as_a_broken_connection_after_the_text_went_live()
    {
        let backend =
            pointed_at(test_endpoints::answers_with_sse(TEXT_THEN_NOTHING_SSE), impatient());
        let (live, ended) = drain_live(&backend).await;
        assert!(live.contains(&Live::Text("par".into())), "{live:?}");
        assert_eq!(ended.expect_err("no terminal event, no turn").cause(), Cause::Connect);
    }

    #[tokio::test]
    async fn a_failed_status_is_classified_from_its_status_retry_after_and_body() {
        let endpoint = test_endpoints::answers_with(
            b"HTTP/1.1 429 Too Many Requests\r\nretry-after: 7\r\ncontent-type: application/json\r\nconnection: close\r\n\r\n",
            r#"{"error":{"message":"slow down"}}"#,
        );
        let (live, ended) = drain_live(&pointed_at(endpoint, impatient())).await;
        assert!(live.is_empty(), "{live:?}");
        let err = ended.expect_err("a 429 is no turn");
        assert_eq!(err.cause(), Cause::Transient { retry_after: Some(Duration::from_secs(7)) });
        assert!(err.to_string().contains("HTTP 429"), "{err}");
        assert!(err.retry_reason().contains("slow down"), "{}", err.retry_reason());
    }

    #[tokio::test]
    async fn a_success_that_is_not_an_event_stream_is_a_permanent_failure_naming_its_content_type()
    {
        let endpoint = test_endpoints::answers_with(
            b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close\r\n\r\n",
            r#"{"output":[]}"#,
        );
        let (_, ended) = drain_live(&pointed_at(endpoint, impatient())).await;
        let err = ended.expect_err("a JSON reply is no stream");
        assert_eq!(err.cause(), Cause::InvalidRequest);
        assert!(err.retry_reason().contains("application/json"), "{}", err.retry_reason());
    }

    #[tokio::test]
    async fn a_success_whose_body_is_an_error_instead_of_a_stream_is_classified_by_that_error() {
        let endpoint = test_endpoints::answers_with(
            b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close\r\n\r\n",
            r#"{"error":{"code":"rate_limit_exceeded","message":"Please try again in 2s."}}"#,
        );
        let (_, ended) = drain_live(&pointed_at(endpoint, impatient())).await;
        let err = ended.expect_err("an error body is no stream");
        assert_eq!(err.cause(), Cause::Transient { retry_after: Some(Duration::from_secs(2)) });
        assert!(err.retry_reason().contains("Please try again in 2s."), "{}", err.retry_reason());
    }

    #[tokio::test]
    async fn a_success_that_is_a_web_page_names_its_content_type_and_its_title() {
        let endpoint = test_endpoints::answers_with(
            b"HTTP/1.1 200 OK\r\ncontent-type: text/html\r\nconnection: close\r\n\r\n",
            "<html><head><title>Sign in to the proxy</title></head></html>",
        );
        let (_, ended) = drain_live(&pointed_at(endpoint, impatient())).await;
        let err = ended.expect_err("a web page is no stream");
        assert_eq!(err.cause(), Cause::InvalidRequest);
        let reason = err.retry_reason();
        assert!(
            reason.contains("text/html") && reason.contains("Sign in to the proxy"),
            "{reason}"
        );
    }

    #[tokio::test]
    async fn an_empty_history_is_refused_before_any_request() {
        let (url, requests) = test_endpoints::records_requests();
        let backend = pointed_at(url, impatient());
        match backend.stream(request("", &[], &[])).await.err() {
            Some(BackendError::Completion { msg, cause, .. }) => {
                assert_eq!((msg.as_str(), cause), (EMPTY_HISTORY, Cause::InvalidRequest));
            }
            other => panic!("an empty history is a permanent completion error, got {other:?}"),
        }
        assert!(requests.recv_timeout(Duration::from_millis(200)).is_err(), "nothing was sent");
    }

    #[tokio::test]
    async fn an_endpoint_with_nobody_listening_fails_within_the_connect_timeout() {
        let backend = pointed_at(test_endpoints::nobody_listening(), impatient());
        let started = Instant::now();
        let err = drain_live(&backend).await.1.expect_err("nobody answers");
        let elapsed = started.elapsed();
        assert_eq!(err.cause(), Cause::Connect);
        let reason = err.retry_reason();
        assert!(reason.to_ascii_lowercase().contains("refused"), "the root cause: {reason}");
        assert!(elapsed < Duration::from_secs(1), "the connect timeout bounds it: {elapsed:?}");
    }
}
