//! Live parser for `gemini -p "" -o stream-json` (gemini 0.42.0).
//!
//! Native record types (from the 0.42.0 bundle, `JsonStreamEventType`):
//!   init{timestamp, session_id, model}
//!   message{timestamp, role: "user"|"assistant", content, delta?}
//!   tool_use{timestamp, tool_name, tool_id, parameters}
//!   tool_result{timestamp, tool_id, status: "success"|"error", output?, error?{type, message}}
//!   error{timestamp, severity: "warning"|"error", message}          (nonterminal)
//!   result{timestamp, status: "success"|"error", error?{type, message}, stats}  (terminal)
//! Terminal success evidence = a `result` record with `status: "success"`.

use rhand_core::*;
use serde_json::Value;

const STDERR_KEEP: usize = 200;

#[derive(Default)]
pub struct GeminiParser {
    session_id: Option<String>,
    /// Assistant text since the last tool call (the "final answer" segment).
    segment: String,
    /// Last nonempty segment before a tool call (gemini's own JSON-mode fallback).
    pre_tool_text: String,
    /// Delta text not yet flushed as a complete AssistantText block.
    pending_block: String,
    success: bool,
    result_failure: Option<Failure>,
    stream_error: Option<Failure>,
    served_model: Option<String>,
    usage: Usage,
    warnings: Vec<String>,
    stderr: Vec<String>,
}

impl GeminiParser {
    pub fn new() -> Self {
        Self::default()
    }

    fn flush_block(&mut self, out: &mut Vec<EventKind>) {
        if !self.pending_block.is_empty() {
            out.push(EventKind::AssistantText {
                text: std::mem::take(&mut self.pending_block),
            });
        }
    }

    fn on_stats(&mut self, stats: &Value, out: &mut Vec<EventKind>) {
        let u = |k: &str| stats.get(k).and_then(Value::as_u64);
        // `input` = prompt - cached (uncached input); `input_tokens` = full prompt.
        let usage = Usage {
            input_tokens: u("input").or_else(|| u("input_tokens")),
            output_tokens: u("output_tokens"),
            cache_read_tokens: u("cached"),
            ..Default::default()
        };
        if let Some(models) = stats.get("models").and_then(Value::as_object) {
            let mut ranked: Vec<(&String, u64)> = models
                .iter()
                .map(|(name, m)| {
                    (
                        name,
                        m.get("total_tokens").and_then(Value::as_u64).unwrap_or(0),
                    )
                })
                .collect();
            ranked.sort_by_key(|r| std::cmp::Reverse(r.1));
            if let Some((top, _)) = ranked.first() {
                self.served_model = Some((*top).clone());
            }
            if ranked.len() > 1 {
                let names: Vec<&str> = ranked.iter().map(|(n, _)| n.as_str()).collect();
                self.warnings.push(format!(
                    "gemini reported several models in stats.models ({}); served_model is the one with the most tokens",
                    names.join(", ")
                ));
            }
        }
        if usage != Usage::default() {
            self.usage = usage.clone();
            out.push(EventKind::Usage {
                usage,
                delta: false,
            });
        }
    }
}

fn str_of<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str)
}

impl StreamParser for GeminiParser {
    fn on_stdout(&mut self, line: &str) -> Vec<EventKind> {
        let line = line.trim();
        if line.is_empty() {
            return Vec::new();
        }
        let v: Value = match serde_json::from_str(line) {
            Ok(v @ Value::Object(_)) => v,
            _ => {
                let snippet: String = line.chars().take(200).collect();
                return vec![EventKind::Notice {
                    text: format!("non-JSON stdout line from gemini: {snippet}"),
                }];
            }
        };
        let mut out = Vec::new();
        match str_of(&v, "type").unwrap_or("") {
            "init" => {
                self.session_id = str_of(&v, "session_id").map(String::from);
                out.push(EventKind::SessionStarted {
                    native_session_id: self.session_id.clone(),
                    // The configured model (may be an alias such as "auto"); served
                    // model comes from result.stats.models.
                    model: str_of(&v, "model").map(String::from),
                    cwd: None,
                });
            }
            "message" => {
                let text = str_of(&v, "content").unwrap_or("").to_string();
                match str_of(&v, "role") {
                    Some("user") => out.push(EventKind::UserMessage { text }),
                    Some("assistant") => {
                        self.segment.push_str(&text);
                        if v.get("delta").and_then(Value::as_bool).unwrap_or(false) {
                            self.pending_block.push_str(&text);
                            out.push(EventKind::TextDelta { text });
                        } else {
                            self.flush_block(&mut out);
                            out.push(EventKind::AssistantText { text });
                        }
                    }
                    other => out.push(EventKind::Unknown {
                        native_type: format!("message/{}", other.unwrap_or("?")),
                    }),
                }
            }
            "tool_use" => {
                self.flush_block(&mut out);
                if !self.segment.is_empty() {
                    self.pre_tool_text = std::mem::take(&mut self.segment);
                }
                out.push(EventKind::ToolCall {
                    call_id: str_of(&v, "tool_id").map(String::from),
                    name: str_of(&v, "tool_name").unwrap_or("?").to_string(),
                    input: v.get("parameters").cloned().unwrap_or(Value::Null),
                });
            }
            "tool_result" => {
                let is_error = str_of(&v, "status") == Some("error");
                let output = str_of(&v, "output")
                    .map(String::from)
                    .or_else(|| {
                        v.get("error")
                            .and_then(|e| str_of(e, "message"))
                            .map(String::from)
                    })
                    .unwrap_or_default();
                out.push(EventKind::ToolResult {
                    call_id: str_of(&v, "tool_id").map(String::from),
                    output,
                    is_error,
                });
            }
            "error" => {
                let msg = str_of(&v, "message").unwrap_or("").to_string();
                if str_of(&v, "severity") == Some("error") {
                    let f = classify(&msg, None, "stream");
                    self.stream_error = Some(f.clone());
                    out.push(EventKind::Error { failure: f });
                } else {
                    self.warnings.push(msg.clone());
                    out.push(EventKind::Notice { text: msg });
                }
            }
            "result" => {
                self.flush_block(&mut out);
                if let Some(stats) = v.get("stats") {
                    self.on_stats(stats, &mut out);
                }
                if str_of(&v, "status") == Some("success") {
                    self.success = true;
                    out.push(EventKind::TurnCompleted {});
                } else {
                    let err = v.get("error");
                    let msg = err
                        .and_then(|e| str_of(e, "message"))
                        .unwrap_or("gemini result status was not success");
                    let ty = err.and_then(|e| str_of(e, "type"));
                    let f = classify(msg, ty, "stream");
                    self.result_failure = Some(f.clone());
                    out.push(EventKind::Error { failure: f });
                }
            }
            other => out.push(EventKind::Unknown {
                native_type: other.to_string(),
            }),
        }
        out
    }

    fn on_stderr(&mut self, line: &str) -> Vec<EventKind> {
        self.stderr.push(line.to_string());
        if self.stderr.len() > STDERR_KEEP {
            self.stderr.remove(0);
        }
        Vec::new()
    }

    fn finish(&mut self, exit: &ExitInfo) -> Outcome {
        let final_text = if !self.segment.is_empty() {
            self.segment.clone()
        } else {
            self.pre_tool_text.clone()
        };
        let mut outcome = Outcome {
            status: Status::Failed,
            final_text: (!final_text.is_empty()).then_some(final_text),
            structured_output: None,
            failure: None,
            native_session_id: self.session_id.clone(),
            served_model: self.served_model.clone(),
            selected_model: None,
            usage: self.usage.clone(),
            billing_evidence: None,
            warnings: self.warnings.clone(),
        };
        if self.success {
            outcome.status = Status::Succeeded;
            if let Some(f) = &self.stream_error {
                outcome.warnings.push(format!(
                    "nonterminal gemini error before success: {}",
                    f.message
                ));
            }
            return outcome;
        }
        let stderr_tail = if exit.stderr_tail.is_empty() {
            self.stderr.join("\n")
        } else {
            exit.stderr_tail.clone()
        };
        outcome.failure = Some(
            self.result_failure
                .clone()
                .or_else(|| self.stream_error.clone())
                .or_else(|| classify_stderr(&stderr_tail))
                .unwrap_or_else(|| exit_failure(exit)),
        );
        outcome
    }
}

fn exit_failure(exit: &ExitInfo) -> Failure {
    match (exit.code, exit.signal) {
        (Some(0), _) => Failure::new(
            FailureClass::ProtocolError,
            "gemini exited 0 without a terminal `result` record (stream-json); no success evidence",
            "exit",
        ),
        (code, signal) => {
            let mut f = Failure::new(
                FailureClass::HarnessCrash,
                format!("gemini exited abnormally (code {code:?}, signal {signal:?}) without a typed error"),
                "exit",
            );
            f.native_code = code.map(|c| c.to_string());
            f
        }
    }
}

/// Type a failure from stderr text, if any known pattern matches.
pub fn classify_stderr(stderr: &str) -> Option<Failure> {
    if stderr.trim().is_empty() {
        return None;
    }
    let f = classify(stderr, None, "stderr");
    if f.class == FailureClass::Unknown {
        return None;
    }
    // Keep the most informative line as the message, not a whole stack trace.
    let mut lines = stderr.lines().filter(|l| {
        let l = l.trim_start();
        !l.starts_with("at ") && !l.is_empty() && !l.starts_with("Ripgrep is not available")
    });
    let line = lines
        .clone()
        .find(|line| classify(line, None, "stderr").class == f.class)
        .or_else(|| lines.next())
        .unwrap_or("")
        .trim();
    Some(Failure {
        message: line.chars().take(500).collect(),
        ..f
    })
}

/// Map gemini error text (+ optional native error type name) to a typed failure.
pub fn classify(message: &str, native_type: Option<&str>, source: &str) -> Failure {
    let ty = native_type.unwrap_or("");
    let hay = format!("{ty} {message}");
    let low = hay.to_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|n| low.contains(&n.to_lowercase()));

    let (class, retryable) = if has(&["FatalCancellationError", "operation cancelled"]) {
        (FailureClass::Cancelled, false)
    } else if has(&[
        "TerminalQuotaError",
        "per day",
        "perday",
        "per week",
        "perweek",
        "exhausted your daily quota",
        "INSUFFICIENT_G1_CREDITS",
    ]) {
        (FailureClass::UsageLimit, false)
    } else if has(&[
        "RetryableQuotaError",
        "RESOURCE_EXHAUSTED",
        "rate limit",
        "rate-limit",
        "status: 429",
        "code\": 429",
        "quota exceeded",
        "too many requests",
    ]) {
        (FailureClass::RateLimit, true)
    } else if has(&[
        "overloaded",
        "status: unavailable",
        "\"unavailable\"",
        "503",
        "status: internal",
        "500 internal",
    ]) {
        (FailureClass::Overloaded, true)
    } else if has(&[
        "FatalAuthenticationError",
        "IneligibleTierError",
        "error authenticating",
        "unauthenticated",
        "api key not valid",
        "permission_denied",
        "please set an auth method",
        "login required",
    ]) {
        (FailureClass::Auth, false)
    } else if has(&[
        "ModelNotFoundError",
        "model not found",
        "is not found for api version",
        "models/",
    ]) && has(&["not found", "notfound"])
    {
        (FailureClass::ModelUnavailable, false)
    } else if has(&[
        "exceeds the maximum number of tokens",
        "context window",
        "input token count",
        "token limit",
    ]) {
        (FailureClass::ContextOverflow, false)
    } else if has(&[
        "FatalInputError",
        "FatalConfigError",
        "FatalUntrustedWorkspaceError",
        "invalid_argument",
        "invalid values:",
        "unknown argument",
        "not running in a trusted directory",
    ]) {
        (FailureClass::InvalidRequest, false)
    } else {
        (FailureClass::Unknown, false)
    };

    let mut f = Failure::new(
        class,
        message.trim().chars().take(2000).collect::<String>(),
        source,
    );
    f.retryable = retryable;
    if !ty.is_empty() {
        f.native_code = Some(ty.to_string());
    }
    if matches!(class, FailureClass::UsageLimit | FailureClass::RateLimit) {
        f.reset_at = retry_delay_secs(message).map(|s| {
            (chrono::Utc::now() + chrono::Duration::seconds(s as i64))
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        });
    }
    f
}

/// Parse a native retry hint: `"retryDelay": "45s"` or `retry in 45s` / `45.3s`.
fn retry_delay_secs(msg: &str) -> Option<u64> {
    let low = msg.to_lowercase();
    for key in ["\"retrydelay\": \"", "\"retrydelay\":\"", "retry in "] {
        if let Some(i) = low.find(key) {
            let rest = &low[i + key.len()..];
            let num: String = rest
                .chars()
                .take_while(|c| c.is_ascii_digit() || *c == '.')
                .collect();
            if let Ok(n) = num.parse::<f64>() {
                if rest[num.len()..].starts_with('s') {
                    return Some(n.ceil() as u64);
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_maps_known_native_errors() {
        let c = |m: &str, t: Option<&str>| classify(m, t, "stream").class;
        assert_eq!(c("Quota exceeded for quota metric 'Gemini 2.5 Pro Requests' and limit 'Gemini 2.5 Pro Requests per day per user per tier'", None), FailureClass::UsageLimit);
        assert_eq!(
            c(
                "[API Error: Resource has been exhausted (Status: RESOURCE_EXHAUSTED)]",
                None
            ),
            FailureClass::RateLimit
        );
        assert_eq!(c("[API Error: The model is overloaded. Please try again later. (Status: UNAVAILABLE)]", None), FailureClass::Overloaded);
        assert_eq!(
            c(
                "This client is no longer supported",
                Some("IneligibleTierError")
            ),
            FailureClass::Auth
        );
        assert_eq!(
            c(
                "models/gemini-bogus is not found for API version v1beta",
                Some("ModelNotFoundError")
            ),
            FailureClass::ModelUnavailable
        );
        assert_eq!(
            c(
                "Gemini CLI is not running in a trusted directory.",
                Some("FatalUntrustedWorkspaceError")
            ),
            FailureClass::InvalidRequest
        );
        assert_eq!(c("something odd", None), FailureClass::Unknown);
    }

    #[test]
    fn retry_delay_becomes_reset_at_only_when_reported() {
        let f = classify(
            r#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","details":[{"retryDelay": "45s"}]}}"#,
            None,
            "stream",
        );
        assert_eq!(f.class, FailureClass::RateLimit);
        assert!(f.retryable && f.reset_at.is_some());
        let f = classify("Quota exceeded ... per day per user", None, "stream");
        assert_eq!(f.reset_at, None);
    }
}
