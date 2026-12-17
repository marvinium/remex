use std::fs;
use std::path::Path;
use std::process::Command;

const ROOT: &str = env!("CARGO_MANIFEST_DIR");
const WORKFLOW: &str = ".github/workflows/release.yml";
const PIN_MARKERS: [&str; 2] = ["RUSTUP_TOOLCHAIN:", "rustup toolchain install"];

fn semver_at_start(text: &str) -> Option<String> {
    let token: String =
        text.trim_start().chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
    let parts: Vec<&str> = token.split('.').collect();
    let well_formed = parts.len() == 3 && parts.iter().all(|part| !part.is_empty());
    well_formed.then_some(token)
}

fn pinned_versions(workflow: &str) -> Vec<String> {
    workflow
        .lines()
        .flat_map(|line| PIN_MARKERS.iter().filter_map(move |marker| line.split_once(marker)))
        .map(|(_, rest)| semver_at_start(rest).unwrap_or_else(|| rest.trim().to_owned()))
        .collect()
}

fn local_version(rustc_version: &str) -> Option<String> {
    semver_at_start(rustc_version.strip_prefix("rustc ")?)
}

fn mismatch(pinned: &[String], local: &str) -> Option<String> {
    if pinned.is_empty() {
        return Some(format!(
            "pin Rust {local} in {WORKFLOW}: no RUSTUP_TOOLCHAIN or rustup toolchain install found"
        ));
    }
    let mut distinct: Vec<String> = Vec::new();
    for version in pinned {
        if !distinct.contains(version) {
            distinct.push(version.clone());
        }
    }
    if distinct.len() == 1 && distinct[0] == local {
        return None;
    }
    let found = distinct.join(", ");
    let places = match pinned.len() {
        1 => "its one place".to_owned(),
        2 => "both places".to_owned(),
        count => format!("all {count} places"),
    };
    Some(format!("set Rust {found} in {WORKFLOW} to {local} ({places})"))
}

#[test]
fn the_release_workflow_builds_with_the_same_rust_as_the_local_toolchain() {
    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".to_owned());
    let output = Command::new(&rustc).arg("--version").output().expect("rustc runs");
    let printed = String::from_utf8(output.stdout).expect("rustc --version prints UTF-8");
    let local = local_version(&printed)
        .unwrap_or_else(|| panic!("no X.Y.Z in `{rustc} --version` output: {printed}"));
    let workflow = fs::read_to_string(Path::new(ROOT).join(WORKFLOW))
        .unwrap_or_else(|e| panic!("{WORKFLOW}: {e}"));
    if let Some(fix) = mismatch(&pinned_versions(&workflow), &local) {
        panic!("{fix}");
    }
}

#[test]
fn pinned_versions_are_read_from_both_pin_sites_in_order() {
    let cases: [(&str, &[&str]); 5] = [
        (
            "    env:\n      RUSTUP_TOOLCHAIN: 1.100.1\n        run: rustup toolchain install 1.100.1 --profile minimal\n",
            &["1.100.1", "1.100.1"],
        ),
        ("RUSTUP_TOOLCHAIN: 1.99.0\nrun: rustup toolchain install 1.100.1\n", &["1.99.0", "1.100.1"]),
        ("RUSTUP_TOOLCHAIN: stable\n", &["stable"]),
        ("RUSTUP_TOOLCHAIN: 1.100\n", &["1.100"]),
        ("uses: actions/checkout@v4.2.1\nrun: cargo build\n", &[]),
    ];
    for (workflow, expected) in cases {
        assert_eq!(pinned_versions(workflow), expected, "{workflow}");
    }
}

#[test]
fn the_local_version_is_the_x_y_z_after_rustc() {
    let cases = [
        ("rustc 1.100.1 (20ddd0171 2026-11-25) (Homebrew)\n", Some("1.100.1")),
        ("rustc 1.101.0-nightly (abc 2026-12-01)\n", Some("1.101.0")),
        ("rustc 1.101.0\n", Some("1.101.0")),
        ("cargo 1.100.1\n", None),
        ("rustc nope\n", None),
    ];
    for (printed, expected) in cases {
        assert_eq!(local_version(printed).as_deref(), expected, "{printed}");
    }
}

#[test]
fn a_mismatch_names_the_pinned_version_the_local_version_and_every_place() {
    let pins = |versions: &[&str]| versions.iter().map(|v| v.to_string()).collect::<Vec<_>>();
    let cases: [(&[&str], &str, Option<&str>); 5] = [
        (&["1.100.1", "1.100.1"], "1.100.1", None),
        (
            &["1.100.1", "1.100.1"],
            "1.101.0",
            Some("set Rust 1.100.1 in .github/workflows/release.yml to 1.101.0 (both places)"),
        ),
        (
            &["1.99.0", "1.100.1"],
            "1.100.1",
            Some("set Rust 1.99.0, 1.100.1 in .github/workflows/release.yml to 1.100.1 (both places)"),
        ),
        (
            &["1.100.1"],
            "1.101.0",
            Some("set Rust 1.100.1 in .github/workflows/release.yml to 1.101.0 (its one place)"),
        ),
        (
            &[],
            "1.101.0",
            Some("pin Rust 1.101.0 in .github/workflows/release.yml: no RUSTUP_TOOLCHAIN or rustup toolchain install found"),
        ),
    ];
    for (pinned, local, expected) in cases {
        assert_eq!(mismatch(&pins(pinned), local).as_deref(), expected, "{pinned:?} {local}");
    }
}
