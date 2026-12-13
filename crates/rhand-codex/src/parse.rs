//! Live parser for `codex exec --json` (codex-cli 0.163.0).
//! Native shape: codex-rs/exec/src/exec_events.rs (ThreadEvent). Terminal success is
//! `turn.completed`; `turn.failed` and top-level `error` are typed failures.
//! `item.completed` of item type `error` is a nonfatal config warning (verified live).

use rhand_core::*;
use serde_json::Value;

pub struct CodexParser {
    expects_schema: bool,
    billing: Option<String>,
    session_id: Option<String>,
    last_text: Option<String>,
    usage: Usage,
    turn_completed: bool,
    failure: Option<Failure>,
    last_error_msg: Option<String>,
    warnings: Vec<String>,
    started_calls: std::collections::HashSet<String>,
    abort: Option<Failure>,
}

impl CodexParser {
    pub fn new(expects_schema: bool, billing: Option<String>) -> Self {
        CodexParser {
            expects_schema,
            billing,
            session_id: None,
            last_text: None,
            usage: Usage::default(),
            turn_completed: false,
            failure: None,
            last_error_msg: None,
            warnings: Vec::new(),
            started_calls: Default::default(),
            abort: None,
        }
    }

    /// Fail the run at its first stdout line (the supervisor kills the child).
    pub fn abort_with(&mut self, f: Failure) {
        self.abort = Some(f);
    }

    /// A run-level warning known before any output (e.g. a persona passed on argv).
    pub fn warn(&mut self, w: impl Into<String>) {
        self.warnings.push(w.into());
    }
}

fn s(v: &Value, k: &str) -> Option<String> {
    v.get(k).and_then(Value::as_str).map(str::to_string)
}

fn u(v: &Value, k: &str) -> Option<u64> {
    v.get(k).and_then(Value::as_u64)
}

/// codex `Usage` -> rhand `Usage`. OpenAI's `input_tokens` INCLUDES `cached_input_tokens`;
/// rhand records disjoint classes, so `input_tokens` here is the uncached remainder and
/// `cache_read_tokens` the cached part (sum = native input_tokens, no double count).
pub fn usage_from_native(v: &Value) -> Usage {
    let input = u(v, "input_tokens");
    let cached = u(v, "cached_input_tokens");
    Usage {
        input_tokens: input.map(|i| i.saturating_sub(cached.unwrap_or(0))),
        output_tokens: u(v, "output_tokens"),
        cache_read_tokens: cached,
        cache_write_tokens: u(v, "cache_write_input_tokens"),
        reasoning_tokens: u(v, "reasoning_output_tokens"),
        cost_usd: None,
        cost_source: None,
    }
}

fn tool_call_events(item: &Value) -> Option<EventKind> {
    let id = s(item, "id");
    let ty = item.get("type")?.as_str()?;
    Some(match ty {
        "command_execution" => EventKind::ToolCall {
            call_id: id,
            name: "shell".into(),
            input: serde_json::json!({ "command": item.get("command").cloned().unwrap_or(Value::Null) }),
        },
        "mcp_tool_call" => EventKind::ToolCall {
            call_id: id,
            name: format!(
                "{}.{}",
                s(item, "server").unwrap_or_default(),
                s(item, "tool").unwrap_or_default()
            ),
            input: item.get("arguments").cloned().unwrap_or(Value::Null),
        },
        "file_change" => EventKind::ToolCall {
            call_id: id,
            name: "file_change".into(),
            input: item.get("changes").cloned().unwrap_or(Value::Null),
        },
        "web_search" => EventKind::ToolCall {
            call_id: id,
            name: "web_search".into(),
            input: serde_json::json!({ "query": item.get("query").cloned().unwrap_or(Value::Null) }),
        },
        "collab_tool_call" => EventKind::ToolCall {
            call_id: id,
            name: format!("collab.{}", s(item, "tool").unwrap_or_default()),
            input: serde_json::json!({ "prompt": item.get("prompt").cloned().unwrap_or(Value::Null), "receivers": item.get("receiver_thread_ids").cloned().unwrap_or(Value::Null) }),
        },
        _ => return None,
    })
}

fn tool_result(item: &Value) -> Option<EventKind> {
    let id = s(item, "id");
    let status = s(item, "status").unwrap_or_default();
    let failed = matches!(status.as_str(), "failed" | "declined");
    let ty = item.get("type")?.as_str()?;
    Some(match ty {
        "command_execution" => EventKind::ToolResult {
            call_id: id,
            output: s(item, "aggregated_output").unwrap_or_default(),
            is_error: failed
                || item
                    .get("exit_code")
                    .and_then(Value::as_i64)
                    .is_some_and(|c| c != 0),
        },
        "mcp_tool_call" => {
            let output = match (item.get("result"), item.get("error")) {
                (_, Some(e)) if !e.is_null() => s(e, "message").unwrap_or_else(|| e.to_string()),
                (Some(r), _) if !r.is_null() => {
                    r.get("content").map(|c| c.to_string()).unwrap_or_default()
                }
                _ => String::new(),
            };
            EventKind::ToolResult {
                call_id: id,
                output,
                is_error: failed,
            }
        }
        "file_change" | "collab_tool_call" => EventKind::ToolResult {
            call_id: id,
            output: status,
            is_error: failed,
        },
        // web_search has no separate result payload in exec JSON.
        _ => return None,
    })
}

impl StreamParser for CodexParser {
    fn on_stdout(&mut self, line: &str) -> Vec<EventKind> {
        let line = line.trim();
        if line.is_empty() {
            return Vec::new();
        }
        let v: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => {
                return vec![EventKind::Notice {
                    text: format!("malformed codex stdout line: {}", truncate(line, 200)),
                }]
            }
        };
        let ty = v
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        match ty.as_str() {
            "thread.started" => {
                self.session_id = s(&v, "thread_id");
                vec![EventKind::SessionStarted {
                    native_session_id: self.session_id.clone(),
                    model: None,
                    cwd: None,
                }]
            }
            "turn.started" => Vec::new(),
            "turn.completed" => {
                self.turn_completed = true;
                self.failure = None;
                let mut out = Vec::new();
                if let Some(native) = v.get("usage") {
                    self.usage = usage_from_native(native);
                    out.push(EventKind::Usage {
                        usage: self.usage.clone(),
                        delta: false,
                    });
                }
                out.push(EventKind::TurnCompleted {});
                out
            }
            "turn.failed" => {
                self.turn_completed = false;
                let msg = v
                    .get("error")
                    .and_then(|e| s(e, "message"))
                    .unwrap_or_else(|| "turn.failed with no message".into());
                let failure = classify(&msg, "stream");
                let dup = self.last_error_msg.as_deref() == Some(msg.as_str());
                self.failure = Some(failure.clone());
                if dup {
                    Vec::new()
                } else {
                    vec![EventKind::Error { failure }]
                }
            }
            "error" => {
                let msg = s(&v, "message").unwrap_or_default();
                // A provider refusal can end "... before retrying." (live capture), so it is
                // classified before the broad retry heuristic.
                if is_retry_notice(&msg) && !is_content_flagged(&msg) {
                    return vec![EventKind::Retry {
                        attempt: None,
                        reason: msg,
                        delay_ms: None,
                    }];
                }
                let failure = classify(&msg, "stream");
                self.last_error_msg = Some(msg);
                // Remember as a fallback; a later turn.failed (or turn.completed) wins.
                if self.failure.is_none() {
                    self.failure = Some(failure.clone());
                }
                vec![EventKind::Error { failure }]
            }
            "item.started" | "item.updated" | "item.completed" => {
                let Some(item) = v.get("item") else {
                    return vec![EventKind::Unknown { native_type: ty }];
                };
                let ity = item
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let id = s(item, "id").unwrap_or_default();
                match (ty.as_str(), ity.as_str()) {
                    ("item.completed", "agent_message") => {
                        let text = s(item, "text").unwrap_or_default();
                        self.last_text = Some(text.clone());
                        vec![EventKind::AssistantText { text }]
                    }
                    ("item.completed", "reasoning") => vec![EventKind::Thinking {
                        text: s(item, "text").unwrap_or_default(),
                    }],
                    ("item.completed", "error") => {
                        let text = s(item, "message").unwrap_or_default();
                        // codex 0.163 emits the same config warning as two error items; keep events faithful, dedupe warnings.
                        if !self.warnings.contains(&text) {
                            self.warnings.push(text.clone());
                        }
                        vec![EventKind::Notice { text }]
                    }
                    ("item.completed", "todo_list") => vec![EventKind::Notice {
                        text: format!(
                            "todo_list: {}",
                            item.get("items").cloned().unwrap_or(Value::Null)
                        ),
                    }],
                    ("item.started", _) => match tool_call_events(item) {
                        Some(call) => {
                            self.started_calls.insert(id);
                            vec![call]
                        }
                        None => Vec::new(),
                    },
                    ("item.completed", _) => {
                        let mut out = Vec::new();
                        if !self.started_calls.remove(&id) {
                            if let Some(call) = tool_call_events(item) {
                                out.push(call);
                            }
                        }
                        match tool_result(item) {
                            Some(r) => out.push(r),
                            None if out.is_empty() => out.push(EventKind::Unknown {
                                native_type: format!("item.completed/{ity}"),
                            }),
                            None => {}
                        }
                        out
                    }
                    // item.updated (todo_list progress, streaming items): nothing new to normalize.
                    ("item.updated", _) => Vec::new(),
                    _ => vec![EventKind::Unknown {
                        native_type: format!("{ty}/{ity}"),
                    }],
                }
            }
            _ => vec![EventKind::Unknown {
                native_type: if ty.is_empty() {
                    "<untyped>".into()
                } else {
                    ty
                },
            }],
        }
    }

    fn abort(&mut self) -> Option<Failure> {
        self.abort.take()
    }

    fn finish(&mut self, exit: &ExitInfo) -> Outcome {
        let mut warnings = std::mem::take(&mut self.warnings);
        let base = |status, failure| Outcome {
            status,
            final_text: None,
            structured_output: None,
            failure,
            native_session_id: self.session_id.clone(),
            served_model: None,
            selected_model: None,
            usage: self.usage.clone(),
            billing_evidence: self.billing.clone(),
            warnings: Vec::new(),
        };
        if self.turn_completed {
            let mut out = base(Status::Succeeded, None);
            out.final_text = self.last_text.clone();
            if self.expects_schema {
                match self.last_text.as_deref().map(serde_json::from_str::<Value>) {
                    Some(Ok(v)) => out.structured_output = Some(v),
                    _ => warnings.push(
                        "output_schema was requested but the final message is not valid JSON"
                            .into(),
                    ),
                }
            }
            out.warnings = warnings;
            return out;
        }
        let failure = self.failure.clone().unwrap_or_else(|| {
            let from_stderr = classify(&exit.stderr_tail, "stderr");
            if !exit.stderr_tail.trim().is_empty() && from_stderr.class != FailureClass::Unknown {
                return from_stderr;
            }
            let tail = last_line(&exit.stderr_tail);
            match (exit.code, exit.signal) {
                (Some(0), _) => Failure::new(
                    FailureClass::ProtocolError,
                    "codex exited 0 without turn.completed (no terminal success evidence)",
                    "exit",
                ),
                (code, signal) => Failure::new(
                    FailureClass::HarnessCrash,
                    format!("codex exited (code {code:?}, signal {signal:?}) without a typed error; stderr: {tail}"),
                    "exit",
                ),
            }
        });
        if let Some(w) = reset_inference_warning(&failure) {
            warnings.push(w);
        }
        let mut out = base(Status::Failed, Some(failure));
        out.final_text = self.last_text.clone();
        out.warnings = warnings;
        out
    }
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        s.chars().take(n).collect::<String>() + "…"
    }
}

fn last_line(s: &str) -> String {
    truncate(
        s.lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("")
            .trim(),
        300,
    )
}

/// The provider's safety filter refused the request. Matches only the evidenced provider wording
/// (live capture fixtures/codex/content-flagged.ndjson, which carries no native code), so an
/// unrelated "flagged for possible ..." notice stays a retry.
fn is_content_flagged(msg: &str) -> bool {
    msg.to_ascii_lowercase()
        .contains("flagged for possible cybersecurity risk")
}

fn is_retry_notice(msg: &str) -> bool {
    let m = msg.to_ascii_lowercase();
    m.starts_with("reconnecting") || m.contains("retrying")
}

const QUOTA_IDS: &[&str] = &[
    "usage_limit_reached",
    "insufficient_quota",
    "usage_not_included",
    "organization_usage_limit_exceeded",
    "credit_balance_exhausted",
];

/// Type a codex error message (often a JSON-encoded provider body) or a stderr tail.
pub fn classify(raw: &str, source: &str) -> Failure {
    let body: Option<Value> = serde_json::from_str(raw.trim()).ok();
    let inner = body
        .as_ref()
        .and_then(|b| b.get("error"))
        .filter(|e| e.is_object());
    let status = body
        .as_ref()
        .and_then(|b| u(b, "status"))
        .or_else(|| inner.and_then(|e| u(e, "status")));
    let etype = inner.and_then(|e| s(e, "type")).or_else(|| {
        body.as_ref()
            .and_then(|b| s(b, "type"))
            .filter(|t| t != "error")
    });
    let ecode = inner.and_then(|e| s(e, "code"));
    let message = inner
        .and_then(|e| s(e, "message"))
        .unwrap_or_else(|| raw.trim().to_string());
    let lower = message.to_ascii_lowercase();
    let ids: Vec<&str> = [etype.as_deref(), ecode.as_deref()]
        .into_iter()
        .flatten()
        .collect();
    let has = |needle: &str| lower.contains(needle);

    // Codex 0.167.0 core/src/thread_manager.rs: native running-thread refusals.
    let busy = lower.lines().any(|line| {
        let rejection = line
            .trim()
            .strip_suffix(" (code -32600)")
            .unwrap_or(line.trim());
        rejection.split_once("thread ").is_some_and(|(_, rest)| {
            rest.split_once(" is already running")
                .is_some_and(|(id, suffix)| {
                    id.len() == 36
                        && id.bytes().enumerate().all(|(index, byte)| {
                            if [8, 13, 18, 23].contains(&index) {
                                byte == b'-'
                            } else {
                                byte.is_ascii_hexdigit()
                            }
                        })
                        && ["", " with a different rollout path"].contains(&suffix.trim_end())
                })
        })
    });
    if busy {
        let mut failure = Failure::new(
            FailureClass::InvalidRequest,
            format!("{} Wait for the native thread owner to finish and release the session, then retry resume; do not start another writer for this thread.", truncate(message.trim(), 600)),
            source,
        );
        failure.native_code = Some("session_busy".into());
        failure.retryable = true;
        return failure;
    }

    // Native refusals with fixed text (live 0.163.0 captures in fixtures/codex/).
    if lower.contains("no rollout found for thread id") {
        let mut f = Failure::new(
            FailureClass::InvalidRequest,
            format!("{} (resume never starts a fresh session; check the id with `rhand sessions -H codex`)", truncate(message.trim(), 600)),
            source,
        );
        f.native_code = Some("session_not_found".into());
        return f;
    }
    if lower.contains("--skip-git-repo-check was not specified") {
        let mut f = Failure::new(
            FailureClass::InvalidRequest,
            format!("{} rhand keeps codex's native git-repo check. To run here anyway, opt out: per run `rhand run ... -- --skip-git-repo-check`, or persistently set `extra_args = [\"--skip-git-repo-check\"]` in a codex preset in ~/.config/rhand/config.toml. Do not move the run into an unrelated git repository to satisfy the check (the agent would work in that repo)", message.trim()),
            source,
        );
        f.native_code = Some("not_git_repo".into());
        return f;
    }
    // The provider's safety filter refused the request (live capture: fixtures/codex/content-flagged.ndjson,
    // `codex_error_info: cyber_policy` in the session). Not a codex fault and not retryable as is.
    if is_content_flagged(&message) {
        let mut f = Failure::new(
            FailureClass::InvalidRequest,
            truncate(&message, 1000),
            source,
        );
        f.native_code = Some("content_flagged".into());
        return f;
    }
    use FailureClass::*;
    let (class, retryable) = if ids.iter().any(|i| QUOTA_IDS.contains(i)) || has("usage limit") {
        (UsageLimit, false)
    } else if ids.contains(&"context_length_exceeded")
        || has("context window")
        || has("context length")
        || has("context_length_exceeded")
    {
        (ContextOverflow, false)
    } else if ids.contains(&"rate_limit_error")
        || ids.contains(&"rate_limit_exceeded")
        || status == Some(429)
        || has("rate limit")
        || has("status 429")
        || has("status: 429")
        || has("too many requests")
    {
        (RateLimit, true)
    } else if ids.contains(&"overloaded_error")
        || ids.contains(&"server_error")
        || status.is_some_and(|s| s >= 500)
        || has("overloaded")
        || has("model is at capacity")
        || has("last status: 5")
        || has("internal server error")
        || has("bad gateway")
        || has("gateway timeout")
        || has("service unavailable")
    {
        (Overloaded, true)
    } else if ids.contains(&"authentication_error")
        || ids.contains(&"permission_error")
        || matches!(status, Some(401) | Some(403))
        || has("unauthorized")
        || has("not logged in")
        || has("please log in")
        || has("codex login")
        || has("refresh token")
        || has("invalid api key")
    {
        (Auth, false)
    } else if has("model")
        && (has("not supported")
            || has("does not exist")
            || has("not found")
            || has("unknown model")
            || has("model_not_found"))
        || ids.contains(&"model_not_found")
    {
        (ModelUnavailable, false)
    } else if ids.contains(&"invalid_request_error") || status == Some(400) {
        (InvalidRequest, false)
    } else {
        (Unknown, false)
    };
    let mut f = Failure::new(class, truncate(&message, 1000), source);
    f.retryable = retryable;
    f.native_code = ecode.or(etype).or(status.map(|s| s.to_string()));
    if class == UsageLimit {
        f.reset_at = inner
            .and_then(|e| u(e, "resets_at"))
            .and_then(epoch_to_rfc3339)
            .or_else(|| parse_try_again_at(&message, chrono::Local::now()).map(|(t, _)| t));
    }
    f
}

fn epoch_to_rfc3339(secs: u64) -> Option<String> {
    chrono::DateTime::from_timestamp(secs as i64, 0)
        .map(|d| d.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
}

/// Parse codex's human reset time ("... or try again at Oct 21st, 2026 3:04 PM." or
/// "... try again at 3:04 PM."), which codex renders in local time. Returns the RFC 3339
/// instant and whether the date was inferred (time-only form => today's local date).
pub fn parse_try_again_at(
    message: &str,
    now: chrono::DateTime<chrono::Local>,
) -> Option<(String, bool)> {
    use chrono::{NaiveDate, NaiveDateTime, NaiveTime, TimeZone};
    let lower = message.to_ascii_lowercase();
    let idx = lower.rfind("try again at ")? + "try again at ".len();
    let rest = message[idx..].trim().trim_end_matches('.').trim();
    let cleaned: String = rest
        .split_whitespace()
        .map(|w| {
            let w = w.trim_end_matches(',');
            let digits = w.trim_end_matches(|c: char| c.is_ascii_alphabetic());
            if !digits.is_empty()
                && digits.chars().all(|c| c.is_ascii_digit())
                && w.len() > digits.len()
                && !w.ends_with('M')
            {
                digits.to_string() // strip ordinal suffix: 21st -> 21
            } else {
                w.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    let (naive, inferred) =
        if let Ok(dt) = NaiveDateTime::parse_from_str(&cleaned, "%b %d %Y %I:%M %p") {
            (dt, false)
        } else if let Ok(t) = NaiveTime::parse_from_str(&cleaned, "%I:%M %p") {
            let date: NaiveDate = now.date_naive();
            (date.and_time(t), true)
        } else {
            return None;
        };
    let local = chrono::Local.from_local_datetime(&naive).single()?;
    Some((
        local
            .with_timezone(&chrono::Utc)
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        inferred,
    ))
}

fn reset_inference_warning(f: &Failure) -> Option<String> {
    if f.class != FailureClass::UsageLimit {
        return None;
    }
    match (&f.reset_at, parse_try_again_at(&f.message, chrono::Local::now())) {
        (Some(_), Some((_, true))) => Some("reset_at date inferred: codex reported a time-only 'try again at' (local time, today's date)".into()),
        (None, _) => Some("usage_limit without a parseable reset time in the native message".into()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn try_again_at_forms() {
        let now = chrono::Local::now();
        let (t, inferred) = parse_try_again_at(
            "You've hit your usage limit. Upgrade to Pro or try again at Oct 21st, 2026 3:04 PM.",
            now,
        )
        .unwrap();
        assert!(!inferred);
        assert!(t.starts_with("2026-10-2"), "{t}");
        let (_, inferred) =
            parse_try_again_at("You've hit your usage limit. Try again at 3:04 PM.", now).unwrap();
        assert!(inferred);
        assert!(parse_try_again_at("no time here", now).is_none());
    }

    #[test]
    fn classify_provider_safety_refusal() {
        let f = classify(
            "This content was flagged for possible cybersecurity risk. If this seems wrong, try rephrasing your request.",
            "stream",
        );
        assert_eq!(f.class, FailureClass::InvalidRequest);
        assert_eq!(f.native_code.as_deref(), Some("content_flagged"));
        assert!(!f.retryable);
    }

    #[test]
    fn classify_bodies() {
        let f = classify(
            r#"{"type":"error","status":400,"error":{"type":"invalid_request_error","message":"The 'x' model is not supported when using Codex with a ChatGPT account."}}"#,
            "stream",
        );
        assert_eq!(f.class, FailureClass::ModelUnavailable);
        assert_eq!(f.native_code.as_deref(), Some("invalid_request_error"));
        assert_eq!(
            classify(
                r#"{"status":429,"error":{"type":"rate_limit_error","message":"slow down"}}"#,
                "stream"
            )
            .class,
            FailureClass::RateLimit
        );
        let f = classify(
            r#"{"error":{"type":"usage_limit_reached","message":"limit","resets_at":1793082724}}"#,
            "stream",
        );
        assert_eq!(f.class, FailureClass::UsageLimit);
        assert_eq!(f.reset_at.as_deref(), Some("2026-10-27T06:32:04Z"));
        assert_eq!(
            classify("stream disconnected: 503 Service Unavailable", "stderr").class,
            FailureClass::Overloaded
        );
        assert_eq!(
            classify("something odd", "stderr").class,
            FailureClass::Unknown
        );
    }

    #[test]
    fn usage_is_disjoint() {
        let u = usage_from_native(
            &serde_json::json!({"input_tokens":61515,"cached_input_tokens":30592,"cache_write_input_tokens":0,"output_tokens":43,"reasoning_output_tokens":0}),
        );
        assert_eq!(u.input_tokens, Some(30923));
        assert_eq!(u.cache_read_tokens, Some(30592));
    }
    #[test]
    fn native_running_thread_rejection_is_busy_but_unrelated_locks_are_not() {
        // Codex thread-manager race refusals cannot be triggered deterministically by separate CLIs.
        for text in [
            "thread 11111111-2222-4333-8444-555555555555 is already running",
            "thread 11111111-2222-4333-8444-555555555555 is already running with a different rollout path",
            "diagnostic thread starting\nError: thread/resume: thread/resume failed: thread 11111111-2222-4333-8444-555555555555 is already running (code -32600)",
        ] {
            let failure = classify(text, "stream");
            assert_eq!(failure.native_code.as_deref(), Some("session_busy"));
            assert_eq!(failure.class, FailureClass::InvalidRequest);
            assert!(failure.retryable);
            assert!(failure.message.contains("Wait"));
            let failure = crate::app_server::failure_from_turn_error(
                &serde_json::json!({"message": text, "codexErrorInfo": "other"}), "stream",
            );
            assert_eq!(failure.native_code.as_deref(), Some("session_busy"));
            assert!(failure.retryable);
            assert!(failure.message.contains("Wait"));
        }
        for unrelated in [
            "database is locked",
            "app-server control socket is already in use at /tmp/codex.sock",
            "waiting for another process to finish refreshing MCP OAuth credentials",
            "thread pool is already running maintenance",
            "thread pool is already running",
        ] {
            assert_ne!(
                classify(unrelated, "stderr").native_code.as_deref(),
                Some("session_busy")
            );
        }
    }
}
