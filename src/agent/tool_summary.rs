use crate::agent::ToolUse;

pub(crate) fn summarize_tool_call(
    tools: &crate::agent::tool::ToolSet,
    tool_use: &ToolUse,
) -> String {
    tools
        .get(&tool_use.name)
        .and_then(|tool| tool.summarize(&tool_use.arguments))
        .unwrap_or_else(|| summarize_tool(tool_use))
}

pub(crate) fn summarize_tool(tool_use: &ToolUse) -> String {
    let args = &tool_use.arguments;
    let field = |key: &str| args.get(key).and_then(|v| v.as_str());
    match tool_use.name.as_str() {
        "shell" => field("command").unwrap_or("").to_string(),
        "read" | "write" | "edit" => field("path").unwrap_or("").to_string(),
        "grep" => field("pattern").unwrap_or("").to_string(),
        "glob" => field("pattern").or_else(|| field("path")).unwrap_or("").to_string(),
        _ => {
            let compact = args.to_string();
            crate::agent::tools::truncate(&compact, 120)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_summarize_hook_is_asked_first_and_the_builtin_table_is_unchanged() {
        let tools = crate::agent::tools::builtin_tools();
        let call = |name: &str, args: serde_json::Value| ToolUse {
            id: "t1".into(),
            name: name.into(),
            arguments: args,
        };

        let cases: &[(&str, serde_json::Value, &str)] = &[
            ("shell", serde_json::json!({"command": "cargo test", "cwd": "sub"}), "cargo test"),
            ("read", serde_json::json!({"path": "src/lib.rs"}), "src/lib.rs"),
            ("write", serde_json::json!({"path": "a.txt"}), "a.txt"),
            ("edit", serde_json::json!({"path": "b.txt"}), "b.txt"),
            ("grep", serde_json::json!({"pattern": "needle"}), "needle"),
            ("glob", serde_json::json!({"pattern": "**/*.rs"}), "**/*.rs"),
            ("glob", serde_json::json!({"path": "src"}), "src"),
        ];
        for (name, args, expected) in cases {
            let tool_use = call(name, args.clone());
            assert_eq!(summarize_tool(&tool_use), *expected, "the table's answer for {name}");
            assert_eq!(
                summarize_tool_call(&tools, &tool_use),
                *expected,
                "asking the tool first must not change {name}"
            );
        }
        let unknown = call("no_such_tool", serde_json::json!({"id": "x1"}));
        assert_eq!(summarize_tool_call(&tools, &unknown), summarize_tool(&unknown));

        let mut with_opinion = crate::agent::tool::ToolSet::new();
        with_opinion.insert(std::sync::Arc::new(Opinionated));
        let tool_use = call("opinionated", serde_json::json!({"path": "x"}));
        assert_eq!(summarize_tool_call(&with_opinion, &tool_use), "an opinion about x");
        assert_eq!(summarize_tool_call(&tools, &tool_use), summarize_tool(&tool_use));
    }

    struct Opinionated;

    #[async_trait::async_trait]
    impl crate::agent::Tool for Opinionated {
        fn name(&self) -> &str {
            "opinionated"
        }
        fn description(&self) -> &str {
            "a tool that summarizes its own calls"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        fn read_only(&self) -> bool {
            true
        }
        fn summarize(&self, args: &serde_json::Value) -> Option<String> {
            Some(format!("an opinion about {}", args.get("path")?.as_str()?))
        }
        async fn execute(
            &self,
            _args: serde_json::Value,
            _ctx: &crate::agent::ToolContext,
        ) -> Result<crate::agent::ToolOutput, crate::agent::ToolError> {
            Ok(crate::agent::ToolOutput::text("unused"))
        }
    }
}
