use std::path::{Path, PathBuf};

use remex::agent::redact::{output, RedactScope, SecretIndex};

const HEADER_END: &str = "%%% CORPUS %%%";
const SECTION: &str = "%%% ";
const EXPECT: &str = "#!expect ";
const DIRECTIVE: &str = "#!";

const PTY_SECTION: &str = "09-pty-residue (sidecar: redaction-corpus-pty.bin)";

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

struct Line {
    section: String,
    file_line: usize,
    text: String,
    expect: Option<String>,
}

struct Corpus {
    lines: Vec<Line>,
}

impl Corpus {
    fn load() -> Self {
        let dir = fixtures();
        let raw = std::fs::read_to_string(dir.join("redaction-corpus.txt"))
            .expect("the corpus fixture is checked in");
        let mut lines = Vec::new();
        let mut section = String::from("(before any section)");
        let mut pending: Option<String> = None;
        let mut in_body = false;

        for (i, text) in raw.lines().enumerate() {
            let file_line = i + 1;
            if !in_body {
                in_body = text == HEADER_END;
                continue;
            }
            if let Some(name) = text.strip_prefix(SECTION) {
                assert!(pending.is_none(), "a `#!expect` directive dangles at line {file_line}");
                section = name.to_string();
                continue;
            }
            if let Some(rest) = text.strip_prefix(EXPECT) {
                let shape = rest.split_whitespace().next().unwrap_or_default();
                assert!(!shape.is_empty(), "`#!expect` names no shape at line {file_line}");
                assert!(
                    pending.replace(shape.to_string()).is_none(),
                    "two `#!expect` directives in a row at line {file_line}"
                );
                continue;
            }
            if text.starts_with(DIRECTIVE) {
                continue;
            }
            lines.push(Line {
                section: section.clone(),
                file_line,
                text: text.to_string(),
                expect: pending.take(),
            });
        }
        assert!(in_body, "the corpus has no `{HEADER_END}` marker");
        assert!(pending.is_none(), "a `#!expect` directive dangles at the end of the corpus");

        let bytes = std::fs::read(dir.join("redaction-corpus-pty.bin"))
            .expect("the sidecar fixture is checked in");
        assert!(
            String::from_utf8(bytes.clone()).is_err(),
            "the sidecar stopped containing invalid UTF-8, so it stopped testing lossy decoding"
        );
        for text in String::from_utf8_lossy(&bytes).lines() {
            lines.push(Line {
                section: PTY_SECTION.to_string(),
                file_line: 0,
                text: text.to_string(),
                expect: None,
            });
        }
        Self { lines }
    }

    fn text(&self) -> String {
        self.lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>().join("\n")
    }

    fn sections(&self) -> Vec<&str> {
        let mut out: Vec<&str> = Vec::new();
        for line in &self.lines {
            if out.last() != Some(&line.section.as_str()) && !out.contains(&line.section.as_str()) {
                out.push(&line.section);
            }
        }
        out
    }
}

fn shape_pass(text: &str) -> String {
    output(text, RedactScope::ValuesAndShapes, &SecretIndex::default()).0
}

fn where_at(line: &Line) -> String {
    match line.file_line {
        0 => format!("[{}]", line.section),
        n => format!("[{}:{n}]", line.section),
    }
}

#[test]
fn the_shape_tier_fires_only_on_declared_credentials() {
    let corpus = Corpus::load();
    let before = corpus.text();
    let after = shape_pass(&before);

    let original: Vec<&str> = before.split('\n').collect();
    let redacted: Vec<&str> = after.split('\n').collect();
    assert_eq!(
        original.len(),
        redacted.len(),
        "the redactor changed the line count; no pattern may span or delete a line break"
    );

    let mut false_positives: Vec<String> = Vec::new();
    let mut silent_declarations: Vec<String> = Vec::new();
    let mut wrong_shape: Vec<String> = Vec::new();

    for (line, out) in corpus.lines.iter().zip(&redacted) {
        let changed = line.text != **out;
        match (&line.expect, changed) {
            (None, true) => false_positives.push(format!(
                "{} fired on undeclared content\n    in:  {}\n    out: {}",
                where_at(line),
                line.text,
                out
            )),
            (Some(shape), false) => silent_declarations.push(format!(
                "{} declares `{shape}` but nothing was redacted\n    {}",
                where_at(line),
                line.text
            )),
            (Some(shape), true) => {
                let marker = format!("[REDACTED:{shape}]");
                if !out.contains(&marker) {
                    wrong_shape.push(format!(
                        "{} declares `{shape}`, got\n    {}",
                        where_at(line),
                        out
                    ));
                }
            }
            (None, false) => {}
        }
    }

    assert!(
        false_positives.is_empty(),
        "§5: the shape tier removed text that is not a credential. A pattern that fires here is \
         removed, or replaced by a strictly-more-specific pattern that is independently \
         shape-justified — never excused with a lookaround or a carve-out.\n\n{}",
        false_positives.join("\n")
    );
    assert!(
        silent_declarations.is_empty(),
        "a declared credential span is no longer redacted, so the corpus stopped proving the \
         pattern still works:\n\n{}",
        silent_declarations.join("\n")
    );
    assert!(
        wrong_shape.is_empty(),
        "a declared span was redacted under a different shape than declared:\n\n{}",
        wrong_shape.join("\n")
    );
}

#[test]
fn the_corpus_still_covers_the_required_categories() {
    let corpus = Corpus::load();
    let sections = corpus.sections();
    for required in [
        "01-cargo-lock-checksums",
        "01b-wheel-record-checksums",
        "02-git-log-p",
        "03-minified-js",
        "04-repo-credential-fixtures",
        "05-pem-certificate",
        "06-docker-inspect",
        "06-kubectl-secret",
        "07-env-example",
        "08-cargo-test",
        "08-grep-token",
        "08-ls-la",
        "08-third-party-python",
        "08-third-party-rust",
        "10-fetched-page-text",
        "10-fetched-json",
        PTY_SECTION,
    ] {
        assert!(sections.contains(&required), "missing section `{required}`: {sections:?}");
    }
    assert!(
        corpus.lines.len() > 300,
        "the corpus shrank to {} lines; it is meant to be the boring majority, not a sample",
        corpus.lines.len()
    );
    assert!(
        corpus.lines.iter().any(|l| l.expect.is_some()),
        "a corpus with no declared credential spans proves the patterns are dead, not that they \
         are precise"
    );
}

#[test]
fn the_header_the_script_and_the_sections_name_the_same_set() {
    let dir = fixtures();
    let raw = std::fs::read_to_string(dir.join("redaction-corpus.txt")).expect("the fixture");
    let header: String =
        raw.lines().take_while(|l| *l != HEADER_END).collect::<Vec<_>>().join("\n");
    let script = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/regen-redaction-corpus.sh"),
    )
    .expect("the regeneration script is checked in");

    let corpus = Corpus::load();
    for section in corpus.sections() {
        let name = section.split_whitespace().next().unwrap_or(section);
        assert!(header.contains(name), "section `{name}` is not in the header's command list");
        assert!(
            script.contains(name),
            "section `{name}` is not produced by the regeneration script"
        );
    }
    for line in header.lines() {
        let Some(row) = line.strip_prefix("#   ") else { continue };
        let Some(name) = row.split_whitespace().next() else { continue };
        if !name.starts_with(|c: char| c.is_ascii_digit()) {
            continue;
        }
        assert!(
            corpus.sections().iter().any(|s| s.split_whitespace().next() == Some(name)),
            "the header lists `{name}` but the corpus has no such section"
        );
    }
}

#[test]
fn the_shape_tier_is_idempotent_over_already_redacted_output() {
    let corpus = Corpus::load();
    assert!(
        corpus.lines.iter().any(|l| l.text.contains("[REDACTED:env:")),
        "the corpus must contain output the Tier-1 pass already substituted — that is what \
         production produces"
    );

    let once = shape_pass(&corpus.text());
    let twice = shape_pass(&once);
    assert_eq!(once, twice, "a second shape pass changed the text");
    assert!(!once.contains("[REDACTED:[REDACTED:"), "double-marked");
    assert!(
        !once.contains("REDACTED:env:[REDACTED"),
        "a shape pattern chewed on a Tier-1 marker's variable name"
    );
}
