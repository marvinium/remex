use std::path::Path;
use std::sync::Arc;

use crate::agent::mcp_startup::McpStartup;
use crate::agent::output::startup_warnings;
use crate::agent::{
    build_backend, build_system_prompt, start_mcp, AgentConfig, BackendError, CompletionBackend,
    Config, ScriptedBackend,
};

use super::args::EXIT_USAGE;

pub(super) fn load_config(model: Option<&str>) -> Result<Config, (i32, String)> {
    let mut config = Config::discover().map_err(|msg| (1, msg))?;
    config.apply_model_flag(model).map_err(|why| (EXIT_USAGE, format!("--model: {why}")))?;
    config.validate_mcp().map_err(|msg| (1, msg))?;
    Ok(config)
}

pub(super) struct Wired {
    pub(super) agent_config: AgentConfig,
    pub(super) mcp: McpStartup,
    pub(super) warnings: Vec<String>,
}

pub(super) async fn wire_agent(
    project: &Path,
    config: &Config,
    look_up_windows: bool,
    notes: impl IntoIterator<Item = String>,
) -> Wired {
    let system_prompt = build_system_prompt(project);
    let mut agent_config = AgentConfig::from_config(project.to_path_buf(), config);
    if look_up_windows {
        agent_config.stated_windows.look_up_in_background(&config.endpoint);
    }
    let root = agent_config.project_root.clone();
    let mcp = start_mcp(&mut agent_config.tools, config, &root).await;
    agent_config.system_prompt = system_prompt.text.clone();
    let warnings = startup_warnings(
        config,
        system_prompt.warnings().into_iter().chain(mcp.warnings.clone()).chain(notes),
    );
    Wired { agent_config, mcp, warnings }
}

pub(super) fn backend_for(
    config: &Config,
    test_script: Option<&str>,
) -> Result<Arc<dyn CompletionBackend>, String> {
    if let Some(path) = test_script {
        let backend = ScriptedBackend::from_path(path).map_err(|e| e.to_string())?;
        return Ok(Arc::new(backend));
    }
    build_backend(config).map_err(backend_error)
}

fn backend_error(err: BackendError) -> String {
    match err {
        BackendError::MissingApiKey(key_env) => no_api_key(&key_env),
        other => other.to_string(),
    }
}

pub(super) fn no_api_key(key_env: &str) -> String {
    format!(
        "no API key found in {key_env}, neither in the environment nor from the login shell. \
         Set it before running, e.g. `export {key_env}=...`"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_key_names_the_variable_says_the_login_shell_was_asked_and_how_to_export_it() {
        let msg = backend_error(BackendError::MissingApiKey("ONE_API_KEY".into()));
        assert!(msg.starts_with("no API key found in ONE_API_KEY,"), "{msg}");
        assert!(msg.contains("from the login shell"), "{msg}");
        assert!(msg.contains("export ONE_API_KEY="), "{msg}");
    }
}
