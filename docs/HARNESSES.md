# Harness support matrix

Verification dates are recorded per row. Evidence: the live end-to-end tests (`crates/rhand-cli/tests/e2e_live*.rs`), `fixtures/*/README.md`, the adapter manifests, and (for the declarative rows) vendor docs. **Every cell is a claim with a source; where the source is a doc and not a run, the level says so.** Nothing declarative is ever reported `supported` (`Support::Unverified` at best, by construction in `rhand-generic`).

A capability describes translation. Admission checks the resolved request.
A probe supplies separate evidence about the local environment. For example,
an installed Codex can admit workspace-write with `sandbox=unverified` and
refuse read-only for `mcp_isolation_unverified`. Hosted mode controls the
configured environment and declared locators. It cannot certify confinement.

| Dated observations | Scope |
|---|---|
| agy 1.5.29, December 2026 | Hydrogen High selected in ACP. Serving unverified and subscription declared by the operator. |
| Muse 1.4.14, November 2026 | Recorded Meta success replay. No evidence for other models or billing classes. |
| Cursor | Fixture-derived, no live CLI verification. |
| Gemini CLI | Historical transcripts only. |

## 1. Verification levels

| Level | Meaning |
|---|---|
| **live-verified** | The real binary was run on this host and the claim was read off a captured stream (fixture committed). |
| **fixture-verified** | Adapter replays committed fixtures. Where the fixture is `synthetic-*` it proves the parser, not the harness. |
| **doc-derived** | Built from vendor docs/source only; the binary was never run by us. Flags and schemas can be wrong. |
| **declared** | A user wrote the TOML; rhand has no independent evidence. |

A harness row can mix levels (e.g. claude: success path live, usage-limit path synthetic). The "Gaps" column names the weakest parts.

## 2. Native adapters (Rust crates)

| Harness (`-H`) | Crate | Subscription path (what rhand drives) | Billing-sensitive ambient env | Level | Gaps (honest) |
|---|---|---|---|---|---|
| `claude` | rhand-claude | Claude plan login; `claude -p` draws plan limits. Evidence: `init.apiKeySource` = `none` on the capturing user's login. | 42 names: `PROVIDER_ENV` (33; e.g. `ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN`, `ANTHROPIC_BASE_URL`, `CLAUDE_CODE_USE_*`) + `MODEL_ROUTING_ENV` (9); see section 2.3 | **live-verified** (Claude Code 2.1.312, 2026-10-28; live cases below and native MCP/mailbox rows) | usage_limit / rate_limit / overloaded / auth / max_turns fixtures are synthetic; `--include-partial-messages` untested; plan-mode write behavior unproven. |
| `codex` | rhand-codex | ChatGPT login (`auth.json` `auth_mode` read as best-effort billing evidence). | `OPENAI_API_KEY`, `CODEX_API_KEY`, `CODEX_ACCESS_TOKEN`, `OPENAI_BASE_URL`, `OPENAI_ORGANIZATION`, `OPENAI_PROJECT`, `CODEX_INTERNAL_ORIGINATOR_OVERRIDE`, `GOOGLE_CLOUD_PROJECT`, `GOOGLE_CLOUD_LOCATION` | **live-verified** (codex-cli 0.165.0, reverified 2026-10-28; exec, held mailbox, process, hosted and mixed-harness rows) | usage-limit/overloaded and refresh-token wording remain synthetic; empty-home/rejected-key auth is live-proved. Workspace-write resume proves inside writes and one outside-write denial, while its manifest stays Unverified. Served model is unreported on the audited exec/rollout surfaces (section 2.6). Exec persona rides on argv (`-c developer_instructions`, additive), visible via `ps` and warned; held persona uses `thread/start.developerInstructions`. |
| `agy` | rhand-agy (native ACP) | Existing agy login. Active billing unverified. | `GEMINI_API_KEY`, `GOOGLE_API_KEY`, `GOOGLE_GENAI_USE_VERTEXAI` (inventory provisional) | **live-verified** (agy 1.5.7, 2026-11-12, Flash Low) | Gemini aliases select `agy acp`. Yolo only. Supports exact resume, streaming, and prompt-aggregate input, output, cache reads and reasoning. Selected model is configuration evidence. Opt-in mailbox supports FIFO queue, one overlapping steer and restart. No persona, schema, historical reader, MCP isolation or hosted-home claims. |
| `gemini` (retired: Google = agy; historical reader only) | rhand-gemini | Google OAuth login (`oauth-personal`, free Code Assist). | 15 names incl. `GEMINI_API_KEY`, `GOOGLE_API_KEY`, `GOOGLE_GENAI_USE_*`, `GOOGLE_CLOUD_*`, `GOOGLE_APPLICATION_CREDENTIALS`, and the routing var `GEMINI_MODEL`; see section 2.3 | **fixture-verified, source-derived**; only real captures are failures (auth tier, bad flag); a live E2E case confirmed rhand returns a typed `auth` failure in 2.4 s without hanging | No live success stream was possible on this host's auth (it would need an API key, which changes billing). Stream shapes come from the installed bundle source. Session reader is verified against real session files. |
| `cursor` | rhand-cursor | Cursor subscription via browser login (`apiKeySource` = `login`). | `CURSOR_API_KEY` | **doc-derived** (synthetic fixtures only); `rhand doctor` reports `NOT FOUND` here | Binary never present on this host. Every capability `unverified`; whether `session_id` equals the `--resume` chat id is unknown; `--` handling unknown. The prompt is a positional argv argument (stdin is undocumented as a prompt source), so it is visible in `ps` and bounded by the argv size limit; a prompt starting with `-` is refused. |
| `muse` | rhand-muse | Meta Muse Code subscription (flat rate, CLI-only; doc-derived commercial terms). | `META_API_KEY` (presence = pay-as-you-go, not the subscription; empty/whitespace counts as absent), `MUSE_AUTH_PATH` (launcher only), `MUSE_CUSTOM_HEADERS` (routing; not alone proof of billing) | **live-verified offline `echo` and basic `meta` success** (Muse Code 1.4.14-R7309.1, `muse-spark-1.3`, minimal effort) | Native model id, text and nonzero usage captured in `fixtures/muse/meta-success-1.4.14.ndjson`. Tool lifecycle/result normalization is replay-verified from 1.4.14 captures (bounded results, correlated ids, failure/rejection/cancellation/pending warnings; unknown arguments stay null). **Native Linux shell is externally blocked on the tested AppArmor host:** Muse's embedded bubblewrap is denied `net_admin`; system bwrap passing does not prove it works. Default-posture, model-driven shell restoration awaits live proof; yolo shell successes are a separate posture. See GOTCHAS §2.5. Missing native credentials are live-typed `auth`; quota/overload errors remain synthetic. Stored-key billing, permission enforcement and output-schema behavior remain unverified. **Resume (1.4.14-R7309.1, offline echo): rhand validates retained identity and prior turn input before native spawn, with relative XDG/HOME paths resolved from the child cwd. Verified missing sessions fail `invalid_request` / `session_not_found`; unknown/unreadable storage fails `invalid_request` / `session_unverifiable`. Detached preflight settles asynchronously through `wait`/`result` without a native child. Native `exec --session-id` alone silently creates a missing UUID; the separate native open is not atomic against concurrent deletion.** **Model ids (2026-11-10, Muse Code 1.4.15-R8339.1):** the built-in alias `muse-ember` mapped to catalog id `muse-ember-1.0` (provider catalog row: visible, released 2026-10-01, 1,007,997-token context, 128k output, efforts minimal/low/medium/high/xhigh/max). A live `rhand run -H muse -m muse-ember-1.0 -e minimal --disable-sandbox` returned `OK` with served model `muse-ember-1.0`. `muse model-profile show <id>` resolves any string, so it does not prove an id exists; read the catalog at `~/.local/share/muse/model-catalog/`. **Since 2026-12-08 (Muse Code 1.4.25):** `muse-ember` and `ember` map to catalog row `muse-ember-1.1` (same context, output and effort tiers); the alias `muse-ember-1.0` pins the old model. Muse auto-updates to a new versioned binary path; legacy exact grants were orphaned by updates (observed on 1.4.15). The directory/prefix setup now covers future versions in the same verified directory; kernel attachment across two versions remains a human verification step before claiming restoration. |
| `api` | rhand-api (child `rhand __api`) | Route-declared billing (`payg` or `coding_plan`), else `payg` only for ambient `ANTHROPIC_API_KEY`/`OPENAI_API_KEY` without `RHAND_API_BASE_URL` (bare `RHAND_API_KEY` or a redirected base URL reports `unknown`). | none by design (the key env name and endpoint govern evidence) | **live-verified** on the OpenAI-compatible wire (DeepSeek and OpenRouter captures); **doc-shaped + loopback wire-captured** for the Anthropic Messages wire | No live Anthropic or MiniMax API success captured yet. No streaming. Structured output and effort remain unverified per provider. |

The API harness refuses `:online` suffix segments and model IDs that start with `@` or contain `@preset/` before launch (`api_server_tools`). When a usable provider reply shows unoffered tool activity, the run fails with `unoffered_tool_use`.

The first line of `stdout.native` records the tools rhand sent in `rhand_api_meta.tools_offered`. For provider-side tools, the reply check can fail only after the provider ran and reported them, so any query has already left. Account defaults and search-native models can still use tools with plain IDs. Unreported activity can occur even on a succeeded run. Expect `[]` for plain requests and OpenAI JSON schema requests, or `["rhand_output"]` for an Anthropic schema request. Use the run directory reported by rhand.

```sh
jq -c 'select(.rhand_api_meta) | .rhand_api_meta.tools_offered' "$run_dir/stdout.native"
```

### 2.1 What the live suite actually proved (claude and codex)

Source: `crates/rhand-cli/tests/e2e_live.rs` ( `RHAND_LIVE=1`, cheapest models: claude `-m haiku`, codex `-c codex-mini`; 17 live calls on 2026-10-21/22). Each cell is PASS from a recorded run, not a claim from docs.

| Case | claude | codex |
|---|---|---|
| `run --json` success: status, final text, native session id, usage (claude also `model.served` and `route.evidence` = `apiKeySource`) | PASS | PASS |
| `sessions show <id> --json` reads the session the run just created, 0 malformed lines | PASS (36 lines: 3 parsed, 33 counted as unknown) | PASS (18 lines, all parsed) |
| `--resume <native_session_id>` recalls earlier context, same session id | PASS | PASS |
| `--schema` gives `structured_output` | PASS | PASS |
| persona via `persona_dirs` | PASS | PASS (56.6 s; cause not investigated) |
| tool use with `--perms yolo` creates a file | PASS | PASS |
| detach, then cancel: `cancelled`, child pid dead, process group empty | PASS | PASS (first attempt was a test-design failure: the run finished before cancel) |
| bogus model: `failed`, typed `model_unavailable`, exit 1 | PASS | PASS |
| gemini only: typed `auth` failure (ineligible account tier), no hang | n/a | n/a |

Not covered by the original 2026-10-21/22 capture: workspace-write and read-only enforcement, `--stream`, fan-out, usage-limit/overloaded real shapes, codex persona+resume (Unsupported by design), any gemini/cursor success. Current Claude coverage is recorded below. The matrix above was captured before the evidence rule and invoker fields existed; on 2026-10-22 two haiku calls (text and `--json`) through a current binary succeeded with `evidence: turn_completed@stdout.native:16`. Open question from that run: if `rhand cancel` signals a lingering process after the native terminal success was already persisted, the result is `cancelled`, not `succeeded`.

Claude recheck (2.1.312, 2026-10-28): the success, history, resume, schema, persona, tool, detach/cancel and bogus-model cases above passed, as did Claude held steer/queue/restart, the native MCP client, MCP backend, fan-out and hosted auth/ancestor checks. Native `model.served` remained `claude-haiku-5-5`; the MCP plan-mode test used the explicit Sonnet-to-Haiku alias override described in section 2.7. The shared resume-with-mailbox test passed its Claude assertions but failed a Codex-only history assertion that expects a marker absent from its fallback seed. These are current checks, not new fixture provenance; existing captures retain their original versions.

Codex 0.165.0 was reverified on 2026-10-28: the later live suite also covers JSON/text fan-out, MCP nesting, held steer/restart/resume, process-tree cleanup, and workspace-write resume with inside-write success and outside-write denial. Those supersede the Codex coverage gaps in the historical paragraph above. Read-only enforcement and real quota/overload shapes remain unproved; persona+resume stays refused. The 0.165.0 invalid-model stream carries plain prose where the original 0.163.0 fixture nested a JSON error body; both replay as `model_unavailable`.

### Context evidence for resume

| Harness and path | Evidence used by the resume ceiling |
|---|---|
| Claude print and held | The last assistant request's input, cache creation and cache read counters. Early failures may have no observation. |
| Codex exec | The last request's native rollout `token_usage_record.usage` when the session, fresh completed turn and its aggregate counters agree with the exec receipt. Source `codex.rollout.token_usage`. |
| Codex app-server mailbox | `thread/tokenUsage/updated` supplies `tokenUsage.last`. Historical replay by itself leaves the ceiling unverified. |
| agy ACP | The last scoped `session/update` with `usage_update.used` and `size` during an active prompt. These are native context occupancy and window size. Source `agy.acp.usage_update`. For this source, `context.output_tokens: 0` represents an unavailable output breakdown. The configured ceiling applies to roleless agy resumes. Role-scoped resumes report `evidence_home_unverified` until agy has a verified session-home locator. |
| Muse exec | `run.usage` reports run totals by model. The ceiling stays unverified without a context observation. |

Older receipts may lack context. `rhand describe --resume-run RUN_ID "continue"` names the reason on stderr and in the JSON `resume_context` object when prior context is unavailable. Its `ceiling_verified` field is false in that case.

### Muse sandbox admission and setup

Shared admission (also `describe`) checks the resolved versioned Muse binary's embedded bwrap on Linux before every sandboxed launch. `invalid_request / sandbox_unavailable` names `rhand setup muse` and the explicit opt-out. The verified v3 launcher is pinned to its installed native version, so upgrades trigger a fresh check. `rhand setup muse --dry-run` prints the directory/prefix profile; interactive setup uses one sudo prompt on restricted Ubuntu, then checks again. JSON mode returns the plan/`needs_admin` without prompting; `--remove` unloads/removes only the stable directory/prefix profile, even if the previous native version disappeared. No sysctl change or bwrap allowance is used. CLI `--disable-sandbox`, preset `disable_sandbox = true`, and MCP `disable_sandbox: true` (yolo ceiling only) record an explicit opt-out; existing Muse yolo presets remain compatible. macOS checks Seatbelt only; Windows guides/runs Muse's own check/setup and is unverified here. The full native shell after setup remains a human verification step on this host.

The grant follows the path, not the binary contents: one quoted `<canonical-install-directory>/muse-bin-*` attachment admits future releases and **any suffix**, including empty or unusual suffixes. It covers immediate matching filenames, not nonmatching siblings, subdirectory executables or resolved symlink targets outside the directory. Any local user able to execute matching contents receives the grant. Keep the writer boundary private: preflight is admission, **not revocation**; the loaded grant persists until `--remove`. Setup checks the selected regular executable, canonical ancestors and every existing matching executable before probing or sudo. Every default-sandbox admission rechecks the selected binary, ancestors and account privacy before probing or cache lookup. Foreign owners, world writers, shared/unverifiable group writers and named/default ACL writers fail `unsafe_sandbox_path`. A verified private primary group remains allowed: `/usr/bin/getent` must establish no other primary account or supplementary member. `/usr/bin/getfacl` (the `acl` package) is required on Linux; unreadable or unsupported ACL evidence fails closed, and named writers are refused even if masked today. Plans show owner/mode, `group_write_reason`, `acl_write_reason` and writer fingerprints. Removal skips executable probing and remains available with warnings for unsafe or missing binaries; it never changes permissions. `legacy_profiles` lists older exact grants with separate removal argv only after exact byte/identity verification; foreign files and symlinks receive no removal plan. Pattern `--remove` leaves those legacy grants in place.

JSON mode, including `--json --dry-run`, exits 2 with `needs_admin` when administration is required. An unsafe path also exits 2 with its typed refusal. Text-only dry-run exits 0 for an inspectable safe plan. Successful macOS Seatbelt availability checks remain `unverified`, including in describe. Linux diagnostics distinguish restriction enabled, disabled and unknown; when it cannot be established, setup says so and will not guess a repair.

### 2.3 Env scrub and report lists (checked against the installed binaries)

Two lists per adapter (see docs/ARCHITECTURE.md §3). **Reported**: `billing_sensitive_env`, present names go to `route.conflicts`, never stripped; they gate `--require-billing` and `RHAND_BILLING_GUARD=strict`. **Unset**: `CommandSpec.env_unset`, removed from the child (parent-session identity); route `env_set` and request `env` re-inject after. Method and every name: `fixtures/<h>/README.md` "Env scrub".

| Harness | Version checked | Reported (billing / routing) | Unset (parent-session identity) |
|---|---|---|---|
| claude | 2.1.312 | `PROVIDER_ENV` 33 names (ANTHROPIC_{API_KEY, AUTH_TOKEN, BASE_URL, CUSTOM_HEADERS, UNIX_SOCKET, IDENTITY_TOKEN[_FILE]}, `CLAUDE_CODE_USE_{BEDROCK,VERTEX,FOUNDRY,ANTHROPIC_AWS,ANTHROPIC_GOOGLE_CLOUD,GATEWAY,MANTLE}`, gateway/host auth vars, cloud-provider base URL/project vars, `CLAUDE_AGENT_SDK_CLIENT_APP`); `MODEL_ROUTING_ENV` 9 names (`ANTHROPIC_MODEL`, `ANTHROPIC_DEFAULT_*_MODEL`, `CLAUDE_CODE_SUBAGENT_MODEL`, ...) reported, never stripped. `CLAUDE_CODE_OAUTH_TOKEN` deliberately absent (subscription auth). | `PARENT_SESSION_ENV` 24 names (`CLAUDECODE`, `CLAUDE_CODE_{ENTRYPOINT,SESSION_*,CHILD_SESSION,...}`, `AI_AGENT`, `TRACEPARENT`, ...) |
| codex | 0.165.0 | `OPENAI_API_KEY`, `CODEX_API_KEY`, `CODEX_ACCESS_TOKEN`, `OPENAI_BASE_URL`, `OPENAI_ORGANIZATION`, `OPENAI_PROJECT`, `CODEX_INTERNAL_ORIGINATOR_OVERRIDE`, `GOOGLE_CLOUD_PROJECT`, `GOOGLE_CLOUD_LOCATION`; `OPENAI_MODEL` / `CODEX_MODEL` absent from the binary; GCP project/location affect routing only with that provider selected | `CODEX_THREAD_ID`, `CODEX_TOOL_CALL_ID`, `CODEX_SESSION_ID` (role unconfirmed). `CODEX_SANDBOX*` left alone (native signal) |
| gemini | 0.42.0 | 15 names incl. `GEMINI_API_KEY`, `GOOGLE_API_KEY`, `GOOGLE_GENAI_USE_{VERTEXAI,GCA}`, `GOOGLE_CLOUD_{PROJECT,PROJECT_ID,LOCATION,ACCESS_TOKEN}`, `GOOGLE_APPLICATION_CREDENTIALS`, `GOOGLE_{GEMINI,VERTEX}_BASE_URL`, `GEMINI_DEFAULT_AUTH_TYPE`, `GEMINI_CLI_CUSTOM_HEADERS`, `GEMINI_CLI_USE_COMPUTE_ADC`, and `GEMINI_MODEL` (routing) | none (no parent marker exported) |
| muse | 1.4.14-R7309.1 | `META_API_KEY`, `MUSE_AUTH_PATH` (launcher only), `MUSE_CUSTOM_HEADERS` | `MUSE_PARENT_SESSION_ID`, `MUSE_PARENT_SESSION_PROJECT`, `MUSE_PARENT_SESSION_THREAD` (live: retained `spawned_by` metadata) |
| cursor | not installed | `CURSOR_API_KEY` (doc-derived) | none |
| api | n/a | none by design (key env name is the evidence) | none |

Known gaps: `RouteInfo.env_unset_applied` records only the route's unsets (not the adapter's); no prefix unset (rhand names three `CLAUDE_CODE_HOST_*` variables rather than stripping the whole family); `TRACEPARENT` is unset, so trace propagation needs `req.env`; codex `CODEX_API_KEY` over a chatgpt login is decided by the runtime's post-settle `require_billing` check, not the adapter. Billing abort under `--require-billing subscription`: claude on init `apiKeySource` != `none`; codex on `auth.json` `auth_mode=apikey`.

The Codex list was rechecked against the 0.165.0 binary and tagged source: [`model-provider-info/src/lib.rs:550`](https://github.com/openai/codex/blob/rust-v0.165.0/codex-rs/model-provider-info/src/lib.rs#L550) names the OpenAI project header, and [`model-provider/src/gcp/mod.rs:70`](https://github.com/openai/codex/blob/rust-v0.165.0/codex-rs/model-provider/src/gcp/mod.rs#L70) reads the new Vertex project/location inputs. Reporting is static, so a required-billing guard conservatively refuses these variables even when their provider is inactive.

In Codex 0.165.0, `OPENAI_BASE_URL` remains conservatively reported, but it does not redirect the built-in model endpoint. The root config key `openai_base_url` does; the reserved `model_providers.openai` table cannot be overridden. A native local-HTTP probe confirmed the OpenAI project/org headers under that explicit config override. See GOTCHAS §2.2 entries 23–24 and [tagged config source](https://github.com/openai/codex/blob/rust-v0.165.0/codex-rs/core/src/config/mod.rs#L3979).

### 2.4 Codex git-repo check and native refusals

rhand no longer passes `--skip-git-repo-check` (native parity: the harness's own git check stays on). Without the explicit yolo bypass, Codex 0.165.0 refuses a directory with no qualifying git marker, regardless of its trust setting, and rhand maps it to failed/`invalid_request` `not_git_repo` with a hint. Opt out per run with `rhand run -H codex ... -- --skip-git-repo-check`, or persistently with `extra_args = ["--skip-git-repo-check"]` in a codex preset in the user config. Do not move the run into an unrelated repository to satisfy the check. Live fixtures (codex-cli 0.163.0): `fixtures/codex/not-git-repo.stderr.txt`, `resume-missing-session.stderr.txt` (`session_not_found`). The live E2E suite now `git init`s codex work dirs. Model and resume ids starting with `-` are rejected by all adapters; claude and codex use the `--flag=value` forms.

Reverified on 0.165.0: missing-session and non-git refusal rows pass. An ancestor `.git` file qualifies; a `.git` directory requires `HEAD`, whose contents are not validated. A free native probe refused an empty `.git` directory and passed the guard after adding `HEAD`. Source: [`exec/src/lib.rs:1010`](https://github.com/openai/codex/blob/rust-v0.165.0/codex-rs/exec/src/lib.rs#L1010), [`git-utils/src/info.rs:784`](https://github.com/openai/codex/blob/rust-v0.165.0/codex-rs/git-utils/src/info.rs#L784).

### 2.5 Capability snapshot (manifest values, 2026-10-21)

`S` supported, `U` unverified, `-` unsupported. Columns: stream = streaming events, res = resume, sch = output schema, per = persona, eff = effort, ro/ww/yolo = permission postures, use = usage, mod = served model, bill = billing evidence, rd = session reader.

| Harness | stream | res | sch | per | eff | ro | ww | yolo | use | mod | bill | rd |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| claude | S | S | S | S | S | S | S | S | S | S | S | S |
| codex | S | S | S | S | S | S | U | S | S | - | S | S |
| agy | S | S | - | - | S | - | - | S | S | U | U | - |
| gemini (historical; execution refused) | U | U | - | - | - | U | U | U | U | U | - | S |
| cursor | U | U | - | - | - | U | - | U | U | U | U | - |
| muse | U | U | U | - | U | U | U | U | U | U | U | - |
| api | - | - | U | S | U | S | - | - | S | S | S | - |

(Re-derived 2026-10-22 from `rhand list harnesses --json`; agy updated from its native ACP manifest and real Flash Low integration tests on 2026-11-12. Other rows retain their historical capture dates. `gemini` billing-evidence and `cursor`/`muse` columns are as the manifests state them; if an adapter changes, its manifest is the source of truth, not this table. Note `S` is not a verification level: `codex` persona is `S` because fresh-exec persona was live-proved, while `resume`+persona is Unsupported.)

### 2.6 Codex: why `model.served` is absent and `--strict-model` is refused

Reverified on codex-cli **0.165.0** with `gpt-6-luna` in the 2026-10-28 live suite and the tagged [`exec event definitions`](https://github.com/openai/codex/blob/rust-v0.165.0/codex-rs/exec/src/exec_events.rs). The original 0.163.0 audit used one live call and 120 rollout files; that historical census was not repeated.
- `codex exec --json` events: `thread.started`, `turn.started`, `item.completed`, `turn.completed` (usage). No model field.
- The rollout file's model-bearing fields are `turn_context.model`, `turn_context.collaboration_mode.settings.model`, `event_msg/thread_settings_applied.thread_settings.model`, `world_state.state.model` and `session_meta.base_instructions.provenance.model`. All are the thread's **settings**: they hold the value passed with `--model` (or the codex config default) and are written before the model answers. The only server-originated id is `token_usage_record.response_id`, which names no model. A settings echo is not served-model evidence, so rhand does not copy it into `model.served`.
- Codex's binary reads an `openai-model` response header, but the 0.163.0 audit found it persisted in neither surface; the 0.165.0 smoke rollout/exec stream and event schema likewise supply no server-reported model. Other transports and response headers were not comprehensively audited.
- Result: `model.served` stays absent for codex, the `served_model` capability stays `Unsupported`, and `--strict-model` is refused before spawn. `model.selected` records the last `turn_context.model` from the already-located rollout, or the acknowledged thread model on the held path when available. `model.served_unverified` explains that this is client-side evidence; an unreadable rollout leaves its selection absent and is named in the reason. Neither field proves what the provider served. Lifting this needs codex to report the server's model; revisit when it does.

Across harnesses, `model.served_unverified` explains every newly settled result
without `model.served`, including failures and runs that never launched. Claude
and direct API responses report provider identity; their successful model-bearing
results omit the explanation. Muse retains its native reported identity when
present (its capability remains Unverified). Cursor, historical Gemini and
declared adapters retain their existing evidence and capability levels; missing
identity is explained without substituting caller intent. Legacy stored results
may omit both new fields.

### 2.7 Claude: read-only is plan mode, and plan mode can change the served model

- Claude `--perms read-only` uses native plan mode and offers only the built-in Bash, Read, Glob and Grep tools. A requested output schema also enables Claude's structured-output tool.
- The same built-in tool limit applies to fresh, resumed and mailbox runs, including explicit `--allow-mcp` runs. Bash stays available by default under native plan permissions. Plan mode still tells Claude to create a plan file. `Write` is not offered; Bash writes depend on plan permissions. The argument list governs caller extras only. rhand adds no OS sandbox or network block for Claude, so a shell command that plan mode permits can write files or send data. User MCP is excluded by default.
- Observed live on Claude Code 2.1.308 (2026-10-22): a plan-mode run requested with `-m haiku` was served `claude-sonnet-5-5`. The 2.1.312 binary still maps the literal `haiku` alias to `sonnet` in plan mode, but the Sonnet model is configurable. In the 2026-10-28 MCP live test, `ANTHROPIC_DEFAULT_SONNET_MODEL=claude-haiku-5-5` kept the plan-mode response on Haiku. Read model identity from the response and price estimates from native usage, rather than assuming the requested alias determines them.
- rhand reports it: without `--strict-model`, the result's `warnings` says `served model differs from the request` and names both models; with `--strict-model` the run fails `model_mismatch` (outputs kept). Use `--strict-model` to refuse the switch.

#### Claude read-only caller arguments

After `--` on the CLI, or in a preset's `extra_args`, use these exact forms. Each option may appear once, in any order. Pass each option and its value as separate arguments.

| Form | Value |
| --- | --- |
| `--tools V` | A comma-separated selection from `Bash,Read,Glob,Grep`, with no spaces or empty entries, or `""` for an empty list |
| `--max-budget-usd V` | A positive decimal made of digits and at most one decimal point |
| `--system-prompt V` | Nonempty text that starts with a character other than `-` |
| `--setting-sources V` | `""` only |
| `--restricted`, `--safe-mode`, `--disable-slash-commands` | No value |

Using `--restricted`, `--safe-mode` or `--setting-sources ""` requires an explicit `--tools` selection that excludes Bash, because these options can skip settings that guard Bash. The list applies with and without `--allow-mcp`. Hosted settings checks and the MCP server's operator ceiling also apply.

On `--resume-run`, rhand keeps the saved arguments unless the new call or preset supplies at least one. A read-only run saved with an unlisted argument is therefore refused until you pass an allowed list, which replaces the saved one.

rhand refuses other forms before native launch with `invalid_request` / `read_only_args`. It sends one `--tools=…` argument and forwards the other accepted arguments unchanged.

### 2.8 Native web tools (`--allow-web`)

Checked on 2026-12-09 against the installed binaries (`claude 2.1.341`, `codex-cli 0.174.0`, `agy 1.5.27`, `muse 1.4.28`). Codex was rechecked on 2026-12-11. `describe` and `status` show the choice in `invocation.allow_web`. `--resume-run` retains the original choice unless a web flag is supplied.

| Harness | `--allow-web` behavior | Evidence / notes |
|---|---|---|
| `claude` | Adds `--allowedTools WebSearch WebFetch` (one-shot and held). **Refused** with `--perms read-only` (`unsupported`). | `claude --help` documents `--allowedTools <tools...>`. Read-only fixes `--tools=Bash,Read,Glob,Grep` (section 2.7), which excludes `WebSearch` and `WebFetch`; rhand refuses the combination rather than widening read-only silently. |
| `codex` | Codex offers web search by default. `--allow-web` passes `-c web_search="live"`, and `--no-allow-web` disables it with `-c web_search="disabled"`. Both apply to exec, resume, and held app-server. | Omitting both flags leaves Codex's native configuration in effect and records `value: null`, `source: harness_default`. |
| `agy` | Refused before spawn (`unsupported`). | Neither `agy --help` nor `agy acp --help` exposes a native web switch. |
| `muse` | Refused before spawn (`unsupported`). | `muse exec --help` exposes only `--disable-web-tools` (no positive switch to enable web tools; `--sandbox-network` governs shell sandbox networking). |
| `api` | Refused before spawn (`unsupported`). | Direct API harness executes no tools and refuses server-side tool suffixes. |
| `cursor` | Refused before spawn (`unsupported`). | Binary not installed on host; no verified native web switch. |
| `gemini` | Refused before spawn (`unsupported`). | Binary not installed; harness retired in favor of `agy`. |
| declared (`rhand-generic`) | Refused before spawn (`unsupported`). | Declarative TOML tables have no web-tool flag schema; pass native flags via `--` or `args`. |

### 2.9 Direct API providers and MiniMax

`rhand call` sends one stateless API request through the same supervisor and run
store as `rhand run`. Use `--provider` with an `api` route from `rhand list routes`.
`-m` is the provider's native ID. Preview with `rhand call describe --provider minimax`
with the MiniMax credential available. `rhand runs --harness api` lists calls.

- **Anthropic-wire effort (`rhand-api`):** `-e <level>` sends `output_config: {"effort": "<level>"}` on the Anthropic Messages wire (values are passed through; the provider validates) and `reasoning_effort` on the OpenAI-compatible wire. The route’s optional `default_effort` applies when the caller omits `-e`. The route’s optional `served_match` patterns apply when the wire model equals the route’s default `model`.
- **API billing evidence:** `RHAND_API_KEY` emits evidence `api key from RHAND_API_KEY` (no payer claim); `ANTHROPIC_API_KEY` and `OPENAI_API_KEY` emit `metered api key from <VAR>`, which proves `payg` only when `RHAND_API_BASE_URL` is absent, blank, or a default wire endpoint. Declared routes (both `payg` routes and `coding_plan` routes such as `minimax`) keep their declaration without contradiction. A provider route with no billing declaration and no payer evidence fails closed under `--require-billing`.
- **MiniMax-M4 routes and aliases:**
  - `minimax` and pinned `minimax-m4`: harness `claude`, native id `MiniMax-M4[1m]`, route `minimax-in-claude` (`billing = "coding_plan"`, `CLAUDE_CODE_ALWAYS_ENABLE_EFFORT = "1"`, `CLAUDE_CODE_EFFORT_LEVEL` in `env_unset`, `ANTHROPIC_DEFAULT_{OPUS,SONNET,HAIKU}_MODEL = "MiniMax-M4[1m]"`), `served_match = ["MiniMax-M4*"]`, `efforts = ["low", "medium", "high", "xhigh", "max"]`, `default_effort = "medium"`. Verified via loopback wire capture against real `claude 2.1.341` (`model: "MiniMax-M4"`, `output_config.effort` `"low"` with `-e low` and `"medium"` without `-e`, beating an ambient `CLAUDE_CODE_EFFORT_LEVEL=max`).
  - `minimax-m3`: pinned legacy `MiniMax-M3[1m]` on `minimax-in-claude` (`served_match = ["MiniMax-M3*"]`, no effort policy; Claude Code background calls on that route use M4).
  - The `minimax` provider uses the Anthropic wire with default model `MiniMax-M4`, effort `medium`, served pattern `MiniMax-M4*` and a 32,000-token output limit. It declares `coding_plan` and reads `MINIMAX_API_KEY`. The wire sends `x-api-key` and `anthropic-version`.
  - `kimi-in-claude` also sets `CLAUDE_CODE_ALWAYS_ENABLE_EFFORT = "1"` and strips `CLAUDE_CODE_EFFORT_LEVEL`.

## 3. Declarative harnesses (`rhand-generic`, `examples/harnesses/*.toml`)

Pasteable `[harnesses.<id>]` tables. All eight parse with `Generic::from_spec`, build a command, and (for the three with JSON markers) succeed only on their declared marker, enforced by `crates/rhand-generic/tests/examples.rs` against **synthetic lines written from the docs**. That proves the declaration is well-formed, not that the CLI emits what the docs say. None was run: none of these binaries is installed on this host.

Success semantics: `success = "exit_code"` is an explicit opt-in whose outcome carries a warning and `terminal_evidence() = "exit status 0 (declared success = exit_code)"`; `success = "json_pointer"` needs `success_pointer` (+ optional `success_equals`, `error_pointer`) to match a stdout line, and the evidence names that line. A text harness declaring neither is rejected by `from_spec` with a teaching error.

| Harness | File | Invocation declared | Subscription path | Billing-sensitive env | Success proof | Level | Capabilities (all `unverified` at best) | Doc source (fetched 2026-10-21) |
|---|---|---|---|---|---|---|---|---|
| OpenCode | `opencode.toml` | `opencode run <prompt>` (text) | provider logins (`opencode auth login`) | not documented (left empty) | `exit_code` | doc-derived | model, effort (`--variant`), yolo (`--auto`) | opencode.ai/docs/cli |
| GitHub Copilot CLI | `copilot.toml` | `copilot -p <prompt> --silent --no-ask-user` | GitHub Copilot entitlement | `COPILOT_GITHUB_TOKEN`, `GH_TOKEN`, `GITHUB_TOKEN` | `exit_code` | doc-derived | model, workspace-write (`--allow-tool=write`, scope unverified), yolo | docs.github.com Copilot CLI programmatic reference |
| Grok Build | `grok.toml` | `grok -p <prompt> --output-format plain` | `grok login` (3rd-party: SuperGrok Heavy, beta) | `XAI_API_KEY`, `GROK_CODE_XAI_API_KEY` (which is honoured: unverified) | `exit_code` (JSON schema undocumented) | doc-derived | model, yolo (`--always-approve`) | docs.x.ai/build/cli/headless-scripting |
| Qwen Code | `qwen.toml` | `qwen --prompt <p> --output-format stream-json` | Qwen OAuth / API (auth page not fetched) | not documented | `json_pointer` `/subtype == "success"`, error `/is_error` | doc-derived + **inference** that stream-json lines match the documented `json` shapes | model, ro (`plan`), ww (`auto-edit`), yolo | qwenlm.github.io/qwen-code-docs headless |
| Amp | `amp.toml` | `amp --execute <p> --stream-json` | Amp account (credits/free tier not verified); `AMP_API_KEY` for scripts | `AMP_API_KEY` | `json_pointer` `/subtype == "success"`, error `/is_error` | doc-derived | yolo flag recalled, not on fetched pages | ampcode.com/docs/cli/execute-mode, ampcode.com/news/streaming-json |
| Factory Droid | `droid.toml` | `droid exec -o json` (prompt on stdin) | Factory plan/credits | `FACTORY_API_KEY` | `json_pointer` `/subtype == "success"`, error `/is_error` | doc-derived | model, effort, ro (default), ww (`--auto low`), yolo | docs.factory.com/cli/droid-exec/overview |
| Kimi Code CLI | `kimi.toml` | `kimi --quiet --prompt <p>` | `kimi login` (OAuth) | not documented (blind spot) | `exit_code` (stream-json has no terminal marker) | doc-derived | model only. **No read-only posture exists in print mode** (implies `--afk`) so perms are undeclared and requests fail loud | moonshotai.github.io/kimi-cli (command ref, print mode) |
| Crush | `crush.toml` | `crush run --quiet` (prompt on stdin) | none: bring-your-own provider keys | `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `GEMINI_API_KEY`, `OPENROUTER_API_KEY`, `GROQ_API_KEY`, `MOONSHOT_API_KEY`, `ZAI_API_KEY` (README lists more) | `exit_code` (no JSON mode) | source-derived (README + `internal/cmd/run.go` via `gh api`) | model, effort, yolo (position of `--yolo` unverified) | github.com/charmbracelet/crush |

### 3.1 What the declarative adapter cannot do (so these rows never claim it)

No streaming events, resume, output schema, usage/cost, billing evidence or session reader. `jsonl` text extraction is "last line carrying the pointer wins", so harnesses that deliver the answer as several partial text events (OpenCode `--format json`, Kimi `stream-json`) cannot be driven faithfully this way; that is why those two use plain text. Promoting any of them to a native crate is the path to `supported` capabilities.

### 3.2 Not covered

Gemini CLI, Cursor and Muse Code are native crates (section 2). Not researched: Aider, Goose, Cline, Warp, Windsurf. A harness the user declares is level **declared** until someone captures a stream.

## 4. How to promote a row

1. Capture a real stream with the cheapest model and a tiny prompt (`RHAND_LIVE=1`), commit it under `fixtures/<id>/` with the exact command in the README.
2. Replay it in a test that asserts `Succeeded` iff the native terminal marker, then flip only the capabilities the capture proves.
3. Update this table's level and move the cell's "Gaps" text to what remains.

## 5. Hosted mode: locators, logins, ancestors

For `RHAND_HOST` (see [EMBEDDING.md](EMBEDDING.md) and [ARCHITECTURE.md](ARCHITECTURE.md) section 3b). Each adapter declares where it keeps state and login (`Harness::home()`); these are the facts, recorded in `fixtures/<h>/README.md` ("Locators and login (hosted mode)"). Evidence level per row: **traced** = observed with `strace` or by behaviour on the host (claude 2.1.309, codex-cli 0.163.0, gemini 0.42.0, muse 1.4.14-R7309.1), **source** = read from the installed bundle or launcher script, **help** = from `--help` text, **doc** = vendor docs only. "Depth" is how many levels the guard scans for symlinks.

### 5.1 Locators

| Harness | Kind | Relocated by (first set wins), with sub-path | Default under `HOME` | Depth | Evidence |
|---|---|---|---|---|---|
| claude | config (settings, hooks, MCP, user `CLAUDE.md`, rules, skills, plugins, sessions) | `CLAUDE_CONFIG_DIR` | `.claude` | 3 | traced |
| claude | auth file | `CLAUDE_CONFIG_DIR` + `.credentials.json` | `.claude/.credentials.json` | 0 | traced |
| claude | global state file | `CLAUDE_CONFIG_DIR` + `.claude.json` | `.claude.json` | 0 | traced (lands inside the config dir when relocated; a fresh one is created) |
| claude | Anthropic profile store | `ANTHROPIC_CONFIG_DIR`; `XDG_CONFIG_HOME` + `anthropic` | `.config/anthropic` | 2 | traced (both redirects) |
| codex | config + auth (`config.toml`, `AGENTS.md`, hooks, skills, `auth.json`) | `CODEX_HOME` | `.codex` | 1 | traced |
| codex | auth file | `CODEX_HOME` + `auth.json` | `.codex/auth.json` | 0 | traced |
| codex | sessions | `CODEX_HOME` + `sessions` | `.codex/sessions` | 4 (`YYYY/MM/DD/<file>`) | source (rhand's reader) |
| gemini | config, history, tmp, credentials | `GEMINI_CLI_HOME` + `.gemini` (the variable replaces the *home dir*, so data lands in `$GEMINI_CLI_HOME/.gemini/...`) | `.gemini` | 2 | source and traced (unauthenticated only) |
| muse | config | `XDG_CONFIG_HOME` + `muse` | `.config/muse` | 1 | traced |
| muse | launcher auth file (native auth is also covered by the config locator) | `MUSE_AUTH_PATH` (the file); `XDG_CONFIG_HOME` + `muse/auth.json` | `.config/muse/auth.json` | 0 | source (launcher); 1.4.14 native provider ignores `MUSE_AUTH_PATH` (live) |
| muse | data (sessions, skills, plugins and their hooks) | `XDG_DATA_HOME` + `muse` | `.local/share/muse` | 2 | traced |
| cursor | none declared (binary never run; `CURSOR_CONFIG_DIR` is doc-only) | | | | doc |
| api | none (keys come from routes) | | | | n/a |

`XDG_CONFIG_HOME` is shared: setting it relocates claude's profile store and muse's config together. The session readers follow the same variables (`GEMINI_CLI_HOME` for gemini sessions, which is also a personal-mode fix; codex sessions and claude sessions follow `CODEX_HOME` / `CLAUDE_CONFIG_DIR`). Muse native billing evidence reads `$XDG_CONFIG_HOME/muse/auth.json`, else `$HOME/.config/muse/auth.json` (1.4.14 missing-credential probe and file trace). The launcher separately reads `MUSE_AUTH_PATH`, else that default config path, for download credentials; it does not forward the override to the native provider. Empty path variables are treated as unset by rhand.

### 5.2 Login and status

| Harness | `rhand login <h>` runs | Status command (doctor's `login:` row) | Auth variables that count as an auth path | Caveat |
|---|---|---|---|---|
| claude | `claude auth login` | `claude auth status --json` (reduced to `loggedIn`, `authMethod`, `apiProvider`) | `CLAUDE_CODE_OAUTH_TOKEN`, `ANTHROPIC_API_KEY` | reports any `CLAUDE_CODE_OAUTH_TOKEN` as logged in, even a rejected one |
| codex | `codex login` (headless: `rhand login codex -- --device-auth`) | `codex login status` | `CODEX_API_KEY` | ignores `CODEX_API_KEY`: a key can authenticate runs while this says "Not logged in". `OPENAI_API_KEY` is not the built-in OpenAI provider's exec auth variable (custom provider `env_key` can select it) (GOTCHAS 2.2) |
| gemini | bare `gemini` (no login subcommand; the interactive picker handles sign-in) | none (`unknown`) | `GEMINI_API_KEY`, `GOOGLE_GENAI_USE_VERTEXAI`, `GOOGLE_GENAI_USE_GCA` | login completion is not checked |
| muse | `muse login` (device code approved in a browser) | none (`unknown`; `muse logout` is a weak probe and is not used) | `META_API_KEY` | |
| cursor | none | none | | `rhand login cursor` exits 2: use its own CLI inside the environment |
| api | none | none | | exits 2: keys come from routes |

A declared harness gets these only from its own `[harnesses.<id>.home]` table ([adapters/generic.md](adapters/generic.md)). The codex preflight (refuse before spawn when there is no login path, about 14 s of 401 retries avoided) is codex-only; claude, gemini and muse fail natively and fast with a typed `auth` failure.

### 5.3 Ancestor behavior (does the cwd's parent directories' config load?)

| Harness | Behavior | Level | What hosted mode does |
|---|---|---|---|
| claude | loads `CLAUDE.md`, `CLAUDE.local.md`, `AGENTS.md`, `.claude/**` and `.agents/**` from **every ancestor** of the cwd, so the passwd home's files come back as project files even with `HOME` and `CLAUDE_CONFIG_DIR` relocated | **verified** (traced; `/context` memory list) | cwd under the passwd home: prepend `--settings '{"claudeMdExcludes":[...]}'`, tag `rhand_ancestor_excludes`; refuse `--settings` / `--setting-sources` in `extra_args` (a second `--settings` replaces the first); tag `isolated` |
| codex | walks from the cwd's git root down, but the root is configurable (`project_root_markers`, profiles, `-C`/`--cd`/`--worktree`) | **verified** for the default root (traced); the configurable case is handled conservatively | cwd under the passwd home with `<home>/AGENTS.md` or `AGENTS.override.md` present: refuse (`host_ancestor_personal`); refuse `-C` / `--cd` / `--worktree` in `extra_args`; tag `isolated` |
| gemini (historical) | unknown | **unverified** | execution is refused; historical metadata only |
| muse | unknown; it also reads other harnesses' personal skills and rules through `HOME`, which a required own `HOME` removes | **unverified** | same, tag `unverified:...`. Run with `MUSE_NO_AUTO_UPDATE=1` in `[env]` if the launcher's self-update must not run (GOTCHAS 2.5) |
| cursor | unknown (never run) | **unverified** | tag `unverified:no locators declared` |
| declared | not declarable: a `home.ancestors` table is rejected at config load | **unverified** | always `unverified:no locators declared` (no `home` table) or `unverified:ancestor instructions not verified for <id>`; never `isolated` |

Host-wide managed policy is outside every locator: `/etc/claude-code`, `/etc/codex`, `/etc/gemini-cli` apply to every run, hosted or not. Hosted `rhand doctor` lists the ones that exist.


## Native agy ACP policy and limits

For an authorized unrestricted environment, preview `rhand describe -m carbon -e low --perms yolo`. agy without a model uses Hydrogen high. Pass `-e` to select another Hydrogen effort. The native adapter
starts `agy acp`; it never invokes print mode or the Gemini CLI. Model and
effort selection happens after session setup via `session/set_model`, with
its acknowledgment and matching configuration required before the prompt.
After `--resume <full native_session_id>` it repeats selection; it never uses
`session/load` or starts a fallback session. Authentication failures must be
resolved in the user's agy login; runs never start an interactive login.

Only yolo is supported. Flash names are retired. `--perms yolo` passes `--dangerously-skip-permissions` to bypass native permission checks.
The measured agy 1.5.7 sandbox was unavailable under host AppArmor policy,
and a permitted write escaped cwd. Plan mode also wrote its own artifact.
Neither flag acceptance nor permission denial proves confinement. The adapter
does not claim to isolate MCP or relocate agy's home. Selected configuration,
active billing and provider-served model are separate facts: the acknowledged
model ID is `model.selected` and remains a Notice; active billing and provider
identity remain unknown. `model.served_unverified` explains that ACP exposes only
selection. `--strict-model` fails at settlement when served identity is absent.

Use `--mailbox` to queue, steer or restart prompts on the same ACP session.
A displaced prompt can return early while tool work continues. The newest
prompt settles the group, and additional steers wait in FIFO order. A restart
waits for native `cancelled` before the next prompt. The correlated ACP prompt
reply supplies native receipt evidence.

Delete old `[harnesses.agy]` and `[harnesses.gemini]` tables. Registry loading
refuses those IDs and every declared harness whose binary basename is `agy`
or `gemini`, naming the source file. Other IDs preserve whole-entry shadowing.
Wrapper scripts that hide those binaries cannot be detected; this is not
universal detection of headless execution. Direct API Gemini routes are outside
this CLI policy. Legacy Gemini CLI facts elsewhere on this page describe
historical readers and earlier captures, not permission to launch that CLI.

Historical agy 1.5.7 Flash Low evidence covered foreground,
streaming, detached, fan-out and MCP completion; exact-ID resume and reselection;
missing-session and strict-model failures; streaming and shell-child
cancellation with no observed owned survivors.

ACP prompt results report `inputTokens` separately from `cachedReadTokens`
and include `thoughtTokens` in `outputTokens`. For example, an Argon Medium capture reports a `totalTokens` of 329,452, the sum of
165,408 input, 162,002 cached-read and 2,042 output tokens. Those 2,042 output
tokens already include 123 thought tokens. Flash Low and Hydrogen Low captures
show the same accounting. rhand preserves these as `input_tokens`,
`cache_read_tokens`, `output_tokens` and `reasoning_tokens` when reported.
The captures report zero for `cachedWriteTokens`, which stays in the raw log.
