use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use serde::Deserialize;

use crate::agent::backend_factory::read_capped;
use crate::agent::config::{ApiKey, Endpoint};

const MAX_MODELS: usize = 512;
const MAX_ID_BYTES: usize = 256;
const MAX_BODY_BYTES: usize = 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(30);
pub const MIN_STATED_WINDOW_TOKENS: u64 = 4_096;
pub const MAX_STATED_WINDOW_TOKENS: u64 = 100_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CatalogError {
    #[error("the provider rejected this API key")]
    Auth,
    #[error("could not reach the provider's model endpoint")]
    Transport,
    #[error("the provider's model endpoint answered in an unexpected shape")]
    Malformed,
    #[error("the provider lists more models than Remex will hold")]
    TooLarge,
    #[error("the provider's model endpoint did not answer in time")]
    Timeout,
}

#[derive(Deserialize)]
struct CompatPage {
    data: Vec<CompatModel>,
}

#[derive(Deserialize)]
struct CompatModel {
    id: String,
    #[serde(default)]
    context_window: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedModel {
    pub id: String,
    pub context_window: Option<u64>,
}

fn stated_window(value: Option<&serde_json::Value>) -> Option<u64> {
    value
        .and_then(serde_json::Value::as_u64)
        .filter(|tokens| (MIN_STATED_WINDOW_TOKENS..=MAX_STATED_WINDOW_TOKENS).contains(tokens))
}

#[derive(Debug, Clone, Default)]
pub struct StatedWindows(Arc<RwLock<HashMap<String, u64>>>);

impl StatedWindows {
    pub fn get(&self, window_key: &str) -> Option<u64> {
        self.0.read().expect("no panic holds this lock").get(window_key).copied()
    }

    pub fn set(&self, window_key: &str, tokens: u64) {
        self.0.write().expect("no panic holds this lock").insert(window_key.to_string(), tokens);
    }

    pub fn record(&self, provider: &str, models: &[ListedModel]) {
        for model in models {
            if let Some(tokens) = model.context_window {
                self.set(&format!("{provider}/{}", model.id), tokens);
            }
        }
    }

    pub fn look_up_in_background(&self, endpoint: &Endpoint) {
        let lookup = endpoint.clone();
        self.spawn_lookup(endpoint.clone(), move || lookup.resolve_key());
    }

    fn spawn_lookup(
        &self,
        endpoint: Endpoint,
        resolve_key: impl FnOnce() -> ApiKey + Send + 'static,
    ) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else { return };
        let windows = self.clone();
        runtime.spawn(async move {
            let key = resolve_key();
            if !key.usable() {
                return;
            }
            let base_url = &endpoint.base_url;
            match fetch_listing(base_url, key.value()).await {
                Ok(models) => windows.record(&endpoint.name, &models),
                Err(e) => crate::dbglog!("agent.context", "{base_url} stated no windows: {e}"),
            }
        });
    }
}

fn check_id_bounds(id: &str) -> Result<(), CatalogError> {
    if id.is_empty() {
        return Err(CatalogError::Malformed);
    }
    if id.len() > MAX_ID_BYTES {
        return Err(CatalogError::TooLarge);
    }
    Ok(())
}

pub fn parse_openai_compat(body: &str) -> Result<Vec<ListedModel>, CatalogError> {
    let page: CompatPage = serde_json::from_str(body).map_err(|_| CatalogError::Malformed)?;
    if page.data.len() > MAX_MODELS {
        return Err(CatalogError::TooLarge);
    }
    page.data
        .into_iter()
        .map(|model| {
            check_id_bounds(&model.id)?;
            let context_window = stated_window(model.context_window.as_ref());
            Ok(ListedModel { id: model.id, context_window })
        })
        .collect()
}

fn build_client() -> Result<reqwest::Client, CatalogError> {
    reqwest::Client::builder().timeout(TIMEOUT).build().map_err(|_| CatalogError::Transport)
}

fn models_url(base_url: &str) -> String {
    format!("{}/models", base_url.trim_end_matches('/'))
}

fn wire_error(e: reqwest::Error) -> CatalogError {
    if e.is_timeout() {
        CatalogError::Timeout
    } else {
        CatalogError::Transport
    }
}

async fn body_of(request: reqwest::RequestBuilder) -> Result<String, CatalogError> {
    let resp = request.send().await.map_err(wire_error)?;
    let status = resp.status();
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        return Err(CatalogError::Auth);
    }
    if !status.is_success() {
        return Err(CatalogError::Transport);
    }
    let (bytes, truncated) = read_capped(resp, MAX_BODY_BYTES).await.map_err(wire_error)?;
    if truncated {
        return Err(CatalogError::TooLarge);
    }
    String::from_utf8(bytes).map_err(|_| CatalogError::Malformed)
}

pub async fn fetch(base_url: &str, api_key: Option<&str>) -> Result<Vec<String>, CatalogError> {
    let models = fetch_listing(base_url, api_key).await?;
    Ok(models.into_iter().map(|model| model.id).collect())
}

pub async fn fetch_listing(
    base_url: &str,
    api_key: Option<&str>,
) -> Result<Vec<ListedModel>, CatalogError> {
    let client = build_client()?;
    let request = client.get(models_url(base_url));
    let request = match api_key {
        Some(key) => request.header(reqwest::header::AUTHORIZATION, format!("Bearer {key}")),
        None => request,
    };
    parse_openai_compat(&body_of(request).await?)
}

pub fn default_model(mut ids: Vec<String>) -> Result<String, Vec<String>> {
    if ids.len() == 1 {
        return Ok(ids.remove(0));
    }
    Err(ids)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::backend_factory::test_endpoints;

    fn ids_of(body: &str) -> Vec<String> {
        parse_openai_compat(body).expect("parses").into_iter().map(|m| m.id).collect()
    }

    const PLAIN_OK: &[u8] = b"HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n";

    fn endless_body_endpoint() -> String {
        use std::io::Write;
        let (listener, url) = test_endpoints::loopback();
        std::thread::spawn(move || {
            let Some(Ok(mut stream)) = listener.incoming().next() else { return };
            test_endpoints::read_head(&mut stream);
            let _ = stream.write_all(PLAIN_OK);
            let _ = stream.write_all(b"{\"data\":[");
            let filler = [b' '; 64 * 1024];
            while stream.write_all(&filler).is_ok() {}
        });
        url
    }

    fn answering_endpoint(body: &'static str) -> String {
        test_endpoints::answers_with(PLAIN_OK, body)
    }

    #[tokio::test]
    async fn a_body_that_never_ends_is_cut_off_at_the_cap_instead_of_read_whole() {
        crate::agent::install_tls_provider();
        let err = fetch(&endless_body_endpoint(), Some("k"))
            .await
            .expect_err("an endless body can never parse");
        assert_eq!(err, CatalogError::TooLarge);
    }

    #[tokio::test]
    async fn a_body_that_fits_exactly_under_the_cap_is_not_marked_truncated() {
        crate::agent::install_tls_provider();
        let resp = build_client().unwrap().get(answering_endpoint("12345")).send().await.unwrap();
        assert_eq!(read_capped(resp, 5).await.unwrap(), (b"12345".to_vec(), false));
    }

    #[test]
    fn the_catalog_keeps_the_endpoints_order_ignores_unknown_fields_and_may_be_empty() {
        let unknown = r#"{"object":"list","data":[{"id":"m","owned_by":"vllm","new_field":true}]}"#;
        let ordered = r#"{"data":[{"id":"gpt-x","owned_by":"openai"},{"id":"vllm/a"}]}"#;
        assert_eq!(ids_of(unknown), ["m"]);
        assert_eq!(ids_of(ordered), ["gpt-x", "vllm/a"]);
        assert!(ids_of(r#"{"data":[]}"#).is_empty());
    }

    #[test]
    fn a_lone_model_is_the_default_and_a_crowd_is_handed_back_since_remex_has_no_basis_to_pick() {
        let of = |ids: &[&str]| ids.iter().map(|id| id.to_string()).collect::<Vec<_>>();
        assert_eq!(default_model(of(&["only/one"])), Ok("only/one".to_string()));
        assert_eq!(default_model(of(&[])), Err(Vec::new()));
        assert_eq!(
            default_model(of(&["DeepSeek-R1", "gpt-4o"])),
            Err(vec!["DeepSeek-R1".to_string(), "gpt-4o".to_string()]),
            "with two models there is no guess: the first one alphabetically is no recommendation"
        );
    }

    #[test]
    fn exactly_512_models_are_accepted_and_513_are_too_large() {
        let body = |count: usize| {
            let models = (0..count).map(|i| format!(r#"{{"id":"m{i}"}}"#)).collect::<Vec<_>>();
            format!("{{\"data\":[{}]}}", models.join(","))
        };
        assert_eq!(parse_openai_compat(&body(512)).expect("parses").len(), 512);
        assert_eq!(parse_openai_compat(&body(513)).unwrap_err(), CatalogError::TooLarge);
    }

    #[test]
    fn an_id_over_256_bytes_is_too_large() {
        let body = |len: usize| format!("{{\"data\":[{{\"id\":\"{}\"}}]}}", "m".repeat(len));
        assert_eq!(ids_of(&body(256))[0].len(), 256);
        assert_eq!(parse_openai_compat(&body(257)).unwrap_err(), CatalogError::TooLarge);
    }

    #[test]
    fn a_stated_context_window_is_kept_only_when_it_is_a_plausible_token_count() {
        let cases: &[(&str, Option<u64>)] = &[
            (r#""context_window":1048576"#, Some(1_048_576)),
            (r#""context_window":4096"#, Some(MIN_STATED_WINDOW_TOKENS)),
            (r#""context_window":100000000"#, Some(MAX_STATED_WINDOW_TOKENS)),
            (r#""owned_by":"openai""#, None),
            (r#""context_window":null"#, None),
            (r#""context_window":0"#, None),
            (r#""context_window":4095"#, None),
            (r#""context_window":100000001"#, None),
            (r#""context_window":18446744073709551615"#, None),
            (r#""context_window":-1"#, None),
            (r#""context_window":1048576.5"#, None),
            (r#""context_window":"1048576""#, None),
            (r#""context_window":{"tokens":1048576}"#, None),
        ];
        for (field, expected) in cases {
            let body = format!(r#"{{"data":[{{"id":"m",{field}}}]}}"#);
            let models = parse_openai_compat(&body).expect("a window field never fails the list");
            assert_eq!(models[0].context_window, *expected, "{field}");
        }
    }

    #[test]
    fn deepseeks_measured_listing_states_a_million_token_window_for_each_model() {
        let body = r#"{"object":"list","data":[{"id":"deepseek-flash","object":"model","owned_by":"deepseek","name":"DeepSeek-V4.1-Flash","context_window":1048576,"max_output_tokens":393216,"input_modalities":["text","image"],"output_modalities":["text"],"effort":{"default":"high"}},{"id":"deepseek-v4-pro","object":"model","owned_by":"deepseek","context_window":1048576,"max_output_tokens":393216,"input_modalities":["text"]}]}"#;
        let models = parse_openai_compat(body).expect("parses");
        let windows = StatedWindows::default();
        windows.record("deepseek", &models);
        assert_eq!(windows.get("deepseek/deepseek-flash"), Some(1_048_576));
        assert_eq!(windows.get("deepseek/deepseek-v4-pro"), Some(1_048_576));
        assert_eq!(windows.get("deepseek-flash"), None, "a window belongs to its provider");
        assert_eq!(windows.get("gw/deepseek-flash"), None, "a window belongs to its provider");
    }

    #[test]
    fn stated_windows_are_shared_by_every_clone_and_a_model_without_a_statement_records_nothing() {
        let windows = StatedWindows::default();
        let reader = windows.clone();
        windows.record(
            "p",
            &[
                ListedModel { id: "a".into(), context_window: Some(64_000) },
                ListedModel { id: "b".into(), context_window: None },
            ],
        );
        assert_eq!(reader.get("p/a"), Some(64_000));
        assert_eq!(reader.get("p/b"), None);
        windows.record("p", &[ListedModel { id: "a".into(), context_window: Some(128_000) }]);
        assert_eq!(reader.get("p/a"), Some(128_000), "a later listing replaces an earlier one");
    }

    #[tokio::test]
    async fn a_background_lookup_records_what_the_endpoint_states() {
        crate::agent::install_tls_provider();
        let body = r#"{"data":[{"id":"big","context_window":1048576},{"id":"plain"}]}"#;
        let windows = StatedWindows::default();
        let local = Endpoint::new("local", &answering_endpoint(body), None);
        windows.spawn_lookup(local, || ApiKey::NotNeeded);
        for _ in 0..500 {
            if windows.get("local/big").is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(windows.get("local/big"), Some(1_048_576));
        assert_eq!(windows.get("local/plain"), None);
    }

    #[test]
    fn a_lookup_outside_a_runtime_does_nothing_instead_of_panicking() {
        StatedWindows::default().look_up_in_background(&Endpoint::builtins()[0]);
    }

    #[tokio::test]
    async fn a_keyless_listing_sends_no_authorization_header() {
        crate::agent::install_tls_provider();
        let (url, heads) = test_endpoints::records_requests();
        let _ = fetch(&url, None).await;
        let (head, _) = heads.recv_timeout(Duration::from_secs(2)).expect("one request");
        assert!(!head.to_ascii_lowercase().contains("authorization"), "{head}");
        let (url, heads) = test_endpoints::records_requests();
        let _ = fetch(&url, Some("k-2")).await;
        let (head, _) = heads.recv_timeout(Duration::from_secs(2)).expect("one request");
        assert!(head.contains("Bearer k-2"), "{head}");
    }

    #[test]
    fn a_body_that_is_not_a_model_list_is_malformed() {
        let bodies = [
            "",
            "not json at all",
            "[]",
            "null",
            r#"{"object":"list"}"#,
            r#"{"data":null}"#,
            r#"{"data":{}}"#,
            r#"{"data":"models"}"#,
            r#"{"data":[null]}"#,
            r#"{"data":[{"name":"missing-id"}]}"#,
            r#"{"data":[{"id":7}]}"#,
            r#"{"data":[{"id":""}]}"#,
        ];
        for body in bodies {
            assert_eq!(parse_openai_compat(body).unwrap_err(), CatalogError::Malformed, "{body}");
        }
    }

    #[test]
    fn the_models_url_tolerates_a_missing_or_present_trailing_slash() {
        for base in ["http://localhost:1234/v1", "http://localhost:1234/v1/"] {
            assert_eq!(models_url(base), "http://localhost:1234/v1/models", "{base}");
        }
    }
}
