use std::path::Path;
use std::process::Command;

type Span = (usize, usize);

const EXEMPT_PREFIXES: [&str; 1] = ["tests/fixtures/"];
const EXEMPT_FILES: [&str; 2] = ["Cargo.lock", "LICENSE"];
const COMMENTLESS_SUFFIXES: [&str; 1] = [".json"];
const IGNORE_FILE_NAMES: [&str; 2] = [".gitignore", ".dockerignore"];
const MARKDOWN_TEXT_FILE_NAMES: [&str; 1] = ["llms.txt"];
const ROBOTS_FILE_NAME: &str = "robots.txt";
const SHELL_WORD_BOUNDARY: &str = " \t\n;|&(";
const YAML_SCALAR_START: &str = " \t\n[{,";
const SHOWN_COMMENT_CHARS: usize = 100;
const PNG_SUFFIX: &str = ".png";
const PNG_SIGNATURE: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];
const PNG_TEXT_CHUNKS: [&[u8; 4]; 3] = [b"tEXt", b"zTXt", b"iTXt"];
const PNG_CHUNK_FRAME_BYTES: usize = 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Syntax {
    Rust,
    Toml,
    Markup,
    Css,
    Js,
    Lua,
    Yaml,
    IgnoreFile,
    Robots,
    Shell,
    Commentless,
}

impl Syntax {
    fn of(path: &str, src: &str) -> Option<Self> {
        let ends = |suffixes: &[&str]| suffixes.iter().any(|s| path.ends_with(s));
        let name = Path::new(path).file_name().and_then(|n| n.to_str()).unwrap_or("");
        if ends(&[".rs"]) {
            Some(Self::Rust)
        } else if ends(&[".toml"]) {
            Some(Self::Toml)
        } else if ends(&[".md", ".html", ".svg", ".xml"])
            || MARKDOWN_TEXT_FILE_NAMES.contains(&name)
        {
            Some(Self::Markup)
        } else if ends(&[".css"]) {
            Some(Self::Css)
        } else if ends(&[".js"]) {
            Some(Self::Js)
        } else if ends(&[".lua"]) {
            Some(Self::Lua)
        } else if ends(&[".yml", ".yaml"]) {
            Some(Self::Yaml)
        } else if IGNORE_FILE_NAMES.contains(&name) {
            Some(Self::IgnoreFile)
        } else if name == ROBOTS_FILE_NAME {
            Some(Self::Robots)
        } else if is_shell(path, src) {
            Some(Self::Shell)
        } else if ends(&COMMENTLESS_SUFFIXES) {
            Some(Self::Commentless)
        } else {
            None
        }
    }

    fn comments(self, src: &[char]) -> Vec<Span> {
        match self {
            Self::Rust => rust_comments(src),
            Self::Toml => toml_comments(src),
            Self::Markup => delimited_spans(src, "<!--", "-->"),
            Self::Css => css_comments(src),
            Self::Js => js_comments(src),
            Self::Lua => lua_comments(src),
            Self::Yaml => yaml_comments(src),
            Self::IgnoreFile => ignore_file_comments(src),
            Self::Robots => robots_comments(src),
            Self::Shell => shell_comments(src),
            Self::Commentless => Vec::new(),
        }
    }
}

fn is_shell(path: &str, src: &str) -> bool {
    if path.ends_with(".sh") || path.ends_with(".bash") {
        return true;
    }
    let first = src.split('\n').next().unwrap_or("");
    first.starts_with("#!") && (first.contains("bash") || first.ends_with("/sh"))
}

fn starts_with(src: &[char], i: usize, pat: &str) -> bool {
    pat.chars().enumerate().all(|(k, p)| src.get(i + k) == Some(&p))
}

fn find(src: &[char], pat: &str, from: usize) -> Option<usize> {
    (from..src.len()).find(|&k| starts_with(src, k, pat))
}

fn line_end(src: &[char], i: usize) -> usize {
    find(src, "\n", i).unwrap_or(src.len())
}

fn skip_quoted(src: &[char], mut i: usize, quote: char) -> usize {
    while i < src.len() {
        if src[i] == '\\' {
            i += 2;
        } else if src[i] == quote {
            return i + 1;
        } else {
            i += 1;
        }
    }
    src.len()
}

fn rust_comments(src: &[char]) -> Vec<Span> {
    let n = src.len();
    let mut spans = Vec::new();
    let mut i = 0;
    while i < n {
        let c = src[i];
        let next = src.get(i + 1).copied();
        let prefix = if c == 'b' { 2 } else { 1 };
        if c == '/' && next == Some('/') {
            let j = line_end(src, i);
            spans.push((i, j));
            i = j;
        } else if c == '/' && next == Some('*') {
            let (mut depth, mut j) = (1, i + 2);
            while j < n && depth > 0 {
                if starts_with(src, j, "/*") {
                    depth += 1;
                    j += 2;
                } else if starts_with(src, j, "*/") {
                    depth -= 1;
                    j += 2;
                } else {
                    j += 1;
                }
            }
            spans.push((i, j));
            i = j;
        } else if (c == 'r' || c == 'b') && raw_string_start(src, i) {
            let mut j = i + prefix;
            let mut hashes = 0;
            while j < n && src[j] == '#' {
                hashes += 1;
                j += 1;
            }
            let close = format!("\"{}", "#".repeat(hashes));
            i = find(src, &close, j + 1).map_or(n, |k| k + close.len());
        } else if c == '"' || (c == 'b' && next == Some('"')) {
            i = skip_quoted(src, i + prefix, '"');
        } else if c == '\'' {
            if next == Some('\\') {
                i = find(src, "'", i + 3).map_or(i + 2, |k| k + 1);
            } else if src.get(i + 2) == Some(&'\'') {
                i += 3;
            } else {
                i += 1;
            }
        } else {
            i += 1;
        }
    }
    spans
}

fn raw_string_start(src: &[char], i: usize) -> bool {
    if i > 0 && (src[i - 1].is_alphanumeric() || src[i - 1] == '_') {
        return false;
    }
    if src[i] == 'b' && src.get(i + 1) != Some(&'r') {
        return false;
    }
    let mut j = i + if src[i] == 'b' { 2 } else { 1 };
    while j < src.len() && src[j] == '#' {
        j += 1;
    }
    src.get(j) == Some(&'"')
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ShellState {
    Code,
    Single,
    Double,
    Group,
}

fn shell_comments(src: &[char]) -> Vec<Span> {
    let n = src.len();
    let mut spans = Vec::new();
    let mut i = 0;
    if starts_with(src, 0, "#!") {
        match find(src, "\n", 0) {
            Some(k) => i = k + 1,
            None => return spans,
        }
    }
    let mut stack = vec![ShellState::Code];
    let mut heredocs: Vec<(String, bool)> = Vec::new();
    while i < n {
        let c = src[i];
        let top = stack.last().copied().unwrap_or(ShellState::Code);
        match top {
            ShellState::Single => {
                if c == '\'' {
                    stack.pop();
                }
                i += 1;
            }
            ShellState::Double => {
                if c == '\\' {
                    i += 2;
                } else if c == '"' {
                    stack.pop();
                    i += 1;
                } else if starts_with(src, i, "$(") {
                    stack.push(ShellState::Group);
                    i += 2;
                } else {
                    i += 1;
                }
            }
            ShellState::Code | ShellState::Group => {
                if c == '\\' {
                    i += 2;
                } else if c == '\'' {
                    stack.push(ShellState::Single);
                    i += 1;
                } else if c == '"' {
                    stack.push(ShellState::Double);
                    i += 1;
                } else if c == '(' {
                    stack.push(ShellState::Group);
                    i += 1;
                } else if c == ')' {
                    if top == ShellState::Group {
                        stack.pop();
                    }
                    i += 1;
                } else if c == '#' && (i == 0 || SHELL_WORD_BOUNDARY.contains(src[i - 1])) {
                    let j = line_end(src, i);
                    spans.push((i, j));
                    i = j;
                } else if starts_with(src, i, "<<") && !starts_with(src, i, "<<<") {
                    let (k, delimiter) = heredoc_delimiter(src, i + 2);
                    i = k;
                    heredocs.extend(delimiter);
                } else if c == '\n' && !heredocs.is_empty() {
                    i = skip_heredoc_bodies(src, i + 1, &heredocs);
                    heredocs.clear();
                } else {
                    i += 1;
                }
            }
        }
    }
    spans
}

fn heredoc_delimiter(src: &[char], mut i: usize) -> (usize, Option<(String, bool)>) {
    let strip_tabs = starts_with(src, i, "-");
    if strip_tabs {
        i += 1;
    }
    while i < src.len() && (src[i] == ' ' || src[i] == '\t') {
        i += 1;
    }
    let quote = src.get(i).copied().filter(|q| *q == '\'' || *q == '"');
    if quote.is_some() {
        i += 1;
    }
    let start = i;
    while i < src.len() && (src[i].is_alphanumeric() || src[i] == '_') {
        i += 1;
    }
    let word: String = src[start..i].iter().collect();
    if quote.is_some() && src.get(i).copied() == quote {
        i += 1;
    }
    let is_delimiter = word.chars().next().is_some_and(|w| w.is_alphabetic() || w == '_');
    (i, is_delimiter.then_some((word, strip_tabs)))
}

fn skip_heredoc_bodies(src: &[char], mut i: usize, heredocs: &[(String, bool)]) -> usize {
    for (word, strip_tabs) in heredocs {
        while i < src.len() {
            let j = line_end(src, i);
            let mut line = &src[i..j];
            while *strip_tabs && line.first() == Some(&'\t') {
                line = &line[1..];
            }
            i = j + 1;
            if line.iter().copied().eq(word.chars()) {
                break;
            }
        }
    }
    i
}

fn toml_comments(src: &[char]) -> Vec<Span> {
    let n = src.len();
    let mut spans = Vec::new();
    let mut i = 0;
    while i < n {
        if starts_with(src, i, "\"\"\"") {
            let mut k = i + 3;
            while k < n && !starts_with(src, k, "\"\"\"") {
                k += if src[k] == '\\' { 2 } else { 1 };
            }
            i = k + 3;
        } else if starts_with(src, i, "'''") {
            i = find(src, "'''", i + 3).map_or(n, |k| k + 3);
        } else if src[i] == '"' {
            i = skip_quoted(src, i + 1, '"');
        } else if src[i] == '\'' {
            i = find(src, "'", i + 1).map_or(n, |k| k + 1);
        } else if src[i] == '#' {
            let j = line_end(src, i);
            spans.push((i, j));
            i = j;
        } else {
            i += 1;
        }
    }
    spans
}

fn yaml_comments(src: &[char]) -> Vec<Span> {
    let n = src.len();
    let mut spans = Vec::new();
    let mut i = 0;
    while i < n {
        let c = src[i];
        let at_scalar_start = i == 0 || YAML_SCALAR_START.contains(src[i - 1]);
        if c == '"' && at_scalar_start {
            i = skip_quoted(src, i + 1, '"');
        } else if c == '\'' && at_scalar_start {
            i = skip_single_quoted_yaml(src, i + 1);
        } else if c == '#' && at_scalar_start {
            let j = line_end(src, i);
            spans.push((i, j));
            i = j;
        } else {
            i += 1;
        }
    }
    spans
}

fn skip_single_quoted_yaml(src: &[char], mut i: usize) -> usize {
    while let Some(k) = find(src, "'", i) {
        if src.get(k + 1) != Some(&'\'') {
            return k + 1;
        }
        i = k + 2;
    }
    src.len()
}

fn ignore_file_comments(src: &[char]) -> Vec<Span> {
    let mut spans = Vec::new();
    let mut offset = 0;
    for line in src.split_inclusive(|c| *c == '\n') {
        if line.first() == Some(&'#') {
            let newline = usize::from(line.last() == Some(&'\n'));
            spans.push((offset, offset + line.len() - newline));
        }
        offset += line.len();
    }
    spans
}

fn robots_comments(src: &[char]) -> Vec<Span> {
    let mut spans = Vec::new();
    let mut at = find(src, "#", 0);
    while let Some(i) = at {
        let end = line_end(src, i);
        spans.push((i, end));
        at = find(src, "#", end);
    }
    spans
}

fn delimited_spans(src: &[char], opener: &str, closer: &str) -> Vec<Span> {
    let mut spans = Vec::new();
    let mut at = find(src, opener, 0);
    while let Some(i) = at {
        let end = find(src, closer, i + opener.len()).map_or(src.len(), |k| k + closer.len());
        spans.push((i, end));
        at = find(src, opener, end);
    }
    spans
}

fn css_comments(src: &[char]) -> Vec<Span> {
    let n = src.len();
    let mut spans = Vec::new();
    let mut i = 0;
    while i < n {
        let c = src[i];
        if c == '"' || c == '\'' {
            i = skip_quoted(src, i + 1, c);
        } else if starts_with(src, i, "/*") {
            let end = find(src, "*/", i + 2).map_or(n, |k| k + 2);
            spans.push((i, end));
            i = end;
        } else {
            i += 1;
        }
    }
    spans
}

fn js_comments(src: &[char]) -> Vec<Span> {
    let n = src.len();
    let mut spans = Vec::new();
    let mut i = 0;
    while i < n {
        let c = src[i];
        if c == '"' || c == '\'' || c == '`' {
            i = skip_quoted(src, i + 1, c);
        } else if starts_with(src, i, "//") {
            let end = line_end(src, i);
            spans.push((i, end));
            i = end;
        } else if starts_with(src, i, "/*") {
            let end = find(src, "*/", i + 2).map_or(n, |k| k + 2);
            spans.push((i, end));
            i = end;
        } else {
            i += 1;
        }
    }
    spans
}

fn lua_long_bracket(src: &[char], i: usize) -> Option<String> {
    if src.get(i) != Some(&'[') {
        return None;
    }
    let mut j = i + 1;
    while src.get(j) == Some(&'=') {
        j += 1;
    }
    (src.get(j) == Some(&'[')).then(|| format!("]{}]", "=".repeat(j - i - 1)))
}

fn lua_comments(src: &[char]) -> Vec<Span> {
    let n = src.len();
    let mut spans = Vec::new();
    let mut i = 0;
    while i < n {
        let c = src[i];
        if c == '"' || c == '\'' {
            i = skip_quoted(src, i + 1, c);
        } else if starts_with(src, i, "--") {
            let end = match lua_long_bracket(src, i + 2) {
                Some(close) => find(src, &close, i + 4).map_or(n, |k| k + close.len()),
                None => line_end(src, i),
            };
            spans.push((i, end));
            i = end;
        } else if let Some(close) = lua_long_bracket(src, i) {
            i = find(src, &close, i + 2).map_or(n, |k| k + close.len());
        } else {
            i += 1;
        }
    }
    spans
}

fn in_scope(path: &str) -> bool {
    !EXEMPT_FILES.contains(&path) && !EXEMPT_PREFIXES.iter().any(|p| path.starts_with(p))
}

fn repo_files(root: &Path) -> Vec<String> {
    let out = Command::new("git")
        .args(["ls-files", "--cached", "--others", "--exclude-standard"])
        .current_dir(root)
        .output()
        .expect("git runs");
    assert!(out.status.success(), "git ls-files failed: {}", String::from_utf8_lossy(&out.stderr));
    let listing = String::from_utf8(out.stdout).expect("git lists UTF-8 paths");
    let mut files: Vec<String> =
        listing.lines().filter(|p| root.join(p).is_file()).map(String::from).collect();
    files.sort();
    files
}

fn png_text_chunks(bytes: &[u8]) -> PngScan {
    let mut rest = bytes.strip_prefix(PNG_SIGNATURE.as_slice()).ok_or("not a PNG")?;
    let mut found = Vec::new();
    while !rest.is_empty() {
        let frame = rest.get(..8).ok_or("a chunk header is cut short")?;
        let length = u32::from_be_bytes([frame[0], frame[1], frame[2], frame[3]]) as usize;
        let kind = &frame[4..8];
        if PNG_TEXT_CHUNKS.iter().any(|text| text.as_slice() == kind) {
            found.push(String::from_utf8_lossy(kind).into_owned());
        }
        rest = rest.get(PNG_CHUNK_FRAME_BYTES + length..).ok_or("a chunk runs past the end")?;
    }
    Ok(found)
}

fn png_problems(path: &str, bytes: &[u8]) -> Vec<String> {
    match png_text_chunks(bytes) {
        Ok(chunks) => {
            chunks.into_iter().map(|kind| format!("{path}: a {kind} text chunk")).collect()
        }
        Err(why) => vec![format!("{path}: {why}")],
    }
}

fn problems(root: &Path) -> Vec<String> {
    let mut problems = Vec::new();
    for path in repo_files(root).into_iter().filter(|p| in_scope(p)) {
        if path.ends_with(PNG_SUFFIX) {
            let bytes = std::fs::read(root.join(&path)).unwrap_or_default();
            problems.extend(png_problems(&path, &bytes));
            continue;
        }
        let Ok(text) = std::fs::read_to_string(root.join(&path)) else {
            problems.push(format!("{path}: not UTF-8 text"));
            continue;
        };
        let Some(syntax) = Syntax::of(&path, &text) else {
            problems.push(format!("{path}: no comment scanner for this file type"));
            continue;
        };
        let src: Vec<char> = text.chars().collect();
        for (start, end) in syntax.comments(&src) {
            let line = src[..start].iter().filter(|c| **c == '\n').count() + 1;
            let first: String = src[start..end].iter().take_while(|c| **c != '\n').collect();
            let shown: String = first.trim().chars().take(SHOWN_COMMENT_CHARS).collect();
            problems.push(format!("{path}:{line}: {shown}"));
        }
    }
    problems
}

#[test]
fn no_file_in_the_repository_has_a_comment_or_lacks_a_comment_scanner() {
    let problems = problems(Path::new(env!("CARGO_MANIFEST_DIR")));
    assert!(problems.is_empty(), "{} problem(s):\n{}", problems.len(), problems.join("\n"));
}

type PngScan = Result<Vec<String>, &'static str>;

fn png_with(chunks: &[&[u8; 4]]) -> Vec<u8> {
    let mut bytes = PNG_SIGNATURE.to_vec();
    for kind in chunks {
        bytes.extend_from_slice(&[0, 0, 0, 1]);
        bytes.extend_from_slice(kind.as_slice());
        bytes.extend_from_slice(&[b'x', 0, 0, 0, 0]);
    }
    bytes
}

#[test]
fn a_png_carries_a_comment_only_in_a_text_chunk_and_must_parse_to_its_end() {
    let mut cut = png_with(&[b"IHDR"]);
    cut.truncate(cut.len() - 2);
    let cases: [(&str, Vec<u8>, PngScan); 6] = [
        ("image chunks only", png_with(&[b"IHDR", b"PLTE", b"IDAT", b"IEND"]), Ok(vec![])),
        ("tEXt", png_with(&[b"IHDR", b"tEXt", b"IEND"]), Ok(vec!["tEXt".into()])),
        ("zTXt and iTXt", png_with(&[b"zTXt", b"iTXt"]), Ok(vec!["zTXt".into(), "iTXt".into()])),
        ("no signature", b"GIF89a".to_vec(), Err("not a PNG")),
        ("cut chunk", cut, Err("a chunk runs past the end")),
        (
            "cut header",
            [PNG_SIGNATURE.as_slice(), &[0, 0]].concat(),
            Err("a chunk header is cut short"),
        ),
    ];
    for (case, bytes, expected) in cases {
        assert_eq!(png_text_chunks(&bytes), expected, "{case}");
    }
}

fn assert_cases(syntax: Syntax, cases: &[(&str, &str, &[&str])]) {
    for (name, text, expected) in cases {
        let src: Vec<char> = text.chars().collect();
        let found: Vec<String> =
            syntax.comments(&src).into_iter().map(|(a, b)| src[a..b].iter().collect()).collect();
        assert_eq!(found, *expected, "{name}");
    }
}

#[test]
fn the_rust_scanner_finds_every_comment_and_skips_every_literal() {
    assert_cases(
        Syntax::Rust,
        &[
            ("line comment is found", "let a = 1;\n// why\n", &["// why"]),
            ("trailing comment is found", "f(); // why\n", &["// why"]),
            ("doc comment is found", "/// why\nfn f() {}\n", &["/// why"]),
            ("nested block comment is one span", "a /* x /* y */ z */ b", &["/* x /* y */ z */"]),
            ("slashes inside a string are code", "let u = \"http://x\";\n", &[]),
            ("slashes inside a raw string are code", "let u = r#\"a \"// b\" c\"#;\n", &[]),
            ("slashes inside a byte string are code", "let u = b\"//\";\nlet v = br\"//\";\n", &[]),
            ("quote char does not open a string", "let q = '\"'; // why\n", &["// why"]),
            ("lifetime does not open a char", "fn f<'a>(x: &'a str) {} // why\n", &["// why"]),
            ("escaped quote stays inside the string", "let s = \"a\\\"// b\";\n", &[]),
            (
                "raw identifier does not open a raw string",
                "let r#type = 1; // why\nlet s = \"x\";\n",
                &["// why"],
            ),
            (
                "escaped quote char closes on its own quote",
                "let q = b'\\''; let s = \"//\"; // why\n",
                &["// why"],
            ),
        ],
    );
}

#[test]
fn the_shell_scanner_finds_comments_outside_quotes_words_and_heredocs() {
    assert_cases(
        Syntax::Shell,
        &[
            ("comment is found", "x=1\n# why\n", &["# why"]),
            ("trailing comment is found", "echo hi # why\n", &["# why"]),
            ("shebang is not a comment", "#!/usr/bin/env bash\nx=1\n", &[]),
            ("hash inside quotes is code", "echo \"# a\" '# b'\n", &[]),
            ("parameter counts are code", "echo $# ${#a[@]} \"${#b}\"\n", &[]),
            ("hash inside a word is code", "echo a#b\n", &[]),
            ("heredoc body is data", "cat <<'EOF'\n# not\nEOF\n# why\n", &["# why"]),
            ("arithmetic shift is not a heredoc", "echo $((1 << 2))\n# why\n", &["# why"]),
            ("command substitution inside quotes keeps its quotes", "x=\"$(echo \"#\")\"\n", &[]),
        ],
    );
}

#[test]
fn the_toml_scanner_finds_comments_outside_strings() {
    assert_cases(
        Syntax::Toml,
        &[
            ("comment is found", "a = 1 # why\n# whole\n", &["# why", "# whole"]),
            (
                "hash inside strings is code",
                "a = \"# x\"\nb = '# y'\nc = \"\"\"\n# z\n\"\"\"\n",
                &[],
            ),
        ],
    );
}

#[test]
fn the_yaml_scanner_finds_comments_outside_quoted_scalars_and_words() {
    assert_cases(
        Syntax::Yaml,
        &[
            ("whole line comment is found", "a: 1\n# why\n  # how\n", &["# why", "# how"]),
            ("trailing comment is found", "tags: ['v*'] # why\n", &["# why"]),
            ("hash inside quoted scalars is code", "a: '# x'\nb: \"# y\"\n", &[]),
            ("hash inside a word is code", "a: b#c\nu: https://x.example/#top\n", &[]),
            ("doubled single quote stays inside the scalar", "a: 'it''s # x'\n", &[]),
            ("escaped double quote stays inside the scalar", "a: \"\\\" # x\"\n", &[]),
            ("apostrophe inside a word opens no scalar", "a: it's # why\n", &["# why"]),
            ("comment inside a block scalar is found", "run: |\n  echo hi # why\n", &["# why"]),
            ("expressions are code", "t: ${{ secrets.GITHUB_TOKEN }}\n", &[]),
        ],
    );
}

#[test]
fn the_ignore_file_scanner_finds_only_whole_line_comments() {
    assert_cases(Syntax::IgnoreFile, &[("comment is found", "# why\ntarget/\nfoo#\n", &["# why"])]);
}

#[test]
fn the_robots_scanner_finds_comments_anywhere_on_a_line() {
    assert_cases(
        Syntax::Robots,
        &[
            ("whole line comment is found", "# why\nUser-agent: *\n", &["# why"]),
            ("trailing comment is found", "Allow: / # why\nDisallow:\n", &["# why"]),
            ("rules without a hash have no comment", "User-agent: *\nAllow: /\n", &[]),
        ],
    );
}

#[test]
fn the_markup_scanner_finds_html_comments() {
    assert_cases(
        Syntax::Markup,
        &[("html comment is found", "text <!-- why --> more\n", &["<!-- why -->"])],
    );
}

#[test]
fn the_css_scanner_finds_block_comments_outside_strings() {
    assert_cases(
        Syntax::Css,
        &[
            ("block comment is found", "a { color: red; } /* why */\n", &["/* why */"]),
            (
                "comment markers inside strings are code",
                "a::before { content: \"/* x */\"; } b { content: '/*'; }\n",
                &[],
            ),
            (
                "url with double slashes is code",
                "a { background: url(https://x.example/a.png); }\n",
                &[],
            ),
        ],
    );
}

#[test]
fn the_js_scanner_finds_line_and_block_comments_outside_strings() {
    assert_cases(
        Syntax::Js,
        &[
            (
                "line and block comments are found",
                "let a = 1; // why\n/* how */ f();\n",
                &["// why", "/* how */"],
            ),
            ("comment markers inside strings are code", "a = \"//x\" + '/*' + `//${b}`;\n", &[]),
        ],
    );
}

#[test]
fn the_lua_scanner_finds_line_and_block_comments_outside_strings() {
    assert_cases(
        Syntax::Lua,
        &[
            ("line comment is found", "local a = 1 -- why\nb()\n", &["-- why"]),
            ("block comment is one span", "a() --[[ why\nhow ]] b()\n", &["--[[ why\nhow ]]"]),
            (
                "leveled block comment ends at its level",
                "--[==[ a ]] b ]==] c()\n",
                &["--[==[ a ]] b ]==]"],
            ),
            (
                "dashes inside strings are code",
                "a = \"--x\" .. '--y' .. [[--z]] .. [=[ -- ]] ]=]\n",
                &[],
            ),
            ("escaped quote stays inside the string", "a = \"\\\"--\" -- why\n", &["-- why"]),
            ("subtraction of a negative is code", "a = b - -c\n", &[]),
        ],
    );
}

#[test]
fn each_file_type_routes_to_its_scanner_and_a_python_or_plain_text_file_to_none() {
    let cases: &[(&str, &str, Option<Syntax>)] = &[
        ("src/main.rs", "", Some(Syntax::Rust)),
        ("Cargo.toml", "", Some(Syntax::Toml)),
        ("docs/a.md", "", Some(Syntax::Markup)),
        ("site/a.html", "", Some(Syntax::Markup)),
        ("site/a.svg", "", Some(Syntax::Markup)),
        ("site/sitemap.xml", "", Some(Syntax::Markup)),
        ("site/llms.txt", "", Some(Syntax::Markup)),
        ("site/robots.txt", "", Some(Syntax::Robots)),
        ("site/notes.txt", "", None),
        ("theme/a.css", "", Some(Syntax::Css)),
        ("theme/a.js", "", Some(Syntax::Js)),
        ("skills/remex/rex/panel.lua", "", Some(Syntax::Lua)),
        (".github/workflows/release.yml", "", Some(Syntax::Yaml)),
        ("a.yaml", "", Some(Syntax::Yaml)),
        (".gitignore", "", Some(Syntax::IgnoreFile)),
        ("sub/.dockerignore", "", Some(Syntax::IgnoreFile)),
        ("scripts/gates.sh", "", Some(Syntax::Shell)),
        ("scripts/run", "#!/usr/bin/env bash\n", Some(Syntax::Shell)),
        ("scripts/run", "#!/bin/sh\n", Some(Syntax::Shell)),
        ("a.json", "", Some(Syntax::Commentless)),
        ("scripts/no_comments.py", "#!/usr/bin/env python3\n", None),
        ("LICENSE", "", None),
    ];
    for (path, src, expected) in cases {
        assert_eq!(Syntax::of(path, src), *expected, "{path}");
    }
}

#[test]
fn fixtures_and_the_lockfile_are_exempt_and_everything_else_is_checked() {
    let cases = [
        ("tests/fixtures/fake_responses_server.py", false),
        ("Cargo.lock", false),
        ("src/Cargo.lock", true),
        ("tests/no_comments.rs", true),
        (".github/workflows/release.yml", true),
    ];
    for (path, expected) in cases {
        assert_eq!(in_scope(path), expected, "{path}");
    }
}
