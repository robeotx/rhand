# rhand

Run a coding agent, save its run ID and recover the result from another terminal.
The same JSON tells you how a turn ended, which model was selected or served,
and what evidence supports the billing claim. Linux only, pre-alpha.

## Install from source

From a reviewed checkout with Rust 1.88 or newer and a Linux C toolchain,
install the CLI. Selecting the binary excludes the test double.

```sh
git clone https://github.com/robeotx/rhand.git
cd rhand
cargo install --locked --path crates/rhand-cli --bin rhand
rhand --version
rhand --help
```

### Try the readers offline

From the checkout root, read two sample sessions without logging in or
calling a model. Omit the pipe to see the full JSON without `jq`.

```sh
rhand sessions show -H codex fixtures/codex/sessions/rollout-sanitized.jsonl --format json |
  jq '{stats,event_count:(.events|length)}'
rhand sessions show -H claude fixtures/claude/sessions/tool-use-session.jsonl --format json |
  jq '{stats,event_count:(.events|length)}'
```

Expect 23 lines, nine events and zero unknowns for Codex. The Claude file has
13 lines, eight events and one unknown. Metadata can yield no events, and
one line can yield several. Try `--format uas` to see the `rhand.unknown`
and `rhand.read_stats` extensions.

## Preview a run

Install and sign in to your chosen native CLI. In a trusted Git repository,
preview a Codex request with a subscription requirement.

```sh
rhand describe -m sol --route codex-chatgpt --require-billing subscription
```

Check `admission`, `checks`, `invocation` and `route`. Check stderr first if the plan is absent. Argument and configuration errors such as an unset provider key can exit 2 before emitting JSON. A missing CLI gives
`binary_found=false` and exit 2. Install it or set `RHAND_CODEX_BIN` to its
executable. Preview can run a local sandbox probe. It cannot establish
entitlement or who will actually pay.

- CLI defaults are Claude and `--perms native`, leaving native authority
  unchanged. Codex understands read-only but can refuse admission for
  unverified MCP isolation. Workspace-write can pass with an unverified
  sandbox. Avoid broadening access to retry a refusal.
- Claude sessions use a session-specific Stop hook in `--settings` for
  attribution. Conflicting settings or session flags can produce
  `provenance_conflict`. See [the conflicts](docs/ARCHITECTURE.md#3b-hosted-mode).
- Google execution uses agy ACP. agy without a model uses Hydrogen high.
  Only unrestricted `--perms yolo` is supported. The historical
  Gemini CLI reader remains available. Cursor lacks live verification.
- `rhand list models`, `list presets` and `list routes` show active names.
  JSON retains retired entries. Explicit retired names return migration
  advice. See [harness evidence](docs/HARNESSES.md).
- `rhand call describe --provider NAME -m MODEL` previews a direct API
  request. Configure the route and key first. A `call` can incur charges.

### Launch only when authorized

This step uses your login and can consume quota. Save the ID. Detached exit
0 means the supervisor is ready. Even a locally refused plan can yield a
handle that later settles as failed.

```sh
id=$(rhand run -m sol --route codex-chatgpt --require-billing subscription --detach "Reply with OK") || exit $?
rhand wait "$id" --json
rhand result "$id" | jq '{status,evidence,model,failure_class:.failure.class,
  billing:.route.effective_billing,basis:.route.billing_basis}'
```

Built-in success requires terminal evidence. A declared text adapter can
explicitly accept exit 0 with usable text, identified in `evidence` and
`warnings`. Inspect the deliverable separately. Never fill `served` from
`selected`. Two abbreviated earlier live results illustrate the difference.

| Harness | Status and evidence | Model evidence | Billing and basis |
|---|---|---|---|
| Muse | succeeded, turn completed | served `muse-ember-1.1` | payg, declared + evidence |
| agy | succeeded, ACP prompt reply | selected `gemini-4-hydrogen-high`, serving unverified | subscription, declared only |

Effective billing `unknown` under a requirement fails the run. A route
declaration alone can satisfy the check. The footer flags `billing declared only`.
Conflicting evidence can stop launch or arrive after work has incurred costs.
The guard groups payg and API credits as metered.

For agy, only after independently confirming your plan, you can declare it
in `~/.config/rhand/config.toml`. This optional route is operator supplied.

```toml
[routes.agy-subscription]
harness = "agy"
billing = "subscription"
env_unset = ["GEMINI_API_KEY", "GOOGLE_API_KEY", "GOOGLE_GENAI_USE_VERTEXAI"]
```

## Recover or continue

An invocation error may produce no ID. For a settled failure inspect
`failure.class` and `failure.native_code`. A wait timeout leaves the worker
running. Keep its ID. After cancellation check the terminal record before
retrying work that may already have had side effects. A notification can
fail after the result is durable. Do not relaunch just to repeat the hook.

With several IDs `rhand wait` returns the first settled result. To collect
all of them use `for id in "$@"; do rhand wait "$id" --json; done` in a shell
script with IDs as arguments. A `send --wait` receipt establishes message
progress only. Use `wait` for run completion.

`rhand run --resume-run RUN_ID "new prompt"` continues a managed run.
The newest matching receipt controls resume advice. Missing or historical-only
context leaves the ceiling unverified. An older count or price cannot stand in
for that turn. See [resume policy](docs/ARCHITECTURE.md#resume-policy-continuity-and-managed-writer-admission).

## Automation and privacy

`rhand guide` includes examples. `rhand schema NAME` accepts `run-result`,
`event`, `run-state`, `transcript`, `message`, `wait-condition`, `wait-event`
and `usage`. The absolute document `$id` differs from the short discriminator
on instances that have one. See [schema migration](docs/EMBEDDING.md#8-contracts-the-host-can-build-on).

Treat the entire run directory as sensitive. It holds requests, native output,
stderr, normalized events and results. Recognized credentials are masked even
in answers, regardless of length. Other injected values of at least eight
bytes are scrubbed from covered logs and diagnostics but can remain in answers.
Filtering cannot protect all ambient data, prompts, local paths or exports.
Use [private reporting](SECURITY.md) and omit raw logs.

Feedback stays on this machine. `rhand feedback --help` describes the optional
journal. Start `rhand mcp --local-feedback` only if clients should read and
write it. The default server exposes 14 tools, or 16 with that option.
Use `tools/list` for the active catalog. A typical workflow uses
`rhand_describe`, `rhand_start`, `rhand_wait` and `rhand_result`. `rhand_run`
waits up to its limit. `rhand_call` is a foreground API request. Check
`isError` for tool errors and `status` for settled failures.

## Use it from Claude Code (or any MCP client)

`rhand wait --event condition.json --timeout 300 --json` blocks on one local file or command predicate with no model calls by rhand while waiting. Example: `{"schema":"rhand.wait_condition/v1","kind":"file","path":"/work/approval.ready"}`. Command form: `{"schema":"rhand.wait_condition/v1","kind":"command","argv":["/work/check-ready"]}` (0 ready, 1 not ready, other exits errors). MCP uses `rhand_wait{event,wait_secs}`; command events require the operator's yolo ceiling. **Block once, never poll; for long waits, checkpoint and end your turn.** Use your harness's verified tool limit and leave continuation to the caller; this does not schedule a wake. Event exit 75 means not ready by the deadline, with no producer cancelled. See `rhand wait --help` and `rhand guide`.

`rhand_describe` accepts the `rhand_start` arguments with an optional prompt and applies the same operator ceiling. Its request prompt and persona system prompt are `{sha256,bytes}` summaries of the original UTF-8 bodies; body echoes of at least 8 UTF-8 bytes use substring hiding; shorter bodies use exact-value hiding, preserving unrelated argv and diagnostics. CLI describe retains its existing secret-redacted body display. It returns the plan without run/store writes, launch-file writes, callbacks, native spawning or account probes. A refused plan has `isError: true`; resolution/authority failures can return a partial refusal containing the diagnostic. The preview is never an authorization token.

MCP callers cannot widen authority: requests whose permissions exceed an operator-set ceiling are refused (`isError`, naming the ceiling). The default ceiling is `workspace-write`. `native` (the harness's own default) cannot be bounded, so below a `yolo` ceiling an explicit `perms: "native"` is refused, and a request that omits perms (or whose preset says native) runs at the ceiling level, with a warning in the result and a `tags.rhand_perms_substituted` entry on the stored run. A ceiling of `native` is invalid: `rhand mcp` refuses to start. Below a `yolo` ceiling, a launch whose preset carries native passthrough (`extra_args`) or whose route redirects the harness config dir (`CLAUDE_CONFIG_DIR`, `CODEX_HOME`, `HOME`) is refused before launch, since rhand cannot verify native arguments against the ceiling. Native config files in the working directory or home can still grant more than rhand's flags; for a hard bound, also sandbox the server. Raise the ceiling only as the operator, with `rhand mcp --max-perms yolo` or `[mcp] max_perms` in your user config (a project `.rhand.toml` cannot).

```sh
claude mcp add rhand -- rhand mcp
```

or in a project `.mcp.json`:

```json
{
  "mcpServers": {
    "rhand": { "command": "rhand", "args": ["mcp"] }
  }
}
```

## Muse on Linux

**Muse sandbox setup:** `rhand setup muse --dry-run` shows the native binary, canonical directory, full `muse-bin-*` attachment, AppArmor profile and privileged plan. On restricted Ubuntu, run `rhand setup muse` once per canonical install directory; it explains the persistent directory/prefix grant and shows the full quoted attachment and writer-protection/withdrawal notice before one clearly labeled sudo password prompt. Success says `Muse sandbox: ready`; use `--verbose` for the full plan during setup. Auto-updated versions in that directory reuse the grant. `--remove` unloads/removes the directory's managed pattern profile, even after a release binary disappears. Agents use `rhand setup muse --json`: it never prompts, returns the plan and exact human command, and exits 2 (`needs_admin`) when needed. No global security setting changes. `describe` and launch share a free local sandbox check; failure is `sandbox_unavailable` before a model call. Deliberate opt-out: `rhand run -H muse --disable-sandbox ...` or preset `disable_sandbox = true`; the choice and source persist in run evidence. Existing Muse yolo presets still work.

The grant follows the path, not the binary contents: one quoted `<canonical-install-directory>/muse-bin-*` attachment admits future releases and **any suffix**, including empty or unusual suffixes. It covers immediate matching filenames, not nonmatching siblings, subdirectory executables or resolved symlink targets outside the directory. Any local user able to execute matching contents receives the grant. Keep the writer boundary private: preflight is admission, **not revocation**; the loaded grant persists until `--remove`. Setup checks the selected regular executable, canonical ancestors and every existing matching executable before probing or sudo. Every default-sandbox admission rechecks the selected binary, ancestors and account privacy before probing or cache lookup. Foreign owners, world writers, shared/unverifiable group writers and named/default ACL writers fail `unsafe_sandbox_path`. A verified private primary group remains allowed: `/usr/bin/getent` must establish no other primary account or supplementary member. `/usr/bin/getfacl` (the `acl` package) is required on Linux; unreadable or unsupported ACL evidence fails closed, and named writers are refused even if masked today. Plans show owner/mode, `group_write_reason`, `acl_write_reason` and writer fingerprints. Removal skips executable probing and remains available with warnings for unsafe or missing binaries; it never changes permissions. `legacy_profiles` lists older exact grants with separate removal argv only after exact byte/identity verification; foreign files and symlinks receive no removal plan. Pattern `--remove` leaves those legacy grants in place.

JSON mode, including `--json --dry-run`, exits 2 with `needs_admin` when administration is required. An unsafe path also exits 2 with its typed refusal. Text-only dry-run exits 0 for an inspectable safe plan. Successful macOS Seatbelt availability checks remain `unverified`, including in describe. Linux diagnostics distinguish restriction enabled, disabled and unknown; when it cannot be established, setup says so and will not guess a repair.

## Usage and cost

Inspect usage from the local rhand run store:

```sh
rhand runs --since 24h --harness codex --status succeeded --limit 0
rhand usage --since 24h --by harness --by model
rhand usage --since 7d --by session --json
rhand usage --by caller --by tag:project --json
```

`runs` keeps JSON lines and includes optional native token counters, caller session
identity when visible, and `cost {usd,source,basis}`. Cost is `native`,
`list_price_estimate`, or `unknown`; subscription numbers are list-price
equivalents, never charges. Rollups separate native and estimated USD and count
unknown costs. Missing token counts stay absent; JSON includes reporting-run
counts so partial totals are visible. Filters match exact harness IDs and apply
before the limit. `--since` accepts a timestamp, ISO date (UTC midnight), or a
positive s/m/h/d/w duration. Resumed runs group under their native session ID.
Active runs contribute observed counters; native sessions outside rhand are
excluded. This does not measure a provider's quota percentage.

The default dated price cards live in `crates/rhand-config/defaults.toml`.
Override a whole row in user config, with rates in USD per million tokens:

```toml
[prices."your-model-id"]
input = 1.0
output = 5.0
cache_read = 0.1
source_url = "https://provider.example/pricing"
date = "2026-11-11"
basis = "Standard text-token list price"
```

Add `cache_write` only when published. Missing model/rates, ambiguous Muse cached
input, and aggregate usage above a known base-rate prompt ceiling yield unknown
cost. Estimates price reported counters only; they exclude unreported classes,
tool fees and service-tier modifiers. Each new run retains its price snapshot;
editing config does not silently reprice history. See the usage ledger contract
in [ARCHITECTURE.md](docs/ARCHITECTURE.md).

## Concepts

| Concept | Flag | What it is |
|---|---|---|
| **Harness** | `-H` | The agent CLI that runs the loop: `claude`, `codex`, `agy`, `cursor`, `muse`, or one you declare. See [docs/HARNESSES.md](docs/HARNESSES.md). |
| **Model** | `-m` | `run` accepts aliases and native IDs. `call` passes a native ID to the provider. The result records `requested` and `served`. |
| **Effort** | `-e` | The harness's own effort vocabulary. Unsupported values are an error. |
| **Perms** | `--perms` | `native` (default, passes nothing), `read-only`, `workspace-write`, `yolo`. Read-only excludes user MCP or refuses; shell/file permissions map to native flags (details below). |
| **Persona** | `-a` | A named system prompt. |
| **Route** | `--route` | An explicit env overlay with a declared billing class (`subscription`, `coding_plan`, `api_credits`, `payg`, `unknown`). For example, a coding plan inside Claude Code. |
| **Preset** | `-c` | A named bundle of the above. Repeat `-c` to fan out. |
| **Run** | | One execution with an id and a directory: request, state, events, raw stdout, stderr, result. |
| **Event** | | One normalized record (`assistant_text`, `tool_call`, `usage`, `error`, ...) pointing at its native line via `src`. |
| **Session** | | A native session file on disk, read into the same events. |

`rhand list harnesses|presets|models|routes|roles|personas` shows what is configured. These axes are deliberately independent: the harness is not the model, the model is not the billing path, and requested is not served. See [docs/VISION.md](docs/VISION.md) §5.

`--perms read-only` excludes user MCP by default: built-in Claude uses strict-empty MCP configuration, and built-in API executes no tools. Codex, Muse, agy, Cursor and declared harnesses (even declarations named `claude` or `api`) refuse before any native process with `invalid_request` / `mcp_isolation_unverified`, because complete MCP exclusion is unverified. This also applies over MCP.

Claude read-only uses native plan mode and limits built-in tools to Bash, Read, Glob and Grep, including with `--allow-mcp`. A requested schema also enables Claude's structured-output tool. The [Claude read-only caller arguments](docs/HARNESSES.md#claude-read-only-caller-arguments) can narrow the tool list. Bash stays available by default. rhand adds no OS sandbox or network block for Claude, so a shell command that plan mode permits can write files or send data.

For an MCP isolation refusal, use the built-in Claude or API adapter if available and suitable. Otherwise, stop and ask whoever can grant access. Do not bypass the refusal with broader permissions or a different tool. The `--allow-mcp` flag (MCP: `allow_mcp: true`) requires explicit authority and does not isolate MCP. It lets MCP tools act beyond native shell/file restrictions. The caller opt-in cannot be set in presets or defaults. Over MCP, `allow_mcp: true` is an unverified native authority channel: below a `yolo` server ceiling it is refused, including mailbox send/steer checks on an opted-in target; only an operator-set `yolo` ceiling permits it. The run warns, saves `allow_mcp: true` in its request and `tags.rhand_mcp_isolation: "none"` in request and result. On Claude the flag omits rhand's strict-empty configuration. The same caller argument list applies, and MCP server ceiling checks still apply. `workspace-write` is unchanged and never promised MCP confinement. Native shell/file enforcement has per-harness limits; see [GOTCHAS](docs/GOTCHAS.md#17-trust-dialogs-and-permissions).

Each CLI-created run prints exactly one `rhand: run_id=<id>` line on stderr as soon as it is durably accepted (on detached launch, when the handle returns). This also works before a foreground run finishes and for each fan-out target; it is an acceptance receipt, not evidence of native launch or success. Stdout stays in the requested format.

To find your own run while it is active, tag it and capture stderr:

```sh
rhand run -m sonnet -e medium --tag caller=my-job --cwd . "PROMPT" 2>run.stderr
# While that command runs, read its run_id= line or use another terminal:
rhand runs --tag caller=my-job --cwd . --limit 0
```

`status` and `runs` include the resolved absolute `cwd` and request `tags`, from acceptance through settlement; MCP state responses project the same fields. Existing paths are canonicalized; removed paths use absolute resolution. `--cwd` matches that exact directory, not its descendants. Repeat `--tag K=V` to require every pair; conflicting values for one key match nothing. Filters apply before `--limit`, and zero means all matches. Old records remain readable and visible without filters, but cannot match metadata they lack. MCP gains no new tag input or filter arguments.

For compact liveness checks, use `rhand runs --mine --brief` or `rhand status <id> --brief`. JSON remains the default. Brief lines contain run id, lifecycle/terminal status, harness/model, effort, UTC start and last-event times, optional tags, and the failure class for failed runs. Missing values are `-`; whitespace and control characters in values become `_`. `--brief` conflicts with `--json` and `--fields`.

`rhand runs --caller-session <ID>` selects an exact recorded caller session, including one from before a session roll. `--mine` detects the first nonblank `CLAUDE_CODE_SESSION_ID`, `CODEX_SESSION_ID`, `CODEX_THREAD_ID`, `MUSE_SESSION_ID`, or `MUSE_THREAD_ID`, just as launch does; if none is available it fails and teaches `--caller-session`. Those flags conflict. `--cwd-prefix DIR` includes the resolved directory and descendants on path-component boundaries, so `/a/b` excludes `/a/bc`; it conflicts with `--cwd`. All filters combine with AND before the limit.

For a small JSON record, use `rhand status <id> --fields run_id,state,status,run_dir` or `rhand runs --mine --fields run_id,state,status`. Keys follow request order; valid absent keys become null. Unknown keys fail with the valid names. `run_dir` is available only on `status`.

## Context telemetry and reactive stops

Codex `--mailbox` and Claude expose optional `context` in status/result and
`context_observed` events. This is native last-request evidence, labelled as a stale
estimate of current occupancy; cached input counts toward context. Cumulative `usage`
keeps its billing meaning. Codex exec has no qualified context signal.

```sh
rhand run -H codex -m gpt-6-luna -e low --mailbox \
  --context-max-input 200000 --context-enforcement reactive_interrupt --json "PROMPT"
```

Only Codex mailbox reactive interruption is verified. At a reported crossing, rhand
interrupts the native turn, refuses later deliveries and returns `failed/context_overflow`
with native code `context_budget_exceeded`, retaining partial evidence. The failure
reports observed input overshoot; unseen tool or request growth can exceed it.
`request_gate` and `refuse_new_turn` fail `unsupported`, as does applying the budget to
other transports. Both flags are required together. MCP accepts the equivalent
`context_budget: {"max_input_tokens": 200000, "enforcement": "reactive_interrupt"}`.
On Codex 0.167.0, three native traces reported usage 173–311 ms after the crossing
request's shell tool finished. A started tool can complete and cause side effects before
the crossing is detected; its output can add unmeasured context.
See [the context contract and timing evidence](docs/ARCHITECTURE.md#9-context-observations-and-qualified-context-stops).

## Output and exit codes

| Mode | Behavior |
|---|---|
| default | Final text on stdout. Each accepted run emits `rhand: run_id=<id>` on stderr immediately. On failure, a one-line typed error plus a hint on stderr; a one-line run summary on stderr in both cases. |
| `--json` | One compact JSON document followed by a newline on stdout (`RunResult` for `run` and `call`, an array for fan-out). Newlines inside text are escaped. Verbs that already print JSON or NDJSON (`result`, `status`, `cancel`, `runs`, `logs`, `schema`, `sessions list`) accept it as a no-op; `status`/`runs --brief` conflicts with it. |
| `--stream` | One `Event` per line as it happens; the last line is the `RunResult` (`schema: "rhand.run_result/v1"`). |
| `--detach` | Prints the run id (or `{"run_id","run_dir"}` with `--json`) and exits 0. |
| several `-c` | Concurrent fan-out. Default: one labelled text block per target. With `--json`: one compact JSON array on one line. |

A completed `api` reply with neither structured output nor non-whitespace text settles `failed` with `protocol_error` / `empty_reply`. The result keeps provider usage, cost, served model and billing evidence.

| Exit | Meaning |
|---|---|
| `0` | succeeded, or supervisor ready for a detached launch |
| `1` | failed (typed in `failure.class`); also `doctor --probe` when any probe row did not succeed |
| `2` | usage or configuration error |
| `75` | `rhand wait` timed out or saw no native output for `--idle-after` seconds; the run is still going and was not cancelled |
| `76` | `rhand wait --mail`: a run's agent left you mail (nothing settled) |
| `124` | timed out |
| `130` | cancelled |

Watchdogs: `--timeout` (wall clock, exit 124), `--first-event-timeout` (no stdout line since spawn) and `--idle-timeout` (no output); the last two settle `failed` / `timeout` with `native_code` `first_event` or `idle`. Native harness args go after a literal `--` (for example `-- --skip-git-repo-check` for codex outside a git repo). The run wall-clock default remains 3600 seconds. `rhand run --no-timeout "PROMPT"` removes it, overriding presets/defaults; `rhand describe --no-timeout "PROMPT"` previews the same resolution. `--no-timeout` conflicts with `--timeout`, and `--timeout 0` remains invalid. First-event/idle watchdogs still apply. MCP `rhand_run`/`rhand_start` mirror this with `no_timeout: true` (conflicts with `timeout_secs` when true). `rhand wait` is unchanged.

Prompts come from the argument, or from stdin when the argument is `-` or absent and stdin is not a terminal.

Historical Gemini CLI stderr failures kept the actionable classified diagnostic in `failure.message` (up to 500 characters), including `IneligibleTierError` migration advice, rather than an unrelated startup notice. Failure class and retry metadata are unchanged.

## Process ownership

Cancellation targets the supervised child and its verified group. Descendants
can leave that group. See [process ownership](docs/ARCHITECTURE.md#3-status-semantics-the-honesty-core)
for recovery limits and independent systemd scopes.

## Adding a harness

**A TOML table**, for simple CLIs (no Rust). Put it in your rhand config (`$RHAND_CONFIG`, or `~/.config/rhand/config.toml`):

```toml
[harnesses.llm]
display_name = "llm"
bin = "llm"
prompt = "stdin"
model_args = ["-m", "{model}"]
persona = "prefix"
output = "text"
success = "exit_code"   # required for text output: you are declaring that exit 0 is your only success evidence
version_args = ["--version"]
```

Declarative harnesses are intentionally limited and say so: no per-line events, and for plain text output the only terminal evidence is the exit status, which you must opt into by name with `success = "exit_code"` (a text harness without it is rejected; every such result carries a warning saying that). Full key reference: [docs/adapters/generic.md](docs/adapters/generic.md).

**A crate**, when the harness has a real stream or session store: implement the `Harness`, `StreamParser` and `SessionReader` traits from `rhand-core` (`crates/rhand-core/src/adapter.rs`) as a small pure crate, and add recorded fixtures under `fixtures/<harness>/`. The shared supervisor does everything involving processes. See `crates/rhand-claude` for the reference shape and [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for the contract.

## Environment

| Variable | Purpose |
|---|---|
| `RHAND_HOME` | Root for run directories (`$RHAND_HOME/runs`); otherwise `$XDG_STATE_HOME/rhand/runs`, else `~/.local/state/rhand/runs`. |
| `RHAND_CONFIG` | User config file path. `RHAND_NO_USER_CONFIG=1` uses built-ins only. |
| `RHAND_HOST` | Absolute path of a host file: run in that declared, isolated environment (its own store, config, `HOME` and harness logins) instead of your personal setup. For programs that embed rhand; see [docs/EMBEDDING.md](docs/EMBEDDING.md). Unset = personal mode. |
| `RHAND_<ID>_BIN` | Override a harness binary, e.g. `RHAND_CLAUDE_BIN`. |
| `RHAND_TRUST_PROJECT` | `1` lets a `./.rhand.toml` in the working directory load (presets, models, personas only); otherwise it is ignored (unread, so a hostile file cannot fail or redirect a run). Alternatively list the directory in `trusted_projects` in your user config. A project file cannot trust itself. |
| `RHAND_BILLING_GUARD=strict` | Refuse to launch (`failed` / `invalid_request`) when billing-sensitive ambient env such as `ANTHROPIC_API_KEY` is present and the route did not set it. Without it, the same condition is a warning. |
| `RHAND_DEPTH`, `RHAND_MAX_DEPTH` | Nesting depth: rhand sets `RHAND_DEPTH` in children; a run deeper than `RHAND_MAX_DEPTH` (default 8) fails `invalid_request`. |
| `RHAND_MAX_LINE_BYTES` | Longest stdout/stderr line the parser sees (default 16 MiB); full bytes still go to the native log. |
| `RHAND_INVOKER=agent\|human` | Declare who is calling (recorded in `RunResult.invoker`); otherwise detected from env markers and TTYs. |
| `RHAND_RUN_ID`, `RHAND_PARENT_RUN_ID` | Set by rhand in every harness child so nested rhand runs are linked (`RunResult.parent_run_id`). |
| `RHAND_LIVE=1` | Enable live tests against real harnesses (cheapest models only). |

## Embedding / hosted mode

If a program of yours runs rhand on behalf of someone else, or you want a second environment kept apart from your own Claude, Codex and rhand setup, use hosted mode: `RHAND_HOST=/path/to/host.toml rhand ...` runs inside one declared environment (its own run store, config, `HOME` and harness logins) and refuses what would leak your personal ones. It is configuration isolation, not a sandbox. Setup, the host-file reference, the Python and Rust mounts and the known limits are in [docs/EMBEDDING.md](docs/EMBEDDING.md).

## Docs

- [docs/VISION.md](docs/VISION.md): problem, promises, principles, positioning, roadmap
- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md): crates, data flow, CLI and JSON contracts
- [docs/HARNESSES.md](docs/HARNESSES.md): per-harness support matrix with honest verification levels
- [docs/EMBEDDING.md](docs/EMBEDDING.md): hosted mode (`RHAND_HOST`) and mounting rhand in a parent program, in Python or Rust
- [SECURITY.md](SECURITY.md): reporting a vulnerability, scope, supported versions
- [docs/GOTCHAS.md](docs/GOTCHAS.md): hard-won facts about harness behavior, billing, process ownership
- [docs/adapters/WRITING-AN-ADAPTER.md](docs/adapters/WRITING-AN-ADAPTER.md): write a Rust adapter
- [docs/adapters/generic.md](docs/adapters/generic.md): declarative (TOML) harness reference
- [CONTRIBUTING.md](CONTRIBUTING.md): dev loop, fixtures-first adapter workflow

## License

MIT OR Apache-2.0.

## Credits

See [docs/PROVENANCE.md](docs/PROVENANCE.md) for the projects whose ideas and contracts shaped rhand.
