#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Entry {
    Mcp { server: String, name: String, description: String, input_schema: serde_json::Value },
    Skill { name: String, description: String, path: String },
}

impl Entry {
    fn name(&self) -> &str {
        match self {
            Self::Mcp { name, .. } | Self::Skill { name, .. } => name,
        }
    }

    fn description(&self) -> &str {
        match self {
            Self::Mcp { description, .. } | Self::Skill { description, .. } => description,
        }
    }

    fn to_json(&self) -> serde_json::Value {
        match self {
            Self::Mcp { server, name, description, input_schema } => serde_json::json!({
                "kind": "mcp",
                "server": server,
                "name": name,
                "description": description,
                "input_schema": input_schema,
            }),
            Self::Skill { name, description, path } => serde_json::json!({
                "kind": "skill",
                "name": name,
                "description": description,
                "path": path,
            }),
        }
    }
}

pub(crate) const MAX_MATCHES: usize = 20;

pub(crate) const MAX_RESULT_BYTES: usize = 16 * 1024;

pub(crate) fn rank(entries: Vec<Entry>, query: &str) -> Vec<Entry> {
    let tokens: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    if tokens.is_empty() {
        return entries;
    }
    let mut scored: Vec<(usize, Entry)> = entries
        .into_iter()
        .filter_map(|entry| {
            let haystack =
                format!("{} {}", entry.name().to_lowercase(), entry.description().to_lowercase());
            let hits = tokens.iter().filter(|token| haystack.contains(token.as_str())).count();
            (hits > 0).then_some((hits, entry))
        })
        .collect();
    scored.sort_by_key(|(hits, _)| std::cmp::Reverse(*hits));
    scored.into_iter().map(|(_, entry)| entry).collect()
}

pub(crate) fn render(ranked: &[Entry], problems: &[String]) -> String {
    let mut matches = Vec::new();
    let mut bytes = 0usize;
    for entry in ranked.iter().take(MAX_MATCHES) {
        let value = entry.to_json();
        let size = value.to_string().len();
        if !matches.is_empty() && bytes + size > MAX_RESULT_BYTES {
            break;
        }
        bytes += size;
        matches.push(value);
    }
    let dropped = ranked.len() - matches.len();
    let mut out = serde_json::Map::new();
    out.insert("matches".to_string(), serde_json::Value::Array(matches));
    if dropped > 0 {
        out.insert("truncated".to_string(), serde_json::json!(format!("{dropped} more")));
    }
    if !problems.is_empty() {
        out.insert("problems".to_string(), serde_json::json!(problems));
    }
    serde_json::Value::Object(out).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mcp(server: &str, name: &str, description: &str) -> Entry {
        Entry::Mcp {
            server: server.to_string(),
            name: name.to_string(),
            description: description.to_string(),
            input_schema: serde_json::json!({"type": "object"}),
        }
    }

    fn skill(name: &str, description: &str) -> Entry {
        Entry::Skill {
            name: name.to_string(),
            description: description.to_string(),
            path: format!("/p/.agents/skills/{name}/SKILL.md"),
        }
    }

    fn names(entries: &[Entry]) -> Vec<&str> {
        entries.iter().map(Entry::name).collect()
    }

    fn corpus() -> Vec<Entry> {
        vec![
            mcp("github", "create_issue", "opens an issue on a repository"),
            mcp("github", "search_code", "searches code across repositories"),
            mcp("docs", "fetch_page", "downloads a documentation page about an issue"),
            skill("deploy", "ships the service to staging"),
        ]
    }

    #[test]
    fn matching_is_token_wise_case_insensitive_and_ranked_by_hit_count() {
        let cases: [(&str, Vec<&str>); 6] = [
            ("", vec!["create_issue", "search_code", "fetch_page", "deploy"]),
            ("ISSUE", vec!["create_issue", "fetch_page"]),
            ("code", vec!["search_code"]),
            ("issue page", vec!["fetch_page", "create_issue"]),
            ("staging", vec!["deploy"]),
            ("nothing-here", vec![]),
        ];
        for (query, expected) in cases {
            assert_eq!(names(&rank(corpus(), query)), expected, "query {query:?}");
        }
    }

    #[test]
    fn equal_scores_keep_the_input_order() {
        let entries = vec![
            mcp("a", "alpha", "shared word"),
            mcp("b", "beta", "shared word"),
            mcp("c", "gamma", "shared word"),
        ];
        assert_eq!(names(&rank(entries, "shared")), vec!["alpha", "beta", "gamma"]);
    }

    #[test]
    fn the_count_cap_reports_how_many_were_dropped() {
        let entries: Vec<Entry> =
            (0..25).map(|i| mcp("s", &format!("tool_{i}"), "a tool")).collect();
        let rendered = render(&entries, &[]);
        let parsed: serde_json::Value = serde_json::from_str(&rendered).expect("json");
        assert_eq!(parsed["matches"].as_array().expect("array").len(), MAX_MATCHES);
        assert_eq!(parsed["truncated"], "5 more");
    }

    #[test]
    fn the_byte_cap_bites_before_the_count_cap() {
        let fat = serde_json::json!({"type": "object", "description": "x".repeat(4000)});
        let entries: Vec<Entry> = (0..10)
            .map(|i| Entry::Mcp {
                server: "s".to_string(),
                name: format!("tool_{i}"),
                description: "a tool".to_string(),
                input_schema: fat.clone(),
            })
            .collect();
        let rendered = render(&entries, &[]);
        assert!(rendered.len() < MAX_RESULT_BYTES * 2, "{}", rendered.len());
        let parsed: serde_json::Value = serde_json::from_str(&rendered).expect("json");
        let kept = parsed["matches"].as_array().expect("array").len();
        assert!(kept > 0 && kept < 10, "kept {kept}");
        assert_eq!(parsed["truncated"], format!("{} more", 10 - kept));
    }

    #[test]
    fn a_single_oversized_entry_is_still_returned() {
        let entries = vec![Entry::Mcp {
            server: "s".to_string(),
            name: "huge".to_string(),
            description: "a tool".to_string(),
            input_schema: serde_json::json!({"description": "x".repeat(MAX_RESULT_BYTES * 2)}),
        }];
        let parsed: serde_json::Value = serde_json::from_str(&render(&entries, &[])).expect("json");
        assert_eq!(parsed["matches"].as_array().expect("array").len(), 1);
        assert!(parsed.get("truncated").is_none());
    }

    #[test]
    fn an_mcp_entry_carries_its_full_input_schema_and_a_skill_carries_its_path() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": {"title": {"type": "string"}, "body": {"type": "string"}},
            "required": ["title"],
        });
        let entries = vec![
            Entry::Mcp {
                server: "github".to_string(),
                name: "create_issue".to_string(),
                description: "opens an issue".to_string(),
                input_schema: schema.clone(),
            },
            skill("deploy", "ships it"),
        ];
        let parsed: serde_json::Value = serde_json::from_str(&render(&entries, &[])).expect("json");
        assert_eq!(parsed["matches"][0]["input_schema"], schema);
        assert_eq!(parsed["matches"][0]["server"], "github");
        assert_eq!(parsed["matches"][1]["kind"], "skill");
        assert_eq!(parsed["matches"][1]["path"], "/p/.agents/skills/deploy/SKILL.md");
    }
}
