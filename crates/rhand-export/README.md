# rhand-export

Pure exporters over `rhand_core::Transcript` (no I/O).

- `to_markdown(&Transcript) -> String` — human transcript. Header (harness, session id, path, cwd, times, source accounting), then per event: user/assistant text, thinking in `<details>`, tool calls (name + compact JSON input; string inputs shown verbatim) with the matching result rendered directly beneath (matched by `call_id`, even when results arrive out of order; results over 2000 chars are truncated with a note), errors/retries/notices as blockquotes, consecutive `TextDelta`s coalesced, usage summarized at the end (latest cumulative snapshot; delta sum shown separately). Every block carries `<sub>L<n></sub>`, the native line (`Event.src`).
- `to_uas_jsonl(&Transcript) -> String` — GitHub Unified Agent Session Specification canonical events.

Suggested CLI: `rhand sessions show <id|path> [-H h] --format md|uas|json` (`json` = the existing `Transcript` JSON).

## UAS export

Source: <https://github.github.io/gh-aw/specs/unified-agent-session-specification/> (spec v2.3.0, Draft, read 2026-10-21; only ~200k of 260k characters were read, so the last sections, including `agent.execution`, are not consulted).

**Shape.** The output is the *canonical event* form (what the spec calls the parser trace / `agent-session.jsonl`): one unindented JSON object per line, `type` first, `data` object, optional `timestamp` (the native ISO string, passed through untouched), trailing LF. It is deliberately **not** the collector's unified file (`usage/aw_session.jsonl`): that form needs a `session.format` header and `provenance` {component, phase, path, index}, which are collector-owned and not ours to invent. No `id`/`parentId` are emitted (rhand has none; none are fabricated).

**Extension mechanism.** The spec retains unknown dot-namespaced `type`s with their `data`, and preserves unknown top-level fields. rhand uses both: `rhand.*` event types for unmapped events, and a top-level `"rhand": {"seq": N, "src": N}` on every record (rhand sequence number + native line in the source file). `src` is 1-based, in the native session file, not the spec's normalized-array `provenance.index`.

### Mapping

| rhand `EventKind` | UAS `type` | `data` |
|---|---|---|
| `SessionStarted` | `session.init` | `sourceEngine` (= harness id), `sessionId`, `model?`, `cwd?`. If the transcript has no `SessionStarted`, one is synthesized from `SessionRef` (no timestamp, `rhand.synthesized_from`). |
| `UserMessage` | `user.message` | `content` |
| `AssistantText` | `assistant.message` | `content` |
| `Thinking` | `assistant.reasoning` | `content` |
| `ToolCall` | `tool.execution_start` | `toolCallId?`, `toolName`, `input` (any JSON, verbatim) |
| `ToolResult` | `tool.execution_complete` | `toolCallId?`, `toolName?` (looked up from the call), `output`; `success:false` only when `is_error` |
| `Error` | `session.error` | `message`, `class`, `retryable`, `source`, `resetAt?`, `nativeCode?` |
| `Notice` | `session.info` | `message` |
| `Usage` | `rhand.usage` (+ latest cumulative into `session.result`) | `delta`, `usage` {`input_tokens`, `output_tokens`, `reasoning_output_tokens`, `cache_creation_input_tokens`, `cache_read_input_tokens`}, `costUsd?`, `costSource?` |
| `TurnCompleted` | `rhand.turn_completed` (count -> `session.result.numTurns`) | `{}` |
| `RunFinished` | `rhand.run_finished` + `session.result.status` | `status` |
| (derived, end) | `session.result` | `numTurns?` (count of `TurnCompleted`), `usage?` + `totalCostUsd?` (latest **non-delta** snapshot), `status?`/`sourceType?` (only if `RunFinished` present). Emitted only if any of those exist. |
| `TextDelta` | `rhand.text_delta` | `content` (spec has no streaming fragment type) |
| `Retry` | `rhand.retry` | `attempt?`, `reason`, `delayMs?` |
| `Unknown` | `rhand.unknown` | `nativeType` |
| `RunStarted` | `rhand.run_started` | `harness`, `pid?` |
| `ReadStats` | `rhand.read_stats` (last record) | `harness`, `sessionId`, `path`, `lines`, `parsed`, `unknown`, `malformed` |

Spec rules honored: unavailable fields omitted, never fabricated (top-level `null`s dropped); `false`/`0`/`""` preserved; token keys are the spec's canonical snake_case; usage snapshots are never summed (latest wins); `numTurns` only from a source turn signal; timestamps never invented (`session.result` borrows only `RunFinished`'s own ts).

### Losses and judgment calls

1. **`success:true` is never emitted.** rhand can prove a tool failed (`is_error`), not that it succeeded; the spec says `success` only when the source establishes it. Consumers must treat absent `success` as "no error reported".
2. **Delta usage is not rolled into `session.result`.** Claude session reads produce per-message deltas only, so for Claude transcripts `session.result` carries no usage; the deltas survive in `rhand.usage`. Summing was rejected: streaming repeats of one message id could double count.
3. **`input_tokens_include_cache` not emitted**: rhand does not know the harness's convention.
4. **Field names for `session.error`, `session.info`, `session.result.status`/`sourceType` are best-effort.** The spec text read names these events/fields, but not their exact payload schema (`session.error` and `session.info` details were not found in the portion read). `status` values `success`/`error` are inferred from the spec's "status error" wording; the exact rhand status stays in `sourceType`. Verify against the spec's schema before relying on them.
5. **`tool.execution_start` extras** (`command`, `mcpServerName`) and `durationMs` are not derivable from rhand events; omitted.
6. **Top-level-null stripping** also drops a tool `input` that is literally JSON `null` (edge; noted, not fixed).
7. **No `id`/`parentId`, no `session.format`/`provenance`**: see Shape. `Event.seq` and `src` live in the `rhand` extension.
8. `Unknown`/`TextDelta`/`Retry`/`Usage`/`TurnCompleted`/`Run*` are retained only as `rhand.*` extensions, which spec-aware renderers may hide (they must not drop them).
