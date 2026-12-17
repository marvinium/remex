# Setup

Read this when your user asks to install, upgrade, or set up Remex, or a wingman names a missing key. Getting a key and installing the Rex app are your user's steps: relay them. You write the config files when your user asks you to set up Remex.

## Set up Remex for your user

Follow these steps when your user asks you to install, set up, or configure Remex. They may name a gateway URL and the variable holding its key.

1. Run `remex status`. If `remex` is not found, run the [install](#install) line, then `~/.local/bin/remex status`.
2. **Provider.** The default, DeepSeek, needs only `DEEPSEEK_API_KEY`; go to step 3. For a gateway, add a provider to `~/.config/remex/config.json` and set `model` to it. This creates the file if missing and keeps every other key:

   ```sh
   f=~/.config/remex/config.json
   mkdir -p ~/.config/remex && { [ -s "$f" ] || echo '{}' > "$f"; }
   jq '.providers.gw = {base_url: "https://gw.example.com/v1", api_key_env: "GW_API_KEY"}
     | .model = "gw/MODEL_ID"' "$f" > "$f.new" && cat "$f.new" > "$f" && rm "$f.new"
   ```

   Put in the URL, variable, and model id your user names, under a short provider name. If they name no model, ask which one; the gateway's `/models` lists the ids. The gateway must serve the Responses API; see [Providers and gateways](configuration.md#providers-and-gateways).

   Wingmen send their task, the files they read, and tool output to this provider. Ask your user once whether it may receive their code and logs, and keep the answer in your own memory, so you do not ask again per task.
3. **Key.** Never ask for, read, print, or write a key's value, and never put one in the config. If `remex status` shows the api key as `not found`, tell your user which variable to set and where; see [Set a key](#set-a-key).
4. **Rex.** If `rex` is not found, ask your user to install the Rex app; see [Run the lead in Rex](#run-the-lead-in-rex). Otherwise run `rex skill setup`.
5. **Rex config.** Run `rex config check`; its report names the config file, `$REX_CONFIG` or `~/.config/rex/init.lua`. Append each of these lines that the file lacks, and leave every other line alone:

   ```lua
   rex.set("resume.trust.remex", { command = { "remex", "--resume", rex.match.id } })
   dofile(os.getenv("HOME") .. "/.claude/skills/remex/rex/config.lua")
   rex.bind("shift+cmd+e", "remex_panel")
   ```

   The `dofile` path names the `rex` directory beside this skill's `SKILL.md`; `ls -d ~/.*/skills/remex ~/.config/opencode/skills/remex 2>/dev/null` lists the installed copies. If the file binds `shift+cmd+e` already, pick a free key. Then run `rex config reload` and `rex config check`.
6. **Verify.** `remex status` shows the intended provider and model and a key source. `rex config check` reports no error and lists `remex` under the resume rules. Tell your user in a few lines what you set, quote the lines you added to their Rex config, and name what is left for them.

## Install

On macOS:

```sh
curl -fsSL https://remex.run/install.sh | sh
```

It installs `remex` in `~/.local/bin`. It puts the `remex` skill in the skills directory of each agent whose home, such as `~/.codex`, exists:

| Agent | Skills directory |
| --- | --- |
| Claude Code | `~/.claude/skills` |
| Codex | `~/.codex/skills` |
| Gemini CLI | `~/.gemini/skills` |
| Copilot CLI | `~/.copilot/skills` |
| OpenCode | `~/.config/opencode/skills` |
| Shared | `~/.agents/skills` |

When none of these homes exists, it creates `~/.agents/skills`, which Gemini CLI, OpenCode, and Copilot CLI also read. An agent that loads no skills can read https://remex.run/skill.md instead.

Elsewhere, run `cargo install --git https://github.com/marvinium/remex`.

When `rex` is on PATH, the installer also runs `rex skill setup`, which installs Rex's own skill and a session hook into agents such as Claude Code and Codex. Without it, the installer prints where to get Rex; see [Run the lead in Rex](#run-the-lead-in-rex).

## Upgrade

A binary the installer put at `~/.local/bin/remex` upgrades itself. At most once a day, a console start checks GitHub in the background for a newer release. It verifies the archive's sha256, then replaces the binary and each `remex` skill directory that already exists in those skills directories. The next start runs the new version. Rex and its skill are left alone.

`REMEX_AUTO_UPGRADE=0` turns it off; Remex also asks the login shell for it, as for a key. `remex status` shows whether it is on and why. Copies from `cargo install` never upgrade themselves: rerun the install command.

## Providers and default models

| Provider | Default model | Key environment variable |
| --- | --- | --- |
| `deepseek` (default) | `deepseek-flash` | `DEEPSEEK_API_KEY` |
| `openai` | `gpt-5.1` | `OPENAI_API_KEY` |

To use another, set `model` in `~/.config/remex/config.json`, as in `{ "model": "openai/gpt-5.1" }`, or pass `--model openai/gpt-5.1` for one run. For a self-hosted gateway or a local model, see [Providers and gateways](configuration.md#providers-and-gateways).

## Set a key

Getting a key from the provider and setting it are your user's steps. In zsh, they export it in `~/.zprofile`, which every wingman reads:

```sh
export DEEPSEEK_API_KEY=sk-...
```

In fish, they run `set -Ux DEEPSEEK_API_KEY sk-...` once.

Without the variable, Remex asks the login shell once at startup, through `$SHELL -l -i -c 'printenv NAME'`, which reads a terminal's startup files. So the key reaches a wingman even when the shell that started it never read `~/.zshrc`.

That lookup costs each wingman start about 0.1 s. Rex starts each wingman through the user's login shell, which reads `~/.zshenv` and `~/.zprofile` but not `~/.zshrc`. When `remex status`, run in your Rex terminal, shows the key source `login-shell:NAME`, every wingman pays it. Ask your user to move the export to `~/.zprofile`; fish's `set -Ux` already reaches every wingman.

**A key never goes in the config file.** Without one, Remex exits at startup and names the variable to set.

## Check the setup

```sh
remex status
```

It prints the provider, its `base_url`, the model, the key source (never the value), the workspace, and every config warning. `--json` prints one line of JSON instead.

## Run the lead in Rex

Remex runs in [Rex](https://www.superlogical.com/rex/docs), a terminal multiplexer whose `rex` command lets you start, read, and steer wingmen. Installing the Rex app is your user's step, on macOS:

1. Install the Rex app from https://blob.superlogical.com/download/rex-app/stable/latest.dmg. The `rex` command ships inside the app and is on PATH in Rex terminals.
2. In a Rex terminal, run `rex skill setup` once. It installs Rex's skill, and a hook that tells the agent which Rex session and pane it runs in.
3. Start the lead in a Rex terminal, as in `claude` or `codex`.

Then task each wingman with one `rex api call` line, as the skill's Launch section shows.

## Resume after a Rex restart

When the Rex server restarts, every program in it ends. Rex starts a program again only from a resume command that a trust rule in the user's Rex config accepts, and Rex ships no rule for Remex. [Set up Remex for your user](#set-up-remex-for-your-user) adds one to `~/.config/rex/init.lua`, or the file `REX_CONFIG` names:

```lua
rex.set("resume.trust.remex", { command = { "remex", "--resume", rex.match.id } })
```

`rex config check` lists `remex` under the resume rules in force. Rex runs the command through the user's login shell, so `remex` must be on that shell's PATH. See [Program Resume](contract.md#program-resume) and Rex's [resume rules](https://www.superlogical.com/rex/docs/customize/resume-rules).

## Wingmen and the panel

Rex ties no terminal to another, so the skill ships Lua for Rex in its `rex` directory. Two lines in `~/.config/rex/init.lua` load it, followed by `rex config reload`; setup adds them:

```lua
dofile(os.getenv("HOME") .. "/.claude/skills/remex/rex/config.lua")
rex.bind("shift+cmd+e", "remex_panel")
```

The path names the `remex` skill in the skills directory the installer reported, such as `~/.agents/skills` when Claude Code is absent. Any free key works in place of `shift+cmd+e`.

The reaper starts each time the config loads, unless one already runs, and ends with the Rex server. It acts on wingmen labelled `NAME@LEAD`, where `LEAD` is the last six characters of the lead's `REX_BLOCK`:

- A lead counts as running while an agent that reports its status to Rex, such as Claude Code or Codex, runs in its terminal. A lead whose agent reports none loses its wingmen at once; label those without `@LEAD`.
- When that program exits or the lead's terminal closes, the reaper closes the lead's wingmen within a second.
- After a Rex server restart, it waits 30 seconds for leads to resume, then closes the wingmen whose lead is not running.

The key, or **Remex Wingmen** in the command palette, shows or hides a panel down the right edge of the focused window, without moving focus. A zoomed pane keeps its zoom and hides the panel until the zoom ends. The panel lists every lead with its wingman count and the count per state. Each wingman's row shows its name, state, the first line of its message, and how long it has held that state.

The state is `working`, `idle`, `done`, `blocked`, or `error` as reported, `starting` before the first report, or `exited`. A hidden terminal that reports as Remex without a `@LEAD` label is listed under `no lead`.
