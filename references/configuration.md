# Configuration

Read this when your user asks to change the provider, model, MCP servers, or project instructions, or a setting has no effect. Remex only reads the config file; your user edits it, or you do when they ask.

## Location and precedence

Built-in defaults, then `~/.config/remex/config.json`, then command-line flags; later layers win. A project's `.remex/config.json` and `.mcp.json` are never read. The file is strict JSON. A misspelled key is ignored with a warning, which `remex status` shows.

## All keys

| Key | Default | What it does |
| --- | --- | --- |
| `providers.<name>` | `deepseek` and `openai` | A named endpoint: `base_url` and an optional `api_key_env` |
| `model` | `deepseek`'s default model | `provider/model-id`, or a provider name alone |
| `mcp_servers.<name>` | None | An MCP server; see [MCP](#mcp) |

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

A skill holds a long procedure that only some tasks need. Skills, or symlinks to them, live in `<project>/.agents/skills/<name>/SKILL.md` and `~/.agents/skills/<name>/SKILL.md`; the project wins a name clash. Codex and OpenCode share these paths. The model sees home paths as `~/…`, which file tools accept.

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

## MCP

MCP servers give the model extra tools. Each is a local process that Remex starts and talks to over stdio. Add them under `mcp_servers` in `~/.config/remex/config.json`:

```json
{
  "mcp_servers": {
    "github": {
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-github"],
      "env": ["GITHUB_TOKEN"]
    }
  }
}
```

| Field | Purpose |
| --- | --- |
| `command` + `args` | Server launch command; `command` is required |
| `env` | Names of variables Remex passes from its environment, besides `PATH`, `HOME`, `LANG`, `LC_ALL`, `LOGNAME`, `SHELL`, `TERM`, `TMPDIR`, `TZ`, and `USER` |
| `cwd` | Working directory, relative to the project root |
| `tools` | Expose only these tools; default is all |

- Server names start with a lowercase letter or digit and hold only lowercase letters, digits, and `-`.
- Remex refuses to start on an invalid server entry.
- Remex ignores a repository's `.mcp.json`; copy its servers into the user config.
- A server connects on first use and gets 30 seconds to start. If it fails, the model gets the reason, and the next call to it tries again.
- A server that dies is restarted on the next call; a call it was running is not retried, because it may have run.
- Remex reads the server list at startup; a change takes effect in the next session.
- Shell commands reach the same tools: `"$REMEX" mcp_call <server> <tool> '<json>'` prints the result text, or exits non-zero with one error line. The model uses it to loop, page, or filter, so large results skip its context.
- The session serves these calls on an owner-only Unix socket in the temporary directory, named `remex-<pid>.sock`. Each `shell` command gets `REMEX` and `REMEX_MCP_SOCKET`. The socket is removed on exit.

Remote servers over HTTP, OAuth sign-in, and MCP resources, prompts, sampling, roots, and elicitation are not supported.

### Web search

Remex has no built-in web search or page fetch. Add a search provider's local MCP server; Exa, Tavily, Perplexity, and Brave publish one. The model can also fetch a page with `curl`. Adding several servers costs nothing at startup or per request.

## Built-in tools

The model has seven tools, plus `mcp_call` when an [MCP](#mcp) server is configured. The set is fixed for the session. The first message names the working directory.

| Tool | What it does |
| --- | --- |
| `read` | Reads a text file's lines as they are; the model sees an image file as an image |
| `write` | Writes a whole file in one step, keeping its permissions |
| `edit` | Replaces text in a file, several spans in one call |
| `shell` | Runs a shell command in the project root |
| `grep` | Searches file contents by regex |
| `glob` | Lists the files under a directory, optionally by glob |
| `capability_search` | Searches the available MCP tools and skills |
| `mcp_call` | Calls an MCP tool |

`glob` and `grep` skip git-ignored files, hidden paths, and `target` directories unless asked.

A `shell` command is stopped after 10 minutes unless the model sets a timeout. It has no terminal, so a program that prompts, such as `ssh` or `sudo`, fails. A background job must redirect its output, and it outlives Remex. `Esc` stops a long command, and the model gets the output so far. The command sees `AI_AGENT=remex`.
