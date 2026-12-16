use std::fmt;

pub const REPO_URL: &str = "https://github.com/marvinium/remex";

const TAG_PATH: &str = "/releases/tag/v";

const SHA256_HEX_LEN: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version {
    major: u64,
    minor: u64,
    patch: u64,
}

impl Version {
    pub fn parse(text: &str) -> Option<Self> {
        let mut parts = text.split('.').map(|part| {
            let digits = !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
            digits.then(|| part.parse::<u64>().ok()).flatten()
        });
        let version = Self { major: parts.next()??, minor: parts.next()??, patch: parts.next()?? };
        parts.next().is_none().then_some(version)
    }

    pub fn current() -> Option<Self> {
        Self::parse(env!("CARGO_PKG_VERSION"))
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

pub(crate) fn version_from_location(location: &str) -> Option<Version> {
    let (_, tail) = location.split_once(TAG_PATH)?;
    let tag = tail.split(['?', '#']).next().unwrap_or(tail);
    Version::parse(tag.strip_suffix('/').unwrap_or(tag))
}

pub fn release_target(os: &str, arch: &str) -> Option<&'static str> {
    match (os, arch) {
        ("macos", "aarch64") => Some("aarch64-apple-darwin"),
        ("macos", "x86_64") => Some("x86_64-apple-darwin"),
        _ => None,
    }
}

pub(crate) fn archive_name(target: &str) -> String {
    format!("remex-{target}.tar.gz")
}

pub(crate) fn download_url(repo_url: &str, version: Version, file: &str) -> String {
    format!("{repo_url}/releases/download/v{version}/{file}")
}

pub(crate) fn latest_url(repo_url: &str) -> String {
    format!("{repo_url}/releases/latest")
}

pub(crate) fn expected_sha256(sha_file: &str, archive: &str) -> Option<[u8; 32]> {
    let mut words = sha_file.split_whitespace();
    let hex = words.next()?;
    if let Some(name) = words.next() {
        if name.strip_prefix('*').unwrap_or(name) != archive {
            return None;
        }
    }
    let is_hex = hex.len() == SHA256_HEX_LEN && hex.bytes().all(|b| b.is_ascii_hexdigit());
    if words.next().is_some() || !is_hex {
        return None;
    }
    let mut digest = [0u8; 32];
    for (byte, pair) in digest.iter_mut().zip(hex.as_bytes().chunks(2)) {
        *byte = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    Some(digest)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(major: u64, minor: u64, patch: u64) -> Option<Version> {
        Some(Version { major, minor, patch })
    }

    #[test]
    fn a_version_is_exactly_three_dot_separated_decimal_numbers() {
        let cases = [
            ("0.1.0", v(0, 1, 0)),
            ("1.20.300", v(1, 20, 300)),
            ("01.2.3", v(1, 2, 3)),
            ("1.2", None),
            ("1.2.3.4", None),
            ("1.2.3-rc1", None),
            ("1.2.+3", None),
            ("v1.2.3", None),
            ("1..3", None),
            ("", None),
            (" 1.2.3", None),
            ("1.2.99999999999999999999999", None),
        ];
        for (text, expected) in cases {
            assert_eq!(Version::parse(text), expected, "{text:?}");
        }
    }

    #[test]
    fn versions_compare_numerically_part_by_part() {
        let cases = [
            ("0.1.0", "0.1.1", true),
            ("0.9.0", "0.10.0", true),
            ("1.0.0", "0.99.99", false),
            ("0.2.0", "0.2.0", false),
            ("2.0.0", "10.0.0", true),
        ];
        for (current, latest, newer) in cases {
            let (current, latest) = (Version::parse(current), Version::parse(latest));
            assert_eq!(latest > current, newer, "{latest:?} newer than {current:?}");
        }
    }

    #[test]
    fn the_running_version_parses_and_prints_as_cargo_states_it() {
        let current = Version::current().expect("Cargo.toml states a plain version");
        assert_eq!(current.to_string(), env!("CARGO_PKG_VERSION"), "display round-trips");
    }

    #[test]
    fn the_latest_version_is_read_from_the_tag_a_redirect_names() {
        let cases = [
            ("https://github.com/marvinium/remex/releases/tag/v0.2.0", v(0, 2, 0)),
            ("/marvinium/remex/releases/tag/v1.10.3", v(1, 10, 3)),
            ("https://github.com/marvinium/remex/releases/tag/v0.2.0/", v(0, 2, 0)),
            ("https://github.com/marvinium/remex/releases/tag/v0.2.0?x=1", v(0, 2, 0)),
            ("https://github.com/marvinium/remex/releases/tag/0.2.0", None),
            ("https://github.com/marvinium/remex/releases/tag/v0.2.0-rc1", None),
            ("https://github.com/marvinium/remex/releases", None),
            ("https://github.com/login", None),
            ("", None),
        ];
        for (location, expected) in cases {
            assert_eq!(version_from_location(location), expected, "{location:?}");
        }
    }

    #[test]
    fn only_macos_on_arm_or_intel_has_a_prebuilt_release() {
        let cases = [
            ("macos", "aarch64", Some("aarch64-apple-darwin")),
            ("macos", "x86_64", Some("x86_64-apple-darwin")),
            ("macos", "arm", None),
            ("linux", "x86_64", None),
            ("linux", "aarch64", None),
            ("windows", "x86_64", None),
        ];
        for (os, arch, expected) in cases {
            assert_eq!(release_target(os, arch), expected, "{os} {arch}");
        }
    }

    #[test]
    fn release_urls_follow_the_installer_and_the_release_script() {
        let repo = REPO_URL;
        assert_eq!(repo, "https://github.com/marvinium/remex", "the published repository");
        assert_eq!(
            latest_url(repo),
            "https://github.com/marvinium/remex/releases/latest",
            "latest"
        );
        let archive = archive_name("aarch64-apple-darwin");
        assert_eq!(archive, "remex-aarch64-apple-darwin.tar.gz", "the archive name");
        let version = Version::parse("0.2.0").expect("a version");
        assert_eq!(
            download_url(repo, version, &archive),
            "https://github.com/marvinium/remex/releases/download/v0.2.0/remex-aarch64-apple-darwin.tar.gz",
            "a versioned download"
        );
    }

    #[test]
    fn a_sha256_file_states_one_hex_digest_and_at_most_the_archive_name() {
        let hex = "00ff".repeat(16);
        let digest: [u8; 32] = std::array::from_fn(|i| if i % 2 == 0 { 0x00 } else { 0xff });
        let upper = hex.to_uppercase();
        let archive = "remex-x86_64-apple-darwin.tar.gz";
        let cases = [
            (format!("{hex}  {archive}\n"), Some(digest)),
            (format!("{hex} *{archive}"), Some(digest)),
            (format!("{upper}  {archive}"), Some(digest)),
            (hex.clone(), Some(digest)),
            (format!("{hex}  other.tar.gz"), None),
            (format!("{hex}  {archive} extra"), None),
            (format!("{}  {archive}", &hex[..62]), None),
            (format!("{}zz  {archive}", &hex[..62]), None),
            (format!("{}é  {archive}", &hex[..62]), None),
            (format!("{}+f  {archive}", &hex[..62]), None),
            (String::new(), None),
        ];
        for (sha_file, expected) in cases {
            assert_eq!(expected_sha256(&sha_file, archive), expected, "{sha_file:?}");
        }
    }
}
