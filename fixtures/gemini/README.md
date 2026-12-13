# fixtures/gemini

Scrubbed for publication; shapes unchanged.

Harness: **Gemini CLI 0.42.0** (`gemini --version`), Node 24.14.1, captured 2026-10-22 (UTC) on Linux.

## Why most stream fixtures are synthetic

This machine's gemini login is `oauth-personal` (free tier, "Gemini Code Assist for
individuals"), and Google now refuses it in 0.42.0 with `IneligibleTierError: This client
is no longer supported ... migrate to the Antigravity suite`. No API key is set. So **no
live success, tool-use, or model-error stream could be captured**: every authenticated run
dies before the first stdout byte. The success/error streams below are hand-made from the
stream-json emitter in the installed 0.42.0 bundle
(`@google/gemini-cli/bundle/gemini-QSTQ2DBG.js`: `runNonInteractive`, `handleError`;
`chunk-7VVHSNDQ.js`: `StreamJsonFormatter`, `JsonStreamEventType`). Field names and
nesting follow that source exactly; values (ids, tokens, error texts) are invented.

## Real captures (2 runs of the harness, both free: they fail before any model call)

| File | Command (cwd `/tmp/rhand-fixture/gemini`) | Exit |
|---|---|---|
| `real-auth-ineligible-tier.ndjson` (empty) + `.stderr.txt` | `echo "Reply with exactly: AGX_OK" \| gemini -p "" -o stream-json -m gemini-2.5-flash-lite` | 1 |
| `real-invalid-approval-mode.ndjson` (empty) + `.stderr.txt` (first 3 lines) | `echo hi \| gemini -p "" -o stream-json --approval-mode bogus` | 1 |

A third run (`--approval-mode plan`) gave the same auth failure, proving `plan` is accepted
by the argv parser. The stderr node prefix is replaced by `<node-prefix>`.

## Synthetic (hand-made from 0.42.0 source)

Success and tool-use suites are **awaiting a real capture; not evidence about the real CLI**.
These files exercise documented/source-derived shapes, not observed successful CLI behavior.

- `synthetic-success.ndjson`: init, user message, two assistant deltas, `result` success with `stats.models`.
- `synthetic-tool-use.ndjson`: deltas, `tool_use` (run_shell_command), `tool_result`, more deltas, two models in stats.
- `synthetic-usage-limit.ndjson`: `result` error `TerminalQuotaError` (per-day quota text, from zag's captured 429 body).
- `synthetic-rate-limit.ndjson`: nonterminal `error` severity=error with 429 `retryDelay`, then `result` error `RetryableQuotaError`.
- `synthetic-overloaded.ndjson`, `synthetic-model-not-found.ndjson`: `result` error records.
- `synthetic-no-result.ndjson`: stream ends without `result` (plus an unknown record type and a non-JSON line).

## Sessions (`sessions/tmp/` mirrors `~/.gemini/tmp/`)

- `demo/chats/session-2026-03-28T00-04-306a6dc8.json`: **real** legacy whole-file session
  (CLI version: unknown; capture date: unknown; the filename timestamp is not verified
  capture metadata). Content is a harmless model-id question. `.project_root` sanitized to `/work/demo`.
- `other/chats/session-2026-10-22T04-54-8c949800.jsonl`: **real** 0.42.0 header-only session
  written by the failed `plan` capture on 2026-10-22 (UTC). `.project_root` = `/work/other`.
- `demo/chats/session-2026-10-22T05-10-5a1e0008.jsonl`: **synthetic** 0.42.0 JSONL (name must
  match `session-*` to be listed). Built from `ChatRecordingService` source: header, a message
  re-appended with tokens (last write wins), `$set`, `$rewindTo`, an unknown message type, an
  unknown record, one malformed line.

The two `.project_root` files are hand-built/sanitized path metadata for the fixture
stores, not CLI stream captures. Synthetic files have no capture CLI version/date;
0.42.0 above identifies the source used to construct their shapes.

## Env scrub (verified 2026-10-21 against gemini-cli 0.42.0)

Method: `grep -oE 'env(\.|\[")[A-Z][A-Z0-9_]+'` over `@google/gemini-cli/bundle/*.js` (names actually
read via `process.env`). `BILLING_SENSITIVE_ENV`: GEMINI_API_KEY, GOOGLE_API_KEY,
GOOGLE_GENAI_USE_{VERTEXAI,GCA}, GOOGLE_CLOUD_{PROJECT,PROJECT_ID,LOCATION,ACCESS_TOKEN},
GOOGLE_APPLICATION_CREDENTIALS, GOOGLE_{GEMINI,VERTEX}_BASE_URL, GEMINI_DEFAULT_AUTH_TYPE,
GEMINI_CLI_CUSTOM_HEADERS, GEMINI_CLI_USE_COMPUTE_ADC, plus model routing GEMINI_MODEL (reported,
not stripped). No parent-session marker is exported to tools (no `GEMINI_CLI=1` assignment found), so
`env_unset` is empty. GEMINI_CLI_IDE_* (IDE companion wiring) is left alone.

## Locators and login (hosted mode)

Facts behind `Gemini::home()` and `GeminiSessions::default_root()` (gemini 0.42.0; verified 2026-10-22 with strace and the CLI's own help and status commands, plus source reading):

- `GEMINI_CLI_HOME` replaces the home dir, so state lives in `$GEMINI_CLI_HOME/.gemini/{settings.json,tmp,...}`, with the extra `.gemini` level (traced, source plus live trace). Sessions: `$GEMINI_CLI_HOME/.gemini/tmp/<project>/chats/`; the reader falls back to `HOME/.gemini/tmp`.
- Credentials: `oauth_creds.json`, `gemini-credentials.json`, `google_accounts.json` under that dir (names seen in a real `~/.gemini`, traced). Env auth: `GEMINI_API_KEY`, `GOOGLE_GENAI_USE_VERTEXAI`, `GOOGLE_GENAI_USE_GCA`.
- No login subcommand and no free status probe (traced): `login_args = Some([])` runs the bare CLI, whose picker handles auth; `status_args` is empty. No preflight: missing auth is typed (exit 41, traced).
- Ancestor instruction behavior is unverified (traced): `ancestors = None`, so hosted runs are labelled `unverified`.
