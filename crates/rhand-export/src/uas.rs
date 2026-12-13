//! GitHub Unified Agent Session Specification (UAS) canonical-event export.
//!
//! One JSON object per line, `{"type":…,"data":{…},"timestamp":…,"rhand":{…}}`.
//! Mapped events use the spec's core vocabulary; everything rhand-specific or
//! unmapped goes into dot-namespaced `rhand.*` extension events (the spec keeps
//! unknown namespaced types verbatim) or the top-level `rhand` extension field
//! (the spec preserves unknown supplied top-level metadata). Mapping + losses:
//! see README.md.

use rhand_core::{EventKind, Status, Transcript, Usage};
use serde_json::{json, Map, Value};
use std::collections::HashMap;

/// Render a transcript as UAS canonical-event JSONL (one object per line, trailing LF).
pub fn to_uas_jsonl(t: &Transcript) -> String {
    let mut lines: Vec<String> = Vec::new();
    let engine = t.session.harness.as_str();

    // Core events carry the session id; synthesize a session.init from the SessionRef
    // (real data only, no timestamp) when the reader produced no SessionStarted.
    if !t
        .events
        .iter()
        .any(|e| matches!(e.kind, EventKind::SessionStarted { .. }))
    {
        let mut d = Map::new();
        d.insert("sourceEngine".into(), json!(engine));
        d.insert("sessionId".into(), json!(t.session.native_session_id));
        if let Some(c) = &t.session.cwd {
            d.insert("cwd".into(), json!(c));
        }
        lines.push(record(
            "session.init",
            Value::Object(d),
            None,
            json!({"synthesized_from": "SessionRef"}),
        ));
    }

    let mut tool_names: HashMap<&str, &str> = HashMap::new();
    let mut last_cumulative: Option<&Usage> = None;
    let mut turns: u64 = 0;
    let mut finished: Option<(&Status, Option<&str>)> = None;

    for e in &t.events {
        let ts = e.ts.as_deref();
        let meta = json!({"seq": e.seq, "src": e.src});
        let (ty, data): (&str, Value) = match &e.kind {
            EventKind::SessionStarted {
                native_session_id,
                model,
                cwd,
            } => {
                let mut d = Map::new();
                d.insert("sourceEngine".into(), json!(engine));
                d.insert(
                    "sessionId".into(),
                    json!(native_session_id
                        .as_deref()
                        .unwrap_or(&t.session.native_session_id)),
                );
                if let Some(m) = model {
                    d.insert("model".into(), json!(m));
                }
                if let Some(c) = cwd.as_ref().or(t.session.cwd.as_ref()) {
                    d.insert("cwd".into(), json!(c));
                }
                ("session.init", Value::Object(d))
            }
            EventKind::UserMessage { text } => ("user.message", json!({"content": text})),
            EventKind::AssistantText { text } => ("assistant.message", json!({"content": text})),
            // The spec has no streaming fragment type; keep it as an extension so a
            // consumer never mistakes a fragment for a complete message.
            EventKind::TextDelta { text } => ("rhand.text_delta", json!({"content": text})),
            EventKind::Thinking { text } => ("assistant.reasoning", json!({"content": text})),
            EventKind::ToolCall {
                call_id,
                name,
                input,
            } => {
                if let Some(id) = call_id {
                    tool_names.insert(id, name);
                }
                let mut d = Map::new();
                if let Some(id) = call_id {
                    d.insert("toolCallId".into(), json!(id));
                }
                d.insert("toolName".into(), json!(name));
                d.insert("input".into(), input.clone());
                ("tool.execution_start", Value::Object(d))
            }
            EventKind::ToolResult {
                call_id,
                output,
                is_error,
            } => {
                let mut d = Map::new();
                if let Some(id) = call_id {
                    d.insert("toolCallId".into(), json!(id));
                    if let Some(n) = tool_names.get(id.as_str()) {
                        d.insert("toolName".into(), json!(n));
                    }
                }
                // `success` only when the source establishes it: rhand can only prove a
                // failure (is_error), so a clean result leaves `success` unset.
                if *is_error {
                    d.insert("success".into(), json!(false));
                }
                d.insert("output".into(), json!(output));
                ("tool.execution_complete", Value::Object(d))
            }
            EventKind::ContextObserved { observation } => (
                "rhand.context_observed",
                json!({"observation": observation}),
            ),
            EventKind::ContextCeiling {
                phase,
                role,
                last_input_tokens,
                threshold_tokens,
                context_ceiling,
                reserve_tokens,
            } => (
                "rhand.context_ceiling",
                json!({
                    "phase": phase,
                    "role": role,
                    "lastInputTokens": last_input_tokens,
                    "thresholdTokens": threshold_tokens,
                    "contextCeiling": context_ceiling,
                    "reserveTokens": reserve_tokens,
                }),
            ),
            EventKind::Usage { usage, delta } => {
                if !*delta {
                    last_cumulative = Some(usage);
                }
                (
                    "rhand.usage",
                    json!({"delta": delta, "usage": uas_usage(usage), "costUsd": usage.cost_usd, "costSource": usage.cost_source}),
                )
            }
            EventKind::Retry {
                attempt,
                reason,
                delay_ms,
            } => (
                "rhand.retry",
                json!({"attempt": attempt, "reason": reason, "delayMs": delay_ms}),
            ),
            EventKind::Error { failure } => {
                let mut d = Map::new();
                d.insert("message".into(), json!(failure.message));
                d.insert(
                    "class".into(),
                    serde_json::to_value(failure.class).unwrap_or(Value::Null),
                );
                d.insert("retryable".into(), json!(failure.retryable));
                d.insert("source".into(), json!(failure.source));
                if let Some(r) = &failure.reset_at {
                    d.insert("resetAt".into(), json!(r));
                }
                if let Some(c) = &failure.native_code {
                    d.insert("nativeCode".into(), json!(c));
                }
                ("session.error", Value::Object(d))
            }
            EventKind::Notice { text } => ("session.info", json!({"message": text})),
            EventKind::TurnCompleted {} => {
                turns += 1;
                ("rhand.turn_completed", json!({}))
            }
            EventKind::Unknown { native_type } => {
                ("rhand.unknown", json!({"nativeType": native_type}))
            }
            EventKind::RunStarted { harness, pid } => {
                ("rhand.run_started", json!({"harness": harness, "pid": pid}))
            }
            EventKind::RunFinished { status } => {
                finished = Some((status, ts));
                ("rhand.run_finished", json!({"status": status}))
            }
        };
        lines.push(record(ty, data, ts, meta));
    }

    // session.result reports evidence only: turns counted from TurnCompleted, the latest
    // cumulative usage (snapshots are never summed, per the spec), and a status solely
    // when the supervisor recorded RunFinished.
    if finished.is_some() || last_cumulative.is_some() || turns > 0 {
        let mut d = Map::new();
        if turns > 0 {
            d.insert("numTurns".into(), json!(turns));
        }
        if let Some(u) = last_cumulative {
            d.insert("usage".into(), uas_usage(u));
            if let Some(c) = u.cost_usd {
                d.insert("totalCostUsd".into(), json!(c));
            }
        }
        let mut ts = None;
        if let Some((s, fts)) = finished {
            d.insert(
                "status".into(),
                json!(if *s == Status::Succeeded {
                    "success"
                } else {
                    "error"
                }),
            );
            d.insert(
                "sourceType".into(),
                json!(format!(
                    "rhand.run_finished:{}",
                    serde_json::to_value(s)
                        .ok()
                        .and_then(|v| v.as_str().map(String::from))
                        .unwrap_or_default()
                )),
            );
            ts = fts;
        }
        lines.push(record(
            "session.result",
            Value::Object(d),
            ts,
            json!({"derived": true}),
        ));
    }

    // Source accounting (parsed / unknown / malformed) has no UAS home.
    lines.push(record(
        "rhand.read_stats",
        json!({
            "harness": t.session.harness,
            "sessionId": t.session.native_session_id,
            "path": t.session.path,
            "lines": t.stats.lines,
            "parsed": t.stats.parsed,
            "unknown": t.stats.unknown,
            "malformed": t.stats.malformed,
        }),
        None,
        json!({}),
    ));

    let mut out = lines.join("\n");
    out.push('\n');
    out
}

/// Spec Section 6 canonical snake_case token keys. Absent counts stay absent.
/// rhand does not know whether `input_tokens` includes cache, so
/// `input_tokens_include_cache` is deliberately not emitted.
fn uas_usage(u: &Usage) -> Value {
    let mut m = Map::new();
    let mut put = |k: &str, v: Option<u64>| {
        if let Some(v) = v {
            m.insert(k.into(), json!(v));
        }
    };
    put("input_tokens", u.input_tokens);
    put("output_tokens", u.output_tokens);
    put("reasoning_output_tokens", u.reasoning_tokens);
    put("cache_creation_input_tokens", u.cache_write_tokens);
    put("cache_read_input_tokens", u.cache_read_tokens);
    Value::Object(m)
}

/// One canonical event line with `type` first. `rhand` carries seq/src (and nulls are dropped).
fn record(ty: &str, data: Value, ts: Option<&str>, rhand: Value) -> String {
    let mut s = format!(
        "{{\"type\":{},\"data\":{}",
        json!(ty),
        compact(drop_nulls(data))
    );
    if let Some(ts) = ts {
        s.push_str(&format!(",\"timestamp\":{}", json!(ts)));
    }
    let rhand = drop_nulls(rhand);
    if rhand.as_object().is_some_and(|m| !m.is_empty()) {
        s.push_str(&format!(",\"rhand\":{}", compact(rhand)));
    }
    s.push('}');
    s
}

fn compact(v: Value) -> String {
    serde_json::to_string(&v).expect("serde_json::Value always serializes")
}

/// Drop top-level null members (unavailable fields are omitted, never `null`-faked).
/// Nested values (e.g. tool `input`) are left exactly as the harness reported them.
fn drop_nulls(v: Value) -> Value {
    match v {
        Value::Object(m) => Value::Object(m.into_iter().filter(|(_, v)| !v.is_null()).collect()),
        other => other,
    }
}
