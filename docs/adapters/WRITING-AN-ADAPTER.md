# Writing an adapter

An adapter is pure translation. The supervisor (`rhand-runtime`) owns processes, env, timeouts,
cancel and persistence; adapters never spawn anything. That is what makes them replayable from
recorded fixtures. Source of truth: `crates/rhand-core/src/adapter.rs`. Worked reference:
`crates/rhand-claude/src/` (`lib.rs` = `Harness`, `parse.rs` = `StreamParser`, `sessions.rs` = `SessionReader`).

## 1. Minimal one-shot adapter

Register the crate as a workspace dependency, add it to
`crates/rhand-cli/Cargo.toml`, and register its harness in `build_registry` in
`crates/rhand-cli/src/context.rs`. Review reserved agy and Gemini names and
route validation in `rhand-config`. Declare only capabilities you can demonstrate.

| Transport | When to use it | Evidence |
|---|---|---|
| One-shot | Parse a terminal stream from a child | `rhand-runtime/tests/adapter_evidence.rs` and each adapter's failure fixtures |
| Duplex | Correlate protocol requests and responses | `rhand-agy/tests/acp.rs`, `rhand-cli/tests/e2e_agy.rs` |
| Held input | Accept messages while a run is active | `rhand-cli/tests/e2e_mailbox.rs`, including missing receipts |

Paths in this table start at `crates/`. Inspect `rhand-core/src/adapter.rs` for
preflight, home, credential declarations, transport and held receipts.
In `rhand-runtime/src/`, review `admission.rs` for probes, `host.rs` for
locators, `app.rs` for mail policy, `resume_policy.rs` for session identity
and `billing.rs` for payer checks. `supervisor.rs` owns launch diagnostics,
transport, selected-model evidence, context and settlement. Its Muse launcher
and API endpoint branches rely on adapter-specific knowledge. Keep payer
decisions in the shared runtime. A canned stream cannot prove duplex correlation.

| Piece | Signature | Job |
|---|---|---|
| manifest | `Harness::manifest() -> HarnessManifest` | Stable id, binary, `binary_env` override, effort vocabulary, billing-sensitive env, and per-capability `Support`. |
| command | `Harness::command(&RunRequest, &LaunchContext) -> Result<CommandSpec, RhandError>` | Resolved request to native argv/stdin/env/files. Return `RhandError::Unsupported` for anything the CLI cannot do. |
| parser | `Harness::parser(&RunRequest) -> Box<dyn StreamParser>` with `on_stdout(&mut self, line) -> Vec<EventKind>`, optional `on_stderr`, `finish(&mut self, &ExitInfo) -> Outcome`, and optional `terminal_evidence(&self) -> Option<String>` (default `None`) | Stateful, one per run. Lines in, normalized events out; `finish` renders the verdict; `terminal_evidence` is the second way to prove success (section 2.1). |
| sessions (optional) | `Harness::sessions() -> Option<Box<dyn SessionReader>>` with `list`, `find`, `read` | Read the harness's on-disk history into a `Transcript`. Default is `None`. |

Register the harness in the `Registry` (`rhand-core/src/registry.rs`, `register(Arc<dyn Harness>)`).

### Minimal example

```rust
use rhand_core::*;

pub struct Echo;

impl Harness for Echo {
    fn manifest(&self) -> HarnessManifest {
        HarnessManifest {
            id: "echo".into(),
            display_name: "Echo CLI".into(),
            default_binary: "echo-agent".into(),
            binary_env: "RHAND_ECHO_BIN".into(),
            efforts: vec![],
            billing_sensitive_env: vec![],
            // Everything not proven by a fixture stays Unverified (the default).
            capabilities: Capabilities { streaming_events: Support::Supported, ..Default::default() },
            version_args: vec!["--version".into()],
        }
    }

    fn command(&self, req: &RunRequest, ctx: &LaunchContext) -> Result<CommandSpec, RhandError> {
        if req.effort.is_some() {
            return Err(RhandError::Unsupported("echo-agent has no effort control".into()));
        }
        Ok(CommandSpec {
            program: ctx.binary.clone(),
            args: vec!["--json".into()],
            stdin: Some(req.prompt.clone()), // prompt on stdin: no argv limits, no `ps` leak
            ..Default::default()
        })
    }

    fn parser(&self, _req: &RunRequest) -> Box<dyn StreamParser> {
        Box::new(EchoParser::default())
    }
}

#[derive(Default)]
struct EchoParser {
    final_text: Option<String>, // set only by the native "done" record = terminal evidence
}

impl StreamParser for EchoParser {
    fn on_stdout(&mut self, line: &str) -> Vec<EventKind> {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            return vec![EventKind::Notice { text: format!("non-JSON line: {line}") }];
        };
        match v["type"].as_str() {
            Some("text") => vec![EventKind::AssistantText { text: v["text"].as_str().unwrap_or("").into() }],
            Some("done") => {
                self.final_text = v["text"].as_str().map(String::from);
                vec![EventKind::TurnCompleted {}]
            }
            Some(other) => vec![EventKind::Unknown { native_type: other.into() }],
            None => vec![],
        }
    }

    fn finish(&mut self, exit: &ExitInfo) -> Outcome {
        match self.final_text.take() {
            Some(text) => Outcome {
                status: Status::Succeeded,
                final_text: Some(text),
                structured_output: None,
                failure: None,
                native_session_id: None, // unknown stays None; never invent one
                served_model: None,
                usage: Usage::default(),
                billing_evidence: None,
                warnings: vec![],
            },
            // Exit 0 without a "done" record is NOT success.
            None => Outcome::failed(Failure::new(
                FailureClass::ProtocolError,
                format!("echo-agent exited {:?} without a `done` record", exit.code),
                "exit",
            )),
        }
    }
}
```

## 2. Honesty rules

1. **Terminal evidence (enforced by the supervisor).** `Succeeded` requires native proof the turn
   finished. Claude only reports success when it saw a `result` record with `is_error == false`
   (`crates/rhand-claude/src/parse.rs`, `finish`). Exit 0 alone is never evidence. See section 2.1
   for the exact mechanism: an adapter cannot just return `Succeeded` from `finish`.
   **2.1 The two ways to prove success.** The supervisor accepts an `Outcome` of `Succeeded` only if
   one of these holds, and otherwise rewrites it to `failed` / `protocol_error` ("adapter reported
   success without terminal evidence"):

   - **`EventKind::TurnCompleted {}`** was returned from `on_stdout` at some point during the run.
     This is the normal path for any CLI with a native completion record (claude `result`,
     codex `turn.completed`, gemini terminal `result`, api `stop_reason`/`finish_reason`). Emit it
     *only* from the native record, never from process exit. The supervisor stores the last one in
     `RunResult.evidence` as `turn_completed@stdout.native:<line>`.
   - **`StreamParser::terminal_evidence()`** returns `Some(text)` (called after `finish`). Use it
     when the success marker is not a per-line event, which is the declarative text harness case:
     `rhand-generic` returns `"exit status 0 (declared success = exit_code)"` or names the matched
     JSON pointer line. The string becomes `RunResult.evidence` verbatim. Because it is weaker
     than a native record, say so in `Outcome.warnings` as well (rhand-generic does).

   `RunResult.evidence` is absent on every non-succeeded result. The check lives in
   `supervisor::execute`; `crates/rhand-runtime/tests/adapter_evidence.rs` replays selected one-shot
   fixtures for Claude, Codex, historical Gemini, API, Cursor and Muse through the real supervisor and fails naming the adapter if neither path
   fired, so add your success fixture to its `cases` list.

2. **Typed failures.** Map to a `FailureClass` (`UsageLimit`, `RateLimit`, `Overloaded`, `Auth`,
   `InvalidRequest`, `ModelUnavailable`, `ContextOverflow`, `HarnessCrash`, `ProtocolError`,
   `Unsupported`, ...) and set `source` (`stream`/`stderr`/`exit`/`adapter`), `retryable`,
   `reset_at` and `native_code` when the harness gave them. Precedence in Claude: stream error,
   then stderr classification, then exit code. `Unknown` is the last resort, not the default.
3. **Never manufacture values.** Missing usage, cost, model, session id or billing evidence stays
   `None`/default. Do not estimate tokens, do not echo the requested model as the served model.
   If a value is derived rather than reported, label its source (e.g. `cost_source`).
4. **`Unsupported` over silent drops.** If the request carries something the CLI cannot honor
   (effort outside the vocabulary, persona, output schema, resume, a permission posture),
   `command()` returns `RhandError::Unsupported` with a message saying what to use instead.
5. **Capabilities are evidence-backed.** `Supported` needs a fixture or live capture you can cite
   in a comment next to it (see `rhand-claude/src/lib.rs`). Otherwise leave `Unverified`. Protocol
   membership (for example "it speaks MCP") never upgrades a capability.
6. **Unknown records are surfaced.** Emit `EventKind::Unknown { native_type }` for records you do
   not understand rather than dropping them; the replay test then flags new native record types.

## 3. Fixtures-first workflow

1. **Capture** a real stream from the real CLI (cheapest model, tiny prompt). Save it as
   `fixtures/<harness>/<name>.ndjson` and note the harness version and exact capture command in
   `fixtures/<harness>/README.md`. Capture failure cases too (bad model, auth error). Mark
   hand-written ones `synthetic-*`. Sanitize anything private before committing.
2. **Replay test**: `crates/rhand-<harness>/tests/replay.rs` feeds each line to `on_stdout`, then
   calls `finish` with an `ExitInfo`. Copy `crates/rhand-claude/tests/replay.rs`: it iterates every
   fixture and asserts `status == Succeeded` exactly when the native stream has success
   evidence (a `TurnCompleted` was emitted, or `terminal_evidence()` is `Some`), and that no
   `Unknown` event appears. Then add the fixture to `crates/rhand-runtime/tests/adapter_evidence.rs`.
3. **E2E**. Prefer a real process. For native behavior unavailable on demand, explain why and write a `rhand-mock` scenario JSON (`RHAND_MOCK_SCENARIO`; keys include
   `stdout_file`, `stdout_lines`, `stderr_lines`, `exit_code`, `record_to`; see
   `crates/rhand-cli/src/bin/rhand-mock.rs`), set your harness's `binary_env` to the `rhand-mock` binary, and drive the
   real `rhand` binary. `record_to` lets you assert the exact argv and stdin your `command()` built.
4. **Live test** behind `RHAND_LIVE=1` (skipped otherwise) to confirm the fixture still matches the
   current CLI version.
5. Flip a capability to `Supported` only now, citing the fixture.

## 3a. Hooks the supervisor gives you (so do not reimplement them)

- Prompt delivery: set `CommandSpec.stdin` for stdin; leave it `None` and the child gets `/dev/null`
  (never an inherited TTY or open pipe). A CLI that only takes a positional prompt should put it on
  argv and say so in a comment (rhand-cursor does).
- Secrets: values in `RunRequest.env` and route `env_set` are redacted on disk and, for detached
  runs, handed over on the supervisor's stdin pipe. Do not write them into files in the run dir.
- Billing conflicts, invoker attribution, `RHAND_RUN_ID` and the session index are all computed by
  the supervisor from the manifest's `billing_sensitive_env` and your `native_session_id`.
  You only supply `Outcome.billing_evidence` (a string read from a native field, never guessed).
  An optional `Harness::billing_from_evidence(evidence, child_env_keys) -> Option<Billing>`
  lets an adapter say what its evidence proves (default `None`; absence of an API
  key alone must never map to subscription).
- A binary of `@self` in the manifest (`default_binary`) means the running rhand executable; that is
  how `rhand-api` runs as a child process.

## 4. Declarative TOML instead

Use `[harnesses.<id>]` (`docs/adapters/generic.md`, crate `rhand-generic`) when the CLI takes a
prompt on stdin or as an argument and returns plain text or a single JSON/JSONL document where
the final answer sits at a JSON pointer. No Rust, but it also means: no live events, no usage or
cost, no billing evidence, no resume, no output schema, no session reader, and success is
"exit 0 plus text found" (or a declared JSON pointer match). A plain-text harness must
say so explicitly with `success = "exit_code"` (or it is rejected with a teaching error); json/jsonl
harnesses may declare `success = "json_pointer"`, or omit `success` and fall back to exit 0 plus text
at `text_pointer`. Every such result carries `terminal_evidence()` and a warning that there is no
native success marker. Write a Rust adapter when you need any of: streaming events, tool
calls, native terminal markers, typed failure classification from the stream, usage and cost,
resume, or historical sessions.
