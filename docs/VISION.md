# rhand — Vision

> This document says *why* rhand is shaped the way it is. The contracts live in `docs/ARCHITECTURE.md`; where the two differ, ARCHITECTURE is authoritative.

## 1. The one sentence

**rhand runs any coding agent you already pay for (Claude Code, Codex, Gemini, Cursor, Muse Code, coding plans inside them, any CLI you declare) or any API endpoint, through one small, honest interface, and tells you the truth about what happened.**

"Honest" is the load-bearing word. Running a harness is easy; every team writes that wrapper in an afternoon. What costs weeks, and what every wrapper gets wrong at least once, is reporting accurately what happened: did it succeed, which model really answered, who got billed, where is the evidence.

## 2. The problem

### 2.1 Every harness is a different machine

Claude Code, Codex and Gemini CLI each ship their own:

- **Invocation**: different headless flags, different ways to pass a prompt, a persona, a permission posture, an effort level, a JSON schema, a resume id. Some features simply do not exist on some harnesses.
- **Stream format**: three different NDJSON dialects, with different notions of "message", "tool call", "usage" and "done".
- **Session store**: three different on-disk layouts and record shapes, which change between versions.
- **Failure modes**: usage-limit exhaustion, auth expiry, overload, context overflow and crashes surface as different stream events, different stderr strings and different exit codes, or sometimes as nothing at all.
- **Billing posture**: the same binary can bill a subscription, a coding plan, prepaid API credits or pay-as-you-go metering depending on ambient environment variables and login state.

An orchestrating agent (or a human with a shell script) that wants to say "ask Codex to review this diff, ask Claude to do the same, compare" currently has to learn all of that, per harness, and re-learn it when a version bumps.

### 2.2 The wrappers lie, usually by omission

The recurring failure patterns, all observed in practice (including in rhand's own Python predecessor) and all documented in the OSS landscape:

| Lie | What actually happened | Cost |
|---|---|---|
| **"Exit 0 means success"** | The harness exited 0 after printing an overload error as assistant text, or after a stream that was cut off. | A pipeline treats an error message as an answer. |
| **Silent billing fallback** | `ANTHROPIC_API_KEY` was set in the ambient shell, so a "subscription" run billed API credits. Or a wrapper's `auto` billing mode switched from subscription to paid auth. | Surprise spend, or a measurement that silently mixes billing paths. |
| **Silent model fallback** | The caller asked for model A; the harness served model B and the wrapper reported A. | Benchmarks and comparisons that compare the wrong thing. |
| **Silent feature drop** | `--schema` or `--effort` was passed to a harness that does not support it; the wrapper ignored it. | The caller believes it got validated structured output and did not. |
| **Lost evidence** | The wrapper parsed the stream, kept the summary, discarded the raw bytes. A parser bug later cannot be diagnosed or re-run. | Un-debuggable disagreements about what the harness said. |
| **Orphans** | The calling agent died; the child agent kept running, and kept spending. | Runaway cost, zombie edits in the working tree. |
| **Wait-means-cancel** | A caller's "wait up to 60s" timeout killed a perfectly healthy long run. | Lost work, or callers that never use timeouts. |

rhand exists to make each row impossible by construction, not by convention.

### 2.3 The existing options each solve a different slice

Gateways translate inference traffic but do not run agent loops. Protocol bridges (ACP, MCP) give a transport but not billing or result honesty. Session viewers read history but do not run anything. Dispatchers run things but rarely normalize history. §9 places each precisely. The gap rhand fills is the intersection: **run, observe and read back, across harnesses, with honesty guarantees, in a tool small enough that an agent can use it correctly from `--help` alone.**

## 3. Who it serves, in order

1. **Agents calling agents (primary).** A calling agent (Claude, Codex, a script) dispatches work to another harness and needs a structured, trustworthy answer. Consequences for design: every surface is machine-first (`--json`, stable schemas, stable exit codes); every error teaches the fix; nothing needs reading source to use correctly; `rhand mcp` exposes the same core to MCP-speaking agents without a second implementation.
2. **AI engineers.** People comparing harnesses and models, running fan-outs, building pipelines, reading old sessions across tools. They need the same data model for live and historical, plus raw evidence when a comparison looks odd.
3. **Humans at a terminal.** They get readable text by default (final answer on stdout, one-line typed error on stderr). They are served last in priority but never badly: text mode is the default.

## 3a. Standing directives

These sit above the promises as constraints on how they are read.

- **Subscriptions are the reason this exists.** rhand drives the subscriptions users already pay for (Claude, Codex/ChatGPT, Gemini, Cursor, Meta Muse Code, coding plans such as MiniMax/Kimi inside Claude Code) through their own logged-in native CLIs. This is the primary path and is never silently swapped for metered billing. A run that requires subscription billing refuses to launch when ambient env contradicts it, and stops at the first native evidence that contradicts it (e.g. claude init `apiKeySource`). Reporting alone is not enough.
- **Standard API calls are also first-class.** `rhand run` drives an agent harness. `rhand call` sends one stateless request using Anthropic Messages or an OpenAI-compatible endpoint. Both share the supervisor, run store, handles and result contract.
- **Agent vs human is never ambiguous.** Every run records who invoked it (agent / human / unknown, with evidence); children get `RHAND_RUN_ID` / `RHAND_PARENT_RUN_ID`; sessions rhand launched are identifiable. Kept cheap; anything restrictive goes to the backlog, not the core.

## 4. The five promises

The product is these five, in this order of importance. Each is stated with the concrete failure it prevents and the mechanism that keeps the promise.

### 4.1 Honest results

**Promise.** A run is `succeeded` only if the harness emitted terminal success evidence. Exit 0 is not evidence. Every failure is typed. Facts the harness did not report are *absent*, never guessed.

**Example.**

```
$ rhand run -m haiku --json "reply ok"
{
  "schema": "rhand.run_result/v1",
  "status": "succeeded",
  "model": { "requested": "claude-haiku-...", "served": "claude-haiku-..." },
  "route": { "declared_billing": "subscription", "evidence": "apiKeySource: none" },
  ...
}
```

and the failure shape, with a typed class and a reset time that came from the harness, not from rhand's imagination:

```
{ "status": "failed",
  "failure": { "class": "usage_limit", "retryable": false,
               "reset_at": "2026-10-22T05:00:00Z", "source": "stream" } }
```

**Failure it prevents.** "Exit 0" lies; silent model substitution; fabricated cost; retry loops against an exhausted plan (the caller sees `usage_limit` plus `reset_at` and sleeps instead).

**Mechanism.**
- `StreamParser::finish` may not return `Succeeded` without native terminal evidence (Claude `result` with `is_error:false`; Codex `turn.completed`; Gemini terminal `result` success). Exit 0 without it is `failed` / `protocol_error`.
- The supervisor, which killed the child, owns `timed_out` and `cancelled`; adapters cannot claim them.
- Failure class precedence: stream error events, then stderr patterns, then exit code. `reset_at` is only set when the harness reported one.
- `model.requested` and `model.served` are separate fields; `served` comes only from init/result events.
- Every numeric `Usage` field is optional. No value, no field. `cost_source` records where a cost came from.
- Callers can *require* the facts (strict mode, v0.1 target): a strict run fails at first evidence when the served model differs from the requested one or is absent. `--resume` of a missing session is a typed failure (`invalid_request` / `session_not_found`), never a silently fresh session. A structured-output request is validated by rhand against the schema; a mismatch is `failed` / `protocol_error` (`schema_mismatch`) with the output kept.
- `Status::Succeeded` means *the harness completed a turn*, not *the task was done well*. rhand says so in the type's documentation; judging quality is the caller's job (and the reason `final_text` and `structured_output` are returned verbatim).

### 4.2 One vocabulary, live and historical

**Promise.** The same normalized `Event` stream comes from a live run and from reading a native session file off disk. Every event points back to its native line. Raw native output is kept.

**Example.**

```
$ rhand sessions list -H claude --limit 3
$ rhand sessions show 7f3a... --json          # a Transcript: events + read stats
$ rhand logs 01J... --follow                   # live: same Event shapes, NDJSON
```

An `assistant_text` from a live Codex run and an `assistant_text` read from a two-month-old Codex rollout file have the same fields. A tool-call is a `tool_call` regardless of which vendor's JSON it started as.

**Failure it prevents.** Having one analysis path for "what is running now" and a different, lossy one for "what happened last week"; and normalization that silently throws away what it did not understand.

**Mechanism.**
- `Event { seq, ts, src, kind }`. `src` is the 1-based line in `stdout.native` (live) or the session file (historical), so raw evidence is always recoverable without duplicating it into the event.
- Native records an adapter does not understand become `Unknown { native_type }`. They are counted, never dropped. Historical reads return `ReadStats { lines, parsed, unknown, malformed }`, so *source accounting* is a property of every read: every native line is either parsed, unknown, or malformed.
- Raw stdout is persisted verbatim next to the normalized events. Normalization is a view, never the only copy.
- `seq` is assigned by the supervisor, adapters return kinds only; `RunStarted` is always first and `RunFinished` always last.

This is deliberately *source accounting*, not a claim of lossless or reversible normalization. Normalized events are for reading and comparing; the raw file remains the record of truth and rhand never claims that a normalized transcript can be replayed into a harness.

### 4.3 Your subscription, your native harness

**Promise.** rhand drives the user's own installed, authenticated, unmodified CLI. Routes (for instance a MiniMax or Kimi coding plan inside Claude Code) are explicit environment overlays with a *declared* billing class. Ambient environment that could silently switch billing is reported, never hidden. rhand does not proxy credentials and does not spoof clients.

**Example.**

```
$ rhand run --route minimax-in-claude -H claude "..."       # explicit overlay, declared coding_plan
$ rhand describe --route minimax-in-claude -H claude        # shows resolved request + provenance; env values redacted; runs nothing
```

If `ANTHROPIC_API_KEY` is set in the caller's shell during a run declared as subscription, `route.conflicts` names the key (names only, never values) and `route.evidence` records what the harness itself reported about its auth path.

**Failure it prevents.** Billing surprises; "I thought that was my subscription"; benchmark rows that quietly mixed API and plan usage; and the legal/compliance hazard of a tool that intermediates login or credentials.

**Mechanism.**
- `Billing` is `subscription | coding_plan | api_credits | payg | unknown`. `unknown` is the default and **never counts as subscription**. `declared_billing` (what the route says) and `evidence` (what the harness stream shows) are separate fields; rhand does not merge them into a pretty claim.
- Each harness manifest lists its `billing_sensitive_env`. The supervisor reports which of them were present (`conflicts`) and which the route removed (`env_unset_applied`).
- The guard covers every env var that changes provider, billing, model routing or parent-session identity; each adapter's list is verified against the pinned harness binary (`fixtures/<h>/README.md`). Provider and routing vars are reported as conflicts, never stripped; parent-session vars are unset.
- `--require-billing <class>` turns the report into a gate: it refuses before spawn when the route or ambient env contradicts the class (`failed` / `billing_mismatch`) and stops at the first contradicting native evidence.
- Prompts go over stdin, so they never appear in `ps`. Route `env_set` values are secret-bearing: logged by key, never by value; `rhand describe` redacts them.
- Positioning relative to provider rules is intentional: native login stays inside the unmodified binary, the user authenticates themselves, and rhand only starts that binary. (This is a design stance, not a legal determination; deployers must read the providers' terms for their own use.)

### 4.4 Durable, owned runs

**Promise.** Every run gets an id and a directory. Runs can be detached, then inspected or controlled from any process. Children die with their owner. A wait timeout never cancels.

**Example.**

```
$ id=$(rhand run -c reviewer --detach "review the staged diff")
$ rhand status $id            # RunState JSON
$ rhand wait   $id --timeout 60   # exit 75 + {"outcome":"still_running"} if not settled; the run continues
$ rhand logs   $id --follow
$ rhand cancel $id            # killpg TERM, 3 s grace, KILL
$ rhand result $id            # the RunResult, any time later, from any process
```

**Failure it prevents.** Lost output on crash; zombie agents; callers that cannot poll; wait-implies-cancel footguns.

**Mechanism.**
- Run directory holds `request`, `state`, `events.ndjson`, `stdout.native`, `stderr.log`, `result.json`. Events are *persisted first, delivered second*, so a crash between the two loses nothing a later `logs` would need.
- Wall-clock (`--timeout`), first-event (`--first-event-timeout`) and inactivity (`--idle-timeout`) limits are distinct and named; the watchdogs kill and settle `failed` / `timeout` with `native_code` `first_event` or `idle`. Stall detection is observable inactivity (a periodic Notice), never a kill unless the caller asks.
- Descendants that escape the run's process group (setsid, double fork) are reaped by the detached supervisor (subreaper sweep); multi-run hosts (MCP, fan-out) do not do this yet, a documented limit.
- Spawn uses its own process group and `PDEATHSIG=SIGTERM`; cancellation and timeout are process-group kills with a TERM → grace → KILL ladder.
- Detach re-executes rhand as a session leader (`rhand __supervise <run_id>`, hidden). There is no daemon: the state is files and processes.
- `rhand wait --timeout` returns `still_running` with exit 75 and **never** cancels. Cancelling is a separate verb.

### 4.5 Adapters everywhere, core tiny

**Promise.** Adapters are pure translation, replay-tested from recorded fixtures. The shared supervisor owns process, environment, timeout and persistence logic exactly once. A new harness is one small crate or a TOML table.

**Failure it prevents.** Per-backend process code drifting apart (the main source of defects in rhand's predecessor), untestable adapters that need a paid live call to exercise, and adapter authors accidentally owning security-sensitive logic like signal handling.

**Mechanism.** §7.

## 5. The orthogonal axes

A run is a point in this space:

| Axis | Examples | Flag |
|---|---|---|
| **harness** | claude, codex, gemini, any declared CLI | `-H` |
| **model** | alias or native id | `-m` |
| **effort** | the harness's own vocabulary | `-e` |
| **perms** | `native` (default), `read-only`, `workspace-write`, `yolo` | `--perms` |
| **persona** | a named system prompt | `-a` |
| **route / billing** | env overlay + declared billing class | `--route` |
| **transport** | native structured CLI stream today; ACP / app-server later | adapter-internal |

`-c preset` is a named bundle of the above, nothing more.

**Why they must not collapse.** Each collapse that a tool makes is a lie waiting to happen:

- *harness = model* ("`claude` means Anthropic models"). False the moment a coding-plan route points Claude Code at another provider's model. The harness decides the agent loop and tools; the route decides where inference and billing go; the model is whatever was requested and, separately, whatever was served.
- *model = billing* ("a Haiku run is cheap"). Depends entirely on the route and auth, not the model string.
- *route = auth = billing entitlement.* A token's shape does not identify its commercial entitlement. "Uses an API" does not imply pay-as-you-go; "has a subscription" does not preclude charges. rhand keeps `declared_billing`, `evidence` and `conflicts` apart for exactly this reason.
- *requested = served.* Aliases and fallbacks change the effective model; the result records both.
- *perms = sandbox.* `native` passes nothing, so the harness's own defaults apply. rhand adds no guard the harness lacks unless the caller names one. Mapping a posture onto native flags is the adapter's job and is declared per harness in `Capabilities`.
- *transport = harness.* Claude Code over a structured CLI stream and Claude Code over ACP are the same harness, route and billing; only observability and control differ. That is why transport is adapter-internal and not a user-facing identity.

Resolution is layered and inspectable: `rhand describe` prints the resolved `RunRequest` with provenance (which preset, alias or override produced each field), and runs nothing.

## 6. Design principles and taste rules

Tiebreakers, in the order they usually apply:

1. **Minimal over clever.** Fewer flags, fewer files, fewer concepts. A feature that needs a paragraph to explain is probably two features or zero.
2. **Fail loud, teach the fix.** Unsupported requests (a schema on a harness that cannot, effort on a harness without it) are `RhandError::Unsupported` errors that name the alternative. Silently dropping an argument is a bug.
3. **Unverified is a state, not a gap.** `Capabilities` uses `Supported | Unsupported | Unverified`, defaulting to `Unverified`. Protocol membership or documentation never upgrades it; observed behavior does.
4. **Native parity, both ways.** `--perms native` is the default and passes nothing. rhand does not add guards the harness does not have unless the caller asks by name, and never removes a native check by default either (e.g. codex's git-repo check stays on; skipping it is an explicit opt-in).
5. **Structured first, text second.** `--json` everywhere, versioned (`rhand.run_result/v1`, `rhand.event/v1`), stable exit codes. Text is for humans.
6. **No daemon, no database.** Files on disk plus processes. Frontends (CLI, MCP) are thin shells over one `App`.
7. **Evidence before narrative.** Anything claimed in a result is traceable to a native line, an stderr tail, or a supervisor action. Where no evidence exists the field is absent.
8. **Persist first, deliver second.** Durable state precedes any callback or print.
9. **Pure adapters, one supervisor.** Anything that spawns, signals, times out or writes the run directory is shared code.
10. **Prove it with the real binary.** The highest-value tests drive `rhand` against real harness CLIs, with the cheapest models and tiny prompts. The default suite is hermetic: real processes, replay of real captures, pure logic, and mocks only where real behavior cannot be produced on demand. Live tests are `#[ignore]`d, fail loudly without `RHAND_LIVE=1`, and are named `free_` (no model spend) or `paid_` (real calls). Run the milestone gate with `RHAND_LIVE=1 cargo test --workspace -- --ignored free_ paid_`.
11. **Prompts on stdin by default.** No argv limits, no `ps` exposure.
12. **Additive contracts.** `rhand-core` is frozen. New optional fields and enum variants only; renames and removals require a schema bump.
13. **No caller widens authority.** No caller surface (MCP, project config, preset, persona) can raise permissions above an operator-set ceiling held in user config; a request above it is a typed refusal naming the ceiling (`rhand mcp --max-perms`).
14. **One fact, one owner.** A new model or route is one config entry; an invalid combination fails before spawn, listing the valid ones.
15. **Minimal status.** Status and state records add a field only when a named consumer needs it.
16. **Local by default.** Nothing leaves the machine unless the caller names a destination.

## 7. The adapter model

```
request  ->  Harness::command(req, ctx)      -> CommandSpec        pure
stdout   ->  StreamParser::on_stdout(line)   -> [EventKind]        stateful per run, pure
exit     ->  StreamParser::finish(ExitInfo)  -> Outcome            honest verdict
disk     ->  SessionReader::{list,find,read} -> Transcript         optional
manifest ->  Harness::manifest()             -> id, binary, efforts, billing-sensitive env, Capabilities
```

- **Pure.** Adapters never spawn. They can therefore be exercised completely from recorded fixtures (`fixtures/<harness>/*.ndjson`: real captured streams plus a few hand-made `synthetic-` failure cases, with the harness version noted).
- **One supervisor.** `rhand_runtime::supervisor::execute` is the only code that resolves binaries (`$RHAND_<ID>_BIN`, then `PATH`), applies route env, spawns in a process group, writes stdout and stderr to the run directory, feeds the parser, enforces timeouts and cancellation, and settles the result. A missing binary is a typed `harness_missing` result, not a panic.
- **Capabilities are declarative and honest.** Twelve capabilities (streaming events, resume, output schema, persona, effort, three perms postures, usage, served model, billing evidence, session reader), each `Supported | Unsupported | Unverified`.
- **Two ways to add a harness.** A *declarative* harness is a `[harnesses.<id>]` TOML table interpreted by `rhand-generic` (binary, args, prompt via stdin or argument, model/effort/perms argument templates, text or JSON output pointers): the right choice for simple CLIs. Its honesty limits are explicit and shipped as warnings: it has no per-line events, and for plain text output the only terminal evidence is exit status, so every such `succeeded` carries a warning saying so. It supports neither schema output, resume, usage, billing evidence nor session reading, and reports those capabilities as `unsupported`. A *crate* implements the `Harness` trait: the right choice when a stream or session store needs real parsing. Either way the harness inherits supervision, persistence, detach, cancel, MCP and fan-out for free.
- **Mock harness.** `rhand-mock` impersonates any harness from a scenario JSON (stdout file, stderr lines, exit code, delays, hang) and records the exact argv, stdin and (redacted) env it received. That is how end-to-end tests assert *what rhand actually ran*.

### 7.1 Live and historical normalization

Both paths end in the same `Event`. Live: supervisor reads stdout line N, stores it verbatim, asks the parser for `EventKind`s, stamps `seq`/`ts`/`src=N`, persists, then delivers. Historical: a `SessionReader` walks a native session file, produces the same kinds with `src` = file line and the native timestamp where present, and reports `ReadStats`. Consequences: one consumer can read both; a parser bug found in historical data is reproducible live and vice versa; and the raw line is always one `sed -n Np` away.

Semantics that make events comparable across harnesses: `AssistantText` is a complete block, `TextDelta` appears only when the harness streams partials, `Usage` is a cumulative snapshot unless `delta:true`, `Retry` is non-terminal evidence kept separate from terminal `Error`, and tool calls and results stay separate and correlated by `call_id` when the harness provides one.

## 8. What rhand deliberately is not

| Not | Why not (and what to use instead) |
|---|---|
| **A model gateway or API proxy** | Gateways translate inference requests; rhand runs *agent harnesses*. Routing inference through a translator is a different product with a different credential and legal surface. rhand can *use* a route that points a harness at a provider's own compatible endpoint; it does not sit in the traffic. |
| **A credential manager or proxy** | rhand never stores, refreshes, forwards or brokers logins. The user's native login belongs to the unmodified harness binary. Route env values are the user's own, kept out of logs and redacted in `describe`. |
| **A PTY / TUI driver** | Driving an interactive terminal UI is fragile (paste regressions, phantom completion, dialog races) and has no authoritative terminal record. rhand uses structured headless modes with typed terminal evidence. A PTY adapter is a contingency, not a plan (if vendor policy moves `-p` off the subscription, claude billing evidence flips and subscription-required runs refuse; a PTY adapter crate would then be a maintainers' decision), never core. |
| **A daemon or service** | No resident process to own, secure or restart. Detach is a re-exec; state is files. |
| **A database** | Files are the store; they survive crashes, diff, grep and tar. |
| **An eval platform** | rhand produces trustworthy, comparable run records. Scoring, datasets and dashboards are layers above (or beside) it. |
| **An orchestration DSL** | v0 has fan-out over presets and detach/wait. "Teams" are intended as templates *over* handles later, not new core semantics. |
| **A guarantee of task quality** | `succeeded` means the harness completed a turn with terminal evidence. Whether the work is good is for the caller or a reviewer. |
| **A sandbox** | `--perms` maps to the harness's own native postures; `native` adds nothing. If a harness cannot enforce a posture, the capability says so. |
| **A hosted service or GUI** | Possible layers on top; never in the core. SDKs and a GUI, when they come, consume only the versioned JSON schemas and run-dir layout (`rhand.run_result/v1`, `rhand.event/v1`, `rhand.run_state/v1`; print them with `rhand schema`), which therefore change additively only. |

## 9. Positioning in the OSS landscape

Each project below was assessed from its public documentation as of October 2026 (research briefs dated 2026-10-15) and not independently exercised. Treat the lines as orientation, not verdicts. Licenses are upstream declarations.

- **acpx** (TypeScript, MIT): a persistent, session-oriented client for the Agent Client Protocol with named sessions, NDJSON events, permissions and a broad agent registry. *Borrow:* the ACP-as-transport idea for the roadmap's ACP adapter. *Avoid:* assuming protocol membership implies billing correctness; ambient provider env passes through to children, which rhand instead reports.
- **agent-mux** (Go, MIT): a dispatcher for bounded background jobs with JSON dispatch, worker profiles, timeouts and durable run artifacts across Claude, Codex, Gemini and others. *Borrow:* the "dispatch, monitor, retrieve artifacts after failure" shape, which rhand's run directory shares. *Differs:* rhand adds typed failure and billing/model honesty fields and historical session reading.
- **headless-cli** (TypeScript with a Python wrapper, Apache-2.0): runs several agents headlessly; Claude/Codex runs default to `--billing auto`, which can fall back from subscription to paid auth. *Borrow:* its explicit subscription mode that strips billing-sensitive variables. *Avoid:* an `auto` default; rhand reports conflicts and never switches billing silently. Note that blanket stripping also conflicts with legitimate coding-plan routes, hence rhand's explicit declared routes.
- **unified-cli** (Python, MIT): a library, CLI and constrained OpenAI-compatible HTTP surface over multiple engines, with structured errors. *Borrow:* the idea of structured errors as part of the interface. *Differs:* rhand has no HTTP gateway surface and distinguishes declared from evidenced billing.
- **CLIProxyAPI** (Go, MIT): a reusable gateway that translates between inference APIs and manages provider accounts and OAuth. *Avoid:* its category entirely. It is a model gateway, not an agent executor, and some of its credential routes are not obviously authorized by provider rules. rhand is the opposite posture: native binary, native login, no brokering.
- **agentminutes** (Go, MIT): a session parser/library with per-line source accounting, optional raw retention, and a careful split between model-visible tool results and harness enrichment. *Borrow:* source accounting (rhand's `ReadStats` and `src`) and the keep-raw discipline. *Differs:* it does not run harnesses; rhand does both live and historical.
- **session-migrate** (Python, MIT): native readers and writers for many harnesses, built to transfer and resume sessions across them via an intermediate timeline. *Borrow:* its breadth as a format reference and test-fixture mindset. *Avoid:* the migration goal; rhand's normalization is for reading and comparing, and does not claim a reversible format.
- **GitHub Unified Agent Session Specification, "UAS"** (a specification inside gh-aw): normative rules for event normalization, provenance, native extension preservation, malformed-input recovery, tool correlation and usage snapshots. *Borrow:* its vocabulary and rules as a conformance reference for `rhand.event/v1`. *Differs:* it is a spec, not an executable tool; rhand does not claim conformance today.

The one-line summary: gateways move tokens; bridges move protocol; viewers read history; dispatchers run jobs; rhand runs jobs **and** reads history **and** refuses to lie about either.

### 9.1 Lessons imported from the predecessor

rhand's Python predecessor drove Claude Code through a PTY to stay inside subscription limits, with per-backend process code. Its own lift study found that (a) structured streams already carried the typed evidence the PTY path was guessing at (a quota error was in the transcript while the wrapper hung for minutes); (b) Codex's JSON stream carried `turn.failed`/`error` records the wrapper discarded, which caused "capacity → exit 1, empty stderr"; (c) children survived their parent; (d) callers needed a minimal handle (`status`/`wait`/`cancel`) far more than a new transport. rhand's choices follow directly: structured modes only, failures typed from native evidence, PDEATHSIG and process groups, and handles in v0.

## 10. Current scope

The CLI supports run handles, direct API calls, session readers and MCP.
agy already uses ACP. Codex mailbox runs already use the app-server.
Gemini CLI support is historical. Broader approval handling and transports
remain possible future work. See [the support matrix](HARNESSES.md).

## 11. Success metrics

rhand succeeds if these are true and *checked*, not asserted:

- **Honesty (hard gates).** Zero runs reported `succeeded` without terminal evidence in the fixture and E2E suites, including synthetic cases (for example exit 0 with a truncated stream, and exit 0 with an error printed as text). Zero fabricated fields: every `served` model, `reset_at` and `cost_usd` in a result traces to a native record.
- **First-try usability for agents.** An agent given only `rhand --help` and `rhand run --help` completes dispatch, detach/wait and result retrieval without reading source. Measured by cold-start agent sessions; failures become help-text fixes.
- **Adapter cost.** A new declarative harness is a TOML table and a fixture; a new crate harness is on the order of a few hundred lines plus fixtures, with no process or signal code.
- **Evidence completeness.** For every run, every `src` resolves to a line in `stdout.native`; for every historical read, `lines = parsed + unknown + malformed`.
- **Ownership.** Killing the parent leaves no orphan children in the test suite; `wait --timeout` never cancels.
- **Billing clarity.** Any run with a billing-sensitive ambient variable present shows it in `route.conflicts`; no run is labeled `subscription` without a declared route or native evidence.
- **Size.** The core stays small enough to read in one sitting; if `rhand-core` plus `rhand-runtime` grows without bound, a taste rule has been violated.
