use std::ffi::OsString;
use std::io::Read as _;
use std::path::PathBuf;
use std::process::{ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use process_wrap::std::{CommandWrap, ProcessSession};

pub const LOGIN_SHELL_TIMEOUT: Duration = Duration::from_secs(5);

const LOGIN_SHELL_FLAGS: [&str; 3] = ["-l", "-i", "-c"];

const EXIT_POLL: Duration = Duration::from_millis(5);

pub(crate) fn ask_login_shell(name: &str) -> Option<String> {
    if !is_env_name(name) {
        return None;
    }
    let shell = login_shell(std::env::var_os("SHELL"), passwd_shell)?;
    let mut ask = Command::new(shell);
    ask.args(LOGIN_SHELL_FLAGS).arg(format!("printenv {name}"));
    key_from_output(&run_bounded(ask)?)
}

fn is_env_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn login_shell(
    shell_env: Option<OsString>,
    passwd: impl FnOnce() -> Option<PathBuf>,
) -> Option<PathBuf> {
    shell_env.filter(|shell| !shell.is_empty()).map(PathBuf::from).or_else(passwd)
}

fn passwd_shell() -> Option<PathBuf> {
    let user = nix::unistd::User::from_uid(nix::unistd::getuid()).ok()??;
    Some(user.shell).filter(|shell| !shell.as_os_str().is_empty())
}

fn key_from_output(stdout: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(stdout).ok()?;
    let key =
        text.lines().map(|line| line.trim_end_matches('\r')).rfind(|line| !line.is_empty())?;
    Some(key.to_string())
}

fn run_bounded(mut command: Command) -> Option<Vec<u8>> {
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    let mut child = CommandWrap::from(command).wrap(ProcessSession).spawn().ok()?;
    let mut stdout = child.stdout().take();
    if let Some(pipe) = &stdout {
        let _ = rustix::io::ioctl_fionbio(pipe, true);
    }
    let deadline = Instant::now() + LOGIN_SHELL_TIMEOUT;
    let mut out = Vec::new();
    loop {
        drain(stdout.as_mut(), &mut out);
        match child.try_wait() {
            Ok(Some(_)) => {
                drain(stdout.as_mut(), &mut out);
                return Some(out);
            }
            Ok(None) if Instant::now() < deadline => std::thread::sleep(EXIT_POLL),
            _ => {
                let _ = child.kill();
                return None;
            }
        }
    }
}

fn drain(pipe: Option<&mut ChildStdout>, out: &mut Vec<u8>) {
    let Some(pipe) = pipe else { return };
    let mut chunk = [0u8; 4096];
    while let Ok(n) = pipe.read(&mut chunk) {
        if n == 0 {
            break;
        }
        out.extend_from_slice(&chunk[..n]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_is_the_last_non_empty_line_of_the_output_and_blank_output_is_no_key() {
        let cases: &[(&[u8], Option<&str>)] = &[
            (b"Welcome to fish\nLast login: today\nsk-abc\n", Some("sk-abc")),
            (b"banner\r\nsk-abc\r\n", Some("sk-abc")),
            (b"sk-abc\n\n\r\n\n", Some("sk-abc")),
            (b"\n\n\r\n", None),
            (b"sk-abc\n", Some("sk-abc")),
            (b"sk-abc\r\n", Some("sk-abc")),
            (b"sk-abc", Some("sk-abc")),
            (b"sk-abc\n\n", Some("sk-abc")),
            (b" sk-abc \n", Some(" sk-abc ")),
            (b"", None),
            (b"\n", None),
            (b"\r\n", None),
            (b"\xff\xfe\n", None),
        ];
        for (stdout, expected) in cases {
            assert_eq!(key_from_output(stdout).as_deref(), *expected, "{stdout:?}");
        }
    }

    #[test]
    fn the_shell_variable_wins_and_the_passwd_entry_answers_only_when_it_is_unset_or_empty() {
        let passwd = || Some(PathBuf::from("/bin/passwd-shell"));
        let cases: [(Option<&str>, bool, Option<&str>); 6] = [
            (Some("/bin/zsh"), true, Some("/bin/zsh")),
            (Some("/bin/zsh"), false, Some("/bin/zsh")),
            (Some(""), true, Some("/bin/passwd-shell")),
            (None, true, Some("/bin/passwd-shell")),
            (Some(""), false, None),
            (None, false, None),
        ];
        for (shell_env, has_passwd, expected) in cases {
            let chosen = login_shell(shell_env.map(OsString::from), || {
                if has_passwd {
                    passwd()
                } else {
                    None
                }
            });
            assert_eq!(chosen, expected.map(PathBuf::from), "{shell_env:?} {has_passwd}");
        }
    }

    #[test]
    fn the_passwd_entry_never_runs_when_the_shell_variable_names_a_shell() {
        let chosen = login_shell(Some(OsString::from("/bin/sh")), || panic!("asked passwd"));
        assert_eq!(chosen, Some(PathBuf::from("/bin/sh")));
    }

    #[test]
    fn only_a_plain_variable_name_is_ever_put_on_a_shell_command_line() {
        let cases = [
            ("DEEPSEEK_API_KEY", true),
            ("_KEY", true),
            ("key2", true),
            ("", false),
            ("2KEY", false),
            ("KEY; rm -rf ~", false),
            ("$(id)", false),
            ("KEY NAME", false),
            ("KEY-NAME", false),
        ];
        for (name, plain) in cases {
            assert_eq!(is_env_name(name), plain, "{name:?}");
        }
    }

    #[test]
    fn a_command_that_outlives_the_timeout_is_killed_and_yields_nothing() {
        let mut slow = Command::new("/bin/sh");
        slow.arg("-c").arg("echo early; exec sleep 60");
        let started = Instant::now();
        assert_eq!(run_bounded(slow), None, "a timed-out run yields no output");
        let waited = started.elapsed();
        assert!(waited >= LOGIN_SHELL_TIMEOUT, "{waited:?}");
        assert!(waited < LOGIN_SHELL_TIMEOUT * 2, "{waited:?}");
    }

    #[test]
    fn a_command_that_exits_returns_its_output_even_while_a_background_child_holds_the_pipe() {
        let mut quick = Command::new("/bin/sh");
        quick.arg("-c").arg("(sleep 10 &) ; echo key");
        let started = Instant::now();
        assert_eq!(run_bounded(quick).as_deref(), Some(&b"key\n"[..]));
        assert!(started.elapsed() < LOGIN_SHELL_TIMEOUT, "{:?}", started.elapsed());
    }
}
