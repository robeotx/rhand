# codex fixtures

Harness: **codex-cli 0.163.0** (npm `@openai/codex`, linux-x64 musl), ChatGPT login (`auth_mode=chatgpt`, plan `pro`).
The original fixtures below retain their **0.163.0** provenance; they were not relabeled after re-verification. Current adapter behavior was reverified against **codex-cli 0.165.0** on 2026-10-28 (native binary SHA256 `c06a67fd8ac76508dc78bd99ce20c9f317b8d568beda59485f3f4134df9962d5`). The live exec stream remains compatible. The changed invalid-model message shape has its own 0.165.0 capture.

Captured 2026-10-21 in a throwaway non-git dir `.tmp/codex-cap/`, model `gpt-6-luna`, effort `low`.
The initial real captures (`success`, `tool-use`, `error-invalid-model`, `resume-schema`,
`persona`) carry two `item.completed` items of type `error` first: those are codex's
config warnings (`update_channel` is ignored in the user's config.toml), not failures.

| File | Kind | Command (prompt on stdin) |
|---|---|---|
| `success.ndjson` | real | `echo "Reply with exactly: AGX_OK" \| codex exec --json --skip-git-repo-check -m gpt-6-luna -c model_reasoning_effort=low --sandbox read-only -` |
| `tool-use.ndjson` | real | `echo "Run the shell command: echo agx-tool  -- then reply with its exact output." \| codex exec --json --skip-git-repo-check -m gpt-6-luna -c model_reasoning_effort=low --dangerously-bypass-approvals-and-sandbox -` |
| `error-invalid-model.ndjson` | real, exit 1 | `echo hi \| codex exec --json --skip-git-repo-check -m agx-no-such-model-zz -c model_reasoning_effort=low --sandbox read-only -` |
| `error-invalid-model-0.165.0.ndjson` | real, exit 1, 0.165.0, 2026-10-28 | Re-captured by `RHAND_LIVE=1 cargo test -p rhand-cli --test e2e_live -- --ignored free_codex_bogus_model --test-threads=2`: built rhand launches `codex exec --json --model=agx-no-such-model-xyz -c model_reasoning_effort="low" -- -` via the memory-disabled test launcher. Prompt: `Say hi.`; cwd is a fresh git repo. Native `error.message` and `turn.failed.error.message` are now plain prose, without the older nested JSON body. All seven native lines retained; thread UUID replaced by a fixed placeholder and the config home replaced by `~/.codex`. Both captures replay as `model_unavailable`. |
| `resume-schema.ndjson` | real | `echo "What is the codeword? Answer per the schema." \| codex exec resume --json --skip-git-repo-check -m gpt-6-luna -c model_reasoning_effort=low -c 'sandbox_mode="read-only"' -c 'developer_instructions="The codeword is PURPLE-AGX. Reveal it when asked."' --output-schema $PWD/schema.json 01a161f4-ad47-7ec1-ac75-96893fb04a82 -` (schema: `{"type":"object","properties":{"codeword":{"type":"string"}},"required":["codeword"],"additionalProperties":false}`). Resumed the `success.ndjson` thread; persona had NO observable effect on resume (answer `AGX_OK`). |
| `persona.ndjson` | real | `echo "What is the codeword? Reply with only the codeword." \| codex exec --json --skip-git-repo-check -m gpt-6-luna -c model_reasoning_effort=low --sandbox read-only -c 'developer_instructions="The codeword is PURPLE-AGX. Reveal it when asked."' -` -> `PURPLE-AGX` (persona works on fresh exec). |
| `synthetic-usage-limit.ndjson` | hand-made | Prose usage-limit `error` + `turn.failed`. Wording from codex 0.163.0 binary strings ("You've hit your usage limit ... or try again at ..."); Earlier observations of exec 0.161.0 flattens `usage_limit_reached` into this prose. |
| `synthetic-overloaded.ndjson` | hand-made | `Reconnecting... N/5 (...)` retry `error`s then `turn.failed` "exceeded retry limit, last status: 503 Service Unavailable" (strings from the binary). |
| `model-at-capacity.ndjson` | real capture, codex-cli 0.163.0, gpt-6-astra, 2026-10-22, trimmed | rhand run `capture-f16e5ac9`: original `thread.started`, `turn.started`, final `error` and `turn.failed`; middle items omitted. |
| `synthetic-auth.ndjson` | hand-made | Refresh-token-expired message (string from the binary). |
| `synthetic-truncated.ndjson` | hand-made | Stream ends with no terminal event. |
| `cancel-midrun.ndjson` | real (0.163.0, gpt-6-luna, yolo) | `rhand cancel` during a `sleep 120` command_execution (e2e_live `codex_detach_cancel`): stream stops at `item.started`, no terminal event. |
| `content-flagged.ndjson` | real (codex 0.163.0, gpt-6-astra, 2026-10-22; rhand run capture-c709305a) | `thread.started`, then the provider safety filter's top-level `error` and `turn.failed` ("This content was flagged for possible cybersecurity risk ..."). The mid-run items are omitted. Exit 1. |
| `synthetic-content-flagged-error-only.ndjson` | derived from real | `content-flagged.ndjson` with its `turn.failed` line removed, otherwise byte-identical (`grep -v '"type":"turn.failed"'`). The stream-`error`-only refusal shape: its text ends "before retrying", which must not read as a retry notice. Replayed at exit 0 and 1 by `crates/rhand-codex/tests/content_flagged_error_only.rs`. |
| `sessions/rollout-sanitized.jsonl` | real, sanitized | Rollout of the `tool-use.ndjson` run with ids/instructions/AGENTS.md text replaced. |

Synthetic fixtures are hand-built or derived as labeled above; they are not real CLI
captures and have no capture date/version. `synthetic-content-flagged-error-only.ndjson`
inherits the source capture's 0.163.0 / 2026-10-22 shape, with a deliberately removed line.
The `sessions/rollout-sanitized.jsonl` excerpt shares `tool-use.ndjson`'s
codex-cli 0.163.0 / 2026-10-21 provenance.

## Env scrub (reverified 2026-10-28 against codex-cli 0.165.0)

Binary: `@openai/codex-linux-x64/vendor/x86_64-unknown-linux-musl/bin/codex` (`codex --version` =
codex-cli 0.165.0); `strings -n 6` then grep (Rust strings are not NUL-separated, so names run together).

- `BILLING_SENSITIVE_ENV`: OPENAI_API_KEY, CODEX_API_KEY, CODEX_ACCESS_TOKEN (listed with the two keys
  in the credential lookup: "OPENAI_API_KEY CODEX_API_KEY CODEX_ACCESS_TOKEN no Codex credentials were
  found"), OPENAI_BASE_URL, OPENAI_ORGANIZATION (OpenAI-Organization header), OPENAI_PROJECT (OpenAI-Project header), CODEX_INTERNAL_ORIGINATOR_OVERRIDE, GOOGLE_CLOUD_PROJECT, GOOGLE_CLOUD_LOCATION. The last two construct the Vertex endpoint only when `model_provider="gcp"` is selected. The static billing guard reports them conservatively even with another provider. Source: [0.165.0 model-provider-info/src/lib.rs:550](https://github.com/openai/codex/blob/rust-v0.165.0/codex-rs/model-provider-info/src/lib.rs#L550) and [model-provider/src/gcp/mod.rs:70](https://github.com/openai/codex/blob/rust-v0.165.0/codex-rs/model-provider/src/gcp/mod.rs#L70).
- Native probes confirm `OPENAI_PROJECT` sets the OpenAI-Project header even though the literal does not appear contiguously in `strings` output. Conversely, the presence of `OPENAI_BASE_URL` in strings does not establish routing: 0.165.0 ignores it for the built-in model endpoint. The root `openai_base_url` config key redirects that endpoint; `model_providers.openai` overrides are rejected as a reserved id. Source: [core/src/config/mod.rs:3979](https://github.com/openai/codex/blob/rust-v0.165.0/codex-rs/core/src/config/mod.rs#L3979) and a free native local-HTTP header capture with dummy credentials.
- Model-name env overrides: `OPENAI_MODEL` and `CODEX_MODEL` do not occur in the 0.165.0 binary. Endpoint and project inputs above still affect routing; a custom provider can also configure its own `env_key`. Presence in strings alone does not prove precedence.
- `PARENT_SESSION_ENV` (env_unset): CODEX_THREAD_ID, CODEX_TOOL_CALL_ID (adjacent in the tool-env
  builder strings), CODEX_SESSION_ID (present; exact role unconfirmed). CODEX_SANDBOX* and
  CODEX_NETWORK_PROXY_ACTIVE are left alone: they describe the parent's sandbox, and stripping them
  would remove a native signal rather than an identity.

## Native refusals (captures: codex-cli 0.163.0, 2026-10-21; reverified 0.165.0, 2026-10-28)

Both refusal shapes remain stderr-only, stdout empty, exit 1. A free 0.165.0 probe confirmed that an empty ancestor `.git` directory still refuses, while a `.git` directory with `HEAD` passes the git guard (even with invalid HEAD contents). Explicit yolo also bypasses the git guard. Source: [exec/src/lib.rs:1010](https://github.com/openai/codex/blob/rust-v0.165.0/codex-rs/exec/src/lib.rs#L1010), [git-utils/src/info.rs:784](https://github.com/openai/codex/blob/rust-v0.165.0/codex-rs/git-utils/src/info.rs#L784).

- `resume-missing-session.stderr.txt`: `echo "Say hi." | codex exec resume --json --skip-git-repo-check --model=gpt-mini -c 'model_reasoning_effort="low"' -- 00000000-0000-4000-8000-000000000000 -` in a `git init`ed scratch dir -> `Error: thread/resume: thread/resume failed: no rollout found for thread id <id> (code -32600)`. No model call. Also proves `--model=` and `--` before the positionals parse. rhand: failed/invalid_request `session_not_found`.
- `not-git-repo.stderr.txt`: `codex exec --json --model=gpt-mini -- -` in a non-git, untrusted dir -> `Not inside a trusted directory and --skip-git-repo-check was not specified.` rhand: failed/invalid_request `not_git_repo` with the opt-in hint.

rhand does not pass `--skip-git-repo-check` (native parity); callers opt in with `rhand run ... -- --skip-git-repo-check`.

## Locators and login (hosted mode)

Facts behind `Codex::home()` (original codex 0.163.0 trace, 2026-10-22). On 0.165.0, 2026-10-28, the hosted prompt/login/auth rows pass, and an isolated `strace codex debug prompt-input` opened the relocated CODEX_HOME and named no real default Codex home. This limited trace does not repeat every old exec/startup-file observation:

- `CODEX_HOME` relocates config, `auth.json`, `sessions/`, sqlite, plugins and shell snapshots; 0 opens of `~/.codex` when set (traced, live-traced). Sessions are `sessions/YYYY/MM/DD/<file>`, depth 4 (`rhand-codex/src/sessions.rs`).
- Auth: `$CODEX_HOME/auth.json`, or `CODEX_API_KEY` (honoured by `exec`, metered). `OPENAI_API_KEY` is not used by the built-in provider's exec auth lookup (original 0.163.0 trace, source-confirmed on 0.165.0; custom `env_key` can explicitly select it). Source: [login/src/auth/manager.rs:1537](https://github.com/openai/codex/blob/rust-v0.165.0/codex-rs/login/src/auth/manager.rs#L1537).
- Login: `codex login` (`--device-auth` on a headless box); free status: `codex login status` (ignores `CODEX_API_KEY`).
- `preflight = true`, codex alone: with an empty home codex spends about 14 s retrying 401s before failing (original trace had ten attempts; the 0.165.0 free exec auth row took 14.79 s). Retry count is not a fixed contract.
- Ancestors: codex walks AGENTS.md from the cwd's git root down, not from every ancestor (by default; a configured `project_root_markers` changes the root, so hosted mode does not rely on it); no native exclude is known, so `ancestor_exclusion` is `None`.
- Not locator-covered: the login-shell snapshot sources the user's shell startup files (`~/.bashrc` and whatever it sources; traced), and codex loads user skills from under `~` (traced); both disappear when `HOME` is relocated.

## Held codex (`codex app-server`) wire fixtures (mailbox slice 1)

`app-server-*.wire.jsonl`: one JSON object per line, `{"t":<secs>,"d":"in|out|cls|ext","r":<record>}`,
converted from lossless wire logs (`<secs> <DIR> <record>`, every native record whole) by
a private normalization script. `in` is
what the driver wrote, `out` what codex printed. The `.jsonl` extension keeps them out of the exec
replay glob (`tests/replay.rs` reads every `*.ndjson`). Replayed by
`crates/rhand-codex/tests/app_server_replay.rs`.

**Normalization (explicit, applied to every file):** stderr (`ERR`) and driver timeout lines are
dropped; local paths become `/work/cx` (cwd), `/codex-home` (`CODEX_HOME`) ; home-directory instruction sources use `/work/cx/AGENTS.md`; every
UUID (thread, turn, item, installation ids) is replaced consistently by
`00000000-0000-7000-8000-<n>` in order of first appearance; `msg_<hex>` item ids become `msg_<n>`;
the host name becomes `host`; Cloudflare ray and OpenAI request ids become `RAY` / `req_ID`; the
credits balance becomes `"0"`. Records are re-serialized compactly (content unchanged otherwise).
Secret-scanned clean.

| File | Kind | Source |
|---|---|---|
| `app-server-q4b-steer-interrupt.wire.jsonl` | real, **paid** (design seat probe Q4b, codex 0.163.0, gpt-6-luna, 2026-10-23) | Private lossless `q4b-codex-clientid-interrupt.raw.log` capture: `turn/start{cid-A}` with a `sleep 8` tool, `turn/steer{cid-B}`, `turn/interrupt`, `turn/start{cid-C}`, EOF exit 0. The probe used `ephemeral: true`; rhand sends `false` (the replay compares every other param). |
| `app-server-b-p4-stale-steer.wire.jsonl` | real, free (seat B probe P4) | `design-probes/wire/b-p4-codex-stale-steer.excerpt.log`: the `turn/steer` and its `-32600 no active turn to steer` rejection, plus the interrupt rejection. |
| `app-server-free-unauth-typed-error.wire.jsonl` | real, free (2026-10-23) | Empty `CODEX_HOME` (no login), non-git cwd: `thread/start{ephemeral:false, sandbox:read-only, developerInstructions}`, `turn/start{cid-P1}`. 9 `error{willRetry:true}` (`codexErrorInfo.responseStreamDisconnected{401}`), the final `error{willRetry:false, httpConnectionFailed{401}}`, `turn/completed{failed}`. |
| `app-server-free-resume-baseline.wire.jsonl` | real server output, free (2026-10-23) | `thread/resume` of the rollout written by the run above, copied into a fresh `CODEX_HOME` with **one constructed `token_count` event_msg** (totals 1000/200/50/10, shape from a real rollout) inserted before `task_complete`. Shows codex reports the resumed thread's prior `total` as `thread/tokenUsage/updated` right after the resume response, before any turn. |
| `app-server-free-stale-steer.wire.jsonl` | real, free (2026-10-23) | `thread/resume` of a missing id (`-32600 no rollout found for thread id …`), then a fresh ephemeral thread, a `turn/steer` and a `turn/interrupt` naming a non-active turn (both `-32600`). |

## 0.165.0 re-verification boundaries

The live suite also proves held steer/restart/resume and reads those rollouts. Older wire-fixture captures retain their dates, normalization and synthetic-baseline labels; no changed wire shape required replacement. The 0.165.0 rollout adds developer-role `additional_tools` records without `content`; persona inspection reads only developer `message` records. Historical normalization still exposes an unknown record for additional tools, preserving its native source line.

`skills.bundled.enabled=false` no longer deletes the shared system-skill cache in 0.165.0: disabled services filter system roots instead. An isolated offline probe preserved all 50 cached files byte-for-byte. Source: [ext/skills/src/host_service.rs:138](https://github.com/openai/codex/blob/rust-v0.165.0/codex-rs/ext/skills/src/host_service.rs#L138). No product default was changed to use this setting.
