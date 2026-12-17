# Contract details

Read this for the command line, exit codes, environment, console keys, Program Resume, context limits, or images. The skill itself holds the outcome lines, the states, and how to drive a wingman.

The console runs in a terminal, reports its state through OSC 7501, and reports how to resume it through OSC 7577. Remex holds no code for any one orchestrator; the skill drives it through Rex, a terminal multiplexer.

## Command line

| Command | What it does |
| --- | --- |
| `remex [--model PROVIDER/MODEL] [PROMPT…]` | Starts the console; the words of `PROMPT` join into the first message |
| `remex --resume ID [--model PROVIDER/MODEL] [PROMPT…]` | Continues this project's saved session `ID` with the session's provider and model unless `--model` names one; reprints the whole transcript with its error lines. Then it reports `idle` or runs `PROMPT`; a turn cut off mid-run goes on first, see [Program Resume](#program-resume) |
| `remex status [--json] [--model PROVIDER/MODEL]` | Prints the configuration in effect, or one line of JSON |
| `remex --help`, `remex --version` | Prints help or the version |

## Exit codes

| Code | Meaning |
| --- | --- |
| 0 | The console quit |
| 1 | A startup error, such as a missing key or a bad config, or a stop signal |
| 2 | A usage error, a bad `--model`, or no terminal on stdin |
| 130 | Forced exit: a second stop signal 2 seconds after the first, or no clean exit within 10 seconds |

## Environment variables

| Variable | What it does |
| --- | --- |
| `DEEPSEEK_API_KEY` and others | A provider's key; see [Set a key](setup.md#set-a-key) |
| `REMEX_AUTO_UPGRADE` | `0` turns off self-upgrade; see [Upgrade](setup.md#upgrade) |
| `REMEX_LOG` | A file to append debug logs to |
| `XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `XDG_STATE_HOME` | Move the config, data, and upgrade-check directories |
| `OSC7577_TOKEN` | Set by Rex; turns on resume reports, see [Program Resume](#program-resume). Remex removes it from every child's environment |

## Console keys

Every message goes to the model; there are no commands, and a blank message is discarded.

| Key | What it does |
| --- | --- |
| `Esc` | Interrupts the current turn |
| `Ctrl+C` | Interrupts the current turn; when idle, quits |
| `Ctrl+D` | Quits between turns when the draft is empty |

## Status reports

The console reports its state only when stdout is a terminal, through the [Program Status Protocol](https://www.superlogical.com/rex/docs/build/program-status), OSC 7501. In the raw report, `msg` is base64-encoded; `rex block call -b w1@3f9a2c program_status` decodes it.

## Program Resume

When `OSC7577_TOKEN` is set, the console reports `remex --resume ID` with its project directory through the [Program Resume Protocol](https://www.superlogical.com/rex/docs/build/program-resume), OSC 7577. It reports once its session first has content, and clears the report when the user quits. After a Rex server restart, Rex runs that command only if a trust rule accepts it; see [Resume after a Rex restart](setup.md#resume-after-a-rex-restart). A clean quit also prints a `resume: remex --resume ID` line.

SIGTERM, SIGHUP, or a closed stdin, as a Rex server restart sends, ends the process and leaves a running turn as it was. On resume, Remex answers each cut-off call as interrupted, tells the model the session resumed, and carries that turn on while reporting `working`. A cut-off call does not run again; the model is told to check its effects first. `Esc`, `Ctrl+C`, and SIGINT stop the turn instead, so a resume reports `idle`, as it does after a turn that had ended.

## Context and compaction

Remex takes the context window from the provider's model list, assuming 1M when none is stated. Near the window, Remex first clears old tool output, then has the model summarize older messages, keeping the newest. When the newest tool outputs alone do not fit, Remex shortens the largest, keeping their start and end.

Cleared output and the part of a result cut to fit its tool's limit are gone; the model reruns the tool to see them. On an overflow error, Remex compacts and resends, and adopts any window the error names.

When a reply hits the output limit, Remex tells the model and the turn goes on; a tool call cut this way does not run. A second cut reply in a row with no call to run ends the turn with an error line.

Every 45 minutes of one turn, Remex tells the model how long the turn has run and to stop and report if the work is not converging.

## Images

The model sees an image when a message names it with `@path`, when `read` opens one, or when an MCP tool returns one. Formats are png, jpeg, gif, and webp, at most 8000 pixels on the long edge.

`read` takes up to 5 MiB, `@path` up to 3.75 MiB. Images are not resized, and one over a limit is replaced by a note naming the limit. `@path` cannot name a path with spaces.
