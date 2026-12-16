use std::sync::Arc;

use crate::agent::tool::ToolSet;
use crate::agent::tools::{EditTool, GlobTool, GrepTool, ReadTool, ShellTool, WriteTool};

pub fn builtin_tools() -> ToolSet {
    let mut set = ToolSet::new();
    set.insert(Arc::new(ReadTool));
    set.insert(Arc::new(WriteTool));
    set.insert(Arc::new(EditTool));
    set.insert(Arc::new(ShellTool));
    set.insert(Arc::new(GrepTool));
    set.insert(Arc::new(GlobTool));
    set.insert(Arc::new(crate::agent::mcp::CapabilitySearchTool::default()));
    set
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::tool::WriteAction;
    use crate::agent::tools::SHELL_TOOL_NAME;

    fn with_mcp_call() -> ToolSet {
        use crate::agent::mcp::{CapabilitySearchTool, McpCallTool, McpRegistry, RegistryServer};
        let registry = McpRegistry::default();
        registry.install(vec![RegistryServer::unavailable("github", "offline".into(), Vec::new())]);
        let mut set = builtin_tools();
        set.insert(Arc::new(CapabilitySearchTool::new(registry.clone())));
        set.insert(Arc::new(McpCallTool::new(registry)));
        set
    }

    #[test]
    fn mcp_call_is_not_a_builtin_it_comes_only_with_a_configured_server() {
        assert!(builtin_tools().get(crate::agent::mcp::MCP_CALL_TOOL_NAME).is_none());
        assert_eq!(builtin_tools().iter().count() + 1, with_mcp_call().iter().count());
    }

    #[test]
    fn no_builtin_description_names_a_tool_remex_lacks() {
        for tool in with_mcp_call().iter() {
            for missing in ["`bash`", "`search`", "`list`"] {
                assert!(!tool.description().contains(missing), "{}: {missing}", tool.name());
            }
        }
    }

    #[test]
    fn every_argument_a_builtin_reads_is_one_its_schema_admits() {
        let set = with_mcp_call();
        let full_calls = [
            ("read", serde_json::json!({"path": "a.rs", "offset": 2, "limit": 10})),
            ("write", serde_json::json!({"path": "a.rs", "content": ""})),
            (
                "edit",
                serde_json::json!({"path": "a.rs", "edits": [{"old_text": "a", "new_text": "b", "replace_all": true}]}),
            ),
            (
                "glob",
                serde_json::json!({"path": "src", "depth": 2, "pattern": "**/*.rs", "hidden": true}),
            ),
            ("grep", serde_json::json!({"pattern": "fn", "path": "src"})),
            (SHELL_TOOL_NAME, serde_json::json!({"command": "ls"})),
            (
                SHELL_TOOL_NAME,
                serde_json::json!({"command": "ls", "cwd": "src", "timeout_secs": 60}),
            ),
            (crate::agent::mcp::CAPABILITY_SEARCH_TOOL_NAME, serde_json::json!({})),
            (
                crate::agent::mcp::CAPABILITY_SEARCH_TOOL_NAME,
                serde_json::json!({"query": "issues", "server": "github"}),
            ),
            (
                crate::agent::mcp::MCP_CALL_TOOL_NAME,
                serde_json::json!({"server": "s", "tool": "t"}),
            ),
            (
                crate::agent::mcp::MCP_CALL_TOOL_NAME,
                serde_json::json!({
                    "server": "s",
                    "tool": "t",
                    "arguments": {"anything": [1, {"nested": null}], "the_remote": "schema decides"}
                }),
            ),
        ];
        let mut covered = std::collections::BTreeSet::new();
        for (name, arguments) in full_calls {
            let tool = set.get(name).unwrap_or_else(|| panic!("{name} is a builtin"));
            let call =
                crate::agent::backend::ToolUse { id: "t1".into(), name: name.into(), arguments };
            assert_eq!(
                crate::agent::tool::arguments_refusal(tool.as_ref(), &call),
                None,
                "{name} refuses a call its execute reads: {}",
                call.arguments
            );
            covered.insert(name);
        }
        let registered: std::collections::BTreeSet<&str> = set.iter().map(|t| t.name()).collect();
        assert_eq!(covered, registered, "every builtin has a full call in this table");
    }

    #[test]
    fn an_mcp_call_is_checked_only_up_to_its_own_envelope() {
        let set = with_mcp_call();
        let tool = set.get(crate::agent::mcp::MCP_CALL_TOOL_NAME).expect("mcp_call is registered");
        let refusal = |arguments: serde_json::Value| {
            let call = crate::agent::backend::ToolUse {
                id: "t1".into(),
                name: "mcp_call".into(),
                arguments,
            };
            crate::agent::tool::arguments_refusal(tool.as_ref(), &call)
        };
        let stray =
            refusal(serde_json::json!({"server": "s", "tool": "t", "repo": "x"})).expect("refused");
        assert!(stray.contains("It takes `server`, `tool`, `arguments`."), "{stray}");
        let wrapped = refusal(serde_json::json!({"server": "s", "tool": "t", "arguments": "{}"}))
            .expect("refused");
        assert!(wrapped.contains("/arguments must be an object, not a string"), "{wrapped}");
    }

    #[test]
    fn every_file_content_tool_name_is_a_registered_tool() {
        let set = builtin_tools();
        let registered: Vec<&str> = set.iter().map(|t| t.name()).collect();
        for name in crate::agent::redact::FILE_CONTENT_TOOLS {
            assert!(
                registered.contains(name),
                "redact::FILE_CONTENT_TOOLS names {name:?}, which is not a registered tool \
                 ({registered:?}). If the tool was renamed, rename it there too — the entry is \
                 inert as it stands, and its tool is now getting the shape tier over file bytes."
            );
        }
    }

    #[test]
    fn only_the_tools_that_write_the_file_at_their_path_declare_a_file_write() {
        let set = builtin_tools();
        for tool in set.iter() {
            let expected = match tool.name() {
                "write" | "edit" => WriteAction::File,
                _ => WriteAction::None,
            };
            assert_eq!(tool.write_action(), expected, "{}", tool.name());
        }
        assert_eq!(set.write_action("no-such-tool"), WriteAction::None);
    }
}
