use std::io::{self, Write};
use std::path::Path;

use serde::Serialize;

pub trait Snapshot: Serialize {
    fn render_text(&self, w: &mut dyn Write) -> io::Result<()>;
}

pub fn render_json(s: &impl Serialize, w: &mut dyn Write) -> io::Result<()> {
    let line = serde_json::to_string(s).map_err(io::Error::other)?;
    w.write_all(line.as_bytes())?;
    w.write_all(b"\n")
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct StatusSnapshot {
    pub version: String,
    pub provider: String,
    pub model: String,
    pub base_url: String,
    pub api_key_source: Option<String>,
    pub workspace: String,
    pub config_files: Vec<String>,
    pub warnings: Vec<String>,
    pub auto_upgrade: bool,
    pub auto_upgrade_reason: String,
}

impl Snapshot for StatusSnapshot {
    fn render_text(&self, w: &mut dyn Write) -> io::Result<()> {
        writeln!(w, "Remex {}", self.version)?;
        writeln!(w, "  provider         {}", self.provider)?;
        let model = if self.model.is_empty() {
            "picked from the provider's model list"
        } else {
            &self.model
        };
        writeln!(w, "  model            {model}")?;
        writeln!(w, "  base_url         {}", self.base_url)?;
        writeln!(
            w,
            "  api key          {}",
            self.api_key_source.as_deref().unwrap_or("not found")
        )?;
        writeln!(w, "  workspace        {}", self.workspace)?;
        for path in &self.config_files {
            writeln!(w, "  config           {path}")?;
        }
        let auto_upgrade = if self.auto_upgrade { "on" } else { "off" };
        writeln!(w, "  auto-upgrade     {auto_upgrade} ({})", self.auto_upgrade_reason)?;
        for warning in &self.warnings {
            writeln!(w, "  warning          {warning}")?;
        }
        Ok(())
    }
}

pub fn status_snapshot(
    config: &crate::agent::Config,
    model: String,
    workspace: &Path,
    warnings: Vec<String>,
) -> StatusSnapshot {
    let auto_upgrade = crate::agent::upgrade::eligibility_asking_login_shell();
    StatusSnapshot {
        version: env!("CARGO_PKG_VERSION").to_string(),
        provider: config.endpoint.name.clone(),
        model,
        base_url: config.endpoint.base_url.clone(),
        api_key_source: config.endpoint.key_source_label(&config.endpoint.resolve_key()),
        workspace: workspace.display().to_string(),
        config_files: crate::agent::user_config_path()
            .filter(|path| path.exists())
            .map(|path| path.display().to_string())
            .into_iter()
            .collect(),
        warnings,
        auto_upgrade: auto_upgrade.is_on(),
        auto_upgrade_reason: auto_upgrade.reason().to_string(),
    }
}

pub fn startup_warnings(
    config: &crate::agent::Config,
    reported: impl IntoIterator<Item = String>,
) -> Vec<String> {
    let mut warnings = config.warnings.clone();
    warnings.extend(reported);
    warnings
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_warnings_keep_the_config_first_then_what_was_reported() {
        let config = crate::agent::Config {
            warnings: vec!["from config".into()],
            ..crate::agent::Config::default()
        };
        let warnings = startup_warnings(&config, ["reported".to_string()]);
        assert_eq!(warnings, ["from config", "reported"]);
    }

    #[test]
    fn a_status_without_a_model_says_it_comes_from_the_providers_list() {
        let snapshot = StatusSnapshot { model: String::new(), ..status_sample() };
        let mut out = Vec::new();
        snapshot.render_text(&mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("model            picked from the provider's model list"), "{text}");
    }

    #[test]
    fn the_status_snapshot_names_the_provider_by_its_name_not_its_host() {
        let config = crate::agent::Config {
            endpoint: crate::agent::Endpoint::new("local", "https://models.example.com/v1", None),
            ..crate::agent::Config::default()
        };
        let snap = status_snapshot(&config, "m".into(), Path::new("/w"), vec![]);
        assert_eq!(snap.provider, "local");
        assert_eq!(snap.base_url, "https://models.example.com/v1");
        assert_eq!(snap.api_key_source.as_deref(), Some(crate::agent::config::NO_KEY_LABEL));
    }

    fn text(s: &impl Snapshot) -> String {
        let mut buf = Vec::new();
        s.render_text(&mut buf).expect("a Vec never fails to write");
        String::from_utf8(buf).expect("renderers emit UTF-8")
    }

    fn json(s: &impl Serialize) -> String {
        let mut buf = Vec::new();
        render_json(s, &mut buf).expect("a Vec never fails to write");
        String::from_utf8(buf).expect("serde_json emits UTF-8")
    }

    #[test]
    fn json_is_one_line_plus_a_newline() {
        let rendered = json(&status_sample());
        assert_eq!(rendered.matches('\n').count(), 1, "got: {rendered}");
        assert!(rendered.ends_with('\n'), "got: {rendered}");
    }

    fn status_sample() -> StatusSnapshot {
        StatusSnapshot {
            version: "0.1.0".into(),
            provider: "openai".into(),
            model: "gpt-5.1".into(),
            base_url: "https://gw.example/v1".into(),
            api_key_source: Some("env:DEEPSEEK_API_KEY".into()),
            workspace: "/w".into(),
            config_files: vec!["/home/u/.config/remex/config.json".into()],
            warnings: vec!["skills: skipped broken.md".into()],
            auto_upgrade: false,
            auto_upgrade_reason: "disabled by REMEX_AUTO_UPGRADE=0".into(),
        }
    }

    #[test]
    fn the_status_json_keeps_its_field_names() {
        let value: serde_json::Value =
            serde_json::from_str(&json(&status_sample())).expect("one JSON object");
        let keys: Vec<&str> =
            value.as_object().expect("an object").keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            [
                "version",
                "provider",
                "model",
                "base_url",
                "api_key_source",
                "workspace",
                "config_files",
                "warnings",
                "auto_upgrade",
                "auto_upgrade_reason"
            ],
            "leads parse these names"
        );
        assert_eq!(value["auto_upgrade"], false, "a boolean");
    }

    #[test]
    fn both_status_renderings_agree_on_every_visible_field() {
        let status = status_sample();
        let (text, json) = (text(&status), json(&status));
        for needle in [
            "openai",
            "gpt-5.1",
            "https://gw.example/v1",
            "env:DEEPSEEK_API_KEY",
            "/w",
            "/home/u/.config/remex/config.json",
            "skills: skipped broken.md",
            "disabled by REMEX_AUTO_UPGRADE=0",
        ] {
            assert!(text.contains(needle), "text rendering dropped {needle:?}\n{text}");
            assert!(json.contains(needle), "json rendering dropped {needle:?}\n{json}");
        }
    }
}
