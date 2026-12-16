# Security and privacy

Read this when someone asks what Remex can reach, where data goes, or how to sandbox it. It is written for the person who runs Remex as well as for the lead.

## Remex is not a security boundary

Remex never asks before it acts. Its tools run as you:

- File tools can read and write any path, except credential files.
- Shell commands can do anything you can, including reach localhost, internal networks, and cloud metadata addresses.

Repository files, web pages, and MCP results can carry instructions aimed at the model. For untrusted work, run Remex in the [OpenShell sandbox](#openshell-sandbox).

## Where your data goes

Conversations go only to the provider in use, and each key only to its own provider. MCP servers receive their tool arguments. Shell commands and MCP servers reach whatever hosts they target. Remex has no telemetry. A binary installed by the installer asks GitHub for the latest release at most once a day, sending only its version in the User-Agent; see [Upgrade](setup.md#upgrade).

## Secrets stay out of the context

- **Redaction**: before tool output reaches the model, the screen, or disk, Remex replaces the provider key and values of variables named like `KEY`, `TOKEN`, `SECRET`, or `PASSWORD`. Variables an MCP server's `env` lists are replaced too.
- **Token formats**: shell and MCP output also loses token formats such as JWTs, AWS and GitHub tokens, and private keys. A private key cut short is replaced through the end of the output. The text of an `@path` file is redacted like `read` output.
- **Environment**: shell commands inherit your full environment, so `gh` and `aws` work. A secret value in their output becomes `[REDACTED:env:NAME]`.
- **Credential files**: file tools refuse Remex's own config, `.env` but not `.env.example`, `*.pem`, `id_rsa`, and the like; `@path` references get a note instead, and `grep` skips them. `cat .env` in the shell still works, and unrecognized secrets in it reach the model.
- **Keys**: API keys live only in the environment variables named by `api_key_env`, read from Remex's environment or your login shell. Remex never writes them to a file.
- **Images skip redaction**: `@.env` is blocked, yet a screenshot of `.env` reaches the model unchanged.

## Local data

| What | Where |
| --- | --- |
| User config | `~/.config/remex/config.json` |
| Sessions | `~/.local/share/remex/sessions/`, one directory per project |
| Debug log | Written only when `REMEX_LOG` is set; keys are never logged |
| Upgrade check | `~/.local/state/remex/`, the time of the last check and a lock |

Each console start writes its own session file, `<id>.jsonl`, readable only by you, with tool output redacted. A session is an audit trail of what the model saw and did; Remex cannot resume or rewind it. These are plain files you can delete. Remex writes nothing into your project.

## OpenShell sandbox

In an [NVIDIA OpenShell](https://github.com/NVIDIA/OpenShell) sandbox set up as below, the key never enters the sandbox and goes only to the model endpoint. Only that endpoint is reachable until you allow more hosts. Writes are limited to the project, `/tmp`, and the sandbox home. Tested on macOS + Colima + OpenShell 0.1.4.

### Set up the sandbox

You need Docker (`brew install colima docker && colima start`) and a working Remex whose key is exported in your shell. Then run:

```sh
curl -fsSL https://raw.githubusercontent.com/marvinium/remex/main/scripts/sandbox.sh | sh
```

The script:

- Installs OpenShell if it is missing.
- Writes `~/.config/openshell/gateway.toml` and restarts the gateway. An existing file is left alone, and the script names the lines it lacks.
- Creates an OpenShell provider named `remex` from `remex status`. The key goes only to the host in `base_url`, even from `curl` inside the sandbox. A provider on this Mac, such as localhost, cannot work and is refused.
- Writes `policy.yaml` and `Dockerfile` in `~/.config/remex-sandbox/` once; they are yours to edit. Add your toolchains (cargo, go, node, …) to the Dockerfile's second stage. Its `ENV` line keeps the build within Colima's default 2 GiB of memory.
- Builds the image `remex-sandbox:local` from Remex's latest commit, and writes the launcher `~/.config/remex-sandbox/run`.

Rerun it to upgrade Remex or after switching providers.

The gateway settings mount the project live into the sandbox, `.git` included. Git hooks, `core.fsmonitor`, and project code changed there run as you on the host. Read the diff before running anything on the host.

`compatibility: hard_requirement` in the policy is mandatory: with the default `best_effort`, a kernel without Landlock runs with no file restrictions.

### Run the sandbox

Run `~/.config/remex-sandbox/run` in a project directory; arguments pass to `remex`, as in `~/.config/remex-sandbox/run "Run the tests"`. Your Remex config is mounted read-only. Each run starts a fresh sandbox. Sessions persist in a Docker volume per project, `remex-<dir-name>-<path-checksum>`; remove it with `docker volume rm`.

### Allow other hosts

Add rules to the end of `policy.yaml`; they apply on the next run. For a running session, find its name with `openshell sandbox list` and run `openshell policy set <sandbox-name> --policy ~/.config/remex-sandbox/policy.yaml --wait`. Example: read-only crates.io index.

```yaml
network_policies:
  crates:
    endpoints:
      - host: index.crates.io
        port: 443
        protocol: rest
        access: read-only
        enforcement: enforce
    binaries:
      - path: /usr/local/bin/remex
```

`enforcement: enforce` is mandatory: the default `audit` only logs and lets violations through.

The filesystem policy is fixed when the sandbox starts; changes apply on the next run. Toolchains that write caches outside the project hit that wall, and the model may misread it as a code bug.

### Sandbox troubleshooting

- Remex retries a blocked request for up to 2 minutes, so it looks stuck. Check the `DENIED` lines in `openshell logs <sandbox-name> --tail`.
- With Colima, keep the project under `$HOME`; other directories mount empty.
