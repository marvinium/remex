use remex::agent::{AgentConfig, Config};

const STARTUP_VALUE: &str = "hG6fD8sA0lK2jH4gF6dS8aP0";

const STARTUP_VAR: &str = "OPENAI_API_KEY";

#[test]
fn a_config_born_context_indexes_the_key_env() {
    std::env::set_var(STARTUP_VAR, STARTUP_VALUE);
    let dir = tempfile::tempdir().unwrap();
    let agent = AgentConfig::from_config(dir.path(), &Config::default());

    let (out, _) = agent.context.redact_tool_output("shell", STARTUP_VALUE);
    assert_eq!(out, format!("[REDACTED:env:{STARTUP_VAR}]"));
}
