# Configuration

Read this when your user asks to change the provider, model, or project instructions, or a setting has no effect. Remex only reads the config file; your user edits it, or you do when they ask.

## Location and precedence

Built-in defaults, then `~/.config/remex/config.json`, then command-line flags; later layers win. A project's `.remex/config.json` is never read. The file is strict JSON. A misspelled key is ignored with a warning, which `remex status` shows.

## All keys

| Key | Default | What it does |
| --- | --- | --- |
| `providers.<name>` | `deepseek` and `openai` | A named endpoint: `base_url` and an optional `api_key_env` |
| `model` | `deepseek`'s default model | `provider/model-id`, or a provider name alone |

There is no config for themes, keys, commands, hooks, or plugins.

### Providers and gateways

An endpoint must serve the OpenAI Responses API (`<base_url>/responses`), as vLLM does; Chat Completions alone does not work. `curl <base_url>/responses` returning 404 means it lacks it.

```json
{
  "providers": {
    "openai": { "base_url": "https://gw.example.com/v1" },
    "gw": { "base_url": "https://gw.example.com/v1", "api_key_env": "GW_TOKEN" },
    "local": { "base_url": "http://localhost:8000/v1" }
  },
  "model": "gw/Qwen/Qwen3"
}
```

- A new provider needs `base_url`. `api_key_env` names the variable holding its key; `local` has none, so it gets no key. A key goes only to its own provider's `base_url`.
- A built-in provider you write overrides only the fields it sets: above, `openai` keeps reading `OPENAI_API_KEY`. Overriding `base_url` drops its default model.
- Names use letters, digits, `_`, and `-`.

### Model

The provider name ends at the first `/`: `gw/Qwen/Qwen3` is `Qwen/Qwen3` on `gw`. `--model` takes the same form. A provider you add has no default model; named alone, it uses the single model it serves. If it serves several, Remex fails and lists the ids to choose from.

## AGENTS.md and skills

`AGENTS.md` holds short project instructions the model always needs, such as how to build and test and what to leave alone. Remex reads every `AGENTS.md` from the current directory up to the nearest directory holding `.git`, else `$HOME` or the filesystem root. The closest wins on a conflict. Files over 32 KB are truncated, and the model is told about truncated or unreadable files.

A skill holds a long procedure that only some tasks need. Each skill, or a symlink to it, is a `<name>/SKILL.md` in one of four directories. When a name repeats, the first directory listed wins:

1. `<project>/.agents/skills`
2. `<project>/.claude/skills`
3. `~/.agents/skills`
4. `~/.claude/skills`

Codex and OpenCode share the `.agents` paths, and Claude Code the `.claude` ones. Remex skips the skill named `remex`, which is written for the lead. The model is told of a skill that lost to a different one; identical copies go unreported. The model sees home paths as `~/…`, which file tools accept.

```markdown
---
name: release
description: Cut a new release by bumping the version, tagging it, and generating the changelog
---

1. Set the version in Cargo.toml to the new version number
2. Run bash scripts/gates.sh; every gate must pass
```

`name` and `description` are both required. The model sees each skill's `description` and opens its `SKILL.md` when a task matches, so say when to use it.

Remex reads `AGENTS.md` files and skills once at startup; a change takes effect in the next session.

## Built-in tools

The model has seven tools, fixed for the session. The first message names the working directory.

| Tool | What it does |
| --- | --- |
| `read` | Reads a text file's lines as they are; the model sees an image file as an image |
| `write` | Writes a whole file in one step, keeping its permissions |
| `edit` | Replaces text in a file, several spans in one call |
| `shell` | Runs a shell command in the project root |
| `grep` | Searches file contents by regex |
| `glob` | Lists the files under a directory, optionally by glob |
| `capability_search` | Searches the available skills |

`glob` and `grep` skip git-ignored files, hidden paths, and `target` directories unless asked.

A `shell` command is stopped after 10 minutes unless the model sets a timeout. It has no terminal, so a program that prompts, such as `ssh` or `sudo`, fails. A background job must redirect its output, and it outlives Remex. `Esc` stops a long command, and the model gets the output so far. The command sees `AI_AGENT=remex`.

### Web and external services

Remex has no built-in web search or page fetch. The model fetches a page with `curl`, and can call a search provider's HTTP API or command-line tool from the shell.

Remex has no MCP client; reach a service through its command-line tool or HTTP API from the shell, and add a skill that teaches the model how.
