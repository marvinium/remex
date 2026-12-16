use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;

const ROOT: &str = env!("CARGO_MANIFEST_DIR");
const LANDING_PAGES: [&str; 1] = ["site/index.html"];
const SHARED_PARTS: [(&str, &str); 3] =
    [("@HEAD@", "site/head.html"), ("@NAV@", "site/nav.html"), ("@FOOTER@", "site/footer.html")];
const SHARED_MARKUP: [&str; 5] = [
    "<nav class=\"site-nav\"",
    "<footer",
    "class=\"skip-link\"",
    "rel=\"icon\"",
    "name=\"color-scheme\"",
];
const SKILL: &str = "skills/remex/SKILL.md";
const REFERENCES_DIR: &str = "skills/remex/references";
const REFERENCE_ORDER: [&str; 5] =
    ["setup", "configuration", "contract", "security", "troubleshooting"];
const REFERENCES_ON_GITHUB: &str =
    "https://github.com/marvinium/remex/blob/main/skills/remex/references/";

fn read(path: &str) -> String {
    fs::read_to_string(Path::new(ROOT).join(path)).unwrap_or_else(|e| panic!("{path}: {e}"))
}

fn run_site_sh(root: &Path, out: &Path) -> Output {
    Command::new("/bin/bash")
        .arg(root.join("scripts/site.sh"))
        .arg(out)
        .output()
        .expect("bash runs scripts/site.sh")
}

fn built_site() -> &'static Path {
    static BUILT: OnceLock<PathBuf> = OnceLock::new();
    BUILT.get_or_init(|| {
        let out = Path::new(env!("CARGO_TARGET_TMPDIR")).join("site");
        let ran = run_site_sh(Path::new(ROOT), &out);
        assert!(
            ran.status.success(),
            "scripts/site.sh failed: {}",
            String::from_utf8_lossy(&ran.stderr)
        );
        out
    })
}

fn files_under(dir: &Path, prefix: &str, out: &mut Vec<String>) {
    for entry in fs::read_dir(dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display())) {
        let entry = entry.expect("a directory entry");
        let name = format!("{prefix}{}", entry.file_name().to_string_lossy());
        if entry.path().is_dir() {
            files_under(&entry.path(), &format!("{name}/"), out);
        } else {
            out.push(name);
        }
    }
}

fn produced_files() -> Vec<String> {
    let mut files = Vec::new();
    files_under(built_site(), "", &mut files);
    files
}

fn built(path: &str) -> String {
    fs::read_to_string(built_site().join(path)).unwrap_or_else(|e| panic!("built {path}: {e}"))
}

fn reference_sources() -> Vec<String> {
    let mut names = Vec::new();
    files_under(&Path::new(ROOT).join(REFERENCES_DIR), "", &mut names);
    names.sort();
    names
}

#[test]
fn each_landing_page_takes_its_shared_markup_only_from_the_shared_parts() {
    for page in LANDING_PAGES {
        let src = read(page);
        for (placeholder, part) in SHARED_PARTS {
            assert_eq!(
                src.matches(placeholder).count(),
                1,
                "{page} must hold {placeholder} once, filled from {part}"
            );
        }
        for markup in SHARED_MARKUP {
            assert!(
                !src.contains(markup),
                "{page} writes its own {markup}; it belongs in a shared part"
            );
        }
    }
    assert!(read("site/nav.html").contains("<nav class=\"site-nav\""));
    assert!(read("site/footer.html").contains("<footer class=\"site-footer\""));
    let site_sh = read("scripts/site.sh");
    for page in LANDING_PAGES {
        assert!(site_sh.contains(&format!("fill {page} ")), "scripts/site.sh must fill {page}");
    }
}

const SITE_URL_PLACEHOLDER: &str = "@SITE_URL@";
const REPOSITORY_URL: &str = "https://github.com/marvinium/remex";
const SITE_URL_SOURCES: [&str; 4] =
    ["site/robots.txt", "site/sitemap.xml", "site/llms.txt", "site/index.html"];

fn site_url() -> String {
    let site_sh = read("scripts/site.sh");
    let values: Vec<&str> =
        site_sh.lines().filter_map(|line| line.strip_prefix("site_url=")).collect();
    assert_eq!(values.len(), 1, "scripts/site.sh must set site_url exactly once");
    assert!(values[0].starts_with("https://"), "site_url must be an https URL");
    values[0].to_string()
}

fn site_path(url: &str) -> Option<String> {
    let path = url.strip_prefix(SITE_URL_PLACEHOLDER)?.strip_prefix('/')?;
    Some(if path.is_empty() || path.ends_with('/') {
        format!("{path}index.html")
    } else {
        path.into()
    })
}

fn markdown_link_targets(src: &str) -> Vec<&str> {
    src.split("](").skip(1).filter_map(|rest| rest.split(')').next()).collect()
}

fn attribute_values<'a>(src: &'a str, attribute: &str) -> Vec<&'a str> {
    src.split(&format!("{attribute}=\""))
        .skip(1)
        .filter_map(|rest| rest.split('"').next())
        .collect()
}

fn assert_produced(path: &str, source: &str) {
    assert!(
        produced_files().iter().any(|f| f == path),
        "{source} points at {path}, which scripts/site.sh does not produce"
    );
}

#[test]
fn every_absolute_site_url_comes_from_the_one_site_url_constant() {
    let url = site_url();
    for source in SITE_URL_SOURCES {
        let src = read(source);
        assert!(src.contains(SITE_URL_PLACEHOLDER), "{source} must use {SITE_URL_PLACEHOLDER}");
        assert!(!src.contains(&url), "{source} hardcodes {url}; use {SITE_URL_PLACEHOLDER}");
    }
    assert!(read("scripts/site.sh").contains("\"$site_url\""), "fill must substitute site_url");
}

#[test]
fn robots_txt_allows_every_crawler_blocks_only_bytespider_and_names_the_sitemap() {
    let robots = read("site/robots.txt");
    let groups: Vec<&str> = robots.trim_end().split("\n\n").collect();
    assert_eq!(
        groups,
        [
            "User-agent: *\nAllow: /",
            "User-agent: Bytespider\nDisallow: /",
            "Sitemap: @SITE_URL@/sitemap.xml",
        ]
    );
    assert_produced("sitemap.xml", "site/robots.txt");
}

#[test]
fn every_page_in_the_sitemap_is_a_page_site_sh_builds() {
    let sitemap = read("site/sitemap.xml");
    let locs: Vec<&str> =
        sitemap.split("<loc>").skip(1).filter_map(|rest| rest.split("</loc>").next()).collect();
    assert!(!locs.is_empty(), "site/sitemap.xml lists no page");
    for loc in locs {
        let path = site_path(loc).unwrap_or_else(|| panic!("{loc} must start with the site URL"));
        assert!(path.ends_with(".html"), "{loc} is not a page");
        assert_produced(&path, "site/sitemap.xml");
    }
}

#[test]
fn llms_txt_links_only_to_files_site_sh_produces_or_to_the_repository() {
    let llms = read("site/llms.txt");
    let targets = markdown_link_targets(&llms);
    assert!(targets.contains(&REPOSITORY_URL), "site/llms.txt must link the repository");
    for target in targets.into_iter().filter(|t| *t != REPOSITORY_URL) {
        let path = site_path(target)
            .unwrap_or_else(|| panic!("site/llms.txt links {target}, outside the site"));
        assert_produced(&path, "site/llms.txt");
    }
}

#[test]
fn llms_txt_links_the_skill_every_reference_and_the_full_text() {
    let llms = read("site/llms.txt");
    let targets: Vec<String> =
        markdown_link_targets(&llms).into_iter().filter_map(site_path).collect();
    let mut expected = vec!["skill.md".to_string(), "llms-full.txt".to_string()];
    expected.extend(reference_sources().into_iter().map(|name| format!("references/{name}")));
    for path in expected {
        assert!(targets.contains(&path), "site/llms.txt must link {path}");
    }
}

#[test]
fn the_build_serves_the_skill_at_skill_md_and_each_reference_under_references() {
    assert_eq!(built("skill.md"), read(SKILL), "skill.md must be {SKILL} as it is");
    let sources = reference_sources();
    assert!(!sources.is_empty(), "{REFERENCES_DIR} holds no reference");
    for name in &sources {
        assert_eq!(
            built(&format!("references/{name}")),
            read(&format!("{REFERENCES_DIR}/{name}")),
            "references/{name} must be {REFERENCES_DIR}/{name} as it is"
        );
    }
    let mut served: Vec<String> = produced_files()
        .into_iter()
        .filter_map(|f| f.strip_prefix("references/").map(String::from))
        .collect();
    served.sort();
    assert_eq!(served, sources, "references/ must serve exactly {REFERENCES_DIR}");
}

fn without_frontmatter(markdown: &str) -> &str {
    markdown
        .strip_prefix("---\n")
        .and_then(|rest| rest.split_once("\n---\n"))
        .map_or(markdown, |(_, body)| body)
}

#[test]
fn frontmatter_is_cut_only_when_the_file_opens_with_it() {
    let cases = [
        ("---\nname: x\n---\n# Body\n", "# Body\n"),
        ("# Body\n---\nnot: frontmatter\n---\n", "# Body\n---\nnot: frontmatter\n---\n"),
        ("# Body\n", "# Body\n"),
    ];
    for (markdown, body) in cases {
        assert_eq!(without_frontmatter(markdown), body, "{markdown:?}");
    }
}

#[test]
fn llms_full_txt_is_generated_from_its_sources_and_never_kept_by_hand() {
    assert!(!Path::new(ROOT).join("site/llms-full.txt").exists());
    assert_produced("llms-full.txt", "site/llms.txt");
}

#[test]
fn llms_full_txt_holds_the_summary_then_the_skill_then_each_reference_in_a_fixed_order() {
    let full = built("llms-full.txt");
    let llms = built("llms.txt");
    let summary = &llms[..llms.find("\n## ").expect("llms.txt has a Links section") + 1];
    let skill = read(SKILL);
    let skill_body = without_frontmatter(&skill);
    assert!(full.starts_with(summary), "llms-full.txt must open with the llms.txt summary");
    assert!(!full.contains("\nname: remex\n"), "llms-full.txt must drop the skill's frontmatter");
    let mut parts = vec![(SKILL.to_string(), skill_body.to_string())];
    let sources = reference_sources();
    for name in REFERENCE_ORDER {
        let file = format!("{name}.md");
        assert!(sources.contains(&file), "{REFERENCES_DIR}/{file} is missing");
        parts.push((file.clone(), read(&format!("{REFERENCES_DIR}/{file}"))));
    }
    for name in &sources {
        assert!(
            REFERENCE_ORDER.iter().any(|ordered| format!("{ordered}.md") == *name),
            "{REFERENCES_DIR}/{name} has no place in the llms-full.txt order"
        );
    }
    let mut from = summary.len();
    for (name, text) in parts {
        let at = full[from..]
            .find(&text)
            .unwrap_or_else(|| panic!("llms-full.txt must hold {name} after what precedes it"));
        from += at + text.len();
    }
}

fn copy_tree(from: &Path, to: &Path) {
    let mut files = Vec::new();
    files_under(from, "", &mut files);
    for file in files {
        let dst = to.join(&file);
        fs::create_dir_all(dst.parent().expect("a parent")).expect("a directory");
        fs::copy(from.join(&file), dst).expect("a copy");
    }
}

type TreeChange = fn(&Path);

fn remove_security_reference(references: &Path) {
    fs::remove_file(references.join("security.md")).expect("security.md removed");
}

fn add_extra_reference(references: &Path) {
    fs::write(references.join("extra.md"), "# Extra\n").expect("extra.md written");
}

fn remove_skill(references: &Path) {
    fs::remove_file(references.join("../SKILL.md")).expect("SKILL.md removed");
}

#[test]
fn the_build_stops_and_names_a_reference_that_is_missing_or_has_no_place_in_the_order() {
    let cases: [(&str, TreeChange, &str); 3] = [
        ("security removed", remove_security_reference, "security.md is missing"),
        ("extra added", add_extra_reference, "extra.md is not in"),
        ("skill removed", remove_skill, "SKILL.md is missing"),
    ];
    for (case, change, message) in cases {
        let tree = tempfile::tempdir().expect("a temporary directory");
        for dir in ["scripts", "site", "skills/remex"] {
            copy_tree(&Path::new(ROOT).join(dir), &tree.path().join(dir));
        }
        change(&tree.path().join(REFERENCES_DIR));
        let ran = run_site_sh(tree.path(), &tree.path().join("out"));
        let stderr = String::from_utf8_lossy(&ran.stderr);
        assert!(!ran.status.success(), "{case}: the build must fail");
        assert!(stderr.contains(message), "{case}: stderr must say {message:?}, got {stderr}");
        assert!(!tree.path().join("out").exists(), "{case}: the build must stop before writing");
    }
}

fn links_into_docs(target: &str) -> bool {
    let site_url = site_url();
    let mut path = target;
    for prefix in [site_url.as_str(), "https://github.com/marvinium/remex/blob/main"] {
        path = path.strip_prefix(prefix).unwrap_or(path);
    }
    while let Some(rest) = path.strip_prefix("../").or_else(|| path.strip_prefix("./")) {
        path = rest;
    }
    path.trim_start_matches('/').starts_with("docs/") || path.trim_start_matches('/') == "docs"
}

#[test]
fn a_link_into_docs_is_recognised_however_it_is_written() {
    let site_url = site_url();
    let cases = [
        ("docs/index.html".to_string(), true),
        ("../docs/index.html#mcp".to_string(), true),
        ("/docs/index.md".to_string(), true),
        (format!("{site_url}/docs/index.md"), true),
        ("https://github.com/marvinium/remex/blob/main/docs/index.md".to_string(), true),
        ("skill.md".to_string(), false),
        ("references/security.md".to_string(), false),
        ("https://platform.openai.com/docs/models".to_string(), false),
    ];
    for (target, expected) in cases {
        assert_eq!(links_into_docs(&target), expected, "{target}");
    }
}

#[test]
fn no_built_file_links_into_a_docs_directory() {
    for file in produced_files() {
        let Ok(text) = fs::read_to_string(built_site().join(&file)) else { continue };
        let mut targets = markdown_link_targets(&text);
        targets.extend(attribute_values(&text, "href"));
        targets.extend(attribute_values(&text, "src"));
        for target in targets {
            assert!(!links_into_docs(target), "{file} links {target}");
        }
    }
}

fn github_heading_anchor(heading: &str) -> String {
    heading
        .trim()
        .to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_'))
        .map(|c| if c == ' ' { '-' } else { c })
        .collect()
}

#[test]
fn a_heading_anchor_is_github_s_lowercase_hyphenated_slug() {
    let cases = [
        ("OpenShell sandbox", "openshell-sandbox"),
        ("AGENTS.md and skills", "agentsmd-and-skills"),
        ("MCP", "mcp"),
        ("Built-in tools", "built-in-tools"),
        ("Exit codes: `remex`", "exit-codes-remex"),
    ];
    for (heading, anchor) in cases {
        assert_eq!(github_heading_anchor(heading), anchor, "{heading}");
    }
}

#[test]
fn every_reference_link_on_a_landing_page_names_a_reference_file_and_a_heading_in_it() {
    for page in LANDING_PAGES {
        let src = read(page);
        let links: Vec<&str> = attribute_values(&src, "href")
            .into_iter()
            .filter_map(|href| href.strip_prefix(REFERENCES_ON_GITHUB))
            .collect();
        assert!(!links.is_empty(), "{page} links no reference");
        for link in links {
            let (file, anchor) = link.split_once('#').unwrap_or((link, ""));
            let reference = read(&format!("{REFERENCES_DIR}/{file}"));
            if anchor.is_empty() {
                continue;
            }
            let anchors: Vec<String> = reference
                .lines()
                .filter(|line| line.starts_with('#'))
                .map(|line| github_heading_anchor(line.trim_start_matches('#')))
                .collect();
            assert!(anchors.iter().any(|a| a == anchor), "{page}: {file} has no heading #{anchor}");
        }
    }
}

#[test]
fn markdown_alternate_links_point_at_markdown_files_site_sh_produces() {
    for page in LANDING_PAGES {
        let src = read(page);
        let href = src
            .split("<link rel=\"alternate\" type=\"text/markdown\" href=\"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .unwrap_or_else(|| panic!("{page} has no Markdown alternate link"));
        let path = site_path(href).unwrap_or_else(|| href.to_string());
        assert_eq!(path, "llms.txt", "{page}");
        assert_produced(&path, page);
    }
}

#[test]
fn github_pages_serves_the_built_site_at_the_host_of_the_site_url() {
    let site_sh = read("scripts/site.sh");
    assert!(
        site_sh.contains("printf '%s\\n' \"${site_url#https://}\" > \"$out/CNAME\""),
        "scripts/site.sh must write the site URL's host to CNAME"
    );
    assert_eq!(built("CNAME").trim_end(), site_url().trim_start_matches("https://"));
    assert_produced("CNAME", "GitHub Pages");
    assert_produced(".nojekyll", "GitHub Pages");
    let publish = read("scripts/publish-site.sh");
    assert!(publish.contains("bash scripts/site.sh"), "publishing must build the site first");
    assert!(
        publish.contains("git push -f \"$remote\" gh-pages"),
        "the site is served from gh-pages"
    );
}

const INSTALL_LINE: &str = "curl -fsSL @SITE_URL@/install.sh | sh";

#[test]
fn every_install_line_fetches_the_install_script_site_sh_publishes() {
    for source in ["site/index.html", "site/llms.txt"] {
        assert!(read(source).contains(INSTALL_LINE), "{source} must show `{INSTALL_LINE}`");
    }
    let published = INSTALL_LINE.replace(SITE_URL_PLACEHOLDER, &site_url());
    assert!(read("README.md").contains(&published), "README.md must show `{published}`");
    assert_produced("install.sh", "the install line");
}

const RASTER_SUFFIXES: [&str; 1] = [".png"];

fn is_cjk(c: char) -> bool {
    matches!(c, '\u{3000}'..='\u{303F}' | '\u{3400}'..='\u{9FFF}' | '\u{FF00}'..='\u{FFEF}')
}

#[test]
fn cjk_is_recognised_by_code_point_range() {
    let cases = [
        ('\u{4E2D}', true),
        ('\u{3002}', true),
        ('\u{FF0C}', true),
        ('\u{3400}', true),
        ('a', false),
        ('\u{E9}', false),
        ('\u{2014}', false),
    ];
    for (c, expected) in cases {
        assert_eq!(is_cjk(c), expected, "U+{:04X}", c as u32);
    }
}

#[test]
fn the_site_holds_no_chinese_text() {
    let mut files = Vec::new();
    files_under(&Path::new(ROOT).join("site"), "site/", &mut files);
    for file in files.iter().filter(|f| !RASTER_SUFFIXES.iter().any(|s| f.ends_with(s))) {
        let bytes = fs::read(Path::new(ROOT).join(file)).expect("readable");
        assert!(!String::from_utf8_lossy(&bytes).chars().any(is_cjk), "{file} holds Chinese text");
    }
}
