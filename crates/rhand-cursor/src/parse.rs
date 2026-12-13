//! Live parser for `cursor-agent -p --output-format stream-json`.
//!
//! Every shape below is DOC-DERIVED (https://cursor.com/docs/cli/reference/output-format.md,
//! fetched 2026-10-21) and has never been seen live on this machine; see
//! fixtures/cursor/README.md.
//!
//! - `system/init`: apiKeySource (`env|flag|login`), cwd, session_id, model (a display
//!   name such as "Claude 4 Sonnet": configured/selected, NOT served-model evidence),
//!   permissionMode.
//! - `user`: message.content[{type:text,text}] echo of the prompt.
//! - `assistant`: one complete message segment between tool calls. With
//!   `--stream-partial-output` only rows with `timestamp_ms` and no `model_call_id`
//!   are new text; the others duplicate it.
//! - `tool_call` started|completed: `call_id`, `tool_call` = one-key object
//!   (`readToolCall`, `writeToolCall`, or `function {name, arguments}`).
//! - `result`: terminal evidence. Only the success shape is documented. Success here =
//!   `is_error == false` AND `subtype == "success"`. There is NO usage or cost field.
//! - Failure: docs say the process exits non-zero, the stream may end without a
//!   terminal event, and the message goes to stderr (text format unknown).

use rhand_core::*;
use serde_json::Value;

/// Flag that switches assistant rows into delta/duplicate semantics.
pub const PARTIAL_FLAG: &str = "--stream-partial-output";

/// Classify free text (stderr tail or a non-success result message). Keywords come from
/// the documented messages ("Not authenticated", `--trust` guidance) plus conventional
/// wording; the real strings are unverified, so this only runs when no success evidence
/// exists and the raw message is always preserved.
pub fn classify_text(text: &str) -> Option<FailureClass> {
    use FailureClass::*;
    let l = text.to_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|n| l.contains(n));
    Some(
        if has(&[
            "not authenticated",
            "agent login",
            "invalid api key",
            "unauthorized",
        ]) {
            Auth
        } else if has(&["usage limit", "out of usage"]) {
            UsageLimit
        } else if has(&["rate limit", "too many requests", "429"]) {
            RateLimit
        } else if has(&["overloaded", "503", "529"]) {
            Overloaded
        } else if has(&["--trust", "workspace trust", "trust this workspace"]) {
            InvalidRequest
        } else if l.contains("model") && has(&["not found", "not available", "restrict"]) {
            ModelUnavailable
        } else if has(&["unknown option", "unknown argument", "unknown command"]) {
            InvalidRequest
        } else {
            return None;
        },
    )
}

fn failure_from_text(text: &str, source: &str) -> Option<Failure> {
    let class = classify_text(text)?;
    let message = text.trim().lines().last().unwrap_or("").to_string();
    let mut f = Failure::new(class, message, source);
    f.retryable = matches!(class, FailureClass::RateLimit | FailureClass::Overloaded);
    Some(f)
}

fn content_text(message: &Value) -> String {
    message
        .get("content")
        .and_then(Value::as_array)
        .map(|blocks| {
            blocks
                .iter()
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("")
        })
        .unwrap_or_default()
}

/// `tool_call` is a one-key object. `readToolCall` -> name `read`; `function` -> its
/// own `name` with `arguments` (a string; parsed to JSON when it is JSON).
fn tool_parts(tool_call: &Value) -> Option<(String, &Value, Value)> {
    let (key, body) = tool_call.as_object()?.iter().next()?;
    if key == "function" {
        let name = body
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("function")
            .to_string();
        let input = match body.get("arguments") {
            Some(Value::String(s)) => {
                serde_json::from_str(s).unwrap_or_else(|_| Value::String(s.clone()))
            }
            Some(v) => v.clone(),
            None => Value::Null,
        };
        return Some((name, body, input));
    }
    let name = key.strip_suffix("ToolCall").unwrap_or(key).to_string();
    Some((name, body, body.get("args").cloned().unwrap_or(Value::Null)))
}

#[derive(Default)]
pub struct CursorParser {
    partial: bool,
    session_id: Option<String>,
    billing_evidence: Option<String>,
    /// Complete assistant segments (non-partial mode only).
    segments: Vec<String>,
    result: Option<Value>,
    stderr_tail: Vec<String>,
    malformed: u64,
    warnings: Vec<String>,
}

impl CursorParser {
    pub fn new(req: &RunRequest) -> Self {
        CursorParser {
            partial: req.extra_args.iter().any(|a| a == PARTIAL_FLAG),
            // cursor-agent has no documented stdin/file prompt channel.
            warnings: vec![crate::PROMPT_ARGV_WARNING.to_string()],
            ..Default::default()
        }
    }

    fn on_record(&mut self, rec: &Value) -> Vec<EventKind> {
        if self.session_id.is_none() {
            self.session_id = rec
                .get("session_id")
                .and_then(Value::as_str)
                .map(String::from);
        }
        let ty = rec.get("type").and_then(Value::as_str).unwrap_or("");
        let sub = rec.get("subtype").and_then(Value::as_str).unwrap_or("");
        match (ty, sub) {
            ("system", "init") => {
                if let Some(src) = rec.get("apiKeySource").and_then(Value::as_str) {
                    self.billing_evidence = Some(format!("apiKeySource: {src}"));
                }
                vec![EventKind::SessionStarted {
                    native_session_id: rec
                        .get("session_id")
                        .and_then(Value::as_str)
                        .map(String::from),
                    model: rec.get("model").and_then(Value::as_str).map(String::from),
                    cwd: rec.get("cwd").and_then(Value::as_str).map(String::from),
                }]
            }
            ("user", _) => {
                let text = rec.get("message").map(content_text).unwrap_or_default();
                vec![EventKind::UserMessage { text }]
            }
            ("assistant", _) => {
                let text = rec.get("message").map(content_text).unwrap_or_default();
                if self.partial {
                    let delta =
                        rec.get("timestamp_ms").is_some() && rec.get("model_call_id").is_none();
                    return if delta {
                        vec![EventKind::TextDelta { text }]
                    } else {
                        vec![]
                    };
                }
                self.segments.push(text.clone());
                vec![EventKind::AssistantText { text }]
            }
            ("tool_call", "started") => {
                let call_id = rec.get("call_id").and_then(Value::as_str).map(String::from);
                match rec.get("tool_call").and_then(tool_parts) {
                    Some((name, _, input)) => vec![EventKind::ToolCall {
                        call_id,
                        name,
                        input,
                    }],
                    None => vec![EventKind::Unknown {
                        native_type: "tool_call/started".into(),
                    }],
                }
            }
            ("tool_call", "completed") => {
                let call_id = rec.get("call_id").and_then(Value::as_str).map(String::from);
                let Some((_, body, _)) = rec.get("tool_call").and_then(tool_parts) else {
                    return vec![EventKind::Unknown {
                        native_type: "tool_call/completed".into(),
                    }];
                };
                // Only `result.success` is documented. Any other result key is surfaced
                // verbatim as an error result rather than guessed at.
                match body.get("result") {
                    Some(res) => match res.get("success") {
                        Some(ok) => {
                            let output = match ok.get("content").and_then(Value::as_str) {
                                Some(c) => c.to_string(),
                                None => ok.to_string(),
                            };
                            vec![EventKind::ToolResult {
                                call_id,
                                output,
                                is_error: false,
                            }]
                        }
                        None => vec![EventKind::ToolResult {
                            call_id,
                            output: res.to_string(),
                            is_error: true,
                        }],
                    },
                    // e.g. `function` tools: completion carries no documented result.
                    None => vec![EventKind::Unknown {
                        native_type: "tool_call/completed(no result)".into(),
                    }],
                }
            }
            ("result", _) => {
                self.result = Some(rec.clone());
                if self.result_is_success(rec) {
                    vec![EventKind::TurnCompleted {}]
                } else {
                    vec![EventKind::Error {
                        failure: self.result_failure(rec),
                    }]
                }
            }
            (t, s) => {
                let native_type = if s.is_empty() {
                    t.to_string()
                } else {
                    format!("{t}/{s}")
                };
                vec![EventKind::Unknown { native_type }]
            }
        }
    }

    fn result_is_success(&self, rec: &Value) -> bool {
        rec.get("is_error").and_then(Value::as_bool) == Some(false)
            && rec.get("subtype").and_then(Value::as_str) == Some("success")
    }

    /// Failure for a non-success `result` row (shape undocumented: message from `result`).
    fn result_failure(&self, rec: &Value) -> Failure {
        let subtype = rec.get("subtype").and_then(Value::as_str).unwrap_or("");
        let message = rec
            .get("result")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_else(|| {
                format!(
                    "cursor result subtype={subtype:?} is_error={:?}",
                    rec.get("is_error")
                )
            });
        let mut f = failure_from_text(&message, "stream")
            .unwrap_or_else(|| Failure::new(FailureClass::Unknown, message.clone(), "stream"));
        f.message = message;
        if !subtype.is_empty() {
            f.native_code = Some(subtype.to_string());
        }
        f
    }
}

impl StreamParser for CursorParser {
    fn on_stdout(&mut self, line: &str) -> Vec<EventKind> {
        let line = line.trim();
        if line.is_empty() {
            return vec![];
        }
        match serde_json::from_str::<Value>(line) {
            Ok(rec) if rec.is_object() => self.on_record(&rec),
            _ => {
                self.malformed += 1;
                let snippet: String = line.chars().take(120).collect();
                vec![EventKind::Notice {
                    text: format!("non-JSON stdout line: {snippet}"),
                }]
            }
        }
    }

    fn on_stderr(&mut self, line: &str) -> Vec<EventKind> {
        self.stderr_tail.push(line.to_string());
        if self.stderr_tail.len() > 50 {
            self.stderr_tail.remove(0);
        }
        vec![]
    }

    fn finish(&mut self, exit: &ExitInfo) -> Outcome {
        if self.malformed > 0 {
            self.warnings.push(format!(
                "{} non-JSON stdout line(s) ignored",
                self.malformed
            ));
        }
        let mut out = Outcome {
            status: Status::Failed,
            final_text: None,
            structured_output: None,
            failure: None,
            native_session_id: self.session_id.clone(),
            // init.model is a display name of the selected model, not served evidence.
            served_model: None,
            selected_model: None,
            // The documented result carries no usage or cost: nothing is reported.
            usage: Usage::default(),
            billing_evidence: self.billing_evidence.clone(),
            warnings: self.warnings.clone(),
        };
        if let Some(rec) = self.result.clone() {
            if let Some(sid) = rec.get("session_id").and_then(Value::as_str) {
                out.native_session_id = Some(sid.to_string());
            }
            if !self.result_is_success(&rec) {
                out.failure = Some(self.result_failure(&rec));
                return out;
            }
            out.status = Status::Succeeded;
            let full = rec.get("result").and_then(Value::as_str).map(String::from);
            out.final_text = full.clone();
            // Native `result` glues every assistant segment together with no separator.
            // When it is exactly that concatenation (checked, not assumed), the real
            // final answer is the last segment, as in Cursor's own `text` format.
            if let (Some(full), Some(last)) = (&full, self.segments.last()) {
                if self.segments.len() > 1 && self.segments.concat() == *full {
                    out.final_text = Some(last.clone());
                    out.warnings.push(format!(
                        "final_text is the last of {} assistant segments; native result concatenates them without separators",
                        self.segments.len()
                    ));
                }
            }
            return out;
        }
        // No terminal evidence: exit code is not success evidence.
        let tail = if exit.stderr_tail.is_empty() {
            self.stderr_tail.join("\n")
        } else {
            exit.stderr_tail.clone()
        };
        let failure = failure_from_text(&tail, "stderr").unwrap_or_else(|| match exit.code {
            Some(0) => Failure::new(
                FailureClass::ProtocolError,
                "cursor-agent exited 0 without a terminal `result` event (no terminal success evidence)",
                "exit",
            ),
            code => {
                let last = tail.trim().lines().last().unwrap_or("").to_string();
                let mut f = Failure::new(
                    FailureClass::HarnessCrash,
                    format!("cursor-agent exited {code:?} (signal {:?}) without a `result` event. {last}", exit.signal),
                    "exit",
                );
                f.native_code = code.map(|c| c.to_string());
                f
            }
        });
        if !self.segments.is_empty() {
            out.warnings
                .push("partial assistant text was produced before the failure".into());
        }
        out.failure = Some(failure);
        out
    }
}
