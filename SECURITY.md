# Security policy

## Reporting a vulnerability

Use **Security → Report a vulnerability** if private reporting is enabled for the repository. If unavailable, ask for a monitored private contact without posting details. Keep sensitive material out of issues and pull requests.

Include the version, harness, expected and observed behavior and minimal redacted steps. Omit raw logs and run directories.

This is a pre-alpha project maintained by a small team. Reports are handled on a best-effort basis; we will acknowledge a report in the advisory thread and credit you in the fix unless you prefer otherwise.

## Supported versions

| Version | Supported |
|---|---|
| 0.0.x (`rhand --version` prints 0.0.5; Linux) | Yes: fixes land on the latest release only |
| anything older, or a modified build | No |

macOS and Windows are not supported in v0.0.5.

## Scope

rhand is a **local command-line tool**. It starts the agent CLIs you already have installed and logged in, as child processes of the user who runs it. It is not a server, a daemon, a sandbox or a credential manager, and it opens no network listener (`rhand mcp` speaks stdio to its parent; the `api` harness makes outbound HTTPS calls to the endpoint you configure).

In scope, for example:

- **The MCP permission ceiling.** `rhand mcp` refuses requests whose permissions exceed an operator-set ceiling (default `workspace-write`; only the operator raises it, with `--max-perms` or the user config, never a project `.rhand.toml`). A way for an MCP caller to run a harness above the ceiling through a channel rhand claims to close (preset `extra_args`, request or route env, persona, resolved permission mapping) is a vulnerability.
- **Process ownership.** Cancelling or reaping a process that is not provably the run's, or a run leaving its harness child running after its owner dies, where the documentation says it will not.
- **Secret handling.** Injected secrets (route `env_set`, request `env`) appearing in `request.json`, `result.json`, events or logs where the documentation says they are scrubbed or redacted; credentials written to disk; an untrusted project config (`./.rhand.toml`) taking effect without being trusted.
- **Billing guards** that report or allow a payer the documentation says they refuse (`--require-billing`, `RHAND_BILLING_GUARD=strict`).


Out of scope, by design:

- **Run directories are sensitive.** Recognized credentials are masked regardless of length, including in answers. Other injected values of at least eight bytes are scrubbed from covered logs and diagnostics but can remain in answers. Selected diagnostics also receive pattern filtering. Prompts, paths, ambient data, native logs, exports and transcripts can still contain private material. Review any excerpt before sharing.
- **Native configuration is not bounded.** The permission ceiling constrains the flags rhand passes. A harness still reads its own config files in the working directory and home (for example allow rules in a project `.claude/settings.json`, a codex `config.toml`). For a hard bound, run the MCP server under an OS sandbox (container, separate user, read-only mounts).
- Vulnerabilities in the harnesses themselves (Claude Code, Codex, Gemini CLI, ...), in model providers, or in your own configuration, declared harnesses and routes (operator-written config is trusted).
- The limits already documented under "Known limits" in [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md). Reports that tighten them are welcome as ordinary issues unless they show a bypass the document does not describe.
