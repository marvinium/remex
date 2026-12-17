# Troubleshooting

Read this when a wingman exits at once, retries for long, or a setting seems to have no effect. Start with `remex status`, run in the wingman's directory.

## A wingman that exited at once

A wingman that exits at once hit a startup or usage error before its first turn. `rex capture -b w1@3f9a2c --trim` shows the `error:` line; its exit code is in [Exit codes](contract.md#exit-codes).

| The error line | Do |
| --- | --- |
| `no API key found in NAME` | Ask your user to set `NAME`; see [Set a key](setup.md#set-a-key) |
| Names the config file or a key in it | Ask your user to fix the file; see [Location and precedence](configuration.md#location-and-precedence) |
| Refuses to start, naming `mcp_servers` | Ask your user to fix the entry; see [MCP](configuration.md#mcp) |
| Says the endpoint serves several models and lists their ids | Pass `--model provider/id`, or have your user set `model`; see [Model](configuration.md#model) |
| `Remex needs a terminal on stdin` | Launch it in a Rex terminal, as the skill's Launch section shows, not through a pipe |

## Rex

| Problem | Do |
| --- | --- |
| `rex` is not found | Rex is missing, or this is not a Rex terminal; see [Run the lead in Rex](setup.md#run-the-lead-in-rex) |
| A `rex` command cannot find `w1@3f9a2c` | Run `rex block ls`; the terminal was closed, or another session holds it |
| A wingman's terminal closes within a second of its launch | The reaper found no running lead for its label: `@LEAD` must be the last six characters of your `$REX_BLOCK`; see [Wingmen and the panel](setup.md#wingmen-and-the-panel) |
| The wingman's terminal closed before you read it | Remex exited after its first 250 ms, such as on a crash. Task a new one with `exit: {on_completion: false}` in `options` to keep its terminal |
| A wait never returns | Read `rex block call -b w1@3f9a2c program_status`; `working` means the turn still runs, and `idle` means it was interrupted |
| A wingman reports `working` right after a Rex restart | It carries on the turn the restart cut off; wait for it as usual. See [Program Resume](contract.md#program-resume) |
| Wingmen are gone after a Rex restart | Add the trust rule in [Resume after a Rex restart](setup.md#resume-after-a-rex-restart) |
| A wingman came back as a shell | `remex` is not on the login shell's PATH, or `rex config check` lists no `remex` rule |

## Stuck on Retrying

On network trouble, rate limits, or server faults, Remex retries for up to 2 minutes from the first failure. Then it reports `still failing at the end of the recovery window` and the last cause.

The first retry note, and each one whose cause changes, names that cause: the status and body, or the network error. `Esc` stops it at any time. Once the network is back, send another message to continue.

## Debug log

```sh
env REMEX_LOG=/tmp/remex.log remex
```

The log is append-only.

## Other common problems

| Problem | Where the answer is |
| --- | --- |
| A self-hosted gateway returns 404 or asks for a model | [Providers and gateways](configuration.md#providers-and-gateways) |
| A config key has no effect | [Location and precedence](configuration.md#location-and-precedence) |
| A changed `AGENTS.md`, skill, or MCP server has no effect | [AGENTS.md and skills](configuration.md#agentsmd-and-skills) |
| The model cannot read `.env` | [Secrets stay out of the context](security.md#secrets-stay-out-of-the-context) |
| A sandboxed wingman looks stuck | [Sandbox troubleshooting](security.md#sandbox-troubleshooting) |
