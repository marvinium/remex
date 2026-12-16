use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize};

use crate::agent::openai::{OpenAiPreset, DEEPSEEK_PRESET, OPENAI_PRESET};

fn config_root_from(xdg_config_home: Option<OsString>, home: Option<PathBuf>) -> Option<PathBuf> {
    absolute_dir(xdg_config_home)
        .map(|xdg| xdg.join("remex"))
        .or_else(|| home.map(|home| home.join(".config/remex")))
}

pub(crate) fn home_dir() -> Option<PathBuf> {
    absolute_dir(std::env::var_os("HOME"))
}

pub(crate) fn absolute_dir(value: Option<impl Into<PathBuf>>) -> Option<PathBuf> {
    value.map(Into::into).filter(|p| p.is_absolute())
}

pub(crate) const USER_CONFIG_NAME: &str = "config.json";

pub fn user_config_path() -> Option<PathBuf> {
    config_root_from(std::env::var_os("XDG_CONFIG_HOME"), home_dir())
        .map(|root| root.join(USER_CONFIG_NAME))
}

pub(crate) const DEFAULT_PROVIDER: &str = "deepseek";

const BUILTIN_PROVIDERS: &[(&str, OpenAiPreset)] =
    &[(DEFAULT_PROVIDER, DEEPSEEK_PRESET), ("openai", OPENAI_PRESET)];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub name: String,
    pub base_url: String,
    pub api_key_env: Option<String>,
    pub default_model: Option<String>,
    pub key_origin: KeyOrigin,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum KeyOrigin {
    #[default]
    Environment,
    LoginShell,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiKey {
    NotNeeded,
    Found(String),
    Missing(String),
}

impl ApiKey {
    pub fn usable(&self) -> bool {
        !matches!(self, ApiKey::Missing(_))
    }

    pub fn value(&self) -> Option<&str> {
        match self {
            ApiKey::Found(key) => Some(key),
            _ => None,
        }
    }
}

impl Endpoint {
    fn builtin(name: &str, preset: OpenAiPreset) -> Self {
        Self {
            name: name.to_string(),
            base_url: preset.base_url.to_string(),
            api_key_env: Some(preset.api_key_env.to_string()),
            default_model: Some(preset.default_model.to_string()),
            key_origin: KeyOrigin::Environment,
        }
    }

    pub fn new(name: &str, base_url: &str, api_key_env: Option<&str>) -> Self {
        Self {
            name: name.to_string(),
            base_url: base_url.to_string(),
            api_key_env: api_key_env.map(str::to_string),
            default_model: None,
            key_origin: KeyOrigin::Environment,
        }
    }

    pub fn builtins() -> Vec<Endpoint> {
        BUILTIN_PROVIDERS.iter().map(|(name, preset)| Self::builtin(name, *preset)).collect()
    }

    pub fn resolve_key(&self) -> ApiKey {
        self.resolve_key_with(|name| std::env::var(name).ok())
    }

    pub fn resolve_key_with<F>(&self, get_env: F) -> ApiKey
    where
        F: Fn(&str) -> Option<String>,
    {
        let Some(env) = self.api_key_env.as_deref() else { return ApiKey::NotNeeded };
        match get_env(env).filter(|k| !k.is_empty()) {
            Some(key) => ApiKey::Found(key),
            None => ApiKey::Missing(env.to_string()),
        }
    }

    pub fn key_source_label(&self, key: &ApiKey) -> Option<String> {
        match (key, self.api_key_env.as_deref()) {
            (ApiKey::Found(_), Some(env)) => Some(match self.key_origin {
                KeyOrigin::Environment => format!("env:{env}"),
                KeyOrigin::LoginShell => format!("login-shell:{env}"),
            }),
            (ApiKey::NotNeeded, _) => Some(NO_KEY_LABEL.to_string()),
            _ => None,
        }
    }
}

pub(crate) const NO_KEY_LABEL: &str = "none (this provider sets no api_key_env)";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelRef {
    pub provider: String,
    pub model: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub endpoints: Vec<Endpoint>,
    pub endpoint: Endpoint,
    pub model: Option<String>,
    pub mcp: McpConfig,
    pub warnings: Vec<String>,
}

impl Default for Config {
    fn default() -> Self {
        let endpoints = Endpoint::builtins();
        let endpoint = endpoints[0].clone();
        Self { endpoints, endpoint, model: None, mcp: McpConfig::default(), warnings: Vec::new() }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(transparent)]
pub struct McpConfig {
    pub servers: BTreeMap<String, McpServerConfig>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct McpServerConfig {
    pub command: Option<String>,
    pub args: Vec<String>,
    pub env: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub tools: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawConfig {
    providers: serde_json::Map<String, serde_json::Value>,
    model: Option<String>,
    mcp_servers: McpConfig,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawEndpoint {
    #[serde(deserialize_with = "de_trimmed")]
    base_url: Option<String>,
    #[serde(deserialize_with = "de_trimmed")]
    api_key_env: Option<String>,
}

impl Config {
    pub fn discover() -> Result<Self, String> {
        Self::load(user_config_path().as_deref())
    }

    pub fn load(path: Option<&Path>) -> Result<Self, String> {
        let mut warnings = Vec::new();
        let document = match path {
            Some(path) => read_layer(path, &mut warnings)?,
            None => None,
        };
        let document = document.unwrap_or_else(|| serde_json::Value::Object(Default::default()));
        let raw: RawConfig = serde_json::from_value(document)
            .map_err(|e| format!("the config does not load: {e}"))?;
        let origin = path.map(|p| p.display().to_string()).unwrap_or_default();
        let mut config = Config {
            endpoints: resolve_endpoints(raw.providers, &origin, &mut warnings),
            mcp: raw.mcp_servers,
            ..Config::default()
        };
        if let Err(why) = config.apply_model_flag(raw.model.as_deref()) {
            let also = warnings.iter().map(|w| format!("\nalso: {w}")).collect::<String>();
            return Err(format!("{origin}: the \"model\" key: {why}{also}"));
        }
        config.warnings = warnings;
        Ok(config)
    }

    pub fn apply_model_flag(&mut self, spec: Option<&str>) -> Result<(), String> {
        if let Some(target) = spec.map(|s| self.model_ref(s)).transpose()?.flatten() {
            self.select(&target.provider, target.model);
        }
        Ok(())
    }

    pub fn endpoint_named(&self, name: &str) -> Option<&Endpoint> {
        self.endpoints.iter().find(|e| e.name == name)
    }

    pub fn model_ref(&self, spec: &str) -> Result<Option<ModelRef>, String> {
        let spec = spec.trim();
        if spec.is_empty() {
            return Ok(None);
        }
        let (head, rest) = spec.split_once('/').unwrap_or((spec, ""));
        if self.endpoint_named(head).is_none() {
            return Err(self.names_no_provider(spec));
        }
        let model = Some(rest.trim()).filter(|m| !m.is_empty()).map(str::to_string);
        Ok(Some(ModelRef { provider: head.to_string(), model }))
    }

    fn names_no_provider(&self, spec: &str) -> String {
        let providers: Vec<&str> = self.endpoints.iter().map(|e| e.name.as_str()).collect();
        format!(
            "\"{spec}\" names no provider; write provider/model, as in \"{DEFAULT_PROVIDER}/{spec}\" \
             (providers: {})",
            providers.join(", ")
        )
    }

    pub fn select(&mut self, provider: &str, model: Option<String>) -> bool {
        let Some(endpoint) = self.endpoint_named(provider).cloned() else { return false };
        self.endpoint = endpoint;
        self.model = model;
        true
    }

    pub fn adopt_login_shell_key(&mut self) {
        let ApiKey::Missing(name) = self.endpoint.resolve_key() else { return };
        if let Some(key) = crate::agent::login_shell::ask_login_shell(&name) {
            std::env::set_var(&name, key);
            self.endpoint.key_origin = KeyOrigin::LoginShell;
        }
    }

    pub fn model(&self) -> String {
        self.model.clone().or_else(|| self.endpoint.default_model.clone()).unwrap_or_default()
    }

    pub fn validate_mcp(&self) -> Result<(), String> {
        let mut bad: Vec<String> = Vec::new();
        for (name, server) in &self.mcp.servers {
            if let Some(why) = mcp_server_name_defect(name) {
                bad.push(format!("server name {name:?} {why}"));
            }
            if server.command.as_deref().map(str::trim).is_none_or(str::is_empty) {
                bad.push(format!("server {name:?} has no command"));
            }
        }
        if bad.is_empty() {
            return Ok(());
        }
        Err(format!(
            "invalid mcp_servers in config.json (Remex refuses to start rather than skip a server \
             you configured):\n  {}\nEach entry under mcp_servers needs \"command\": \"<exe>\", \
             and its name must match [a-z0-9][a-z0-9-]* — mcp_call addresses the server by it.{}",
            bad.join("\n  "),
            self.warnings.iter().map(|w| format!("\nalso: {w}")).collect::<String>()
        ))
    }

    pub fn key_env_names(&self) -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        let keys = self.endpoints.iter().filter_map(|e| e.api_key_env.clone());
        let server_env = self.mcp.servers.values().flat_map(|s| s.env.iter().cloned());
        for env in keys.chain(server_env) {
            if !names.contains(&env) {
                names.push(env);
            }
        }
        names
    }
}

fn provider_name_defect(name: &str) -> Option<&'static str> {
    if name.is_empty() {
        return Some("is blank");
    }
    if !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return Some("may hold only letters, digits, '-' and '_'");
    }
    None
}

fn resolve_endpoints(
    declared: serde_json::Map<String, serde_json::Value>,
    origin: &str,
    warnings: &mut Vec<String>,
) -> Vec<Endpoint> {
    let mut endpoints = Endpoint::builtins();
    for (name, value) in declared {
        if let Some(why) = provider_name_defect(&name) {
            warnings.push(format!("ignored provider {name:?} in {origin}: its name {why}"));
            continue;
        }
        let Ok(raw) = serde_json::from_value::<RawEndpoint>(value) else { continue };
        if let Some(builtin) = endpoints.iter_mut().find(|e| e.name == name) {
            if let Some(base_url) = raw.base_url {
                builtin.base_url = base_url;
                builtin.default_model = None;
            }
            if let Some(env) = raw.api_key_env {
                builtin.api_key_env = Some(env);
            }
            continue;
        }
        let Some(base_url) = raw.base_url else {
            warnings.push(format!(
                "ignored provider {name:?} in {origin}: a provider Remex does not know needs a \
                 \"base_url\""
            ));
            continue;
        };
        endpoints.push(Endpoint::new(&name, &base_url, raw.api_key_env.as_deref()));
    }
    endpoints
}

fn mcp_server_name_defect(name: &str) -> Option<&'static str> {
    if name.is_empty() {
        return Some("is blank");
    }
    if !name.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit()) {
        return Some("must start with a lowercase letter or a digit");
    }
    if !name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-') {
        return Some("may hold only lowercase letters, digits and '-'");
    }
    None
}

fn read_layer(
    path: &Path,
    warnings: &mut Vec<String>,
) -> Result<Option<serde_json::Value>, String> {
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("cannot read {}: {err}", path.display())),
    };
    if content.trim().is_empty() {
        return Ok(None);
    }
    let not_json = |err: serde_json::Error| format!("{} is not valid JSON: {err}", path.display());
    serde_json::from_str::<UniqueKeys>(&content).map_err(not_json)?;
    let mut layer: serde_json::Value = serde_json::from_str(&content).map_err(not_json)?;
    if !layer.is_object() {
        return Err(format!("{} does not hold a JSON object", path.display()));
    }
    let mut found = Defects::default();
    found.walk(&mut layer, &SURFACE, &mut Vec::new());
    for key in found.unknown {
        warnings.push(format!("unknown key {key:?} in {}", path.display()));
    }
    let (fatal, dropped): (Vec<_>, Vec<_>) = found
        .mistyped
        .into_iter()
        .partition(|(key, _)| key.split('.').next() == Some(FAIL_CLOSED_SECTION));
    for (key, why) in dropped {
        warnings.push(format!("ignored mistyped key {key:?} in {}: {why}", path.display()));
    }
    if !fatal.is_empty() {
        let lines: Vec<String> = fatal.iter().map(|(key, why)| format!("{key}: {why}")).collect();
        return Err(format!(
            "{} has MCP keys of the wrong type (Remex refuses to start rather than run a \
             server differently from how you wrote it):\n  {}",
            path.display(),
            lines.join("\n  ")
        ));
    }
    Ok(Some(layer))
}

struct UniqueKeys;

impl<'de> Deserialize<'de> for UniqueKeys {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(UniqueKeys)
    }
}

impl<'de> serde::de::Visitor<'de> for UniqueKeys {
    type Value = UniqueKeys;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_bool<E>(self, _: bool) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_i64<E>(self, _: i64) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_u64<E>(self, _: u64) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_f64<E>(self, _: f64) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_str<E>(self, _: &str) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_unit<E>(self) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self, A::Error> {
        while seq.next_element::<UniqueKeys>()?.is_some() {}
        Ok(self)
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Self, A::Error> {
        let mut seen = std::collections::HashSet::new();
        while let Some(key) = map.next_key::<String>()? {
            if !seen.insert(key.clone()) {
                return Err(serde::de::Error::custom(format!("duplicate key {key:?}")));
            }
            map.next_value::<UniqueKeys>()?;
        }
        Ok(self)
    }
}

#[derive(Default)]
struct Defects {
    unknown: Vec<String>,
    mistyped: Vec<(String, String)>,
}

impl Defects {
    fn walk(&mut self, value: &mut serde_json::Value, node: &'static Node, path: &mut Vec<String>) {
        let Some(table) = value.as_object_mut() else {
            return;
        };
        let keys: Vec<String> = table.keys().cloned().collect();
        for key in keys {
            path.push(key.clone());
            match (node.child(&key), table.get_mut(&key)) {
                (Some(child), Some(slot)) => {
                    self.walk(slot, child, path);
                    let shape = match child {
                        Node::Leaf(check) => check(slot),
                        Node::Table(_) | Node::Named(_) if slot.is_object() => Ok(()),
                        Node::Table(_) | Node::Named(_) => {
                            Err(format!("expected an object, found {slot}"))
                        }
                    };
                    if let Err(why) = shape {
                        self.mistyped.push((path.join("."), why));
                        table.remove(&key);
                    }
                }
                (None, _) => {
                    self.unknown.push(path.join("."));
                    table.remove(&key);
                }
                (Some(_), None) => {}
            }
            path.pop();
        }
    }
}

type Check = fn(&serde_json::Value) -> Result<(), String>;

enum Node {
    Leaf(Check),
    Table(&'static [(&'static str, Node)]),
    Named(&'static Node),
}

fn typed<T: serde::de::DeserializeOwned>(value: &serde_json::Value) -> Result<(), String> {
    T::deserialize(value).map(|_| ()).map_err(|e| e.to_string())
}

const STRING: Node = Node::Leaf(typed::<String>);
const OPT_STRING: Node = Node::Leaf(typed::<Option<String>>);
const STRINGS: Node = Node::Leaf(typed::<Vec<String>>);

const PROVIDER: Node = Node::Table(&[("base_url", STRING), ("api_key_env", STRING)]);

const SERVER: Node = Node::Table(&[
    ("command", OPT_STRING),
    ("args", STRINGS),
    ("env", STRINGS),
    ("cwd", Node::Leaf(typed::<Option<PathBuf>>)),
    ("tools", STRINGS),
]);

const SURFACE: Node = Node::Table(&[
    ("providers", Node::Named(&PROVIDER)),
    ("model", OPT_STRING),
    ("mcp_servers", Node::Named(&SERVER)),
]);

const FAIL_CLOSED_SECTION: &str = "mcp_servers";

impl Node {
    fn child(&'static self, key: &str) -> Option<&'static Node> {
        match self {
            Node::Leaf(_) => None,
            Node::Table(entries) => entries.iter().find(|(k, _)| *k == key).map(|(_, n)| n),
            Node::Named(shape) => Some(shape),
        }
    }
}

fn de_trimmed<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    let raw = String::deserialize(d)?;
    Ok(Some(raw).filter(|s| !s.trim().is_empty()).map(|s| s.trim().to_string()))
}

#[cfg(test)]
#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn write_file(dir: &Path, name: &str, content: &str) -> PathBuf {
        let path = dir.join(name);
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(content.as_bytes()).unwrap();
        path
    }

    fn loaded(path: &Path) -> Config {
        Config::load(Some(path)).expect("the config loads")
    }

    fn on(provider: &str) -> Config {
        let mut c = Config::default();
        assert!(c.select(provider, None), "{provider} is built in");
        c
    }

    #[test]
    fn every_section_loads_and_a_partial_override_keeps_the_other_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_file(
            dir.path(),
            "s.json",
            r#"{"providers": {"gw": {"base_url": "https://gw.example.com/v1", "api_key_env": "GW_TOKEN"}},
               "model": "gw/gpt-5.1",
               "mcp_servers": {"github": {"command": "npx", "args": ["-y", "@mcp/github"], "env": ["GITHUB_TOKEN"], "cwd": "sub"}}}"#,
        );
        let c = loaded(&path);
        assert_eq!(c.endpoint.name, "gw");
        assert_eq!(c.endpoint.base_url, "https://gw.example.com/v1");
        assert_eq!(c.endpoint.api_key_env.as_deref(), Some("GW_TOKEN"));
        assert_eq!(c.model(), "gpt-5.1");
        let server = c.mcp.servers.get("github").expect("the server loads");
        assert_eq!(server.command.as_deref(), Some("npx"));
        assert_eq!(server.args, ["-y", "@mcp/github"]);
        assert_eq!(server.env, ["GITHUB_TOKEN"], "names, never values");
        assert_eq!(server.cwd, Some(PathBuf::from("sub")));
        assert!(server.tools.is_empty(), "empty means every advertised tool");
        assert!(c.warnings.is_empty(), "{:?}", c.warnings);
    }

    #[test]
    fn defaults_are_sensible() {
        let c = Config::default();
        assert_eq!(c.endpoint.name, DEFAULT_PROVIDER);
        assert!(c.model.is_none());
        assert_eq!(DEFAULT_PROVIDER, "deepseek");
        assert_eq!(c.model(), "deepseek-flash");
        assert_eq!(c.endpoint.api_key_env.as_deref(), Some("DEEPSEEK_API_KEY"));
        assert_eq!(c.endpoint.base_url, "https://api.deepseek.com");
        assert!(c.mcp.servers.is_empty());
        assert!(c.warnings.is_empty());
    }
    #[test]
    fn an_unknown_key_is_reported_and_the_rest_of_the_file_still_loads() {
        let dir = tempfile::tempdir().unwrap();
        let cases: &[(&str, &str, &str)] = &[
            ("a top-level typo", r#"{"prvider": "deepseek", "model": "deepseek/m"}"#, "prvider"),
            (
                "a removed key",
                r#"{"bash_timeout_ms": 5000, "model": "deepseek/m"}"#,
                "bash_timeout_ms",
            ),
            ("a removed section", r#"{"dispatch": {"parallel": false}}"#, "dispatch"),
            (
                "a typo beside a known section",
                r#"{"mcp_servers": {"github": {"command": "npx"}}, "nope": []}"#,
                "nope",
            ),
            (
                "a typo inside a server entry",
                r#"{"mcp_servers": {"github": {"comand": "npx"}}}"#,
                "mcp_servers.github.comand",
            ),
            (
                "a removed key of a server entry",
                r#"{"mcp_servers": {"g": {"enabled": false}}}"#,
                "enabled",
            ),
        ];
        for (case, text, named) in cases {
            let path = write_file(dir.path(), "u.json", text);
            let c = loaded(&path);
            assert!(
                c.warnings.iter().any(|w| w.contains(named)),
                "{case}: {named} was not reported: {:?}",
                c.warnings
            );
            assert!(c.warnings.iter().all(|w| w.starts_with("unknown key")), "{case}");
        }
        let path = write_file(dir.path(), "named.json", r#"{"nope": 1}"#);
        let c = loaded(&path);
        assert!(c.warnings[0].contains("named.json"), "{:?}", c.warnings);
    }

    #[test]
    fn a_known_file_reports_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_file(
            dir.path(),
            "full.json",
            r#"{"providers": {"deepseek": {"base_url": "https://x", "api_key_env": "DS"},
               "local": {"base_url": "http://127.0.0.1:8080/v1"}}, "model": "local/m",
               "mcp_servers": {"github": {"command": "npx", "args": [], "env": [],
                 "cwd": ".", "tools": []}}}"#,
        );
        let c = loaded(&path);
        assert!(c.warnings.is_empty(), "{:?}", c.warnings);
    }
    #[test]
    fn the_model_flag_replaces_the_configs_model_and_its_provider() {
        let dir = tempfile::tempdir().unwrap();
        let user = write_file(dir.path(), "user.json", r#"{"model": "openai/gpt-5.5"}"#);
        let mut c = loaded(&user);
        assert_eq!((c.endpoint.name.as_str(), c.model()), ("openai", "gpt-5.5".to_string()));
        c.apply_model_flag(Some("deepseek/ds-cli")).unwrap();
        assert_eq!((c.endpoint.name.as_str(), c.model()), ("deepseek", "ds-cli".to_string()));
        c.apply_model_flag(None).unwrap();
        assert_eq!(c.model.as_deref(), Some("ds-cli"));
        let refused = c.apply_model_flag(Some("ds-cli")).unwrap_err();
        assert!(refused.contains("\"deepseek/ds-cli\""), "the refusal shows the fix: {refused}");
        assert_eq!(c.model.as_deref(), Some("ds-cli"), "a refused flag changes nothing");
    }

    fn load_error(path: &Path) -> String {
        Config::load(Some(path)).expect_err("the file must refuse to load")
    }

    #[test]
    fn a_config_file_that_is_not_valid_json_refuses_to_start_and_names_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let cases: &[(&str, &str)] = &[
            ("a trailing comma", "{\"model\": \"m\",\n}"),
            ("garbage", "{this is not valid json @@@"),
            ("a non-object document", "[\"std/**\"]"),
        ];
        for (i, (case, body)) in cases.iter().enumerate() {
            let bad = write_file(dir.path(), &format!("bad{i}.json"), body);
            let err = load_error(&bad);
            assert!(err.contains(&bad.display().to_string()), "{case}: {err}");
        }
        let trailing = write_file(dir.path(), "trailing.json", "{\"model\": \"m\",\n}");
        assert!(load_error(&trailing).contains("line 2"), "the serde position survives");
    }

    #[test]
    fn a_key_written_twice_in_one_object_refuses_to_start_and_names_the_key_and_its_line() {
        let dir = tempfile::tempdir().unwrap();
        let cases: &[(&str, &str, &str)] = &[
            (
                "a repeated section",
                "{\"mcp_servers\": {\"a\": {\"command\": \"x\"}},\n \"mcp_servers\": {}}",
                "\"mcp_servers\"",
            ),
            (
                "a repeated server",
                "{\"mcp_servers\": {\"a\": {\"command\": \"x\"},\n \"a\": {\"command\": \"y\"}}}",
                "\"a\"",
            ),
            (
                "a repeated field",
                "{\"providers\": {\"gw\": {\"base_url\": \"https://a\",\n \"base_url\": \"https://b\"}}}",
                "\"base_url\"",
            ),
        ];
        for (i, (case, body, key)) in cases.iter().enumerate() {
            let path = write_file(dir.path(), &format!("dup{i}.json"), body);
            let err = load_error(&path);
            assert!(err.contains(&path.display().to_string()), "{case}: {err}");
            assert!(err.contains(&format!("duplicate key {key}")), "{case}: {err}");
            assert!(err.contains("line 2"), "{case}: {err}");
        }
        let same_name_elsewhere = write_file(
            dir.path(),
            "fine.json",
            "{\"providers\": {\"a\": {\"base_url\": \"https://a\"}, \"b\": {\"base_url\": \"https://b\"}}}",
        );
        assert!(Config::load(Some(&same_name_elsewhere)).is_ok());
    }

    #[test]
    fn an_empty_or_missing_config_file_loads_as_no_settings() {
        let dir = tempfile::tempdir().unwrap();
        let empty = write_file(dir.path(), "empty.json", "  \n");
        assert_eq!(loaded(&empty), Config::default());
        assert_eq!(loaded(&dir.path().join("missing.json")), Config::default());
        assert_eq!(Config::load(None).unwrap(), Config::default());
    }

    #[test]
    fn a_mistyped_mcp_key_refuses_to_start() {
        let dir = tempfile::tempdir().unwrap();
        let cases: &[(&str, &str)] = &[
            (
                "mcp_servers.fs.tools",
                r#"{"mcp_servers": {"fs": {"command": "x", "tools": "read"}}}"#,
            ),
            ("mcp_servers", r#"{"mcp_servers": ["fs"]}"#),
        ];
        for (i, (key, body)) in cases.iter().enumerate() {
            let bad = write_file(dir.path(), &format!("p{i}.json"), body);
            let err = load_error(&bad);
            assert!(err.contains(key), "{key}: {err}");
            assert!(err.contains(&bad.display().to_string()), "{key}: {err}");
        }
    }

    #[test]
    fn a_mistyped_unrelated_key_is_dropped_alone_with_a_warning() {
        let dir = tempfile::tempdir().unwrap();
        let user = write_file(
            dir.path(),
            "user.json",
            r#"{"providers": {"gw": {"base_url": 7}, "x": 3}, "model": "deepseek/m"}"#,
        );
        let c = loaded(&user);
        assert_eq!(c.model.as_deref(), Some("m"), "the rest of the file still lands");
        for key in ["\"providers.gw.base_url\"", "\"providers.x\""] {
            assert!(
                c.warnings.iter().any(|w| w.contains("ignored mistyped key") && w.contains(key)),
                "{key}: {:?}",
                c.warnings
            );
        }
        assert!(c.endpoint_named("gw").is_none(), "a provider left with no base_url is ignored");
    }

    #[test]
    fn a_provider_with_a_bad_name_or_no_base_url_is_ignored_with_a_warning() {
        let dir = tempfile::tempdir().unwrap();
        let cases: &[(&str, &str, &str)] = &[
            ("a slash in the name", r#"{"a/b": {"base_url": "https://x"}}"#, "a/b"),
            ("a space in the name", r#"{"my gw": {"base_url": "https://x"}}"#, "my gw"),
            ("a blank name", r#"{"": {"base_url": "https://x"}}"#, "is blank"),
            ("a new name without a base_url", r#"{"gw": {"api_key_env": "K"}}"#, "base_url"),
            ("a blank base_url", r#"{"gw": {"base_url": "  "}}"#, "base_url"),
        ];
        for (case, providers, named) in cases {
            let text = format!(r#"{{"providers": {providers}}}"#);
            let c = loaded(&write_file(dir.path(), "p.json", &text));
            assert!(
                c.warnings.iter().any(|w| w.starts_with("ignored provider") && w.contains(named)),
                "{case}: {:?}",
                c.warnings
            );
            assert_eq!(c.endpoints.len(), Endpoint::builtins().len(), "{case}");
        }
        for name in ["gw", "GW-2", "local_llm", "0"] {
            let text = format!(r#"{{"providers": {{"{name}": {{"base_url": "https://x"}}}}}}"#);
            let c = loaded(&write_file(dir.path(), "p.json", &text));
            assert!(c.endpoint_named(name).is_some(), "{name}: {:?}", c.warnings);
        }
    }

    #[test]
    fn only_an_absolute_value_counts_as_a_directory_so_nothing_lands_in_the_project() {
        let cases: &[(Option<&str>, Option<&str>)] = &[
            (Some("/home/u"), Some("/home/u")),
            (Some(""), None),
            (Some("home/u"), None),
            (Some("."), None),
            (None, None),
        ];
        for (value, want) in cases {
            assert_eq!(
                absolute_dir(value.map(OsString::from)),
                want.map(PathBuf::from),
                "{value:?}"
            );
        }
    }

    #[test]
    fn config_root_ignores_an_unusable_xdg_config_home_in_favour_of_home() {
        let home = || Some(PathBuf::from("/home/u"));
        let cases: &[(Option<&str>, Option<PathBuf>, Option<&str>)] = &[
            (Some("/xdg"), home(), Some("/xdg/remex")),
            (None, home(), Some("/home/u/.config/remex")),
            (Some(""), home(), Some("/home/u/.config/remex")),
            (Some("rel"), home(), Some("/home/u/.config/remex")),
            (Some("rel"), None, None),
            (None, None, None),
        ];
        for (xdg, home, want) in cases {
            assert_eq!(
                config_root_from(xdg.map(OsString::from), home.clone()),
                want.map(PathBuf::from),
                "xdg={xdg:?} home={home:?}"
            );
        }
    }

    #[test]
    fn a_model_always_starts_with_a_provider_name() {
        let mut c = Config::default();
        c.endpoints.push(Endpoint::new("gw", "https://gw", None));
        let r = |p: &str, m: Option<&str>| {
            Ok(Some(ModelRef { provider: p.into(), model: m.map(str::to_string) }))
        };
        let cases: &[(&str, Result<Option<ModelRef>, ()>)] = &[
            ("gw/gpt-5.1", r("gw", Some("gpt-5.1"))),
            ("gw/Qwen/Qwen3", r("gw", Some("Qwen/Qwen3"))),
            (" deepseek/v4 ", r("deepseek", Some("v4"))),
            ("openai", r("openai", None)),
            ("gw", r("gw", None)),
            ("gw/", r("gw", None)),
            ("", Ok(None)),
            ("   ", Ok(None)),
            ("nope", Err(())),
            ("nope/m", Err(())),
            ("GW/m", Err(())),
        ];
        for (spec, want) in cases {
            assert_eq!(c.model_ref(spec).map_err(|_| ()), *want, "{spec:?}");
        }
    }

    #[test]
    fn a_model_without_a_provider_is_refused_with_the_fix_and_the_provider_names() {
        let mut c = Config::default();
        c.endpoints.push(Endpoint::new("gw", "https://gw", None));
        let why = c.model_ref("nope").unwrap_err();
        assert!(why.contains("\"deepseek/nope\""), "{why}");
        assert!(why.contains("deepseek, openai, gw"), "{why}");
    }

    #[test]
    fn a_config_model_without_a_provider_refuses_to_load_and_shows_the_fix() {
        let dir = tempfile::tempdir().unwrap();
        let user = write_file(dir.path(), "user.json", r#"{"model": "nope"}"#);
        let why = load_error(&user);
        assert!(why.contains(&user.display().to_string()), "{why}");
        assert!(why.contains("\"deepseek/nope\""), "{why}");
    }

    #[test]
    fn a_model_refusal_carries_the_warning_about_the_provider_it_names() {
        let dir = tempfile::tempdir().unwrap();
        let user = write_file(
            dir.path(),
            "user.json",
            r#"{"providers": {"gw": {"api_key_env": "GW"}}, "model": "gw/m"}"#,
        );
        let why = load_error(&user);
        assert!(why.contains("\"gw/m\" names no provider"), "{why}");
        assert!(why.contains("\nalso: ") && why.contains("gw"), "{why}");
    }

    #[test]
    fn a_user_entry_overrides_only_the_fields_it_sets_on_a_builtin() {
        let dir = tempfile::tempdir().unwrap();
        let cases: &[(&str, &str, Option<&str>, Option<&str>)] = &[
            (
                r#"{"openai": {"base_url": "https://gw/v1"}}"#,
                "https://gw/v1",
                Some("OPENAI_API_KEY"),
                None,
            ),
            (
                r#"{"openai": {"api_key_env": "GW_KEY"}}"#,
                OPENAI_PRESET.base_url,
                Some("GW_KEY"),
                Some("gpt-5.1"),
            ),
            (
                r#"{"deepseek": {}}"#,
                DEEPSEEK_PRESET.base_url,
                Some("DEEPSEEK_API_KEY"),
                Some("deepseek-flash"),
            ),
        ];
        for (providers, url, env, default_model) in cases {
            let text = format!(r#"{{"providers": {providers}}}"#);
            let c = loaded(&write_file(dir.path(), "o.json", &text));
            let name = if providers.contains("openai") { "openai" } else { "deepseek" };
            let e = c.endpoint_named(name).expect("a built-in always exists");
            assert_eq!(e.base_url, *url, "{providers}");
            assert_eq!(e.api_key_env.as_deref(), *env, "{providers}");
            assert_eq!(e.default_model.as_deref(), *default_model, "{providers}");
            assert!(c.warnings.is_empty(), "{:?}", c.warnings);
        }
        let ds = loaded(&write_file(
            dir.path(),
            "d.json",
            r#"{"providers": {"deepseek": {"base_url": "https://x"}}}"#,
        ));
        let e = ds.endpoint_named("deepseek").expect("a built-in always exists");
        assert_eq!(
            (e.base_url.as_str(), e.default_model.as_deref(), e.api_key_env.as_deref()),
            ("https://x", None, Some("DEEPSEEK_API_KEY")),
            "another base_url may serve other models, so only the key survives"
        );
    }

    #[test]
    fn a_provider_without_api_key_env_needs_no_key_and_finds_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_file(
            dir.path(),
            "l.json",
            r#"{"providers": {"local": {"base_url": "http://127.0.0.1:8080/v1"}}, "model": "local"}"#,
        );
        let c = loaded(&path);
        assert_eq!(c.endpoint.api_key_env, None);
        assert_eq!(c.model, None);
        assert_eq!(c.model(), "", "a user entry has no default model");
        let every_env = |_: &str| Some("would-leak".to_string());
        assert_eq!(c.endpoint.resolve_key_with(every_env), ApiKey::NotNeeded);
        assert_eq!(c.endpoint.key_source_label(&ApiKey::NotNeeded).as_deref(), Some(NO_KEY_LABEL));
    }

    #[test]
    fn every_provider_reads_only_its_own_key_so_a_key_never_travels_to_another_url() {
        let mut c = Config::default();
        c.endpoints.push(Endpoint::new("gw", "https://gw", Some("GW_TOKEN")));
        let env: std::collections::HashMap<String, String> = c
            .endpoints
            .iter()
            .map(|e| {
                let name = e.api_key_env.clone().expect("every entry here has a key");
                (name, format!("key-for-{}", e.base_url))
            })
            .collect();
        for name in ["openai", "deepseek", "gw"] {
            let mut picked = c.clone();
            assert!(picked.select(name, None));
            let key = picked.endpoint.resolve_key_with(|var| env.get(var).cloned());
            assert_eq!(
                key.value(),
                Some(format!("key-for-{}", picked.endpoint.base_url).as_str()),
                "{name}"
            );
        }
    }

    #[test]
    fn the_key_source_names_where_the_key_came_from_and_never_its_value() {
        let found = ApiKey::Found("sk-secret-value".to_string());
        let cases = [
            (KeyOrigin::Environment, "env:DEEPSEEK_API_KEY"),
            (KeyOrigin::LoginShell, "login-shell:DEEPSEEK_API_KEY"),
        ];
        for (key_origin, label) in cases {
            let ds = Endpoint { key_origin, ..on("deepseek").endpoint };
            assert_eq!(ds.key_source_label(&found).as_deref(), Some(label), "{key_origin:?}");
        }
        let ds = Endpoint { key_origin: KeyOrigin::LoginShell, ..on("deepseek").endpoint };
        assert_eq!(ds.key_source_label(&ApiKey::Missing("DEEPSEEK_API_KEY".into())), None);
    }

    #[test]
    fn a_key_is_read_only_from_the_providers_own_variable_and_an_empty_one_is_missing() {
        let ds = on("deepseek").endpoint;
        let only_deepseek = |name: &str| (name == "DEEPSEEK_API_KEY").then(|| "sk-ds".to_string());
        assert_eq!(ds.resolve_key_with(only_deepseek), ApiKey::Found("sk-ds".to_string()));
        assert_eq!(
            ds.key_source_label(&ds.resolve_key_with(only_deepseek)).as_deref(),
            Some("env:DEEPSEEK_API_KEY")
        );
        assert_eq!(
            ds.resolve_key_with(|_| Some(String::new())),
            ApiKey::Missing("DEEPSEEK_API_KEY".to_string())
        );
        assert_eq!(
            on("openai").endpoint.resolve_key_with(only_deepseek),
            ApiKey::Missing("OPENAI_API_KEY".to_string()),
            "another provider's key is not used"
        );
    }

    #[test]
    fn key_env_names_cover_every_provider_and_every_mcp_server_env_once() {
        let mut c = Config::default();
        c.endpoints.push(Endpoint::new("gw", "https://gw", Some("OPENAI_API_KEY")));
        c.endpoints.push(Endpoint::new("local", "http://127.0.0.1", None));
        for (name, env) in [("a", ["GH_PAT", "OPENAI_API_KEY"]), ("b", ["GH_PAT", "SENTRY_DSN"])] {
            let server = McpServerConfig {
                env: env.map(String::from).to_vec(),
                ..McpServerConfig::default()
            };
            c.mcp.servers.insert(name.to_string(), server);
        }
        assert_eq!(
            c.key_env_names(),
            ["DEEPSEEK_API_KEY", "OPENAI_API_KEY", "GH_PAT", "SENTRY_DSN"]
        );
    }

    #[test]
    fn a_server_without_a_command_fails_startup_and_names_any_unknown_key_beside_it() {
        let dir = tempfile::tempdir().unwrap();
        let cases: &[(&str, &str, &str)] = &[
            (
                "an unknown key leaves no command",
                r#"{"mcp_servers": {"github": {"nope": "npx"}}}"#,
                "nope",
            ),
            ("an empty command", r#"{"mcp_servers": {"github": {"command": ""}}}"#, "github"),
            ("a blank command", r#"{"mcp_servers": {"github": {"command": "   "}}}"#, "github"),
        ];
        for (case, text, named) in cases {
            let path = write_file(dir.path(), "c.json", text);
            let c = loaded(&path);
            let err = c.validate_mcp().expect_err(case);
            assert!(err.contains("github"), "{case}: the message names the server: {err}");
            assert!(err.contains("mcp_servers"), "{case}: and the section: {err}");
            assert!(err.contains(named), "{case}: and {named}: {err}");
        }
    }

    #[test]
    fn a_server_name_outside_the_grammar_fails_startup() {
        let dir = tempfile::tempdir().unwrap();
        let bad = ["GitHub", "-github", "git hub", "git.hub", "my__server", "my_server", ""];
        for name in bad {
            let text = format!(r#"{{"mcp_servers": {{"{name}": {{"command": "npx"}}}}}}"#);
            let path = write_file(dir.path(), "c.json", &text);
            let c = loaded(&path);
            let err = c.validate_mcp().expect_err(name);
            assert!(err.contains("mcp_servers"), "{name}: {err}");
            assert!(err.contains(name) || name.is_empty(), "{name}: {err}");
        }
        for name in ["github", "g", "server-2", "0"] {
            let text = format!(r#"{{"mcp_servers": {{"{name}": {{"command": "npx"}}}}}}"#);
            let path = write_file(dir.path(), "c.json", &text);
            assert!(loaded(&path).validate_mcp().is_ok(), "{name}");
        }
    }

    #[test]
    fn validate_mcp_lists_every_bad_entry() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_file(
            dir.path(),
            "c.json",
            r#"{"mcp_servers": {"BAD": {"command": "npx"}, "alsobad": {"tools": ["x"]}}}"#,
        );
        let err = loaded(&path).validate_mcp().unwrap_err();
        assert!(err.contains("BAD"), "{err}");
        assert!(err.contains("alsobad"), "{err}");
        assert!(err.contains("refuses to start"), "the house form: {err}");
        assert!(Config::default().validate_mcp().is_ok(), "an absent section is usable");
    }
}
