//! Parser for `rhand __api` stdout (see lib.rs for the line protocol).
//! Anthropic Messages response: `{type:"message", model, content:[...], stop_reason, usage}`.
//! OpenAI chat completion: `{model, choices:[{message:{content}, finish_reason}], usage}`.
//! Success needs an Anthropic `stop_reason` or OpenAI `choices[0].finish_reason`,
//! plus structured output or text with at least one non-whitespace character.

use crate::child::{EXIT_CONFIG, OUTPUT_TOOL};
use rhand_core::*;
use serde_json::Value;
use std::collections::BTreeSet;

pub struct ApiParser {
    expects_schema: bool,
    key_env: Option<String>,
    tools_offered: Option<Vec<String>>,
    unoffered_tools: BTreeSet<String>,
    served_model: Option<String>,
    texts: Vec<String>,
    structured: Option<Value>,
    usage: Usage,
    terminal: Option<(&'static str, String)>,
    failure: Option<Failure>,
    warnings: Vec<String>,
}

impl ApiParser {
    pub fn new(expects_schema: bool) -> Self {
        ApiParser {
            expects_schema,
            key_env: None,
            tools_offered: None,
            unoffered_tools: BTreeSet::new(),
            served_model: None,
            texts: Vec::new(),
            structured: None,
            usage: Usage::default(),
            terminal: None,
            failure: None,
            warnings: Vec::new(),
        }
    }

    fn fail(&mut self, f: Failure) -> Vec<EventKind> {
        self.failure = Some(f.clone());
        vec![EventKind::Error { failure: f }]
    }

    fn record_tool_call(&mut self, name: Option<&str>) -> bool {
        let Some(name) = name.filter(|name| !name.trim().is_empty()) else {
            self.unoffered_tools.insert("tool call <unnamed>".into());
            return false;
        };
        let offered = self
            .tools_offered
            .as_deref()
            .unwrap_or_default()
            .iter()
            .any(|tool| tool == name);
        if !offered {
            self.unoffered_tools
                .insert(format!("tool call {:?}", truncate(name, 100)));
        }
        offered
    }

    fn record_server_usage(&mut self, usage: &Value, fields: &[&str]) {
        for &field in fields {
            if has_nonzero_count(&usage[field]) {
                self.unoffered_tools.insert(format!("usage.{field}"));
            }
        }
    }

    fn on_anthropic(&mut self, v: &Value) -> Vec<EventKind> {
        let mut ev = Vec::new();
        for block in v
            .get("content")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            match block.get("type").and_then(Value::as_str) {
                Some("text") => {
                    if let Some(t) = block.get("text").and_then(Value::as_str) {
                        self.texts.push(t.to_string());
                        ev.push(EventKind::AssistantText {
                            text: t.to_string(),
                        });
                    }
                }
                Some("thinking") => {
                    if let Some(t) = block.get("thinking").and_then(Value::as_str) {
                        ev.push(EventKind::Thinking {
                            text: t.to_string(),
                        });
                    }
                }
                Some("tool_use") => {
                    let name = block["name"].as_str();
                    if self.record_tool_call(name) && name == Some(OUTPUT_TOOL) {
                        self.structured = block.get("input").cloned();
                        continue;
                    }
                    ev.push(EventKind::Unknown {
                        native_type: "content.tool_use".into(),
                    });
                }
                Some(kind) if kind.ends_with("_tool_use") || kind.ends_with("_tool_result") => {
                    let kind = truncate(kind, 100);
                    let evidence = match block["name"].as_str() {
                        Some(name) => format!("content.{kind} {:?}", truncate(name, 100)),
                        None => format!("content.{kind}"),
                    };
                    self.unoffered_tools.insert(evidence);
                    ev.push(EventKind::Unknown {
                        native_type: format!("content.{kind}"),
                    });
                }
                Some(other) => ev.push(EventKind::Unknown {
                    native_type: format!("content.{other}"),
                }),
                None => ev.push(EventKind::Unknown {
                    native_type: "content.<untyped>".into(),
                }),
            }
        }
        if let Some(u) = v.get("usage") {
            self.record_server_usage(u, &["server_tool_use"]);
            self.usage = Usage {
                input_tokens: u64_at(u, "input_tokens"),
                output_tokens: u64_at(u, "output_tokens"),
                cache_read_tokens: u64_at(u, "cache_read_input_tokens"),
                cache_write_tokens: u64_at(u, "cache_creation_input_tokens"),
                ..Default::default()
            };
            ev.push(EventKind::Usage {
                usage: self.usage.clone(),
                delta: false,
            });
        }
        match v.get("stop_reason").and_then(Value::as_str) {
            Some(reason) => {
                self.terminal = Some(("stop_reason", reason.to_string()));
                if matches!(
                    reason,
                    "max_tokens" | "refusal" | "model_context_window_exceeded"
                ) {
                    self.warnings.push(format!(
                        "anthropic stop_reason={reason}: the answer may be truncated or refused"
                    ));
                }
                ev.push(EventKind::TurnCompleted {});
            }
            None => self
                .warnings
                .push("anthropic response had no stop_reason".into()),
        }
        ev
    }

    fn on_openai(&mut self, v: &Value) -> Vec<EventKind> {
        let mut ev = Vec::new();
        for field in ["citations", "search_results"] {
            if v[field]
                .as_array()
                .is_some_and(|entries| !entries.is_empty())
            {
                self.unoffered_tools.insert(field.into());
            }
        }
        for choice in elements(&v["choices"]) {
            let message = &choice["message"];
            for call in elements(&message["tool_calls"]) {
                let name = call["function"]["name"]
                    .as_str()
                    .or_else(|| call["custom"]["name"].as_str());
                self.record_tool_call(name);
            }
            if let Some(call) = message["function_call"].as_object() {
                self.record_tool_call(call.get("name").and_then(Value::as_str));
            }
            for annotation in elements(&message["annotations"]) {
                let kind = annotation["type"].as_str().unwrap_or("<untyped>");
                self.unoffered_tools
                    .insert(format!("annotation {:?}", truncate(kind, 100)));
            }
        }
        let choice = v.pointer("/choices/0");
        if let Some(msg) = choice.and_then(|c| c.get("message")) {
            // DeepSeek reasoning models return `reasoning_content`; OpenRouter `reasoning`.
            for key in ["reasoning_content", "reasoning"] {
                if let Some(t) = msg
                    .get(key)
                    .and_then(Value::as_str)
                    .filter(|t| !t.is_empty())
                {
                    ev.push(EventKind::Thinking {
                        text: t.to_string(),
                    });
                }
            }
            if let Some(t) = msg.get("content").and_then(Value::as_str) {
                self.texts.push(t.to_string());
                ev.push(EventKind::AssistantText {
                    text: t.to_string(),
                });
            }
        }
        if let Some(u) = v.get("usage") {
            self.record_server_usage(
                u,
                &[
                    "server_tool_use",
                    "server_tool_use_details",
                    "web_search_requests",
                ],
            );
            // OpenAI prompt_tokens INCLUDES cached tokens; rhand classes are disjoint (as in
            // rhand-codex): input = uncached remainder, cache_read = cached part.
            let prompt = u64_at(u, "prompt_tokens");
            let cached = u
                .pointer("/prompt_tokens_details/cached_tokens")
                .and_then(Value::as_u64);
            self.usage = Usage {
                input_tokens: prompt.map(|p| p.saturating_sub(cached.unwrap_or(0))),
                output_tokens: u64_at(u, "completion_tokens"),
                cache_read_tokens: cached,
                reasoning_tokens: u
                    .pointer("/completion_tokens_details/reasoning_tokens")
                    .and_then(Value::as_u64),
                // OpenRouter reports native cost when usage accounting is on.
                cost_usd: u.get("cost").and_then(Value::as_f64),
                cost_source: u
                    .get("cost")
                    .and_then(Value::as_f64)
                    .map(|_| "native_reported".into()),
                ..Default::default()
            };
            ev.push(EventKind::Usage {
                usage: self.usage.clone(),
                delta: false,
            });
        }
        match choice
            .and_then(|c| c.get("finish_reason"))
            .and_then(Value::as_str)
        {
            Some(reason) => {
                self.terminal = Some(("finish_reason", reason.to_string()));
                if matches!(reason, "length" | "content_filter") {
                    self.warnings.push(format!(
                        "openai finish_reason={reason}: the answer may be truncated or filtered"
                    ));
                }
                ev.push(EventKind::TurnCompleted {});
            }
            None => self
                .warnings
                .push("openai-wire response had no choices[0].finish_reason".into()),
        }
        ev
    }
}

fn elements(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

fn has_nonzero_count(value: &Value) -> bool {
    match value {
        Value::Number(number) => number.as_f64().is_some_and(|count| count != 0.0),
        Value::Array(values) => values.iter().any(has_nonzero_count),
        Value::Object(fields) => fields.values().any(has_nonzero_count),
        _ => false,
    }
}

fn u64_at(v: &Value, k: &str) -> Option<u64> {
    v.get(k).and_then(Value::as_u64)
}

/// Pull a human message out of a provider error body (anthropic `{error:{type,message}}`,
/// openai `{error:{message,code,type}}`, or a plain string).
fn error_message(body: &Value) -> String {
    let err = body.get("error").unwrap_or(body);
    err.get("message")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| err.as_str().map(str::to_string))
        .unwrap_or_else(|| body.to_string())
}

/// Context overflow needs a context/prompt-size phrase. A bare "too long" is not enough:
/// providers say it about tool names, descriptions, strings and URLs too (negative list).
fn is_context_overflow(hay: &str) -> bool {
    const POSITIVE: &[&str] = &[
        "context length",
        "context_length",
        "maximum context",
        "context window",
        "prompt is too long",
        "input is too long",
        "prompt too long",
        "too many tokens",
        "reduce the length of the messages",
    ];
    const NEGATIVE: &[&str] = &[
        "tool name",
        "function name",
        "name too long",
        "name is too long",
        "description is too long",
        "string too long",
        "string is too long",
        "url is too long",
        "header too long",
    ];
    POSITIVE.iter().any(|p| hay.contains(p)) && !NEGATIVE.iter().any(|n| hay.contains(n))
}

/// Type an HTTP error from native evidence: status + body text.
pub fn classify_http(status: u64, body: &Value, retry_after: Option<&str>) -> Failure {
    let msg = error_message(body);
    let hay = format!("{} {}", msg, body).to_ascii_lowercase();
    let quota = [
        "quota",
        "insufficient balance",
        "insufficient_quota",
        "credit",
        "billing",
    ]
    .iter()
    .any(|p| hay.contains(p));
    let context = is_context_overflow(&hay);
    let (class, retryable) = match status {
        401 | 403 => (FailureClass::Auth, false),
        402 => (FailureClass::UsageLimit, false),
        429 if quota => (FailureClass::UsageLimit, false),
        429 => (FailureClass::RateLimit, true),
        404 => (FailureClass::ModelUnavailable, false),
        400 | 413 | 422 if context => (FailureClass::ContextOverflow, false),
        400 | 413 | 422 => (FailureClass::InvalidRequest, false),
        500..=599 => (FailureClass::Overloaded, true),
        _ => (FailureClass::Unknown, false),
    };
    let mut message = format!("HTTP {status}: {msg}");
    if let Some(ra) = retry_after {
        message.push_str(&format!(" (retry-after: {ra})"));
    }
    if class == FailureClass::Auth {
        message.push_str(
            " -- check the API key the route sets (RHAND_API_KEY / the wire's standard key var)",
        );
    }
    let mut f = Failure::new(class, message, "stream");
    f.retryable = retryable;
    // Nested provider shape `{error:{type|code}}`, or the flat `{type,message,code}` summary
    // rhand-api's child writes for redacted 401/403 bodies.
    let err = body.get("error").filter(|e| e.is_object()).unwrap_or(body);
    f.native_code = Some(
        err.get("type")
            .or_else(|| err.get("code"))
            .and_then(|c| {
                c.as_str()
                    .map(str::to_string)
                    .or_else(|| c.as_u64().map(|n| n.to_string()))
            })
            .unwrap_or_else(|| status.to_string()),
    );
    f
}

impl StreamParser for ApiParser {
    fn on_stdout(&mut self, line: &str) -> Vec<EventKind> {
        let line = line.trim();
        if line.is_empty() {
            return Vec::new();
        }
        let v: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => {
                return vec![EventKind::Notice {
                    text: format!("malformed api child line: {}", truncate(line, 200)),
                }]
            }
        };
        // The child's first metadata record is authoritative. A provider reply cannot replace it.
        if self.tools_offered.is_none() {
            if let Some(meta) = v.get("rhand_api_meta") {
                self.tools_offered = Some(
                    elements(&meta["tools_offered"])
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect(),
                );
                self.key_env = meta
                    .get("key_env")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let wire = meta.get("wire").and_then(Value::as_str).unwrap_or("?");
                let url = meta.get("url").and_then(Value::as_str).unwrap_or("?");
                return vec![EventKind::Notice {
                    text: format!("api call: wire={wire} POST {url}"),
                }];
            }
        }
        if let Some(err) = v.get("rhand_api_error") {
            let f = if let Some(c) = err.get("config").and_then(Value::as_str) {
                let class = if c.contains("missing API key") {
                    FailureClass::Auth
                } else {
                    FailureClass::InvalidRequest
                };
                Failure::new(class, c, "stream")
            } else if let Some(status) = err.get("status").and_then(Value::as_u64) {
                if (200..300).contains(&status) {
                    Failure::new(
                        FailureClass::ProtocolError,
                        format!(
                            "HTTP {status} but the body was not JSON: {}",
                            truncate(&err.to_string(), 300)
                        ),
                        "stream",
                    )
                } else {
                    let body = err.get("body").cloned().unwrap_or(Value::Null);
                    classify_http(
                        status,
                        &body,
                        err.get("retry_after").and_then(Value::as_str),
                    )
                }
            } else {
                let t = err
                    .get("transport")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown transport error");
                let mut f = Failure::new(
                    FailureClass::Overloaded,
                    format!("transport error (no HTTP response): {t}"),
                    "stream",
                );
                f.retryable = true;
                f
            };
            return self.fail(f);
        }
        if let Some(m) = v.get("model").and_then(Value::as_str) {
            self.served_model = Some(m.to_string());
        }
        // Some OpenAI-compatible servers (e.g. OpenRouter) return HTTP 200 with an error body.
        if v.get("error").is_some() && v.get("choices").is_none() && v.get("content").is_none() {
            let status = v
                .pointer("/error/code")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let mut f = classify_http(status, &v, None);
            if status == 0 {
                f.message = format!(
                    "provider returned an error body with HTTP 2xx: {}",
                    error_message(&v)
                );
            }
            return self.fail(f);
        }
        if v.get("choices").is_some() {
            self.on_openai(&v)
        } else if v.get("type").and_then(Value::as_str) == Some("message")
            || v.get("stop_reason").is_some()
        {
            self.on_anthropic(&v)
        } else {
            vec![EventKind::Unknown {
                native_type: v
                    .get("object")
                    .or_else(|| v.get("type"))
                    .and_then(Value::as_str)
                    .unwrap_or("<untyped>")
                    .to_string(),
            }]
        }
    }

    fn finish(&mut self, exit: &ExitInfo) -> Outcome {
        let mut out = Outcome::failed(Failure::new(FailureClass::Unknown, "", "adapter"));
        out.served_model = self.served_model.clone();
        out.usage = self.usage.clone();
        out.billing_evidence = self.key_env.as_ref().map(|k| {
            if k == "RHAND_API_KEY" {
                format!("api key from {k}")
            } else {
                format!("metered api key from {k}")
            }
        });
        out.warnings = std::mem::take(&mut self.warnings);
        if let Some(f) = self.failure.clone() {
            out.failure = Some(f);
            return out;
        }
        if let Some((field, reason)) = &self.terminal {
            let text = self.texts.join("");
            if let Some(s) = self.structured.clone() {
                // anthropic forced-tool answer: the tool input IS the answer; final_text is
                // its compact JSON serialization (no other text exists).
                out.final_text = Some(if text.is_empty() { s.to_string() } else { text });
                out.structured_output = Some(s);
            } else {
                out.final_text = (!self.texts.is_empty()).then_some(text);
                if self.expects_schema {
                    match out
                        .final_text
                        .as_deref()
                        .map(|t| serde_json::from_str::<Value>(t.trim()))
                    {
                        Some(Ok(v)) => out.structured_output = Some(v),
                        _ => out.warnings.push(
                            "output_schema was requested but the answer is not valid JSON".into(),
                        ),
                    }
                }
            }
            let seen = self
                .unoffered_tools
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(", ");
            if out.structured_output.is_none()
                && out
                    .final_text
                    .as_deref()
                    .is_none_or(|text| text.trim().is_empty())
            {
                let detail =
                    if matches!(reason.as_str(), "tool_use" | "tool_calls" | "function_call") {
                        " The provider reported only a tool call."
                    } else {
                        ""
                    };
                let mut failure = Failure::new(
                    FailureClass::ProtocolError,
                    format!(
                        "API reply completed with no usable output ({field}={reason:?}).{detail}"
                    ),
                    "stream",
                );
                failure.native_code = Some("empty_reply".into());
                if !seen.is_empty() {
                    failure
                        .message
                        .push_str(&format!(" Also saw unoffered tool activity: {seen}."));
                }
                out.failure = Some(failure);
                out.final_text = None;
            } else if !seen.is_empty() {
                let mut failure = Failure::new(
                    FailureClass::ProtocolError,
                    format!("API reply reported tools the request did not offer ({seen})."),
                    "stream",
                );
                failure.native_code = Some("unoffered_tool_use".into());
                out.failure = Some(failure);
            } else {
                out.status = Status::Succeeded;
                out.failure = None;
            }
            return out;
        }
        out.failure = Some(match exit.code {
            Some(0) => Failure::new(FailureClass::ProtocolError, "rhand __api exited 0 without a provider response carrying stop_reason/finish_reason (no terminal success evidence)", "exit"),
            Some(EXIT_CONFIG) => Failure::new(FailureClass::InvalidRequest, format!("rhand __api config error without a typed line; stderr: {}", truncate(exit.stderr_tail.trim(), 300)), "exit"),
            code => Failure::new(
                FailureClass::HarnessCrash,
                format!("rhand __api exited (code {code:?}, signal {:?}) without a typed error; stderr: {}", exit.signal, truncate(exit.stderr_tail.trim(), 300)),
                "exit",
            ),
        });
        out
    }
}

fn truncate(s: &str, n: usize) -> String {
    if s.len() <= n {
        return s.to_string();
    }
    let mut end = n;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &s[..end])
}

#[cfg(test)]
mod overflow_tests {
    use super::*;
    use serde_json::json;

    fn class(status: u64, msg: &str) -> FailureClass {
        classify_http(
            status,
            &json!({"error": {"type": "invalid_request_error", "message": msg}}),
            None,
        )
        .class
    }

    #[test]
    fn flat_redacted_auth_summary_keeps_the_provider_code() {
        let flat = serde_json::json!({"type": "authentication_error", "message": "authentication failed (401)"});
        let f = classify_http(401, &flat, None);
        assert_eq!(f.class, FailureClass::Auth);
        assert_eq!(f.native_code.as_deref(), Some("authentication_error"));
        let code_only = serde_json::json!({"message": "authentication failed (401)", "code": "invalid_api_key"});
        assert_eq!(
            classify_http(401, &code_only, None).native_code.as_deref(),
            Some("invalid_api_key")
        );
        let bare = serde_json::json!({"message": "authentication failed (403)"});
        assert_eq!(
            classify_http(403, &bare, None).native_code.as_deref(),
            Some("403")
        );
        let nested = serde_json::json!({"type": "error", "error": {"type": "permission_error", "message": "no"}});
        assert_eq!(
            classify_http(403, &nested, None).native_code.as_deref(),
            Some("permission_error")
        );
    }

    #[test]
    fn context_overflow_needs_a_context_phrase_and_respects_the_negative_list() {
        assert_eq!(
            class(400, "prompt is too long: 210000 tokens > 200000 maximum"),
            FailureClass::ContextOverflow
        );
        assert_eq!(
            class(400, "This model's maximum context length is 128000 tokens."),
            FailureClass::ContextOverflow
        );
        assert_eq!(
            class(413, "input is too long for requested model"),
            FailureClass::ContextOverflow
        );
        // Not overflow: a bare "too long" about something else.
        assert_eq!(
            class(
                400,
                "tools.0.name: String should have at most 64 characters (tool name too long)"
            ),
            FailureClass::InvalidRequest
        );
        assert_eq!(
            class(400, "messages.0.content: string too long"),
            FailureClass::InvalidRequest
        );
        assert_eq!(class(400, "value too long"), FailureClass::InvalidRequest);
    }
}
