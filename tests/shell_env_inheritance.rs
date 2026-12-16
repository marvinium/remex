use remex::agent::{ShellTool, Tool, ToolContext};
use serde_json::json;

const VAR: &str = "REMEX_TEST_SPAWN_TOKEN";
const VALUE: &str = "aB3dE5fG7hJ9kL1mN3pQ5rS7";

#[tokio::test]
async fn a_secret_named_variable_reaches_the_model_run_child_and_its_value_is_redacted_from_what_the_model_sees(
) {
    std::env::set_var(VAR, VALUE);
    let dir = tempfile::tempdir().unwrap();
    let ctx = ToolContext::new(dir.path());

    let raw = ShellTool
        .execute(json!({"command": format!("printenv {VAR}")}), &ctx)
        .await
        .unwrap()
        .content;
    assert_eq!(raw, format!("{VALUE}\n[exit code 0]"), "the child inherits the variable");

    let (seen, _) = ctx.redact_tool_output("shell", &raw);
    assert!(!seen.contains(VALUE), "the value reached the model: {seen}");
    assert!(seen.contains(&format!("[REDACTED:env:{VAR}]")), "{seen}");
}
