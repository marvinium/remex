use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::agent::config::{absolute_dir, home_dir};
use crate::agent::login_shell::ask_login_shell;

use super::release::release_target;

pub const AUTO_UPGRADE_ENV: &str = "REMEX_AUTO_UPGRADE";

const AUTO_UPGRADE_OFF: &str = "0";

pub const CHECK_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

const INSTALLED_BIN_DIR: &str = ".local/bin";

const BINARY_NAME: &str = "remex";

const STATE_HOME_REL: &str = ".local/state";

const STATE_DIR_NAME: &str = "remex";

const SKILL_PARENTS: [&str; 6] = [
    ".claude/skills",
    ".codex/skills",
    ".gemini/skills",
    ".copilot/skills",
    ".config/opencode/skills",
    ".agents/skills",
];

const SKILL_NAME: &str = "remex";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Eligibility {
    On,
    Disabled,
    UnsupportedPlatform,
    NotInstalledByInstaller,
}

impl Eligibility {
    pub fn is_on(self) -> bool {
        self == Self::On
    }

    pub fn reason(self) -> &'static str {
        match self {
            Self::On => "installed by the installer at ~/.local/bin/remex",
            Self::Disabled => "disabled by REMEX_AUTO_UPGRADE=0",
            Self::UnsupportedPlatform => "no prebuilt release for this platform",
            Self::NotInstalledByInstaller => "not installed by the installer at ~/.local/bin/remex",
        }
    }
}

pub(crate) fn is_switched_off(value: Option<&str>) -> bool {
    value == Some(AUTO_UPGRADE_OFF)
}

pub(crate) fn decide(
    env: Option<&str>,
    target: Option<&str>,
    running: Option<&Path>,
    installed: Option<&Path>,
) -> Eligibility {
    if is_switched_off(env) {
        return Eligibility::Disabled;
    }
    if target.is_none() {
        return Eligibility::UnsupportedPlatform;
    }
    match (running, installed) {
        (Some(running), Some(installed)) if running == installed => Eligibility::On,
        _ => Eligibility::NotInstalledByInstaller,
    }
}

pub(crate) fn is_due(last_check: Option<SystemTime>, now: SystemTime) -> bool {
    match last_check.map(|at| now.duration_since(at)) {
        Some(Ok(age)) => age >= CHECK_INTERVAL,
        Some(Err(_)) | None => true,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Install {
    pub binary: PathBuf,
    pub skill_dirs: Vec<PathBuf>,
    pub state_dir: PathBuf,
}

impl Install {
    pub fn for_home(home: &Path, xdg_state_home: Option<OsString>) -> Self {
        let state_home = absolute_dir(xdg_state_home).unwrap_or_else(|| home.join(STATE_HOME_REL));
        Self {
            binary: home.join(INSTALLED_BIN_DIR).join(BINARY_NAME),
            skill_dirs: SKILL_PARENTS.iter().map(|p| home.join(p).join(SKILL_NAME)).collect(),
            state_dir: state_home.join(STATE_DIR_NAME),
        }
    }
}

fn installed_binary(home: &Path) -> Option<PathBuf> {
    let dir = std::fs::canonicalize(home.join(INSTALLED_BIN_DIR)).ok()?;
    Some(dir.join(BINARY_NAME))
}

fn running_binary() -> Option<PathBuf> {
    std::fs::canonicalize(std::env::current_exe().ok()?).ok()
}

pub fn eligibility_here() -> Eligibility {
    let env = std::env::var(AUTO_UPGRADE_ENV).ok();
    let target = release_target(std::env::consts::OS, std::env::consts::ARCH);
    let installed = home_dir().and_then(|home| installed_binary(&home));
    decide(env.as_deref(), target, running_binary().as_deref(), installed.as_deref())
}

pub fn auto_upgrade_switch() -> Option<String> {
    std::env::var(AUTO_UPGRADE_ENV).ok().or_else(|| ask_login_shell(AUTO_UPGRADE_ENV))
}

fn settle(here: Eligibility, env_set: bool, ask: impl FnOnce() -> Option<String>) -> Eligibility {
    if here.is_on() && !env_set && is_switched_off(ask().as_deref()) {
        return Eligibility::Disabled;
    }
    here
}

pub fn eligibility_asking_login_shell() -> Eligibility {
    let env_set = std::env::var_os(AUTO_UPGRADE_ENV).is_some();
    settle(eligibility_here(), env_set, || ask_login_shell(AUTO_UPGRADE_ENV))
}

pub(crate) fn install_here() -> Option<Install> {
    Some(Install::for_home(&home_dir()?, std::env::var_os("XDG_STATE_HOME")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_upgrade_is_on_only_for_the_installers_binary_on_a_released_platform_unless_disabled() {
        let installed = Path::new("/Users/u/.local/bin/remex");
        let elsewhere = Path::new("/Users/u/src/remex/target/release/remex");
        let mac = Some("aarch64-apple-darwin");
        let cases = [
            (None, mac, Some(installed), Some(installed), Eligibility::On),
            (Some("1"), mac, Some(installed), Some(installed), Eligibility::On),
            (Some(""), mac, Some(installed), Some(installed), Eligibility::On),
            (Some("0"), mac, Some(installed), Some(installed), Eligibility::Disabled),
            (Some("0"), None, Some(elsewhere), None, Eligibility::Disabled),
            (None, None, Some(installed), Some(installed), Eligibility::UnsupportedPlatform),
            (None, mac, Some(elsewhere), Some(installed), Eligibility::NotInstalledByInstaller),
            (None, mac, None, Some(installed), Eligibility::NotInstalledByInstaller),
            (None, mac, Some(installed), None, Eligibility::NotInstalledByInstaller),
        ];
        for (env, target, running, home_binary, expected) in cases {
            assert_eq!(
                decide(env, target, running, home_binary),
                expected,
                "{env:?} {target:?} {running:?} {home_binary:?}"
            );
        }
    }

    #[test]
    fn the_login_shell_is_asked_only_when_the_variable_is_unset_and_nothing_else_rules_it_out() {
        let not_asked = || -> Option<String> { panic!("the login shell was asked") };
        let on = Eligibility::On;
        let off = Eligibility::NotInstalledByInstaller;
        let disabled = Eligibility::Disabled;
        assert_eq!(settle(on, true, not_asked), on, "a set variable is final");
        assert_eq!(settle(off, false, not_asked), off, "an ineligible binary never asks");
        assert_eq!(settle(disabled, true, not_asked), disabled, "already disabled");
        let cases = [
            (Some("0"), Eligibility::Disabled),
            (Some("1"), Eligibility::On),
            (Some("Welcome to fish"), Eligibility::On),
            (None, Eligibility::On),
        ];
        for (answer, expected) in cases {
            let answer = answer.map(str::to_string);
            assert_eq!(settle(on, false, || answer.clone()), expected, "{answer:?}");
        }
    }

    #[test]
    fn the_auto_upgrade_switch_keeps_its_name() {
        assert_eq!(AUTO_UPGRADE_ENV, "REMEX_AUTO_UPGRADE", "users set this name");
    }

    #[test]
    fn every_eligibility_names_why_and_only_on_is_on() {
        let all = [
            Eligibility::On,
            Eligibility::Disabled,
            Eligibility::UnsupportedPlatform,
            Eligibility::NotInstalledByInstaller,
        ];
        for eligibility in all {
            assert!(!eligibility.reason().is_empty(), "{eligibility:?}");
            assert_eq!(eligibility.is_on(), eligibility == Eligibility::On, "{eligibility:?}");
        }
        assert!(Eligibility::Disabled.reason().contains(AUTO_UPGRADE_ENV), "names the switch");
    }

    #[test]
    fn a_check_is_due_a_day_after_the_last_one_or_when_none_or_a_future_one_is_recorded() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(10 * 24 * 60 * 60);
        let ago = |secs: u64| Some(now - Duration::from_secs(secs));
        let day = CHECK_INTERVAL.as_secs();
        let cases = [
            (None, true),
            (ago(0), false),
            (ago(60), false),
            (ago(day - 1), false),
            (ago(day), true),
            (ago(day * 3), true),
            (Some(now + Duration::from_secs(60)), true),
        ];
        for (last_check, due) in cases {
            assert_eq!(is_due(last_check, now), due, "{last_check:?}");
        }
    }

    #[test]
    fn the_install_mirrors_the_installers_paths_and_keeps_state_under_xdg_state_home() {
        let home = Path::new("/Users/u");
        let cases = [
            (None, "/Users/u/.local/state/remex"),
            (Some("relative/state"), "/Users/u/.local/state/remex"),
            (Some("/var/state"), "/var/state/remex"),
        ];
        for (xdg, state_dir) in cases {
            let install = Install::for_home(home, xdg.map(OsString::from));
            assert_eq!(install.state_dir, Path::new(state_dir), "{xdg:?}");
            assert_eq!(install.binary, Path::new("/Users/u/.local/bin/remex"), "{xdg:?}");
            assert_eq!(
                install.skill_dirs,
                [
                    "/Users/u/.claude/skills/remex",
                    "/Users/u/.codex/skills/remex",
                    "/Users/u/.gemini/skills/remex",
                    "/Users/u/.copilot/skills/remex",
                    "/Users/u/.config/opencode/skills/remex",
                    "/Users/u/.agents/skills/remex",
                ]
                .map(PathBuf::from),
                "{xdg:?}"
            );
        }
    }
}
