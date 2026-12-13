# Provenance and credits

rhand is a clean-room Rust implementation. A line-level comparison against the upstream sources we could recover found no copied third-party text, and one spot of derived reasoning (credited below and in the code). This page credits the projects whose ideas, contracts and hard-won gotchas shaped rhand.

Limit of that claim: it covers the upstream files we could recover. Some upstream code (harness adapters, parts of t3code's Claude adapter) could not be diffed, so for those it rests on the language gap (TypeScript, Go and Python upstream, Rust here) and on how rhand's code is structured.

## Author's earlier tool

rhand's product intent (subscription-or-refuse billing, no caller widening authority, native parity, the `-c`/`-a` call shape) and several data tables come from the author's earlier private Python tool. Copied from it, and noted in code comments: the Claude billing-sensitive and parent-session environment variable name lists (re-verified against the installed binary), and the MiniMax and Kimi endpoint and context-window values in `crates/rhand-config/defaults.toml`.

## Upstream projects

| Project | License | What rhand borrowed |
|---|---|---|
| [claude-agent-sdk-python](https://github.com/anthropics/claude-agent-sdk-python) | MIT | Derived reasoning: the `--opt=value` flag form so a value is never parsed as a flag (`crates/rhand-claude/src/lib.rs`). Facts about Claude Code's on-disk project-directory naming (`crates/rhand-claude/src/sessions.rs`). Surfacing `permission_denials` and `terminal_reason`; stripping `CLAUDECODE` from the child environment. No code copied. |
| [t3code](https://github.com/pingdotgg/t3code) | MIT | Ideas and wire facts: the failure-text redaction threat list (`crates/rhand-runtime/src/redact.rs`), the `rate_limit_event` `resetsAt` (epoch seconds) and `system/api_retry` frame shapes (used to build synthetic fixtures), orphan-reap identity checks. Independent implementation. |
| [zag](https://github.com/niclaslindstedt/zag) | MIT | Ideas: the embedded agent guide (`rhand guide`), the Gemini quota-exceeded wording used in a synthetic fixture. Rejected designs also informed what rhand does not do (provider auto-fallback). |
| [OpenAI Codex](https://github.com/openai/codex) | Apache-2.0 | The `codex exec --json` event vocabulary (`thread.started`, `turn.completed`, `item.*`) is the wire format rhand parses (`crates/rhand-codex/src/parse.rs`). Referenced for the format only; rhand parses `serde_json::Value` and mirrors no upstream structs. |
| pi-mono | MIT | The idea of a context-overflow classifier with a negative list (`crates/rhand-api/src/parse.rs`). The phrase table is rhand's own and differs. |
| harness | not verified | Ideas: flag-injection hardening, first-event and idle watchdogs, bounded line capture, a shared scenario matrix for adapter tests. |
| [coder/agentapi](https://github.com/coder/agentapi) | MIT | Studied as a design contrast (screen-diff and blanket permission approval were rejected). |
| agentminutes | MIT | Per-line source accounting and keeping raw input; rhand's design is parallel, not a lift. |
| agentsview | MIT | Cached-token conventions, noted independently. |
| GitHub agentic-workflow Universal Agent Session (UAS) spec | MIT (repository) | The canonical-event JSONL export format in `crates/rhand-export`. rhand does not claim conformance. |

"MIT" and "Apache-2.0" are the upstream licenses as recorded in the project's own study notes; check each repository for its current license text. Where the license column says "not verified" or no link is given, we have not confirmed it.

## Positioning references

acpx, agent-mux, Headless CLI, unified-cli, CLIProxyAPI and session-migrate were read for positioning only; no code, fixtures or tables came from them.

## Spec and format credits

- Claude Code's session store layout and stream-json output, and Codex's rollout and exec JSON formats, are the vendors' formats. rhand reads them natively.
- Model-provider API shapes (OpenAI-compatible and Anthropic-compatible endpoints) are the providers' own.

If you maintain one of these projects and want the credit changed, please open an issue.
