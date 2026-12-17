# Remex

**Coding wingmen for your coding agent.**

Remex is a small terminal coding agent written in Rust. Your lead agent plans and verifies; Remex wingmen each take one scoped task, several in parallel, and report back.

```sh
curl -fsSL https://remex.run/install.sh | sh
```

Then ask your coding agent to set up Remex and use Remex wingmen. It knows how, and it can answer your questions too.

Your lead can be Claude Code, Codex, Gemini CLI, or any agent that runs shell commands. If it loads no skills, tell it to read <https://remex.run/skill.md>.

[remex.run](https://remex.run) · [The lead's skill](skills/remex/SKILL.md) · [Security and privacy](skills/remex/references/security.md)

> Status: usable daily. macOS and modern terminals first.

## Development

```sh
cargo build --release
bash scripts/gates.sh   # every check; run before committing
bash scripts/site.sh    # the website into target/site
```

Conventions are in [AGENTS.md](AGENTS.md).
