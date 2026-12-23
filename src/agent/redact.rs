use std::collections::HashSet;
use std::fmt;
use std::ops::Range;
use std::sync::{Arc, OnceLock};

use base64::engine::general_purpose::{STANDARD_NO_PAD, URL_SAFE_NO_PAD};
use base64::engine::GeneralPurpose;
use base64::Engine;
use percent_encoding::{percent_encode as percent_encode_with, AsciiSet, NON_ALPHANUMERIC};
use regex::Regex;

type Accepts = fn(&str) -> bool;

struct Shape {
    name: &'static str,
    re: Regex,
    accepts: Accepts,
}

const MIN_OPAQUE: usize = 8;

fn shapes() -> &'static [Shape] {
    static SHAPES: OnceLock<Vec<Shape>> = OnceLock::new();
    SHAPES.get_or_init(|| {
        let raw: &[(&str, &str, Accepts)] = &[
            (
                "pem-private-key",
                r"(?s)-----BEGIN [A-Z ]*PRIVATE KEY(?: BLOCK)?-----(?:.*?-----END [A-Z ]*PRIVATE KEY(?: BLOCK)?-----|(?:(?:\r?\n|\\n)[A-Za-z-]+:[^\n]*)*(?:\r?\n|\\n)+[ \t]*[A-Za-z0-9+/=]{16,}.*)",
                is_credential,
            ),
            ("jwt", r"eyJ[A-Za-z0-9_\-]{10,}\.eyJ[A-Za-z0-9_\-]{10,}\.[A-Za-z0-9_\-]{10,}", is_credential),
            ("aws-access-key", r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b", is_credential),
            ("github-token", r"\b(?:gh[pousr]_[A-Za-z0-9]{36,}|github_pat_[A-Za-z0-9]{22}_[A-Za-z0-9]{59})\b", is_credential),
            ("slack-token", r"\bxox[baprs]-[A-Za-z0-9\-]{10,}\b", is_credential),
            ("api-key", r"\b(?:sk-[A-Za-z0-9\-_]{20,}|sk_(?:live|test)_[A-Za-z0-9]{20,})\b", is_credential),
            ("bearer-token", r"(?i)\bBearer\s+([A-Za-z0-9_\-./+=]{20,})", is_credential),
            ("url-credentials", r"://[^\s/:@]+:([^\s/:@]{8,})@", is_url_password),
            (
                "assigned-secret",
                r"(?i)\b(?:api[-_]?key|apikey|token|secret|password|passwd)\b[\x22']?\s*(?:[=:]\s*)?[\x22']?([A-Za-z0-9_\-./+=]{20,})",
                is_credential,
            ),
            (
                "env-secret",
                r"(?i)(?:^|[^a-zA-Z0-9])(?:[A-Za-z0-9]+[-_])+(?:api[-_]?key|apikey|token|secret|password|passwd)(?:[-_][A-Za-z0-9]+)*[\x22']?\s*[=:]\s*[\x22']?([A-Za-z0-9_\-./+=]{20,})",
                is_credential,
            ),
        ];
        raw.iter()
            .map(|(name, pattern, accepts)| Shape {
                name,
                accepts: *accepts,
                re: Regex::new(pattern)
                    .unwrap_or_else(|e| panic!("credential pattern `{name}` does not compile: {e}")),
            })
            .collect()
    })
}

fn is_credential(value: &str) -> bool {
    if value.len() < MIN_OPAQUE {
        return false;
    }
    if !has_interleaved_class(value) {
        return false;
    }
    if is_path(value) {
        return false;
    }
    !is_placeholder(value)
}

fn is_url_password(value: &str) -> bool {
    let mixed_case = value.bytes().any(|b| b.is_ascii_uppercase())
        && value.bytes().any(|b| b.is_ascii_lowercase());
    value.len() >= MIN_OPAQUE
        && (has_interleaved_class(value) || mixed_case)
        && !is_placeholder(value)
}

fn has_interleaved_class(value: &str) -> bool {
    value.split(|c: char| !c.is_ascii_alphanumeric()).any(|run| {
        run.bytes().any(|b| b.is_ascii_digit()) && run.bytes().any(|b| b.is_ascii_alphabetic())
    })
}

fn is_path(value: &str) -> bool {
    if !value.contains('/') {
        return false;
    }
    value.split('/').filter(|seg| !seg.is_empty()).all(|seg| {
        seg.len() <= 20 && seg.chars().all(|c| matches!(c, 'a'..='z' | '0'..='9' | '-' | '_' | '.'))
    })
}

fn is_placeholder(value: &str) -> bool {
    if value.starts_with('$') || value.starts_with("${") {
        return true;
    }
    let lower = value.to_ascii_lowercase();
    ["xxx", "your", "replace", "example", "placeholder", "redacted", "changeme", "dummy", "sample"]
        .iter()
        .any(|needle| lower.contains(needle))
}

pub fn redact_text(text: &str) -> String {
    shape_pass(text, &mut RedactReport::default())
}

fn shape_pass(text: &str, report: &mut RedactReport) -> String {
    let mut out = text.to_string();
    for shape in shapes() {
        let name = shape.name;
        let mut hits = 0usize;
        out = shape
            .re
            .replace_all(&out, |caps: &regex::Captures<'_>| {
                let candidate_value = caps.get(1).map(|m| m.as_str());
                let accept = match candidate_value {
                    Some(value) => (shape.accepts)(value),
                    None => true,
                };
                if !accept {
                    return caps.get(0).map_or(String::new(), |m| m.as_str().to_string());
                }
                hits += 1;
                match candidate_value {
                    Some(value) => caps
                        .get(0)
                        .map_or(String::new(), |m| m.as_str().replace(value, &marker(name))),
                    None => marker(name),
                }
            })
            .into_owned();
        report.record(name, hits);
    }
    out
}

fn marker(name: &str) -> String {
    format!("[REDACTED:{name}]")
}

pub const DEFAULT_SECRET_ENV: &[&str] =
    &["KEY", "SECRET", "TOKEN", "PASSWORD", "PASSPHRASE", "CREDENTIAL"];

const MIN_INDEXED: usize = 16;

const MIXED_CLASS_BAND_END: usize = 23;

const PERCENT_ENCODE_SET: &AsciiSet =
    &NON_ALPHANUMERIC.remove(b'-').remove(b'.').remove(b'_').remove(b'~');

struct Needle {
    label: String,
    text: String,
}

#[derive(Default)]
pub struct SecretIndex {
    needles: Vec<Needle>,
}

impl fmt::Debug for SecretIndex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretIndex")
            .field("labels", &self.labels())
            .field("needles", &self.needles.len())
            .finish()
    }
}

impl SecretIndex {
    pub fn from_labeled_pairs<I, K, V>(pairs: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<str>,
        V: AsRef<str>,
    {
        let mut needles: Vec<Needle> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for (label, value) in pairs {
            let (label, value) = (label.as_ref(), value.as_ref());
            if !is_indexable(value) {
                continue;
            }
            for text in encodings(value) {
                if seen.insert(text.clone()) {
                    needles.push(Needle { label: label.to_string(), text });
                }
            }
        }
        needles.sort_by(|a, b| b.text.len().cmp(&a.text.len()).then_with(|| a.text.cmp(&b.text)));
        Self { needles }
    }

    pub fn is_empty(&self) -> bool {
        self.needles.is_empty()
    }

    fn labels(&self) -> Vec<&str> {
        let mut seen = HashSet::new();
        self.needles.iter().map(|n| n.label.as_str()).filter(|v| seen.insert(*v)).collect()
    }

    fn apply(&self, text: &str, report: &mut RedactReport) -> String {
        let mut out = text.to_string();
        for needle in &self.needles {
            if !out.contains(&needle.text) {
                continue;
            }
            let hits = out.matches(&needle.text).count();
            out = out.replace(&needle.text, &marker(&needle.label));
            report.record(&needle.label, hits);
        }
        out
    }
}

pub fn selected_env_vars(name_patterns: &[&str], always: &[&str]) -> Vec<(String, String)> {
    std::env::vars().filter(|(name, _)| is_selected_env_name(name, name_patterns, always)).collect()
}

fn is_selected_env_name<P: AsRef<str>>(name: &str, name_patterns: &[P], always: &[&str]) -> bool {
    always.iter().any(|a| a.eq_ignore_ascii_case(name)) || matches_secret_name(name, name_patterns)
}

fn matches_secret_name<S: AsRef<str>>(name: &str, patterns: &[S]) -> bool {
    let upper = name.to_ascii_uppercase();
    patterns
        .iter()
        .map(AsRef::as_ref)
        .any(|p| !p.is_empty() && upper.contains(&p.to_ascii_uppercase()))
}

fn is_indexable(value: &str) -> bool {
    if value.len() < MIN_INDEXED {
        return false;
    }
    if value.len() > MIXED_CLASS_BAND_END {
        return true;
    }
    value.chars().any(|c| c.is_ascii_digit()) && value.chars().any(|c| c.is_ascii_alphabetic())
}

fn encodings(value: &str) -> Vec<String> {
    let bytes = value.as_bytes();
    let mut out = vec![value.to_string()];
    for engine in [&STANDARD_NO_PAD, &URL_SAFE_NO_PAD] {
        for phase in 0..3 {
            let form = base64_phase(bytes, phase, engine);
            if form.len() >= MIN_INDEXED {
                out.push(form);
            }
        }
    }
    out.push(percent_encode(bytes));
    out.sort();
    out.dedup();
    out
}

fn base64_phase(value: &[u8], phase: usize, engine: &GeneralPurpose) -> String {
    let mut buf = vec![0u8; phase];
    buf.extend_from_slice(value);
    let encoded = engine.encode(&buf);
    let start = (phase * 8).div_ceil(6);
    let end = ((phase + value.len()) * 8) / 6;
    encoded.get(start..end).unwrap_or_default().to_string()
}

fn percent_encode(bytes: &[u8]) -> String {
    percent_encode_with(bytes, PERCENT_ENCODE_SET).to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RedactScope {
    Values,
    #[default]
    ValuesAndShapes,
}

pub const FILE_CONTENT_TOOLS: &[&str] = &["read", "grep", "glob", "edit", "write"];

pub fn scope_for_tool(tool: &str) -> RedactScope {
    if FILE_CONTENT_TOOLS.contains(&tool) {
        RedactScope::Values
    } else {
        RedactScope::ValuesAndShapes
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RedactReport {
    entries: Vec<(String, usize)>,
}

impl RedactReport {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn total(&self) -> usize {
        self.entries.iter().map(|(_, n)| n).sum()
    }

    pub fn env_vars(&self) -> Vec<&str> {
        self.entries.iter().filter_map(|(label, _)| label.strip_prefix("env:")).collect()
    }

    fn record(&mut self, label: &str, hits: usize) {
        if hits == 0 {
            return;
        }
        if let Some(slot) = self.entries.iter_mut().find(|(existing, _)| existing == label) {
            slot.1 += hits;
        } else {
            self.entries.push((label.to_string(), hits));
        }
    }

    pub fn trailer(&self) -> Option<String> {
        if self.is_empty() {
            return None;
        }
        let breakdown = self
            .entries
            .iter()
            .map(|(label, n)| format!("{n}\u{d7}{label}"))
            .collect::<Vec<_>>()
            .join(", ");
        let closing = match self.env_vars().first() {
            Some(var) => {
                format!("Refer to them by variable name\n (e.g. ${var}), never by value.]")
            }
            None => "Do not attempt to reconstruct them.]".to_string(),
        };
        Some(format!(
            "[remex redacted {} span(s) from this output: {breakdown}.\n {closing}",
            self.total(),
        ))
    }
}

#[derive(Debug, Clone, Default)]
pub struct SecretSpans {
    index: Arc<SecretIndex>,
    scope: RedactScope,
}

impl SecretSpans {
    pub fn new(index: Arc<SecretIndex>, scope: RedactScope) -> Self {
        Self { index, scope }
    }

    pub fn find(&self, text: &str) -> Vec<Range<usize>> {
        let mut spans: Vec<Range<usize>> = self
            .index
            .needles
            .iter()
            .flat_map(|needle| text.match_indices(&needle.text))
            .map(|(at, found)| at..at + found.len())
            .collect();
        if self.scope == RedactScope::ValuesAndShapes {
            for shape in shapes() {
                spans.extend(
                    shape
                        .re
                        .captures_iter(text)
                        .filter(|caps| {
                            caps.get(1).is_none_or(|value| (shape.accepts)(value.as_str()))
                        })
                        .filter_map(|caps| caps.get(0))
                        .map(|whole| whole.range()),
                );
            }
        }
        spans
    }
}

pub fn output(text: &str, scope: RedactScope, index: &SecretIndex) -> (String, RedactReport) {
    let mut report = RedactReport::default();
    let mut out = index.apply(text, &mut report);
    if scope == RedactScope::ValuesAndShapes {
        out = shape_pass(&out, &mut report);
    }
    (out, report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn patterns() -> &'static [&'static str] {
        DEFAULT_SECRET_ENV
    }

    fn env_index<'a>(pairs: impl IntoIterator<Item = (&'a str, &'a str)>) -> SecretIndex {
        SecretIndex::from_labeled_pairs(
            pairs.into_iter().map(|(name, value)| (format!("env:{name}"), value)),
        )
    }

    fn selected_env_index<'a>(vars: impl IntoIterator<Item = (&'a str, &'a str)>) -> SecretIndex {
        env_index(vars.into_iter().filter(|(name, _)| is_selected_env_name(name, patterns(), &[])))
    }

    fn values_and_shapes(text: &str, index: &SecretIndex) -> (String, RedactReport) {
        output(text, RedactScope::ValuesAndShapes, index)
    }

    #[test]
    fn the_tool_scope_table_defaults_toward_redacting() {
        for tool in ["shell", "capability_search", "a_tool_from_2027"] {
            assert_eq!(scope_for_tool(tool), RedactScope::ValuesAndShapes, "{tool}");
        }
        for tool in FILE_CONTENT_TOOLS {
            assert_eq!(scope_for_tool(tool), RedactScope::Values, "{tool}");
        }
    }

    #[test]
    fn the_trailer_counts_what_left_this_output_and_claims_nothing_about_the_user() {
        let index = env_index([("GH_TOKEN", "aB3dE5fG7hJ9kL1mN3pQ5rS7")]);
        let (_, report) = values_and_shapes(
            "GH_TOKEN=aB3dE5fG7hJ9kL1mN3pQ5rS7 then ghp_016C7e42F292c6912E7710c838347Ae178B4a",
            &index,
        );
        assert_eq!(
            report.trailer().unwrap(),
            "[remex redacted 2 span(s) from this output: 1\u{d7}env:GH_TOKEN, 1\u{d7}github-token.\n \
             Refer to them by variable name\n (e.g. $GH_TOKEN), never by value.]"
        );

        let (_, shapes_only) = values_and_shapes("AKIAIOSFODNN7EXAMPLE", &SecretIndex::default());
        assert_eq!(
            shapes_only.trailer().unwrap(),
            "[remex redacted 1 span(s) from this output: 1\u{d7}aws-access-key.\n \
             Do not attempt to reconstruct them.]"
        );
    }

    #[test]
    fn a_known_env_value_is_redacted_everywhere_and_named_by_variable() {
        let secret = "aB3dE5fG7hJ9kL1mN3pQ5rS7";
        let index = selected_env_index([
            ("GH_TOKEN", secret),
            ("EDITOR", "nvim"),
            ("HOME", "/Users/someone"),
        ]);
        assert_eq!(index.labels(), vec!["env:GH_TOKEN"], "only name matches are indexed");

        let text =
            format!("curl -H 'Authorization: {secret}' https://x\nremote said {secret}\n{secret}");
        let (out, report) = values_and_shapes(&text, &index);
        assert!(!out.contains(secret), "the value survived: {out}");
        assert_eq!(out.matches("[REDACTED:env:GH_TOKEN]").count(), 3);
        assert_eq!(report.env_vars(), vec!["GH_TOKEN"]);
        assert!(report.entries.contains(&("env:GH_TOKEN".to_string(), 3)), "{report:?}");

        let trailer = report.trailer().expect("a non-empty report has a trailer");
        assert!(trailer.contains("env:GH_TOKEN"), "{trailer}");
        assert!(trailer.contains("$GH_TOKEN"), "{trailer}");
    }

    #[test]
    fn a_name_that_does_not_match_is_not_indexed() {
        let index = selected_env_index([("EDITOR", "aB3dE5fG7hJ9kL1mN3pQ5rS7")]);
        assert!(index.is_empty());
    }

    #[test]
    fn the_always_list_is_selected_regardless_of_the_patterns() {
        assert!(is_selected_env_name(
            "WEIRD_PROVIDER_ENV",
            &[] as &[&str],
            &["weird_provider_env"]
        ));
        assert!(!is_selected_env_name("WEIRD_PROVIDER_ENV", &[] as &[&str], &[]));
    }

    #[test]
    fn base64_and_percent_encoded_forms_are_redacted() {
        let secret = "aB3dE5fG7hJ9kL1mN3pQ5rS7tU9vW1xY";
        let index = env_index([("API_TOKEN", secret)]);

        for (label, engine) in [("std", &STANDARD_NO_PAD), ("url", &URL_SAFE_NO_PAD)] {
            for phase in 0..3usize {
                let mut blob = vec![b'#'; phase];
                blob.extend_from_slice(secret.as_bytes());
                blob.extend_from_slice(b"trailing-bytes");
                let encoded = engine.encode(&blob);
                let core = base64_phase(secret.as_bytes(), phase, engine);
                assert!(encoded.contains(&core), "{label} phase {phase} setup is wrong");

                let (out, report) = values_and_shapes(&encoded, &index);
                assert!(!out.contains(&core), "{label} phase {phase} survived: {out}");
                assert!(out.contains("[REDACTED:env:API_TOKEN]"), "{label} phase {phase}: {out}");
                assert_eq!(report.env_vars(), vec!["API_TOKEN"]);
            }
        }

        let url = format!(
            "https://api.example.com/v1?token={}",
            percent_encode(b"p@ss w/rd-2026-longer")
        );
        let index = env_index([("APP_PASSWORD", "p@ss w/rd-2026-longer")]);
        let (out, report) = values_and_shapes(&url, &index);
        assert!(out.contains("[REDACTED:env:APP_PASSWORD]"), "{out}");
        assert!(!out.contains("p%40ss"), "{out}");
        assert_eq!(report.env_vars(), vec!["APP_PASSWORD"]);
    }

    #[test]
    fn a_value_whose_percent_form_equals_its_raw_form_is_indexed_once() {
        let index = env_index([("A_TOKEN", "abcdefghijklmnop1234")]);
        let (out, _) = values_and_shapes("value=abcdefghijklmnop1234", &index);
        assert_eq!(out, "value=[REDACTED:env:A_TOKEN]");
    }

    #[test]
    fn the_tier_one_guard_table_holds() {
        let index = env_index([("KEY", "1")]);
        assert!(index.is_empty(), "a 1-byte value must never be indexed");
        assert_eq!(
            values_and_shapes("1 file changed, 1 insertion", &index).0,
            "1 file changed, 1 insertion"
        );

        let index = env_index([("LANG_TOKEN", "en")]);
        assert!(index.is_empty());
        assert_eq!(values_and_shapes("running the en locale", &index).0, "running the en locale");

        let index = env_index([("SOME_TOKEN", "abcdefghijklmnop")]);
        assert!(index.is_empty(), "a 16-byte all-alphabetic value stays out of the index");

        let index = env_index([("SOME_TOKEN", "abcdefghijklmno9")]);
        assert_eq!(index.labels(), vec!["env:SOME_TOKEN"]);

        let index = env_index([("SOME_TOKEN", "abcdefghijklmn9")]);
        assert!(index.is_empty());

        let passphrase = "correcthorsebatterystaplecorrect";
        assert_eq!(passphrase.len(), 32);
        let index = env_index([("SSH_PASSPHRASE", passphrase)]);
        let (out, _) = values_and_shapes(&format!("used {passphrase} to unlock"), &index);
        assert_eq!(out, "used [REDACTED:env:SSH_PASSPHRASE] to unlock");

        let looks_fake = "example-key-aB3dE5fG7hJ9kL1";
        let index = env_index([("API_KEY", looks_fake)]);
        let (out, _) = values_and_shapes(&format!("key={looks_fake}"), &index);
        assert_eq!(out, "key=[REDACTED:env:API_KEY]", "is_placeholder must not gate a known value");

        let looks_like_a_path = "docs/auth/v2/setup-guide.md";
        let index = env_index([("SECRET_PATH_VALUE", looks_like_a_path)]);
        let (out, _) = values_and_shapes(&format!("value: {looks_like_a_path}"), &index);
        assert_eq!(
            out, "value: [REDACTED:env:SECRET_PATH_VALUE]",
            "is_path must not gate a known value"
        );
    }

    #[test]
    fn redaction_is_idempotent_across_both_tiers() {
        let secret = "aB3dE5fG7hJ9kL1mN3pQ5rS7";
        let index = env_index([("GH_TOKEN", secret)]);
        let text = format!(
            "export GH_TOKEN={secret}\nAWS_SECRET_ACCESS_KEY=wJalrXUtnFEMI/K7MDENG/bPxRfiCYzQ8kLp\nAKIAIOSFODNN7EXAMPLE"
        );

        let (once, first) = values_and_shapes(&text, &index);
        assert!(!first.is_empty());
        let (twice, second) = values_and_shapes(&once, &index);
        assert_eq!(once, twice, "a second pass changed the text");
        assert!(second.is_empty(), "a second pass claimed hits: {second:?}");
        assert!(!once.contains("[REDACTED:[REDACTED:"), "double-marked: {once}");
        assert!(!once.contains(secret));
    }

    #[test]
    fn the_shape_tier_alone_is_idempotent() {
        let once = redact_text("api_key = aB3dE5fG7hJ9kL1mN3pQ5rS7tU9vW1xY3zA5");
        assert_eq!(redact_text(&once), once);
    }

    #[test]
    fn the_scope_is_what_separates_the_two_tiers() {
        let secret = "aB3dE5fG7hJ9kL1mN3pQ5rS7";
        let index = env_index([("GH_TOKEN", secret)]);
        let text = format!("{secret} and AKIAIOSFODNN7EXAMPLE");

        let (out, report) = output(&text, RedactScope::Values, &index);
        assert_eq!(out, "[REDACTED:env:GH_TOKEN] and AKIAIOSFODNN7EXAMPLE");
        assert_eq!(report.entries, [("env:GH_TOKEN".to_string(), 1)]);

        let (out, _) = output(&text, RedactScope::ValuesAndShapes, &index);
        assert!(out.starts_with("[REDACTED:env:GH_TOKEN] and [REDACTED"), "{out}");
    }

    #[test]
    fn the_longest_needle_wins() {
        let inner = "aB3dE5fG7hJ9kL1mN3pQ5rS7";
        let outer = format!("{inner}-tU9vW1xY3zA5");
        let index = env_index([("INNER_TOKEN", inner), ("OUTER_TOKEN", outer.as_str())]);
        let (out, _) = values_and_shapes(&outer, &index);
        assert_eq!(out, "[REDACTED:env:OUTER_TOKEN]");
    }

    #[test]
    fn an_empty_index_and_a_clean_text_report_nothing() {
        let (out, report) = values_and_shapes("cargo test -- --nocapture", &SecretIndex::default());
        assert_eq!(out, "cargo test -- --nocapture");
        assert!(report.is_empty());
        assert!(report.trailer().is_none());
    }

    #[test]
    fn secret_spans_cover_whole_known_values_and_whole_accepted_shapes_by_scope() {
        let value = "aB3dE5fG7hJ9kL1mN3pQ5rS7";
        let token = "ghp_016C7e42F292c6912E7710c838347Ae178B4a";
        let text = format!("x {value} y {token} z api_key = changeme_changeme_changeme");
        let at = |part: &str| text.find(part).map(|start| start..start + part.len()).unwrap();
        let index = Arc::new(env_index([("GH_TOKEN", value)]));
        for (scope, expected) in [
            (RedactScope::Values, vec![at(value)]),
            (RedactScope::ValuesAndShapes, vec![at(value), at(token)]),
        ] {
            assert_eq!(SecretSpans::new(index.clone(), scope).find(&text), expected, "{scope:?}");
        }
    }

    #[test]
    fn the_debug_impl_does_not_print_values() {
        let index = env_index([("GH_TOKEN", "aB3dE5fG7hJ9kL1mN3pQ5rS7")]);
        let rendered = format!("{index:?}");
        assert!(!rendered.contains("aB3dE5fG7hJ9kL1mN3pQ5rS7"), "{rendered}");
        assert!(rendered.contains("GH_TOKEN"), "{rendered}");
    }

    #[test]
    fn every_pattern_matches_its_sample_and_spares_its_counter_sample() {
        let cases: &[(&str, &str, &str)] = &[
            (
                "pem-private-key",
                "-----BEGIN RSA PRIVATE KEY-----\nMIIEow==\n-----END RSA PRIVATE KEY-----",
                "-----BEGIN CERTIFICATE-----\nMIIEow==\n-----END CERTIFICATE-----",
            ),
            (
                "jwt",
                "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dBjftJeZ4CVPmB92K27uhbUJU1p1r_wW1gFWFOEjXk",
                "aGVsbG8.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dBjftJeZ4CVPmB92K27uhbUJU1p1r_wW1gFWFOEjXk",
            ),
            (
                "aws-access-key",
                "AKIAIOSFODNN7EXAMPLE",
                "AKIAIOSFODNN7EXAMPL",
            ),
            (
                "github-token",
                "ghp_016C7e42F292c6912E7710c838347Ae178B4a",
                "ghp_016C7e42F292c6912E7710c838347Ae178B",
            ),
            (
                "slack-token",
                "xoxb-263594206564-2343594206574-FGqddMF8t08v8N7Oq",
                "xoxb-263594206",
            ),
            (
                "api-key",
                "sk-ant-api03-9xKq2mWvT4bYnZ7rLpD8sJfH3gAcE5uQ1oI6",
                "sk-api03-9xKq2mWvT4bYn",
            ),
            (
                "api-key",
                "sk_live_9xKq2mWvT4bYnZ7rLpD8sJfH3gAcE5uQ1oI6",
                "sk_api03-9xKq2mWvT4bYn",
            ),
            (
                "bearer-token",
                "Authorization: Bearer aB3dE5fG7hJ9kL1mN3pQ5rS7tU9vW1xY3zA5bC7d",
                "Authorization: Bearer <token>",
            ),
            (
                "url-credentials",
                "postgres://admin:hunter2xK9mQ4vN8pL@db.internal:5432/app",
                "postgres://db.internal:5432/app",
            ),
            (
                "assigned-secret",
                "api_key = aB3dE5fG7hJ9kL1mN3pQ5rS7tU9vW1xY3zA5",
                "api_key = changeme_changeme_changeme",
            ),
            (
                "assigned-secret",
                "api_key = aB3dE5fG7hJ9kL1mN3pQ5rS7tU9vW1xY3zA5",
                "api_key = aaaaaaaaaaaaaaaaaaaaaaaa",
            ),
            (
                "assigned-secret",
                "api_key = aB3dE5fG7hJ9kL1mN3pQ5rS7tU9vW1xY3zA5",
                "api_key: docs/auth/v2/setup-guide.md",
            ),
            (
                "assigned-secret",
                "token = aB3dE5fG7hJ9kL1mN3pQ5rS7tU9vW1xY3zA5",
                "token: src/v2/auth/token_store.rs",
            ),
            (
                "env-secret",
                "AWS_SECRET_ACCESS_KEY=wJalrXUtnFEMI/K7MDENG/bPxRfiCYzQ8kLp",
                "GITHUB_ACCESS_TOKEN: docs/auth/v2/setup-guide.md",
            ),
            (
                "env-secret",
                "DB_PASSWORD=h7Kq2mWvT4bYnZ7rLpD8sJfH",
                "DB_PASSWORD: src/v2/config/database.yaml",
            ),
            (
                "env-secret",
                "export GITHUB_ACCESS_TOKEN=9f8a7b6c5d4e3f2a1b0c9d8e7f6a5b4c",
                "GITHUB_ACCESS_TOKEN: docs/auth/v2/setup-guide.md",
            ),
            (
                "env-secret",
                "?access_token=9f8a7b6c5d4e3f2a1b0c9d8e7f6a5b4c3d2e1f0a",
                "GITHUB_ACCESS_TOKEN: docs/auth/v2/setup-guide.md",
            ),
        ];
        for (name, positive, negative) in cases {
            let hit = redact_text(positive);
            assert!(hit.contains(&format!("[REDACTED:{name}]")), "{name} missed its own sample");
            assert_eq!(redact_text(negative), *negative, "{name} fired on its counter-sample");
        }
    }

    #[test]
    fn a_url_password_counts_by_its_position_once_it_mixes_case_or_letters_and_digits() {
        let cases: &[(&str, &str)] = &[
            (
                "postgres://admin:SuperSecretPassword@db:5432/app",
                "postgres://admin:[REDACTED:url-credentials]@db:5432/app",
            ),
            ("https://bob:hunter22@host/x", "https://bob:[REDACTED:url-credentials]@host/x"),
            ("postgres://USER:PASSWORD@HOST/DB", "postgres://USER:PASSWORD@HOST/DB"),
            ("postgres://user:password@localhost/db", "postgres://user:password@localhost/db"),
            ("postgres://user:ChangeMe@localhost/db", "postgres://user:ChangeMe@localhost/db"),
            ("https://a:Short1@host", "https://a:Short1@host"),
        ];
        for (text, want) in cases {
            assert_eq!(redact_text(text), *want, "{text}");
        }
    }

    #[test]
    fn a_fine_grained_github_token_is_redacted_like_a_classic_one() {
        let token = format!("github_pat_11ABCDEFG0aBcDeFgHiJkL_{}", &"a1B2".repeat(15)[..59]);
        assert_eq!(
            redact_text(&format!("created:\n{token}\n")),
            "created:\n[REDACTED:github-token]\n"
        );
        let docs = "Fine-grained tokens start with github_pat_ and classic ones with ghp_.";
        assert_eq!(redact_text(docs), docs);
    }

    #[test]
    fn a_json_key_with_a_quote_before_its_separator_is_redacted_like_the_yaml_spelling() {
        for (text, value, marker) in [
            (
                r#"{"password": "aB3dE5fG7hJ9kL1mN3pQ5rS7"}"#,
                "aB3dE5fG7hJ9kL1mN3pQ5rS7",
                "[REDACTED:assigned-secret]",
            ),
            (
                r#"{"password":"aB3dE5fG7hJ9kL1mN3pQ5rS7"}"#,
                "aB3dE5fG7hJ9kL1mN3pQ5rS7",
                "[REDACTED:assigned-secret]",
            ),
            (
                r#"password: "aB3dE5fG7hJ9kL1mN3pQ5rS7""#,
                "aB3dE5fG7hJ9kL1mN3pQ5rS7",
                "[REDACTED:assigned-secret]",
            ),
            (
                r#"{"access_token":"ya29.a0AfB_hK3mQ9vX2pL7wR4tN8sJ1dF6gB0cY5zE"}"#,
                "ya29.a0AfB_hK3mQ9vX2pL7wR4tN8sJ1dF6gB0cY5zE",
                "[REDACTED:env-secret]",
            ),
            (
                r#"{'client_secret' : 'h7Kq2mWvT4bYnZ7rLpD8sJfH'}"#,
                "h7Kq2mWvT4bYnZ7rLpD8sJfH",
                "[REDACTED:env-secret]",
            ),
        ] {
            let out = redact_text(text);
            assert!(!out.contains(value), "{text} kept its value: {out}");
            assert!(out.contains(marker), "{text} was not marked {marker}: {out}");
        }
    }

    #[test]
    fn a_private_key_redacts_through_its_end_line_or_through_the_end_of_a_cut_text() {
        let body = "MIIEowIBAAKCAQEAu1SU1LfVLPHCozMxH2Mo4lgOEePzNm0tRgeLezV6ffAt0gun";
        for (text, kept) in [
            (
                format!("before\n-----BEGIN RSA PRIVATE KEY-----\n{body}\n-----END RSA PRIVATE KEY-----\nafter"),
                "before\n[REDACTED:pem-private-key]\nafter".to_string(),
            ),
            (
                format!("$ head -n 2 server.key\n-----BEGIN PRIVATE KEY-----\n{body}\n"),
                "$ head -n 2 server.key\n[REDACTED:pem-private-key]".to_string(),
            ),
            (
                format!("-----BEGIN OPENSSH PRIVATE KEY-----\n{body}\n[output truncated]"),
                "[REDACTED:pem-private-key]".to_string(),
            ),
            (
                format!(r#"key = "-----BEGIN PRIVATE KEY-----\n{body}\n"#),
                "key = \"[REDACTED:pem-private-key]".to_string(),
            ),
        ] {
            assert_eq!(redact_text(&text), kept, "{text}");
        }
    }

    #[test]
    fn an_armored_pgp_private_key_block_is_a_private_key_and_its_public_block_is_not() {
        let body = "lQOYBGV0c3QBCAC7VJTUt9Us8cKjMzEfYyjiWA4R4/M2bS1GB4t7NXp98C3SC6dV";
        let private = format!(
            "-----BEGIN PGP PRIVATE KEY BLOCK-----\nComment: exported\n\n{body}\n=x1Yz\n\
             -----END PGP PRIVATE KEY BLOCK-----\nafter"
        );
        assert_eq!(redact_text(&private), "[REDACTED:pem-private-key]\nafter");
        let public = private.replace("PRIVATE", "PUBLIC");
        assert_eq!(redact_text(&public), public);
    }

    #[test]
    fn a_private_key_header_with_no_key_body_after_it_is_not_a_key() {
        for text in [
            r#"const HEADER: &str = "-----BEGIN PRIVATE KEY-----";"#,
            "if line.starts_with(\"-----BEGIN RSA PRIVATE KEY-----\") {\n    return Kind::Rsa;\n}",
            "grep -rn 'BEGIN PRIVATE KEY' .\nsrc/pem.rs:12:    \"-----BEGIN PRIVATE KEY-----\",",
        ] {
            assert_eq!(redact_text(text), text, "a header naming the format is not a key");
        }
    }

    #[test]
    fn references_and_placeholders_survive_untouched() {
        for text in [
            "always read it from $GH_TOKEN, never inline",
            "the value comes from ${API_KEY}",
            r#"use os.environ["TOKEN"] instead"#,
            "set api_key = sk-xxx in the example config",
            "put <your-key> here",
            "token = YOUR_TOKEN_HERE",
            "password: changeme",
        ] {
            assert_eq!(redact_text(text), text, "clobbered a legitimate reference");
        }
    }

    #[test]
    fn the_narrowings_the_corpus_forced() {
        for text in [
            "    shared_secret_size: ML_KEM_512_SHARED_SECRET_LENGTH,",
            "SESSION_SECRET=please-generate-with-openssl-rand-hex-32",
            "    decapsulate_key_size: ML_KEM_1024_SECRET_KEY_LENGTH,",
        ] {
            assert_eq!(redact_text(text), text, "an identifier is not a credential");
        }

        let record = "numpy/typing/tests/data/reveal/ufunclike.pyi,sha256=sk_HDVLeOoNeF4VOGHDI0iUT8YHeeOJjxyZTO4q0ddE,1346";
        assert_eq!(redact_text(record), record);

        let placeholder = "STRIPE_SECRET_KEY=sk_test_REPLACE_ME_WITH_A_REAL_KEY";
        assert_eq!(redact_text(placeholder), placeholder);

        for (text, marker) in [
            ("sk-ant-api03-9xKq2mWvT4bYnZ7rLpD8sJfH3gAcE5uQ1oI6", "[REDACTED:api-key]"),
            ("sk_live_9xKq2mWvT4bYnZ7rLpD8sJfH3gAcE5uQ1oI6", "[REDACTED:api-key]"),
            ("sk_test_9xKq2mWvT4bYnZ7rLpD8sJfH3gAcE5uQ1oI6", "[REDACTED:api-key]"),
            ("AWS_SECRET_ACCESS_KEY=wJalrXUtnFEMI/K7MDENG/bPxRfiCYzQ8kLp", "[REDACTED:env-secret]"),
            (
                "the old token aB3dE5fG7hJ9kL1mN3pQ5rS7tU9vW1xY3zA5 was rotated",
                "[REDACTED:assigned-secret]",
            ),
        ] {
            assert!(redact_text(text).contains(marker), "{text} stopped being redacted");
        }
    }

    #[test]
    fn a_real_key_whose_body_reads_like_a_placeholder_is_still_redacted() {
        for text in [
            "sk-proj-xxxAbCdEfGhIjKlMnOpQrStUvWxYz0123456789AbCdEf",
            "api_key = sk-EXAMPLEabcAbCdEfGhIjKlMnOpQr0123456789",
            "sk-ant-api03-sampleWvT4bYnZ7rLpD8sJfH3gAcE5uQ1oI6",
            "AKIAIOSFODNN7EXAMPLE",
        ] {
            assert!(
                redact_text(text).contains("[REDACTED:"),
                "{text} survived: a placeholder word inside a random body is a coincidence, \
                 not a declaration"
            );
        }
    }

    fn capture_group_open(pattern: &str) -> Option<usize> {
        let bytes = pattern.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'\\' {
                i += 2;
                continue;
            }
            if bytes[i] == b'(' && bytes.get(i + 1) != Some(&b'?') {
                return Some(i + 1);
            }
            i += 1;
        }
        None
    }

    fn shortest_capture(pattern: &str) -> Option<usize> {
        let open = capture_group_open(pattern)?;
        let brace = pattern[open..].find('{')? + open + 1;
        pattern[brace..].chars().take_while(char::is_ascii_digit).collect::<String>().parse().ok()
    }

    #[test]
    fn a_capturing_shape_can_never_capture_less_than_the_is_credential_length_floor() {
        let mut checked = 0usize;
        for shape in shapes() {
            if shape.re.captures_len() < 2 {
                continue;
            }
            let floor = shortest_capture(shape.re.as_str()).unwrap_or_else(|| {
                panic!("shape `{}` captures with no lower length bound", shape.name)
            });
            assert!(
                floor >= MIN_OPAQUE,
                "shape `{}` can capture {floor} bytes while is_credential drops anything under \
                 {MIN_OPAQUE}, so the floor would veto what the pattern accepted",
                shape.name
            );
            checked += 1;
        }
        assert!(checked >= 4, "no capturing shape was exercised: {checked}");
    }

    #[test]
    fn the_stripe_arm_covers_only_the_documented_spellings_and_base62_rejects_dashes_and_underscores(
    ) {
        for lost in [
            "sk_prod_9xKq2mWvT4bYnZ7rLpD8sJfH3gAcE5uQ1oI6",
            "sk_live_9xKq2mWvT4bYn-Z7rLpD8sJfH_3gAcE5uQ",
        ] {
            assert_eq!(redact_text(lost), lost, "narrowing cost changed without a decision");
        }
        for kept in [
            "sk_live_51H8xQ2eZvKYlo2C9xKq2mWvT4bYnZ7rLpD8sJfH",
            "sk_test_51H8xQ2eZvKYlo2C9xKq2mWvT4bYnZ7rLpD8sJfH",
        ] {
            assert!(redact_text(kept).contains("[REDACTED:api-key]"), "{kept}");
        }
    }

    #[test]
    fn interleaving_separates_opaque_tokens_from_identifiers() {
        for opaque in [
            "aB3dE5fG7hJ9kL1mN3pQ5rS7",
            "3f2b91ce-6d4a-4f0e-9b17-2c5a7e0d8841",
            "wJalrXUtnFEMI/K7MDENG/bPxRfiCYzQ8kLp",
            "QUtJQUlPU0ZPRE5ON0VYQU1QTEU=",
        ] {
            assert!(has_interleaved_class(opaque), "{opaque}");
        }
        for text in [
            "ML_KEM_512_SHARED_SECRET_LENGTH",
            "please-generate-with-openssl-rand-hex-32",
            "correct-horse-battery-2026",
            "REPLACE_ME_WITH_A_REAL_KEY",
        ] {
            assert!(!has_interleaved_class(text), "{text}");
        }
    }

    #[test]
    fn base64_phase_keeps_only_the_sextets_fully_inside_the_value() {
        for (value, phase, engine, expected) in [
            (&b"Man"[..], 0, &STANDARD_NO_PAD, "TWFu"),
            (b"Ma", 0, &STANDARD_NO_PAD, "TW"),
            (b"Man", 1, &STANDARD_NO_PAD, "1hb"),
            (b"Man", 2, &STANDARD_NO_PAD, "NYW"),
            (&[0xfb, 0xff, 0xfe], 0, &STANDARD_NO_PAD, "+//+"),
            (&[0xfb, 0xff, 0xfe], 0, &URL_SAFE_NO_PAD, "-__-"),
        ] {
            assert_eq!(base64_phase(value, phase, engine), expected, "{value:?} phase {phase}");
        }
    }

    #[test]
    fn percent_encode_keeps_unreserved_bytes_and_uppercases_the_rest() {
        assert_eq!(percent_encode(b"aZ09-._~"), "aZ09-._~");
        assert_eq!(percent_encode(b"p@ss w/rd\xff"), "p%40ss%20w%2Frd%FF");
    }
}
