# rhand: AGENTS.md

Instructions for AI coding agents (and humans) working in this repository. `CLAUDE.md` is a symlink to this file. For the human contribution guide see [CONTRIBUTING.md](CONTRIBUTING.md); for the contracts see [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

rhand runs any coding-agent CLI you already have installed (Claude Code, Codex, agy ACP for Gemini, Cursor, Muse Code, any CLI you declare in TOML) or a plain API endpoint through one interface: one command surface, one `RunResult` shape, one event stream. It is built for agents calling agents, so output is structured and every error says how to fix it. It does not proxy credentials or spoof clients.

## 1. Boot order

1. [README.md](README.md): what rhand is and what has actually been run for real.
2. [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md): crate boundaries, status semantics (the honesty core), CLI contract, env.
3. [docs/HARNESSES.md](docs/HARNESSES.md): per-harness evidence, what is live-verified and what is not.
4. [docs/GOTCHAS.md](docs/GOTCHAS.md): traps already hit.
5. Writing or changing an adapter: [docs/adapters/WRITING-AN-ADAPTER.md](docs/adapters/WRITING-AN-ADAPTER.md) and [docs/adapters/generic.md](docs/adapters/generic.md).

## 2. Build and test

Rust edition 2021, MSRV **1.88**. Linux only for now (the runtime uses `prctl`, `pidfd` and `/proc`); it does not build on macOS or Windows yet.

```sh
cargo build --workspace
cargo test --workspace                                     # hermetic default suite
cargo test -p <crate>                                      # while iterating
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all --check
```

Run clippy and fmt before you propose a change; CI runs all four plus an MSRV check. If disk is tight, point `CARGO_TARGET_DIR` at a dedicated directory, and never share one target directory between different source trees (a worktree, an unpacked archive): fingerprints collide and stale artifacts look fresh.

## 3. Tests: real over mock

A test earns its place by exercising the real thing: real local processes, real signals, real files, replay of real captures. A mock is a last resort and needs a one-line comment saying why the behavior cannot be produced for real on demand (provider-side failures, native line shapes you cannot reproduce). Do not cite a test count as evidence unless it is split into real and mock.

- **Default suite** (`cargo test --workspace`): hermetic. It needs no installed harness, no network and no credentials. `RHAND_LIVE` is unset, so live rows do not run.
- **Replay tests** feed a real capture from `fixtures/<harness>/*.ndjson` through the parser. `synthetic-*` fixtures are hand-written for failure shapes that cannot be captured on demand and say so in `fixtures/<harness>/README.md`.
- **`rhand-mock`** (`crates/rhand-cli/src/bin/rhand-mock.rs`) is a fake harness driven by `RHAND_MOCK_SCENARIO`, used through the `RHAND_<HARNESS>_BIN` overrides. The shared E2E helpers in `crates/rhand-cli/tests/common/mod.rs` give each command a temp `RHAND_HOME`, `RHAND_NO_USER_CONFIG=1`, and clear every ambient `RHAND_*` variable so the suite stays hermetic even when run from inside an rhand run.
- **Live tests** need real installed, authenticated CLIs or native stores. They are `#[ignore]`d and fail loudly if forced without `RHAND_LIVE=1`:
  - `free_*` rows need the real CLI or store but spend no model calls.
  - `paid_*` rows spend real calls. Use the cheapest model and a tiny prompt.

  ```sh
  RHAND_LIVE=1 cargo test --workspace -- --ignored free_                  # installed tools, no model calls
  RHAND_LIVE=1 cargo test -p rhand-cli --test e2e_live -- --ignored paid_claude_persona   # one row
  ```

  Rows append JSON to `$RHAND_LIVE_REPORT` (default `.tmp/live-report.ndjson`). The API fixture recorder is outside this gate (`crates/rhand-api/tests/live.rs`).
- New live-test rows start with `common::require_live("<row name>")`.

## 4. Crate map

| Crate | Role |
|---|---|
| `rhand-core` | **Frozen contract**: `RunRequest`, `RunResult`, `Event`, `Failure`, `Usage`, `SessionRef`, `Transcript`; the `Harness`, `StreamParser`, `SessionReader` traits; registry; errors. |
| `rhand-config` | Layered TOML config: presets (`-c`), model aliases (`-m`), routes, personas (`-a`), declarative harness tables; resolution with provenance. |
| `rhand-runtime` | Run store, process supervisor (`supervisor::execute` is the only spawner), detached runs, status/wait/cancel. Linux process ownership lives here. |
| `rhand-claude`, `rhand-codex`, `rhand-agy`, `rhand-gemini` (historical), `rhand-cursor`, `rhand-muse` | Harness adapters: manifest and command (`lib.rs`), stream parser (`parse.rs`), session reader (`sessions.rs`). Pure; they never spawn processes. |
| `rhand-api` | The `api` harness: Anthropic Messages and OpenAI-compatible endpoints, run as a hidden `rhand __api` child. |
| `rhand-generic` | Declarative harness from a `[harnesses.<id>]` TOML table. |
| `rhand-export` | Transcript exporters (Markdown, UAS JSONL). Library only. |
| `rhand-mcp` | MCP stdio server over the runtime. |
| `rhand-cli` | The `rhand` binary and the `rhand-mock` test binary, plus the E2E tests in `tests/`. |

## 5. Rules of the repo

- **`rhand-core` is a frozen contract.** Additive changes only (a new optional field, a new enum variant). Never rename or remove. Explain any change to it in the pull request description, with the reason.
- **Fixtures first** for any adapter work: capture a real stream from the real CLI into `fixtures/<harness>/`, record the harness version and capture command in that directory's README, write the replay test, and only then mark a capability `Supported`, citing the fixture that proves it. A capability with no evidence is reported `unverified`, never `supported`.
- **Honesty core.** A run `succeeded` only with terminal evidence from the harness; a parser that cannot prove success must not report it. Do not manufacture values (model names, usage, exit codes) the harness did not give.
- **Fail loud.** Errors are typed and say how to fix the problem. No silent fallbacks, no swallowed errors.
- **Fixtures are sanitized.** No home paths, hostnames, account names, installed-tool inventories, tokens or personal data in anything you commit. Rewrite such content in place and keep the line numbers stable, because tests assert `stdout.native:<line>` positions.
- **Dependencies:** stay within the root `[workspace.dependencies]` unless a new one is truly needed; add it there.
- **Do not chase tiny edge cases.** Prove the main path, note the edge in the pull request or an issue, move on.
- **Security-sensitive areas** (permission ceilings, process ownership, redaction, the `api` harness, MCP passthrough) need a test that attacks the property, not only one that exercises the happy path.

## 6. Commits and pull requests

- Small, focused commits with an imperative subject (`claude: classify rate limit from stderr`).
- Stage files by name. Never `git add -A`. Never commit `.env*`, credentials, or unsanitized session captures.
- Tests, clippy and fmt pass before you push.
- By contributing you agree your work is licensed `MIT OR Apache-2.0`, the same as the project.
