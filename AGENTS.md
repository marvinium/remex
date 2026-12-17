# Remex development guide

Remex is an opinionated, minimal terminal coding agent in Rust: chosen defaults, almost no configuration, and two extension axes, skills and MCP. It owns its whole stack, from the wire to the tools, and speaks only the OpenAI Responses API. It is a wingman: a lead agent tasks it with one scoped job. As in MUM-T, a strong lead plans, decides, and verifies, while many fast, cheap Remex wingmen execute. DeepSeek's Super-agent splits the other way, a light lead and strong wingmen. Its one contract, a line console in a Rex terminal reporting through OSC 7501 and OSC 7577, holds no orchestrator-specific code. The reference lives in `skills/remex/references/`, which the lead reads for its user; the website in `site/` is for people.

References: fx (github.com/vercel-labs/fx, Zig) for product shape; maki (tontinton/maki), smelt (leonardcser/smelt), goose (aaif-goose/goose), and uji (uji-labs/uji) for behaviour. They are cloned at `~/github.com/<owner>/<repo>`. Check claims about them against their source. When a rule is missing, take the simplest behaviour two of them share; copy no code.

## Invariants

**The defaults are the product.** A setting exists only if you can say why the user must change it; otherwise hardcode it. User state is plain text: `~/.config/remex/config.json`, `AGENTS.md`, `.agents/skills/`.

**As fast and as small as possible.** Weigh a feature by what it costs in time, memory, and bytes against what it gives.

**Everything earns its place.** Ask "what is lost if this goes?", not "is this useful?". One way to do each thing.

## Layout

One crate, three modules: `src/agent` (UI-free core), `src/cli` (the line console; the command line in `args.rs`), `src/startup.rs` (startup, worker, RSS, and binary-size measurement). `src/agent/responses/` encodes and decodes the wire with no I/O; `openai.rs` does the POST and the read loop. The core knows no UI concepts and reaches neither `cli` nor `startup`; `tests/module_boundaries.rs` asserts it. It also asserts that a module with submodules holds only `mod` and `use` lines.

Traps you hit without reading the code:

- **TLS uses ring.** If `reqwest` enables rustls's default features, aws-lc comes back. `backend_factory::install_tls_provider` must run before any reqwest client exists, or the first request panics.
- **Every request sends `store: false`.** Remex's `History` owns the conversation; the server keeps no copy.
- **The context window comes from the provider**, never a table or config: the `context_window` its `/models` states, then any smaller window an overflow error names. The model list comes only from the provider's `/models`.
- **Retries are bounded by time, not attempts**: back off within a 2-minute window, then stop. Retry waits must be interruptible. The stream timeout is 10 minutes because gateways send no heartbeat while the model thinks.
- **Every byte of a tool result is paid again each turn** until compacted.
- **Images go only into a user message's image part**, never into a tool result's content.
- **MCP server tools stay out of the request prefix**; only `capability_search` is in it, plus `mcp_call` when the config names a server. Connections are lazy: a server connects on its first call. Shell children call MCP tools through the session's socket with `"$REMEX" mcp_call`.
- **Move a blocking call into `spawn_blocking` when it is unbounded**, not when it is slow.

## Configuration

Strict JSON, user config only: a project's `.remex/config.json` or `.mcp.json` is ignored. Remex never writes it; the user, or their lead on request, edits it. Reading config executes nothing.

## Conventions

**Comments**: zero, in every file except `tests/fixtures/`, `Cargo.lock`, and `LICENSE` (`tests/no_comments.rs`). A file type with no scanner fails the gate; add a scanner. Knowledge goes into test names written as invariant sentences, identifiers, named constants, and file splits; any other "why" goes into the commit message. Names in on-disk or external formats (such as a session's JSONL records) need tests that pin the literal; round-trip tests miss renames.

**Language**: English everywhere: docs, identifiers, UI strings, errors, logs, commit messages.

**Docs**: `tests/doc_lint.rs` checks every `.md` for CJK, filler and history words, sentences over 30 words, and broken links. Docs describe the present; history goes into commit messages.

**Code**: new logic needs unit tests; prefer table-driven tests for pure functions.

**Commits**: `bash scripts/gates.sh` must pass (use `--quick` while iterating). CI only releases, on a pushed version tag; this script stays the authority for commits. Never commit automatically. A commit names no AI as an author: no `Co-Authored-By` trailer for a model or agent.

**Subagents**: `opus`, depth 1 (say "do not spawn subagents" in the prompt), at most 5 at once, disjoint file sets. No destructive git, no `cargo fmt`. They run only `gates.sh --quick` and filtered tests; the main session runs the full suite.

**Before saying "does not exist" or "all cleaned up"**, search again with synonyms, other casing, file types, and sources. Two parties running the same flawed command is not a cross-check.

### Byte-stable request prefix

Prompt caching matches prefixes, and a broken prefix is silent: cache hits drop to zero. The system prompt and tool definitions stay byte-identical on every turn: no timestamps or counters, no per-turn tool changes, no `description` that depends on runtime state. Per-turn content goes at the end of the user message, framed as `<remex:kind>` through `injection.rs`, which guarantees frame integrity, not injection defense. `tests/prefix_stability.rs` guards this; do not loosen it.

### System prompt

It names no tool; tool discipline lives in each tool's `description`. Skipped `AGENTS.md` files and skills are reported as `<remex:omitted …/>`.

### Wire

Output items go back as they came, so the request prefix stays byte-stable. A reply stores its items; a part with no item gets a canonical one when it is created.

## Permissions

There is no permission layer. Tool calls run as the user who started Remex. Limit what the model can touch from outside, with the OS or virtualization. The user's view is in `skills/remex/references/security.md`.

Only two things stay in process:

- **Secret redaction** in the tool loop (`redact_outcome`), the only entry into the model's context.
- **File tools refuse to read credential files**; `@path` references refuse them with a note, and grep skips them.

Anti-patterns:

- Prompts, red lines, allowlists, permission postures, or mode switches in process.
- Runtime write or network limits. Toolchains write caches outside the project and use non-HTTP networking; when blocked, the model mistakes the wall for a code bug and gets stuck.
- A second path into the model's context that bypasses redaction.

## Common commands

```sh
bash scripts/gates.sh              # full suite; --quick while iterating
cargo run                          # the console; export DEEPSEEK_API_KEY first
bash scripts/site.sh               # website into target/site
bash scripts/publish-site.sh       # build, then force-push target/site to gh-pages
git tag vX.Y.Z; git push origin main vX.Y.Z   # release; X.Y.Z is the Cargo.toml version
```
