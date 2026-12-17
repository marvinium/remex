use std::io::IsTerminal;
use std::path::{Path, PathBuf};

use crate::agent::mcp::McpBridge;
use crate::agent::mcp_startup::McpStartup;
use crate::agent::process::pass_to_every_child;
use crate::agent::upgrade::start_in_background;
use crate::agent::{install_tls_provider, resume, Config, Reopened, Sessions, TEST_SCRIPT_ENV};

use super::args::{from_env, Cli, Command, EXIT_USAGE};
use super::console::{run_console, Resumed, NEEDS_A_TERMINAL};
use super::endpoint_model::{adopt_endpoint_default_model, must_set_model, EndpointModel};
use super::mcp_call::run_mcp_call;
use super::program_resume::{command_name, take_token, Reporter, Resumable, Token};
use super::run_groups::RunGroups;
use super::session_plan::unrecorded_warning;
use super::status::run_status;
use super::stop_signals;
use super::wiring::{backend_for, load_config, wire_agent, Wired};

const EXIT_STARTUP_FAILED: i32 = 1;

pub fn main() {
    let token = take_token();
    let cli = from_env();
    if let Some(Command::McpCall { server, tool, arguments }) = &cli.command {
        std::process::exit(run_mcp_call(server, tool, arguments.as_deref()));
    }
    let mut config = load_config(cli.model.as_deref()).unwrap_or_else(|(code, msg)| {
        eprintln!("error: {msg}");
        std::process::exit(code);
    });
    if cli.command.is_none() && !std::io::stdin().is_terminal() {
        eprintln!("error: {NEEDS_A_TERMINAL}");
        std::process::exit(EXIT_USAGE);
    }
    let workspace = Workspace::open(&cli);
    if let Some((reopened, _)) = &workspace.reopened {
        let (flag, file) = (cli.model.as_deref(), reopened.log.path());
        run_saved_model(&mut config, flag, reopened.provider.as_deref(), &reopened.model, file)
            .unwrap_or_else(|msg| fail_to_start(&msg));
    }
    let test_script = std::env::var(TEST_SCRIPT_ENV).ok().filter(|s| !s.is_empty());
    if uses_the_provider_key(&cli, test_script.as_deref()) {
        config.adopt_login_shell_key();
    }
    let runtime = tokio::runtime::Runtime::new().unwrap_or_else(|err| {
        eprintln!("error: {err}");
        std::process::exit(EXIT_STARTUP_FAILED);
    });
    runtime.block_on(run(cli, config, workspace, test_script, token))
}

struct Workspace {
    project: PathBuf,
    sessions: Option<Sessions>,
    reopened: Option<(Reopened, Resumed)>,
}

impl Workspace {
    fn open(cli: &Cli) -> Self {
        let project = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let sessions = Sessions::for_project(&project);
        let reopened = match (&cli.command, cli.resume.as_deref()) {
            (None, Some(id)) => Some(reopen(sessions.as_ref(), id)),
            _ => None,
        };
        Self { project, sessions, reopened }
    }
}

fn uses_the_provider_key(cli: &Cli, test_script: Option<&str>) -> bool {
    matches!(cli.command, Some(Command::Status { .. })) || test_script.is_none()
}

async fn run(
    cli: Cli,
    mut config: Config,
    workspace: Workspace,
    test_script: Option<String>,
    token: Option<Token>,
) {
    install_tls_provider();
    let Workspace { project, sessions, reopened } = workspace;

    if let Some(Command::Status { json }) = &cli.command {
        let _ = adopt_endpoint_default_model(&mut config).await;
        let code = run_status(&config, &project, *json).await;
        std::process::exit(code);
    }

    if test_script.is_none() {
        start_in_background();
        match adopt_endpoint_default_model(&mut config).await {
            Ok(EndpointModel::Settled) => {}
            Ok(EndpointModel::Choose { base_url, ids }) => {
                let message = must_set_model(&config.endpoint.name, &base_url, &ids);
                fail_to_start(&message)
            }
            Err(err) => fail_to_start(&err),
        }
    }

    let backend =
        backend_for(&config, test_script.as_deref()).unwrap_or_else(|msg| fail_to_start(&msg));

    let (log, conversation, resumed) = match reopened {
        Some((Reopened { log, history, .. }, resumed)) => (Some(log), Some(history), resumed),
        None => {
            let log = sessions.as_ref().map(|sessions| create(sessions, &config.endpoint.name));
            (log, None, Resumed::No)
        }
    };
    let session = log.as_ref().map(|log| (log.id().to_string(), log.path().to_path_buf()));

    let unrecorded = unrecorded_warning(sessions.is_some());
    let Wired { mut agent_config, mcp, mut warnings } =
        wire_agent(&project, &config, test_script.is_none(), unrecorded).await;
    agent_config.log = log;
    agent_config.conversation = conversation.unwrap_or_default();
    let bridge = open_bridge(&mcp, &mut warnings);
    let groups = RunGroups::record();
    let stop = stop_signals::listen(groups.clone());
    for warning in &warnings {
        eprintln!("warning: {warning}");
    }
    let reporter = token.and_then(|token| Reporter::new(token, invoked_command()?, &project));
    let resumable = Resumable::new(reporter, session);
    let first = first_message(&cli);
    let code = run_console(backend, agent_config, first, stop, resumable, resumed).await;
    drop(bridge);
    mcp.shutdown().await;
    groups.sweep().await;
    std::process::exit(code);
}

fn open_bridge(mcp: &McpStartup, warnings: &mut Vec<String>) -> Option<McpBridge> {
    let executable = || std::env::current_exe().unwrap_or_else(|_| PathBuf::from("remex"));
    match mcp.open_bridge(executable)? {
        Ok(bridge) => {
            pass_to_every_child(bridge.child_env());
            Some(bridge)
        }
        Err(err) => {
            warnings.push(format!("shell commands cannot call MCP tools: {err}"));
            None
        }
    }
}

fn run_saved_model(
    config: &mut Config,
    flag: Option<&str>,
    provider: Option<&str>,
    model: &str,
    file: &Path,
) -> Result<(), String> {
    if flag.is_some() {
        return Ok(());
    }
    let Some(provider) = provider else {
        config.model = Some(model.to_string());
        return Ok(());
    };
    config.apply_model_flag(Some(&format!("{provider}/{model}"))).map_err(|_| {
        format!(
            "cannot resume: {}: the session ran on provider \"{provider}\", which the config \
             no longer names",
            file.display()
        )
    })
}

fn reopen(sessions: Option<&Sessions>, id: &str) -> (Reopened, Resumed) {
    let sessions = sessions.unwrap_or_else(|| {
        fail_to_start(&format!("cannot resume session {id}: there is no data directory"))
    });
    let (reopened, cut_off) =
        resume(sessions, id).unwrap_or_else(|err| fail_to_start(&format!("cannot resume: {err}")));
    (reopened, if cut_off { Resumed::CutOff } else { Resumed::Settled })
}

fn create(sessions: &Sessions, provider: &str) -> crate::agent::SessionLog {
    sessions
        .create(provider)
        .unwrap_or_else(|err| fail_to_start(&format!("session initialization failed: {err}")))
}

fn invoked_command() -> Option<String> {
    command_name(std::env::args_os().next().as_deref(), || std::env::current_exe().ok())
}

fn first_message(cli: &Cli) -> Option<String> {
    let text = cli.prompt.join(" ");
    (!text.trim().is_empty()).then_some(text)
}

fn fail_to_start(message: &str) -> ! {
    eprintln!("error: {message}");
    std::process::exit(EXIT_STARTUP_FAILED);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_prompt_argument_that_is_blank_after_trimming_is_no_first_message() {
        let cases: [(&[&str], Option<&str>); 6] = [
            (&[], None),
            (&[""], None),
            (&["  ", "\t"], None),
            (&["\n"], None),
            (&["fix", "it"], Some("fix it")),
            (&[" hi "], Some(" hi ")),
        ];
        for (prompt, expected) in cases {
            let prompt = prompt.iter().map(|w| w.to_string()).collect();
            let cli = Cli { prompt, ..Cli::default() };
            assert_eq!(first_message(&cli).as_deref(), expected, "{:?}", cli.prompt);
        }
    }

    #[test]
    fn a_resumed_session_runs_its_saved_provider_and_model_unless_the_model_flag_names_one() {
        type Case<'a> =
            (Option<&'a str>, Option<&'a str>, &'a str, Result<(&'a str, &'a str), &'a str>);
        let cases: [Case; 7] = [
            (None, Some("openai"), "gpt-x", Ok(("openai", "gpt-x"))),
            (None, Some("openai"), "Qwen/Q3", Ok(("openai", "Qwen/Q3"))),
            (None, Some("deepseek"), "deepseek-v4", Ok(("deepseek", "deepseek-v4"))),
            (None, None, "inkling", Ok(("deepseek", "inkling"))),
            (Some("openai/o"), Some("deepseek"), "deepseek-v4", Ok(("openai", "o"))),
            (Some("openai"), None, "inkling", Ok(("openai", ""))),
            (None, Some("bf"), "inkling", Err("the session ran on provider \"bf\"")),
        ];
        let file = Path::new("/data/sessions/s.jsonl");
        for (flag, provider, model, want) in cases {
            let mut config = Config::default();
            config.apply_model_flag(flag).unwrap();
            let got = run_saved_model(&mut config, flag, provider, model, file);
            let label = format!("{flag:?} {provider:?} {model}");
            match want {
                Ok((endpoint, model)) => {
                    assert_eq!(got, Ok(()), "{label}");
                    assert_eq!(config.endpoint.name, endpoint, "{label}");
                    assert_eq!(config.model.unwrap_or_default(), model, "{label}");
                }
                Err(why) => {
                    let err = got.expect_err(&label);
                    assert!(err.starts_with("cannot resume: /data/sessions/s.jsonl: "), "{err}");
                    assert!(err.contains(why), "{err}");
                    assert_eq!(config, Config::default(), "{label}");
                }
            }
        }
    }

    #[test]
    fn the_login_shell_is_asked_for_a_key_only_where_the_provider_key_is_used() {
        let status = || Some(Command::Status { json: false });
        let cases = [
            (None, None, true),
            (None, Some("script.json"), false),
            (status(), None, true),
            (status(), Some("script.json"), true),
        ];
        for (command, test_script, asks) in cases {
            let cli = Cli { command, ..Cli::default() };
            assert_eq!(uses_the_provider_key(&cli, test_script), asks, "{cli:?} {test_script:?}");
        }
    }
}
