# rhand — Architecture & Contracts

Read `docs/VISION.md` first. This file is the build contract.

Contract for rhand v0.0.5 (Linux). Everything below is described as built; remaining gaps are in the Known limits subsection at the end of this file. Security behavior is checked against the code and `crates/rhand-runtime/tests/process_store_security.rs`.

## 1. Crates (ownership boundaries)

| Crate | Role | Depends on |
|---|---|---|
| `rhand-core` | **Frozen contract**: `model.rs` (RunRequest, RunResult, Event/EventKind, Failure, Usage, SessionRef, Transcript), `adapter.rs` (Harness, StreamParser, SessionReader, Capabilities, CommandSpec, Outcome, and the hosted-mode additions `HarnessHome`, `Locator`, `LocatorKind`, `EnvPath`, `Ancestors`, `AncestorExclusion` plus the defaulted `Harness::home()`, `Harness::ancestor_exclusion()` and `Harness::apply_prepend()`, section 3b, and `Harness::preflight()`, section 2, plus defaulted `Harness::isolates_mcp()`, section 3), `registry.rs`, `error.rs`. | — |
| `rhand-config` | Layered TOML config: presets (`-c`), model aliases (`-m`), routes (`--route`), personas (`-a`), declarative harness tables; `Config::resolve(Overrides) -> Resolved{request, provenance}`. Ships `defaults.toml` via `include_str!`. | core |
| `rhand-runtime` | `store` (run dirs), `supervisor::execute` (the only spawner), `host` (hosted mode: host file, environment view, anchors, locator guard, run invariant; section 3b), `App` facade (run, start_detached, supervise, status, wait, cancel). | core, config, muse (Muse launcher resolution for sandbox admission and stale `RHAND_MUSE_BIN` diagnostics) |
| `rhand-claude` / `rhand-codex` / `rhand-gemini` | Harness adapters: `lib.rs` (manifest + command), `parse.rs` (StreamParser), `sessions.rs` (SessionReader). Pure; no process spawning. Claude and Codex are live-verified; Gemini is fixture/source-derived (see `docs/HARNESSES.md`). | core |
| `rhand-cursor` / `rhand-muse` | Same shape; `cursor` is doc-derived only (binary never run), `muse` is live-verified on its offline `echo` provider only. Neither has a session reader. | core |
| `rhand-api` | The `api` harness: Anthropic Messages and OpenAI-compatible endpoints. `Api` (adapter) plus `child_main()`, the body of the hidden `rhand __api` subcommand (section 3a). | core |
| `rhand-generic` | Declarative harness from a `[harnesses.<id>]` TOML table. | core |
| `rhand-export` | Session/transcript exporters (Markdown, UAS JSONL). Library only; no CLI surface yet. | core |
| `rhand-mcp` | MCP stdio server over `App`. | core, config, runtime |
| `rhand-cli` | `rhand_cli` library (`rhand_main`, and the mount functions `internal_main` and `command`, section 3b) + `rhand` binary (a thin `main` over the library) + `rhand-mock` binary (fake harness for tests) + E2E tests in `tests/`. Registry order: claude, codex, gemini, api, cursor, muse; a config `[harnesses.<id>]` of the same id shadows a built-in. | all |

**Contract changes**: `rhand-core` is frozen. If you genuinely need a change, make the smallest additive change (new optional field / new enum variant), record it in the changelog/PR description with the reason. Never rename or remove.

A failed result always carries a failure class and a nonempty message. If an adapter supplies neither reason nor class, settlement supplies `harness_crash` for abnormal exit, or `protocol_error` for exit 0 without success evidence. Claude native prompt/context-length errors use the existing `context_overflow` class with `native_code: context_exhausted`. A context failure or generic exit failure includes the last observed input size and native window when available; occupancy alone never establishes context exhaustion.

## 2. Data flow

```
CLI/MCP flags ──> Overrides ──Config::resolve──> RunRequest (+provenance)
      admission::prepare / prepare_resolved ──> redacted LaunchPlan (read-only)
      App::run / start_detached ──> RunStore::create (run dir)
      supervisor::execute (repeats admission::prepare_request at launch):
         Harness::validate_extra_args before native command translation
         resolve binary ($RHAND_<ID>_BIN | PATH) ── missing => RunResult{failed, harness_missing}
         Harness::command(req, ctx) -> CommandSpec        (pure)
         apply route env (unset, set) + detect billing-sensitive ambient env
         hosted validation, then Harness::preflight(req) -> Result<(), Failure>
             failure => persisted failed run; no native child or version probe spawned
         spawn (process group, PDEATHSIG=SIGTERM, stdin=piped prompt then close, or /dev/null when the
                adapter supplies no stdin; never an inherited TTY or open pipe), then a group guard
                in that group (the process-group guard, section 3); the version probe gets the same
         stdout line -> stdout.native (line N) -> StreamParser::on_stdout -> Event{seq, ts, src:N}
                     -> events.ndjson (persist first) -> on_event callback (deliver second)
         stderr line -> stderr.log -> on_stderr
         timeout / SIGINT / SIGTERM -> killpg TERM, 3s grace, killpg KILL
         StreamParser::finish(ExitInfo) -> Outcome -> RunResult -> result.json, state settled
```

CLI `run`, `describe`, `call` and `call describe` resolve `--on-settle` first, then
`[defaults].on_settle` in the operator's user config. The resolved
`RunRequest.on_settle: Option<String>` records its source as `cli` or
`defaults` in request provenance. A project `.rhand.toml` cannot set this
default at any trust level. MCP launches and presets have no hook setting.
The command is redacted by the request scrubber and transported unredacted
only in the detached stdin payload. `--resume-run` resolves a fresh command
from the current flag and user config. It retains the source run's tag labels
unless the caller supplies at least one new `--tag`, which replaces the set.
Admission evidence tags are evaluated for the new launch.
After publishing a terminal result and attempting the final state write, the
supervisor syncs the result file and run
directory, claims `on-settle.claim` exclusively, and invokes `/bin/sh -c` in the
run's cwd. No hook is replayed by cold readers or recovery. Claims prevent
duplicate side effects; loss of the supervisor between claiming and executing
can prevent notification, rather than risking a duplicate command.

The shell receives the final RunResult JSON on stdin, `RHAND_RUN_ID`,
`RHAND_RUN_STATUS`, `RHAND_RUN_DIR`, and `RHAND_RUN_EXIT` (wait exit mapping).
Stdout is discarded; stderr is drained concurrently with the stdin write and
retained as a redacted 8 KiB tail. `on-settle.json` contains
`{command_sha256, exit, started_at, finished_at, stderr_tail}`; exit and finish
are null while running. Shell spawn/wait/capture errors are recorded separately
from the immutable run result. Status adds `on_settle: running|finished|interrupted`
when a receipt exists. There is no hook deadline. A hanging hook keeps its
supervisor alive; result/status/wait readers can observe settlement immediately.
Foreground run output is delivered after the hook returns. This notification
survives caller exit within the run's custody, not supervisor death or reboot.
Detached readiness is the boundary: a ready supervisor fires the hook even for
a subsequent `host_snapshot_missing` refusal. Missing hosted payloads and custody
verification failures before readiness settle without executing a hook.

`rhand_runtime::admission::{prepare, prepare_resolved}` resolves/translates and runs the same read-only checks as the supervisor's `prepare_request`: caller arguments, MCP isolation, timeout validity, depth, binary availability, native command support and actual-command credential scrubbing, hosted authority, adapter preflight, billing guards and strict-model support. No run store, held-session factory, launch-file writer, callback, version probe or model process is invoked. An adapter-declared local sandbox discriminator may run, without a model call or network, through the same admission path. CLI `describe` and launch use `prepare`; MCP validates caller arguments in the effective permission mode before its existing ceiling inspects them, then calls `prepare_resolved` for admitted requests. The supervisor repeats the checks using the real run identity/directory; a preview grants no authority and cannot establish account entitlement. Deterministic launch refusals retain their durable failed-run result.

The redacted plan retains `request`, `provenance`, `command`, and `binary_found`, and adds `admission`, named `checks`, `invocation`, `environment`, `route`, `capabilities` and `warnings`. Each check is `allowed`, `refused` or `unverified`; evaluation stops at the first refusal except a missing binary: that check is refused, while translation uses the manifest binary name and later read-only checks still run. Overall admission stays refused, and launch preserves `harness_missing` precedence even if a later check also refuses. Account entitlement remains unverified without a provider call. `admission: allowed` means only that local checks passed. `binary_found` is null when skipped, false when lookup failed; `command` is null when translation was skipped or refused. `environment` lists set/unset names (including attribution changes) and billing-conflict names, never values. Ambient variables otherwise pass through, subject to route and adapter overlays and the internal-env removals in section 6. Positional text matching a preset name exactly warns when no target was selected; it still denotes prompt text. Known refused CLI previews print their plan and exit 2.

`RunRequest.provenance` is an additive, serde-defaulted map of resolution sources. `RunState.invocation` is an optional, serde-defaulted redacted summary persisted from acceptance through settlement and projected by CLI/MCP status. It contains model/effort/perms, timeout/watchdogs, mailbox/MCP choice and billing payer as `{value,evidence,source}`. Evidence levels are `requested` (caller intent, not native enforcement), `runtime` (rhand policy if launched), `declared` (route billing) or `unknown`. Timeout values are a number or `"none"`; their source distinguishes a default from an explicit no-limit choice. Missing native model/effort/payer facts remain null/unknown; legacy records omit the summary. No prompt, persona body, argv or env values appear there. Codex preflight checks retained auth-mode billing for both exec and held paths after hosted validation; the git check remains held-only. Strict-model checks precede the strict ambient billing guard, matching main. Unset watchdogs have source `unset`.

`Harness::preflight(&RunRequest) -> Result<(), Failure>` is an additive, defaulted adapter hook (`Ok(())`). It runs after command translation and hosted validation, before parser construction, launch-file writes, the version probe, and child spawn. It may read retained state but must not spawn processes or modify state. An error uses normal unlaunched settlement, preserving its failure class/code in `result.json`, state and events; a panic becomes an adapter `protocol_error`. Claude uses it to refuse caller flags that would break its provenance stamp (`provenance_conflict`, section 3b "Claude provenance stamp"). Muse uses it to require a retained turn with the requested session identity in its effective XDG/HOME store, resolving relative store paths from the child cwd. A verified absence is `session_not_found`; unknown layout, unreadable or unverifiable retained bytes are `session_unverifiable` (both `invalid_request`), with the checked path, reason and verified retained-format version in the diagnostic. Codex uses it for retained billing checks on both paths and held git checks; the remaining adapters retain the default. This is separate from `HarnessHome.preflight`, the hosted login check. `Harness::preflight_report` is an additive defaulted hook that bridges existing `preflight` implementations and can retain typed billing observations plus evidence alongside a refusal. Codex reports the retained auth mode and resolved `auth.json` source for exec and held paths. Admission settles those facts into the plan’s `route`; unlaunched settlement preserves them in CLI/MCP results. Classification uses the original auth observation before annotating its source path. Existing declaration precedence and contradiction notes remain; with no declaration, API-key auth yields `payg` on an evidence basis. Terminal native outcomes still supply post-spawn billing facts. No auth token is returned, and retained auth is not entitlement or charge proof. Detached launch acknowledges the rhand supervisor before this hook runs; `wait`/`result` expose its persisted typed failure, with no native child launched. The hook is not a promise that no supervisor process or payload stdin write occurred. Retained-store validation does not make the subsequent native open atomic against external deletion.

`Harness::sandbox_probe(req, ctx) -> Result<Option<SandboxProbe>>` is an additive defaulted declaration hook: adapters remain process-free. After retained preflight and deterministic billing/model guards, shared admission executes the declared free local command with the effective launch environment plus its fixed probe overlay. `checks.sandbox` is allowed/refused, or unverified when skipped/unsupported/explicitly disabled. Linux Muse probes its resolved native binary with embedded bwrap and a trivial user/network namespace command; a failed check is `invalid_request / sandbox_unavailable`, before prompt files, version probing or a native model turn. The runtime owns bounded probe execution (five seconds, null stdin, bounded stderr, owned process group). Successful results are cached within the runtime process for one second, keyed by canonical executable identity (device/inode/size/mtime), argv, environment, writer evidence (owner/group/mode, ACLs, account-database fingerprint and file/ancestor identity/timestamps) and namespace/policy context. Muse revalidates that evidence before every cache lookup; unsafe writers cannot reuse a cached success. Failures are always rechecked; fresh CLI invocations probe again. No persistent authority cache is written. This cache avoids immediate repeated preparation without retaining a policy success across long-lived launches or Muse upgrades.

An explicit missing `RHAND_MUSE_BIN` whose basename starts with `muse-bin-` gets an update-specific error only when its parent directory's v3 launcher resolves a current executable. The shared setup/run/describe resolver names the missing path, current binary and launcher, and advises unsetting the override or pointing it at the launcher. It never silently ignores the override; other failures retain the generic executable error. `doctor` reuses this resolution error, including the update-specific Muse advice, in its unavailable reason and version error. When any harness has a nonempty missing binary override, text `list harnesses` names it as `binary: $VAR=<value> (missing)` rather than showing the default binary as the failed lookup.

Muse's verified v3 shell launcher is resolved by its adjacent `.muse-version` selector; symlinks resolve to the native versioned binary. The command launches that pinned executable, preventing auto-update between probe and execution. Launch identity and version capture follow the translated command program, so they refer to that same executable. Unknown Muse launchers fail with a request for `RHAND_MUSE_BIN` pointing to the native executable. macOS probes Seatbelt via sandbox-exec when available (full Muse policy unverified); Windows is unverified in admission. This is local sandbox readiness, not an authority grant or proof of complete isolation.

`RunRequest.disable_sandbox` is additive and defaults false. CLI `--disable-sandbox`, preset `disable_sandbox = true`, and MCP `disable_sandbox: true` explicitly pass Muse `--disable-sandbox`. Existing Muse yolo/native passthrough choices remain effective. Request/state invocation evidence records the choice/source and results warn; preflight is skipped. MCP treats the field as an authority channel requiring a yolo operator ceiling, including when supplied by a preset. Other built-in harnesses reject this field. Continuations retain it unless explicitly overridden (MCP false or a preset false).

`rhand setup muse [--dry-run] [--verbose] [--remove] [--json]` is an explicit CLI administrative action, outside run admission. Default Linux text is one `Muse sandbox: ready (<binary>)` line when already allowed. When a grant is needed on a terminal, it prints the full quoted attachment in a persistent-grant disclosure and the mandatory writer-protection/administrative-withdrawal notice immediately before the explicit sudo password prompt; successful loading plus fresh preflight ends with `Muse sandbox: ready. Grant installed: <profile path>`. Nonterminal callers get `Muse sandbox: needs a one-time sudo grant. Run in a terminal: rhand setup muse` and exit 2. Installation failures name the reason and one next command. `--verbose` shows the full inspection plan during setup; human `--dry-run` retains that same detail without writes. On restricted Linux the full plan shows one canonical-directory `muse-bin-*` AppArmor attachment (`flags=(unconfined) { userns, }`) and its hashed path under `/etc/apparmor.d/`, then uses one sudo process to write/load it. It never changes a sysctl or profiles bwrap. The script refuses symlinks and differing preexisting content. Removal unloads then removes only the stable directory/prefix profile; repeated install/remove is idempotent. `--dry-run` returns the plan without writes; JSON/noninteractive callers never prompt and return exit 2 with `failure.native_code: needs_admin`, the profile and exact human command when privilege is needed. After installation the fresh probe must pass; a successful profile load alone is not success. Unrestricted Linux/macOS check without installation; Windows delegates interactive check/setup to Muse and remains unverified here.

The grant follows the path, not the binary contents: one quoted `<canonical-install-directory>/muse-bin-*` attachment admits future releases and **any suffix**, including empty or unusual suffixes. It covers immediate matching filenames, not nonmatching siblings, subdirectory executables or resolved symlink targets outside the directory. Any local user able to execute matching contents receives the grant. Keep the writer boundary private: preflight is admission, **not revocation**; the loaded grant persists until `--remove`. Setup checks the selected regular executable, canonical ancestors and every existing matching executable before probing or sudo. Every default-sandbox admission rechecks the selected binary, ancestors and account privacy before probing or cache lookup. Foreign owners, world writers, shared/unverifiable group writers and named/default ACL writers fail `unsafe_sandbox_path`. A verified private primary group remains allowed: `/usr/bin/getent` must establish no other primary account or supplementary member. `/usr/bin/getfacl` (the `acl` package) is required on Linux; unreadable or unsupported ACL evidence fails closed, and named writers are refused even if masked today. Plans show owner/mode, `group_write_reason`, `acl_write_reason` and writer fingerprints. Removal skips executable probing and remains available with warnings for unsafe or missing binaries; it never changes permissions. `legacy_profiles` lists older exact grants with separate removal argv only after exact byte/identity verification; foreign files and symlinks receive no removal plan. Pattern `--remove` leaves those legacy grants in place.

JSON retains schema `rhand.muse_setup/v1` and all plan fields. Its `human_command` is plain `rhand setup muse` (plus `--remove` for removal) under default resolution; only an explicitly nonempty `RHAND_MUSE_BIN` adds a shell-quoted override prefix, preserving the caller's actual value, including a launcher path. Default plans therefore do not pin a version that the updater can delete. JSON mode, including `--json --dry-run`, exits 2 with `needs_admin` when administration is required. An unsafe path also exits 2 with its typed refusal. Text-only dry-run exits 0 for an inspectable safe plan. Successful macOS Seatbelt availability checks remain `unverified`, including in describe. Linux diagnostics distinguish restriction enabled, disabled and unknown; when it cannot be established, setup says so and will not guess a repair.

For a known enabled Linux AppArmor restriction, the Muse refusal is `Muse is blocked by this host's AppArmor restriction (<binary>). Run once: rhand setup muse (or pass --disable-sandbox to run without Muse's sandbox; this choice is recorded).` Only this known-restriction diagnostic omits appended probe output. Disabled/unknown AppArmor restriction and macOS Seatbelt failures retain the selected binary, platform note, actual probe diagnostic and explicit `--disable-sandbox` opt-out. Failure class/code remain `invalid_request` / `sandbox_unavailable`.

Before sudo, the setup disclosure says `Installing a persistent grant (sudo): any file matching "<directory>/muse-bin-*", now or later and with any suffix` and its removal lifetime. It is immediately followed by: `Keep the directory, its ancestors and matching files protected from untrusted writers. If that protection fails, an administrator must withdraw the grant with 'rhand setup muse --remove'; preflight checks do not revoke it.` When legacy grants exist, a preceding note says: `Note: N older single-version grants remain installed. 'rhand setup muse --remove' removes only the new pattern grant; older grants require separate removal. Inspect them with 'rhand setup muse --dry-run'.`

`SandboxProbe.verifies_sandbox` is an additive assurance declaration. The runtime executes every declared probe but a successful availability-only probe keeps `checks.sandbox` unverified; only a verified discriminator can mark it allowed. Setup uses the same declaration when classifying its check. Production uses `/etc/apparmor.d`, `/usr/sbin/apparmor_parser` and `/usr/bin/sudo` when present, with no caller override for the privileged locations. The script receives those fixed arguments; tests alone substitute a temporary directory and fake parser. Installation uses an atomic no-clobber hard link from a same-directory temporary file and revalidates expected content before loading. Load failures name any retained profile file. Unload runs with the C locale: only the parser's known "Profile doesn't exist" diagnostic permits file removal after a failed `-R`; other unload errors retain the file and fail loudly.

### Model flags and launch acknowledgment

Resolution selects an explicit harness (CLI, then preset) first. Without one,
an exact `[models.<alias>]` entry wins, including user/project overrides of
built-in family names. Built-in families are `sol`, `terra`, `luna`, `astra`
(Codex), `opus`, `sonnet`, `haiku`, `fable` (Claude), `carbon`, `argon`, `hydrogen`, `neon`
(agy; `argon` and `gemini-pro` point at `gemini-4-carbon`; `flash`, `gemini-flash` and `gemini-flash-yolo` are retired), and `ember` (Muse). Remaining full-ID prefixes are strictly `claude-`,
`gpt-`, `gemini-`, `muse-`, respectively selecting Claude, Codex, agy, Muse.
Unknown model names refuse with exit 2 and `rhand list models` advice. With no
model at all, the existing default harness is retained. Explicit harnesses retain
native-ID passthrough and existing alias/harness conflict checks. Presets remain
supported; simple bundles receive a flags recommendation in text `list presets`.

agy is the native `rhand-agy` ACP adapter. It launches only
`agy acp --dangerously-skip-permissions`; `--perms yolo` is required.
Restricted and native permission requests refuse before spawn. Selection is
`initialize` → `session/new` (or exact-ID `session/resume`) →
`session/set_model` → acknowledgment **and matching scoped config update** →
`session/prompt`. ACP uses newline-delimited JSON-RPC 2.0, with correlated
numeric client request IDs; child request IDs keep their native JSON type.
The matching `end_turn` prompt result proves completion; exit zero alone does
not. `session/load` and fresh-session fallback are never used.

Any `[models.<alias>]` entry on any harness may declare an effort policy via
`efforts` (allowed values) and `default_effort`: (a) when no effort is given by
CLI, role or preset and the alias sets `default_effort`, resolution applies it
with provenance `model-alias:<name>`; (b) when an effort is set and `efforts` is
non-empty, values outside the list are refused; (c) mandatory-effort refusal and
model-ID suffixing (`<id>-<effort>`) remain `agy`-only. `--resume-run` applies
(a) and (b) when switching to an alias with an effort policy, filling an
effort-less prior run with `default_effort` and validating a retained prior
effort against `efforts`.

agy family aliases retain their `efforts` and `default_effort` from `agy models`.
Resolution defaults to `medium`, folds effort into the full model
ID and retains its provenance. Full IDs pass unchanged; separate effort must
agree with the suffix. No model/effort CLI flags are passed to ACP. After every
resume the adapter reselects the resolved model. Selected configuration is a
Notice, not served-model evidence: `model.served` stays absent and
`--strict-model` fails at settlement when served identity is absent. No active billing type or historical session reader
is claimed for agy.

Declared harnesses still replace whole entries and can shadow built-ins, with
one policy exception: registry construction refuses `[harnesses.agy]`,
`[harnesses.gemini]`, and any declared binary whose basename is `agy` or
`gemini`. The error names the winning source file and tells the caller to
delete that table. The former built-in agy declaration is removed. Explicit
`-H gemini` execution refuses with an ACP migration hint. Gemini model IDs
cannot be forced onto other CLI adapters; direct API routes remain permitted.
Opaque wrapper scripts are not detected by this check.

### Native duplex transport

`Harness::run_transport() -> RunTransport` is an additive, defaulted in-process
method. Its default `OneShot` preserves existing adapter behavior. `Duplex`
selects `held_command` and `held_session` during both passive preparation and
managed launch, even when `RunRequest.mailbox` is false. The supervisor owns
all I/O and persists scrubbed outbound frames in `stdin.native` before writing.
It closes input only after the session proves idle and its writes finish.

Mailbox opt-in is independent: only `req.mailbox` opens, polls or reconciles
`mail.ndjson`, enables delivery or adds `tags.rhand_mailbox`. Ordinary agy runs
use duplex without a mailbox. Opting in enables agy mailbox delivery.
Run cancellation retains the existing process-group kill/reap path.
An agy mailbox restart uses native `session/cancel`.

CLI foreground, detached and fan-out launches use the runtime's shared compact
acknowledgment formatter. One stderr line carries
`rhand: run_id=ID harness/model e=EFFORT perms=PERMS t=TIMEOUT | dflt: KEY(SOURCE),... | warn: NOTE | stop: rhand cancel ID`.
Timeout is seconds with `s`, or `none`; absent native model/effort is `-`.
`dflt` is omitted if every displayed field was explicitly set; sources are compact
words (`-m`, `alias`, `preset`, `defaults`, `builtin`, `native`, or retained
provenance). `warn` is omitted without warnings, otherwise limited to eight
words. Full preview diagnostics remain in `describe`; no new result stdout
fields are added by the CLI. The MCP run/start payload adds `ack` containing the
same line, alongside its existing full warning array. Display values are scrubbed
using the existing launch-plan/request redaction before reaching either surface.

## 3. Status semantics (the honesty core)

`RunResult.model.requested` is caller intent after alias resolution;
`model.served` is provider-reported identity only. The additive, serde-defaulted
`model.selected: Option<String>` carries the native client's recorded selection
(client-side configuration evidence; not proof of serving). Codex uses the last
`turn_context.model` in its already-located native rollout; held Codex can also
retain the acknowledged thread response's model. agy uses the acknowledged
`session/set_model` ID. Missing or unreadable evidence never falls back to the
requested model. `model.served_unverified: Option<String>` is present exactly
when `served` is absent in newly settled results, explaining the harness's
capability and missing evidence, including an unreadable Codex rollout. Both
additions are omitted when absent, and older results without them still parse.
Adapters carry selection through additive `Outcome.selected_model`; strict-model
checks continue to use only `served`. Human completion summaries display
`served ? (selected X; unverified: reason)` when selection is available, and
`served ? (unverified: reason)` otherwise.

- `succeeded`: parser saw terminal success evidence (claude `result` with `is_error:false`; codex `turn.completed`; historical Gemini terminal `result` success; agy correlated `session/prompt` result with `stopReason: end_turn`; api requires a `stop_reason` / `finish_reason` plus structured output or non-whitespace text). Exit code 0 without terminal evidence → `failed` / `protocol_error`. A completed API reply with no usable output fails with `protocol_error` / `empty_reply` and keeps served-model, usage, cost and billing evidence.
- **Evidence rule (supervisor-enforced).** An adapter `Outcome` of `succeeded` is accepted only if the parser emitted `TurnCompleted` during the run (the normal path for every native adapter), or `StreamParser::terminal_evidence()` (called after `finish`; default `None`) returns `Some` (used by `rhand-generic`, whose text harnesses have no per-line marker). Otherwise the supervisor downgrades it to `failed` / `protocol_error` ("adapter reported success without terminal evidence"). `RunResult.evidence` names what justified it: `turn_completed@stdout.native:<line>` (the last one), or the parser's string (e.g. generic `success = "exit_code"`). Absent on every non-succeeded result. `crates/rhand-runtime/tests/adapter_evidence.rs` replays every adapter's success fixtures through the real supervisor to keep this true.
- **Run identity and discovery metadata (runtime schema).** `RunState.cwd` is an optional, serde-defaulted absolute directory; existing request cwd paths are canonicalized, and removed/nonexistent paths fall back to absolute resolution. `RunState.tags` is a serde-defaulted `BTreeMap` copied from the resolved request. Both metadata fields are available from durable acceptance through running and settled state, and the same state projection is used by CLI `status`/`runs`/wait state responses and MCP status/list/wait state responses. A settled wait still returns `RunResult` under its existing contract. Old records remain readable and visible in unfiltered lists; missing metadata cannot satisfy a metadata filter.
- **Live native session ID (runtime schema).** `RunState.native_session_id` is optional and serde-defaulted for older records. CLI/MCP status and selected run listings project it from the settled result first, then an existing state value, then the first complete normalized `session_started` event with an ID. This works for already-running older supervisors without rewriting their state files. Ordinary still-running wait responses apply the same projection only when returning, rather than scanning every poll. The streaming reader stops at the first match, skips malformed/unknown/no-ID events, ignores an incomplete final line until its newline arrives, and surfaces I/O errors. No ID is inferred when evidence is absent. A query with no ID scans the current log to EOF; no cache/index is introduced.
- **Read-only and user MCP.** `RunRequest.allow_mcp` is an additive boolean (absent means false), set only by the caller: CLI `--allow-mcp`, MCP `rhand_run`/`rhand_start` `allow_mcp: true`, or a direct runtime request. Presets and defaults cannot enable it. With `perms: read-only` and no opt-in, the runtime requires the selected adapter's `Harness::isolates_mcp()` contract (default false), rather than trusting its id. Built-in Claude supplies strict-empty MCP configuration (`--strict-mcp-config --mcp-config '{"mcpServers":{}}'`); built-in API executes no tools and loads no user MCP. Codex, Muse, agy, Cursor and generic adapters, including declarations shadowing a built-in id, are refused as `failed` / `invalid_request`, `native_code: mcp_isolation_unverified`, before any native process or version probe. The error names the harness and directs the caller to the built-in Claude or API adapter if available and suitable. Otherwise, it tells the caller to stop and ask whoever can grant access. It instructs callers against bypassing the refusal with broader permissions or a different tool. This refusal is unconditional: an incomplete config scan is not proof that MCP is absent.
  - Explicit `allow_mcp: true` requires explicit authority and does not isolate MCP. It permits configured MCP servers outside the shell/file permission restrictions. It does not establish that any server exists or was called. The read-only request keeps its native shell/file permission mapping, but MCP tools can perform broader actions. The opt-in persists as `request.json`'s `allow_mcp: true`; `tags.rhand_mcp_isolation = "none"` persists in both request and result, with a warning in the result. A later `rhand result` or `rhand_result` exposes that qualification.
  - On Claude the opt-in omits rhand's strict-empty configuration and uses the same caller argument list. Over MCP, `allow_mcp: true` is an unverified native authority channel like passthrough: below a `yolo` server ceiling launch is refused, and mailbox send/steer to an opted-in target is refused. An operator-set `yolo` ceiling permits the explicit opt-in with its warning and tags. Native-passthrough ceiling checks still apply. Workspace-write is unchanged and never promised MCP confinement; native and yolo behavior are unchanged. Read-only's MCP exclusion is separate from the native shell/file enforcement limits documented in GOTCHAS.
- **Claude read-only built-in tools.** The adapter passes `--tools=Bash,Read,Glob,Grep` alongside native plan mode, including on resumed and held runs and with `allow_mcp: true`. The [caller argument list](HARNESSES.md#claude-read-only-caller-arguments) can narrow the tools. The defaulted `Harness::validate_extra_args` gets the resolved permission mode and caller arguments. It runs before command translation in admission and resume fingerprinting. Claude preflight repeats the validation before provenance checks, and direct command previews omit the entire rejected list. Invalid arguments return `invalid_request` / `read_only_args`. The command emits one `--tools=…` argument. Claude adds its structured-output tool for a requested schema. Bash runs under native plan permissions. rhand adds no OS sandbox or network block for Claude, so a shell command that plan mode permits can write files or send data.
- **Gemini stderr diagnostics.** After structured result/stream errors, stderr classification still uses the whole retained stderr. Its message prefers the first non-stack eligible line matching that failure class, falling back to the first eligible line; the message stays trimmed to 500 characters. This preserves actionable auth errors such as `IneligibleTierError` and its migration advice when startup notices precede them, without changing class, retryability, native code, reset metadata or error precedence.
- **Honest-run gates (additive core).**
  - `RunRequest.require_billing` (CLI `--require-billing`). Before spawn, a route whose declared billing differs (payg and api_credits are equivalent metered classes), or any billing-sensitive ambient env the route did not set, settles `failed` / `FailureClass::BillingMismatch` without launching, naming the vars and the fix. Also before spawn, a harness with no billing-evidence capability and no route declaring the required billing is refused the same way. The api harness refuses subscription and coding_plan requirements before spawn unless the selected route declares that matching billing class, the effective `RHAND_API_BASE_URL` is a custom endpoint other than `https://api.anthropic.com` or `https://api.openai.com/v1`, and the route sets a non-empty `RHAND_API_KEY` to prevent fallback to ambient metered keys. `rhand run` accepts `--env` overrides for agent harnesses. `rhand call` takes provider configuration from the chosen route and has no `--env` flag. At settle, observed billing that differs from the requirement turns a `succeeded` run into `failed` / `billing_mismatch` (output kept), even when the route declares the required class. Metered classes agree here too. If the adapter returns no billing observation (`None`), the gate uses the declared/effective billing; a declaration-only route remains valid. Unknown billing fails the requirement: absent evidence without a declaration is a refusal, not a pass (`supervisor.rs` `Settle::finish`; test `require_billing_with_unknown_effective_billing_fails`). On a run that already failed, either becomes a warning.
  - `RunRequest.strict_model` (CLI `--strict-model`, MCP `strict_model`; G8) checks the served model against `RunRequest.expected_served` (`*`-only globs, copied from the alias's `served_match`, e.g. `haiku` -> `claude-haiku-*`; for a raw id, the id itself). Before spawn, a harness whose `served_model` capability is `Unsupported` (codex), or a run with no requested model, settles `failed` / `invalid_request` without launching.
  - At settle, under `strict_model`, a served model that is absent or matches no pattern turns a `succeeded` run into `failed` / `FailureClass::ModelMismatch` (outputs kept; the message names requested, served and patterns). Checked at settle, not at first evidence: the mid-stream abort is still open.
  - `StreamParser::abort()` (defaulted `None`) is polled after every stdout line; `Some(failure)` kills the group and settles failed. claude uses it to stop at init `apiKeySource` (not `none`) under `require_billing=subscription` (`native_code` `apiKeySource:<src>`); codex does so on the first line when `auth.json` has `auth_mode=apikey`.
  - Watchdogs: `first_event_timeout_secs` (no stdout line since spawn) and `idle_timeout_secs` (no stdout/stderr) kill the group and settle `failed` / `timeout` with `native_code` `first_event` | `idle`, `retryable`. If the turn had already completed the run settles `succeeded` with a warning. 0 is `invalid_request`. A Notice `no output for N s (stall)` repeats every 300 s of silence (`RHAND_STALL_NOTICE_SECS`). Config presets do not carry these two fields yet; only CLI flags do.
  - Depth guard: children get `RHAND_DEPTH=<parent+1>` (a caller `env` cannot override it); beyond `RHAND_MAX_DEPTH` (default 8) the run settles `failed` / `invalid_request` naming `parent_run_id`.
  - Structured output: on a succeeded run with `output_schema`, rhand validates `structured_output` (else `final_text` parsed as JSON); mismatch, non-JSON or no output is `failed` / `protocol_error` with `native_code` `schema_mismatch`, output kept, no retry. An invalid schema is `invalid_request`.
  - Bounded capture: `RHAND_MAX_LINE_BYTES` (default 16 MiB). The parser sees at most that many bytes of a line; all bytes still go to `stdout.native` / `stderr.log`, and a Notice records the full length. No line is dropped.
  - Provider safety refusal: codex's "This content was flagged for possible cybersecurity risk ..." (stream `error`/`turn.failed`; live capture `fixtures/codex/content-flagged.ndjson`; an `error`-only stream types the same, because the refusal is classified before the retry-notice heuristic even though its text ends "before retrying") settles `failed` / `invalid_request`, `native_code` `content_flagged`, not retryable; claude's `result.stop_reason: "refusal"` is typed the same way (doc-derived shape, synthetic fixture only). `failure_hint` says to rephrase the request.
  - Missing session: `--resume` of an unknown id is `failed` / `invalid_request`, `native_code` `session_not_found` (claude and codex live-verified; Muse 1.4.14 offline echo verified with retained-store preflight), never a fresh session.
  - Redaction (`rhand_runtime::redact_secrets`, pattern-based): bearer tokens, `sk-`/`sk-ant-` keys, `*key=`/`token=`/`secret=`/`password=` values, URL userinfo, applied to failure.message, warnings, `exit.stderr_tail`, billing note/evidence and Error/Notice/Retry events.
  - Exact-value filtering masks recognized credentials of any length, including in `final_text`, `structured_output` and free-text invoker evidence. Other injected values of at least eight bytes are scrubbed in covered streams and diagnostics but can remain in answers. Ambient data and paths can survive. Treat the whole directory as sensitive.
  - For allowed plans outside read-only mode with `allow_mcp=false` the isolation check is inapplicable. A warning explains why an allowed policy check cannot establish native MCP availability. Sandbox evidence is separate.
- **Schemas.** `rhand schema NAME` generates schemas for `run-result`, `event`, `run-state`, `transcript`, `message`, `wait-condition`, `wait-event` and `usage`. Absolute document IDs are distinct from instance fields. See the [schema table](EMBEDDING.md#8-contracts-the-host-can-build-on).
- **Child environment.** `Manifest.billing_sensitive_env` lists provider, billing and model-routing names for conflict reporting. Present names land in `route.conflicts`, and `--require-billing` / `RHAND_BILLING_GUARD=strict` can refuse on them. Every adapter includes the shared caller-session unset list in `CommandSpec.env_unset`, plus any adapter-specific names. This clears inherited Claude, Codex and Muse session markers for every harness, including declared harnesses and duplex transports. Route and adapter unsets apply before route `env_set`, adapter `env_set` (including declared harness `env`), and request `env`, in that order. `RouteInfo.env_unset_applied` includes declared route unsets and adapter unsets that removed a present name. In personal mode the base is the launcher's env. In hosted mode (section 3b) it is the host file's clean environment (`inherit` names plus `[env]`), and the same overlays apply under the run invariant. Before applying explicit environment values, the supervisor removes inherited `SSH_ASKPASS` and `GIT_ASKPASS`, records removed names in `RouteInfo.env_unset_applied`, and defaults `GIT_TERMINAL_PROMPT` to `0`. Hosted mode applies these defaults to names absent from the host file's `[env]` declarations.
- **rhand-internal env.** `supervisor::RHAND_INTERNAL_ENV` (`RHAND_RUNS_DIR` for the launcher's store, plus hook-only `RHAND_RUN_DIR`, `RHAND_RUN_STATUS` and `RHAND_RUN_EXIT`) is removed from every harness child and version probe, even when a caller sets it. Without this, an `rhand` or `cargo test` run inside a detached run wrote into the outer run's store, because `RHAND_RUNS_DIR` overrides `RHAND_HOME`. The documented child contract (`RHAND_RUN_ID`, `RHAND_PARENT_RUN_ID`, `RHAND_DEPTH`) is assigned by the supervisor, and user settings (`RHAND_HOME`, `RHAND_CONFIG`, `RHAND_*_BIN`, …) pass through like any other env. `RHAND_HOST` is deliberately not internal: every hosted child carries it so nested `rhand` calls stay in the environment (section 3b). In hosted mode `RHAND_RUNS_DIR` is also reserved: never copied from the caller and refused in the host file's `[env]`, because it outranks `RHAND_HOME` and would bypass the declared store. The rhand-cli E2E harness (`crates/rhand-cli/tests/common/mod.rs`) also clears every ambient `RHAND_*` from the rhand processes it spawns, so the suite stays hermetic inside an rhand run.
- **Descendants.** Every exit path, including normal completion, reaps leftover members of the run's own process group (`reap_leftover_group`: SIGTERM, 2 s, SIGKILL); a reaped leftover adds a warning. The process-group guard stays armed during this reap and is not counted; it is retired only after the other members are gone. Processes that left the group (setsid) are caught by `ExecOptions.reap_descendants`, which sets `PR_SET_CHILD_SUBREAPER` and, after a timeout/cancel/watchdog/abort/capture kill, SIGKILLs and reaps direct children of the supervisor via `/proc`, except other live rhand supervisors verified by recorded PID/start time on the same boot; spared runs are named with stop hints (see Detached readiness and custody). While the run is live, after the version probe and its guard are reaped, a 100 ms timer reaps exited adopted children by PID, preserving the harness and group guard's own waits. Probe output collection has a 5 s timeout; timeout/error cleanup retains the probe's child handle through kill-and-wait before enabling the timer's scan. It is on for the detached `rhand __supervise` path and a single foreground `rhand run`; off for fan-out and MCP hosts, where siblings share the process and setsid'd grandchildren can still leak.
- **Abandoned runs.** A supervisor that exited but is not yet reaped (a zombie) counts as dead, as do zombie group members (`kill(pid, 0)` alone succeeds for a zombie). State `unknown` with the child group also gone: `rhand wait` / `rhand cancel` settle it `failed` / `harness_crash` ("supervisor and child both gone"); cancel outcome `abandoned_settled`.
- **Security hardening:**
  - Relative binary: a relative harness binary is resolved to a canonical absolute path against rhand's own cwd before the version probe and before chdir to the request cwd.
  - Version probe: billing is validated first (a harness that cannot evidence billing, with no route declaring the required billing, is refused before spawn); only then is the version probe run, with the child's effective (scrubbed) env, not the ambient one. The probe gets its own process group, PDEATHSIG=SIGKILL, a group SIGKILL when it ends, and a group guard (below).
  - Process-group guard (`crates/rhand-runtime/src/guard.rs`): right after spawning the harness child (and the version probe), the supervisor spawns `/bin/sh -c <script> rhand-group-guard <pgid> 3` into that process group. Its stdin is the read end of a pipe whose CLOEXEC write end only the supervisor process holds and never writes. If the supervisor dies by any means (SIGKILL, OOM, a dropped `execute` future), the read returns EOF and the guard sends SIGTERM to its group, waits 3 s, then SIGKILL (itself included). It ignores TERM/INT/HUP/QUIT, so the supervisor's own group SIGTERM leaves it armed. It needs no identity check: a pgid cannot be reused while the guard is a member. On a normal end the guard stays armed through the leftover reap, its pid excluded from the leftover count (retiring it first left a TERM-ignoring member alive when the supervisor was SIGKILLed during the 2 s grace). The reap's final group SIGKILL reaches every member at once, the guard included; the supervisor then reaps the guard before the descendant sweep, so it is never reported as a leftover or an escaped descendant. If the guard cannot be spawned the run continues with a warning (`process-group guard unavailable`). Tests: `crates/rhand-cli/tests/e2e_supervisor_ownership.rs` (SIGKILL a detached supervisor; the harness's and the probe's same-group grandchildren die), `e2e_cleanup_isolation.rs` (`n1_*`: SIGKILL during leftover cleanup), `crates/rhand-runtime/tests/process_ownership.rs` (`s7_*`).
  - Identity-checked cancel: `RunState` persists `pid_start` (supervisor) and `child_start` (child) from `/proc/<pid>/stat` field 22, plus `boot_id` (`/proc/sys/kernel/random/boot_id`) because start times are clock ticks since boot and repeat across reboots. `start_detached` records all three for the supervisor before it returns. Before any signal (the supervisor SIGTERM, the orphan-group reap, and the re-check before its delayed SIGKILL) `rhand cancel` requires the record's `boot_id` to equal the current one and the target's start time to equal the recorded one. For an orphaned child group the group leader must be alive with exactly `child_start`; a leaderless group is never signalled. A record with no `boot_id` (written by an older build) or another boot's id, no recorded start time, a reused pid or a leaderless group is not signalled: outcome `identity_mismatch` (`requested=false`). `RunState` from another boot also reads as `unknown` in `rhand status`. Every `CancelOutcome` carries a `message` sentence; for `identity_mismatch` it names the failed check. The orphan reap itself signals through pidfds (`pidfd_open` + `pidfd_send_signal`, Linux 5.3+): the leader is opened as a pidfd and then re-verified (boot, start time, still in its group), so the check and the signal name the same process. Every live group member is then opened as a pidfd and accepted only while an already-verified member still anchors the group (a pgid cannot be reused while any member exists). SIGTERM goes to every verified member, members found during the 3 s grace are added, and SIGKILL goes to every verified member still alive, including members that outlived the leader. If live processes remain in the group afterwards (they joined after every verified member died, or did not die), the outcome is `orphan_incomplete` (`requested=true`), the message lists their pids, and the run is **not** settled, so it stays recoverable. If `pidfd_open` fails, nothing is signalled (`identity_mismatch`). Live-supervisor cancellation also opens its own pidfd before checking the recorded start time, then sends SIGTERM through that descriptor. If the supervisor exits before the signal (`ESRCH`), cancel falls through to orphan evaluation. No pidfd is persisted. Tests: `crates/rhand-runtime/tests/process_ownership.rs` (`s4_*`), `cleanup_liveness.rs` (`n2_*`, `df0014_*`), `process_store_security.rs`, `event_launch_security.rs`.
  - Store permissions: the store root is created 0700; run dirs are 0700 and files 0600, created no-follow (`O_NOFOLLOW`, tmp files `O_EXCL`). A root owned by another uid, or group/world-writable (`mode & 0o022`), is refused with a `Config` error naming the fix.
  - Evidence capture: a write or flush failure on `stdout.native` / `stderr.log` (or failing to open them before spawn) kills the group, drains without parsing so nothing unsaved is delivered, and settles `failed` / `protocol_error` ("evidence capture failed: ..."), even if the harness reported success.
  - Prompt and persona on argv: cursor's prompt has no private channel, so it stays on argv and every cursor run warns (`PROMPT_ARGV_WARNING`). Codex's persona also travels on argv, as `-c developer_instructions=<TOML string>` (`PERSONA_ARGV_WARNING`), because codex 0.163 has no additive file channel: `model_instructions_file` replaces codex's built-in coding instructions (one live sample each: about 7k fewer input tokens with the file, versus the no-persona total plus roughly the persona with `developer_instructions`), while `developer_instructions` adds to them, matching claude's additive `--append-system-prompt-file`. While the run lasts the persona is readable by other local accounts through `ps` and `/proc/<pid>/cmdline`; the warning says so, and personas on shared hosts must not hold secrets. The persona is TOML-escaped (quotes, backslashes, every control character including DEL) so hostile text can neither inject config keys nor change the value's type. A persona whose encoded argument reaches Linux's `MAX_ARG_STRLEN` (131072 bytes, NUL included) is refused before spawn as `invalid_request`, never an `E2BIG` spawn failure. Persona with `--resume` stays `unsupported`. No named opt-in flag for argv exists ("not yet").
- Supervisor overrides: killed by timeout → `timed_out` (failure.class `timeout`); killed by cancel/signal → `cancelled`.
- **Ownership claim (narrowed).** rhand owns the **direct child and its process group** (pgid == child pid, PDEATHSIG=SIGTERM, and the process-group guard, so the group dies with the supervisor even when the supervisor is SIGKILLed). Descendants that leave the group (setsid, double-fork into a new group) are not tracked, except by the detached supervisor's subreaper sweep (see Descendants below). `rhand cancel` on a run whose supervisor is dead but whose recorded `child_pid` group is alive kills that group (SIGTERM, 3s, SIGKILL, per verified member through pidfds; see the identity-checked cancel note above) only after the identity checks pass, then settles the run `cancelled` with a synthesized result (`settle_orphan`) and reports `orphan_reaped`. If live processes remain it reports `orphan_incomplete` and settles nothing. `start_detached` records the supervisor pid before returning, and the supervisor catches SIGTERM from birth, so cancel right after `--detach` settles `cancelled`.
- **Secrets.** The runtime learns credential **values** before creating `request.json`: header flags (`--header`, `--headers`, `--http-header[s]`, `--custom-header[s]`, `-H`, including joined forms), credential flags, header env maps, resolved route/request env, declared-harness argv/env, endpoint userinfo/key query values, and each adapter's `Harness::secret_sources` declarations. Codex declares native TOML configuration and `-c`/`--config` overrides (`http_headers`, `env_http_headers`, `env_key`, bearer-token inputs); the API harness declares its standard/fallback key variables. Known credentials become `"<redacted>"` on request, native logs, events, answers/structured output, results, notices, and session-index metadata; there is no minimum length or answer exemption for confirmed credentials. Header/env names, JSON keys, protocol enums and routing/identity fields remain visible; legal values such as `prompt`, `native`, `id` and `text` cannot rewrite their structure. Ambient header discovery is scoped to the selected harness's declarations or explicit overlays. Raw JSON capture scrubs decoded string values, including Unicode escape spellings, while preserving keys and protocol tags. Injected values also enroll their JSON-escaped form for serialized stdin frames and non-JSON diagnostics. Limit: that enrolled form is serde's canonical escaping, which leaves non-ASCII characters raw, so an injected value containing a non-ASCII character that the harness prints ASCII-escaped (`é`, e.g. Python `json.dumps` defaults) on a line that is not whole-line JSON survives in the raw logs (observed in `stderr.log`); all-ASCII values and whole-line JSON are covered. Native streaming `text`/`delta`/`content` fields retain possible credential prefixes across records before persistence; JSON keys and known protocol tags stay intact. An over-cap native line in a credential-bearing run is masked whole. Credential-bearing prompt/schema files retain their original bytes in sealed anonymous Linux memory files, read by the native child through the supervisor's `/proc/<pid>/fd/<n>` path; the run directory contains only the redacted evidence copy. Descriptor lifetime covers child exit and pipe drain, so native input is preserved without a plaintext disk copy. Other injected env values retain the legacy 8-byte exact-value scrub and answer exemption. Detached runs receive the original request plus env and host snapshot on the `__supervise` child's stdin pipe (`DetachedPayload`, then EOF); real credential arguments never need a disk copy. Missing redacted inputs fail `invalid_request` before launch. Adapter-aware callers use `App`; low-level `RunStore::create` knows only request-local input shapes.
- **Invoker.** `RunResult.invoker = {kind: agent|human|unknown, evidence[]}`. Precedence: `RHAND_INVOKER=agent|human`; inherited `RHAND_RUN_ID` ("parent rhand run <id>"); agent env markers by name (`CLAUDECODE`, `CLAUDE_CODE_ENTRYPOINT`, `GEMINI_CLI`, `CODEX_*THREAD*`/`CODEX_*SANDBOX*`, `MUSE_SESSION_ID`, `MUSE_THREAD_ID`); stdin+stdout both TTYs → human; else unknown. In hosted mode the invoker is classified from the caller's original environment before it is replaced and then pinned (`current_invoker()` returns the pin first), because the hosted environment no longer carries those markers. Detached runs classify in the caller (which has the TTYs) and pass it on stdin. Children always get `RHAND_RUN_ID=<this run>`, plus `RHAND_PARENT_RUN_ID` when nested (`RunResult.parent_run_id`); `RHAND_INVOKER` is not inherited. Settled runs with a `native_session_id` append `{native_session_id, harness, run_id}` to `<runs root>/../index/sessions.ndjson`; `RunStore::lookup_session(id)` answers "did rhand launch this session?".
- **Billing guard.** Non-empty `route.conflicts` adds a warning ("billing-sensitive env present: …"). With `RHAND_BILLING_GUARD=strict` the run is not launched: `failed` / `invalid_request` naming the vars and the fix (unset them, `--route <subscription route>`, or an explicit api route).
- **Billing facts.** Before it, `RunResult.route` carried `declared_billing` (from the route), `evidence` (native, e.g. claude `apiKeySource`) and `conflicts` (ambient billing-sensitive env names). Three fields were added to `RouteInfo` (additive, serde-default): `effective_billing` (the route's declaration when given, else what native evidence proves, else `unknown`; never `subscription` from absence of evidence), `billing_basis` (`declared` | `evidence` | `declared+evidence` | `none`) and `billing_note` (one sentence explaining the verdict and, when unknown, how to make it certain). The verdict logic lives in `rhand-runtime/src/billing.rs`; if evidence contradicts a declaration the declaration is kept and a warning says so. This is reporting precedence only: `require_billing` gates independently on the observation and fails a contradictory success. Also added: `RunResult.native_session_path` (the harness's own session file for `native_session_id`, best effort; `null` for mock runs). The lookup tries `SessionReader::find` by exact id first, then a cwd-filtered `list` (newest 200), capped at 2 s; a lookup that exceeds the cap, errors or panics adds a warning (`native_session_path lookup exceeded 2s ...`) instead of leaving the path silently absent. Not found is `null` without a warning. Observed verdict for a Claude run with no route and `apiKeySource: none`: `effective_billing: subscription`, `billing_basis: evidence`. Treat that as the adapter's reading of one native field, not an invoice; `usage.cost_usd` stays the harness's own list-price estimate (`cost_source: native_reported`), never proof of what was billed.
- `@self` binary: `manifest.default_binary == "@self"` resolves to the running rhand executable; `$<binary_env>` still wins.
- Typed failures come from native evidence first (stream error events, then stderr patterns, then exit code). `reset_at` only if the harness reported it.
- `model.served` only from native evidence (init/result events), never copied from `requested`. Codex reports no served model on any surface (its rollout holds only the configured model), so `model.served` is always absent and `--strict-model` is refused for codex; see HARNESSES 2.6.
- **Usage semantics.** `usage.input_tokens` is uncached input. The input classes are disjoint, and the full prompt is `input_tokens + cache_read_tokens + cache_write_tokens`. Codex and OpenAI-compatible endpoints report a total including cached tokens, so rhand subtracts the cached part. Claude and the historical Gemini CLI report uncached input natively. Muse Code is passed through verbatim (undocumented). `output_tokens` is as reported, and its overlap with `reasoning_tokens` varies by harness. agy ACP maps `inputTokens`, `outputTokens`, `cachedReadTokens` and `thoughtTokens` once per prompt. Its input excludes cache reads and its output includes thought tokens. Missing fields remain absent. `cachedWriteTokens` and `totalTokens` stay available in `stdout.native`.
- `route.declared_billing` comes from the route; `route.evidence` from native events (e.g. claude init `apiKeySource`); `route.conflicts` lists ambient billing-sensitive env keys present (names only).

## 3a. Config trust layers, `@self`, and the `api` harness

- **Config layers (`rhand-config`).** Built-ins (`defaults.toml`), then the user file (`$RHAND_CONFIG`, else `~/.config/rhand/config.toml`), then `./.rhand.toml`. `RHAND_NO_USER_CONFIG=1` means built-ins only. Under `RHAND_HOST` (section 3b) the user layer is the host file's `config` (or none: built-ins only, and `./.rhand.toml` is not read). A later map entry replaces the earlier one whole (not field-wise). Unknown keys fail loud (`deny_unknown_fields`).
- **Route options (`[routes.<name>]`).** Routes inherit the `[routes.*]` trust rules (built-in, user/host config, or project config only under `RHAND_TRUST_PROJECT=full`) and support three optional fail-closed fields enforced on run, `describe`, and resume (`--resume` and `--resume-run`):
  - `env_files = { VAR = "<path>" }`: reads `VAR`'s value at resolve time (`~` expands to `HOME`; one trailing `\n` trimmed) and adds it to `route.env_set`, where it receives the same redaction and secret scrubbing as inline route env. A variable present in both `env` and `env_files` is a config error at load. Resolution refuses loudly (naming the variable and path, never the contents) unless the target is a regular file (verified via `lstat` and `O_NOFOLLOW`, never a symlink), owned by the current effective uid, with no group or other permission bits (mode errors print `chmod 600 <path>`), non-empty, and a single UTF-8 line without NUL or CR/LF.
  - `models = ["<native id>", ...]`: restricts runs on the route to the listed native model IDs after alias and effort resolution (empty lists fail at config load). Without a caller, role or preset model, resolution uses the route's own `model` when it is in `models`, else refuses listing the allowed IDs; `--resume-run` checks the inherited prior model when the continuation does not override it.
  - `expires_at = "<RFC 3339 with offset>"`: unparseable or offset-less timestamps fail at config load. At or after expiry (or when less than one whole second remains) the route refuses naming the expiry. Before expiry, any longer wall-clock timeout — requested, default, inherited on resume, or unbounded (`--no-timeout` / preset `0`) — is capped to the whole seconds remaining (rounded down) with provenance `timeout_secs: "route_expiry"` on `describe`, `status`, foreground, and detached runs; shorter explicit timeouts are left alone.
  - `rhand list routes` (text and `--json`), MCP `rhand_list what=routes`, and `rhand describe` (`plan.route`) display `models`, `expires_at`, and `env_files` variable names and paths, never file contents.
- **Run time limit (`timeout_secs`).** Precedence: caller `--no-timeout` or `--timeout` > preset > `defaults.timeout_secs` (built-in 3600) > none (subject to route `expires_at` capping above). `--no-timeout` explicitly removes the wall-clock limit, resolves to no `timeout_secs` on the request and records provenance `timeout_secs: "cli"`; it conflicts with `--timeout` on both `run` and `describe`. It is a caller-only override, with no new RunRequest field. CLI `--timeout 0` remains refused (`timeout must be >= 1 second`), and so is `Some(0)` from a direct runtime caller. A **preset** `timeout_secs = 0` continues to mean no wall-clock limit: resolution yields no request value without falling back to the default, with provenance `timeout_secs: "preset:<name>"`. First-event and idle watchdogs are unaffected. MCP `rhand_run`/`rhand_start` accept boolean `no_timeout` (default false); true conflicts with `timeout_secs`, while false permits an explicit timeout. MCP `timeout_secs` keeps `minimum: 1`; its zero form remains preset-only. Config resolution also rejects both caller overrides together. `rhand wait` has no `--no-timeout` option and its timeout never cancels a run.
- **Project file trust.** `./.rhand.toml` can redirect execution, so it is read only when trusted: `RHAND_TRUST_PROJECT=1|true|yes`, or its canonicalized directory is in the USER config's `trusted_projects`. Untrusted means the file is not read or parsed at all (a hostile or broken file cannot fail the run) and `Config.notices` gets a message. A trusted project file may define presets, models, personas, persona_dirs and defaults; `[harnesses.*]` and `[routes.*]` are a teaching error unless `RHAND_TRUST_PROJECT=full` (env only), and `trusted_projects` inside a project file is always an error. A trusted (non-full) project file also cannot raise privileges: setting `perms`, `extra_args` or a route (in a preset or `[defaults]`) is a teaching error unless `RHAND_TRUST_PROJECT=full`. The CLI prints `Config.notices` to stderr once per process (`rhand: notice: ignored ./.rhand.toml (untrusted project config; ...)`).
- **`@self`.** A manifest with `default_binary == "@self"` resolves to the running rhand executable (after the `$<binary_env>` override). `rhand doctor` labels the source `[@self]`.
- **Two launch verbs share the engine.** `run` starts an agent harness. `call`
  requires an `api` route as its provider and sends one stateless request. The
  CLI and MCP agent entry points refuse direct API targets, including attempts
  to resume an old API run. Call records retain harness `api` and use the same
  admission, supervisor, store and handle commands. MCP `rhand_call` waits for
  the result. The CLI exposes detach and settlement hooks.
- **Provider route fields.** `model` sets the default native model. Optional
  `default_effort` applies when the caller omits `-e`, with provenance
  `route:<name>`. Optional `served_match` applies only when the native model
  sent equals that route's default. The normal mismatch warning remains.
- **The `api` adapter runs in a child process.** `Api::command` returns `{program: @self, args: ["__api"], stdin: <ApiRequest JSON>}`. The `rhand __api` subcommand is dispatched in `rhand_main()` before clap (it speaks a raw stdin/stdout protocol and answers `--version` itself) and calls `rhand_api::child_main()`: one blocking HTTP POST, then stdout lines: an `rhand_api_meta` line (wire, URL, model, the name of the key env var, offered tool names, and merged request body keys), then the raw provider body or an `rhand_api_error` object. The adapter parses that like any other stream, so timeouts, cancel, detach, the run store and the evidence rule are identical to CLI harnesses. Billing evidence is `api key from RHAND_API_KEY` (no payer claim, so a declared route such as `payg` or `coding_plan` stands; no-route runs settle `unknown`) or `metered api key from <ENV NAME>` for standard fallback keys (proving `payg` whenever `RHAND_API_BASE_URL` is absent, blank or a default wire endpoint); non-metered `--require-billing` requires a route declaring that class, a custom effective `RHAND_API_BASE_URL`, and a non-empty route `RHAND_API_KEY`. Routes `deepseek`, `openrouter`, `anthropic`, `openai`, `minimax` set the wire, base URL and key (`RHAND_API_WIRE`, `RHAND_API_BASE_URL`, `RHAND_API_KEY`).
- **Session index.** Every settled run with a `native_session_id` appends `{native_session_id, harness, run_id}` to `<runs root>/../index/sessions.ndjson`; `RunStore::lookup_session(id)` answers "did rhand launch this session?".

### Roles and ceiling sources

An operator defines `[roles.<name>]` in user config and selects one with
`rhand run --role <name>` or the `role` field on MCP `rhand_run` and
`rhand_start`. Explicit caller fields override the role's own fields.
An optional preset supplies fields the role leaves open, followed by defaults. `--role` conflicts with
`-c` / `--preset`. A selected role sets `tags.role`. A matching explicit
tag is allowed and a conflicting one fails resolution. A tag by itself
adds a label. Built-ins ship zero roles. Project config may not declare roles
or set `role_ceilings_file`, including at `RHAND_TRUST_PROJECT=full`.

Set `model`, name an existing `preset`, or set both. A role also accepts
`harness`, `effort`, `perms`, `route`, `persona`, `timeout_secs`,
`first_event_timeout_secs`, `idle_timeout_secs` and `require_billing`.
Model-to-harness inference applies when no harness is configured. Use a
preset for `extra_args` or `disable_sandbox`. Inline ceilings require a
positive integer `context_ceiling` and an integer `reserve_tokens` from zero
to ceiling minus one (default 50,000). `description` and `memory_floor_mib`
are metadata. `on_ceiling` defaults to `"advise"`, its sole active value.

The user config may set `role_ceilings_file` to an absolute JSON path. In that
case omit the inline ceiling and reserve. The read-only adapter uses
`version: 1`, `roles[<name>]` and the top-level `reserve_tokens`. These
values are mandatory. An unreadable or invalid file or missing entry yields
a config error at explicit role resolution and names the file. The file's
owner adds new entries.

`rhand list roles --json` emits one compact document with
`schema: "rhand.roles/v1"` and `roles` keyed by role name. Each entry has
the optional preset, the role's own run fields, `context_ceiling`,
`reserve_tokens`, `on_ceiling`, `memory_floor_mib`, `description` and
`ceiling_source`. Absent optional fields are null. `ceiling_source` is `"user_config"` for inline
values and the absolute file path for owner-supplied values. The text form
prints one line per role with the effective policy and source.

## 3b. Hosted mode

Contract for `RHAND_HOST`. User-facing guide: [EMBEDDING.md](EMBEDDING.md). With `RHAND_HOST` unset, none of this runs (see the personal-mode deltas at the end of this section).

**What it is.** A host declares one environment in one TOML file; rhand replaces its own process environment with that environment at startup, validates every harness locator in it, and then runs as usual. Hosted means *isolated or refused*: where rhand cannot keep a promise it exits 2 or settles the run `failed` without launching.

### Host file

```toml
store  = "/srv/acme/rhand"              # required, absolute. Runs: <store>/runs; index: <store>/index
config = "/srv/acme/rhand-config.toml"  # optional, absolute, must exist. Absent = built-ins only
inherit = ["PATH", "LANG", "LC_*"]       # optional. Replaces the default whole
[env]                                    # required; must set HOME
HOME = "/srv/acme/home"
CODEX_HOME = "/srv/acme/codex"
```

- `deny_unknown_fields` at the top level; `[env]` values must be strings. The file must be a regular file owned by the euid with `mode & 022 == 0`. Every path is absolute, with no `~` and no `..` component. There is no `${VAR}` expansion in the host file (it would read the operator's environment); a route's `${VAR}` in the host's `config` reads the environment view, so route keys come from `inherit` or `[env]`.
- `[env]` names must be non-empty with no `=` and no NUL; values no NUL. This is checked before anything is applied, because `set_var` panics on these and the apply point is outside `catch_unwind`.
- Default `inherit`: `PATH`, `LANG`, `LANGUAGE`, `LC_*`, `TERM`, `COLORTERM`, `TZ`, `USER`, `LOGNAME`, `SHELL`, `TMPDIR`. Trailing-`*` globs only. `HOME`, any `RHAND_*` name and every known locator variable are forbidden in `inherit`, including a glob that could match one (`XDG_*`, `R*`, `*`): exit 2.
- Read once per process; `__supervise` takes a snapshot from its launcher instead of re-reading.

### Environment view and apply (`rhand-runtime/src/host.rs`)

`rhand_main` calls `host::apply()` after argument parsing and before the tokio runtime (the process is single-threaded there), except for `__supervise` (snapshot) and `__api` (dispatched earlier, a harness child). Given the caller's env P and the file H:

1. Validate H and the declared `HOME` (exists, directory, euid-owned, not group/world-writable, not the passwd home or inside an anchor). rhand's own `HOME`, `store` and `config` are checked against the anchors before the config file is opened.
2. Build E: `inherit` names from P (present and non-empty), then `[env]` (wins), then rhand's locators `RHAND_HOST=<canonical H>`, `RHAND_HOME=<store>`, exactly one of `RHAND_CONFIG=<config>` / `RHAND_NO_USER_CONFIG=1`, then the invocation's plumbing copied from P: `RHAND_RUN_ID`, `RHAND_PARENT_RUN_ID`, `RHAND_DEPTH`, `RHAND_MAX_DEPTH`, `RHAND_INVOKER`, `RHAND_BILLING_GUARD`, `RHAND_MAX_LINE_BYTES`, `RHAND_STALL_NOTICE_SECS`. With no `config`, `RHAND_NO_USER_CONFIG=1` also skips `./.rhand.toml`.
3. Reserved, never copied from P and refused in `[env]`: `RHAND_HOST`, `RHAND_HOME`, `RHAND_CONFIG`, `RHAND_NO_USER_CONFIG`, `RHAND_RUNS_DIR` and the plumbing names. Other `RHAND_*` names (`RHAND_TRUST_PROJECT`, `RHAND_<ID>_BIN`, ...) are allowed in `[env]`. A shell `RHAND_HOME` / `RHAND_CONFIG` / `RHAND_NO_USER_CONFIG` that differs from E prints one `rhand: notice:`.
4. Pin the invoker from P, capture the six display variables (`rhand login` only), clear the process env and set E. From here every lookup (config, store, personas, session readers, codex billing, binaries, child env) follows E.
5. Validate every locator of every registered harness (below), once per process, in `context::load()` and in plain `doctor` and `login`. Failure is fatal in every verb.

### Locators and anchors (core additions)

`Harness::home() -> Option<HarnessHome>` (defaulted `None`) declares where a harness keeps state and login. All types are additive, derive `JsonSchema`, and the deserializable ones are `deny_unknown_fields`:

- `HarnessHome { locators, auth_env, preflight, login_args, status_args, ancestors }`; `login_args: None` = no login command, `Some([])` = run the bare binary; `status_args` empty = no status command; `auth_env` = names whose non-empty value is an auth path without a stored login; `preflight` = refuse before spawn when no auth path applies.
- `Locator { kind: LocatorKind (config | data | sessions | auth_file), env: [EnvPath { var, under }] (relocation variables in precedence order, each with the sub-path under its value), under_home, depth }`; `depth` is the number of levels the guard scans (0 = a file).
- `Ancestors { from_git_root, files }`; `Harness::ancestor_exclusion(globs) -> Option<AncestorExclusion { prepend_args, conflicting_flags }>` (defaulted `None`).
- Declared harnesses give the same facts in a `[harnesses.<id>.home]` table (`GenericSpec.home`, [adapters/generic.md](adapters/generic.md)), except `ancestors`: a `home` table that declares it is rejected at config load, including under a shadowed built-in id, so a declared harness always runs hosted as `unverified`.

Built-in locators (verified against the pinned binaries, `fixtures/<h>/README.md`; per-harness detail in [HARNESSES.md](HARNESSES.md) section 5):

| Harness | Locators (relocation variable → default under `HOME`, depth) |
|---|---|
| claude | config `CLAUDE_CONFIG_DIR` → `.claude` (3); auth file `CLAUDE_CONFIG_DIR/.credentials.json` (0); global state `CLAUDE_CONFIG_DIR/.claude.json` → `.claude.json` (0); Anthropic profile store `ANTHROPIC_CONFIG_DIR`, else `XDG_CONFIG_HOME/anthropic` → `.config/anthropic` (2) |
| codex | config `CODEX_HOME` → `.codex` (1); auth file `CODEX_HOME/auth.json` (0); sessions `CODEX_HOME/sessions` (4) |
| gemini | config `GEMINI_CLI_HOME/.gemini` → `.gemini` (2) |
| muse | config `XDG_CONFIG_HOME/muse` → `.config/muse` (1); auth file `MUSE_AUTH_PATH`, else `XDG_CONFIG_HOME/muse/auth.json` (0); data `XDG_DATA_HOME/muse` → `.local/share/muse` (2) |
| cursor, api | none (`unverified`) |

**Anchors** are computed from the account's passwd entry (`getpwuid_r(geteuid())`, not `$HOME`): every locator default of every registered harness, rhand's own `~/.config/rhand` and `~/.local/state/rhand`, and the passwd home itself as an exact match. A candidate path is normalized by resolving the longest existing prefix with `lstat`/`readlink` and appending the rest lexically (`..` is rejected), so a path that does not exist yet is still recognized and a symlinked alias is caught.

**The guard.** For each locator, resolved in E (first set variable plus its sub-path, else `HOME` plus `under_home`): the normalized path must not equal or sit inside an anchor; if it exists, every entry down to `depth` is `lstat`ed and each symlink's normalized target must not be inside an anchor; a target that cannot be resolved fails closed, and so does a dangling symlink anywhere in a locator's ancestry. The store's own descendants (`<store>/runs`, the index directory) and a detached supervisor's `RHAND_RUNS_DIR` pin are guarded the same way. A scan is capped at 200,000 entries per process, then fails closed. Exit 2, naming the locator, the variable it came from, what it resolved to and the fix. The guard only `lstat`s and canonicalizes; later billing readers read metadata (codex `auth.json` `auth_mode`) from the validated hosted credential.

### Run invariant, cwd and ancestor rules, preflight (in `supervisor::execute`)

All of these settle the run `failed` before the parser is built, with a `native_code`, and name the fix. `child_env` is computed once, right after `harness.command()`, so validation and spawn use the same environment.

| `native_code` | `failure.class` | Condition |
|---|---|---|
| `host_locator_override` | `invalid_request` | After every overlay (route `env_unset`/`env_set`, adapter `env_unset`/`env_set`, declared-harness `env`, request `env`) the child env must hold each **protected name** with exactly its E value, or lack it exactly when E lacks it. Protected: `HOME`, `RHAND_HOST`, `RHAND_HOME`, `RHAND_CONFIG`, `RHAND_NO_USER_CONFIG`, `RHAND_RUNS_DIR`, every locator variable of every registered harness, every `[env]` name. The message names the name, the overlay source and the fix |
| `host_cwd_personal` | `invalid_request` | cwd equals the passwd home or is inside an anchor |
| `host_settings_conflict` | `invalid_request` | claude `extra_args` carry `--settings`, `--settings=...`, `--setting-sources` or `--setting-sources=...` (a second `--settings` replaces rhand's `claudeMdExcludes`); codex `extra_args` carry `-C...`, `--cd`, `--cd=...` or `--worktree` (all move codex's working directory past the cwd checks); the `--setting-sources` message says its effect on rhand's flag settings is unverified |
| `host_ancestor_personal` | `invalid_request` | codex, cwd inside the passwd home, and `<home>/AGENTS.md` or `AGENTS.override.md` exists (codex's instruction root is configurable, so the git root is not trusted to bound the walk). Decided by a pure function |
| `host_not_logged_in` | `auth`, not retryable | codex preflight (`preflight = true`, no non-empty `auth_env` value): `auth.json` is not a regular file, `CODEX_API_KEY` absent or empty, and nothing selects another provider (`--oss`, `--local-provider`, `-p/--profile`, `-c model_provider...`/`profile...`, or a `model_provider` or `profile` key in `$CODEX_HOME/config.toml`; a config parse error skips the preflight) |
| `host_keyring_store` | `auth`, not retryable | the same preflight conditions, and the effective `cli_auth_credentials_store` is `keyring` or `auto` (applies even when `auth.json` exists: a keyring is shared across homes). The effective value is the last `-c cli_auth_credentials_store=...` override in the run's `extra_args` (`-c k=v`, `-ck=v`, `--config k=v`, `--config=k=v`), else `$CODEX_HOME/config.toml`; an argv `file` is allowed |
| `host_snapshot_missing` | `protocol_error` | `__supervise` has `RHAND_HOST` but the snapshot in its payload is absent, empty or malformed. Under a host `__supervise` always settles the record (never left running) |
| `host_guard` | `invalid_request` | `__supervise` under a host: the supervisor's own startup checks (config load and registry/locator validation with the snapshot active) failed; the record settles `failed` |
| `host_not_applied` | `protocol_error` | `RHAND_HOST` is set in a process that never applied it (a library caller) |

**Claude ancestor exclusion.** Claude loads project instructions from every ancestor of the cwd, and the passwd home is an ancestor of every repository under it. With cwd inside the passwd home, rhand prepends `--settings '{"claudeMdExcludes":[<home>/CLAUDE.md, <home>/CLAUDE.local.md, <home>/AGENTS.md, <home>/.claude/**, <home>/.agents/**]}'` and records the globs (a JSON array string) in `tags.rhand_ancestor_excludes`. The setting merges additively with the host's own settings; a second `--settings` replaces it, hence `host_settings_conflict`. Because `command()` already sets one `--settings` (the provenance stamp), the supervisor hands the prepend to the defaulted `Harness::apply_prepend(args, prepend)` (default: insert before the argv), and Claude folds `claudeMdExcludes` into its existing `--settings` object, so the child still sees exactly one (a key on both sides is refused, never overwritten). Limits: the files are still opened and filtered; intermediate ancestors between the passwd home and the repository still load.

**Claude provenance stamp.** Every claude session rhand starts (plain, held, fresh, resumed; personal and hosted) carries one `--settings` whose Stop hook is `true # rhand-provenance v1 origin=rhand session=<id>` (`rhand_claude::provenance::STAMP_COMMAND`). Claude logs each firing as a `system`/`stop_hook_summary` transcript line carrying the command, once per completed turn, so a classifier can tell a rhand-driven transcript from the user's own. `<id>` is the transcript's own session id, known before spawn: a fresh run mints a UUID v4 and passes `--session-id=<id>`; a resume uses the `--resume` id, which must be a UUID (`-p --resume` also accepts a session title, whose id rhand could not know; refused `unsupported`). The id must fully match `[0-9A-Za-z-]+` because it is embedded in an executed shell command. The stamped id equals `RunResult.native_session_id` and the transcript file name (live, `paid_claude_provenance_stamp`). Claude's `preflight` refuses `extra_args` that would break the self-reference with `invalid_request` / `native_code` `provenance_conflict`: `--settings` (a later one replaces rhand's), `--session-id`, `--fork-session`, `--resume`/`-r`, `--continue`/`-c`, `--from-pr`. Flag settings survived `--setting-sources` in personal mode on 2.1.317. Hosted admission refuses it and `--settings` as `host_settings_conflict` when they reach the hosted check. Read-only caller argument validation runs earlier and can return `read_only_args`. Limits: a session that never completes a turn (cancelled or killed before its first Stop, or a local slash command) has no stamp; `rhand describe` (and the redaction preview) mint a different id than the real launch.

### Tags

Every hosted run carries, in `request.json` and `RunResult.tags`: `rhand_host` (canonical host file), `rhand_isolation` (`isolated` only when the harness declares locators and an `ancestors` rule, i.e. claude and codex among the built-ins; else `unverified:no locators declared` or `unverified:ancestor instructions not verified for <h>`, with a warning; always the latter two for a declared harness), and, for claude under the passwd home, `rhand_ancestor_excludes`. `rhand doctor --probe` runs that never launch carry the same tags. No `RunRequest`, `RunResult`, `Event` or schema field changed; the `native_code` strings above are not enum variants. `failure_hint` for class `auth` on a run tagged `rhand_host` says `this run used <file>; a human must run `RHAND_HOST=<file> rhand login <h>`: it is interactive ... Agent: report the missing login instead of retrying` (login is interactive, so an agent reports and does not retry).

### Propagation

| Process | Environment | Applies H? |
|---|---|---|
| `rhand <verb>` with `RHAND_HOST` | above | yes |
| `rhand __supervise <id>` | the launcher's process env (= E) plus its `RHAND_RUNS_DIR` store pin | no: it installs the `HostSnapshot` (parsed H, E, effective `inherit`) from `DetachedPayload.host` before any check, so editing H after launch cannot move a run |
| `rhand __api` | a harness child: E plus the route's keys | no (dispatched before apply; re-applying would drop the route's `RHAND_API_KEY`) |
| harness child | `child_env` from E with overlays checked by the run invariant | n/a |
| nested `rhand` run by a hosted agent | inherits `RHAND_HOST` | yes: the hosted rules apply to its own children and, for fixed H and inputs, it gets the same E apart from attribution (`RHAND_RUN_ID`, `RHAND_PARENT_RUN_ID`, `RHAND_DEPTH`) |

E travels in `DetachedPayload` over the stdin pipe only, never on disk.

### Native mount

- **Non-Rust host:** run `rhand <argv>` with the whole environment and `RHAND_HOST` set. The host builds no environment of its own.
- **Rust host:** `rhand-cli` is also a library (`rhand_cli`) with three public functions. `internal_main()` is called first in the host's synchronous `main`: when `argv[1]` is `__rhand`, `__supervise` or `__api` it runs rhand (`__rhand` → `rhand_main(["rhand", argv[2..]])`; the others → `rhand_main(["rhand", argv[1..]])`) and exits; otherwise it returns. `command(args, host: Option<&Path>) -> io::Result<Command>` returns `current_exe() __rhand <args>` with `RHAND_HOST` set when `Some` and `PR_SET_PDEATHSIG = SIGTERM` on the child (it follows the spawning *thread*; a getppid check closes the exit race). `current_exe()` failure is an error, never a fallback to a `rhand` on `PATH`. Every verb runs out of process because the apply step needs a single-threaded process that owns its environment, and foreground `run` installs process-wide signal handlers and a subreaper. There is no self-executable override: `current_exe()` is the host binary and correct for `__supervise` and `@self`. The test-only crate `rhand-host-smoke` (`hostsmoke`) exercises the mount.

### Known limits (hosted mode)

1. Configuration isolation, not an OS sandbox: an agent that unsets `RHAND_HOST` and points `HOME` back at the operator's home leaves the environment.
2. `ssh` reads the passwd home's `~/.ssh` whatever `HOME` says.
3. Host-wide managed policy (`/etc/claude-code`, `/etc/codex`, `/etc/gemini-cli`) applies to every run; hosted `doctor` lists the paths that exist.
4. Personal homes at custom locations are not anchors (anchors come from defaults).
5. The guard is check-then-use: a same-uid race after validation, and hard links into personal files, are outside it.
6. Claude opens (and filters) the excluded ancestor files; intermediate ancestors between the passwd home and the repository load as project files.
7. Gemini, muse and cursor ancestor behavior is unverified (`unverified` tag); cursor and api declare no locators.
8. `[env]` and `inherit` values are not covered by the exact-value scrubber.
9. A clean base breaks tools that need an unlisted variable; the fix is an `inherit` entry.
10. Hint text prints `rhand ...` without a host-program prefix; the hosted environment is inherited by agents, so the printed commands work.
11. Authenticated behavior inside a relocated home (including two concurrent claude logins of one account) is proven only by the paid milestone test that needs a separate login.

**Personal-mode deltas** (everything that differs with `RHAND_HOST` unset): the new `login` verb (exit 2); one added sentence in the run-not-found message; the gemini session reader honors `GEMINI_CLI_HOME`; muse billing follows `XDG_CONFIG_HOME` / `MUSE_AUTH_PATH`; under MCP below yolo a route that sets `RHAND_HOST` or unsets any redirect variable is refused; `rhand --help`'s `Env:` line names `RHAND_HOST`; the hidden `__rhand` dispatcher exists (`rhand __rhand --version` prints the version).

## 3c. Mailbox

Contract for `rhand run --mailbox`, `send`, `inbox` and `wait --mail`. Agent-facing view: `rhand guide` (section 6 of [AGENT-GUIDE.md](../crates/rhand-cli/AGENT-GUIDE.md)). Declared-harness transport: [adapters/generic.md](adapters/generic.md).

**What it is.** A durable, per-run message journal plus a held child input. A run started with `--mailbox` keeps the child's input open, so a caller can steer it mid-run (`rhand send <RUN_ID> "..."`) and the child can reach its caller (`rhand send caller "..."`). It is **opt-in per run**: a one-shot adapter run without `--mailbox` keeps its existing prompt/stdin behavior; a native duplex adapter keeps stdin open for its protocol independently. There is no daemon: the run's own supervisor delivers, polling its journal every 200 ms.

**Supported harnesses.** `claude` (stream-json input, `--replay-user-messages`), `codex` (`codex app-server --listen stdio://` instead of `codex exec`; experimental upstream), `agy` (native ACP, yolo only), and a declared harness with a `[harnesses.<id>.mailbox]` table. Everything else (`gemini`, `muse`, `cursor`, `api`, a declared harness without the table) exits 2 before any run record exists, naming the ones that work.

### Run-dir layout (additive)

A mailbox run adds two files to the run dir (both `0600`, in the host store when hosted); nothing else changes.

| File | Contents |
|---|---|
| `mail.ndjson` | The append-only journal for **both** directions. One JSON object per line with `"v":1` and an `op`: `send`, `open`, `reserve`, `state`, `cancel`, `mode`, `torn`, `close`. Every append happens under `flock`, after the tail has been validated. The current view is a fold over the journal. Readers should use `rhand inbox --json`, not the file. |
| `stdin.native` | The intent log: every frame rhand wrote (or is about to write) to the child's input, one per line, written **before** the pipe write and scrubbed of injected secret values. It is never cited as proof that a message was sent. |

Admission limits keep the journal bounded: text at most 64 KiB, at most 1,000 accepted messages and 8 MiB of discretionary records per run; the records that settle admitted mail have reserved headroom beyond that.

Run results carry `tags.rhand_mailbox = claude-stream-json | codex-app-server | agy-acp | declared`, and a warning when caller mail was never read.

### Message and states

`rhand schema message` prints `rhand.message/v1`: `id` (UUIDv7, also the native frame id), `run_id`, `to` (`agent` or `caller`), `from` (`run_id`, `invoker`: attribution, **not** authentication), `mode` (what was asked: `auto|steer|queue|restart`), `delivered_as` (what happened: `steer|turn|restart|pull`), `key`, `text`, `state`, `created_at`, `history[]` (each entry a state, a time and, from `sent` on, its evidence) and `reason`.

`rhand run --mailbox --mail-envelope` records `mail_envelope: true` in run state and status. MCP `rhand_run` and `rhand_start` accept `mailbox: true, mail_envelope: true`. Opt in at each launch, including when continuing a native session. By default the harness receives the exact original text. The initial prompt and caller-bound mail keep their existing formats.

On admission to an opted-in run, rhand adds the following line and a blank line before the exact original text of each agent-bound message.

```text
[rhand mail <MSG_ID>: sent via rhand by <SENDER>; not typed by the user]
```

The sender label uses the observed `RHAND_RUN_ID` only if it is a canonical run ULID, with a fixed invoker kind such as `run <RUN_ID> (agent)`. With a known invoker kind and no run ID, the label is `<invoker kind> caller, run unknown`. An invalid run ID or missing attribution yields `sender unknown`. MCP observes the server process's sender context.

The send record preserves the original `text` and the full `rendered_text` visible in inbox and send status. For new admissions on an opted-in run, the 65,536-byte text limit includes the header and blank line. The separate journal size limit counts both stored values. Claude validates the original for a leading `/` before rendering. Queueing, steering, restart, and the native retry use the stored bytes and the same message ID and receipt chain. Same-key sends return the first admission, including its sender and rendering. The envelope choice is fixed for a run, so retries within that run cannot request a different format.

Older senders can append a record with only `text`. On an opted-in run, the first reservation stores a fixed `sender unknown` prefix before any native write. Embedders use the claim's `text` as the delivery bytes, as the supervisor does. The inbox and same-key replies retain the original `text` and expose `rendered_text` from the first reservation onward. Previously admitted mail is delivered in full even if adding the prefix takes it over the new admission limit.

The recorder uses the foreground launch option or the detached launch's stored `request.json` flag. An unreadable mutable state snapshot cannot unset the opt-in. Older launch requests without the flag default to raw delivery.

Every state carries evidence; none is inferred.

| State | Meaning | Evidence |
|---|---|---|
| `pending` | accepted and durable; cancellable, re-modable | the `send` record, fsynced |
| `reserved` | the supervisor claimed it; cancel and re-mode now refuse it (`too_late`) | a `reserve` record, appended after re-reading that the message is still pending and unchanged |
| `sent` | the frame was written to the child's input and the write returned success | the write's success (`pipe write ok (N bytes)`) |
| `delivered` | the harness acknowledged receipt natively | claude: `command_lifecycle` `queued` for the message uuid. codex: the JSON-RPC response to the request carrying `clientUserMessageId`. agy: a correlated ACP prompt terminal reply. declared: none (this state is skipped) |
| `consumed` | the message entered the agent's conversation | claude: the `isReplay` user echo with the message uuid. codex: `item/started` `userMessage` with `clientId` on the pinned thread's running turn (live only). agy: the correlated ACP prompt `end_turn` reply. declared: a stdout line whose `receipt_pointer` equals the id. A caller-bound message: `inbox --take` (`delivered_as: pull`). Each cites `stdout.native:<line>` |
| `failed` | **proved** never to have entered the conversation | it never left rhand (pending, or reserved with no intent line), a native rejection, or a write that failed before any byte was accepted |
| `unknown` | a write was attempted and consumption is unproved; it **may** have entered the conversation | a correlated RPC error with ambiguous handling, or an intent or write with no conclusive receipt after reconciliation |
| `cancelled` | withdrawn while pending or cancelled by the native harness after dispatch | a caller `cancel` record or agy’s correlated `cancelled` prompt reply |

`unknown` is terminal and **rhand never resends automatically**. Re-sending the same `--key` only returns the original outcome; a deliberate new delivery needs a new key and may duplicate a message that was in fact consumed. The one retry rhand makes by itself: codex can answer a steer with `no active turn to steer`; the history records `rejected` and the message is reserved again once as a new turn, and a second rejection is `failed`.

When the supervisor dies, the next `wait`/`status` settle repairs a torn journal tail (a `torn` record covers the fragment), moves every message to the state its evidence supports (receipt in `stdout.native` means `consumed` (codex: only a durably recorded live receipt; see Codex receipt recovery); an intent or write with none means `unknown`; nothing written means `failed`), and appends `close`.

The writer checks its stop flag before logging intent. That check is admission and is not atomic with the append: a frame admitted just before a kill can still log intent after the flag is set. After group death, a completed writer join leaves no live writer. If the 5 s join timeout expires, abort is requested but not joined; started frames are classified from `stdin.native`.

### Held runs

- Held input closes at the **first proven idle point with no pending, reserved, in-flight or deferred agent mail**. Idle is proved at a *new* turn-end boundary and never inherited from an earlier one (Claude: a new `result` after every written frame has started; Codex: `turn/completed`; declared: a new idle line after every written frame was consumed). A Claude background task can complete after input closes, and its notification can trigger another outer turn in the same process. The mailbox stays closed and refuses new mail in both directions. `rhand wait <RUN_ID>` waits for settlement of the original run.
- `rhand status` projects the journal as `mailbox: {"state":"open"}` or `mailbox: {"state":"closed","at":"<timestamp>","reason":"<reason>"}`. Human-readable `status --brief` and `inbox` show closure. CLI inbox JSON remains one message per line. MCP inbox list and take responses include `closed` and `close` (time and reason, or `null`).
- `succeeded` requires that the last proof was a success and that no turn advanced after it. A harness that exits while a later turn was in flight is `failed` / `protocol_error`. An earlier success followed by a failed, cancelled or timed-out turn is not `succeeded`, and `final_text` is never an earlier turn's. `--timeout` spans all turns.
- A turn rhand interrupted for `restart` emits a Notice. For agy, an interrupted mailbox delivery remains `cancelled` even if its replacement completes.
- **Usage.** Tokens are summed per field over the turns; an unreported field stays unknown. Claude `total_cost_usd` is a **running total across the process's turns** (measured live, L2a, two runs: the second result's cost equalled the sum of both turns priced at the documented rate, exactly, and was over 6x the second turn alone). So the run's `cost_usd` is the last result's value, and the per-turn usage events carry the difference. Codex uses the final thread-cumulative `total`.
- **Codex held parity with `exec`.** Held codex always warns that app-server is experimental and that it uses approval policy `never` (codex `exec` could route approvals through auto review if your config enables it; rhand does not resolve codex profiles). Server requests rhand does not serve (approvals, user input, elicitation) are declined at once with a Notice and a warning. The git check is reproduced before spawn: a non-git cwd is refused (`git_repo_required`) unless `--perms yolo` or `-- --skip-git-repo-check`. A `-c` key that collides with a field rhand sets over RPC is refused ("set it once"). The rollout is persisted (`ephemeral: false`), so `rhand sessions show <native_session_id>` reads it.
- **Codex event ownership.** The correlated `thread/start` / `thread/resume` response pins the target thread; `thread/started` never chooses it. Early scoped notifications wait in a buffer of at most 256 records / 1 MiB; exhaustion fails explicitly, retaining raw evidence. Before state or normalized events change, notifications must name that thread and, for turn-bearing records, the current turn. Missing ids are ambiguous. Child, foreign and stale records remain in `stdout.native`, with a scoped diagnostic and ignored count, and cannot change parent answers, errors, totals, receipts or idle proof. A terminal with unproved ownership cannot establish success; absent a later owned terminal, settlement fails with a teaching diagnostic. Closure evidence names thread, turn and native source line. Internal `Step.event_sources` and `Step.receipt_sources` optionally override sources by vector index when buffered records are replayed; absent entries retain the current-line behavior. These are additive in-process fields, with no serialized schema change. Resume baselines are accepted only from the pinned thread before this invocation's turns; foreign usage is never added to parent totals. Upstream's definition of parent-inclusive child billing is not inferred.
- **Codex receipt recovery.** Live `consumed` receipts require a user item on the pinned thread's running turn. The stateless recovery scan cannot establish those owners from a lone `clientId` item: it keeps already-persisted live receipts and correlated RPC refusals, but leaves attempted mail without a durable scoped receipt `unknown`, with no automatic resend. This is conservative evidence handling at every settle reconcile; in practice this only affects messages whose live scoped receipt was not journaled (supervisor crash, or an unowned item). It does not certify that the mail was absent from the native conversation.
- **agy held turns.** Queue follows journal order and starts at a proved idle boundary. A steer sends a second `session/prompt` on the same ACP session. The displaced request can return `end_turn` while tools are still running. Only the newest prompt reply can prove group idle. Updates carry a session ID and have no prompt ID, so tool updates and later text remain on the shared session stream. One delivery may overlap the turn. Steers are FIFO, including steers deferred to idle during an overlap. A steer may pass explicit `queue` mail, which waits for the next idle point. Restart sends `session/cancel` and waits for the active prompt to report `cancelled` before sending its replacement. If the active prompt reports another outcome first, restart fails with the replacement unsent.
- **agy mailbox settlement.** A successful run requires live mailbox closure and consumption of every unwithdrawn agent delivery. A clean child exit with undelivered queued mail fails. A failed, natively cancelled, or unknown delivery prevents success. JSON-RPC method-not-found and invalid-params refusals are terminal `failed`. Other RPC errors leave handling ambiguous and produce terminal `unknown`. Both carry the credential-scrubbed message and retain the native code when it is an integer. During recovery a correlated ambiguous error also corrects a legacy `rejected` state to `unknown`. Library callers recover agy mail with `Mailbox::recover_for_harness` and the agy adapter. The callback-only `Mailbox::recover` refuses agy before changing its journal. agy never uses the Codex stale-steer retry.
- `--resume <native_session_id> --mailbox` continues a settled run (claude `--resume`, codex `thread/resume`, agy `session/resume`) with the same permission arguments as a fresh run; a missing id is `failed` / `invalid_request` with `native_code` `session_not_found`.
- Hosted: every hosted check runs before the held session reads any harness state (so a prohibited `CODEX_HOME` overlay is refused before `auth.json` is opened). `send`, `inbox` and `wait` resolve ids in the environment's own store.

### Verbs and exit codes

```
rhand run … --mailbox …
rhand send <RUN_ID|caller> [TEXT|-] [--mode auto|steer|queue|restart] [--key K] [--wait SECS] [--json]
rhand inbox [<RUN_ID>] [--take] [--cancel MSG_ID] [--steer MSG_ID] [--json]
rhand wait <RUN_ID>... --mail
rhand schema message
```

| Verb | Exit |
|---|---|
| `send` | 0 accepted (state `pending`) or a duplicate. With `--wait SECS`: 0 `consumed`; 1 `failed`, `cancelled` or `unknown`; 75 still in flight when SECS passed (never withdrawn; a dead owner also returns 75 with the fix). `SECS` is required. 2 refused. |
| `inbox` | 0, or 2 for a refusal. `--take` prints the caller-bound pending mail and marks it `consumed`; `--cancel` and `--steer` act on `pending` messages only. Message ids must be given in full. |
| `wait --mail` | 76 `{"outcome":"mail","run_id":…,"messages":[…],"hint":…}` when a listed run has pending caller mail (nothing changed). A settled result always wins over mail. |
| `run --mailbox` on an unsupported harness | 2 |
| `freeze RUN_ID [--json]` | 0 verified scopes paused. 1 partial pause, including a known uncovered writer, unsettled scope membership or failure to verify a freeze. 2 refused before a pause attempt. |

Modes: `auto` steers into an active turn or starts a turn when idle; `steer` goes into the active turn now (claude: at its next tool boundary); `queue` waits for the current turn to end; `restart` interrupts the active turn, then starts one with the message. Capability: claude, codex and agy support steer and restart. Declared harnesses support steer only when `steer = true`, never restart. An unsupported mode is `mode_unsupported`.

Refusals exit 2 with stderr `rhand: <code>: <message naming the fix>`. MCP returns the same error text with `isError` set. `mailbox_closed` reports that the message was never stored and includes the journal's close time and reason when available. For agent-bound mail, it directs the caller of a running run to `rhand wait <RUN_ID>`. The runtime suggests resume only after settlement, with a recorded native session ID and a resume-capable harness. A closed caller inbox reports the refusal without continuation advice.

For `owner_gone`, use `rhand cancel` to settle the run after its supervisor dies. Other codes include `no_mailbox` (unknown run or started without `--mailbox`), `mailbox_torn`, `journal_corrupt`, `mode_unsupported`, `too_large`, `mailbox_full`, `no_change`, `too_late: <state>`, `key_conflict` (same key and scope, different text or mode), `slash_text`, `not_found`, and the MCP `refused`. `send caller` with no `RHAND_RUN_ID` is a usage error. A Claude target refuses text starting with `/` because Claude would run it as a slash command, with no echo to prove consumption. Start the text with another character.

Idempotency: `--key` scopes to the run and direction; the same key, text and mode returns the first message and its outcome (`duplicate: true`) even after the run settled.

### Child to parent

- `rhand send caller "..."` from inside a run (needs `RHAND_RUN_ID`) writes to the **sender's own** journal with `to: caller`. The parent reads it with `rhand inbox <child> --take` or learns of it with `rhand wait <child> --mail`; unread caller mail at settle is a result warning.
- Slice 1 is a **cooperative** path: it needs the child's shell to run `rhand` and reach the store. There is no automatic wake of a busy parent, and no up path when the child's shell or store access is denied (claude `acceptEdits`/`plan` deny Bash in `-p`; the codex workspace-write sandbox puts the store outside the writable roots, structural but unverified).

### MCP

`rhand_run` and `rhand_start` take `mailbox: bool`. New tools: `rhand_send{run_id, text, mode?, key?, wait_secs?}` and `rhand_inbox{run_id, take?, cancel?, steer?}`; `rhand_wait` takes `mail: bool`. They are thin calls on the same shared implementation as the CLI.

**Target-authority rule.** One non-mutating check, used by `rhand_send` and by `rhand_inbox{steer}`, loads the **target** run's `request.json` and refuses (`isError`, naming the target's channels, perms and the ceiling) when the run's *effective* authority exceeds the server's ceiling: (1) perms above the ceiling (below a `yolo` ceiling, `native` is unbounded and is refused); (2) native passthrough that rhand cannot bound (`allow_mcp: true`, non-empty `extra_args`, request env, or route env redirecting config) below a `yolo` ceiling. This catches a CLI-launched run recorded as `workspace-write` that carries `--dangerously-skip-permissions`. Not gated: `cancel`, `take`, list and read. The mailbox adds no per-client ownership boundary over runs; the MCP API already has store-wide read and status.

### Security

- Anyone who can open the store (same uid; dirs `0700`, files `0600`, `O_NOFOLLOW`) can send to any run. `from` can be forged. Local only, no listener.
- **A message down is user input** with full user standing; rhand never rewrites it, and every adapter builds frames with a JSON serializer, so text cannot become a second frame.
- **A message up is untrusted data**, like `final_text`, even when a parent deliberately pulls it. Message text is not scrubbed (it is caller content, like the prompt); `stdin.native` gets the exact-value scrub.
- Hosted mode is configuration isolation, not a sandbox (section 3b).

### Known limits (mailbox)

1. Slice 1 only: no automatic wake of a busy parent, no up path under bounded child perms, no injected mail-only MCP server for the child, no peer framing between siblings, no raw slash commands into a held claude.
2. A closed mailbox refuses new messages before storing them. Wait for an unsettled run with `rhand wait <RUN_ID>`. After settlement, resume a supporting harness (Claude, Codex or agy) with a recorded native session ID and `--mailbox`, or start a new run.
3. `unknown` is a real outcome (the run ended between a write and its receipt). rhand reports it and never resends.
4. Held codex uses `codex app-server`, which is experimental upstream, with approval policy `never` always.
5. A claude `/`-leading message is refused; whitespace-prefixed text is not (observed to reach the model, bounded to the inputs and version tested).
6. Journal operations in the supervisor's poll are synchronous: a sender holding the lock for long would stall delivery for that time.
7. Live evidence (claude 2.1.309 haiku, codex-cli 0.163.0 gpt-6-luna, 2026-10-23): steer, queue, restart and resume were each run once through the real binary and passed. Unproven: a claude interrupt with several queued frames, and codex `ephemeral:false` rollouts on other codex versions.

### Cooperative adoption

`rhand adopt <RUN_ID>... [--reason TEXT]` records a cooperative claim on each
run, including settled runs. It prints one JSON line per run with `adopted_by`
and an explanation of the claim. Claims commit per run in argument order, so
earlier claims survive a failure on a later ID. `rhand_adopt{run_id,reason?}`
returns the same receipt for one run and observes identity from the MCP
server's environment.

The adopter uses the same first-nonblank session marker order as the original
caller. Without an observed session, adoption refuses. The private
`adoptions.ndjson` journal contains `rhand.adoption/v1` records with the run ID,
adopter (harness, session ID, source), optional observed `adopter_run_id`,
timestamp `at`, optional `reason`, and `previous` (the prior adopter's identity,
or the original caller when known). Writers use an exclusive per-run file lock
and sync the journal and its directory before acknowledging. Retrying as the
latest adopter (same harness and session ID) returns the existing record. A
subsequent claim can replace the latest claim. Readers count complete records
under a shared lock. A later append repairs an interrupted final fragment.

CLI and MCP status keep `caller` as the launch attribution and project the
latest claim as `adopted_by` and its journal count as `adoptions` (zero before
the first claim). `runs --mine` includes both the original session's launches
and runs for which that harness and session are the latest adopter. Brief
output marks adopted runs with `adopted_by=<harness>/<session>`. The
`--caller-session` filter, `usage --by caller` and ancestry use launch identity.

Environment markers are attribution, and an adoption claim confers no exclusive
ownership. The predecessor retains access to the run and can still take caller
mail. Routing, mailbox permissions, cancel behavior and fixed `--on-settle`
commands continue to follow their existing rules.

## 3d. Blocking outside-event wait (slice 1)

`rhand wait --event FILE [--timeout SECS] [--json]` and MCP `rhand_wait{event,wait_secs}` share the standalone async `rhand-runtime::wait_event` engine. CLI event mode routes before App creation: no run store, harness registry, run record or model process is needed. Positional run ids, `--mail` and `--idle-after` conflict with event mode; existing run wait, precedence, JSON and exit mirroring are unchanged. No delayed run, native continuation, wake scheduler or slice-2 launch surface is implemented.

`rhand.wait_condition/v1` accepts exactly `{"schema":"rhand.wait_condition/v1","kind":"file","path":"..."}` or `{"schema":"rhand.wait_condition/v1","kind":"command","argv":["program","arg"]}`. Unknown fields/kinds/versions, empty/NUL paths, empty argv/program and NUL arguments are invalid. Empty later arguments are allowed. A CLI condition is one regular UTF-8 JSON file read once, capped at 64 KiB. Argv is capped at 1024 items and 64 KiB including NUL terminators. Oversize inputs teach the fix and exit 2. The parser uses the published schema for structural validation: the program is nonempty and every argv string is NUL-free; later empty arguments remain valid. Aggregate UTF-8 argv bytes are a separate runtime admission budget. New schema exports are `rhand schema wait-condition` and `rhand schema wait-event`; existing schemas do not change.

Admission canonicalizes the existing cwd, resolves relative targets and slash-containing program paths against it, and freezes bare-program lookup on the captured PATH (relative PATH entries use that cwd). Arguments stay verbatim: no shell or expansion is implied. Effective environment is captured once per wait/request; the shared internal-env list removes `RHAND_RUNS_DIR`. Hosted mode preserves the active host environment, without restoring personal HOME/config/auth. No event field can override cwd/env/perms/extra_args. Environment values are never persisted or included in the result.

File observations follow symlinks and require a regular file; missing paths/dangling symlinks are not ready. Other file types, permissions and metadata failures are `file_observation_failed`. Contents are never read. This is level observation: producers must leave durable state; transient existence is not promised. Commands run directly and never overlap. Exit 0 is ready, exit 1 not ready, all other exits/signals are `check_failed`. There is a fixed ten-second check budget (`check_timeout`), with a one-second async delay after not-ready observations. Stdout is discarded; errors include at most a 4 KiB stderr tail after existing pattern redaction (which does not guarantee removal of every ambient secret). No per-check record is emitted. SQL/glob/compound logic belongs in a cheap application predicate; SQL errors must map to >=2, not 1.

The monotonic outer deadline never starts a new check after expiry. At wait-deadline evaluation, a non-blocking child check decides: already exited 0 means ready; still running or nonzero means stop its group and return `not_ready` (75). If the waiter is suspended across the deadline, a predicate that succeeds during suspension counts as ready when evaluation resumes, because historical exit timing is not reconstructed. Timeout observes only: no run or event producer is cancelled. Each command has its own process group, direct-child PDEATHSIG and existing pipe/EOF `GroupGuard`. Cleanup sends TERM, waits up to three seconds, then KILLs and reaps the child and stops leftovers before another check/response. Future drop kills the whole owned group; waiter death (including SIGKILL) closes the guard pipe and triggers group cleanup. No process-global subreaper or sweep is used, since MCP has unrelated concurrent requests. Escaped descendants outside the group remain the documented ownership limitation. Tokio timers/process waits keep MCP's single LocalSet thread available to other calls.

`rhand.wait_event/v1` requires `schema`, `outcome` (`ready|not_ready|error`) and actual `elapsed_ms`, including cleanup. Optional `condition` contains validated/resolved input; invalid inputs omit it. Only ready outcomes include `evidence`: `{path,file_type:"regular"}` or `{exit_code:0}`. Errors have stable `code`, `message`, `hint`, plus `ceiling` on MCP refusal. Codes: `invalid_request`, `check_failed`, `check_spawn_failed`, `check_timeout`, `check_cleanup_failed`, `file_observation_failed`, `refused`, `interrupted`. CLI exits: 0 ready, 75 not ready, 1 observation/check error, 2 invalid request, 130 SIGINT/SIGTERM. Neither 76 (run mail) nor 124 (run timeout) is an event timeout. JSON mode emits one typed outcome; text emits one ready/not-ready line or actionable stderr error.

MCP's existing `rhand_wait` schema has `additionalProperties:false` and exactly one of `run_id`/`event`; event mode rejects any `mail` field. Run mode keeps `wait_secs>=0`; event mode requires `>=1`; both default to 600. A CLI event timeout requires >=1 when supplied; omission is an unbounded foreground wait without preset/run defaults. The event MCP result is identical text and `structuredContent`, with `isError:true` for typed errors, false for ready/not-ready. Other tool rendering stays unchanged.

**MCP command authority:** validate structure, then require `backend.max_perms()==yolo` before resolving or spawning a program. This is the sole effective ceiling source from `resolve_ceiling`, including operator flag, user config and hosted host config (section 3b). Project config, presets, personas and request fields cannot raise it. Refusal names the ceiling and suggests a file event or an operator-owned predicate. A yolo ceiling authorizes host command execution but does not remove the server's inherited OS sandbox. Metadata-only file events below yolo let a caller learn whether any server-readable path exists; they never execute commands or read contents.

**Block once, never poll; for long waits, checkpoint and end your turn.** Use a verified tool lifetime; the caller must own continuation. MCP cancellation notifications are ignored, and client timeout is not server cancellation. The existing connection-EOF ten-second drain then future abort cleans up checks; no new cancellation protocol is claimed.

## 4. Event semantics

- `seq` is assigned by the supervisor (1-based, monotonic per run). Adapters return `EventKind`s only.
- `src` = 1-based line number in `stdout.native` (live) or the session file (historical).
- `AssistantText` = complete block. `TextDelta` only for partial streaming. `Usage` is a snapshot (cumulative) unless `delta:true`.
- Unknown native record types → `Unknown{native_type}` (count it; never drop silently). Malformed lines → counted in `ReadStats.malformed` (historical) or a `Notice` (live).
- Supervisor emits `RunStarted` first and `RunFinished` last.
- Native order is authoritative ; event `seq` follows native lines and `ts` is the native stamp, so `ts` can be non-monotonic with `seq` (e.g. a hook notice stamped before `session_started`).

## 4a. Usage ledger

`Usage` and `RunResult` retain their native-reporting contract. `RunState` adds
`usage` (the same optional native counters), `cost {usd, source, basis}`, `model`
(served ID, otherwise resolved requested ID), optional `caller
{harness,session_id,source}`, and optional `invoker`. Older states default to empty
usage and unknown cost; a settled result projects its usage into status/list.
Missing counters are never filled with zero. Usage events update durable state:
snapshots replace, deltas add. Failed/cancelled settlement retains observed
counters when the adapter omits them, and abandoned-run recovery replays saved
Usage events. Claude also retains distinct parent-message usage snapshots when
interrupted before a result; repeated snapshots of one message are not added.
Its held-session cost remains the last native process total, not a sum of totals.

Cost sources are `native`, `list_price_estimate`, and `unknown`. Live `status` and `runs` project any reported `usage.cost_usd` into `cost.usd` immediately, using `source: native`; `cost.basis` retains the native evidence label (for example `native_reported`). `usage.cost_source` is the adapter evidence label, while `cost.source` is the ledger category, so their strings intentionally differ. Live billing stays unknown until settlement; native cost is never a billing receipt. Native cost wins;
estimates never populate `Usage.cost_usd`. Subscription/coding-plan bases say
list-price equivalent, not billed. Unknown USD is null with a reason. The dated
`[prices.<exact-model-id>]` table in built-in config supplies USD/MTok `input`,
`output`, optional `cache_read`/`cache_write`, `source_url`, `date`, `basis`, and
optional `max_prompt_tokens`. User or trusted project config replaces a whole
row; quote IDs containing dots in TOML. Rates must be finite/nonnegative and
provenance is required. Missing models/rates stay unknown. Each accepted run
snapshots its resolved table into private `prices.json`; detached supervision,
settlement and recovery use that snapshot, never today's changed config. Legacy
runs without a snapshot are not repriced. A reader can reconstruct cost from the
result and snapshot if final result publication outran the final state write.

Estimates cover reported token classes only, excluding unreported classes and
tool, regional and service-tier fees. Reasoning is not added to output again.
Claude cache writes assume the published five-minute TTL, named in the basis.
For tiered cards, aggregate prompt tokens above the base-rate ceiling yield
unknown: aggregate Usage cannot reconstruct request tiers, even if many small
requests would have qualified. Muse estimates with nonzero cached input stay
unknown because its input/cache overlap is undocumented. These are estimates,
not vendor quota measurements or invoices.

Caller IDs are captured from launcher env before detachment or adapter env
scrubbing, in deterministic order: `CLAUDE_CODE_SESSION_ID`, `CODEX_SESSION_ID`,
`CODEX_THREAD_ID`, `MUSE_SESSION_ID`, `MUSE_THREAD_ID`. Only the selected ID and
its field name are stored; invisible identities stay absent. No identity is
inferred from cwd, prompt, credentials, or arbitrary env. Invoker evidence is
stored separately. CLI-created and library-created runs share this path.
Each rhand leg starts with the inherited caller markers cleared before explicit
overlays. A harness that exports its own recognized ID supplies the identity
for nested launches, `runs --mine`, and `adopt`. To trace ancestry, use the
child's `RHAND_RUN_ID` to look up its run's recorded caller, or follow
`RHAND_PARENT_RUN_ID` to the parent run when present.

`rhand runs` also accepts `--since <RFC3339|YYYY-MM-DD|24h>`, `--harness <id>`
and `--status succeeded|failed|cancelled|timed_out` (also `timed-out`). Since is
inclusive creation time, durations are positive integers with s/m/h/d/w units;
date-only input is UTC midnight. Harness is exact equality. All filters apply
before `--limit`; zero means all matches. The output remains RunState NDJSON.
Terminal-status filters select records already carrying that status; a never
settled orphan acquires failure status when recovered by status/wait/list.
Malformed records fail visibly rather than silently reducing accounting totals.

`rhand usage [--since ...] [--by harness|model|session|caller|tag:<key>]...
[--json]` reads only the run store, without launching or probing native harnesses.
No `--by` means one overall group; repeated flags form a composite grouping.
Sessions and callers are harness-qualified IDs; absent identities use per-run
keys rather than inventing a shared session. Active runs contribute observed
usage, settled runs contribute final usage. `rhand schema usage` publishes the generated schema. `rhand.usage/v1` JSON contains `schema`,
`basis`, `group_by`, and `groups`. Each group contains `keys`, `runs`, `usage`,
`reported` (reporting-run counts per token class), and `costs {native
{usd,runs},list_price_estimate {usd,runs},unknown}`. Counter sums include known
observations only, remain absent when nobody reports them, and fail on integer
overflow. Cost-source totals remain separate; no combined native-plus-estimated
USD is produced. Text mode prints a compact table and names the partial-counter
limit. There is no new MCP verb; existing MCP state responses gain the same
additive RunState fields. Native sessions not launched by rhand are out of scope.

## 5. CLI contract (what tests assert)

MCP `rhand_describe` has the `rhand_start` fields with an optional prompt. Its request prompt and persona system prompt are `{sha256,bytes}` summaries of the original UTF-8 bodies; body echoes of at least 8 UTF-8 bytes use substring hiding; shorter bodies use exact-value hiding, preserving unrelated argv/diagnostics. CLI keeps its existing secret-redacted body display. It uses the same ceiling and preparation as launch; a refused plan has `isError: true`. Resolution/authority failures before a full plan is available return a partial refused `resolution_or_authority` check and error diagnostic. No run is created.

All single-document JSON output is compact and newline-terminated, including `--json` arrays, `describe`, `status`, `result`, `cancel` and `schema`. NDJSON surfaces (`runs`, ordinary `logs`, `logs --native --json`, `sessions list`, mailbox rows and streaming events/results) keep one JSON value per line. There is no separate pretty-output flag.

- `rhand feedback [-k bug|friction|suggestion|docs|praise|other] [--command '<invocation>'] [--run <id>] [--json] <TEXT|PATH|->` records firsthand tool feedback locally. Kind defaults to `other`; `-` reads stdin, and blank text fails. An existing regular file is stored by reference: its canonical absolute path, byte count and SHA-256 of the bytes read, without copying its contents. Other existing file types fail. `--run` resolves an existing run id or unique prefix (discover ids with `rhand runs`); a missing or ambiguous run fails before saving.
- `rhand feedback list [--limit N] [--json]` lists the newest entries first (default 20). Text mode has one line per record; JSON mode prints an array. Missing storage is an empty list. Malformed journal records fail with the path and line number.
- Feedback is append-only JSONL at the run store's state root (`$RHAND_HOME/feedback.jsonl`, otherwise `$XDG_STATE_HOME/rhand/feedback.jsonl` or `~/.local/state/rhand/feedback.jsonl`; the internal `RHAND_RUNS_DIR` override uses its parent). The directory is created if needed and new files have mode 0600. Writers hold an exclusive file lock across the append; readers hold a shared lock. Nothing is sent off-machine. A write prints `feedback <id> saved to <path>` or, with `--json`, the stored record.
- `rhand.feedback/v1`: `schema`, `id` (ULID), `at` (UTC RFC3339), `kind`, exactly one of `text` or `file {path, bytes, sha256}`, optional `command` and `run_id` (the resolved full id), `rhand_version` (the complete `rhand --version` string), `cwd`, and `invoker {kind, evidence}` from the existing run caller detector. `rhand_run_id` and `rhand_parent_run_id` preserve `RHAND_RUN_ID` and `RHAND_PARENT_RUN_ID` when set. These feedback fields do not change any run schema.
- Feedback stays on this machine. The CLI journal is available explicitly. Start `rhand mcp --local-feedback` to expose both journal operations to clients. The default server rejects both names as unknown tools.

- Parent-facing wait: `rhand wait <RUN_ID>... [--timeout SECS] [--idle-after SECS] [--json]` returns the first settled run's RunResult JSON and mirrors its exit code; if several have settled at the same poll, argument order breaks the tie. Single-ID output and `cancel --wait` are unchanged. A multi-ID timeout returns `{"outcome":"still_running","states":[...]}` with exit 75. Wait for all by calling single-ID wait for each run.
- `wait --idle-after SECS` (positive seconds) polls native-log size and mtime (`stdout.native`, `stderr.log`) once a second alongside run status. Runtime notices do not reset this clock. Existing silence counts when wait starts; before any output, silence is measured from request-file creation. On inactivity, exit 75 leaves every run untouched. With `--json`, output is `{"outcome":"stalled","run_id":...,"idle_secs":...,"last_native_output_at":...}`; the last-output timestamp is RFC 3339 UTC (whole seconds), or null if no native output exists. Without `--json`, stalled prints one stderr footer. Settled outcomes take precedence over idle/timeout, and a reached timeout takes precedence over idle. Stalled means no native output, not hung: reasoning may be quiet. This is CLI-only; MCP wait is unchanged.

- `rhand call --provider NAME [PROMPT|-]` sends one API request. The prompt,
  result, timeout, billing, tags and detach behavior use the shared run engine.
  `--system` sets the system prompt and `--max-tokens` overrides the route's
  output limit. `--body` merges top-level keys after checking for collisions
  with rhand's fields and provider-side tool controls. `rhand call describe`
  accepts the same provider inputs and prints the redacted admission plan.
- `rhand run ... PROMPT` — prompt from arg, or stdin when arg is `-` or absent and stdin is not a TTY.
  - Launch identity: each CLI-created run emits exactly one stderr line `rhand: run_id=<id>` immediately after durable acceptance in foreground/fan-out, or immediately when the detached handle returns. It identifies an accepted run, including one that later fails preflight, rather than proving native launch or success. Errors before run creation emit no id. Stdout contracts are unchanged. The runtime's optional `ExecOptions.on_created` callback supplies the foreground acceptance notification; it is internal runtime plumbing, not a core schema change.
  - default output: final text on stdout; on failure a one-line typed error on stderr. Exit code: 0 succeeded, 1 failed, 2 usage/config error, 124 timed_out, 130 cancelled.
  - The text-mode settle footer and `status --brief` show the last observed request's input, its window when reported, and the run's available cost estimate. Claude's native cost is the latest reported session list-price estimate and can be cumulative across resumes. Ledger estimates apply to the selected run's recorded usage. A settled `wait` prints the same footer only when stderr is a terminal and retains its existing stdout JSON.
  - `--json`: one compact RunResult JSON document on stdout, followed by a newline (newlines inside strings are escaped), same exit codes. `final_text` is always present; null when the harness produced no final text.
  - `--stream`: each Event as one JSON line on stdout as it happens; the final line is the RunResult object (consumers tell them apart: events have `type`, the result has `schema: "rhand.run_result/v1"`).
  - The `--allow-mcp` flag requires explicit authority. It permits configured user MCP under read-only and provides no MCP isolation. Section 3 covers refusal, warning and persisted tags.
  - Gates and limits: `--require-billing <subscription|coding_plan|api_credits|payg>`, `--first-event-timeout S`, `--idle-timeout S` (>=1), alongside `--timeout S`. Native args go after a literal `--`.
  - `--detach`: prints `{"run_id": "...", "run_dir": "..."}` (with `--json`) or just the run id, exits 0 after the supervisor acknowledges installed signal handlers, recorded identity and verified custody. This acknowledges supervisor readiness, not native child admission or success. A supervisor that exits before acknowledging fails launch with `detached_launch_failed`, returning no handle and persisting a typed failed result.
  - Multiple `-c` (fan-out): runs concurrently, exit 0 only if all succeeded. Default output is one labelled text block per target (`== <preset> (<harness> <served model>) <status> ==`) with per-run summaries on stderr; `--json` prints the JSON array of RunResults. `--max-parallel N` (default 4, >=1) bounds concurrency; launches are staggered 150 ms.
- `rhand status <id>` → RunState JSON. `rhand wait <id> [--timeout S]` → RunResult JSON when settled (exit code mirrors run status), or `{"outcome":"still_running",...}` exit 75 on wait timeout (never cancels). `rhand cancel <id>` → CancelOutcome JSON (`outcome`, `requested`, `message`; the CLI and MCP add a static `note` and print `signalled` as `cancel_requested`). Outcomes: `signalled`, `too_late`, `orphan_reaped`, `orphan_incomplete` (run left unsettled), `abandoned_settled`, `not_running`, `identity_mismatch` (section 3, identity-checked cancel). `rhand logs <id> [--follow]` → events NDJSON. `rhand result <id>` → RunResult JSON. `rhand runs [--limit N] [--tag K=V]... [--cwd DIR]` → RunState JSON lines. Tag filters are repeatable and all must match (AND); conflicting values for the same key match none. Cwd matches exactly after the same canonical/absolute resolution used for state metadata; it does not include descendants. Filters apply before the limit; `--limit 0` returns all matches. For example, launch with `--tag caller=my-job --cwd .`, then discover with `rhand runs --tag caller=my-job --cwd . --limit 0`. These filters are CLI-only; MCP adds no tag input or filter arguments in this change.
- CLI `status` adds absolute `run_dir` to the serialized runtime state, without changing `RunState`, its persisted schema, MCP or list/wait output. Both `status` and `status --json` retain their JSON output.
- Compact inspection (CLI only): `status <id> --brief` and `runs --brief` emit one text line per state: `<run_id> <state>[/<status>] <harness>/<model> e=<effort> started=<HH:MM:SSZ> last_event=<HH:MM:SSZ|-> [adopted_by=<harness>/<session>] [tags=k=v,…]`, appending `failure=<class>` for failed runs. Times use UTC; absent values use `-`. Model is served when reported, otherwise requested; effort is the recorded invocation value. Values reuse the launch-ack sanitizer (control characters and whitespace become `_`). `--brief` conflicts with `--fields` and explicit `--json`; default JSON contracts remain unchanged.
- `status` and `runs --fields a,b,c` project named top-level JSON keys in request order. Valid absent fields are null; unknown keys fail with all valid names before listing, including an empty store. `status` additionally accepts `run_dir`; `runs` does not. `--fields` may be combined with `--json`.
- `runs --caller-session <ID>` matches `caller.session_id` exactly; `--mine` uses the ledger's `current_caller()` detection (first nonblank `CLAUDE_CODE_SESSION_ID`, `CODEX_SESSION_ID`, `CODEX_THREAD_ID`, `MUSE_SESSION_ID`, `MUSE_THREAD_ID`) and fails if none is detectable, naming the keys and teaching `--caller-session`. The two flags conflict. `--cwd-prefix DIR` uses the same canonical/absolute resolution as `--cwd`, then matches path components (directory plus descendants, excluding sibling name prefixes); the cwd flags conflict. These filters AND with existing filters before limit, and old records lacking the relevant metadata do not match. No MCP or persisted run schema changes.
- `rhand logs <id> --native [-f] [--json]` reads stored `stdin.native`, `stdout.native` and `stderr.log`. These files are secret-redacted at write time by the runtime; the CLI adds no second scrubber. Text output uses labelled stream sections (`>` stdin, `<` stdout, `!` stderr); sections can repeat with follow. Cross-stream chronology is unavailable. JSON has `{dir,seq,line}` per native line, where `dir` is `stdin`, `stdout` or `stderr`, and `seq` is the physical 1-based line number within that file, never a global sequence or inferred timestamp. Missing files add no lines; only recorded duplex/mailbox stdin is exposed, never reconstructed one-shot input. Follow holds incomplete lines until their newline or settlement, then drains once after the result exists. Non-UTF-8 lines fail with the file and line number rather than substituting bytes. `--no-notices` conflicts with `--native`; normalized event logs retain their existing behavior.
- Uniform callers: `result`, `status`, `cancel`, `runs`, ordinary `logs`, `schema` and `sessions list` accept `--json` as a no-op with their default JSON or NDJSON output; `status`/`runs --brief` conflicts with it. `describe` likewise. Native logs use `--json` to select NDJSON instead of text.
- `rhand sessions list [-H h] [--limit N] [--cwd P]` → SessionRef JSON lines. `rhand sessions show <id|path> [-H h] [--json]` → text transcript, or `--json` Transcript.
- `rhand describe [run flags]` → `{"request": RunRequest(route env values redacted), "provenance": {...}, "command": {"program","args"}}`. Runs nothing. Whether an API reply has usable output can only be determined after a provider response.
- With either resume selector, CLI `run` and `describe` print an advisory stderr line with the observation, age and labeled cost from the newest matching indexed receipt. If that receipt has no current reading, neither the input count nor the price of an earlier turn is reused, even when selecting an older run. Matching evidence must come from the same harness and effective native home. A replayed Codex baseline has no verified request age. Missing or ambiguous evidence yields `prior context unavailable`. An explicit timeout still shows the preview. Launch refuses at the configured resume threshold when the prior input is verified.
- `describe --detach` and `call describe --detach` add `detach_preview` with the planned custody and `readiness_verified: false`. Scope limits and inherited independent custody are resolved as for launch. No supervisor, scope or mailbox is created. `--mail-envelope` requires `--mailbox`. Streaming, fan-out concurrency and ceiling overrides are run-only.
- agy without a model uses Hydrogen high with builtin model and effort provenance. Explicit effort selects the corresponding Hydrogen ID (`low`, `medium`, `high`, `xhigh`). Billing still needs an operator declaration. Text catalogs hide retired names. JSON retains them and explicit selections explain migration.
- `rhand list harnesses|presets|models|routes|personas|roles [--json]`, `rhand doctor [--json]`. In hosted mode (`RHAND_HOST`) `doctor` adds a `host:` block (host file, store, config, `HOME`, declared names, inherited names, `inherit (absent)` names, existing `/etc/claude-code` / `/etc/codex` / `/etc/gemini-cli` policy paths) and, per harness, one `locator:` row per locator (kind, resolved path, the variable that relocates it or `[HOME]`) and a `login:` row from the harness's native status command (`logged in: ...` / `not logged in: ...` / `unknown: no status command | binary not found | timed out after 5s`; 5 s cap) with a `login caveat:` for claude and codex (status lines are redacted: any `sk-` token is blanked). `--json` adds `host` and, per harness, `locators`, `login`, `login_caveat`; none of these keys exists in personal mode, whose output is unchanged. A locator that fails the guard (section 3b) is exit 2 in `doctor` too, never doctor's personal-mode recovery. In hosted mode a harness whose status command says `not logged in` has verdict `degraded` (reason `no login in this environment`) instead of `ready`, and the footer counts it so; `unknown` is not degraded. Exit codes are unchanged (0 if any harness is `ready`, else 1).
- `rhand login <harness> [-- <native args>]` — hosted mode only; exit 2 in personal mode (naming the native command to run instead). Resolves the harness, runs the locator validation, creates the auth-file locator's directory (else the first directory locator) with mode 0700 if missing, then runs the harness's native login argv (`HarnessHome.login_args`, then the args after `--`) with the environment view plus the display variables captured from the caller (`DISPLAY`, `WAYLAND_DISPLAY`, `XAUTHORITY`, `DBUS_SESSION_BUS_ADDRESS`, `XDG_RUNTIME_DIR`, `BROWSER`; added only when the environment does not already carry the name), cwd = the declared `HOME`, terminal attached, exit code mirrored (a signal is 128+n). It then prints `<id> login status: <state>` from the native status command (claude's JSON status is reduced to `loggedIn`, `authMethod`, `apiProvider`, so no account identifier is echoed). It never opens or prints a credential. The status line is redacted (any `sk-` token is blanked), and after creating the auth directory `login` re-checks it against the guard. Exit 2: unknown harness; no login command (`cursor`, `api` — keys come from routes — or a declared harness without `login_args`). Claude: `auth login` / `auth status --json`; codex: `login` / `login status`; muse: `login`; gemini: `Some([])`, i.e. the bare binary, whose interactive picker handles sign-in.
- `rhand doctor --probe <ALIAS[,ALIAS...]> [-e <EFFORT>] [--json]` — paid, one `Reply with exactly OK` prompt per explicitly named model alias, sequentially through normal resolution (including route, billing and native shell/file permissions). These fixed availability probes internally set `allow_mcp: true`, so read-only defaults do not block unverified harnesses. They do not test MCP isolation: every probe row, including unlaunched rows, records `tags.rhand_mcp_isolation: "none"`, and its durable request records `allow_mcp: true`. Launched probes retain the runtime MCP warning. No sweep, harness filter, or model downgrade. The alias list must be non-empty: a bare `--probe` exits 2 with a message naming the required list and an example. Exit 0 only when every probe succeeded; exit 1 if any row did not succeed (each row keeps its own status and failure); exit 2 for usage/config errors. Each launched probe runs in a fresh temporary git repository, removed afterwards (git must be installed), so the caller's cwd is untouched and Codex's native git check is satisfied without skipping it. Unknown aliases produce durable `invalid_request` rows without spawning; the served column of such a row reads `n/a (not launched)`. Text shows alias, harness, requested/served model, billing and its basis, outcome/failure class, and milliseconds; `--json` uses the existing RunResult array, with the alias in `tags.rhand_doctor_alias`. Codex's served model stays absent, with `unverifiable: codex reports no served model` in warnings and the text column. Cancellation settles remaining named probes as cancelled without launching them. Plain `doctor` and `list` remain free.
- `rhand guide` prints the embedded `crates/rhand-cli/AGENT-GUIDE.md`. `rhand schema run-result|event|run-state|transcript|message|wait-condition|wait-event|usage` prints the JSON Schema of that shape.
- `rhand mcp [--max-perms P] [--local-feedback]` — MCP server on stdio. Tools: `rhand_run` (blocking, with timeout), `rhand_start`, `rhand_call`, `rhand_describe`, `rhand_send`, `rhand_inbox`, `rhand_status`, `rhand_adopt`, `rhand_wait`, `rhand_cancel`, `rhand_result`, `rhand_list`, `rhand_logs`, `rhand_sessions`. Only with `--local-feedback`, `rhand_feedback` (exactly one of `text` or `file`; optional `kind` defaulting to `other`, `command`, `run_id`), `rhand_feedback_list` (optional `limit`, default 20; 0 returns an empty array). **Permission ceiling** (no caller widens authority): precedence `--max-perms` > user config `[mcp] max_perms` > `workspace-write`; a project `.rhand.toml` cannot raise it. The check runs on the RESOLVED request (after preset). An explicit level above the ceiling is an `isError` refusal naming the ceiling. `perms: native` passes no flags, so the child gets the harness's own default, which rhand cannot bound; therefore, below a `yolo` ceiling, an explicit `perms: "native"` is refused (no run is created), and a request that resolves to native any other way (perms omitted, or a preset says native) is replaced by the ceiling level with a warning (`perms native -> workspace-write under the MCP ceiling ...`). Under a `yolo` ceiling native passes unchanged. **Native channels the flags do not control** rhand's permission flags are not the only thing that decides what the child may do, because passthrough arguments (`extra_args`, from a preset or a fully trusted project file) are appended after them and win. Below a `yolo` ceiling, a launch whose resolved request carries any of these is refused before launch (`isError`, naming each channel and its source, e.g. `preset 'X'` or `route 'R'`, with the fix at that source: remove the args from that preset, remove the variable from that route's `env_set` or choose another route, or launch without request env; or have the operator raise the ceiling to yolo): `allow_mcp: true`; non-empty `extra_args`; non-empty request `env` (no MCP tool accepts it today, checked anyway); route `env_set` or `env_unset` naming a config-redirecting variable (`rhand_mcp::server::CONFIG_REDIRECT_ENV`: `RHAND_HOST`, `CLAUDE_CONFIG_DIR`, `CODEX_HOME`, `HOME`, `XDG_CONFIG_HOME`, `GEMINI_CLI_HOME`; the last is unverified against gemini). Under `RHAND_HOST`, `rhand mcp` serves the hosted environment: the host file and its `config` are operator config (no tool can select a host), the ceiling comes from the host config's `[mcp] max_perms` (else `workspace-write`), and the run invariant of section 3b refuses any overlay of a protected name whatever the ceiling. Under a `yolo` ceiling these pass, and the launch response carries a warning that they were applied and may override the reported `perms`. The same qualification is persisted as `tags.rhand_native_passthrough` (`rhand_mcp::server::PASSTHROUGH_TAG`; value names the applied channels, `extra_args`/`request_env`/`route_env`, and says they may override perms '<level>'), recorded in `request.json` and the stored `RunResult.tags` and so returned by a later `rhand_result`. No durable surface presents a bounded `perms` as the whole story. Persona text, `model`, `effort`, `resume` and `output_schema` cannot change permissions (persona goes to a prompt file; `model`, `resume` and similar values are refused when flag-shaped, by each adapter's `argv_value`; `effort` and `output_schema` are `--opt=value` or data), and an explicit lower `perms` does not clear a preset's `extra_args`. When a substitution happens, the request carries `tags.rhand_perms_substituted = "native-><level>"`, which is recorded in `request.json` and the stored `RunResult.tags` (visible to `rhand_result`, not `rhand_status`). A `native` ceiling (`--max-perms native` or `[mcp] max_perms = "native"`) is invalid, because native passes no flags and cannot be a bound: `rhand mcp` refuses to start and names the source that set it. The CLI is unaffected (`rhand_config::perms_exceeds` keeps treating native as never above). `rhand_cancel` reports `cancel_requested`. `rhand_run`/`rhand_start` accept caller-only `allow_mcp` (default false; read-only refusal/isolation and opt-in warnings/tags are the same as CLI, section 3), `require_billing`, `first_event_timeout_secs` and `idle_timeout_secs` like the CLI flags, and return config-resolution warnings (plus the substitution warning) in the result's `warnings`. Feedback tools use the same local `rhand.feedback/v1` journal and shared runtime implementation as the CLI: file paths use the server's cwd and missing files are typed `not found` tool errors. For MCP feedback, `invoker.kind` classifies the server launcher using the existing detector once at server startup; the evidence explicitly labels that basis. It does not classify the feedback submitter, whose kind is unknown and may differ from the launcher's. Evidence separately records the MCP channel and self-reported client identity (unknown if absent); that declaration is neither authentication nor proof of an agent.
- Hidden: `rhand __supervise <run_id>` (detached runner entry; reads a `DetachedPayload` JSON from stdin), `rhand __api` (the `api` harness child, section 3a), `rhand __rhand <args>` (the library mount's entry: in the standalone binary it behaves as `rhand <args>`; in a host binary `internal_main()` routes it, section 3b).
- A panic in an adapter during `sessions list|show` exits 1 naming the harness; `rhand_main()` wraps dispatch in `catch_unwind` so no path exits 101. (The hosted apply step runs before that wrapper, which is why the host file's `[env]` encoding is validated before anything calls `set_var`: it panics on an empty name, `=` or NUL.)

## 6. Env

- `RHAND_HOST` — absolute path of a host file: run in that hosted environment (section 3b). Set but empty, relative, `~`-prefixed or containing `..` is exit 2. In hosted mode `RHAND_HOME`, `RHAND_CONFIG` and `RHAND_NO_USER_CONFIG` are derived from the file (`store`, `config`) and any value in the caller's shell is ignored with one `rhand: notice:`; every hosted child carries `RHAND_HOST`.
- `RHAND_HOME` — root for runs (`$RHAND_HOME/runs`). Tests always set it to a tempdir.
- `RHAND_CONFIG` — user config file path override. `RHAND_NO_USER_CONFIG=1` → built-ins only (tests).
- `RHAND_<ID>_BIN` (`RHAND_CLAUDE_BIN`, `RHAND_CODEX_BIN`, `RHAND_GEMINI_BIN`, `RHAND_API_BIN`, `RHAND_CURSOR_BIN`, `RHAND_MUSE_BIN`) — binary override; tests point these at `rhand-mock`.
- `RHAND_DEPTH`, `RHAND_MAX_DEPTH` (default 8), `RHAND_MAX_LINE_BYTES` (default 16 MiB), `RHAND_STALL_NOTICE_SECS` (default 300) — runtime guards, section 3.
- `RHAND_TRUST_PROJECT`, `RHAND_BILLING_GUARD`, `RHAND_INVOKER`, `RHAND_RUN_ID`, `RHAND_PARENT_RUN_ID` — see section 3 and 3a. `RHAND_RUNS_DIR` is internal (the detached supervisor uses it to open the same store as its launcher) and is never passed to a harness child.
- `RHAND_LIVE=1` — enable live E2E tests against real harnesses (cheap models only).

## 7. rhand-mock (test harness)

`rhand-mock` pretends to be any harness. Driven by env `RHAND_MOCK_SCENARIO=<path to JSON>`:
`{"stdout_file": "fixtures/claude/success.ndjson", "stdout_lines": [..optional inline..], "stderr_lines": [...], "exit_code": 0, "line_delay_ms": 0, "hang_secs": 0, "record_to": "/tmp/x.json", "record_env_values": ["FOO", "PREFIX_*"]}`.
It records `{argv, stdin, env(every present name; the value is `"<set>"` unless the name matches the scenario's optional `record_env_values`, a list of exact names or trailing-`*` prefixes)}` to `record_to` so tests can assert the exact native command. The default is mask-everything (an allowlist, not a name denylist), so an ambient secret never reaches a record file; the allowlist has no fixed built-in names, so a test that asserts a value must list its name. `hang_secs` sleeps after output (for timeout/cancel tests), and it must die on SIGTERM.

## 8. Fixtures

`fixtures/<harness>/*.ndjson` are **real captured** native streams (cheap prompts) plus a few hand-made failure cases marked `synthetic-` in the filename. Record the harness version in `fixtures/<harness>/README.md`. Parser unit tests replay them; E2E tests feed them through `rhand-mock`.

### Detached readiness and custody

Detached exit 0 acknowledges supervisor readiness. A locally refused preview can still yield a handle and a later failed result. The launch acknowledgment flags the refusal. Use `wait` for the outcome and `result` for details. A text footer marks a declared-only billing basis with `billing declared only`. JSON result fields and exit codes are unchanged.

`--detach` and MCP `rhand_start`/`rhand_run` wait for supervisor readiness before returning a handle. The durable `RunState.custody` (also visible through CLI `status --json`, `runs`, and MCP `rhand_status`) contains `mode` (`inherited` or `independent`), `ready`, cgroup membership, and memory/swap byte limits read from that cgroup. Absent limit fields mean unlimited or unavailable; these are direct cgroup limits, not effective ancestor limits or aggregate reservations. Legacy and foreground records omit custody. The acknowledgement follows installed SIGTERM/SIGINT handlers and the supervisor's PID/start-time/boot identity; unreadable process/boot identity refuses acknowledgement before native spawn. An immediate cancel can therefore reach cancellation handling without waiting for `child_pid`. Admission and child creation still happen afterward. A failed pre-acknowledgement launch returns `detached_launch_failed` with no handle and persists that failure unless a more specific typed result was already settled; `supervisor.log` names the underlying failure. An independent scope whose limits cannot be verified never starts the harness. Payload transfer and acknowledgement polling share a fixed 30-second startup deadline, beginning after the accepted record is created. Payload pipe writes are nonblocking so a supervisor that never reads cannot bypass the deadline. Every pre-ack error uses one rollback path: kill/reap the launcher child, and, for independent custody, SIGKILL all members of `rhand-<id>.scope` and stop that scope before settling the typed launch failure. Both manager calls are best effort and each has a five-second control-process deadline; cleanup errors are folded into the returned/persisted failure instead of hiding them. This gives a 30-second readiness budget plus up to ten seconds of scope-control cleanup (ordinary local filesystem/process operations remain subject to OS scheduling/I/O). Cleanup does not rely on systemd-run exec-vs-forwarding semantics. Early signal handlers are installed inside the public `supervise_with` path, before it can publish readiness, including direct embedders.

Independent lifetime is explicit CLI/operator or library policy: `rhand run --detach --own-scope --scope-memory-mib M --scope-swap-mib S ...`, or `App::start_detached_in_scope(req, Some(ScopeLimits { ... }))`. Both allocations are required, memory is positive and swap may be zero; there is no workstation heuristic. Missing allocations fail before prompt/config resolution with `--own-scope requires --scope-memory-mib and --scope-swap-mib (for example --scope-memory-mib 8192 --scope-swap-mib 1024)`. Each fan-out slot receives this per-run maximum; the operator must account for concurrent grants. This is not an aggregate budget, reservation or admission scheduler. Presets, project config, native arguments and MCP clients cannot enable independent custody. MCP continues to use inherited custody.

The implementation asks the systemd user manager for a transient scope with `MemoryMax`, `MemorySwapMax`, `OOMPolicy=stop`, and `--slice-inherit`. It verifies its exact run-named membership, the caller's containing slice path and both kernel memory files before acknowledgement or native spawn. Missing Linux/cgroup-v2 containment, user manager, slice identity or memory delegation refuses the explicit mode with a fix, without a fallback. Slice ancestor controls are retained; controls attached only to the departed scope (including pids, CPU and I/O limits) are not copied. The scope runs by direct exec, retaining process namespaces, seccomp, no-new-privileges, capabilities and LSM context rather than asking a service to create a less restricted process. **Detection limit:** unprivileged rhand cannot enumerate/compare all cgroup BPF programs, device/access filters, LSM policy, or restrictions hidden by cgroup/mount namespaces. It cannot certify security-policy equivalence for restrictions attached solely to the departed scope. Operators whose enclosing scope is a security boundary must use inherited custody; independent mode is an explicit resource/lifetime relocation, not a sandbox escape guarantee. Login-manager shutdown, logout policy and reboot can still kill either mode.

Before treating a stop signal as cancellation, and again at settlement, the supervisor reads its verified independent scope's `memory.events`. A positive `oom_kill` counter settles `failed` / `resource_exhausted` with `native_code: oom_killed`, retryable true, and the scope path and `--scope-memory-mib` cap in the message; `cancel_requested` stays false. Abandoned-run recovery uses the same check when the cgroup is still readable. `resource_exhausted` is an additive `FailureClass` variant. Exit 137, SIGKILL, inherited/ancestor counters or proximity to a memory cap alone do not establish OOM. If the scope and its counter disappeared before observation, the existing cancellation/crash fallback remains.

| Event | Inherited | Independent scope |
|---|---|---|
| Launcher exits, receives SIGKILL, or its process group is cancelled | Supervisor and run survive (new session) | Supervisor and run survive |
| Enclosing launcher scope receives SIGKILL | Supervisor and harness die; a reader recovers `harness_crash` | Run survives in its own scope in the same slice |
| `rhand cancel` with matching boot/process identity | Typed `cancelled`; group killed, live supervisor sweeps adopted escaped descendants | Same |
| An enclosing rhand supervisor cancels/times out and sweeps adopted descendants | Verified live supervisors in the same run store are spared and named; other escaped descendants are killed | Same; verification uses PID/start time on the same boot, not cgroup membership |
| Recorded boot identity differs | `identity_mismatch`, no signal | Same |
| Supervisor receives SIGKILL | Direct child/group guard cleanup; a living setsid descendant can survive, because the supervisor cannot sweep | Same limit; an operator can kill the independent scope itself to kill its remaining members |

A detached run is still a process descendant of its caller. A single-run supervisor's escaped-descendant cleanup compares adopted PIDs with other unsettled runs in its run store. It spares a live supervisor only when the recorded PID and process start time match on the same boot. Argv resemblance does not grant an exemption. The parent result names spared runs within the settlement detail budget. At normal settlement, it also names live supervisors with the same identity checks and recorded parent-run attribution in the same store, even when they are outside its process tree. Spared, idle and parent-linked runs get a targeted `rhand cancel ID` hint only with a verified PID and a ready detached custody record. Foreground fan-out legs can share a supervisor and get linkage alone. `--own-scope` gives the run an independent cgroup while preserving process ancestry.

Before killing an identifiable but unverifiable run supervisor, cleanup atomically writes private `killed-by-run-cleanup.json` in that run's directory, naming the killing run and the failed identity check. Abandoned-run recovery consumes this cause before its generic crash/orphan fallback: status `failed`, existing failure class `cancelled`, native code `killed_by_run_cleanup`, and a message naming the killer. It does not invent a native harness crash. A previously settled result still wins. If the cause cannot be persisted, cleanup does not signal that target and the parent's warning names the run, the error and an inspect/cancel hint; other escaped children are still cleaned up.

When the idle watchdog settles a run, its result reports up to the available detail budget with a warning per shown ID, `settled idle while N runs it launched were still running: <id>; they continue`. The count includes omitted IDs. Each displayed ID gets a cancel hint only when it has dedicated custody. The deduplicated IDs combine spared supervisors with live, identity-verified run records whose `caller.session_id` equals the controller's `native_session_id`. This is a same-store snapshot. Idle timing and evidence-based status remain unchanged.

The single-run subreaper periodically reaps exited adoptees while leaving harness and guard exit statuses to their owners. The cancellation, timeout and watchdog paths make one signalling sweep of direct adoptees, subject to the supervisor exemption above. The existing PPID census retains raw stat records. Reporting decodes the pre-signal state and group after the sweep completes. Warnings report successful SIGKILL calls separately because a target can exit between its observation and the call. A single reporting-only snapshot verifies live survivors after the sweep. It describes a survivor as newly adopted only when the earlier census can establish that history.

`RunResult.warnings` records the group ID when SIGKILL succeeds during output-pipe drain. Rhand signals the group at the drain deadline without taking a census there. At normal settlement the subreaper reports verified live adoptees. Survivor observations report PID, process start ticks, process group, session ID, cgroup when available, and observation time. They omit argv, environment and prompt. Survivor details, spared and linked run IDs, and store inspection errors share a limit of 16 details, followed by omission counts when applicable. Reporting-only scans cap the number of entries inspected and accept only regular state files up to 1 MiB. Unreadable or unsupported input can produce an `inspection incomplete` warning. The run's terminal status continues to describe the turn outcome.

These snapshots cover what the supervisor could observe. Native tool-session teardown can happen inside the harness and requires its own evidence. Queued work needs a separate live ticket receipt or a named custodian who can verify its disposition.

### Known limits

- **Default detach keeps the caller's cgroup by design.** `--detach` creates a new session with `setsid()`, but stays inside the caller's cgroup and its resource limits. Killing that cgroup kills the supervisor and harness too. The first `status`, `result`, `runs`, `wait` or `cancel` reader (including MCP) that verifies the supervisor and child group are gone settles `failed` / `harness_crash` with "supervisor and child both gone" evidence and persists the terminal state and result, unless a recorded cross-run cleanup marker supplies the specific `killed_by_run_cleanup` cause described above. Recovery uses the harness adapter to reconcile mailbox receipts and serializes concurrent readers. Without a mailbox run's adapter, recovery is deferred until a reader supplies its original harness configuration. An inconclusive liveness recheck preserves `unknown` without failing the reader or the run listing. A successful orphan reap retains private `orphan-reaped` evidence so later recovery remains `cancelled` if settlement was deferred. If another reader settled first during the reap, cancel preserves that result and reports its actual status in the message (`not_running` when it lost to a non-cancelled result). While the owner or a group member may still be alive, readers preserve the live or `unknown` projection without settling. Raw files can remain stale until a reader arrives: there is no background recovery daemon. The evidence does not identify which external signal or resource limit killed them.
- **The MCP ceiling bounds what rhand can see, not all native configuration.** Read-only user-MCP exclusion is separately enforced as described in section 3; opting in explicitly removes that exclusion. For other authority, the ceiling cannot stop native config files from granting more than the flags rhand passes: the child reads `<cwd>/.claude/settings.json` (allow rules, `defaultMode`), `~/.claude/settings.json`, codex `config.toml` and profiles under `CODEX_HOME`/`~/.codex`, and the equivalents for other harnesses, and an MCP caller chooses `cwd`. Route env that redirects the config directory is refused below yolo, but an unlisted variable, a symlinked or pre-planted config in the chosen `cwd`, or the operator's own HOME config is not inspected (in hosted mode, the environment's own homes, which the host controls). Declared (generic) harness definitions and operator-written routes are trusted operator config. Operators who need a hard bound should also run the MCP server under an OS sandbox (container, separate user, read-only mounts). `resume` continues a native session whose earlier permission context rhand does not re-read; the flags rhand passes are re-applied on resume.
- A leaderless orphan group (harness child dead, other members alive, supervisor dead) cannot be proven to be the run's, so `rhand cancel` refuses it (`identity_mismatch`) and leaves it running. Without `/proc/sys/kernel/random/boot_id` (non-Linux, or a hardened `/proc`) no recorded process is ever signalled by `cancel`.
- **Run dirs are sensitive.** Known credential inputs are redacted as described in section 3, including answer text and native capture. This is value redaction of recognized inputs, not arbitrary secret detection: unknown ambient credentials, unrecognized native configuration and transformed/encoded disclosures can escape it. Other injected env values shorter than 8 bytes retain the legacy limit. Native harnesses maintain their own session stores outside rhand's run store. Review a run dir before sharing it.
- `supervisor.log` (detached runs) is created exclusively 0600 and the sessions index directory (`<runs root>/../index`) 0700, with the recognized-input redaction limits described above.
- The descendant sweep (subreaper) runs only in single-run processes (detached supervisor, one foreground run), not fan-out or MCP hosts. Group-member reaping runs everywhere.
- The process-group guard covers only processes still in the run's process group. Descendants that left it (setsid, a new group) are not touched when the supervisor dies. The guard is not armed during the microseconds between the harness spawn and the guard spawn; a guard killed on its own (OOM killer, a group member that SIGKILLs its pid) leaves that run unguarded, undetected. After a supervisor death the group lingers for 3 s (the guard itself waits out its grace before the final SIGKILL), so `rhand cancel` in that window usually sees a leaderless group (the harness child already reaped) and answers `identity_mismatch`; retry after it empties. The guard needs `/bin/sh`.
- The orphan reap (`rhand cancel`, supervisor dead) can only kill members it verified while a verified member anchored the group; anything that joins after every verified member died is left alive and reported (`orphan_incomplete`). It needs `pidfd_open` (Linux 5.3+); without it `cancel` signals nothing.
- Platforms: Linux only in practice. The guard itself uses only POSIX (`sh`, `kill`, `setpgid`), but the crate's existing `prctl` calls (PDEATHSIG, CHILD_SUBREAPER) and `/proc` reads are Linux-specific, and other targets have not been compiled (only `x86_64-unknown-linux-gnu` is built and tested).
- The cursor prompt travels on argv with a warning on every run. So does the codex persona (`-c developer_instructions`, additive; encoded as a TOML string and capped at `MAX_ARG_STRLEN`); see the prompt-and-persona-on-argv note above.

## 9. Context observations and qualified context stops

`context_observed` carries a `ContextObservation` separately from cumulative `usage`.
Codex mailbox mode uses the correlated parent `thread/tokenUsage/updated.tokenUsage.last`;
foreign and stale turns cannot update it. Claude uses parent assistant `message.usage`,
adding uncached input, cache reads and cache creation for input occupancy. Claude's
matching `result.modelUsage.contextWindow` can enrich the last observation. Codex exec's
`turn.completed.usage` is cumulative and produces no context observation.

Observations include native thread/turn/request identity where reported, input/output,
cached input, reported window, source, supervisor observation timestamp, `estimated: true`
and `staleness: last_request` (or `historical` for a Codex resume baseline). They describe
the last native request, not currently buffered tool output, steering or pending growth.
Cache stays included in input. Missing fields remain absent. No catalogue window is
substituted. Status and result expose the latest observation as optional `context`;
older records omit it. Events retain the native source line in `src`.

A caller may supply `context_budget: {"max_input_tokens": N,
"enforcement": "reactive_interrupt"}` through RunRequest or MCP. CLI equivalents are
`--context-max-input N --context-enforcement reactive_interrupt`. N must be positive;
both CLI flags are required together. Only Codex with `--mailbox` is qualified for
this control. Admission rejects `request_gate`, `refuse_new_turn`, other harnesses and
Codex exec as `unsupported` before native spawn. These modes are not silently downgraded.
Installed Codex 0.167.0 has no proven synchronous model-request gate: its exec
`PreModelRequest` hook ran but could not block a request.

At native last-request input >= N (including cached input), the adapter sends one
`turn/interrupt`, rejects queued and subsequent deliveries, and preserves raw streams,
receipts, observations and available partial text. The run settles `failed` with
`failure.class: context_overflow` and `native_code: context_budget_exceeded`, even if a
racing terminal frame says completed. A refused interrupt of an active turn triggers the
existing supervisor termination path. A run with requested control but no scoped sample
fails `unsupported` with `context_observation_missing`; cumulative usage cannot stand in.
A historical resume baseline may arrive after the first turn has already been admitted;
that crossing interrupts once the turn identity is known. This is reactive, not admission.
The failure reports peak observed input overshoot. Unobserved growth after a sample is
not bounded by that number.

Usage can arrive after a tool has finished. Its side effects can precede a
reactive stop and its output can add unmeasured context.

### Prior input ceiling before resume (point A)

CLI `run` and MCP `rhand_run` and `rhand_start` check the newest matching receipt for a current
request before creating a run. With either resume selector, the input includes
cache and is refused at or above the ceiling. An explicitly selected role uses
`context_ceiling - reserve_tokens`. Other resumes use
`[resume] max_prior_input_tokens` in the user config. That setting is optional.
A retained role can still produce advice. If prior input is unavailable, a
configured ceiling emits `context ceiling not checked` and the resume proceeds.
`describe` displays prior context and role advice without applying launch refusal.

A refusal exits 2 (MCP returns `isError`) and names the prior input, line and line
source. Start a fresh run with a summary or explicitly bypass this check for one
run with CLI `--resume-over-ceiling`. The override appears in request/result tags
as `rhand_resume_over_ceiling=true` and in the event stream, as the crossing
event's `admission_override` phase or as a notice. A role crossing without an
override retains the `admission` phase and its warning. MCP points at the CLI
flag. The prior observation represents the last verified request.

### Freeze independently scoped runs

This optional host integration requires Linux systemd and compatible wrapper
units. Ordinary cancellation and process group cleanup work separately.

`rhand freeze RUN_ID [--json]` requires the full canonical ID and a live,
verified independent user scope. It freezes that scope first, then active
`safe-run-*.scope` units with the exact Description
`safe-run [rhand-run=RUN_ID]`. It re-enumerates tagged units for late siblings.
The receipt gives exact InvocationIDs for verified frozen and pre-existing
scopes. A changed instance or unverified freezer state produces a partial pause
and excludes that unit from the manual thaw list.

An own-UID scan for `RHAND_RUN_ID` reports known matching processes outside the
identified scopes as a partial pause. Coverage beyond the verified scopes remains
unverified. Untagged legacy, heavy, inherited and shared scopes fall outside the
operation. A receipt is written to `freeze-<id>.json` in the run directory and
includes the same fields as `--json`.

The receipt lists host-approved manual commands in sibling-first order. Before
running each command, the host owner checks that the live InvocationID matches
and independently clears any watcher or manual hold. Observing a transition
around the freeze request serves as receipt evidence and leaves ownership to the
host owner. The command omits pre-existing freezes and never performs a thaw.

## Resume policy continuity and managed writer admission

CLI `--resume-run` additionally reads the source run's verified independent
custody from state and passes its exact memory/swap limits into the existing
own-scope launcher. Explicit `--own-scope` allocations replace those limits.
Retaining independent custody requires `--detach`; an incompatible launch
refuses before creating a run and names the fix. The acknowledgment identifies
`custody=independent(run:ID)` (or `cli`) and both byte limits. MCP cannot grant
independent custody and refuses such a continuation with the CLI alternative.
Inherited-custody sources retain the normal launcher behavior.

Native `--resume ID` can recover the timeout and role. For timeout continuity,
shared read-only resolution uses the existing sessions index, opens the newest
referenced run, verifies the harness and native identity against result/state/events,
and carries its timeout (including no limit). An explicit timeout choice wins.
Role recovery independently verifies the session namespace. No new index or
source recovery is involved. For timeout recovery without an index match,
resolution checks recorded native IDs across stored states first. Only when none matches does it scan events
of runs without a recorded ID, newest first. Detached CLI launches resolving to the 3600-second
default warn with the `--no-timeout` / `--timeout` fix; the default is unchanged.

`App::resolve_invocation` owns read-only `resume_run` resolution for CLI/MCP. The s14 native-identity lookup is retained: open the old run, read persisted result/state and then the event scanner, never invoke active readers or recovery. A new execution requires a new prompt. `--resume` and `--resume-run` conflict; empty/whitespace IDs refuse. Adapter validation preserves harness-specific formats. Codex/Gemini selectors which do not resolve to a full native UUID refuse during shared passive preparation and again at managed admission (`session_identity_unverified`); use the canonical `native_session_id` or `--resume-run`. When an adapter declares no native session home (including Cursor), known session IDs use a conservative per-user `(harness, session ID)` lock scope, independent of apparent homes. Different actual homes can therefore contend on the same ID. An adapter that declares a home but cannot resolve it still refuses with `session_home_unverified`; preview and launch agree. UUID identity is normalized only for adapters with known UUID sessions; opaque adapter IDs retain their spelling.

The base is the retained resolved `request.json`, including explicit no-timeout (`None` with resolution provenance), watchdogs, native context args, the qualified `context_budget`, schema/persona identity, billing and mailbox/transport. Context-budget overrides appear in the same field-level diff and repeat the fresh-run transport/enforcement checks; disabling a retained mailbox cannot silently disable its budget. Context observations belong to the new run and are never copied from source results. The old preset name is provenance, not a current lookup. Explicit CLI/MCP fields and fields from an explicitly selected role or preset override that base. An explicit native-argument sequence replaces the retained native arguments (including an explicitly selected preset's arguments), preventing duplicate conflicting context/settings flags. `--no-mailbox` / MCP `mailbox:false` disable a retained mailbox. Old caller tags, callbacks, once-keys and disposable resource ownership are not inherited. The current shared preparation/host/billing checks run again; MCP ceilings apply to the reconstructed request. A retained native permission posture under a bounded MCP ceiling is refused instead of being silently replaced.

For a run-ID resume, a selected role or preset uses the retained harness
when it does not provide one. An incompatible model alias still fails
resolution. An agy alias with effort encoded in its model ID uses the
retained effort when the caller, role and preset supply none. A selected
full agy model ID governs effort when those sources omit it. An explicitly
supplied effort must match the full ID.

`RunRequest.role` is an optional, additive field omitted on unenrolled runs.
`--resume-run` carries it forward. Native `--resume` checks receipts for a
matching harness, native session ID and verified session namespace, even
when the caller supplies a timeout. Role recovery and ceiling evidence use
the same effective session locator as managed-writer admission. For example,
Muse's locator is its data root beneath `XDG_DATA_HOME` or the default data
directory beneath `HOME`. Native recovery skips confirmed foreign namespaces
and reports an unknown prior role when it cannot verify a receipt's namespace.
Context ceiling advice requires namespace evidence with either selector.
MCP applies one permission ceiling gate for describe, run and start. It
uses the resolved request and, for run-ID resumes, retained metadata from
rhand's run store. The gate runs before persona loading or comparison,
advisory role-policy reads, adapter argument validation, native role lookup,
and native configuration reads for redaction, restoration or drift. On
run-ID resume, newly selected preset or role permissions of `native` are
substituted under a bounded ceiling. Retained or caller-explicit `native`
permissions are refused under that ceiling. Admitted requests continue
through the existing launch admission and supervisor checks. Permission
ceiling refusals identify the source of native arguments and how to remove
them, with argument values omitted.
Resolving the namespace itself reads no settings contents. An explicit role is still recorded
and gets a prior-context-unavailable diagnostic. Provenance and invocation
metadata identify the role's source. The resume drift report, comparison
and retained fingerprint use the same invocation-time role definition.
A missing or unreadable definition reports drift from a known definition.

Additive core contract: `RunRequest.resume_policy` and `RunResult.resume_policy` are optional, serde-defaulted `ResumePolicy { source_run_id, changes: BTreeMap<String, InvocationChange { before, after }> }`. These fields report redacted policy differences, not native enforcement. CLI stderr shows the same changes. `describe` exposes them in `request.resume_policy`; detached CLI acceptance JSON includes them. Source-run `provenance` is carried forward with its run identity. No existing fields are removed. This is wire-additive but source-breaking for Rust callers using exhaustive `RunRequest`/`RunResult` literals; those callers must add `resume_policy: None` or use `..Default::default()` where supported. Legacy requests remain readable; missing native authority fingerprints produce an explicit `unverified_legacy` difference.

The private `resume-policy.json` beside each new request records `session_namespace` when the adapter's effective session locator can be verified. It also retains source-preset-definition, route-definition and preset-argument fingerprints plus inspected native-authority facts (effective native home, binary path, known routing selectors, native settings file hashes, declared adapter hash). Current native-authority changes are shown as a fingerprint diff; this is not complete native input capture. Edited/deleted source presets produce an informational `source_preset_changed` difference without replacing retained policy. Unreadable inspected settings are recorded as `unreadable:<kind>` authority facts. Recording is supplemental: a snapshot inspection/write failure warns about the provenance gap and never strands or blocks a fresh launch; a missing/unreadable retained snapshot is explicitly unverified on resume, with existing secret-source checks still refusing unverifiable reconstruction. `--no-mailbox`, `--no-allow-mcp` and `--no-strict-model` can clear retained flags. A changed named route or persona refuses unless explicitly selected. Route credentials are reacquired from current named approved config, including environment expansion. Redacted preset args are reconstructed only when the source fingerprint and re-redacted argument sequence match; otherwise refuse. Redacted request env must be supplied again explicitly. No `<redacted>` value is replayed, and fingerprints never authorize launch.

The supervisor admits native writers under a nonblocking private lock keyed by harness + canonical effective native home + canonical session ID, or per-user harness + session ID when the adapter has no native-home declaration. It uses stable, no-follow, singly linked 0600 files below the verified caller-owned `/run/user/UID/rhand-session-locks` (0700), falling back to `/tmp/rhand-session-locks-UID` when that runtime root is unavailable or unsafe, independent of run-store/HOME/TMPDIR choice. Lock errors name the exact hashed file for inspection. Owner metadata records boot, PID/start identity, run identity and native child/group identity. Kernel flock release plus process/group checks permits stale recovery while refusing surviving native writers; uncertain identity fails loud. The supervisor retains the close-on-exec lock descriptor; native children and their descendants do not inherit it. A pre-exec PID claim plus native PID/start/process-group checks protects the supervisor-death window. The guard remains alive through native exit, capture drain, process-group cleanup and held-writer join. While held, a 60-second refresh keeps the inode mtime current for runtime/tmp ageing. Refresh failure records a warning, keeps the flock held and lets the run continue; repeated identical warnings are deduplicated. Stable lock entries remain after clean release: unlinking while another opener is waiting can split ownership across two inodes, so safe automatic reclamation is not implemented and entries can accumulate. Reclamation requires independently ensuring no caller holds or is opening that entry; a successful nonblocking flock alone does not prove that. Serialization requires all callers to see the same lock inode: separate container or mount namespaces with private runtime/tmp mounts are outside this guarantee. Even within one namespace, a caller unable to see a verified `/run/user/UID` selects `/tmp` and does not serialize with one using `/run/user/UID`. Cron/SSH sessions without a stable runtime root, logind removing the root, or restricted `/run` visibility can cause this split; all callers must retain the same visible selected root. Legacy candidates selecting only `/tmp` must not overlap new runtime-root candidates for the same session, since different roots do not serialize. Claude's preallocated fresh session is locked before spawn; adapters that report their fresh session identity only after spawn are registered at that event, so there is a discovery interval before that registration. Existing native tools do not participate in the lock. Pinned, recognized native busy output is normalized to `invalid_request` / `session_busy` with `retryable: true` and advice to wait/cancel, matching managed contention; generic database/auth/socket lock errors are not assumed to be session contention. `describe` acquires no lock and invokes no recovery or callback.
