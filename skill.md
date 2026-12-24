---
name: remex
description: The lead's skill for tasking Remex wingmen through Rex. Load it before you start, brief, steer, or collect a Remex wingman, or read its OUTCOME line or status. Also load it when your user asks to install, configure, or troubleshoot Remex, or on a Remex error.
---

# Remex wingmen: the lead's skill

Remex is a wingman, a terminal coding agent that does one scoped task per turn and stops. You are its lead, the coding agent your user runs: you plan, brief, answer, and verify. Drive it with `rex`, the command line of the Rex terminal you run in; Rex's own skill covers `rex` itself. `$REX_BLOCK` names your pane.

When your user asks you to install or set up Remex, follow [Set up Remex for your user](references/setup.md#set-up-remex-for-your-user).

## Launch

```sh
git worktree add ../repo-w1 -b w1
rex api call -s "$REX_BLOCK" session.new_block "$(jq -nc --arg cwd "$PWD/../repo-w1" \
  --arg label "w1@${REX_BLOCK: -6}" \
  --arg task "Fix the failing test in src/x.rs. Edit no other file. Prove it with cargo test." \
  '{flavor: "com.superlogical.terminal.shell", label: $label,
    options: {command: ["remex", $task], cwd: $cwd}}')"
```

- Give each wingman its own terminal and its own git worktree.
- Label it `NAME@LEAD`: a short name unique among your wingmen, then the last six characters of `$REX_BLOCK`. Run `echo "${REX_BLOCK: -6}"` once and write each label out in full. Below, `w1@3f9a2c` stands for one.
- The `@LEAD` part ties the wingman to you; see [Lifetime](#lifetime).
- The terminal is hidden: no tab shows it, and `rex block ls` lists it as `detached`. Your user does not see it unless you place it.
- The terminal closes when Remex exits, except after a failure within its first 250 ms, so a startup error stays readable.
- Put the task on the command line, and `cwd` as an absolute path.
- `--model provider/id` picks another model: put `"--model", "openai/gpt-5.1"` before `$task` in `command`.
- A wingman that exits at once hit a startup error; `rex capture -b w1@3f9a2c --trim` shows an `error:` line naming the fix. If the error names a key variable, see [Set a key](references/setup.md#set-a-key), or ask your user.

To let your user watch a wingman, place it beside your pane:

```sh
rex api call -s "$REX_BLOCK" session.move_block "$(jq -nc --arg a "$REX_BLOCK" \
  --arg b "$(rex block inspect w1@3f9a2c --json | jq -r .block.block_id)" '{block_id: $b, anchor_block_id: $a}')"
```

## What to hand a wingman

- Hand a wingman any task you can state with a check: triage one failure, search logs or code, write tests to a spec, a mechanical edit. Bulky reads stay in its context, not yours.
- Keep what needs your user's decision, a device, or someone's reply.
- Judge a wingman by its results, not its model's name: hand it one task, then check the result.
- The provider in your user's config is the one they chose for this. Ask once at setup whether it may receive their code, not per task.

## The brief

- State the task in one or two sentences, naming real files and commands.
- Fix the scope: what to edit and leave alone.
- Name the check that proves the task done, such as a test command.
- Ask for a long result as a file path.
- Say when installing is expected, as in a disposable container; otherwise the wingman installs nothing outside its directory.
- `@path` attaches a file: an image as an image, other files as text up to 32 KB or 2000 lines. Credential files such as `.env` get a note instead.
- Do not ask the wingman to report by sending you a message; that costs an extra model round. Collect with the wait below and `rex capture`.

## Outcomes

The final reply ends with one outcome line, kept in the printed reply.

| Line | Meaning | Do |
| --- | --- | --- |
| `OUTCOME done` | Finished and checked | Read the reply; rerun the check when it matters |
| `OUTCOME blocked <question>` | Needs a decision or a missing prerequisite | See [Blocked](#blocked) |
| `OUTCOME dropped <reason>` | Nothing needs to change | Nothing to collect; read the reason |

A colon or a dash may follow the word, as in `OUTCOME blocked: which format?`. When the last line is not a well-formed outcome line, Remex asks the model again in the same turn. Still without one, the outcome is `done`.

## Status

Remex reports its state through OSC 7501, which Rex reads. `rex block call -b w1@3f9a2c program_status` returns it as a record with `state`, `kind`, and `msg`, decoded. Do not guess the state from screen text.

| State | When | `msg` |
| --- | --- | --- |
| `idle` | Ready without a first task, or after an interrupt | None |
| `working` | A turn runs | None |
| `done` | A turn ended `done` or `dropped` | The reason for `dropped` |
| `blocked` with `kind` `question` | A turn ended `blocked` | The question |
| `error` | A turn failed | The error's first line |
| `clear` | The wingman exits; `program_status` holds no record and `rex block call -b w1@3f9a2c process` shows `last_exit` | None |

A send that lands as a turn ends runs as the next turn; the state is reported only after it.

## Wait, read, steer

Rex delivers no report: you wait for a wingman's state yourself. This waits until the wingman labelled in `$1` reports `done`, `blocked`, or `error`, exits, or its terminal closes, and prints one line:

```sh
wingman_wait() {
  while sleep 2; do
    p=$(rex block call -b "$1" process 2>/dev/null) || { echo closed; return; }
    e=$(printf '%s' "$p" | jq -r '.last_exit.exit_code // empty')
    [ -n "$e" ] && { echo "exited $e"; return; }
    rex block call -b "$1" program_status 2>/dev/null | jq -er '.records[]
      | select(.id == null and (.state == "done" or .state == "blocked" or .state == "error"))
      | [.state, .msg // empty] | join(" ")' && return
  done
}
wingman_wait w1@3f9a2c
```

It prints `done`, `blocked <question>`, `error <line>`, `exited <code>`, or `closed`. Define it in the same command that calls it, since shell state does not carry over between your commands. For several wingmen, run one wait per wingman in the background.

```sh
rex capture -b w1@3f9a2c --trim | tail -60
rex send -b w1@3f9a2c 'Also cover the empty input.' && rex send-key -b w1@3f9a2c enter
rex send-key -b w1@3f9a2c escape
rex block close w1@3f9a2c
```

- `rex capture` prints the screen and scrollback: one line per tool call, `[failed]` on a failure, then the final reply and outcome line.
- `rex send` types the message and `rex send-key enter` submits it. Keep a message on one line. Rex sends whatever the wingman's state; read the state first, and send only after the wingman has reported one.
- A send to a working wingman steers it: the model sees the message at its next step. Calls it has not started yet are skipped, so it can drop them. To an idle, done, or blocked wingman, it starts a turn with context kept. Call the wait after a send: its first check comes 2 seconds later, once the turn has started.
- `escape` presses `Esc`. The wingman stops the turn, reports `idle`, and keeps its context. If a steer is queued, it runs next and `idle` never comes.
- Once you accept a result, close the wingman's terminal with `rex block close`. Close every wingman you started before you stop.

## Lifetime

Your user's Rex config can load the Remex reaper; see [Wingmen and the panel](references/setup.md#wingmen-and-the-panel). With it, Rex closes your wingmen when you exit or your terminal closes. After a Rex server restart, it closes them unless you run again within 30 seconds.

- With the reaper, a wingman whose `@LEAD` part names no running lead is closed within a second of its launch.
- Without the reaper, a wingman you never close stays hidden and starts again after each restart.
- Before you launch, run `rex block ls`. A `detached` terminal that no running lead uses is a leftover; ask your user before you close one you did not start.
- Your user sees every wingman's state in the panel the same config adds.

## Blocked

You are a blocked wingman's user.

- Read the question from the wait's output, the outcome line in `rex capture`, or `msg` in `program_status`.
- Answer when your brief or your user's instructions settle it: `rex send -b w1@3f9a2c 'Accept ISO dates only.' && rex send-key -b w1@3f9a2c enter`. The answer starts a turn.
- Otherwise task it differently, or ask your user once, in one sentence.

## Recovery

- On network trouble, rate limits, or server faults, Remex retries for up to 2 minutes while reporting `working`. Then the turn fails with `still failing at the end of the recovery window`.
- After `error`, the wingman stays alive. Read why, then send a message to retry, or close it.
- When the Rex server restarts, every program in it ends. Rex starts a wingman again with `remex --resume ID` only when your user's Rex config trusts it; see [Program Resume](references/contract.md#program-resume). A resumed wingman carries on a turn the restart cut off, reporting `working`; otherwise it reports `idle`. It runs inside a shell, so when it exits its terminal stays at a prompt and the wait never returns; close it with `rex block close`.
- A crashed wingman's context is lost. For one that crashed, was closed, or failed again, task a new one in the same directory. Brief it to inspect the directory first with `git status` and `git log`, and not to repeat an action outside it, such as a push.

## References

Read one only when the task needs it.

- [Setup](references/setup.md): setting up Remex for your user, installing Remex and Rex, upgrading, keys, providers, the resume rule, the reaper and the panel.
- [Configuration](references/configuration.md): providers, models, skills, `AGENTS.md`, built-in tools, web access.
- [Contract details](references/contract.md): command line, exit codes, environment, console keys, Program Resume, context, images.
- [Security and privacy](references/security.md): what Remex reaches, where data goes, sandboxing.
- [Troubleshooting](references/troubleshooting.md): a wingman exits at once, keeps retrying, or ignores a setting.
