use crate::agent::output::{render_json, Snapshot};

pub(crate) const EXIT_USAGE: i32 = 2;

const STATUS: &str = "status";
pub(crate) const MCP_CALL: &str = "mcp_call";

const HELP: &str = "\
A minimal terminal coding agent

Usage: remex [--model PROVIDER/MODEL] [--resume ID] [PROMPT]...
       remex status [--json] [--model PROVIDER/MODEL]
       remex mcp_call SERVER TOOL [ARGUMENTS|-]

Arguments:
  [PROMPT]...  Start the interactive session with this as the first message

Commands:
  status    Print this run's resolved provider, model and workspace
  mcp_call  Call an MCP tool through the session whose shell runs this; JSON ARGUMENTS, or stdin

Options:
  --model PROVIDER/MODEL  Override config.json's model for this run: \"gw/gpt-5.1\", or a provider name alone for its default
  --resume ID             Continue this project's saved session ID, reprinting it first; its model unless --model is given
  --json                  With status: print one line of JSON instead of a table
  -h, --help              Print help
  -V, --version           Print version
";

const USAGE_HINT: &str = "\
Usage: remex [--model PROVIDER/MODEL] [--resume ID] [PROMPT]... | remex status [--json]; try 'remex --help'";

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Cli {
    pub(crate) model: Option<String>,
    pub(crate) resume: Option<String>,
    pub(crate) prompt: Vec<String>,
    pub(crate) command: Option<Command>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Command {
    Status { json: bool },
    McpCall { server: String, tool: String, arguments: Option<String> },
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Parsed {
    Run(Cli),
    Help,
    Version,
}

pub(crate) fn from_env() -> Cli {
    let args = std::env::args_os().skip(1).map(|arg| arg.to_string_lossy().into_owned());
    match parse(args) {
        Ok(Parsed::Run(cli)) => cli,
        Ok(Parsed::Help) => {
            print!("{HELP}");
            std::process::exit(0)
        }
        Ok(Parsed::Version) => {
            println!("remex {}", env!("CARGO_PKG_VERSION"));
            std::process::exit(0)
        }
        Err(message) => {
            eprintln!("error: {message}\n{USAGE_HINT}");
            std::process::exit(EXIT_USAGE)
        }
    }
}

pub(crate) fn parse(args: impl IntoIterator<Item = String>) -> Result<Parsed, String> {
    let mut cli = Cli::default();
    let mut args = args.into_iter();
    let mut options_ended = false;
    while let Some(arg) = args.next() {
        if !options_ended && cli.command.is_none() && cli.prompt.is_empty() && arg == MCP_CALL {
            cli.command = Some(mcp_call(&mut args)?);
            continue;
        }
        if options_ended || arg == "-" || !arg.starts_with('-') {
            positional(&mut cli, arg, options_ended)?;
            continue;
        }
        let (name, inline) = match arg.split_once('=') {
            Some((name, value)) if name.starts_with("--") => (name, Some(value)),
            _ => (arg.as_str(), None),
        };
        match (name, inline) {
            ("--", None) => options_ended = true,
            ("-h" | "--help", None) => return Ok(Parsed::Help),
            ("-V" | "--version", None) => return Ok(Parsed::Version),
            ("--model", Some(value)) => cli.model = Some(value.to_string()),
            ("--model", None) => {
                let value =
                    args.next().ok_or("a value is required for '--model PROVIDER/MODEL'")?;
                cli.model = Some(value);
            }
            ("--resume", Some(value)) => cli.resume = Some(session_id(value)?),
            ("--resume", None) => {
                let value = args.next().ok_or("a value is required for '--resume ID'")?;
                cli.resume = Some(session_id(&value)?);
            }
            ("--json", None) if cli.command.is_some() => {
                cli.command = Some(Command::Status { json: true })
            }
            _ => return Err(unexpected(&arg)),
        }
    }
    if cli.resume.is_some() && cli.command.is_some() {
        return Err(RESUME_RUNS_THE_CONSOLE.to_string());
    }
    Ok(Parsed::Run(cli))
}

const RESUME_RUNS_THE_CONSOLE: &str =
    "--resume continues a session in the console; it takes no command";

fn session_id(value: &str) -> Result<String, String> {
    let allowed = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    if value.is_empty() || value.starts_with('-') || !value.chars().all(allowed) {
        return Err(format!("'{value}' is no session id: letters, digits, '-' and '_'"));
    }
    Ok(value.to_string())
}

fn positional(cli: &mut Cli, arg: String, options_ended: bool) -> Result<(), String> {
    if cli.command.is_some() {
        return Err(unexpected(&arg));
    }
    if !options_ended && cli.prompt.is_empty() && arg == STATUS {
        cli.command = Some(Command::Status { json: false });
    } else {
        cli.prompt.push(arg);
    }
    Ok(())
}

fn mcp_call(args: &mut impl Iterator<Item = String>) -> Result<Command, String> {
    let (Some(server), Some(tool)) = (args.next(), args.next()) else {
        return Err(format!("{MCP_CALL} needs a SERVER and a TOOL"));
    };
    let arguments = args.next().filter(|arguments| arguments != "-");
    match args.next() {
        Some(extra) => Err(unexpected(&extra)),
        None => Ok(Command::McpCall { server, tool, arguments }),
    }
}

fn unexpected(arg: &str) -> String {
    format!("unexpected argument '{arg}'")
}

pub(crate) fn emit(snapshot: &impl Snapshot, json: bool) -> i32 {
    let mut out = std::io::stdout();
    let result =
        if json { render_json(snapshot, &mut out) } else { snapshot.render_text(&mut out) };
    match result {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("error: {err}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(
        model: Option<&str>,
        prompt: &[&str],
        command: Option<Command>,
    ) -> Result<Parsed, String> {
        Ok(Parsed::Run(Cli {
            model: model.map(str::to_string),
            resume: None,
            prompt: prompt.iter().map(|w| w.to_string()).collect(),
            command,
        }))
    }

    fn resuming(id: &str, model: Option<&str>, prompt: &[&str]) -> Result<Parsed, String> {
        let Ok(Parsed::Run(cli)) = run(model, prompt, None) else { unreachable!() };
        Ok(Parsed::Run(Cli { resume: Some(id.to_string()), ..cli }))
    }

    #[test]
    fn resume_takes_a_session_id_and_still_runs_the_console() {
        let no_id =
            |id: &str| Err(format!("'{id}' is no session id: letters, digits, '-' and '_'"));
        let cases: Vec<(&[&str], Result<Parsed, String>)> = vec![
            (&["--resume", "1795543200-74877"], resuming("1795543200-74877", None, &[])),
            (&["--resume=1795543200-74877-2"], resuming("1795543200-74877-2", None, &[])),
            (&["--resume", "a_b", "go", "on"], resuming("a_b", None, &["go", "on"])),
            (&["go", "--resume", "s1"], resuming("s1", None, &["go"])),
            (&["--resume", "s1", "--model", "gw/m"], resuming("s1", Some("gw/m"), &[])),
            (&["--resume", "s1", "--", "--resume"], resuming("s1", None, &["--resume"])),
            (&["--resume"], Err("a value is required for '--resume ID'".into())),
            (&["--resume", "../up"], no_id("../up")),
            (&["--resume", "a/b"], no_id("a/b")),
            (&["--resume", "-x"], no_id("-x")),
            (&["--resume="], no_id("")),
            (&["--resume", "s1", "status"], Err(RESUME_RUNS_THE_CONSOLE.into())),
            (&["status", "--resume", "s1"], Err(RESUME_RUNS_THE_CONSOLE.into())),
            (&["--resume", "s1", "mcp_call", "a", "b"], Err(RESUME_RUNS_THE_CONSOLE.into())),
        ];
        for (args, expected) in cases {
            assert_eq!(parsed(args), expected, "{args:?}");
        }
    }

    fn status(json: bool) -> Option<Command> {
        Some(Command::Status { json })
    }

    fn mcp(server: &str, tool: &str, arguments: Option<&str>) -> Option<Command> {
        Some(Command::McpCall {
            server: server.to_string(),
            tool: tool.to_string(),
            arguments: arguments.map(str::to_string),
        })
    }

    fn parsed(args: &[&str]) -> Result<Parsed, String> {
        parse(args.iter().map(|a| a.to_string()))
    }

    #[test]
    fn argument_lists_parse_to_the_documented_surface() {
        let missing = || Err("a value is required for '--model PROVIDER/MODEL'".to_string());
        let cases: Vec<(&[&str], Result<Parsed, String>)> = vec![
            (&[], run(None, &[], None)),
            (&["fix", "the", "build"], run(None, &["fix", "the", "build"], None)),
            (&["--model", "gw/m", "hi"], run(Some("gw/m"), &["hi"], None)),
            (&["hi", "--model", "gw/m", "there"], run(Some("gw/m"), &["hi", "there"], None)),
            (&["--model=gw/m", "hi"], run(Some("gw/m"), &["hi"], None)),
            (&["--model", "gw/Qwen/Qwen3", "hi"], run(Some("gw/Qwen/Qwen3"), &["hi"], None)),
            (&["--model", "-weird"], run(Some("-weird"), &[], None)),
            (&["--model="], run(Some(""), &[], None)),
            (&["-", "x"], run(None, &["-", "x"], None)),
            (&["status"], run(None, &[], status(false))),
            (&["status", "--json"], run(None, &[], status(true))),
            (&["--model", "m", "status"], run(Some("m"), &[], status(false))),
            (&["status", "--model", "m", "--json"], run(Some("m"), &[], status(true))),
            (&["status", "--model=m"], run(Some("m"), &[], status(false))),
            (&["fix", "status"], run(None, &["fix", "status"], None)),
            (&["--", "status"], run(None, &["status"], None)),
            (&["--", "--model", "m", "--help"], run(None, &["--model", "m", "--help"], None)),
            (&["hi", "--", "-x"], run(None, &["hi", "-x"], None)),
            (&["mcp_call", "gh", "list"], run(None, &[], mcp("gh", "list", None))),
            (&["mcp_call", "gh", "list", "-"], run(None, &[], mcp("gh", "list", None))),
            (&["mcp_call", "gh", "list", "{}"], run(None, &[], mcp("gh", "list", Some("{}")))),
            (
                &["mcp_call", "gh", "list", r#"{"q":"--help"}"#],
                run(None, &[], mcp("gh", "list", Some(r#"{"q":"--help"}"#))),
            ),
            (&["mcp_call", "--json", "-V"], run(None, &[], mcp("--json", "-V", None))),
            (&["--model", "m", "mcp_call", "a", "b"], run(Some("m"), &[], mcp("a", "b", None))),
            (&["fix", "mcp_call"], run(None, &["fix", "mcp_call"], None)),
            (&["fix", "mcp_call", "a", "b"], run(None, &["fix", "mcp_call", "a", "b"], None)),
            (&["--", "mcp_call", "a", "b"], run(None, &["mcp_call", "a", "b"], None)),
            (&["mcp_call"], Err("mcp_call needs a SERVER and a TOOL".into())),
            (&["mcp_call", "gh"], Err("mcp_call needs a SERVER and a TOOL".into())),
            (&["mcp_call", "a", "b", "{}", "x"], Err("unexpected argument 'x'".into())),
            (&["status", "mcp_call"], Err("unexpected argument 'mcp_call'".into())),
            (&["--help"], Ok(Parsed::Help)),
            (&["-h"], Ok(Parsed::Help)),
            (&["status", "--help"], Ok(Parsed::Help)),
            (&["--version"], Ok(Parsed::Version)),
            (&["-V"], Ok(Parsed::Version)),
            (&["--model"], missing()),
            (&["status", "--model"], missing()),
            (&["--nope", "x"], Err("unexpected argument '--nope'".into())),
            (&["-x"], Err("unexpected argument '-x'".into())),
            (&["--help=x"], Err("unexpected argument '--help=x'".into())),
            (&["--json"], Err("unexpected argument '--json'".into())),
            (&["hi", "--json"], Err("unexpected argument '--json'".into())),
            (&["--json", "status"], Err("unexpected argument '--json'".into())),
            (&["status", "--json=1"], Err("unexpected argument '--json=1'".into())),
            (&["status", "x"], Err("unexpected argument 'x'".into())),
            (&["status", "status"], Err("unexpected argument 'status'".into())),
            (&["status", "--", "x"], Err("unexpected argument 'x'".into())),
        ];
        for (args, expected) in cases {
            assert_eq!(parsed(args), expected, "{args:?}");
        }
    }

    #[test]
    fn the_startup_floor_probe_runs_a_subcommand_that_exists() {
        let Ok(Parsed::Run(cli)) = parsed(&[crate::startup::FLOOR_SUBCOMMAND]) else {
            panic!("the floor probe parses")
        };
        assert!(cli.command.is_some(), "the floor probe must not fall through to a prompt");
        assert!(cli.prompt.is_empty());
    }

    #[test]
    fn the_help_text_names_every_flag_and_the_subcommand() {
        for word in [
            "--model",
            "--resume ID",
            "PROVIDER/MODEL",
            "--json",
            "--help",
            "--version",
            STATUS,
            MCP_CALL,
            "[PROMPT]",
        ] {
            assert!(HELP.contains(word), "{word}");
        }
        for word in ["--model", "--resume ID", "--json", STATUS, "--help"] {
            assert!(USAGE_HINT.contains(word), "{word}");
        }
    }
}
