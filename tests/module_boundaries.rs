use std::path::{Path, PathBuf};

fn rust_sources(root: &str) -> Vec<PathBuf> {
    fn walk(path: &Path, out: &mut Vec<PathBuf>) {
        if path.is_dir() {
            for entry in
                std::fs::read_dir(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
            {
                walk(&entry.expect("a readable directory entry").path(), out);
            }
        } else if path.is_file() && path.extension().is_some_and(|e| e == "rs") {
            out.push(path.to_path_buf());
        }
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join(root);
    let mut out = Vec::new();
    walk(&root, &mut out);
    assert!(!out.is_empty(), "no Rust sources at {}", root.display());
    out
}

fn module_path(source: &Path) -> Vec<String> {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let relative = source.strip_prefix(&src).unwrap_or(source).with_extension("");
    let mut segments: Vec<String> =
        relative.iter().map(|part| part.to_string_lossy().into_owned()).collect();
    if segments.last().is_some_and(|last| ["mod", "lib", "main"].contains(&last.as_str())) {
        segments.pop();
    }
    segments
}

fn expand_tree<'a>(text: &'a str, prefix: &str, out: &mut Vec<String>) -> &'a str {
    let mut path = prefix.to_string();
    let mut rest = text.trim_start();
    loop {
        if let Some(group) = rest.strip_prefix('{') {
            rest = group;
            loop {
                rest = expand_tree(rest, &path, out).trim_start();
                match rest.strip_prefix(',') {
                    Some(next) => rest = next,
                    None => return rest.strip_prefix('}').unwrap_or(rest),
                }
            }
        }
        let len = rest.find(|c: char| !(c.is_alphanumeric() || c == '_')).unwrap_or(rest.len());
        path.push_str(&rest[..len]);
        rest = &rest[len..];
        match rest.trim_start().strip_prefix("::") {
            Some(next) => {
                path.push_str("::");
                rest = next.trim_start();
            }
            None => {
                out.push(path);
                return rest;
            }
        }
    }
}

fn reached_paths(module: &[String], text: &str) -> Vec<String> {
    let is_ident = |c: char| c.is_alphanumeric() || c == '_';
    let mut relative = Vec::new();
    for root in ["crate", "super"] {
        for (at, _) in text.match_indices(root) {
            let starts_a_word = !text[..at].chars().next_back().is_some_and(is_ident);
            let tail = &text[at + root.len()..];
            if starts_a_word && tail.trim_start().starts_with("::") {
                expand_tree(&text[at..], "", &mut relative);
            }
        }
    }
    relative
        .into_iter()
        .filter_map(|path| {
            let mut segments = path.split("::");
            let mut absolute = match segments.next()? {
                "crate" => Vec::new(),
                _ => module[..module.len().saturating_sub(1)].to_vec(),
            };
            let mut segments = segments.peekable();
            while segments.next_if_eq(&"super").is_some() {
                absolute.pop();
            }
            absolute.extend(segments.map(str::to_string));
            Some(format!("crate::{}", absolute.join("::")))
        })
        .collect()
}

fn reaches(module: &[String], text: &str, banned: &str) -> bool {
    reached_paths(module, text)
        .iter()
        .any(|path| path == banned || path.starts_with(&format!("{banned}::")))
}

#[test]
fn the_layering_scanner_sees_grouped_multi_line_and_relative_paths() {
    let cases: &[(&str, &str, &str, bool)] = &[
        ("agent/x.rs", "use crate::cli::Console;", "crate::cli", true),
        ("agent/x.rs", "use crate::{cli, agent};", "crate::cli", true),
        ("agent/x.rs", "use crate::{\n    agent::x,\n    cli::Console,\n};", "crate::cli", true),
        ("agent/x.rs", "use crate::{agent, startup::{self, Rss}};", "crate::startup", true),
        ("agent/x.rs", "let _ = crate :: cli :: run();", "crate::cli", true),
        ("agent/mod.rs", "use super::cli;", "crate::cli", true),
        ("agent/x/y.rs", "use super::super::super::cli::X;", "crate::cli", true),
        ("agent/x.rs", "use super::cli;", "crate::cli", false),
        ("agent/x.rs", "use crate::agent::client;", "crate::cli", false),
        ("agent/x.rs", "use crate::{agent::{cli as _}};", "crate::cli", false),
        ("agent/x.rs", "use crate::clix;", "crate::cli", false),
        ("agent/x.rs", "let supercrate = a < b;", "crate::cli", false),
    ];
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    for &(file, text, banned, expected) in cases {
        let module = module_path(&src.join(file));
        assert_eq!(
            reaches(&module, text, banned),
            expected,
            "{file} {text:?} reaching {banned}: paths {:?}",
            reached_paths(&module, text)
        );
    }
}

fn assert_absent(root: &str, banned: &[&str]) {
    let mut found = Vec::new();
    for path in rust_sources(root) {
        let text = std::fs::read_to_string(&path).expect("a UTF-8 source file");
        let module = module_path(&path);
        for needle in banned {
            if reaches(&module, &text, needle) {
                found.push(format!("{}: {needle}", path.display()));
            }
        }
    }
    assert!(found.is_empty(), "{root} reaches outside its layer:\n  {}", found.join("\n  "));
}

#[test]
fn the_agent_module_never_reaches_into_the_front_end_or_the_startup_measurement() {
    assert_absent("src/agent", &["crate::cli", "crate::startup"]);
}

#[test]
fn the_startup_module_never_reaches_into_the_front_end() {
    assert_absent("src/startup.rs", &["crate::cli"]);
}

fn module_roots() -> Vec<PathBuf> {
    rust_sources("src")
        .into_iter()
        .filter(|path| {
            path.ends_with("lib.rs") || path.ends_with("mod.rs") || path.with_extension("").is_dir()
        })
        .collect()
}

#[test]
fn every_module_with_submodules_holds_only_declarations_and_re_exports() {
    let roots = module_roots();
    for both_layouts in ["src/agent/mod.rs", "src/agent/history.rs"] {
        assert!(roots.iter().any(|p| p.ends_with(both_layouts)), "{both_layouts} is not a root");
    }
    let declaration =
        regex::Regex::new(r"(?s)#!?\[[^\]]*\]|(pub(\([^)]*\))?\s+)?(use\s[^;]*|mod\s+\w+\s*);")
            .expect("a valid pattern");
    let mut found = Vec::new();
    for path in roots {
        let text = std::fs::read_to_string(&path).expect("a UTF-8 source file");
        let rest = declaration.replace_all(&text, "");
        if let Some(line) = rest.lines().map(str::trim).find(|line| !line.is_empty()) {
            found.push(format!("{}: {line}", path.display()));
        }
    }
    assert!(
        found.is_empty(),
        "move these into a leaf named after its primary item:\n  {}",
        found.join("\n  ")
    );
}
