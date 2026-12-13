//! Live parser for `muse exec --json` (re-verified on Muse Code 1.4.14).
//!
//! Native shape (captured live, fixtures/muse): every stdout line is an envelope
//! `{schema_version, id, stream:{kind,id}, sequence, recorded_at, record_type, durability,
//! causation_id, payload_type, payload_schema_version, payload}`. The session id is
//! `stream.id` where `stream.kind == "session"`. Terminal records are
//! `run.terminal.{completed,failed,cancelled}` (vocabulary from `muse schema`'s
//! `TurnTerminal`: completed | failed | cancelled); only `completed` is success evidence.
//!
//! IMPORTANT: `task.lifecycle.failed` is NOT a run failure. Reminder/background child tasks
//! fail on their own (echo provider: "provider does not support base instructions") while the
//! run still ends `run.terminal.completed`. Only `run.terminal.*` decides the run.

use rhand_core::*;
use serde_json::Value;

pub struct MuseParser {
    expects_schema: bool,
    billing: Option<String>,
    session_id: Option<String>,
    started: bool,
    terminal: Option<Terminal>,
    served_model: Option<String>,
    usage: Usage,
    allowance: Option<Value>,
    last_http_status: Option<u64>,
    last_error_kind: Option<String>,
    warnings: Vec<String>,
    tools: crate::tools::Tools,
}

struct Terminal {
    kind: String,
    text: String,
    reason: Option<String>,
}

impl MuseParser {
    pub fn new(expects_schema: bool, billing: Option<String>) -> Self {
        MuseParser {
            expects_schema,
            billing,
            session_id: None,
            started: false,
            terminal: None,
            served_model: None,
            usage: Usage::default(),
            allowance: None,
            last_http_status: None,
            last_error_kind: None,
            warnings: Vec::new(),
            tools: Default::default(),
        }
    }
}

fn s(v: &Value, k: &str) -> Option<String> {
    v.get(k).and_then(Value::as_str).map(str::to_string)
}

fn truncate(t: &str, n: usize) -> String {
    t.chars().take(n).collect()
}

/// Sum a per-model counter across `run.usage.models[]`; `None` if no model reported it.
fn sum_field(models: &[Value], k: &str) -> Option<u64> {
    let vals: Vec<u64> = models
        .iter()
        .filter_map(|m| m.get(k).and_then(Value::as_u64))
        .collect();
    (!vals.is_empty()).then(|| vals.iter().sum())
}

/// `run.usage` -> rhand Usage. Counters are passed through verbatim: whether Muse's
/// `input_tokens` includes `cached_tokens` is not documented, so no subtraction is invented.
fn usage_from_models(models: &[Value]) -> Usage {
    Usage {
        input_tokens: sum_field(models, "input_tokens"),
        output_tokens: sum_field(models, "output_tokens"),
        cache_read_tokens: sum_field(models, "cached_tokens"),
        cache_write_tokens: None,
        reasoning_tokens: sum_field(models, "reasoning_tokens"),
        cost_usd: None,
        cost_source: None,
    }
}

fn epoch_ms_to_rfc3339(ms: i64) -> Option<String> {
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms)
        .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

/// Reset time for a usage limit, ONLY if the native allowance block reports an exhausted
/// window (1.4.14 exec capture: {window,weekly}{used_percent,resets_at_ms}; the MSP
/// SubscriptionUsage schema uses different, camelCase keys).
fn reset_from_allowance(allowance: &Value) -> Option<String> {
    for block in ["window", "weekly"] {
        let b = allowance.get(block)?;
        if b.get("used_percent")
            .and_then(Value::as_u64)
            .is_some_and(|p| p >= 100)
        {
            return b
                .get("resets_at_ms")
                .and_then(Value::as_i64)
                .and_then(epoch_ms_to_rfc3339);
        }
    }
    None
}

/// Type native writer refusals and provider HTTP status / error kind evidence (from
/// `task.lifecycle.status` stream_failed facets), then the remaining reason text.
/// Writer collision and 404 "does not exist or you lack access" wording were captured
/// live; other patterns come from docs / the binary's failure-kind vocabulary.
pub fn classify(
    reason: &str,
    http_status: Option<u64>,
    error_kind: Option<&str>,
    source: &str,
) -> Failure {
    if reason.contains("produced process-lifetime tool-output root")
        && reason.contains("inside the configured workspace or repository")
    {
        let mut failure = Failure::new(
            FailureClass::InvalidRequest,
            format!(
                "{} Run from a project directory or set TMPDIR outside the workspace.",
                reason.trim()
            ),
            source,
        );
        failure.native_code = Some("muse_tmpdir_in_workspace".into());
        return failure;
    }
    // Muse 1.4.14-R7309.1 native writer collision (real echo capture) and name-resume refusal.
    let busy = reason.lines().any(|line| {
        line.trim().strip_prefix("session ")
            .and_then(|rest| rest.split_once(' '))
            .is_some_and(|(id, suffix)| {
                crate::is_uuid(id) && [
                    "is already in use",
                    "is open in another muse process; resume by name can read its name once that process closes",
                ].contains(&suffix)
            })
    });
    if busy {
        let mut failure = Failure::new(
            FailureClass::InvalidRequest,
            format!("{} Wait for the native Muse session owner to finish and release the session, then retry resume; use a different session ID for a fresh run.", reason.trim()),
            source,
        );
        failure.native_code = Some("session_busy".into());
        failure.retryable = true;
        return failure;
    }
    let l = reason.to_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|n| l.contains(n));
    let (class, retryable) = if has(&[
        "does not exist or you lack access",
        "model_not_found",
        "unsupported_provider_or_model",
    ]) {
        (FailureClass::ModelUnavailable, false)
    } else if has(&[
        "usage limit",
        "tier limit",
        "provider_tier_limit",
        "allowance",
        "quota",
    ]) {
        (FailureClass::UsageLimit, false)
    } else if http_status == Some(429) || has(&["rate limit", "rate_limit", "too many requests"]) {
        (FailureClass::RateLimit, true)
    } else if matches!(http_status, Some(401 | 403))
        || has(&[
            "provider_authentication",
            "unauthorized",
            "not logged in",
            "log in",
            "sign in",
            "authentication",
            "missing meta credentials",
            "invalid api key",
            "token expired",
        ])
    {
        (FailureClass::Auth, false)
    } else if http_status.is_some_and(|c| c >= 500)
        || has(&[
            "overloaded",
            "internal_server_error",
            "connection_failed",
            "response_stream_disconnected",
            "service unavailable",
        ])
    {
        (FailureClass::Overloaded, true)
    } else if has(&["deadline_exceeded"]) {
        (FailureClass::Timeout, false)
    } else if has(&[
        "context length",
        "context window",
        "context overflow",
        "too many tokens",
    ]) {
        (FailureClass::ContextOverflow, false)
    } else if http_status == Some(400)
        || has(&[
            "invalid run configuration",
            "provider_configuration",
            "is not supported with",
            "invalid --",
        ])
    {
        (FailureClass::InvalidRequest, false)
    } else {
        (FailureClass::Unknown, false)
    };
    let mut f = Failure::new(class, reason.trim(), source);
    f.retryable = retryable;
    f.native_code = http_status
        .map(|c| format!("http_{c}"))
        .or_else(|| error_kind.map(str::to_string));
    f
}

/// Last non-empty stderr line, without the `run ended with Failed: ` prefix (Muse 1.4.0:
/// "A failed `muse exec` run shows the recorded reason on its final stderr line").
fn stderr_reason(tail: &str) -> Option<String> {
    let line = tail
        .lines()
        .map(str::trim)
        .rev()
        .find(|l| !l.is_empty() && !l.starts_with("usage: muse exec"))?;
    Some(
        line.strip_prefix("run ended with Failed: ")
            .unwrap_or(line)
            .to_string(),
    )
}

impl StreamParser for MuseParser {
    fn on_stdout(&mut self, line: &str) -> Vec<EventKind> {
        let line = line.trim();
        if line.is_empty() {
            return Vec::new();
        }
        let v: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => {
                return vec![EventKind::Notice {
                    text: format!("malformed muse stdout line: {}", truncate(line, 200)),
                }]
            }
        };
        let Some(ty) = v.get("payload_type").and_then(Value::as_str) else {
            return vec![EventKind::Unknown {
                native_type: "<no payload_type>".into(),
            }];
        };
        let p = v.get("payload").cloned().unwrap_or(Value::Null);
        let mut out = Vec::new();

        if v.pointer("/stream/kind").and_then(Value::as_str) == Some("session") && !self.started {
            self.started = true;
            self.session_id = v
                .pointer("/stream/id")
                .and_then(Value::as_str)
                .map(str::to_string);
            out.push(EventKind::SessionStarted {
                native_session_id: self.session_id.clone(),
                model: None,
                cwd: None,
            });
        }

        out.extend(self.tools.on_record(ty, &p));

        match ty {
            "turn.input.user" => out.push(EventKind::UserMessage {
                text: s(&p, "prompt").unwrap_or_default(),
            }),
            "run.output.delta" => out.push(EventKind::TextDelta {
                text: s(&p, "text").unwrap_or_default(),
            }),
            "run.model.configured" => {
                // The model Muse configured for the run (startup/config), not a provider-served
                // claim: kept as a notice, never copied into `served_model`.
                out.push(EventKind::Notice {
                    text: format!(
                        "model configured: {} (provider {}, source {})",
                        s(&p, "model_id").unwrap_or_default(),
                        s(&p, "provider_id").unwrap_or_default(),
                        s(&p, "source").unwrap_or_default()
                    ),
                });
            }
            "run.usage" => {
                let models: Vec<Value> = p
                    .get("models")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                if let Some(m) = models.iter().filter_map(|m| s(m, "model")).next() {
                    self.served_model = Some(m);
                }
                if !p.get("allowance").is_none_or(Value::is_null) {
                    self.allowance = p.get("allowance").cloned();
                }
                if !models.is_empty() {
                    self.usage = usage_from_models(&models);
                    out.push(EventKind::Usage {
                        usage: self.usage.clone(),
                        delta: false,
                    });
                }
            }
            "run.terminal.completed" | "run.terminal.failed" | "run.terminal.cancelled" => {
                let kind = ty.rsplit('.').next().unwrap_or_default().to_string();
                let text = s(&p, "text").unwrap_or_default();
                let reason = s(&p, "reason");
                if kind == "completed" {
                    if !text.is_empty() {
                        out.push(EventKind::AssistantText { text: text.clone() });
                    }
                    out.push(EventKind::TurnCompleted {});
                } else {
                    let r = reason
                        .clone()
                        .unwrap_or_else(|| format!("run ended {kind} (no reason reported)"));
                    let f = if kind == "cancelled" {
                        Failure::new(FailureClass::Cancelled, r, "stream")
                    } else {
                        classify(
                            &r,
                            self.last_http_status,
                            self.last_error_kind.as_deref(),
                            "stream",
                        )
                    };
                    out.push(EventKind::Error { failure: f });
                }
                if let Some(text) = self.tools.warning() {
                    out.push(EventKind::Notice { text });
                }
                self.terminal = Some(Terminal { kind, text, reason });
            }
            // Provider attempt evidence: remember HTTP status / error kind for typing the terminal.
            "task.lifecycle.status" => {
                let ev = p.get("event").cloned().unwrap_or(Value::Null);
                let phase = ev
                    .pointer("/details/phase")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if phase == "stream_failed" {
                    let facet = ev
                        .pointer("/details/facets")
                        .and_then(Value::as_array)
                        .and_then(|fs| {
                            fs.iter().find(|f| {
                                f.get("kind").and_then(Value::as_str) == Some("external_attempt")
                            })
                        })
                        .cloned()
                        .unwrap_or(Value::Null);
                    self.last_http_status = facet.get("http_status").and_then(Value::as_u64);
                    self.last_error_kind = s(&facet, "error_kind");
                    let reason = format!(
                        "{} (http {}, kind {})",
                        s(&ev, "message").unwrap_or_default(),
                        self.last_http_status.map_or("?".into(), |c| c.to_string()),
                        self.last_error_kind.as_deref().unwrap_or("?")
                    );
                    let retryable = self.last_http_status.is_some_and(|c| c == 429 || c >= 500);
                    if retryable {
                        out.push(EventKind::Retry {
                            attempt: facet
                                .get("attempt")
                                .and_then(Value::as_u64)
                                .map(|a| a as u32),
                            reason,
                            delay_ms: None,
                        });
                    } else {
                        out.push(EventKind::Notice { text: reason });
                    }
                }
            }
            // Understood bookkeeping; child/reminder task outcomes never decide the run.
            "runtime.command.accepted"
            | "session.run.linked"
            | "run.lifecycle.started"
            | "task.stream.linked"
            | "tool.result" => {}
            t if t.starts_with("task.lifecycle.") => {}
            other => out.push(EventKind::Unknown {
                native_type: other.to_string(),
            }),
        }
        out
    }

    fn finish(&mut self, exit: &ExitInfo) -> Outcome {
        let mut warnings = std::mem::take(&mut self.warnings);
        if let Some(warning) = self.tools.warning() {
            warnings.push(warning);
        }
        let mut base = Outcome {
            status: Status::Failed,
            final_text: None,
            structured_output: None,
            failure: None,
            native_session_id: self.session_id.clone(),
            served_model: self.served_model.clone(),
            selected_model: None,
            usage: self.usage.clone(),
            billing_evidence: self.billing.clone(),
            warnings,
        };
        if let Some(a) = &self.allowance {
            let note = format!("run.usage allowance={a}");
            base.billing_evidence = Some(
                base.billing_evidence
                    .map_or(note.clone(), |b| format!("{b}; {note}")),
            );
        }

        let Some(t) = &self.terminal else {
            // No terminal record: never success. Type from stderr (final line carries the
            // reason) / exit code. Exit 2 = usage error per docs.
            let stderr_msg = stderr_reason(&exit.stderr_tail);
            let mut f = match (exit.code, stderr_msg) {
                (Some(2), Some(m)) => {
                    let mut f = classify(&m, None, None, "stderr");
                    if f.class == FailureClass::Unknown {
                        f.class = FailureClass::InvalidRequest;
                    }
                    f
                }
                (_, Some(m)) => {
                    let f = classify(&m, self.last_http_status, self.last_error_kind.as_deref(), "stderr");
                    if f.class == FailureClass::Unknown {
                        Failure::new(FailureClass::ProtocolError, format!("stream ended without a run.terminal.* record; stderr: {}", f.message), "exit")
                    } else {
                        f
                    }
                }
                (code, None) => Failure::new(
                    FailureClass::ProtocolError,
                    format!("stream ended without a run.terminal.* record (exit {code:?}); exit 0 alone is not success evidence"),
                    "exit",
                ),
            };
            if f.native_code.is_none() {
                f.native_code = exit.code.map(|c| format!("exit_{c}"));
            }
            base.failure = Some(f);
            return base;
        };

        match t.kind.as_str() {
            "completed" => {
                // Docs: exit 0 = turn completed. A nonzero exit next to a completed terminal is
                // conflicting evidence: refuse to call it success.
                if let Some(code) = exit.code.filter(|c| *c != 0) {
                    base.final_text = (!t.text.is_empty()).then(|| t.text.clone());
                    base.failure = Some(Failure::new(
                        FailureClass::ProtocolError,
                        format!("run.terminal.completed but muse exited {code}: conflicting evidence, not reporting success"),
                        "exit",
                    ));
                    return base;
                }
                base.status = Status::Succeeded;
                base.final_text = (!t.text.is_empty()).then(|| t.text.clone());
                if self.expects_schema {
                    match serde_json::from_str::<Value>(&t.text) {
                        Ok(v) => base.structured_output = Some(v),
                        Err(_) => base.warnings.push("output_schema was requested but the final text is not valid JSON; structured_output left empty".into()),
                    }
                }
            }
            "cancelled" => {
                base.status = Status::Cancelled;
                base.failure = Some(Failure::new(
                    FailureClass::Cancelled,
                    t.reason
                        .clone()
                        .unwrap_or_else(|| "run.terminal.cancelled".into()),
                    "stream",
                ));
            }
            _ => {
                let r = t
                    .reason
                    .clone()
                    .unwrap_or_else(|| "run.terminal.failed (no reason reported)".into());
                let mut f = classify(
                    &r,
                    self.last_http_status,
                    self.last_error_kind.as_deref(),
                    "stream",
                );
                if f.class == FailureClass::UsageLimit {
                    f.reset_at = self.allowance.as_ref().and_then(reset_from_allowance);
                }
                base.failure = Some(f);
            }
        }
        base
    }
}

#[cfg(test)]
mod resume_tests {
    use super::*;

    #[test]
    fn native_session_collision_is_busy_but_unrelated_locks_are_not() {
        // Replay the real echo collision; name-resume refusal is binary-derived (adapter accepts only UUIDs).
        for text in [
            include_str!("../../../fixtures/muse/session-busy.stderr.txt"),
            "session 11111111-2222-4333-8444-555555555555 is open in another muse process; resume by name can read its name once that process closes",
        ] {
            let failure = classify(text, None, None, "stderr");
            assert_eq!(failure.native_code.as_deref(), Some("session_busy"));
            assert_eq!(failure.class, FailureClass::InvalidRequest);
            assert!(failure.retryable);
            assert!(failure.message.contains("Wait"));
        }
        for unrelated in [
            "database is already in use",
            "failed to lock session 11111111-2222-4333-8444-555555555555: permission denied",
            "session index is already in use",
        ] {
            assert_ne!(
                classify(unrelated, None, None, "stderr")
                    .native_code
                    .as_deref(),
                Some("session_busy")
            );
        }
    }
}
