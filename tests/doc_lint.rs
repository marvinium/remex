use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::process::Command;
use std::sync::LazyLock;

use regex::{Captures, Regex};

const EXEMPT_PREFIXES: &[&str] = &["tests/fixtures/"];
const MAX_SENTENCE_WORDS: usize = 30;
const BANNED: &[&str] = &[
    "a variety of",
    "actually",
    "basically",
    "comprehensive",
    "easily",
    "easy",
    "effortless",
    "effortlessly",
    "feel free",
    "in order to",
    "it is worth noting",
    "it's worth noting",
    "just",
    "leverage",
    "new:",
    "no longer",
    "note that",
    "now supports",
    "obviously",
    "of course",
    "out of the box",
    "please",
    "powerful",
    "previously",
    "really",
    "robust",
    "seamless",
    "seamlessly",
    "simply",
    "utilize",
    "various",
    "very",
];

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap_or_else(|e| panic!("{pattern}: {e}"))
}

static CJK: LazyLock<Regex> =
    LazyLock::new(|| regex(r"[\x{3000}-\x{303F}\x{3400}-\x{9FFF}\x{FF00}-\x{FFEF}]"));
static FENCE: LazyLock<Regex> = LazyLock::new(|| regex(r"^\s*(```|~~~)"));
static INLINE_CODE: LazyLock<Regex> = LazyLock::new(|| regex(r"`[^`]*`"));
static LINK: LazyLock<Regex> = LazyLock::new(|| regex(r"!?\[([^\]]*)\]\(([^)\s]+)\)"));
static WORD: LazyLock<Regex> = LazyLock::new(|| regex(r"[A-Za-z0-9][A-Za-z0-9'’.-]*"));
static BLOCK_START: LazyLock<Regex> =
    LazyLock::new(|| regex(r"^\s*(#{1,6}\s|[-*+]\s|\d+\.\s|>|\|)"));
static BLOCK_MARKER: LazyLock<Regex> =
    LazyLock::new(|| regex(r"^\s*(#{1,6}\s+|[-*+]\s+|\d+\.\s+|>\s*)"));
static TABLE_SEPARATOR: LazyLock<Regex> = LazyLock::new(|| regex(r"^[\s|:-]+$"));
static HEADING: LazyLock<Regex> = LazyLock::new(|| regex(r"^#{1,6}\s+(.*?)\s*#*\s*$"));
static URL_SCHEME: LazyLock<Regex> = LazyLock::new(|| regex(r"^[a-z][a-z0-9+.-]*:"));
static NOT_SLUG: LazyLock<Regex> = LazyLock::new(|| regex(r"[^\w\s-]"));
static SPACE: LazyLock<Regex> = LazyLock::new(|| regex(r"\s"));
static BANNED_EDGE: LazyLock<Regex> = LazyLock::new(|| regex(r"^[\w'’-]$"));
static BANNED_ANY: LazyLock<Regex> = LazyLock::new(|| {
    let alternatives: Vec<String> = BANNED.iter().map(|b| regex::escape(b)).collect();
    regex(&format!("(?i)^(?:{})", alternatives.join("|")))
});
static BANNED_EACH: LazyLock<Vec<Regex>> =
    LazyLock::new(|| BANNED.iter().map(|b| regex(&format!("(?i)^{}", regex::escape(b)))).collect());

fn flush<'a>(blocks: &mut Vec<Vec<(usize, &'a str)>>, current: &mut Vec<(usize, &'a str)>) {
    if !current.is_empty() {
        blocks.push(std::mem::take(current));
    }
}

fn prose_blocks(src: &str) -> Vec<(usize, String)> {
    let mut blocks = Vec::new();
    let mut current = Vec::new();
    let mut fenced = false;
    for (number, line) in (1..).zip(src.lines()) {
        if FENCE.is_match(line) {
            fenced = !fenced;
            flush(&mut blocks, &mut current);
            continue;
        }
        if fenced {
            continue;
        }
        if line.trim().is_empty() {
            flush(&mut blocks, &mut current);
            continue;
        }
        if line.trim_start().starts_with('|') {
            flush(&mut blocks, &mut current);
            if !TABLE_SEPARATOR.is_match(line) {
                blocks.extend(
                    line.trim().trim_matches('|').split('|').map(|cell| vec![(number, cell)]),
                );
            }
            continue;
        }
        if BLOCK_START.is_match(line) {
            flush(&mut blocks, &mut current);
        }
        current.push((number, line));
    }
    flush(&mut blocks, &mut current);
    blocks
        .into_iter()
        .map(|block| {
            let joined: Vec<&str> = block.iter().map(|&(_, text)| text).collect();
            (block[0].0, plain(&joined.join(" ")))
        })
        .collect()
}

fn plain(text: &str) -> String {
    let text = INLINE_CODE.replace_all(text, "code");
    let text = LINK.replace_all(&text, "$1");
    BLOCK_MARKER.replace(&text, "").into_owned()
}

fn words(text: &str) -> Vec<&str> {
    WORD.find_iter(text).map(|m| m.as_str()).collect()
}

fn cjk_lines(src: &str) -> Vec<usize> {
    (1..).zip(src.lines()).filter(|(_, line)| CJK.is_match(line)).map(|(n, _)| n).collect()
}

fn is_banned_edge(c: char) -> bool {
    BANNED_EDGE.is_match(c.encode_utf8(&mut [0; 4]))
}

fn banned_len(rest: &str) -> Option<usize> {
    if !BANNED_ANY.is_match(rest) {
        return None;
    }
    BANNED_EACH
        .iter()
        .filter_map(|re| re.find(rest))
        .map(|m| m.end())
        .find(|&end| !rest[end..].chars().next().is_some_and(is_banned_edge))
}

fn banned_in(text: &str) -> Vec<String> {
    let mut hits = Vec::new();
    let mut i = 0;
    while let Some(c) = text[i..].chars().next() {
        let after_edge = text[..i].chars().next_back().is_some_and(is_banned_edge);
        match banned_len(&text[i..]).filter(|_| !after_edge) {
            Some(len) => {
                hits.push(text[i..i + len].to_string());
                i += len;
            }
            None => i += c.len_utf8(),
        }
    }
    hits
}

fn banned_hits(src: &str) -> Vec<(usize, String)> {
    prose_blocks(src)
        .into_iter()
        .flat_map(|(n, text)| banned_in(&text).into_iter().map(move |w| (n, w)))
        .collect()
}

fn sentences(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut previous = None;
    let mut chars = text.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if c.is_whitespace() && matches!(previous, Some('.' | '!' | '?')) {
            out.push(&text[start..i]);
            start = i + c.len_utf8();
            while let Some(&(j, next)) = chars.peek().filter(|&&(_, next)| next.is_whitespace()) {
                start = j + next.len_utf8();
                chars.next();
            }
        }
        previous = Some(c);
    }
    out.push(&text[start..]);
    out
}

fn long_sentences(src: &str) -> Vec<(usize, usize, String)> {
    let mut hits = Vec::new();
    for (n, text) in prose_blocks(src) {
        for sentence in sentences(&text) {
            let count = words(sentence).len();
            if count > MAX_SENTENCE_WORDS {
                hits.push((n, count, sentence.trim().to_string()));
            }
        }
    }
    hits
}

fn slug(heading: &str) -> String {
    let lower = heading.trim().to_lowercase();
    let text = INLINE_CODE.replace_all(&lower, |c: &Captures| {
        let code = &c[0];
        code[1..code.len() - 1].to_string()
    });
    let text = LINK.replace_all(&text, "$1");
    let text = NOT_SLUG.replace_all(&text, "");
    SPACE.replace_all(&text, "-").into_owned()
}

fn anchors(src: &str) -> HashSet<String> {
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut out = HashSet::new();
    let mut fenced = false;
    for line in src.lines() {
        if FENCE.is_match(line) {
            fenced = !fenced;
            continue;
        }
        if fenced {
            continue;
        }
        if let Some(c) = HEADING.captures(line) {
            let base = slug(&c[1]);
            let n = seen.entry(base.clone()).or_insert(0);
            out.insert(if *n == 0 { base } else { format!("{base}-{n}") });
            *n += 1;
        }
    }
    out
}

fn links(src: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let mut fenced = false;
    for (number, line) in (1..).zip(src.lines()) {
        if FENCE.is_match(line) {
            fenced = !fenced;
            continue;
        }
        if !fenced {
            let bare = INLINE_CODE.replace_all(line, "");
            out.extend(LINK.captures_iter(&bare).map(|c| (number, c[2].to_string())));
        }
    }
    out
}

fn dirname(path: &str) -> &str {
    match path.rfind('/') {
        Some(i) => {
            let head = &path[..=i];
            match head.trim_end_matches('/') {
                "" => head,
                trimmed => trimmed,
            }
        }
        None => "",
    }
}

fn join(dir: &str, file: &str) -> String {
    if file.starts_with('/') || dir.is_empty() {
        file.to_string()
    } else if dir.ends_with('/') {
        format!("{dir}{file}")
    } else {
        format!("{dir}/{file}")
    }
}

fn normpath(path: &str) -> String {
    let leading = match path {
        p if p.starts_with("//") && !p.starts_with("///") => "//",
        p if p.starts_with('/') => "/",
        _ => "",
    };
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." if (leading.is_empty() && parts.is_empty()) || parts.last() == Some(&"..") => {
                parts.push(part);
            }
            ".." => {
                parts.pop();
            }
            _ => parts.push(part),
        }
    }
    let joined = format!("{leading}{}", parts.join("/"));
    if joined.is_empty() {
        ".".to_string()
    } else {
        joined
    }
}

fn broken_links(
    path: &str,
    src: &str,
    read: &dyn Fn(&str) -> Option<String>,
) -> Vec<(usize, String, &'static str)> {
    let mut hits = Vec::new();
    for (n, target) in links(src) {
        if URL_SCHEME.is_match(&target) {
            continue;
        }
        let (file_part, anchor) = target.split_once('#').unwrap_or((&target, ""));
        let dest = if file_part.is_empty() {
            path.to_string()
        } else {
            normpath(&join(dirname(path), file_part))
        };
        let why = match read(&dest) {
            None => Some("no such file"),
            Some(dest_src)
                if !anchor.is_empty()
                    && dest.ends_with(".md")
                    && !anchors(&dest_src).contains(anchor) =>
            {
                Some("no such heading")
            }
            Some(_) => None,
        };
        if let Some(why) = why {
            hits.push((n, target.clone(), why));
        }
    }
    hits
}

fn lint(path: &str, src: &str, read: &dyn Fn(&str) -> Option<String>) -> Vec<String> {
    let mut problems: Vec<String> = cjk_lines(src)
        .into_iter()
        .map(|n| format!("{path}:{n}: CJK text; docs are English"))
        .collect();
    problems.extend(
        banned_hits(src).into_iter().map(|(n, w)| format!("{path}:{n}: banned word {w:?}")),
    );
    problems.extend(long_sentences(src).into_iter().map(|(n, c, s)| {
        let head: String = s.chars().take(80).collect();
        format!("{path}:{n}: sentence has {c} words (max {MAX_SENTENCE_WORDS}): {head}")
    }));
    problems.extend(
        broken_links(path, src, read)
            .into_iter()
            .map(|(n, t, why)| format!("{path}:{n}: broken link {t} ({why})")),
    );
    problems
}

fn tracked_markdown(root: &Path) -> Vec<String> {
    let out = Command::new("git")
        .args(["ls-files", "--cached", "--others", "--exclude-standard", "*.md"])
        .current_dir(root)
        .output()
        .expect("git runs");
    assert!(out.status.success(), "git ls-files failed: {}", String::from_utf8_lossy(&out.stderr));
    let mut paths: Vec<String> = String::from_utf8(out.stdout)
        .expect("git prints UTF-8 paths")
        .lines()
        .filter(|p| root.join(p).is_file() && !EXEMPT_PREFIXES.iter().any(|e| p.starts_with(e)))
        .map(str::to_string)
        .collect();
    paths.sort();
    paths
}

fn read_file(root: &Path, path: &str) -> Option<String> {
    let full = root.join(path);
    if full.is_dir() {
        return Some(String::new());
    }
    std::fs::read_to_string(full).ok()
}

#[test]
fn every_markdown_file_in_the_repo_passes_the_docs_lint() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let every = tracked_markdown(root);
    let read = |p: &str| read_file(root, p);
    let mut problems = Vec::new();
    for path in &every {
        let src = read(path).unwrap_or_else(|| panic!("{path}: unreadable"));
        problems.extend(lint(path, &src, &read));
    }
    assert!(
        problems.is_empty(),
        "{}\ndoc_lint: {} problem(s), {} file(s)",
        problems.join("\n"),
        problems.len(),
        every.len()
    );
}

type Located<'a> = &'a [(usize, &'a str)];
type LinkCase<'a> = (&'a str, &'a str, &'a str, &'a [(&'a str, &'a str)], &'a [&'a str]);

fn long_line(n: usize) -> String {
    format!("{}.\n", vec!["word"; n].join(" "))
}

fn reader(files: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
    let files: HashMap<String, String> =
        files.iter().map(|&(p, s)| (p.to_string(), s.to_string())).collect();
    move |p| files.get(p).cloned()
}

#[test]
fn cjk_is_flagged_on_every_line_it_appears_even_inside_code() {
    let cases: &[(&str, &str, &[usize])] = &[
        ("cjk prose is flagged by line", "ok\n中文\n", &[2]),
        ("cjk inside a code block is still flagged", "```\n# 注释\n```\n", &[2]),
        ("english has no cjk lines", "plain English\n", &[]),
    ];
    for &(name, src, expected) in cases {
        assert_eq!(cjk_lines(src), expected, "{name}");
    }
}

#[test]
fn banned_words_are_flagged_only_as_whole_words_in_prose() {
    let cases: &[(&str, &str, Located)] = &[
        ("a banned word in prose is flagged", "You can simply run it.\n", &[(1, "simply")]),
        ("banned words match case-insensitively", "Just run it.\n", &[(1, "Just")]),
        ("a banned phrase is flagged", "Run it in order to win.\n", &[(1, "in order to")]),
        ("a banned word inside a longer word is fine", "Adjust the overlay.\n", &[]),
        ("a banned word in inline code is fine", "Pass `--just` here.\n", &[]),
        ("a banned word in a fenced block is fine", "```\nsimply\n```\n", &[]),
        ("a banned word in a link target is fine", "See [docs](simply.md).\n", &[]),
        (
            "a banned word in a table cell is flagged",
            "| a | b |\n| --- | --- |\n| x | very |\n",
            &[(3, "very")],
        ),
        (
            "a longer alternative is tried when a shorter one runs into a word",
            "It is effortlessly done.\n",
            &[(1, "effortlessly")],
        ),
        ("a hyphen next to a banned word is a word edge", "An easy-going tool.\n", &[]),
        ("a curly apostrophe next to a banned word is a word edge", "It really’s fine.\n", &[]),
        ("an underscore next to a banned word is a word edge", "Call x_simply here.\n", &[]),
        (
            "every occurrence in a block is reported at the block's first line",
            "Very nice.\nvery good.\n",
            &[(1, "Very"), (1, "very")],
        ),
    ];
    for &(name, src, expected) in cases {
        let expected: Vec<(usize, String)> =
            expected.iter().map(|&(n, w)| (n, w.to_string())).collect();
        assert_eq!(banned_hits(src), expected, "{name}");
    }
}

#[test]
fn sentences_over_the_limit_are_flagged_at_their_block_line() {
    let two_short = format!("{}\n", format!("{}. ", "a ".repeat(20)).repeat(2));
    let soft_wrapped = format!("{}\n", "word ".repeat(16)).repeat(2);
    let list_items = format!("- {}\n", "word ".repeat(20)).repeat(2);
    let cases: &[(&str, String, &[usize])] = &[
        ("a sentence over the limit is flagged", long_line(31), &[1]),
        ("a sentence at the limit passes", long_line(30), &[]),
        ("two short sentences on one line pass", two_short, &[]),
        ("a soft-wrapped paragraph counts as one sentence", soft_wrapped, &[1]),
        ("list items are separate blocks", list_items, &[]),
    ];
    for (name, src, expected) in cases {
        let lines: Vec<usize> = long_sentences(src).into_iter().map(|(n, _, _)| n).collect();
        assert_eq!(lines, *expected, "{name}");
    }
}

#[test]
fn sentences_split_only_after_terminal_punctuation_and_whitespace() {
    let cases: &[(&str, &str, &[&str])] = &[
        (
            "each terminal mark followed by whitespace ends a sentence",
            "Stop.  Go!\tNow? end.x",
            &["Stop.", "Go!", "Now?", "end.x"],
        ),
        ("a trailing terminal mark leaves no empty piece without whitespace", "One.", &["One."]),
        ("trailing whitespace after a mark leaves an empty piece", "One. ", &["One.", ""]),
    ];
    for &(name, text, expected) in cases {
        assert_eq!(sentences(text), expected, "{name}");
    }
}

#[test]
fn prose_blocks_strip_block_markers_but_keep_inline_markup() {
    let cases: &[(&str, &str, Located)] = &[
        ("leading bold is not a list marker", "**Docs**: one.\n", &[(1, "**Docs**: one.")]),
        ("a list marker is stripped", "- item\n", &[(1, "item")]),
    ];
    for &(name, src, expected) in cases {
        let expected: Vec<(usize, String)> =
            expected.iter().map(|&(n, t)| (n, t.to_string())).collect();
        assert_eq!(prose_blocks(src), expected, "{name}");
    }
}

#[test]
fn heading_slugs_follow_the_markdown_anchor_rules() {
    let cases: &[(&str, &str, &str)] = &[
        ("a heading slug lowercases and joins with hyphens", "Web search", "web-search"),
        (
            "a heading slug drops punctuation",
            "Run it in an OpenShell sandbox (recommended)",
            "run-it-in-an-openshell-sandbox-recommended",
        ),
        ("a heading slug keeps inline code text", "`remex status`", "remex-status"),
    ];
    for &(name, heading, expected) in cases {
        assert_eq!(slug(heading), expected, "{name}");
    }
}

#[test]
fn anchors_number_duplicates_and_skip_fenced_headings() {
    let cases: &[(&str, &str, &[&str])] = &[
        ("duplicate headings get numbered anchors", "# A\n## A\n", &["a", "a-1"]),
        ("a heading inside a fence is not an anchor", "```\n# not\n```\n", &[]),
    ];
    for &(name, src, expected) in cases {
        let expected: HashSet<String> = expected.iter().map(|a| a.to_string()).collect();
        assert_eq!(anchors(src), expected, "{name}");
    }
}

#[test]
fn links_must_reach_an_existing_file_and_heading() {
    let cases: &[LinkCase] = &[
        (
            "a link to an existing file passes",
            "docs/a.md",
            "See [b](b.md).\n",
            &[("docs/b.md", "# B\n")],
            &[],
        ),
        (
            "a link to a missing file is flagged",
            "docs/a.md",
            "See [b](c.md).\n",
            &[],
            &["no such file"],
        ),
        (
            "a link to a missing heading is flagged",
            "docs/a.md",
            "See [b](b.md#nope).\n",
            &[("docs/b.md", "# B\n")],
            &["no such heading"],
        ),
        (
            "a link to an existing heading passes",
            "docs/a.md",
            "See [b](b.md#web-search).\n",
            &[("docs/b.md", "## Web search\n")],
            &[],
        ),
        (
            "a same-page anchor is checked against the page",
            "README.md",
            "# Top\nSee [x](#top) [y](#gone).\n",
            &[],
            &["no such heading"],
        ),
        (
            "a parent-relative link resolves",
            "docs/a.md",
            "See [r](../README.md#top).\n",
            &[("README.md", "# Top\n")],
            &[],
        ),
        ("external links are not checked", "a.md", "See [x](https://example.com/#a).\n", &[], &[]),
        ("links inside inline code are not checked", "a.md", "Write `[x](nope.md)`.\n", &[], &[]),
    ];
    for &(name, path, src, files, expected) in cases {
        let mut files = files.to_vec();
        files.push((path, src));
        let found: Vec<&str> =
            broken_links(path, src, &reader(&files)).into_iter().map(|(_, _, why)| why).collect();
        assert_eq!(found, expected, "{name}");
    }
}

#[test]
fn link_targets_normalise_like_posix_paths() {
    let cases: &[(&str, &str)] = &[
        ("docs/../README.md", "README.md"),
        ("../x", "../x"),
        ("docs/./a.md", "docs/a.md"),
        ("/a/../b", "/b"),
        ("//a", "//a"),
        ("///a", "/a"),
        ("", "."),
        ("a/..", "."),
        ("../../a", "../../a"),
        ("a/../../b", "../b"),
    ];
    for &(path, expected) in cases {
        assert_eq!(normpath(path), expected, "{path:?}");
    }
}

#[test]
fn lint_reports_each_problem_in_order_with_its_location() {
    let src = format!(
        "# Top\n中文 here.\nYou can simply go.\n{}See [x](nope.md) and [y](#top) [z](#gone).\n",
        long_line(31)
    );
    let problems = lint("docs/x.md", &src, &reader(&[("docs/x.md", &src)]));
    let words80 = "word ".repeat(16);
    let expected = [
        "docs/x.md:2: CJK text; docs are English".to_string(),
        "docs/x.md:1: banned word \"simply\"".to_string(),
        format!("docs/x.md:1: sentence has 31 words (max 30): {words80}"),
        "docs/x.md:5: broken link nope.md (no such file)".to_string(),
        "docs/x.md:5: broken link #gone (no such heading)".to_string(),
    ];
    assert_eq!(problems, expected, "lint output");
}
