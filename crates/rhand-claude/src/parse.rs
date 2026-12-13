//! Live parser for `claude -p --output-format stream-json --verbose`.
//!
//! Native shapes (verified on Claude Code 2.1.308, see fixtures/claude/README.md):
//! - `system/init`: session_id, model (the *configured* model, echoed even when it
//!   does not exist), cwd, permissionMode, apiKeySource.
//! - `system/hook_started|hook_response` (user hooks fire in -p mode),
//!   `system/thinking_tokens` (progress), `system/api_retry` (retry evidence).
//! - `assistant`: message.content blocks (text / thinking / tool_use), message.model.
//!   A provider error is an assistant row with model `<synthetic>`,
//!   `is_api_error_message: true`, `error: <kind>`, `api_error_status: <http>`.
//! - `user`: tool_result blocks.
//! - `rate_limit_event`: rate_limit_info {status, resetsAt (epoch s), rateLimitType}.
//! - `result`: the terminal evidence. NOTE: an API failure still has
//!   `subtype: "success"` with `is_error: true` and `terminal_reason: "api_error"`,
//!   so success = `is_error == false` AND `subtype == "success"`. The result line
//!   is not always the last line (a trailing hook_response may follow).

use rhand_core::*;
use serde_json::Value;

/// Typed failure from a native API-error kind, HTTP status, message text and the
/// latest rate-limit info the stream reported.
pub fn classify_api_error(
    kind: Option<&str>,
    status: Option<i64>,
    message: &str,
    rate_limit: Option<&Value>,
    source: &str,
) -> Failure {
    use FailureClass::*;
    let rejected = rate_limit
        .and_then(|r| r.get("status"))
        .and_then(Value::as_str)
        == Some("rejected");
    let lower = message.to_lowercase();
    let (class, retryable) = match kind {
        Some("rate_limit") if rejected => (UsageLimit, false),
        Some("rate_limit") => (RateLimit, true),
        Some("authentication_failed") => (Auth, false),
        Some("server_error") => (Overloaded, true),
        Some("overloaded") => (Overloaded, true),
        Some("model_not_found") => (ModelUnavailable, false),
        Some("invalid_request") if is_context_overflow(&lower) => (ContextOverflow, false),
        Some("invalid_request") => (InvalidRequest, false),
        _ if is_context_overflow(&lower) => (ContextOverflow, false),
        _ => match status {
            Some(401) | Some(403) => (Auth, false),
            Some(404) => (ModelUnavailable, false),
            Some(429) if rejected => (UsageLimit, false),
            Some(429) => (RateLimit, true),
            Some(s) if s >= 500 => (Overloaded, true),
            Some(s) if (400..500).contains(&s) => (InvalidRequest, false),
            _ if rejected => (UsageLimit, false),
            _ => (Unknown, false),
        },
    };
    let mut f = Failure::new(class, message.to_string(), source);
    f.retryable = retryable;
    f.native_code = match (kind, status) {
        (Some(k), Some(s)) => Some(format!("{k}/{s}")),
        (Some(k), None) => Some(k.to_string()),
        (None, Some(s)) => Some(s.to_string()),
        (None, None) => None,
    };
    if class == ContextOverflow {
        f.native_code = Some("context_exhausted".into());
    }
    if matches!(class, UsageLimit | RateLimit) {
        f.reset_at = rate_limit
            .and_then(|r| r.get("resetsAt"))
            .and_then(epoch_to_rfc3339);
    }
    f
}

fn is_context_overflow(lower: &str) -> bool {
    lower.contains("prompt is too long")
        || lower.contains("context window")
        || lower.contains("context length")
}

pub fn epoch_to_rfc3339(v: &Value) -> Option<String> {
    let secs = v.as_i64().or_else(|| v.as_f64().map(|f| f as i64))?;
    chrono::DateTime::from_timestamp(secs, 0)
        .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
}

/// Text of a message content (string or array of text blocks).
pub fn content_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|b| match b {
                Value::String(s) => Some(s.as_str()),
                _ => b.get("text").and_then(Value::as_str),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Is this assistant record a synthetic API-error row? (stream: snake_case,
/// transcript: camelCase)
pub fn is_api_error_row(rec: &Value) -> bool {
    let flagged = rec
        .get("is_api_error_message")
        .or_else(|| rec.get("isApiErrorMessage"))
        .and_then(Value::as_bool);
    flagged == Some(true)
        || (rec.pointer("/message/model").and_then(Value::as_str) == Some("<synthetic>")
            && rec.get("error").and_then(Value::as_str).is_some())
}

pub fn api_error_failure(rec: &Value, rate_limit: Option<&Value>, source: &str) -> Failure {
    let kind = rec.get("error").and_then(Value::as_str);
    let status = rec
        .get("api_error_status")
        .or_else(|| rec.get("apiErrorStatus"))
        .and_then(Value::as_i64);
    let text = rec
        .pointer("/message/content")
        .map(content_text)
        .unwrap_or_default();
    classify_api_error(kind, status, &text, rate_limit, source)
}

/// Events for one `assistant` record's content blocks (shared with SessionReader).
pub fn assistant_events(rec: &Value) -> Vec<EventKind> {
    let mut out = Vec::new();
    let Some(blocks) = rec.pointer("/message/content").and_then(Value::as_array) else {
        return out;
    };
    for b in blocks {
        match b.get("type").and_then(Value::as_str) {
            Some("text") => {
                let text = b.get("text").and_then(Value::as_str).unwrap_or_default();
                out.push(EventKind::AssistantText {
                    text: text.to_string(),
                });
            }
            Some("thinking") => {
                // Claude Code often streams thinking redacted (empty text + signature).
                let text = b
                    .get("thinking")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if !text.is_empty() {
                    out.push(EventKind::Thinking {
                        text: text.to_string(),
                    });
                }
            }
            Some("redacted_thinking") => {}
            Some("tool_use") | Some("server_tool_use") => out.push(EventKind::ToolCall {
                call_id: b.get("id").and_then(Value::as_str).map(String::from),
                name: b
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                input: b.get("input").cloned().unwrap_or(Value::Null),
            }),
            Some(other) => out.push(EventKind::Unknown {
                native_type: format!("assistant/{other}"),
            }),
            None => {}
        }
    }
    out
}

/// Events for one `user` record (tool results, or user text).
pub fn user_events(rec: &Value) -> Vec<EventKind> {
    let Some(content) = rec.pointer("/message/content") else {
        return Vec::new();
    };
    if let Value::String(s) = content {
        return vec![EventKind::UserMessage { text: s.clone() }];
    }
    let mut out = Vec::new();
    for b in content.as_array().into_iter().flatten() {
        match b.get("type").and_then(Value::as_str) {
            Some("tool_result") => out.push(EventKind::ToolResult {
                call_id: b
                    .get("tool_use_id")
                    .and_then(Value::as_str)
                    .map(String::from),
                output: b.get("content").map(content_text).unwrap_or_default(),
                is_error: b.get("is_error").and_then(Value::as_bool).unwrap_or(false),
            }),
            Some("text") => out.push(EventKind::UserMessage {
                text: b
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            }),
            Some("image") | Some("document") => out.push(EventKind::Notice {
                text: "user attachment".into(),
            }),
            Some(other) => out.push(EventKind::Unknown {
                native_type: format!("user/{other}"),
            }),
            None => {}
        }
    }
    out
}

/// Usage from a native usage object (result.usage or message.usage).
pub fn usage_from(u: &Value) -> Usage {
    let n = |k: &str| u.get(k).and_then(Value::as_u64);
    Usage {
        input_tokens: n("input_tokens"),
        output_tokens: n("output_tokens"),
        cache_read_tokens: n("cache_read_input_tokens"),
        cache_write_tokens: n("cache_creation_input_tokens"),
        reasoning_tokens: u
            .pointer("/output_tokens_details/thinking_tokens")
            .and_then(Value::as_u64),
        cost_usd: None,
        cost_source: None,
    }
}

pub(crate) fn model_usage(rec: &Value) -> Option<Usage> {
    let models = rec
        .get("modelUsage")?
        .as_object()
        .filter(|models| !models.is_empty())?;
    let sum = |key: &str| {
        models
            .values()
            .try_fold(0u64, |total, model| total.checked_add(model[key].as_u64()?))
    };
    Some(Usage {
        input_tokens: sum("inputTokens"),
        output_tokens: sum("outputTokens"),
        cache_read_tokens: sum("cacheReadInputTokens"),
        cache_write_tokens: sum("cacheCreationInputTokens"),
        reasoning_tokens: sum("thinkingTokens"),
        ..Default::default()
    })
}

#[derive(Default)]
pub struct ClaudeParser {
    /// Last snapshot per parent message in the current turn; repeated blocks share an ID.
    message_usage: std::collections::BTreeMap<String, Usage>,
    session_id: Option<String>,
    context: Option<(String, ContextObservation)>,
    served_model: Option<String>,
    billing_evidence: Option<String>,
    last_rate_limit: Option<Value>,
    last_api_error: Option<Failure>,
    result: Option<Value>,
    assistant_texts: Vec<String>,
    stderr_tail: Vec<String>,
    malformed: u64,
    warnings: Vec<String>,
    /// `RunRequest.require_billing`, checked against init's `apiKeySource`.
    require_billing: Option<Billing>,
    abort: Option<Failure>,
    /// `strict_model` check armed: (requested model, `expected_served` globs). Taken on the
    /// first served-model observation, so the check fires once, at first evidence.
    strict_model: Option<(String, Vec<String>)>,
}

/// `*`-only glob (copy of the runtime's settle-check helper, which is crate-private).
fn glob_match(pattern: &str, text: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == text;
    }
    let (first, last) = (parts[0], parts[parts.len() - 1]);
    if !text.starts_with(first) || text.len() < first.len() + last.len() || !text.ends_with(last) {
        return false;
    }
    let mut rest = &text[first.len()..text.len() - last.len()];
    for mid in &parts[1..parts.len() - 1] {
        match rest.find(mid) {
            Some(i) => rest = &rest[i + mid.len()..],
            None => return false,
        }
    }
    true
}

/// Native resume-of-a-missing-session text (2.1.308 live capture
/// resume-missing-session.ndjson: result `error_during_execution`, `errors[0]`, and stderr).
const SESSION_NOT_FOUND: &str = "no conversation found with session id";

fn session_not_found(message: &str, source: &str) -> Option<Failure> {
    if !message.to_lowercase().contains(SESSION_NOT_FOUND) {
        return None;
    }
    let mut f = Failure::new(
        FailureClass::InvalidRequest,
        format!("{} (resume never starts a fresh session; check the id with `rhand sessions -H claude`, and resume from the cwd the session ran in)", message.trim()),
        source,
    );
    f.native_code = Some("session_not_found".into());
    Some(f)
}

// Claude Code 2.1.319, real duplicate --session-id rejection.
fn session_busy(message: &str, source: &str) -> Option<Failure> {
    let rejected = message.lines().any(|line| {
        line.trim()
            .strip_prefix("Error: Session ID ")
            .and_then(|rest| rest.strip_suffix(" is already in use."))
            .is_some_and(crate::held::is_uuid_shaped)
    });
    if !rejected {
        return None;
    }
    let mut failure = Failure::new(
        FailureClass::InvalidRequest,
        format!("{} Wait for any active native owner to finish, then use --resume to continue that session; a fresh run needs a different session ID.", message.trim()),
        source,
    );
    failure.native_code = Some("session_busy".into());
    failure.retryable = true;
    Some(failure)
}

impl ClaudeParser {
    pub(crate) fn partial_usage(&self) -> Usage {
        let sum = |get: fn(&Usage) -> Option<u64>| {
            let mut total = None;
            for value in self.message_usage.values().filter_map(get) {
                total = Some(total.unwrap_or(0u64).checked_add(value)?);
            }
            total
        };
        Usage {
            input_tokens: sum(|u| u.input_tokens),
            output_tokens: sum(|u| u.output_tokens),
            cache_read_tokens: sum(|u| u.cache_read_tokens),
            cache_write_tokens: sum(|u| u.cache_write_tokens),
            reasoning_tokens: sum(|u| u.reasoning_tokens),
            ..Default::default()
        }
    }

    pub fn new(require_billing: Option<Billing>) -> Self {
        ClaudeParser {
            require_billing,
            ..Default::default()
        }
    }

    /// Arm the `strict_model` abort from the run request (no-op unless `req.strict_model`).
    pub fn with_strict_model(mut self, req: &RunRequest) -> Self {
        if req.strict_model {
            self.strict_model = Some((
                req.model.clone().unwrap_or_else(|| "(none)".into()),
                req.expected_served.clone(),
            ));
        }
        self
    }

    /// First served-model observation: abort now when it matches none of the patterns.
    fn check_served(&mut self, served: &str) {
        let Some((requested, patterns)) = self.strict_model.take() else {
            return;
        };
        if patterns.iter().any(|p| glob_match(p, served)) || self.abort.is_some() {
            return;
        }
        let list = patterns.join(", ");
        self.abort = Some(Failure::new(
            FailureClass::ModelMismatch,
            format!(
                "strict_model: requested '{requested}' but the harness served '{served}', which matches none of [{list}]. \
                 Stopped at first evidence; pin a full model id with -m, or drop --strict-model."
            ),
            "stream",
        ));
    }

    /// Subscription required, but `apiKeySource` names another credential: stop before
    /// the first model call bills it.
    fn check_billing(&mut self, src: &str) {
        if self.require_billing == Some(Billing::Subscription) && src != "none" {
            let mut f = Failure::new(
                FailureClass::BillingMismatch,
                format!("require_billing=subscription, but claude reports apiKeySource={src:?} (a non-subscription credential would pay). Unset it or use a subscription route (e.g. --route claude-subscription)"),
                "stream",
            );
            f.native_code = Some(format!("apiKeySource:{src}"));
            self.abort = Some(f);
        }
    }

    fn on_record(&mut self, rec: &Value) -> Vec<EventKind> {
        if self.session_id.is_none() {
            if let Some(s) = rec.get("session_id").and_then(Value::as_str) {
                self.session_id = Some(s.to_string());
            }
        }
        let ty = rec.get("type").and_then(Value::as_str).unwrap_or("");
        let sub = rec.get("subtype").and_then(Value::as_str).unwrap_or("");
        match (ty, sub) {
            ("system", "init") => {
                if let Some(src) = rec.get("apiKeySource").and_then(Value::as_str) {
                    self.billing_evidence = Some(format!("apiKeySource: {src}"));
                    self.check_billing(src);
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
            ("system", "hook_started") | ("system", "thinking_tokens") | ("system", "status") => {
                vec![]
            }
            ("system", "hook_response") => {
                let name = rec.get("hook_name").and_then(Value::as_str).unwrap_or("?");
                let outcome = rec.get("outcome").and_then(Value::as_str).unwrap_or("?");
                vec![EventKind::Notice {
                    text: format!("hook {name}: {outcome}"),
                }]
            }
            ("system", "api_retry") => {
                let err = rec
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("api_error");
                let reason = match rec.get("error_status").and_then(Value::as_i64) {
                    Some(s) => format!("{err} ({s})"),
                    None => err.to_string(),
                };
                vec![EventKind::Retry {
                    attempt: rec.get("attempt").and_then(Value::as_u64).map(|a| a as u32),
                    reason,
                    delay_ms: rec.get("retry_delay_ms").and_then(Value::as_u64),
                }]
            }
            ("system", "compact_boundary") => vec![EventKind::Notice {
                text: "context compacted".into(),
            }],
            // Background tasks (Bash run_in_background, 2.1.308, live capture background-task-cancel.ndjson).
            ("system", "task_started")
            | ("system", "task_notification")
            | ("system", "task_updated") => {
                let id = rec.get("task_id").and_then(Value::as_str).unwrap_or("?");
                let what = rec
                    .get("status")
                    .or_else(|| rec.pointer("/patch/status"))
                    .and_then(Value::as_str)
                    .unwrap_or("started");
                let desc = rec
                    .get("description")
                    .or_else(|| rec.get("summary"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                vec![EventKind::Notice {
                    text: format!("background task {id} {what}: {desc}")
                        .trim_end_matches([':', ' '])
                        .to_string(),
                }]
            }
            // Snapshot of the background-task list; the task_* records above carry the transitions.
            ("system", "background_tasks_changed") => vec![],
            ("assistant", _) => {
                if is_api_error_row(rec) {
                    let f = api_error_failure(rec, self.last_rate_limit.as_ref(), "stream");
                    self.last_api_error = Some(f.clone());
                    return vec![EventKind::Error { failure: f }];
                }
                if rec.get("parent_tool_use_id").is_none_or(Value::is_null)
                    && rec.get("session_id").and_then(Value::as_str) == self.session_id.as_deref()
                    && rec.pointer("/message/model").and_then(Value::as_str) != Some("<synthetic>")
                {
                    if let (Some(id), Some(usage)) = (
                        rec.pointer("/message/id").and_then(Value::as_str),
                        rec.pointer("/message/usage"),
                    ) {
                        self.message_usage.insert(id.into(), usage_from(usage));
                    }
                }
                if let Some(m) = rec.pointer("/message/model").and_then(Value::as_str) {
                    if m != "<synthetic>"
                        && rec.get("parent_tool_use_id").is_none_or(Value::is_null)
                    {
                        self.served_model = Some(m.to_string());
                        self.check_served(m);
                    }
                }
                let mut evs = assistant_events(rec);
                if rec.get("parent_tool_use_id").is_none_or(Value::is_null)
                    && rec.get("session_id").and_then(Value::as_str) == self.session_id.as_deref()
                {
                    if let (Some(thread), Some(model), Some(u)) = (
                        self.session_id.clone(),
                        rec.pointer("/message/model").and_then(Value::as_str),
                        rec.pointer("/message/usage"),
                    ) {
                        if model != "<synthetic>" {
                            if let (Some(input), Some(read), Some(write), Some(output)) = (
                                u["input_tokens"].as_u64(),
                                u["cache_read_input_tokens"].as_u64(),
                                u["cache_creation_input_tokens"].as_u64(),
                                u["output_tokens"].as_u64(),
                            ) {
                                if let Some(input) =
                                    input.checked_add(read).and_then(|n| n.checked_add(write))
                                {
                                    let observation = ContextObservation {
                                        thread_id: thread,
                                        turn_id: None,
                                        request_id: rec
                                            .pointer("/message/id")
                                            .and_then(Value::as_str)
                                            .map(str::to_owned),
                                        input_tokens: input,
                                        output_tokens: output,
                                        cached_input_tokens: Some(read),
                                        context_window: None,
                                        source: "claude.assistant.message.usage".into(),
                                        observed_at: None,
                                        estimated: true,
                                        staleness: ContextStaleness::LastRequest,
                                    };
                                    let duplicate = observation.request_id.is_some()
                                        && self.context.as_ref().is_some_and(
                                            |(previous_model, previous)| {
                                                previous_model == model
                                                    && previous.request_id == observation.request_id
                                                    && previous.input_tokens
                                                        == observation.input_tokens
                                                    && previous.output_tokens
                                                        == observation.output_tokens
                                                    && previous.cached_input_tokens
                                                        == observation.cached_input_tokens
                                            },
                                        );
                                    if !duplicate {
                                        self.context = Some((model.into(), observation.clone()));
                                        evs.push(EventKind::ContextObserved { observation });
                                    }
                                }
                            }
                        }
                    }
                }
                for e in &evs {
                    if let EventKind::AssistantText { text } = e {
                        self.assistant_texts.push(text.clone());
                    }
                }
                evs
            }
            ("user", _) => user_events(rec),
            ("rate_limit_event", _) => {
                let info = rec.get("rate_limit_info").cloned().unwrap_or(Value::Null);
                let status = info
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("?")
                    .to_string();
                let window = info
                    .get("rateLimitType")
                    .and_then(Value::as_str)
                    .unwrap_or("?")
                    .to_string();
                self.last_rate_limit = Some(info);
                if status == "allowed" {
                    vec![]
                } else {
                    vec![EventKind::Notice {
                        text: format!("rate limit {window}: {status}"),
                    }]
                }
            }
            ("stream_event", _) => {
                // Only with --include-partial-messages (not exercised by the fixtures).
                match rec.pointer("/event/delta/text").and_then(Value::as_str) {
                    Some(t) => vec![EventKind::TextDelta {
                        text: t.to_string(),
                    }],
                    None => vec![],
                }
            }
            ("result", _) => self.on_result(rec),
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

    fn on_result(&mut self, rec: &Value) -> Vec<EventKind> {
        self.message_usage.clear();
        self.result = Some(rec.clone());
        let mut out = vec![EventKind::Usage {
            usage: self.result_usage(rec),
            delta: false,
        }];
        if let Some((model, observation)) = self.context.as_ref().filter(|_| {
            rec.get("parent_tool_use_id").is_none_or(Value::is_null)
                && rec.get("session_id").and_then(Value::as_str) == self.session_id.as_deref()
        }) {
            if let Some(window) = rec
                .get("modelUsage")
                .and_then(|m| m.get(model))
                .and_then(|m| m["contextWindow"].as_u64())
            {
                if observation.context_window != Some(window) {
                    let mut observation = observation.clone();
                    observation.context_window = Some(window);
                    observation.source =
                        "claude.assistant.message.usage+result.modelUsage.contextWindow".into();
                    self.context = Some((model.clone(), observation.clone()));
                    out.push(EventKind::ContextObserved { observation });
                }
            }
        }
        let denials = rec
            .get("permission_denials")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for d in &denials {
            let tool = d.get("tool_name").and_then(Value::as_str).unwrap_or("?");
            let id = d.get("tool_use_id").and_then(Value::as_str).unwrap_or("?");
            out.push(EventKind::Notice {
                text: format!("permission denied: {tool} ({id})"),
            });
        }
        if !denials.is_empty() {
            self.warnings.push(format!(
                "{} tool call(s) were denied by the permission mode or rules (see the `permission denied` notices); widen --perms if the task needed them",
                denials.len()
            ));
        }
        match self.result_failure(rec) {
            None => out.push(EventKind::TurnCompleted {}),
            Some(f) => {
                // The synthetic assistant row already emitted this error.
                if self.last_api_error.as_ref() != Some(&f) {
                    out.push(EventKind::Error { failure: f });
                }
            }
        }
        out
    }

    fn result_usage(&self, rec: &Value) -> Usage {
        // modelUsage and total_cost_usd share the cumulative scope; usage is only this turn.
        let mut u = model_usage(rec)
            .unwrap_or_else(|| rec.get("usage").map(usage_from).unwrap_or_default());
        if let Some(c) = rec.get("total_cost_usd").and_then(Value::as_f64) {
            u.cost_usd = Some(c);
            u.cost_source = Some("native_reported".into());
        }
        u
    }

    /// None = native terminal success.
    fn result_failure(&self, rec: &Value) -> Option<Failure> {
        let is_error = rec.get("is_error").and_then(Value::as_bool);
        let subtype = rec.get("subtype").and_then(Value::as_str).unwrap_or("");
        // The model refused (Anthropic `stop_reason: "refusal"`): a safety refusal, not a result,
        // even when claude labels the run a success. Doc-derived shape; no live capture yet.
        if rec.get("stop_reason").and_then(Value::as_str) == Some("refusal") {
            let text = rec
                .get("result")
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty());
            let mut f = Failure::new(
                FailureClass::InvalidRequest,
                text.unwrap_or("the model refused this request (stop_reason: refusal)"),
                "stream",
            );
            f.native_code = Some("content_flagged".into());
            return Some(f);
        }
        if is_error == Some(false) && subtype == "success" {
            return None;
        }
        if let Some(f) = &self.last_api_error {
            return Some(f.clone());
        }
        let message = rec
            .get("result")
            .and_then(Value::as_str)
            .map(String::from)
            .or_else(|| rec.get("errors").map(content_text))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("claude result {subtype} (is_error={is_error:?})"));
        if let Some(f) =
            session_busy(&message, "stream").or_else(|| session_not_found(&message, "stream"))
        {
            return Some(f);
        }
        let status = rec.get("api_error_status").and_then(Value::as_i64);
        let mut f = match subtype {
            "error_max_turns" | "error_max_budget_usd" | "error_max_structured_output_retries" => {
                let mut f = Failure::new(FailureClass::InvalidRequest, message, "stream");
                f.native_code = Some(subtype.to_string());
                f
            }
            _ => classify_api_error(
                None,
                status,
                &message,
                self.last_rate_limit.as_ref(),
                "stream",
            ),
        };
        if f.native_code.is_none() && !subtype.is_empty() {
            f.native_code = Some(subtype.to_string());
        }
        Some(f)
    }

    fn base_outcome(&self) -> Outcome {
        Outcome {
            status: Status::Failed,
            final_text: None,
            structured_output: None,
            failure: None,
            native_session_id: self.session_id.clone(),
            served_model: self.served_model.clone(),
            selected_model: None,
            usage: self.partial_usage(),
            billing_evidence: self.billing_evidence.clone(),
            warnings: self.warnings.clone(),
        }
    }
}

/// stderr patterns used only when the stream carried no terminal evidence.
fn classify_stderr(tail: &str) -> Option<Failure> {
    if let Some(f) = session_busy(tail, "stderr")
        .or_else(|| tail.lines().find_map(|l| session_not_found(l, "stderr")))
    {
        return Some(f);
    }
    let l = tail.to_lowercase();
    let class = if l.contains("invalid api key")
        || l.contains("/login")
        || l.contains("not logged in")
        || l.contains("oauth")
    {
        FailureClass::Auth
    } else if l.contains("usage limit") || l.contains("hit your limit") {
        FailureClass::UsageLimit
    } else if l.contains("rate limit") || l.contains("429") {
        FailureClass::RateLimit
    } else if l.contains("overloaded") || l.contains("529") {
        FailureClass::Overloaded
    } else if l.contains("prompt is too long") {
        FailureClass::ContextOverflow
    } else if l.contains("unknown option")
        || l.contains("error: option")
        || l.contains("invalid value")
    {
        FailureClass::InvalidRequest
    } else {
        return None;
    };
    let mut f = Failure::new(
        class,
        tail.trim().lines().last().unwrap_or("").to_string(),
        "stderr",
    );
    if class == FailureClass::ContextOverflow {
        f.native_code = Some("context_exhausted".into());
    }
    f.retryable = matches!(class, FailureClass::RateLimit | FailureClass::Overloaded);
    Some(f)
}

impl StreamParser for ClaudeParser {
    fn pending_usage(&self) -> Option<Usage> {
        let usage = self.partial_usage();
        (usage != Usage::default()).then_some(usage)
    }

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

    fn abort(&mut self) -> Option<Failure> {
        self.abort.take()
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
        let mut out = self.base_outcome();
        if let Some(rec) = self
            .result
            .clone()
            .filter(|_| self.message_usage.is_empty())
        {
            out.usage = self.result_usage(&rec);
            if let Some(sid) = rec.get("session_id").and_then(Value::as_str) {
                out.native_session_id = Some(sid.to_string());
            }
            match self.result_failure(&rec) {
                None => {
                    out.status = Status::Succeeded;
                    if let Some(r) = rec
                        .get("terminal_reason")
                        .and_then(Value::as_str)
                        .filter(|r| *r != "completed")
                    {
                        out.warnings.push(format!("claude terminal_reason: {r}"));
                    }
                    out.final_text = rec.get("result").and_then(Value::as_str).map(String::from);
                    out.structured_output = rec
                        .get("structured_output")
                        .filter(|v| !v.is_null())
                        .cloned();
                }
                Some(mut f) => {
                    // The settled failure carries claude's own terminal_reason.
                    if let Some(r) = rec
                        .get("terminal_reason")
                        .and_then(Value::as_str)
                        .filter(|r| !f.message.contains(*r))
                    {
                        f.message.push_str(&format!(" [terminal_reason: {r}]"));
                    }
                    // The echoed id names no session: never report it as one.
                    if f.native_code.as_deref() == Some("session_not_found") {
                        out.native_session_id = None;
                    }
                    out.failure = Some(f)
                }
            }
            return out;
        }
        // No terminal evidence: stream error, then stderr, then exit code.
        let tail = if exit.stderr_tail.is_empty() {
            self.stderr_tail.join("\n")
        } else {
            exit.stderr_tail.clone()
        };
        let failure = self
            .last_api_error
            .clone()
            .or_else(|| classify_stderr(&tail))
            .unwrap_or_else(|| match exit.code {
                Some(0) => Failure::new(
                    FailureClass::ProtocolError,
                    "claude exited 0 without a `result` event (no terminal success evidence)",
                    "exit",
                ),
                code => {
                    let last = tail.trim().lines().last().unwrap_or("").to_string();
                    let mut f = Failure::new(
                        FailureClass::HarnessCrash,
                        format!(
                            "claude exited {code:?} (signal {:?}) without a `result` event. {last}",
                            exit.signal
                        ),
                        "exit",
                    );
                    f.native_code = code.map(|c| c.to_string());
                    f
                }
            });
        if !self.assistant_texts.is_empty() {
            out.warnings
                .push("partial assistant text was produced before the failure".into());
        }
        out.failure = Some(failure);
        out
    }
}

#[cfg(test)]
mod resume_tests {
    use super::*;

    #[test]
    fn native_session_collision_is_busy_but_unrelated_locks_are_not() {
        // Native rejection wording is pinned.
        let text = include_str!("../../../fixtures/claude/session-busy.stderr.txt");
        let failure = classify_stderr(text).unwrap();
        assert_eq!(failure.native_code.as_deref(), Some("session_busy"));
        assert_eq!(failure.class, FailureClass::InvalidRequest);
        assert!(failure.retryable);
        assert!(failure.message.contains("Wait"));
        let mut parser = ClaudeParser::new(None);
        parser.on_stderr(text.trim());
        let outcome = parser.finish(&ExitInfo {
            code: Some(1),
            ..ExitInfo::default()
        });
        let failure = outcome.failure.unwrap();
        assert_eq!(failure.native_code.as_deref(), Some("session_busy"));
        assert!(failure.retryable);
        for unrelated in [
            "database is locked",
            "MCP OAuth lock is already in use",
            "Error: Session ID database is already in use.",
        ] {
            assert_ne!(
                classify_stderr(unrelated)
                    .and_then(|f| f.native_code)
                    .as_deref(),
                Some("session_busy")
            );
        }
    }
}
