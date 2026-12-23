use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::agent::prompt::{shown_path, Omission, OmissionKind, OmissionReason, SkillMeta};

pub(crate) const SHARED_SKILLS_REL: &str = ".agents/skills";
const CLAUDE_SKILLS_REL: &str = ".claude/skills";
const SKILLS_RELS_LOWEST_FIRST: [&str; 2] = [CLAUDE_SKILLS_REL, SHARED_SKILLS_REL];
const LEAD_SKILL_NAME: &str = "remex";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SkillDiscovery {
    pub skills: Vec<SkillMeta>,
    pub omissions: Vec<Omission>,
}

struct Candidate {
    meta: SkillMeta,
    file: PathBuf,
}

pub(crate) fn discover_skills(project_root: &Path) -> SkillDiscovery {
    discover_skills_in(crate::agent::config::home_dir().as_deref(), project_root)
}

pub(crate) fn discover_skills_in(home: Option<&Path>, project_root: &Path) -> SkillDiscovery {
    let mut by_name: BTreeMap<String, Vec<Candidate>> = BTreeMap::new();
    let mut omissions: Vec<Omission> = Vec::new();

    let roots = [home, Some(project_root)]
        .into_iter()
        .flatten()
        .flat_map(|level| SKILLS_RELS_LOWEST_FIRST.map(|rel| level.join(rel)));
    let mut scanned: Vec<PathBuf> = Vec::new();
    for root in roots {
        let key = std::fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
        if scanned.contains(&key) {
            continue;
        }
        scanned.push(key);
        scan_dir(home, project_root, &root, &mut by_name, &mut omissions);
    }

    let mut skills = Vec::with_capacity(by_name.len());
    for mut candidates in by_name.into_values() {
        let Some(winner) = candidates.pop() else {
            continue;
        };
        for loser in candidates {
            if !same_contents(&loser.file, &winner.file) {
                omissions.push(Omission {
                    kind: OmissionKind::Skill,
                    path: loser.meta.skill_md_path,
                    reason: OmissionReason::DuplicateName { winner: winner.meta.dir.clone() },
                });
            }
        }
        skills.push(winner.meta);
    }

    omissions.sort_by(|a, b| a.path.cmp(&b.path));
    SkillDiscovery { skills, omissions }
}

fn same_contents(a: &Path, b: &Path) -> bool {
    matches!((std::fs::read(a), std::fs::read(b)), (Ok(a), Ok(b)) if a == b)
}

fn scan_dir(
    home: Option<&Path>,
    project_root: &Path,
    skills_dir: &Path,
    by_name: &mut BTreeMap<String, Vec<Candidate>>,
    omissions: &mut Vec<Omission>,
) {
    let Ok(entries) = std::fs::read_dir(skills_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let skill_md = dir.join("SKILL.md");
        let mut skip = |reason: OmissionReason| {
            omissions.push(Omission {
                kind: OmissionKind::Skill,
                path: shown_path(project_root, home, &skill_md),
                reason,
            });
        };
        if skill_md.symlink_metadata().is_err() {
            continue;
        }
        let raw = match std::fs::read_to_string(&skill_md) {
            Ok(r) => r,
            Err(_) => {
                skip(OmissionReason::Unreadable);
                continue;
            }
        };
        match parse_frontmatter(&raw) {
            Ok(fm) if fm.name == LEAD_SKILL_NAME => {}
            Ok(fm) => {
                let meta = SkillMeta {
                    name: fm.name.clone(),
                    description: fm.description,
                    skill_md_path: shown_path(project_root, home, &skill_md),
                    dir: shown_path(project_root, home, &dir),
                };
                by_name.entry(fm.name).or_default().push(Candidate { meta, file: skill_md });
            }
            Err(detail) => skip(OmissionReason::InvalidFrontmatter { detail }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Frontmatter {
    pub name: String,
    pub description: String,
}

fn frontmatter_block(text: &str) -> Result<&str, &'static str> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut lines = text.split_inclusive('\n');
    let opening = lines
        .next()
        .filter(|l| l.trim() == "---")
        .ok_or("missing frontmatter opening delimiter ---")?;
    let mut offset = opening.len();
    for line in lines {
        if line.trim() == "---" {
            return Ok(&text[opening.len()..offset]);
        }
        offset += line.len();
    }
    Err("missing frontmatter closing delimiter ---")
}

pub(crate) fn parse_frontmatter(text: &str) -> Result<Frontmatter, String> {
    let block = frontmatter_block(text)?;
    let lines: Vec<&str> = block.lines().collect();
    let mut fields: BTreeMap<String, String> = BTreeMap::new();
    let top = lines.iter().find(|l| is_content(l)).map_or(0, |l| indent_of(l));
    let mut next = 0;
    while next < lines.len() {
        let line = lines[next];
        next += 1;
        if !is_content(line) || indent_of(line) != top {
            continue;
        }
        let Some((key, value)) = line.trim().split_once(':') else {
            continue;
        };
        let start = next;
        while lines.get(next).is_some_and(|l| l.trim().is_empty() || indent_of(l) > top) {
            next += 1;
        }
        let body = &lines[start..next];
        let value = value.trim();
        let value = match BlockScalar::from_header(value) {
            Some(style) => style.join(body),
            None => unquote(&continued(value, body)),
        };
        fields.insert(key.trim().to_lowercase(), value);
    }

    let name = fields.get("name").filter(|v| !v.is_empty());
    let description = fields.get("description").filter(|v| !v.is_empty());
    match (name, description) {
        (Some(name), Some(description)) => {
            Ok(Frontmatter { name: name.clone(), description: description.clone() })
        }
        (None, _) => Err("missing required field name".into()),
        (_, None) => Err("missing required field description".into()),
    }
}

struct BlockScalar {
    folded: bool,
    strip: bool,
}

impl BlockScalar {
    fn from_header(header: &str) -> Option<Self> {
        let (folded, strip) = match header {
            "|" => (false, false),
            "|-" => (false, true),
            ">" => (true, false),
            ">-" => (true, true),
            _ => return None,
        };
        Some(BlockScalar { folded, strip })
    }

    fn join(&self, body: &[&str]) -> String {
        let indent = body.iter().filter(|l| !l.trim().is_empty()).map(|l| indent_of(l)).min();
        let mut lines: Vec<&str> =
            body.iter().map(|l| l.get(indent.unwrap_or(0)..).unwrap_or("").trim_end()).collect();
        while lines.last().is_some_and(|l| l.is_empty()) {
            lines.pop();
        }
        let mut out = if self.folded { fold(&lines) } else { lines.join("\n") };
        if !self.strip && !out.is_empty() {
            out.push('\n');
        }
        out
    }
}

fn fold(lines: &[&str]) -> String {
    let mut out = String::new();
    for (n, line) in lines.iter().enumerate() {
        if line.is_empty() {
            out.push('\n');
        } else {
            if n > 0 && !lines[n - 1].is_empty() {
                out.push(' ');
            }
            out.push_str(line);
        }
    }
    out
}

fn is_content(line: &str) -> bool {
    let trimmed = line.trim();
    !trimmed.is_empty() && !trimmed.starts_with('#')
}

fn continued(first: &str, rest: &[&str]) -> String {
    let parts = std::iter::once(first).chain(rest.iter().map(|l| l.trim()));
    parts.filter(|part| !part.is_empty()).collect::<Vec<_>>().join(" ")
}

fn indent_of(line: &str) -> usize {
    line.len() - line.trim_start_matches([' ', '\t']).len()
}

fn unquote(v: &str) -> String {
    let bytes = v.as_bytes();
    if v.len() >= 2
        && ((bytes[0] == b'"' && bytes[v.len() - 1] == b'"')
            || (bytes[0] == b'\'' && bytes[v.len() - 1] == b'\''))
    {
        v[1..v.len() - 1].to_string()
    } else {
        v.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_skill(root: &Path, rel: &str, name: &str, description: &str, body: &str) -> PathBuf {
        let dir = root.join(rel).join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {description}\n---\n{body}"),
        )
        .unwrap();
        dir
    }

    #[test]
    fn parses_valid_frontmatter() {
        let fm = parse_frontmatter(
            "---\nname: deploy\ndescription: deploy to staging\n---\nbody instructions",
        )
        .unwrap();
        assert_eq!(fm.name, "deploy");
        assert_eq!(fm.description, "deploy to staging");
    }

    #[test]
    fn block_scalar_descriptions_keep_or_fold_line_breaks_and_strip_on_dash() {
        let body = "  first line\n  second line\n\n  after a blank\n\n";
        for (header, want) in [
            ("|", "first line\nsecond line\n\nafter a blank\n"),
            ("|-", "first line\nsecond line\n\nafter a blank"),
            (">", "first line second line\nafter a blank\n"),
            (">-", "first line second line\nafter a blank"),
        ] {
            let text = format!("---\nname: n\ndescription: {header}\n{body}license: MIT\n---\n");
            let fm = parse_frontmatter(&text).unwrap();
            assert_eq!(fm.description, want, "{header}");
            assert_eq!(fm.name, "n", "{header}");
        }
    }

    #[test]
    fn a_block_scalar_line_starting_with_non_ascii_whitespace_keeps_its_text() {
        let cases = [
            ("description: |\n \u{3000}first\n  second\n", "\u{3000}first\n second\n"),
            ("description: |\n  \u{a0}first\n   second\n", "\u{a0}first\n second\n"),
            ("description: |\n  é one\n  two\n", "é one\ntwo\n"),
            ("description: |\n\tfirst\n\tsecond\n", "first\nsecond\n"),
        ];
        for (block, want) in cases {
            let fm = parse_frontmatter(&format!("---\nname: x\n{block}---\n")).unwrap();
            assert_eq!(fm.description, want, "{block:?}");
        }
    }

    #[test]
    fn key_like_lines_inside_a_block_scalar_stay_part_of_its_value() {
        let fm = parse_frontmatter(
            "---\ndescription: |-\n  use it when:\n  name: not a key\nname: real\n---\n",
        )
        .unwrap();
        assert_eq!(fm.description, "use it when:\nname: not a key");
        assert_eq!(fm.name, "real");
    }

    #[test]
    fn a_nested_key_never_overrides_a_top_level_field() {
        let cases = [
            "---\nname: deploy\ndescription: d\nmetadata:\n  name: internal-id\n---\n",
            "---\nmetadata:\n  description: nested\nname: deploy\ndescription: d\n---\n",
            "---\nname: deploy\ndescription: d\nhooks:\n  - name: lint\n---\n",
        ];
        for text in cases {
            let fm = parse_frontmatter(text).unwrap();
            assert_eq!((fm.name.as_str(), fm.description.as_str()), ("deploy", "d"), "{text:?}");
        }
    }

    #[test]
    fn a_plain_or_quoted_value_continued_on_indented_lines_is_joined_with_spaces() {
        let cases = [
            (
                "description: Use this when\n  you deploy\n  to staging\n",
                "Use this when you deploy to staging",
            ),
            ("description:\n  Use it to deploy\n", "Use it to deploy"),
            ("description: \"Use it when:\n  you deploy\"\n", "Use it when: you deploy"),
            ("description: Use it\n  Triggers: deploy\n", "Use it Triggers: deploy"),
        ];
        for (block, want) in cases {
            let fm = parse_frontmatter(&format!("---\nname: x\n{block}---\n")).unwrap();
            assert_eq!(fm.description, want, "{block:?}");
            assert_eq!(fm.name, "x", "{block:?}");
        }
    }

    #[test]
    fn strips_quotes_and_ignores_comments() {
        let fm = parse_frontmatter("---\n# comment\nname: \"x\"\ndescription: 'y'\n---\n").unwrap();
        assert_eq!(fm.name, "x");
        assert_eq!(fm.description, "y");
    }

    #[test]
    fn unknown_frontmatter_keys_are_ignored() {
        let fm = parse_frontmatter(
            "---\nname: n\ndescription: d\nallowed-tools: Bash\nlicense: MIT\nmodel: opus\n---\n",
        )
        .unwrap();
        assert_eq!(fm.name, "n");
        assert_eq!(fm.description, "d");
    }

    #[test]
    fn missing_name_is_error() {
        let err = parse_frontmatter("---\ndescription: d\n---\n").unwrap_err();
        assert!(err.contains("name"));
    }

    #[test]
    fn missing_description_is_error() {
        let err = parse_frontmatter("---\nname: n\n---\n").unwrap_err();
        assert!(err.contains("description"));
    }

    #[test]
    fn empty_field_value_is_missing() {
        let err = parse_frontmatter("---\nname:\ndescription: d\n---\n").unwrap_err();
        assert!(err.contains("name"));
    }

    #[test]
    fn no_opening_fence_is_error() {
        let err = parse_frontmatter("name: n\ndescription: d\n").unwrap_err();
        assert!(err.contains("opening"));
    }

    #[test]
    fn unclosed_frontmatter_is_error() {
        let err = parse_frontmatter("---\nname: n\ndescription: d\n").unwrap_err();
        assert!(err.contains("closing"));
    }

    #[test]
    fn frontmatter_survives_a_bom_crlf_trailing_spaces_and_a_longer_dash_line() {
        for text in [
            "--- \nname: n\ndescription: d\n---\nstep",
            "---\r\nname: n\r\ndescription: d\r\n---\r\nstep",
            "\u{feff}---\nname: n\ndescription: d\n---\nstep",
            "---\nname: n\ndescription: d\n---  \n\nstep",
            "---\nname: n\ndescription: d\n----\nstill yaml\n---\nstep",
        ] {
            assert!(parse_frontmatter(text).is_ok(), "{text:?} must validate");
        }
    }

    #[test]
    fn the_skill_directories_that_other_agents_write_are_pinned() {
        assert_eq!(SKILLS_RELS_LOWEST_FIRST, [".claude/skills", ".agents/skills"]);
    }

    #[test]
    fn a_skill_in_any_of_the_four_roots_is_shown_under_a_path_that_reads_it() {
        let home = tempfile::tempdir().unwrap();
        let proj = tempfile::tempdir().unwrap();
        write_skill(home.path(), CLAUDE_SKILLS_REL, "a", "home claude", "body of a");
        write_skill(home.path(), SHARED_SKILLS_REL, "b", "home agents", "body of b");
        write_skill(proj.path(), CLAUDE_SKILLS_REL, "c", "project claude", "body of c");
        write_skill(proj.path(), SHARED_SKILLS_REL, "d", "project agents", "body of d");

        let found = discover_skills_in(Some(home.path()), proj.path());
        assert!(found.omissions.is_empty(), "{:?}", found.omissions);
        let shown: Vec<(&str, &str)> =
            found.skills.iter().map(|s| (s.skill_md_path.as_str(), s.dir.as_str())).collect();
        assert_eq!(
            shown,
            [
                ("~/.claude/skills/a/SKILL.md", "~/.claude/skills/a"),
                ("~/.agents/skills/b/SKILL.md", "~/.agents/skills/b"),
                (".claude/skills/c/SKILL.md", ".claude/skills/c"),
                (".agents/skills/d/SKILL.md", ".agents/skills/d"),
            ]
        );
        let ctx = crate::agent::tool::ToolContext::new(proj.path());
        for skill in &found.skills {
            let full = crate::agent::tools::files::resolve_in(
                ctx.root(),
                Some(home.path()),
                Path::new(&skill.skill_md_path),
            );
            let text = crate::agent::tools::files::read_text(&ctx, &full).unwrap();
            assert!(text.ends_with(&format!("body of {}", skill.name)), "{text}");
        }
    }

    #[test]
    fn a_root_scanned_twice_yields_no_duplicate() {
        let home = tempfile::tempdir().unwrap();
        write_skill(home.path(), SHARED_SKILLS_REL, "solo", "the only one", "");

        let found = discover_skills_in(Some(home.path()), home.path());
        assert_eq!(found.skills.len(), 1);
        assert!(found.omissions.is_empty(), "{:?}", found.omissions);
    }

    #[test]
    fn an_invalid_skill_is_one_omission_that_keeps_the_parser_reason() {
        let proj = tempfile::tempdir().unwrap();
        let skill_dir = proj.path().join(".agents/skills/broken");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(skill_dir.join("SKILL.md"), "no frontmatter").unwrap();

        let found = discover_skills_in(None, proj.path());
        assert!(found.skills.is_empty());
        assert_eq!(found.omissions.len(), 1);
        assert_eq!(
            found.omissions[0].reason,
            OmissionReason::InvalidFrontmatter {
                detail: "missing frontmatter opening delimiter ---".into()
            }
        );
        assert_eq!(found.omissions[0].kind, OmissionKind::Skill);
    }

    #[test]
    fn unreadable_skill_is_reported() {
        let proj = tempfile::tempdir().unwrap();
        let dir = proj.path().join(".agents/skills/dangling");
        std::fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink(dir.join("gone.md"), dir.join("SKILL.md")).unwrap();

        let found = discover_skills_in(None, proj.path());
        assert!(found.skills.is_empty());
        assert_eq!(found.omissions.len(), 1);
        assert_eq!(found.omissions[0].reason, OmissionReason::Unreadable);
    }

    #[test]
    fn a_symlinked_skill_loads_from_anywhere_and_is_shown_and_read_under_its_link_path() {
        let outside = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let proj = tempfile::tempdir().unwrap();
        let linked_dir = write_skill(outside.path(), "elsewhere", "linked", "dir link", "dir body");
        let file_source =
            write_skill(outside.path(), "elsewhere", "filed", "file link", "file body");
        let home_root = home.path().join(SHARED_SKILLS_REL);
        let proj_root = proj.path().join(SHARED_SKILLS_REL);
        std::fs::create_dir_all(&home_root).unwrap();
        std::fs::create_dir_all(proj_root.join("filed")).unwrap();
        std::os::unix::fs::symlink(&linked_dir, home_root.join("linked")).unwrap();
        std::os::unix::fs::symlink(
            file_source.join("SKILL.md"),
            proj_root.join("filed").join("SKILL.md"),
        )
        .unwrap();

        let found = discover_skills_in(Some(home.path()), proj.path());
        assert!(found.omissions.is_empty(), "{:?}", found.omissions);
        let shown: Vec<(&str, &str)> =
            found.skills.iter().map(|s| (s.skill_md_path.as_str(), s.dir.as_str())).collect();
        assert_eq!(
            shown,
            [
                (".agents/skills/filed/SKILL.md", ".agents/skills/filed"),
                ("~/.agents/skills/linked/SKILL.md", "~/.agents/skills/linked"),
            ]
        );
        let ctx = crate::agent::tool::ToolContext::new(proj.path());
        let home = Some(home.path());
        for ((skill_md, _), body) in shown.iter().zip(["file body", "dir body"]) {
            let full =
                crate::agent::tools::files::resolve_in(ctx.root(), home, Path::new(skill_md));
            let text = crate::agent::tools::files::read_text(&ctx, &full).unwrap();
            assert!(text.ends_with(body), "{skill_md}: {text}");
        }
    }

    #[test]
    fn a_link_loop_in_the_skills_directory_ends_discovery_and_a_looping_skill_file_is_omitted() {
        let proj = tempfile::tempdir().unwrap();
        let root = proj.path().join(SHARED_SKILLS_REL);
        std::fs::create_dir_all(root.join("selfish")).unwrap();
        std::os::unix::fs::symlink("SKILL.md", root.join("selfish").join("SKILL.md")).unwrap();
        std::os::unix::fs::symlink("ping", root.join("pong")).unwrap();
        std::os::unix::fs::symlink("pong", root.join("ping")).unwrap();
        std::os::unix::fs::symlink(".", root.join("here")).unwrap();
        write_skill(proj.path(), SHARED_SKILLS_REL, "fine", "still loads", "");

        let found = discover_skills_in(None, proj.path());
        let names: Vec<&str> = found.skills.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["fine"]);
        assert_eq!(
            found.omissions,
            [Omission {
                kind: OmissionKind::Skill,
                path: ".agents/skills/selfish/SKILL.md".into(),
                reason: OmissionReason::Unreadable,
            }]
        );
    }

    #[test]
    fn a_non_utf8_skill_file_is_omitted_as_unreadable() {
        let proj = tempfile::tempdir().unwrap();
        let dir = proj.path().join(SHARED_SKILLS_REL).join("binary");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("SKILL.md"), b"---\nname: \xff\n---\n").unwrap();

        let found = discover_skills_in(None, proj.path());
        assert!(found.skills.is_empty(), "{found:?}");
        assert_eq!(found.omissions.len(), 1);
        assert_eq!(found.omissions[0].reason, OmissionReason::Unreadable);
    }

    #[test]
    fn the_project_beats_home_then_agents_beats_claude_and_each_differing_loser_is_reported() {
        const ROOTS_LOWEST_FIRST: [(bool, &str, &str); 4] = [
            (true, CLAUDE_SKILLS_REL, "~/.claude/skills/dup"),
            (true, SHARED_SKILLS_REL, "~/.agents/skills/dup"),
            (false, CLAUDE_SKILLS_REL, ".claude/skills/dup"),
            (false, SHARED_SKILLS_REL, ".agents/skills/dup"),
        ];
        for used in [&[0, 1][..], &[1, 2], &[2, 3], &[0, 1, 2, 3]] {
            let home = tempfile::tempdir().unwrap();
            let proj = tempfile::tempdir().unwrap();
            for &n in used {
                let (at_home, rel, shown) = ROOTS_LOWEST_FIRST[n];
                let level = if at_home { home.path() } else { proj.path() };
                write_skill(level, rel, "dup", shown, "");
            }

            let found = discover_skills_in(Some(home.path()), proj.path());

            let (winner, losers) = used.split_last().unwrap();
            let winner = ROOTS_LOWEST_FIRST[*winner].2;
            assert_eq!(found.skills.len(), 1, "{used:?}");
            assert_eq!(found.skills[0].description, winner, "{used:?}");
            assert_eq!(found.skills[0].dir, winner, "{used:?}");
            let mut want: Vec<Omission> = losers
                .iter()
                .map(|&n| Omission {
                    kind: OmissionKind::Skill,
                    path: format!("{}/SKILL.md", ROOTS_LOWEST_FIRST[n].2),
                    reason: OmissionReason::DuplicateName { winner: winner.into() },
                })
                .collect();
            want.sort_by(|a, b| a.path.cmp(&b.path));
            assert_eq!(found.omissions, want, "{used:?}");
        }
    }

    #[test]
    fn the_skill_shipped_for_the_lead_is_never_offered_to_a_wingman() {
        let shipped = include_str!("../../skills/remex/SKILL.md");
        assert_eq!(parse_frontmatter(shipped).unwrap().name, LEAD_SKILL_NAME);

        let home = tempfile::tempdir().unwrap();
        let proj = tempfile::tempdir().unwrap();
        for (level, rel) in [
            (home.path(), CLAUDE_SKILLS_REL),
            (home.path(), SHARED_SKILLS_REL),
            (proj.path(), CLAUDE_SKILLS_REL),
            (proj.path(), SHARED_SKILLS_REL),
        ] {
            let dir = level.join(rel).join("remex");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("SKILL.md"), shipped).unwrap();
        }
        write_skill(home.path(), SHARED_SKILLS_REL, "deploy", "ships it", "");

        let found = discover_skills_in(Some(home.path()), proj.path());

        let names: Vec<&str> = found.skills.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["deploy"]);
        assert!(found.omissions.is_empty(), "{:?}", found.omissions);
    }

    #[test]
    fn a_linked_or_byte_identical_duplicate_is_dropped_without_a_report() {
        for linked in [true, false] {
            let home = tempfile::tempdir().unwrap();
            let proj = tempfile::tempdir().unwrap();
            let kept = write_skill(home.path(), SHARED_SKILLS_REL, "dup", "one skill", "body");
            if linked {
                let root = home.path().join(CLAUDE_SKILLS_REL);
                std::fs::create_dir_all(&root).unwrap();
                std::os::unix::fs::symlink(&kept, root.join("dup")).unwrap();
            } else {
                write_skill(home.path(), CLAUDE_SKILLS_REL, "dup", "one skill", "body");
            }

            let found = discover_skills_in(Some(home.path()), proj.path());

            let dirs: Vec<&str> = found.skills.iter().map(|s| s.dir.as_str()).collect();
            assert_eq!(dirs, ["~/.agents/skills/dup"], "linked: {linked}");
            assert!(found.omissions.is_empty(), "linked: {linked}: {:?}", found.omissions);
        }
    }

    #[test]
    fn a_loser_is_compared_with_the_skill_that_was_kept_not_with_one_that_lost_too() {
        let home = tempfile::tempdir().unwrap();
        let proj = tempfile::tempdir().unwrap();
        write_skill(home.path(), CLAUDE_SKILLS_REL, "dup", "kept text", "");
        write_skill(home.path(), SHARED_SKILLS_REL, "dup", "other text", "");
        write_skill(proj.path(), SHARED_SKILLS_REL, "dup", "kept text", "");

        let found = discover_skills_in(Some(home.path()), proj.path());

        assert_eq!(
            found.omissions,
            [Omission {
                kind: OmissionKind::Skill,
                path: "~/.agents/skills/dup/SKILL.md".into(),
                reason: OmissionReason::DuplicateName { winner: ".agents/skills/dup".into() },
            }]
        );
    }
}
