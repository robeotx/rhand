# fixtures/claude

Scrubbed for publication; shapes unchanged.

Native `claude -p --output-format stream-json --verbose` streams, replayed by
`crates/rhand-claude/tests/replay.rs`.

## Installed-version recheck (Claude Code 2.1.312, 2026-10-28)

Existing captures keep their original versions and dates below. No fixture was
re-captured: the current success, API-error, missing-session, schema, tool and held
receipt shapes still satisfy the adapter's replay and live contracts.

The real live suite rechecked persona-file delivery (still absent from `--help`),
stdin prompts, resume/history, structured output, subscription evidence,
detach/cancel, held steer/queue/restart, MCP and native session reading. Free native
probes reconfirmed `--verbose` is required for stream-json, `--effort=` parses, and
the five advertised effort levels remain low/medium/high/xhigh/max. An unknown
native effort warns and falls back; rhand continues to reject it before launch.

Binary inspection found all 33 `PROVIDER_ENV`, 9 `MODEL_ROUTING_ENV` and 24
`PARENT_SESSION_ENV` names below; `CLAUDE_AGENT_SDK_CLIENT` and `CLAUDE_JOB_ID` remain
absent. The provider count is 33 (42 reported names including model routing).
Presence in the binary does not establish every variable's effect.

Free `auth status` probes and `strace -f -e trace=openat` of `-p /context`
reconfirmed the config/state relocations, both Anthropic-profile redirects, the
home consent-file probe and personal ancestor instruction reads. `/context`
comparisons reconfirmed exclusions and that the second `--settings` replaces the
first. The hosted live test also verified additive host-file exclusions. A bogus
OAuth token still makes `auth status` report logged in without validating it.

Current qualifications: `rate_limit_event` is absent from sampled auth and
missing-session failures; provider-error streams do not require a
`system/turn_duration` record. Plan mode permits plan-file writes. The binary maps
the literal `haiku` alias to `sonnet` in plan mode, but
`ANTHROPIC_DEFAULT_SONNET_MODEL=claude-haiku-5-5` kept the MCP planning probe on
Haiku. `--include-partial-messages`, real quota/overload/refusal shapes, the
100K-token pricing boundary and PTY-only behavior remain unverified by this
recheck. See `docs/GOTCHAS.md` section 2.1 and `docs/HARNESSES.md` section 2.7.

## Real captures (Claude Code 2.1.308, 2026-10-21, model alias `haiku` -> served `claude-haiku-5-5`)

All run with the prompt on stdin; cwd is published as `/tmp/rhand-fixture/work`
(throwaway), the capturing user's normal user settings (SessionStart hooks fire in -p mode and
show up as `system/hook_*` lines; that is native behavior). Default permission
mode on this machine is `auto` (seen in init when no flag is passed).

| File | Command (after `echo "<prompt>" \|`) | Shows |
|---|---|---|
| `success.ndjson` | `claude -p --output-format stream-json --verbose --model haiku --append-system-prompt "You are terse."` / "Reply with exactly: AGX_OK" | init, split assistant message (thinking + text share message.id), rate_limit_event (allowed), result success; a hook_response line FOLLOWS the result |
| `tool-use.ndjson` | `... --model haiku --dangerously-skip-permissions` / "Run the shell command: echo agx-tool and then report its output." | tool_use (Bash) -> user tool_result -> text; init.permissionMode = bypassPermissions |
| `error-invalid-model.ndjson` | `... --model agx-no-such-model-xyz` | exit 1; init.model ECHOES the bad name; assistant `<synthetic>` row with `error: "model_not_found"`, `is_api_error_message: true`, `api_error_status: 404`; result `subtype: "success"` but `is_error: true`, `terminal_reason: "api_error"`; stderr `[claude-code:unrecognized_model] {...}` |
| `structured-output.ndjson` | `... --model haiku --json-schema '{"type":"object","properties":{"answer":{"type":"string"}},"required":["answer"]}'` | StructuredOutput tool call; `result.structured_output` holds the object; `result.result` is its JSON text |
| `resume.ndjson` | `... --model haiku --effort low --resume d7bbf76f-... --permission-mode plan` | same session_id as success.ndjson; reply recalled ("AGX_OK"); init.permissionMode = plan; `--effort low` accepted on haiku; modelUsage lists TWO models (haiku + sonnet) |
| `persona-file-accept-edits.ndjson` | `... --model haiku --permission-mode acceptEdits --append-system-prompt-file <abs path>` | persona file honored (reply ends `PERSONA_OK`); init.permissionMode = acceptEdits. `--append-system-prompt-file` is NOT listed in `--help` but works |
| `resume-missing-session.ndjson` (+ `.stderr.txt`) | `cd <scratch> && echo "Say hi." \| claude -p --output-format stream-json --verbose --model=haiku --resume=00000000-0000-4000-8000-000000000000` (2026-10-21, parent-session env unset) | exit 1; NO init; one `result` `subtype: error_during_execution`, `is_error: true`, `num_turns: 0`, `session_id` = the bogus id, `errors: ["No conversation found with session ID: <id>"]`; same text on stderr. Also proves `--model=` / `--resume=` forms parse. rhand: failed/invalid_request `session_not_found`, native_session_id dropped |
| `background-task-cancel.ndjson` | rhand e2e_live `claude_detach_cancel` (`-m haiku --perms yolo`, prompt: run `sleep 120`), cancelled mid-run | the capturing user's hook blocks a foreground `sleep`, so CC re-runs it with `run_in_background`: `system/task_started`, `task_notification{status:stopped}`, `task_updated{patch.status:killed}`, `background_tasks_changed`; then `result` success (CC ended the turn); rhand still reports `cancelled` (supervisor override) |

## Cumulative usage regression

`cumulative-usage.ndjson` projects the two real terminal records at
`stdout.native:515` and `:539` of run `capture-46fe75a9`
(Claude Code 2.1.325). It retains `type`, `subtype`, `is_error`, `usage`,
`modelUsage`, and `total_cost_usd` exactly; all answer, prompt and identity
fields are omitted.
The turn output counters are 51,037 and 2,073; the final model total is 53,110,
with cumulative cost 4.7109. A prompt cannot force multiple turns, so replay
establishes this shape; the live row checks the native sums without assuming
a turn count. The held replay adds only local lifecycle correlation. Missing
fields and the extra-model variant are synthetic parser cases. The projection
contains no transcript text, credentials or paths.

## Hand-made (`synthetic-` prefix)

Shapes mirror the real error rows above plus Claude Code transcript notes
(`error` kinds `rate_limit`,
`authentication_failed`, `server_error`, `invalid_request`; usage limit = rate
limit with quota status `rejected`) and t3code's `rate_limit_event` / `system/api_retry`
test frames. None of these were observed live in these captures.

- `synthetic-usage-limit.ndjson` — rate_limit_event `status: rejected` (resetsAt epoch s) + synthetic `error: rate_limit` 429 row.
- `synthetic-overloaded.ndjson` — two `system/api_retry` (529 overloaded) then `error: server_error` 529.
- `synthetic-auth.ndjson` — `error: authentication_failed` 401; init `apiKeySource: ANTHROPIC_API_KEY`.
- `synthetic-no-result.ndjson` — stream truncated before `result` (protocol_error / harness_crash).
- `synthetic-max-turns.ndjson` — `result.subtype: error_max_turns`.
- `synthetic-refusal.ndjson` — hand-made, NOT a live capture: a `result` with `stop_reason: "refusal"` (the documented Anthropic API refusal shape; claude 2.1.308 result lines do carry `stop_reason`, but no live refusal has been captured).
- `synthetic-e2e-success.ndjson` — hand-built success stream for E2E wiring; not a real capture.
- `synthetic-e2e-no-result.ndjson` — hand-built truncated stream for E2E failure wiring; not a real capture.
- `synthetic-e2e-usage-limit.ndjson` — hand-built quota failure for E2E wiring; not a real capture.

## sessions/

Sanitized excerpts of the real session files the captures above wrote under
`~/.claude/projects/-tmp-rhand-fixture-work/`:
`tool-use-session.jsonl` (user/assistant/queue-operation/last-prompt/cost-state lines
kept, giant `api-request*` lines dropped, one attachment body replaced; line 13 is a
hand-added `future-record-type` record that exercises unknown-type accounting) and
`api-error-session.jsonl` (user + `isApiErrorMessage` row; transcript uses camelCase
`isApiErrorMessage` / `apiErrorStatus`, the stream uses snake_case).
Both excerpts share the real captures' Claude Code 2.1.308 / 2026-10-21 provenance.

Additional session fixtures are **hand-built**, not real captures:

- `synthetic-shaped-session.jsonl` — constructed attachment/system/bookkeeping shapes,
  with an unknown record and malformed line to exercise accounting.

Synthetic fixtures have no capture CLI version or date; those fields are not applicable.

Privacy note: hook output, paths, MCP servers, plugins, skills and agents use neutral
placeholders. Recorded model replies, event fields and source line numbers are preserved.

## Env scrub (verified 2026-10-21 against the claude 2.1.308 binary)

Method: `grep -aoE '\b(ANTHROPIC|CLAUDE_CODE|CLAUDE_AGENT_SDK|CLAUDECODE|...)[A-Z0-9_]*\b'` over
`~/.local/share/claude/versions/2.1.308` (883 distinct names). Earlier candidate
names `CLAUDE_AGENT_SDK_CLIENT` and `CLAUDE_JOB_ID` are ABSENT from 2.1.308 and are not used.
Parent identity vars were also observed set in a live CC 2.1.308 Bash tool env (names only).

- `PROVIDER_ENV` (reported as `route.conflicts`): ANTHROPIC_{API_KEY, AUTH_TOKEN, BASE_URL,
  CUSTOM_HEADERS, UNIX_SOCKET, IDENTITY_TOKEN, IDENTITY_TOKEN_FILE}, CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR,
  CLAUDE_CODE_USE_{BEDROCK, VERTEX, FOUNDRY, ANTHROPIC_AWS, ANTHROPIC_GOOGLE_CLOUD, GATEWAY, MANTLE},
  CLAUDE_CODE_GATEWAY_TOKEN[_FILE_DESCRIPTOR], CLAUDE_CODE_HOST_{AUTH_ENV_VAR, CREDS_FILE},
  ANTHROPIC_AWS_{API_KEY, BASE_URL, WORKSPACE_ID}, ANTHROPIC_BEDROCK[_MANTLE]_BASE_URL,
  ANTHROPIC_FOUNDRY_{API_KEY, AUTH_TOKEN, BASE_URL, RESOURCE}, ANTHROPIC_GOOGLE_CLOUD_{BASE_URL, PROJECT},
  ANTHROPIC_VERTEX_{BASE_URL, PROJECT_ID}, CLAUDE_AGENT_SDK_CLIENT_APP (UA changer).
  `CLAUDE_CODE_OAUTH_TOKEN` is deliberately absent (subscription auth, native CC honors it).
- `MODEL_ROUTING_ENV` (reported, NEVER stripped; routes set them): ANTHROPIC_MODEL,
  ANTHROPIC_DEFAULT_MODEL, ANTHROPIC_SMALL_FAST_MODEL, ANTHROPIC_DEFAULT_{OPUS,SONNET,HAIKU,FABLE}_MODEL,
  CLAUDE_CODE_SUBAGENT_MODEL, CLAUDE_CODE_WORKFLOW_SUBAGENT_MODEL.
- `PARENT_SESSION_ENV` (`CommandSpec.env_unset` for every child; route env_set re-injects after
  the unset): CLAUDECODE, CLAUDE_CODE_{ENTRYPOINT, ACTION, EXECPATH}, CLAUDE_PID, CLAUDE_EFFORT,
  CLAUDE_AGENT_SDK_VERSION, CLAUDE_CODE_SESSION_{ID, KIND, NAME, LOG, ATTENDED}, CLAUDE_CODE_CHILD_SESSION,
  CLAUDE_CODE_RESUME_FROM_SESSION, CLAUDE_CODE_{BRIDGE,REMOTE,HOST}_SESSION_ID,
  CLAUDE_CODE_MESSAGING_{SOCKET,TOKEN}, CLAUDE_CODE_AGENT, CLAUDE_CODE_SUBSCRIPTION_TYPE,
  CLAUDE_CODE_RATE_LIMIT_TIER, AI_AGENT, TRACEPARENT.
- Not covered: Some wrappers strip the whole `CLAUDE_CODE_HOST_*` prefix family; `CommandSpec` has no
  prefix unset, so only the named HOST vars above are handled.

## Locators and login (hosted mode)

Facts behind `Claude::home()` and `Claude::ancestor_exclusion()` (claude 2.1.309; verified 2026-10-22 with strace and the CLI's own help and status commands):

- `CLAUDE_CONFIG_DIR` relocates config, settings, hooks, user CLAUDE.md/rules/skills, plugins, sessions, `.credentials.json` and `.claude.json` (traced, live-traced). Auth file: `$CLAUDE_CONFIG_DIR/.credentials.json` on Linux (macOS keychain unverified).
- The Anthropic profile store `~/.config/anthropic` moves with `ANTHROPIC_CONFIG_DIR` or `XDG_CONFIG_HOME` (traced, both live-traced). Whether a populated profile could authenticate claude is unknown.
- `~/.claude/state/unattended-serving-consent.json` is hard-coded to `~/.claude` and not relocatable (traced); it is a probe, not a declared locator.
- Login: `claude auth login`; free status: `claude auth status --json` (any `CLAUDE_CODE_OAUTH_TOKEN` reads as logged in). `auth_env` = `CLAUDE_CODE_OAUTH_TOKEN`, `ANTHROPIC_API_KEY`. No preflight: unauthenticated claude fails typed in about a second (traced).
- Ancestors: claude loads CLAUDE.md, AGENTS.md, `.claude/**` and `.agents/**` from every ancestor of the cwd (traced, strace). `ancestor_exclusion` prepends `--settings '{"claudeMdExcludes":[globs]}'`; it merges additively with host settings and a second `--settings` replaces it (probes with Claude's own `/context` memory list and two model checks). `--setting-sources` effect on flag settings is unverified, so it is listed as conflicting.

## Held wire fixtures (`held-*.wire.ndjson`, mailbox slice 1)

Replayed by `crates/rhand-claude/tests/held_replay.rs` (not by `replay.rs`, which skips `held-*`).
Source: private lossless wire captures
(claude 2.1.309, haiku, 2026-10-23); converted by `held-normalize.py` (re-runnable; it parses every
raw record, so a lossy capture fails loudly). Line shape: `{"src":<raw-log line>,"t":<secs>,"dir":"in|out|cls|ext","rec":{...}}`
(`cls`/`ext` carry `"note"` instead of `rec`). `src` is kept so tests cite the same line numbers as DESIGN §2.3 even though
hook records leave gaps.

| File | Raw capture | Shows |
|---|---|---|
| `held-q1-queue-two-turns` | `q1-claude-uuid-no-tool` | uuid'd prompt U1; U2 written mid-turn becomes turn 2: `queued` l.23, first `result` l.25 (not idle), U2 `started` l.27, echo l.29, second `result` l.31 (idle) |
| `held-q2-steer-mid-tool` | `q2-claude-uuid-mid-turn-steer` | steer U4 during a `sleep 6` tool: `queued` l.23, consumed at the tool-result boundary (echo l.28, `started` l.29), ONE `result` l.35 |
| `held-p1-steer-no-uuid` | `b-p1-claude-steer-no-uuid` | frames WITHOUT `uuid`: 0 lifecycle records, so idle can never be proved (fail-closed test) |
| `held-p2-interrupt` | `b-p2-claude-interrupt` | `control_request{interrupt}` l.33, `control_response` l.34, interrupted `result` (`error_during_execution`, `terminal_reason: aborted_tools`) l.37, next frame l.38, then a background-task wake (init l.51, `result` l.57) after stdin closed. Frames had no `uuid`, so tests add SYNTHETIC lifecycle records (marked in the test) |

**Removed or normalized (all of it):**
- Dropped: every `system/hook_started` and `system/hook_response` record (16 per file; they carry the capturing user's SessionStart hook output).
- `system/init`: `tools`, `slash_commands`, `terminal_slash_commands`, `agents`, `skills`, `plugins`, `capabilities` emptied; `memory_paths` emptied; `messaging_socket_path` replaced; `cwd` and `original_cwd` set to `/tmp/rhand-fixture/work`. Everything else kept (`apiKeySource`, `model`, `permissionMode`, `claude_code_version`).
- Every UUID-shaped string is replaced by `00000000-0000-4000-8000-<n>` (first-seen order), EXCEPT the `uuid` values of recorded IN frames, which rhand chose (the receipt keys).
- `msg_*` and `toolu_*` ids renumbered; `task_id`/`run_id` renumbered; `signature` -> `SIG`; `timestamp` -> a fixed value; `output_file` set to a placeholder; home-directory paths -> `/tmp/rhand-fixture/work`; native temporary paths -> `/tmp/claude-uid/work`.
- Not changed: usage numbers, costs, rate-limit info, result text, record order, `isReplay`, `command_lifecycle` states.
- The recorded IN user frames carry only `type`, `uuid`, `message` (the two SDK fields `session_id:""` and `parent_tool_use_id:null` of DESIGN §3.4 were NOT in the captures; tests compare writes on the captured fields only, and the live rows L1..L3 are the first run of the full §3.4 shape).

### native session collision (2026-11-08 PT)

`session-busy.stderr.txt` is real 2.1.319 stderr from a duplicate native
`--session-id` attempt while its owned native writer was alive (exit 1).
Owner command: `claude -p --input-format stream-json --output-format stream-json --session-id <owned-UUID> --model=haiku --effort=low`.
The owner had completed one tiny turn and remained alive with stdin open. Requested haiku was natively routed to claude-sonnet-5-5. This capture proves duplicate `--session-id` rejection, not a native `--resume` lock.

## context exhaustion (real capture, 2026-11-13 PT)

`context-exhausted.ndjson` projects native records from an observed run (`rhand logs <id> --native`). It retains the
last parent assistant usage (2 input + 528 cache creation + 957427 cache read =
957957 tokens), the synthetic `invalid_request` / `Prompt is too long` row,
and the terminal `result` with `subtype: success` but `is_error: true` and the
same error text. The result reports a 1000000-token context window.

Session and message IDs are replaced; conversation, tools, hooks, paths and
provider details are omitted. Usage, native error text, status flags and model
context-window metadata are retained. The init record is reduced to routing
metadata. This is a minimized real replay, not a manufactured provider failure.
