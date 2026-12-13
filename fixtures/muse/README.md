# muse fixtures

Scrubbed for publication; shapes unchanged.

Original capture harness: **Muse Code 1.4.11 (1.4.11-R6667.1)**; current capture: **1.4.14-R7309.1**, linux, `muse` launcher script at `~/.local/bin/muse`.
Captured 2026-10-21 in a scratch workspace. The dev account's Meta login (`auth.json` mechanism=oauth,
`subs_active=true`) had **no model access** at capture time (every `--model` tried, incl. `muse-spark-1.2`,
`muse-spark-1.3`, `muse-wonder-1.0`, returned "does not exist or you lack access"; model-catalog `rows: []`),
so the original captures contained no successful `meta`-provider stream. On 2026-10-28, Muse 1.4.14-R7309.1 successfully ran `muse-spark-1.3` at minimal effort; the new real capture below records text, model id, token counters and exec allowance.

| File | Kind | How |
|---|---|---|
| `echo-success.ndjson` | **real** | `muse exec --json --provider echo --no-session-log "say hi"` (exit 0). Offline, free. NOTE: its reminder child tasks fail (`provider does not support base instructions`) while the run still ends `run.terminal.completed`. |
| `meta-success-1.4.14.ndjson` | **real**, exit 0 | 2026-10-28, Muse 1.4.14-R7309.1: `muse exec --json --model muse-spark-1.3 --reasoning-effort minimal --disable-write --disable-shell --disable-reminders --no-foreign-personal-context --max-model-steps 1 --no-session-log --prompt-file FILE`, prompt `Reply with exactly OK.`. Captured through installed rhand; native UUIDs (including embedded idempotency keys), response id, workspace path, branch and commit scrubbed consistently; shape and counters unchanged. |
| `real-model-unavailable.ndjson` | **real**, exit 1 | `muse exec --json --effort minimal "Reply with exactly the word: pong"` (default model `muse-wonder-full-1.0` from the user's settings.json). Stderr in `real-model-unavailable.stderr.txt`. |
| `synthetic-success-meta.ndjson` | hand-made | Real envelope/record shapes (from the two real captures) + invented `run.output.delta` fragments and a non-null `run.usage.models[]` entry. Values are invented; delta/usage field names are now confirmed by the 1.4.14 real Meta capture. |
| `synthetic-success-schema.ndjson` | hand-made | Terminal text is JSON, for the `--output-schema` path. |
| `synthetic-usage-limit.ndjson` | hand-made | 429 stream_failed facet + a `run.usage.allowance` using the 1.4.14 real exec capture's snake_case keys (`window`/`weekly` with `used_percent`, `resets_at_ms`, plus `as_of_ms`, `source`, `tier`). Exhaustion values and failure wording are invented; real exhausted-quota wording is unverified. MSP `SubscriptionUsage` uses camelCase and is not the exec shape. |
| `synthetic-overloaded.ndjson` | hand-made | 503 facet + invented wording. |
| `synthetic-auth.ndjson` | hand-made | 401 facet + invented wording. |
| `synthetic-cancelled.ndjson` | hand-made | `run.terminal.cancelled` (vocabulary from `muse schema` `TurnTerminal`: completed/failed/cancelled). |
| `synthetic-truncated.ndjson` | hand-made | Stream ends with no `run.terminal.*`. |
| `synthetic-unknown-record.ndjson` | hand-made | An unseen `tool.execution.started` record (name appears in the binary; shape unknown) to prove unknown records surface as `Unknown`. |

## Doc sources (all fetched 2026-10-21)
- https://dev.meta.ai/docs/muse-code/extending (exec, `--json` = JSONL on stdout, `--session-id`, exit codes, `--disable-approval`, `--yolo`)
- https://dev.meta.ai/docs/muse-code/auth (precedence `META_API_KEY` > stored key > browser session)
- https://dev.meta.ai/docs/muse-code/subscriptions (flat monthly, works only through the Muse Code CLI; extra API keys are PAYG)
- https://dev.meta.ai/docs/muse-code/permissions (`--approval-mode`, `--yolo`, `--disable-approval`, `--disable-sandbox`)
- https://dev.meta.ai/docs/muse-code/configuration (exec flags, `~/.config/muse/settings.json`, `--no-session-log`)
- https://dev.meta.ai/docs/muse-code/changelog (1.4.0 `--output-schema`, final-stderr-line reason; 1.4.3 `--disable-write/--disable-shell`; 1.4.11 `run.usage` line)
- Local: `muse exec --help`, `muse schema generate-json-schema` (MSP wire schema; NOT the exec JSONL schema).

## Env scrub (re-verified 2026-10-28, muse-bin 1.4.14-R7309.1)

`META_API_KEY` is present in the vendor binary; `muse login --help` confirms that it overrides account login. `ANTHROPIC_API_KEY` is also in the binary, without an established role in the `meta` exec path, and is not listed. `MUSE_AUTH_PATH` is the launcher's download-credential override, not a native provider auth override (see below). `MUSE_CUSTOM_HEADERS` supplies provider HTTP headers: a local fake-key request received the supplied `X-Drift` header. A custom Authorization header did not replace the API key's bearer header in that probe. All three are reported as billing/routing-sensitive; the header and launcher variables alone do not prove pay-as-you-go billing.

An empty or whitespace `META_API_KEY` counts as absent in rhand (`api_key_in_child_env`); `billing_of` uses value-aware evidence, never the bare key name. Native handling of a whitespace-only key is not verified.

The earlier "no parent-session vars" statement was wrong for the current binary. A real echo probe with `MUSE_PARENT_SESSION_ID`, `MUSE_PARENT_SESSION_PROJECT`, and `MUSE_PARENT_SESSION_THREAD` produced retained `session.opened.observed.payload.record.spawned_by` metadata containing those values. rhand now unsets those three names. `MUSE_SESSION_ID` and `MUSE_THREAD_ID` also occur in the binary; setting them did not select the echo run's own session identity. Mere string presence does not prove that they are startup identity inputs, so no further scrub is inferred.

## Locators and login (hosted mode)

Facts behind `Muse::home()` and `muse_auth_path()` (re-verified on Muse 1.4.14-R7309.1, 2026-10-28):

- `XDG_CONFIG_HOME` relocates `muse/{settings,auth,trust}.json`; `XDG_DATA_HOME` relocates `muse/{sessions,skills,plugins,session-index.db}` (isolated file trace and real echo sessions). With no XDG root, config and data use `$HOME/.config/muse` and `$HOME/.local/share/muse`. This is not a promise that these variables alone isolate all personal context; use an owned `HOME` for hosted isolation.
- **Launcher and native credentials differ.** The launcher resolves `MUSE_AUTH_PATH`, else `$XDG_CONFIG_HOME/muse/auth.json`, else `$HOME/.config/muse/auth.json` (launcher credential setup and `read_credential`). Empty variables count as unset in the launcher. On 1.4.14 the native provider ignores `MUSE_AUTH_PATH`: an isolated run with a valid account file only at that override still failed with `missing meta credentials` naming the XDG config file. Echo file traces never opened the override. The launcher ends with `exec "$binary" "$@"`; it does not forward the selected credential path. Native billing evidence therefore uses XDG/HOME only, never the launcher override. The explicit launcher AuthFile locator remains relevant to downloads; the Config locator covers native auth.
- Login: `muse login` uses a browser-approved device code (`muse login --help`). End-to-end relocated interactive login is unverified. No reliable dedicated free status probe is declared; `muse usage --json` fetches allowance without a model turn but is not a general login-status contract. The old `muse logout` weak-probe observation was not repeated because it changes credentials. `status_args` stays empty, `auth_env` is `META_API_KEY`. Hosted auth preflight remains disabled because echo needs no auth; the separate retained-session resume preflight is enabled.
- Ancestor behavior remains unverified (`ancestors = None`). A hosted 1.4.14 echo trace opened or attempted no personal Muse/Claude/Codex/agents paths. The launcher still self-updates; `MUSE_NO_AUTO_UPDATE=1` disables its update branch (source: launcher `main`; also `MUSE_CHANNEL`, `MUSE_UPDATE_INTERVAL_SECONDS`, `MUSE_SYNC_UPDATE`).

Current parser checks use both the historical 1.4.11 fixtures and the 1.4.14 real Meta capture. Capability grades remain conservative: a one-turn success does not prove schema support, permission enforcement, cache accounting conventions, stored-key billing or exhausted-quota behavior.

### native session collision (2026-11-08 PT)

`session-busy.stderr.txt` is real 1.4.14-R7309.1 stderr from a duplicate native
`--session-id` attempt while its owned native writer was alive (exit 1).
Owner command: `muse exec --json --provider echo --session-id <owned-UUID> --prompt-file <owned-file>`.
An owned native echo process held the session open through stdout backpressure. The duplicate process rejected before any new writer was admitted. Both calls used isolated HOME/XDG roots; no model call was made.
