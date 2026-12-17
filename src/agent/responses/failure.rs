use std::ops::RangeInclusive;
use std::time::Duration;

use chrono::{DateTime, Utc};
use reqwest::header::HeaderMap;
use serde_json::Value;

use crate::agent::error::BackendError;
use crate::agent::retry::{
    looks_like_image_invalid, looks_like_image_rejected, Cause, QUOTA_EXHAUSTED_REASON,
};

const PAYLOAD_TOO_LARGE: u16 = 413;
const TOO_MANY_REQUESTS: u16 = 429;
const PAYMENT_REQUIRED: u16 = 402;
const FORBIDDEN: u16 = 403;

const CONTEXT_LENGTH_EXCEEDED: &str = "context_length_exceeded";
const QUOTA_CODES: &[&str] = &[
    "insufficient_quota",
    "credit_balance_exhausted",
    "organization_spend_limit_exceeded",
    "project_spend_limit_exceeded",
];
const REFUSAL_CODES: &[&str] = &["content_policy_violation"];

const OVERFLOW_PHRASES: &[&str] = &[
    "context length",
    "context window",
    "context size",
    "prompt is too long",
    "input is too long",
];
const RATE_LIMIT_PHRASES: &[&str] = &["rate limit"];

const RETRY_AFTER: &str = "retry-after";
const BODY_WAIT_MARKER: &str = "try again in";
const WAIT_UNITS: &[(&str, f64)] = &[("h", 3600.0), ("m", 60.0), ("s", 1.0), ("ms", 0.001)];

const STATUS_KEYS: &[&str] = &["status_code", "status", "code"];
const STATUS_RANGE: RangeInclusive<u64> = 100..=599;

const ERROR_KEY: &str = "error";
const RESPONSE_ERROR_POINTER: &str = "/response/error";
const TYPE_KEY: &str = "type";
const MESSAGE_KEY: &str = "message";
const ERROR_TYPE: &str = "error";
const NESTED_CODE_KEYS: &[&str] = &["code", "status", "type"];
const LABEL_KEYS: &[&str] = &["code", "type"];
const INVALID_LABEL_PREFIX: &str = "invalid_";
const RATE_LIMIT_LABEL_PREFIX: &str = "rate_limit";
const BAD_REQUEST: u16 = 400;
const ROOT_CODE_KEYS: &[&str] = &["code"];

const EMPTY_BODY: &str = "empty body";
const ENDED_AS: &str = "the response ended as ";

const HTML_PREFIXES: &[&str] = &["<!doctype html", "<html"];
const TITLE_OPEN: &str = "<title";
const TITLE_CLOSE: &str = "</title";
const TAG_END: char = '>';
const HTML_NOTE: &str = "HTML page";
const HTML_EXCERPT_CHARS: usize = 200;

pub(crate) fn from_status(status: u16, headers: &HeaderMap, body: &str) -> BackendError {
    from_status_at(status, headers, body, Utc::now())
}

fn from_status_at(
    status: u16,
    headers: &HeaderMap,
    body: &str,
    now: DateTime<Utc>,
) -> BackendError {
    let body = body.trim();
    let doc = serde_json::from_str::<Value>(body).ok();
    let code = doc.as_ref().and_then(error_code);
    let wait = || retry_wait(headers, body, now);
    let cause =
        evidence_cause(Some(status), code, body).unwrap_or_else(|| {
            match is_firewall_block(status, body, doc.is_some()) {
                true => Cause::Transient { retry_after: wait() },
                false => status_cause(status, code, body, wait),
            }
        });
    let line = status_line(status);
    let (detail, brief) = match body.is_empty() {
        true => (reason_of(status).unwrap_or(EMPTY_BODY).to_string(), line),
        false => {
            let detail = html_note(body).unwrap_or_else(|| body.to_string());
            let brief = format!("{line}: {detail}");
            (detail, brief)
        }
    };
    completion(format!("HTTP {status}: {detail}"), cause, brief)
}

pub(crate) fn from_stream_payload(payload: &Value) -> BackendError {
    let text = payload.to_string();
    let told = error_object(payload).map_or_else(|| text.clone(), |(error, _)| error.to_string());
    let cause = payload_cause(payload, &told);
    let summary = summary_of(payload).unwrap_or(text);
    completion(summary.clone(), cause, summary)
}

pub(crate) fn from_ended_response(payload: &Value, status: &str) -> BackendError {
    if summary_of(payload).is_some() {
        return from_stream_payload(payload);
    }
    let told = error_object(payload).map(|(error, _)| error.to_string()).unwrap_or_default();
    let cause = payload_cause(payload, &told);
    let msg = match error_code(payload) {
        Some(code) => format!("{ENDED_AS}{status}: {code}"),
        None => format!("{ENDED_AS}{status}"),
    };
    completion(msg.clone(), cause, msg)
}

pub(crate) fn from_unstreamed(stated: String, body: &str) -> BackendError {
    let body = body.trim();
    let doc = serde_json::from_str::<Value>(body).ok();
    if let Some(doc) = doc.filter(|doc| summary_of(doc).is_some()) {
        return from_stream_payload(&doc);
    }
    let msg = match body.is_empty() {
        true => stated,
        false => {
            let excerpt =
                || collapse_whitespace(&body.chars().take(HTML_EXCERPT_CHARS).collect::<String>());
            format!("{stated}: {}", html_note(body).unwrap_or_else(excerpt))
        }
    };
    completion(msg.clone(), Cause::InvalidRequest, msg)
}

fn payload_cause(payload: &Value, text: &str) -> Cause {
    let status = status_in(payload);
    let code = error_code(payload);
    if let Some(cause) = evidence_cause(status, code, text) {
        return cause;
    }
    if let Some(cause) = code_cause(code) {
        return cause;
    }
    match status.or_else(|| implied_status(payload)) {
        Some(status) => status_cause(status, code, text, || hinted_wait(text)),
        None => Cause::Transient { retry_after: None },
    }
}

fn code_cause(code: Option<&str>) -> Option<Cause> {
    let named = |codes: &[&str]| code.is_some_and(|code| codes.contains(&code));
    if named(QUOTA_CODES) {
        Some(Cause::QuotaExhausted)
    } else if named(REFUSAL_CODES) {
        Some(Cause::InvalidRequest)
    } else {
        None
    }
}

fn implied_status(doc: &Value) -> Option<u16> {
    let (error, _) = error_object(doc)?;
    let labels: Vec<&str> = LABEL_KEYS.iter().filter_map(|key| error.get(key)?.as_str()).collect();
    let labelled = |prefix: &str| labels.iter().any(|label| label.starts_with(prefix));
    if labelled(INVALID_LABEL_PREFIX) {
        Some(BAD_REQUEST)
    } else if labelled(RATE_LIMIT_LABEL_PREFIX) {
        Some(TOO_MANY_REQUESTS)
    } else {
        None
    }
}

pub(crate) fn from_transport(err: &reqwest::Error) -> BackendError {
    let cause = match err.is_builder() {
        true => Cause::InvalidRequest,
        false => Cause::Connect,
    };
    let root = root_cause(err);
    let shown = err.to_string();
    let msg = match shown.contains(&root) {
        true => shown,
        false => format!("{shown}: {root}"),
    };
    completion(msg, cause, root)
}

fn completion(msg: String, cause: Cause, brief: String) -> BackendError {
    let msg = match cause {
        Cause::QuotaExhausted => format!("{QUOTA_EXHAUSTED_REASON}: {msg}"),
        _ => msg,
    };
    BackendError::completion(msg, cause).with_brief(brief)
}

fn is_firewall_block(status: u16, body: &str, is_json: bool) -> bool {
    status == FORBIDDEN && !body.is_empty() && !is_json
}

fn html_note(body: &str) -> Option<String> {
    let lower = body.to_ascii_lowercase();
    if !HTML_PREFIXES.iter().any(|prefix| lower.starts_with(prefix)) {
        return None;
    }
    let shown = title_of(body, &lower).unwrap_or_else(|| {
        collapse_whitespace(&body.chars().take(HTML_EXCERPT_CHARS).collect::<String>())
    });
    Some(format!("{HTML_NOTE}: {shown}"))
}

fn title_of(body: &str, lower: &str) -> Option<String> {
    let open = lower.find(TITLE_OPEN)?;
    let start = open + lower[open..].find(TAG_END)? + TAG_END.len_utf8();
    let end = start + lower[start..].find(TITLE_CLOSE)?;
    Some(collapse_whitespace(&body[start..end])).filter(|title| !title.is_empty())
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn evidence_cause(status: Option<u16>, code: Option<&str>, text: &str) -> Option<Cause> {
    if status == Some(PAYLOAD_TOO_LARGE) {
        return Some(Cause::RequestTooLarge);
    }
    says_context_overflow(status, code, text).then_some(Cause::ContextOverflow)
}

fn status_cause(
    status: u16,
    code: Option<&str>,
    text: &str,
    wait: impl FnOnce() -> Option<Duration>,
) -> Cause {
    match status {
        BAD_REQUEST if looks_like_image_invalid(text) => Cause::ImageInvalid,
        BAD_REQUEST if looks_like_image_rejected(text) => Cause::ImageRejected,
        PAYMENT_REQUIRED => Cause::QuotaExhausted,
        401 | 403 => Cause::AuthFailed,
        408 => Cause::Timeout,
        TOO_MANY_REQUESTS => {
            code_cause(code).unwrap_or_else(|| Cause::Transient { retry_after: wait() })
        }
        500..=599 => Cause::Transient { retry_after: wait() },
        _ => Cause::InvalidRequest,
    }
}

fn says_context_overflow(status: Option<u16>, code: Option<&str>, text: &str) -> bool {
    if code == Some(CONTEXT_LENGTH_EXCEEDED) {
        return true;
    }
    if status == Some(TOO_MANY_REQUESTS) {
        return false;
    }
    let text = text.to_ascii_lowercase();
    names_any(&text, OVERFLOW_PHRASES) && !names_any(&text, RATE_LIMIT_PHRASES)
}

fn names_any(text: &str, phrases: &[&str]) -> bool {
    phrases.iter().any(|phrase| text.contains(phrase))
}

fn error_object(doc: &Value) -> Option<(&Value, &'static [&'static str])> {
    let object = |value: &&Value| value.is_object();
    let nested = doc.pointer(RESPONSE_ERROR_POINTER).filter(object);
    match nested.or_else(|| doc.get(ERROR_KEY).filter(object)) {
        Some(error) => Some((error, NESTED_CODE_KEYS)),
        None => (doc.get(TYPE_KEY).and_then(Value::as_str) == Some(ERROR_TYPE))
            .then_some((doc, ROOT_CODE_KEYS)),
    }
}

fn error_code(doc: &Value) -> Option<&str> {
    let (error, keys) = error_object(doc)?;
    keys.iter().find_map(|key| error.get(key)?.as_str().filter(|code| !code.is_empty()))
}

fn summary_of(doc: &Value) -> Option<String> {
    let message = match error_object(doc) {
        Some((error, _)) => error.get(MESSAGE_KEY)?.as_str()?,
        None => doc.get(ERROR_KEY)?.as_str()?,
    };
    let message = message.trim();
    if message.is_empty() {
        return None;
    }
    Some(match error_code(doc) {
        Some(code) => format!("{code}: {message}"),
        None => message.to_string(),
    })
}

fn status_in(doc: &Value) -> Option<u16> {
    let status_of = |value: &Value| {
        STATUS_KEYS.iter().find_map(|key| {
            let code = value.get(key)?.as_u64()?;
            u16::try_from(code).ok().filter(|_| STATUS_RANGE.contains(&code))
        })
    };
    status_of(doc).or_else(|| doc.get(ERROR_KEY).and_then(status_of))
}

fn reason_of(status: u16) -> Option<&'static str> {
    reqwest::StatusCode::from_u16(status).ok()?.canonical_reason()
}

fn status_line(status: u16) -> String {
    match reason_of(status) {
        Some(reason) => format!("{status} {reason}"),
        None => status.to_string(),
    }
}

fn retry_wait(headers: &HeaderMap, body: &str, now: DateTime<Utc>) -> Option<Duration> {
    let header = headers.get(RETRY_AFTER).and_then(|value| value.to_str().ok()).map(str::trim);
    header
        .and_then(|value| seconds(value.parse().ok()?))
        .or_else(|| header.and_then(|date| wait_until(date, now)))
        .or_else(|| hinted_wait(body))
}

fn wait_until(date: &str, now: DateTime<Utc>) -> Option<Duration> {
    let at = DateTime::parse_from_rfc2822(date).ok()?.with_timezone(&Utc);
    Some((at - now).to_std().unwrap_or(Duration::ZERO))
}

fn hinted_wait(body: &str) -> Option<Duration> {
    let body = body.to_ascii_lowercase();
    let after = &body[body.find(BODY_WAIT_MARKER)? + BODY_WAIT_MARKER.len()..];
    wait_in(after.trim_start())
}

fn wait_in(text: &str) -> Option<Duration> {
    let mut rest = text;
    let mut total = 0.0;
    loop {
        let end = rest.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(rest.len());
        let amount: f64 = rest[..end].parse().ok()?;
        let unit = rest[end..].trim_start();
        let unit_end = unit.find(|c: char| !c.is_ascii_alphabetic()).unwrap_or(unit.len());
        let (_, scale) = WAIT_UNITS.iter().find(|(name, _)| *name == &unit[..unit_end])?;
        total += amount * scale;
        rest = &unit[unit_end..];
        if !rest.starts_with(|c: char| c.is_ascii_digit()) {
            return seconds(total);
        }
    }
}

fn seconds(secs: f64) -> Option<Duration> {
    Duration::try_from_secs_f64(secs).ok()
}

fn root_cause(err: &(dyn std::error::Error + 'static)) -> String {
    std::iter::successors(Some(err), |err| err.source())
        .last()
        .map_or_else(String::new, ToString::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::HeaderValue;
    use serde_json::json;

    fn http(status: u16, body: &str) -> BackendError {
        from_status(status, &HeaderMap::new(), body)
    }

    fn http_cause_of(status: u16, body: &str) -> Cause {
        http(status, body).cause()
    }

    fn headers_with(name: &'static str, value: &'static str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(name, HeaderValue::from_static(value));
        headers
    }

    fn slow_down_with_retry_after(status: u16) -> BackendError {
        from_status(status, &headers_with(RETRY_AFTER, "7"), r#"{"error":"slow down"}"#)
    }

    fn payload(text: &str) -> Value {
        serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.to_string()))
    }

    fn payload_cause_of(text: &str) -> Cause {
        from_stream_payload(&payload(text)).cause()
    }

    fn message_of(err: &BackendError) -> &str {
        match err {
            BackendError::Completion { msg, .. } => msg,
            other => panic!("a classified failure is a completion failure, got {other:?}"),
        }
    }

    const NOW: &str = "Wed, 21 Oct 2026 07:27:30 GMT";

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc2822(NOW).expect("the fixture date parses").with_timezone(&Utc)
    }

    async fn refused() -> reqwest::Error {
        crate::agent::backend_factory::install_tls_provider();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a loopback port");
        let port = listener.local_addr().expect("a bound address").port();
        drop(listener);
        reqwest::Client::new()
            .get(format!("http://127.0.0.1:{port}/v1/responses"))
            .send()
            .await
            .expect_err("nothing listens on a closed port")
    }

    async fn unbuildable() -> reqwest::Error {
        crate::agent::backend_factory::install_tls_provider();
        reqwest::Client::new().get("not a url").send().await.expect_err("the url is invalid")
    }

    #[test]
    fn a_retry_reason_names_the_status_and_body() {
        let cases = [
            ("gateway 502", http(502, "error code: 502"), "502 Bad Gateway: error code: 502"),
            ("status without a body", http(503, "  "), "503 Service Unavailable"),
        ];
        for (name, err, want) in cases {
            assert_eq!(err.retry_reason(), want, "{name}");
        }
    }

    #[tokio::test]
    async fn a_refused_connection_is_a_connect_failure_whose_retry_reason_is_the_root_cause() {
        let err = from_transport(&refused().await);
        assert_eq!(err.cause(), Cause::Connect);
        let reason = err.retry_reason().to_ascii_lowercase();
        assert!(reason.contains("refused"), "{reason}");
        assert!(!reason.contains("error sending request"), "{reason}");
    }

    #[tokio::test]
    async fn a_transport_failure_message_ends_with_the_root_cause_its_retry_reason_names() {
        let err = from_transport(&refused().await);
        let msg = err.to_string();
        assert!(msg.starts_with("completion request failed: error sending request"), "{msg}");
        assert!(msg.ends_with(&err.retry_reason()), "{msg}");
        assert_eq!(msg.lines().count(), 1, "{msg}");
    }

    #[tokio::test]
    async fn a_request_that_cannot_be_built_is_permanent() {
        assert_eq!(from_transport(&unbuildable().await).cause(), Cause::InvalidRequest);
    }

    #[test]
    fn a_429_is_a_permanent_quota_failure_only_when_its_machine_code_is_insufficient_quota() {
        let table = [
            (
                r#"{"error":{"code":"insufficient_quota","type":"insufficient_quota"}}"#,
                Cause::QuotaExhausted,
            ),
            (r#"{"error":{"code":null,"type":"insufficient_quota"}}"#, Cause::QuotaExhausted),
            (r#"{"error":{"code":"insufficient_quota"}}"#, Cause::QuotaExhausted),
            (r#"{"error":{"code":429,"type":"insufficient_quota"}}"#, Cause::QuotaExhausted),
            (
                r#"{"error":{"code":"rate_limit_exceeded","type":"requests"}}"#,
                Cause::Transient { retry_after: None },
            ),
            (
                r#"{"error":{"code":"rate_limit_exceeded","type":"insufficient_quota"}}"#,
                Cause::Transient { retry_after: None },
            ),
            (r#"{"error":"insufficient_quota"}"#, Cause::Transient { retry_after: None }),
            ("insufficient_quota", Cause::Transient { retry_after: None }),
        ];
        for (body, want) in table {
            assert_eq!(http_cause_of(429, body), want, "{body}");
        }
        assert!(Cause::QuotaExhausted.is_permanent());
    }

    #[test]
    fn insufficient_quota_on_a_status_other_than_429_keeps_its_status_cause() {
        let body = r#"{"error":{"code":"insufficient_quota"}}"#;
        assert_eq!(http_cause_of(400, body), Cause::InvalidRequest);
        assert_eq!(http_cause_of(500, body), Cause::Transient { retry_after: None });
    }

    #[test]
    fn a_402_is_a_quota_failure_whatever_its_body_says_and_is_never_retried() {
        let body = r#"{"error":{"message":"Insufficient Balance","type":"insufficient_balance_error","param":null,"code":"invalid_request_error"}}"#;
        let err = http(402, body);
        assert_eq!(err.cause(), Cause::QuotaExhausted);
        assert!(err.cause().is_permanent());
        let msg = err.to_string();
        assert!(msg.contains("quota") && msg.contains("billing"), "{msg}");
        assert!(msg.contains("HTTP 402"), "{msg}");
    }

    #[test]
    fn a_body_asking_to_try_again_later_carries_that_wait_into_the_cause() {
        let body = r#"{"error":{"message":"Rate limit reached for gpt-4o. Please try again in 1.5s.","type":"requests"}}"#;
        assert_eq!(
            http_cause_of(429, body),
            Cause::Transient { retry_after: Some(Duration::from_millis(1500)) }
        );
    }

    #[test]
    fn every_retryable_server_status_carries_its_retry_after_and_a_client_error_ignores_it() {
        let hint = Some(Duration::from_secs(7));
        let table = [
            (400, Cause::InvalidRequest),
            (429, Cause::Transient { retry_after: hint }),
            (503, Cause::Transient { retry_after: hint }),
            (500, Cause::Transient { retry_after: hint }),
            (502, Cause::Transient { retry_after: hint }),
            (504, Cause::Transient { retry_after: hint }),
        ];
        for (code, want) in table {
            assert_eq!(slow_down_with_retry_after(code).cause(), want, "HTTP {code}");
        }
    }

    #[test]
    fn status_codes_map_to_causes() {
        let table = [
            (429, Cause::Transient { retry_after: None }),
            (401, Cause::AuthFailed),
            (402, Cause::QuotaExhausted),
            (403, Cause::AuthFailed),
            (408, Cause::Timeout),
            (504, Cause::Transient { retry_after: None }),
            (503, Cause::Transient { retry_after: None }),
            (500, Cause::Transient { retry_after: None }),
            (502, Cause::Transient { retry_after: None }),
            (599, Cause::Transient { retry_after: None }),
            (400, Cause::InvalidRequest),
            (404, Cause::InvalidRequest),
            (422, Cause::InvalidRequest),
            (413, Cause::RequestTooLarge),
        ];
        for (code, want) in table {
            assert_eq!(http_cause_of(code, r#"{"error":"slow down"}"#), want, "HTTP {code}");
        }
    }

    #[test]
    fn only_a_400_whose_wording_blames_the_image_asks_for_the_image_rescue() {
        let image = r#"{"error":"this model does not support image input"}"#;
        assert_eq!(http_cause_of(400, image), Cause::ImageRejected);
        assert_eq!(http_cause_of(500, image), Cause::Transient { retry_after: None });
        let overflow = r#"{"error":"prompt is too long: 210000 tokens > 200000 maximum"}"#;
        assert_eq!(http_cause_of(400, overflow), Cause::ContextOverflow);
    }

    #[test]
    fn a_400_that_calls_the_image_data_broken_asks_for_the_image_rescue_without_blaming_the_model()
    {
        let table = [
            (
                400,
                r#"{"error":{"message":"Invalid content: The image data you provided does not represent a valid image. Please check your input and try again.","type":"invalid_request_error","param":"input","code":"invalid_value"}}"#,
                Cause::ImageInvalid,
            ),
            (
                500,
                r#"{"error":"The image data you provided does not represent a valid image."}"#,
                Cause::Transient { retry_after: None },
            ),
            (
                400,
                r#"{"error":{"message":"Invalid 'tools[0].parameters': invalid image_url schema","code":"invalid_function_parameters"}}"#,
                Cause::InvalidRequest,
            ),
            (
                400,
                r#"{"error":"You uploaded an unsupported image. Supported formats: png, jpeg, gif, webp."}"#,
                Cause::ImageRejected,
            ),
            (
                400,
                r#"{"error":"prompt is too long: 210000 tokens > 200000 maximum"}"#,
                Cause::ContextOverflow,
            ),
        ];
        for (status, body, want) in table {
            assert_eq!(http_cause_of(status, body), want, "HTTP {status}: {body}");
        }
        let streamed = r#"{"type":"response.failed","response":{"error":{"code":"invalid_value","message":"The image data you provided does not represent a valid image."}}}"#;
        assert_eq!(payload_cause_of(streamed), Cause::ImageInvalid);
    }

    #[test]
    fn every_provider_wording_for_a_full_context_window_asks_for_compaction_even_behind_a_server_error_but_never_behind_a_rate_limit(
    ) {
        let table = [
            (
                400,
                r#"{"error":{"message":"This model's maximum context length is 128000 tokens.","type":"invalid_request_error","code":"context_length_exceeded"}}"#,
                Cause::ContextOverflow,
            ),
            (
                400,
                r#"{"error":{"message":"This model's maximum context length is 128000 tokens. However, your messages resulted in 130000 tokens."}}"#,
                Cause::ContextOverflow,
            ),
            (
                400,
                r#"{"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long: 210000 tokens > 200000 maximum"}}"#,
                Cause::ContextOverflow,
            ),
            (
                400,
                r#"{"error":{"message":"Rate limit exceeded: too many tokens per minute"}}"#,
                Cause::InvalidRequest,
            ),
            (
                429,
                r#"{"error":{"message":"Rate limit reached: too many tokens per minute"}}"#,
                Cause::Transient { retry_after: None },
            ),
            (
                429,
                r#"{"error":{"message":"This model's maximum context length is 128000 tokens."}}"#,
                Cause::Transient { retry_after: None },
            ),
            (
                429,
                r#"{"error":{"message":"Your input exceeds the context window.","code":"context_length_exceeded"}}"#,
                Cause::ContextOverflow,
            ),
            (
                500,
                r#"{"error":{"message":"This model's maximum context length is 128000 tokens."}}"#,
                Cause::ContextOverflow,
            ),
            (
                502,
                r#"{"error":{"message":"upstream: prompt is too long: 210000 tokens > 200000 maximum"}}"#,
                Cause::ContextOverflow,
            ),
            (
                503,
                r#"{"error":{"message":"Rate limit reached: maximum context length"}}"#,
                Cause::Transient { retry_after: None },
            ),
            (
                500,
                r#"{"error":{"message":"internal error"}}"#,
                Cause::Transient { retry_after: None },
            ),
            (400, r#"{"error":{"message":"invalid tool schema"}}"#, Cause::InvalidRequest),
            (
                400,
                r#"{"error":{"message":"Input exceeds the context window of 131,072 tokens"}}"#,
                Cause::ContextOverflow,
            ),
            (
                400,
                r#"{"message":"Input is too long for requested model."}"#,
                Cause::ContextOverflow,
            ),
            (400, r#"{"error":"context length exceeded"}"#, Cause::ContextOverflow),
            (
                400,
                r#"{"error":{"message":"the request exceeds the available context size, try increasing it"}}"#,
                Cause::ContextOverflow,
            ),
        ];
        for (code, body, want) in table {
            assert_eq!(http_cause_of(code, body), want, "HTTP {code}: {body}");
        }
    }

    #[test]
    fn every_overflow_and_rate_limit_phrase_is_lowercase_because_the_text_is_lowercased() {
        for phrase in OVERFLOW_PHRASES.iter().chain(RATE_LIMIT_PHRASES) {
            assert_eq!(*phrase, phrase.to_ascii_lowercase(), "{phrase}");
        }
    }

    #[test]
    fn a_413_is_a_request_size_rejection_whatever_its_wording_so_images_can_go_before_text_is_compacted(
    ) {
        for body in [
            r#"{"error":{"type":"request_too_large","message":"Request exceeds the maximum size"}}"#,
            r#"{"error":{"message":"prompt is too long: 210000 tokens > 200000 maximum"}}"#,
            "request entity too large",
        ] {
            assert_eq!(http_cause_of(413, body), Cause::RequestTooLarge, "{body}");
        }
        assert_eq!(payload_cause_of(r#"{"status":413}"#), Cause::RequestTooLarge);
    }

    const CLOUDFLARE_BLOCK_PAGE: &str = "<!DOCTYPE html>\n<html lang=\"en-US\">\n<head>\n<title>Attention Required!\n  | Cloudflare</title>\n</head>\n<body><h1>Sorry, you have been blocked</h1></body>\n</html>";

    #[test]
    fn a_401_is_an_auth_failure_whatever_its_body_says_and_a_403_only_when_its_body_is_json_or_empty(
    ) {
        let block = Cause::Transient { retry_after: None };
        let table = [
            (401, "no", Cause::AuthFailed),
            (401, "", Cause::AuthFailed),
            (401, r#"{"error":{"code":"rate_limit_exceeded"}}"#, Cause::AuthFailed),
            (401, CLOUDFLARE_BLOCK_PAGE, Cause::AuthFailed),
            (403, "", Cause::AuthFailed),
            (403, "  ", Cause::AuthFailed),
            (403, r#"{"error":{"code":"rate_limit_exceeded"}}"#, Cause::AuthFailed),
            (403, r#""forbidden""#, Cause::AuthFailed),
            (403, "no", block),
            (403, CLOUDFLARE_BLOCK_PAGE, block),
        ];
        for (status, body, want) in table {
            assert_eq!(http_cause_of(status, body), want, "{status} {body}");
        }
    }

    #[test]
    fn a_firewall_block_page_on_a_403_is_retried_after_its_retry_after() {
        let err = from_status(403, &headers_with(RETRY_AFTER, "7"), CLOUDFLARE_BLOCK_PAGE);
        assert_eq!(err.cause(), Cause::Transient { retry_after: Some(Duration::from_secs(7)) });
        assert!(!err.cause().is_permanent());
    }

    #[test]
    fn an_html_failure_body_is_shown_by_its_title_not_its_markup() {
        let err = http(403, CLOUDFLARE_BLOCK_PAGE);
        assert_eq!(message_of(&err), "HTTP 403: HTML page: Attention Required! | Cloudflare");
        assert_eq!(
            err.retry_reason(),
            "403 Forbidden: HTML page: Attention Required! | Cloudflare"
        );
    }

    #[test]
    fn an_html_body_is_noted_by_its_title_or_a_bounded_excerpt_and_other_bodies_are_kept() {
        let long = format!("<html><body>{}</body></html>", "é".repeat(HTML_EXCERPT_CHARS));
        let long_excerpt: String = long.chars().take(HTML_EXCERPT_CHARS).collect();
        let table = [
            (
                "a titled page",
                CLOUDFLARE_BLOCK_PAGE.to_string(),
                Some("HTML page: Attention Required! | Cloudflare".to_string()),
            ),
            (
                "an untitled page",
                "<HTML>\n<body>  blocked\n</body></HTML>".to_string(),
                Some("HTML page: <HTML> <body> blocked </body></HTML>".to_string()),
            ),
            (
                "an empty title",
                "<html><title> </title><body>x</body></html>".to_string(),
                Some("HTML page: <html><title> </title><body>x</body></html>".to_string()),
            ),
            ("a long untitled page", long, Some(format!("HTML page: {long_excerpt}"))),
            ("plain text", "error code: 502".to_string(), None),
            ("json", r#"{"error":"<html>"}"#.to_string(), None),
        ];
        for (name, body, want) in table {
            assert_eq!(html_note(&body), want, "{name}");
        }
    }

    const BIFROST_MID_STREAM_EOF: &str = r#"{"is_bifrost_error":false,"status_code":502,"error":{"error":"unexpected EOF","type":"provider_connection_failed","message":"provider closed the stream before sending a completion marker (upstream connection ended mid-stream)"}}"#;

    #[test]
    fn a_status_less_reply_is_a_mid_stream_drop_taking_its_cause_from_the_body_or_retrying() {
        let table = [
            (BIFROST_MID_STREAM_EOF, Cause::Transient { retry_after: None }),
            (r#"{"status":429}"#, Cause::Transient { retry_after: None }),
            (
                r#"{"error":{"code":429,"message":"slow down"}}"#,
                Cause::Transient { retry_after: None },
            ),
            (r#"{"error":{"status_code":400,"message":"bad field"}}"#, Cause::InvalidRequest),
            (r#"{"code":401}"#, Cause::AuthFailed),
            (r#"{"error":{"status":504}}"#, Cause::Transient { retry_after: None }),
            (r#"{"status_code":503}"#, Cause::Transient { retry_after: None }),
            (
                r#"{"error":{"code":"rate_limit_exceeded","message":"x"}}"#,
                Cause::Transient { retry_after: None },
            ),
            (r#"{"code":12345}"#, Cause::Transient { retry_after: None }),
            ("upstream fell over", Cause::Transient { retry_after: None }),
            (
                r#"{"error":{"code":400,"message":"this model does not support image input"}}"#,
                Cause::ImageRejected,
            ),
            (
                r#"{"error":"prompt is too long: 210000 tokens > 200000 maximum"}"#,
                Cause::ContextOverflow,
            ),
            (
                r#"{"error":{"status_code":413,"message":"request entity too large"}}"#,
                Cause::RequestTooLarge,
            ),
            (
                r#"{"error":{"code":429,"message":"Please try again in 250ms."}}"#,
                Cause::Transient { retry_after: Some(Duration::from_millis(250)) },
            ),
        ];
        for (body, want) in table {
            assert_eq!(payload_cause_of(body), want, "{body}");
        }
    }

    #[test]
    fn a_response_failed_payload_carries_its_code_and_message_into_the_error() {
        let failed = json!({
            "type": "response.failed",
            "sequence_number": 3,
            "response": {
                "id": "resp_1",
                "status": "failed",
                "error": {"code": "server_error", "message": "The server had an error."},
                "output": [],
            },
        });
        let err = from_stream_payload(&failed);
        assert_eq!(err.cause(), Cause::Transient { retry_after: None });
        assert_eq!(message_of(&err), "server_error: The server had an error.");
        assert_eq!(err.retry_reason(), "server_error: The server had an error.");
    }

    #[test]
    fn a_stream_payload_is_summarised_by_its_code_and_message_or_kept_whole() {
        let table = [
            (r#"{"type":"error","code":"x","message":"boom"}"#, "x: boom"),
            (r#"{"type":"error","message":"boom"}"#, "boom"),
            (r#"{"error":"boom"}"#, "boom"),
            (BIFROST_MID_STREAM_EOF, "provider_connection_failed: provider closed the stream before sending a completion marker (upstream connection ended mid-stream)"),
            (r#"{"error":{"code":"x"}}"#, r#"{"error":{"code":"x"}}"#),
        ];
        for (body, want) in table {
            assert_eq!(message_of(&from_stream_payload(&payload(body))), want, "{body}");
        }
    }

    #[test]
    fn an_overload_code_inside_a_200_stream_is_transient() {
        for body in [
            r#"{"type":"error","code":"server_is_overloaded","message":"busy"}"#,
            r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#,
            r#"{"type":"response.failed","response":{"error":{"code":"server_is_overloaded","message":"busy"}}}"#,
        ] {
            assert_eq!(payload_cause_of(body), Cause::Transient { retry_after: None }, "{body}");
        }
    }

    #[test]
    fn a_status_less_stream_failure_takes_the_status_its_code_or_type_implies_and_an_unknown_code_retries(
    ) {
        let hint = Some(Duration::from_secs(20));
        let table = [
            (
                r#"{"type":"response.failed","response":{"error":{"code":"invalid_prompt","message":"flagged"}}}"#,
                Cause::InvalidRequest,
            ),
            (
                r#"{"type":"error","code":"invalid_request_error","message":"bad field"}"#,
                Cause::InvalidRequest,
            ),
            (
                r#"{"type":"error","error":{"type":"invalid_request_error","message":"bad field"}}"#,
                Cause::InvalidRequest,
            ),
            (
                r#"{"type":"error","error":{"code":"unsupported_value","type":"invalid_request_error","message":"bad"}}"#,
                Cause::InvalidRequest,
            ),
            (
                r#"{"type":"response.failed","response":{"error":{"code":"invalid_image","message":"this model does not support image input"}}}"#,
                Cause::ImageRejected,
            ),
            (
                r#"{"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long: 210000 tokens > 200000 maximum"}}"#,
                Cause::ContextOverflow,
            ),
            (
                r#"{"type":"response.failed","response":{"error":{"code":"rate_limit_exceeded","message":"Please try again in 20s."}}}"#,
                Cause::Transient { retry_after: hint },
            ),
            (
                r#"{"type":"error","error":{"type":"rate_limit_error","message":"try again in 20s"}}"#,
                Cause::Transient { retry_after: hint },
            ),
            (
                r#"{"type":"error","code":"rate_limit_exceeded","message":"slow down"}"#,
                Cause::Transient { retry_after: None },
            ),
            (
                r#"{"type":"response.failed","response":{"error":{"code":"nope","message":"try again in 20s"}}}"#,
                Cause::Transient { retry_after: None },
            ),
            (
                r#"{"type":"error","code":"nope","message":"this model does not support image input"}"#,
                Cause::Transient { retry_after: None },
            ),
            (
                r#"{"error":{"status_code":500,"type":"invalid_request_error","message":"x"}}"#,
                Cause::Transient { retry_after: None },
            ),
            (
                r#"{"type":"error","error":{"code":"insufficient_quota","message":"over quota"}}"#,
                Cause::QuotaExhausted,
            ),
        ];
        for (body, want) in table {
            assert_eq!(payload_cause_of(body), want, "{body}");
        }
    }

    #[test]
    fn a_spent_balance_or_a_policy_refusal_inside_a_stream_is_permanent_whatever_its_code_names() {
        let table = [
            ("credit_balance_exhausted", Cause::QuotaExhausted),
            ("organization_spend_limit_exceeded", Cause::QuotaExhausted),
            ("project_spend_limit_exceeded", Cause::QuotaExhausted),
            ("insufficient_quota", Cause::QuotaExhausted),
            ("content_policy_violation", Cause::InvalidRequest),
            ("server_is_overloaded", Cause::Transient { retry_after: None }),
        ];
        for (code, want) in table {
            let body = json!({"type": "response.failed", "response": {"error": {"code": code, "message": "m"}}});
            assert_eq!(from_stream_payload(&body).cause(), want, "{code}");
            assert_eq!(http_cause_of(429, &body["response"].to_string()), want, "429 {code}");
        }
    }

    #[test]
    fn a_failed_response_is_classified_by_its_error_and_never_by_the_instructions_it_echoes() {
        let failed = json!({"type": "response.failed", "response": {
            "status": "failed",
            "instructions": "Keep the context window small. If a prompt is too long, try again in 5s.",
            "error": {"code": "server_error", "message": "The server had an error."},
        }});
        assert_eq!(from_stream_payload(&failed).cause(), Cause::Transient { retry_after: None });
        let limited = json!({"type": "response.failed", "response": {
            "instructions": "try again in 5s",
            "error": {"code": "rate_limit_exceeded", "message": "slow down"},
        }});
        assert_eq!(from_stream_payload(&limited).cause(), Cause::Transient { retry_after: None });
    }

    #[test]
    fn context_length_exceeded_inside_a_stream_is_a_context_overflow() {
        for body in [
            r#"{"type":"response.failed","response":{"error":{"code":"context_length_exceeded","message":"Your input exceeds the context window of this model."}}}"#,
            r#"{"type":"error","code":"context_length_exceeded","message":"too long"}"#,
            r#"{"type":"error","error":{"code":"context_length_exceeded","message":"too long"}}"#,
            r#"{"error":{"code":"context_length_exceeded","status":429}}"#,
        ] {
            assert_eq!(payload_cause_of(body), Cause::ContextOverflow, "{body}");
        }
    }

    #[test]
    fn the_retry_hint_takes_the_first_of_header_seconds_header_date_and_body_wording() {
        let empty = HeaderMap::new();
        let table = [
            ("whole seconds", headers_with(RETRY_AFTER, "7"), "", Some(7000)),
            ("fractional seconds", headers_with(RETRY_AFTER, " 2.5 "), "", Some(2500)),
            ("negative seconds", headers_with(RETRY_AFTER, "-3"), "", None),
            (
                "a date",
                headers_with(RETRY_AFTER, "Wed, 21 Oct 2026 07:28:00 GMT"),
                "",
                Some(30_000),
            ),
            (
                "a past date",
                headers_with(RETRY_AFTER, "Wed, 21 Oct 2026 07:00:00 GMT"),
                "",
                Some(0),
            ),
            (
                "an unreadable header",
                headers_with(RETRY_AFTER, "soon"),
                "try again in 2s",
                Some(2000),
            ),
            (
                "a header before the body",
                headers_with(RETRY_AFTER, "7"),
                "try again in 2s",
                Some(7000),
            ),
            ("try again in milliseconds", empty.clone(), "Try again in 250ms.", Some(250)),
            ("an unknown unit", empty.clone(), "try again in 2 minutes", None),
            ("nothing", empty, "slow down", None),
        ];
        for (name, headers, body, want) in table {
            let got = retry_wait(&headers, body, now());
            assert_eq!(got, want.map(Duration::from_millis), "{name}");
        }
    }

    #[test]
    fn a_go_style_wait_hint_adds_up_its_hours_minutes_seconds_and_milliseconds() {
        let table = [
            ("try again in 6m0s", Some(360_000)),
            ("Please try again in 1h2m3.5s.", Some(3_723_500)),
            ("try again in 2m", Some(120_000)),
            ("try again in 500ms", Some(500)),
            ("Rate limited. Try again in 1m30s, then slow down.", Some(90_000)),
            ("try again in 1.5s.", Some(1_500)),
            ("try again in 2 s", Some(2_000)),
            ("try again in 6m 0s", Some(360_000)),
            ("try again in 1m2x", None),
            ("try again in 2 minutes", None),
            ("try again in 1h.", Some(3_600_000)),
            ("try again in m", None),
        ];
        for (body, want) in table {
            assert_eq!(hinted_wait(body), want.map(Duration::from_millis), "{body}");
        }
    }

    #[test]
    fn the_message_names_the_status_and_its_body_or_reason() {
        let table = [
            (502, "error code: 502", "HTTP 502: error code: 502"),
            (503, " ", "HTTP 503: Service Unavailable"),
            (599, "", "HTTP 599: empty body"),
        ];
        for (status, body, want) in table {
            assert_eq!(message_of(&http(status, body)), want, "{status}");
        }
        assert_eq!(http(599, "x").retry_reason(), "599: x");
    }
}
