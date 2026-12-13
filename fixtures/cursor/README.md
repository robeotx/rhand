# fixtures/cursor

Scrubbed for publication; shapes unchanged.

Cursor CLI (`agent` / `cursor-agent`) stream-json shapes. **Nothing here is a live capture**: the
binary is not installed on this machine, so every file is `synthetic-` and built strictly from
the official docs (fetched 2026-10-21; docs changelog top entry v2026.10.08, installer pins
2026.10.19-6bbf2c4):

- Output format: https://cursor.com/docs/cli/reference/output-format.md
- Parameters: https://cursor.com/docs/cli/reference/parameters.md
- Headless: https://cursor.com/docs/cli/headless.md
- Authentication: https://cursor.com/docs/cli/reference/authentication.md

| File | Built from |
|---|---|
| `synthetic-doc-example.ndjson` | The "Example sequence" on the output-format page, copied byte-for-byte (10 lines: init, user, assistant, read tool started/completed, assistant, write tool started/completed, assistant, result). |
| `synthetic-function-tool.ndjson` | "Other tools: May use `tool_call.function` structure with `{ "name": "tool_name", "arguments": "..." }`". Tool name and arguments are invented; the envelope is documented. |
| `synthetic-partial-stream.ndjson` | The `--stream-partial-output` table: delta (`timestamp_ms` only), pre-tool flush (both), end-of-turn flush (neither). Texts invented. Replay with `--stream-partial-output` in `extra_args`. |
| `synthetic-no-result.ndjson` | Docs: "On failure ... the stream may end early without a terminal event". First 5 lines of the doc example. |
| `synthetic-result-error.ndjson` | **Guess.** Docs only document the success `result`; an `is_error: true` result is not shown anywhere. Used to prove the parser never reports success from a non-success result. |

All Cursor suites are **awaiting a real capture; not evidence about the real CLI**.
Capture CLI version: unknown; capture date: unknown (no real capture exists).
The fetch date, docs changelog and installer pin above describe documentation sources,
not a CLI observed producing these files. All rows are synthetic/doc-derived except
`synthetic-result-error.ndjson`, whose error shape is a hand-built guess as labeled.

Real captures replace these when the binary is available (`RHAND_LIVE=1`, cheapest model, tiny prompt).
