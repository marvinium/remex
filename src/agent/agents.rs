use std::path::Path;

use crate::agent::prompt::{shown_path, AgentsSection, Omission, OmissionKind, OmissionReason};

pub(crate) const MAX_AGENTS_FILE_BYTES: usize = 32 * 1024;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct AgentsCollection {
    pub sections: Vec<AgentsSection>,
    pub omissions: Vec<Omission>,
}

pub(crate) fn collect_agents_md_with(cwd: &Path, home: Option<&Path>) -> AgentsCollection {
    let mut near_to_far: Vec<AgentsSection> = Vec::new();
    let mut omissions: Vec<Omission> = Vec::new();

    let mut current = cwd;
    loop {
        let candidate = current.join("AGENTS.md");
        let shown = shown_path(cwd, home, &candidate);
        match std::fs::read_to_string(&candidate) {
            Ok(raw) => {
                if raw.len() > MAX_AGENTS_FILE_BYTES {
                    omissions.push(Omission {
                        kind: OmissionKind::AgentsFile,
                        path: shown.clone(),
                        reason: OmissionReason::TooLarge { limit: MAX_AGENTS_FILE_BYTES },
                    });
                }
                let content = truncate_utf8(&raw, MAX_AGENTS_FILE_BYTES);
                if !content.trim().is_empty() {
                    near_to_far.push(AgentsSection { source: shown, content });
                }
            }
            Err(_) if candidate.symlink_metadata().is_ok() => omissions.push(Omission {
                kind: OmissionKind::AgentsFile,
                path: shown,
                reason: OmissionReason::Unreadable,
            }),
            Err(_) => {}
        }

        if home == Some(current) || current.join(".git").symlink_metadata().is_ok() {
            break;
        }
        match current.parent() {
            Some(parent) => current = parent,
            None => break,
        }
    }

    near_to_far.reverse();
    omissions.reverse();
    AgentsCollection { sections: near_to_far, omissions }
}

fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let end = text.floor_char_boundary(max_bytes);
    let omitted = text.len() - end;
    format!("{}\n\n… [AGENTS.md too long, truncated, {omitted} bytes omitted]", &text[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outside_any_repo_the_walk_reaches_home_and_puts_the_nearest_file_last() {
        let home = tempfile::tempdir().unwrap();
        let proj = home.path().join("proj");
        let sub = proj.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(home.path().join("AGENTS.md"), "HOME rule").unwrap();
        std::fs::write(proj.join("AGENTS.md"), "PROJ rule").unwrap();
        std::fs::write(sub.join("AGENTS.md"), "SUB rule").unwrap();

        let collected = contents_collected(&sub, home.path());
        assert_eq!(collected, vec!["HOME rule", "PROJ rule", "SUB rule"]);
    }

    #[test]
    fn stops_at_home_boundary() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let proj = home.join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(root.path().join("AGENTS.md"), "above should not be read").unwrap();
        std::fs::write(home.join("AGENTS.md"), "HOME rule").unwrap();
        std::fs::write(proj.join("AGENTS.md"), "PROJ rule").unwrap();

        assert_eq!(contents_collected(&proj, &home), vec!["HOME rule", "PROJ rule"]);
    }

    fn contents_collected(cwd: &Path, home: &Path) -> Vec<String> {
        collect_agents_md_with(cwd, Some(home))
            .sections
            .into_iter()
            .map(|s| s.content.trim().to_string())
            .collect()
    }

    #[test]
    fn a_worktree_nested_in_its_main_repo_reads_only_its_own_agents_md() {
        let home = tempfile::tempdir().unwrap();
        let outer = home.path().join("repo");
        let inner = outer.join(".claude/worktrees/x");
        std::fs::create_dir_all(outer.join(".git")).unwrap();
        std::fs::create_dir_all(&inner).unwrap();
        std::fs::write(inner.join(".git"), "gitdir: ../../../.git/worktrees/x\n").unwrap();
        std::fs::write(outer.join("AGENTS.md"), "OUTER rule").unwrap();
        std::fs::write(inner.join("AGENTS.md"), "INNER rule").unwrap();

        assert_eq!(contents_collected(&inner, home.path()), vec!["INNER rule"]);
    }

    #[test]
    fn a_repo_subdirectory_reads_up_to_the_repo_root_and_no_further() {
        let home = tempfile::tempdir().unwrap();
        let repo = home.path().join("repo");
        let sub = repo.join("sub");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(home.path().join("AGENTS.md"), "ABOVE rule").unwrap();
        std::fs::write(repo.join("AGENTS.md"), "REPO rule").unwrap();
        std::fs::write(sub.join("AGENTS.md"), "SUB rule").unwrap();

        assert_eq!(contents_collected(&sub, home.path()), vec!["REPO rule", "SUB rule"]);
    }

    #[test]
    fn an_oversized_file_is_kept_truncated_under_its_shown_path_and_reported_as_omitted() {
        let dir = tempfile::tempdir().unwrap();
        let big = "x".repeat(MAX_AGENTS_FILE_BYTES + 100);
        std::fs::write(dir.path().join("AGENTS.md"), &big).unwrap();
        let found = collect_agents_md_with(dir.path(), Some(dir.path()));
        assert_eq!(found.sections.len(), 1);
        assert_eq!(found.sections[0].source, "AGENTS.md");
        assert!(found.sections[0].content.contains("truncated"));
        assert!(found.sections[0].content.len() <= MAX_AGENTS_FILE_BYTES + 100);
        assert_eq!(
            found.omissions,
            vec![Omission {
                kind: OmissionKind::AgentsFile,
                path: "AGENTS.md".into(),
                reason: OmissionReason::TooLarge { limit: MAX_AGENTS_FILE_BYTES },
            }]
        );
    }

    #[test]
    fn unreadable_file_is_reported_as_omitted() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("AGENTS.md");
        std::os::unix::fs::symlink(dir.path().join("nowhere.md"), &link).unwrap();
        let found = collect_agents_md_with(dir.path(), Some(dir.path()));
        assert!(found.sections.is_empty());
        assert_eq!(found.omissions.len(), 1);
        assert_eq!(found.omissions[0].reason, OmissionReason::Unreadable);
        assert_eq!(found.omissions[0].path, "AGENTS.md");
    }

    #[test]
    fn an_absent_file_is_neither_a_section_nor_an_omission() {
        let dir = tempfile::tempdir().unwrap();
        let found = collect_agents_md_with(dir.path(), Some(dir.path()));
        assert_eq!(found, AgentsCollection::default());
    }

    #[test]
    fn blank_file_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("AGENTS.md"), "   \n\n  ").unwrap();
        let sections = collect_agents_md_with(dir.path(), Some(dir.path())).sections;
        assert!(sections.is_empty());
    }
}
