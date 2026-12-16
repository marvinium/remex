use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use globset::{Glob, GlobSet, GlobSetBuilder};

use crate::agent::backend::{ToolDefinition, ToolUse};
use crate::agent::error::ToolError;

const ENV_PATTERNS: &[&str] = &[".env", ".env.*"];
const ENV_TEMPLATE_PREFIX: &str = ".env.";
const ENV_TEMPLATE_SUFFIXES: &[&str] = &["example", "sample", "template", "dist"];

const PROTECTED_PATTERNS: &[&str] = &[
    "*.pem",
    "*.key",
    "id_rsa",
    "id_rsa.*",
    "id_dsa",
    "id_dsa.*",
    "id_ecdsa",
    "id_ecdsa.*",
    "id_ed25519",
    "id_ed25519.*",
    "*.p12",
    "*.pfx",
    ".netrc",
    ".git-credentials",
    ".ssh/**",
    ".aws/credentials",
    "*.kdbx",
    "*.jks",
    "*.keystore",
    "*.p8",
    "*.ovpn",
    ".npmrc",
    ".pypirc",
    ".htpasswd",
    ".dockercfg",
];

const CREDENTIAL_REFUSAL: &str = "looks like a secret/credential file; Remex never reads one. \
     Ask the user for what you need from it instead.";

#[derive(Debug, Clone)]
pub struct ToolContext {
    root: PathBuf,
    protected: Arc<ProtectedNames>,
    protected_files: Arc<Vec<ProtectedFile>>,
    secret_index: Arc<RwLock<Arc<crate::agent::redact::SecretIndex>>>,
}

impl ToolContext {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        let raw_root = root.into();
        let root = std::fs::canonicalize(&raw_root).unwrap_or(raw_root);
        let context = Self {
            root,
            protected: Arc::new(ProtectedNames::new()),
            protected_files: Arc::default(),
            secret_index: Arc::default(),
        };
        context.set_key_env_always(&[]);
        match crate::agent::config::user_config_path() {
            Some(config) => context.protecting(&config),
            None => context,
        }
    }

    pub fn protecting(mut self, file: &Path) -> Self {
        let mut files = self.protected_files.as_ref().clone();
        files.push(ProtectedFile::new(file));
        self.protected_files = Arc::new(files);
        self
    }

    pub fn set_secret_index(&self, index: crate::agent::redact::SecretIndex) {
        if let Ok(mut slot) = self.secret_index.write() {
            *slot = Arc::new(index);
        }
    }

    pub fn set_key_env_always(&self, names: &[String]) {
        let always: Vec<&str> = names.iter().map(String::as_str).collect();
        let env_vars = crate::agent::redact::selected_env_vars(
            crate::agent::redact::DEFAULT_SECRET_ENV,
            &always,
        );
        self.set_secret_index(crate::agent::redact::SecretIndex::from_labeled_pairs(
            env_vars.iter().map(|(name, value)| (format!("env:{name}"), value.as_str())),
        ));
    }

    fn secret_index(&self) -> Arc<crate::agent::redact::SecretIndex> {
        self.secret_index.read().expect("no panic holds this lock").clone()
    }

    pub fn redact_tool_output(
        &self,
        tool: &str,
        text: &str,
    ) -> (String, crate::agent::redact::RedactReport) {
        crate::agent::redact::output(
            text,
            crate::agent::redact::scope_for_tool(tool),
            &self.secret_index(),
        )
    }

    pub fn secret_spans(&self, tool: &str) -> crate::agent::redact::SecretSpans {
        crate::agent::redact::SecretSpans::new(
            self.secret_index(),
            crate::agent::redact::scope_for_tool(tool),
        )
    }

    pub fn redact_values_only(&self, text: &str) -> (String, crate::agent::redact::RedactReport) {
        crate::agent::redact::output(
            text,
            crate::agent::redact::RedactScope::Values,
            &self.secret_index(),
        )
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn resolve(&self, path: &str) -> Result<PathBuf, ToolError> {
        if path.is_empty() {
            return Err(ToolError::InvalidArguments("path must not be empty".into()));
        }
        Ok(crate::agent::tools::files::resolve(&self.root, path))
    }

    pub fn ensure_readable(&self, full: &Path) -> Result<(), ToolError> {
        let rel = full.strip_prefix(&self.root);
        let by_name = || full.file_name().is_some_and(|name| self.protected.hold(Path::new(name)));
        let held = match rel {
            Ok(rel) => self.protected.hold(rel),
            Err(_) => self.protected.hold(full) || by_name(),
        } || self.protected_files.iter().any(|file| file.holds(full));
        if !held {
            return Ok(());
        }
        let shown = crate::agent::tools::files::shown(&self.root, full);
        Err(ToolError::Execution(format!("{shown}: {CREDENTIAL_REFUSAL}")))
    }
}

#[derive(Debug, Clone)]
struct ProtectedFile {
    paths: Vec<PathBuf>,
    identity: Option<FileIdentity>,
}

impl ProtectedFile {
    fn new(file: &Path) -> Self {
        let mut paths = vec![file.to_path_buf()];
        paths.extend(std::fs::canonicalize(file).ok().filter(|c| c != file));
        Self { paths, identity: FileIdentity::of(file) }
    }

    fn holds(&self, full: &Path) -> bool {
        self.paths.iter().any(|p| p == full)
            || self.identity.is_some_and(|id| FileIdentity::of(full) == Some(id))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileIdentity {
    device: u64,
    inode: u64,
}

impl FileIdentity {
    #[cfg(unix)]
    fn of(path: &Path) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::metadata(path).ok()?;
        Some(Self { device: meta.dev(), inode: meta.ino() })
    }

    #[cfg(not(unix))]
    fn of(_path: &Path) -> Option<Self> {
        None
    }
}

#[derive(Debug)]
struct ProtectedNames {
    always: GlobSet,
    env: GlobSet,
}

impl ProtectedNames {
    fn new() -> Self {
        Self { always: glob_set(PROTECTED_PATTERNS), env: glob_set(ENV_PATTERNS) }
    }

    fn hold(&self, path: &Path) -> bool {
        self.always.is_match(path) || (self.env.is_match(path) && !names_an_env_template(path))
    }
}

fn names_an_env_template(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix(ENV_TEMPLATE_PREFIX))
        .and_then(|rest| rest.rsplit('.').next())
        .is_some_and(|suffix| ENV_TEMPLATE_SUFFIXES.contains(&suffix))
}

fn glob_set(patterns: &[&str]) -> GlobSet {
    let mut builder = GlobSetBuilder::new();
    for p in patterns {
        for pattern in [(*p).to_string(), format!("**/{p}")] {
            if let Ok(glob) = Glob::new(&pattern) {
                builder.add(glob);
            }
        }
    }
    builder.build().unwrap_or_else(|_| GlobSet::empty())
}

#[derive(Debug, Clone, PartialEq)]
pub struct ToolOutput {
    pub content: String,
    pub payload: Option<ToolPayload>,
    pub images: Vec<crate::agent::image::ImageData>,
}

impl ToolOutput {
    pub fn text(content: impl Into<String>) -> Self {
        Self { content: content.into(), payload: None, images: Vec::new() }
    }

    pub fn with_payload(content: impl Into<String>, payload: ToolPayload) -> Self {
        Self { content: content.into(), payload: Some(payload), images: Vec::new() }
    }

    pub fn with_images(
        content: impl Into<String>,
        images: Vec<crate::agent::image::ImageData>,
    ) -> Self {
        Self { content: content.into(), payload: None, images }
    }
}

impl From<String> for ToolOutput {
    fn from(content: String) -> Self {
        Self::text(content)
    }
}

impl From<&str> for ToolOutput {
    fn from(content: &str) -> Self {
        Self::text(content)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolPayload {
    FileEdit(FileEdit),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEdit {
    pub path: String,
    pub old: String,
    pub new: String,
    pub is_new: bool,
}

const DEFAULT_MAX_RESULT_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteAction {
    None,
    File,
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;

    fn description(&self) -> &str;

    fn parameters(&self) -> serde_json::Value;

    fn read_only(&self) -> bool;

    fn write_action(&self) -> WriteAction {
        WriteAction::None
    }

    fn max_result_bytes(&self) -> usize {
        DEFAULT_MAX_RESULT_BYTES
    }

    fn summarize(&self, _args: &serde_json::Value) -> Option<String> {
        None
    }

    async fn execute(
        &self,
        args: serde_json::Value,
        ctx: &ToolContext,
    ) -> Result<ToolOutput, ToolError>;
}

pub(crate) fn arguments_refusal(tool: &dyn Tool, call: &ToolUse) -> Option<String> {
    crate::agent::tools::validate::refusal(tool.name(), &tool.parameters(), &call.arguments)
}

#[derive(Clone, Default)]
pub struct ToolSet {
    tools: BTreeMap<String, Arc<dyn Tool>>,
}

impl ToolSet {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, tool: Arc<dyn Tool>) {
        self.tools.insert(tool.name().to_string(), tool);
    }

    pub fn get(&self, name: &str) -> Option<&Arc<dyn Tool>> {
        self.tools.get(name)
    }

    pub fn definitions(&self) -> Vec<ToolDefinition> {
        self.tools
            .values()
            .map(|t| ToolDefinition {
                name: t.name().to_string(),
                description: t.description().to_string(),
                parameters: t.parameters(),
            })
            .collect()
    }

    pub fn iter(&self) -> impl Iterator<Item = &Arc<dyn Tool>> {
        self.tools.values()
    }

    pub fn write_action(&self, name: &str) -> WriteAction {
        self.tools.get(name).map(|t| t.write_action()).unwrap_or(WriteAction::None)
    }

    pub fn max_result_bytes(&self, name: &str) -> usize {
        self.tools.get(name).map(|t| t.max_result_bytes()).unwrap_or(DEFAULT_MAX_RESULT_BYTES)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_credential_file_is_held_by_its_path_in_the_root_and_by_its_name_outside_it() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        let cases = [
            (ctx.root().join(".env"), false),
            (ctx.root().join("id_rsa"), false),
            (ctx.root().join(".ssh/known_hosts"), false),
            (ctx.root().join("certs/server.pem"), false),
            (ctx.root().join("main.rs"), true),
            (PathBuf::from("/tmp/foo/.env"), false),
            (PathBuf::from("/tmp/certs/server.pem"), false),
            (PathBuf::from("/home/u/.ssh/id_rsa"), false),
            (PathBuf::from("/tmp/foo/notes.md"), true),
        ];
        for (full, readable) in cases {
            let got = ctx.ensure_readable(&full);
            assert_eq!(got.is_ok(), readable, "{}", full.display());
            if let Err(err) = got {
                assert!(err.to_string().contains("secret/credential"), "{err}");
            }
        }
    }

    #[test]
    fn an_environment_template_is_readable_and_every_other_env_file_is_held() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        let cases = [
            (".env.example", true),
            (".env.sample", true),
            (".env.template", true),
            (".env.dist", true),
            (".env.local.example", true),
            (".env.production.sample", true),
            ("app/.env.example", true),
            (".env", false),
            (".env.local", false),
            (".env.production", false),
            (".env.example.local", false),
            (".env.d/app.example", false),
            (".ssh/.env.example", false),
            ("env.example", true),
        ];
        for (name, readable) in cases {
            let inside = ctx.root().join(name);
            let outside = PathBuf::from("/tmp/elsewhere").join(name);
            for full in [inside, outside] {
                assert_eq!(ctx.ensure_readable(&full).is_ok(), readable, "{}", full.display());
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn remex_own_config_is_held_by_its_path_or_a_link_but_another_config_json_stays_readable() {
        let home = tempfile::tempdir().unwrap();
        let config = home.path().join(".config/remex/config.json");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(&config, "{}").unwrap();
        let project = home.path().join("proj");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("config.json"), "{}").unwrap();
        std::os::unix::fs::symlink(&config, project.join("settings.txt")).unwrap();
        std::fs::hard_link(&config, project.join("copy.txt")).unwrap();
        let ctx = ToolContext::new(&project).protecting(&config);
        let cases = [
            (config.clone(), false),
            (project.join("settings.txt"), false),
            (project.join("copy.txt"), false),
            (ctx.root().join("config.json"), true),
            (home.path().join(".config/other/config.json"), true),
        ];
        for (full, readable) in cases {
            let got = ctx.ensure_readable(&full);
            assert_eq!(got.is_ok(), readable, "{}", full.display());
            if let Err(err) = got {
                assert!(err.to_string().contains("secret/credential"), "{err}");
            }
        }
    }

    #[test]
    #[should_panic(expected = "no panic holds this lock")]
    fn a_poisoned_secret_index_lock_panics_instead_of_failing_open() {
        let secret = "poisoned-lock-canary-0123456789abcdef";
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        ctx.set_secret_index(crate::agent::redact::SecretIndex::from_labeled_pairs([(
            "env:CANARY",
            secret,
        )]));
        let lock = ctx.secret_index.clone();
        let _ = std::thread::spawn(move || {
            let _held = lock.write().unwrap();
            panic!("poison the secret index");
        })
        .join();
        assert!(ctx.secret_index.is_poisoned());
        ctx.redact_values_only(&format!("token={secret}"));
    }
}
