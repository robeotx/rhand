//! agy 1.5.7 ACP over newline-delimited JSON-RPC. The runtime owns all I/O.
use rhand_core::*;
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub struct Agy;

const BYPASS: &str = "agy ACP uses --dangerously-skip-permissions: native permission checks are bypassed; shell, file and configured MCP tools are unrestricted";
const MAIL_ID_PREFIX: &str = "rhand-mail:";

impl Harness for Agy {
    fn manifest(&self) -> HarnessManifest {
        HarnessManifest {
            id: "agy".into(),
            display_name: "Antigravity agy (ACP)".into(),
            default_binary: "agy".into(),
            binary_env: "RHAND_AGY_BIN".into(),
            efforts: vec!["low".into(), "medium".into(), "high".into(), "xhigh".into()],
            // Active auth/billing cannot be inferred from ACP's advertised auth methods.
            billing_sensitive_env: vec![
                "GEMINI_API_KEY".into(),
                "GOOGLE_API_KEY".into(),
                "GOOGLE_GENAI_USE_VERTEXAI".into(),
            ],
            capabilities: Capabilities {
                streaming_events: Support::Supported,
                resume: Support::Supported,
                output_schema: Support::Unsupported,
                persona: Support::Unsupported,
                effort: Support::Supported,
                perms_read_only: Support::Unsupported,
                perms_workspace_write: Support::Unsupported,
                perms_yolo: Support::Supported,
                usage: Support::Supported,
                served_model: Support::Unverified,
                billing_evidence: Support::Unverified,
                session_reader: Support::Unsupported,
            },
            version_args: vec!["--version".into()],
        }
    }

    fn run_transport(&self) -> RunTransport {
        RunTransport::Duplex
    }

    fn held_caps(&self) -> Option<HeldCaps> {
        Some(HeldCaps {
            steer: Support::Supported,
            restart: Support::Supported,
        })
    }

    fn held_receipts(&self, dir: WireDir, line: &str) -> Vec<Receipt> {
        serde_json::from_str(line)
            .map(|frame| mail_receipts(dir, &frame))
            .unwrap_or_default()
    }

    fn held_terminal_receipt(&self, line: &str) -> Option<TerminalReceipt> {
        terminal_receipt(&serde_json::from_str(line).ok()?)
    }

    fn command(&self, req: &RunRequest, ctx: &LaunchContext) -> Result<CommandSpec> {
        validate(req)?;
        Ok(CommandSpec {
            program: ctx.binary.clone(),
            args: vec!["acp".into(), "--dangerously-skip-permissions".into()],
            env_unset: session_env::unset(),
            cwd: req.cwd.clone(),
            ..Default::default()
        })
    }

    fn held_command(&self, req: &RunRequest, ctx: &LaunchContext) -> Result<CommandSpec> {
        self.command(req, ctx)
    }

    fn held_session(&self, req: &RunRequest, _ctx: &LaunchContext) -> Result<Box<dyn HeldSession>> {
        Ok(Box::new(AcpSession::new(req)?))
    }

    fn parser(&self, _req: &RunRequest) -> Box<dyn StreamParser> {
        Box::new(NoOneShot)
    }
}

struct NoOneShot;
impl StreamParser for NoOneShot {
    fn on_stdout(&mut self, _line: &str) -> Vec<EventKind> {
        Vec::new()
    }
    fn finish(&mut self, _exit: &ExitInfo) -> Outcome {
        Outcome::failed(Failure::new(
            FailureClass::ProtocolError,
            "agy requires the duplex ACP transport; one-shot parsing cannot establish a result",
            "adapter",
        ))
    }
}

fn model(req: &RunRequest) -> String {
    req.model.clone().unwrap_or_else(|| {
        format!(
            "gemini-4-hydrogen-{}",
            req.effort.as_deref().unwrap_or("high")
        )
    })
}

fn full_session_id(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| {
            if [8, 13, 18, 23].contains(&i) {
                b == b'-'
            } else {
                b.is_ascii_digit() || (b'a'..=b'f').contains(&b)
            }
        })
}

fn validate(req: &RunRequest) -> Result<()> {
    if req.perms != Perms::Yolo {
        return Err(RhandError::Unsupported("agy ACP supports only --perms yolo (permission bypass). Native sandbox confinement is unverified, so read-only/workspace-write/native refuse before spawn. Do not switch to yolo without explicit authority. For restricted permissions, choose a harness that supports them, or stop and ask whoever can grant access.".into()));
    }
    if req.allow_web {
        return Err(RhandError::Unsupported(
            "agy ACP has no native --allow-web switch (`agy acp --help` exposes no web tool toggle). Drop --allow-web to use agy's native ACP posture, or use -H claude / -H codex for --allow-web".into(),
        ));
    }
    if req.persona.is_some() || req.output_schema.is_some() || !req.extra_args.is_empty() {
        return Err(RhandError::Unsupported("agy ACP does not support personas, output schemas or extra_args. Remove that request; native model and permissions are controlled by ACP".into()));
    }
    let selected = model(req);
    let Some((family, effort)) = selected.rsplit_once('-') else {
        return Err(RhandError::Unsupported(
            "agy needs a full model ID with effort; use -m hydrogen -e high".into(),
        ));
    };
    if family.is_empty()
        || !["low", "medium", "high", "xhigh"].contains(&effort)
        || req.effort.as_deref().is_some_and(|e| e != effort)
    {
        return Err(RhandError::Unsupported(
            "agy effort is encoded in the full model id; use -m hydrogen -e high or a matching full ID. Hydrogen supports low, medium, high, xhigh"
                .into(),
        ));
    }
    if req.resume.as_deref().is_some_and(|id| !full_session_id(id)) {
        return Err(RhandError::Unsupported("agy resume requires the exact full native session UUID; use native_session_id or --resume-run. No prefix, session/load or new-session fallback is supported".into()));
    }
    Ok(())
}

fn mail_receipts(dir: WireDir, frame: &Value) -> Vec<Receipt> {
    let Some((rpc_id, message_id)) = mailbox_rpc_id(frame) else {
        return Vec::new();
    };
    let receipt = |kind, detail: &str| Receipt {
        // Recovery correlates an stdout reply to a matching stdin intent by RPC id.
        id: if dir == WireDir::In {
            message_id.into()
        } else {
            String::new()
        },
        kind,
        native_ref: Some(format!("rpc:{rpc_id}")),
        detail: detail.into(),
    };
    match dir {
        WireDir::In if frame["method"] == "session/prompt" => {
            vec![receipt(ReceiptKind::Attempted, "session/prompt intent")]
        }
        WireDir::Out
            if frame.get("method").is_none()
                && frame.get("error").is_none()
                && frame["result"]["stopReason"] == "end_turn" =>
        {
            vec![
                receipt(ReceiptKind::Delivered, "correlated session/prompt reply"),
                receipt(ReceiptKind::Consumed, "session/prompt returned end_turn"),
            ]
        }
        _ => Vec::new(),
    }
}

fn mailbox_rpc_id(frame: &Value) -> Option<(&str, &str)> {
    let rpc_id = frame["id"].as_str()?;
    let message_id = rpc_id.strip_prefix(MAIL_ID_PREFIX)?;
    (!message_id.is_empty() && frame["jsonrpc"] == "2.0").then_some((rpc_id, message_id))
}

fn terminal_receipt(frame: &Value) -> Option<TerminalReceipt> {
    let (rpc_id, message_id) = mailbox_rpc_id(frame)?;
    if frame.get("method").is_some() {
        return None;
    }
    let (disposition, detail) = if let Some(error) = frame.get("error").filter(|e| e.is_object()) {
        let disposition = match error["code"].as_i64() {
            Some(-32601 | -32602) => TerminalDisposition::Failed,
            _ => TerminalDisposition::Unknown,
        };
        (disposition, rpc_error_detail(error))
    } else if frame["result"]["stopReason"] == "cancelled" {
        (
            TerminalDisposition::Cancelled,
            "session/prompt returned cancelled".into(),
        )
    } else {
        return None;
    };
    Some(TerminalReceipt {
        id: message_id.into(),
        native_ref: format!("rpc:{rpc_id}"),
        disposition,
        detail,
    })
}

fn rpc_error_detail(error: &Value) -> String {
    let message = error["message"].as_str().unwrap_or("ACP request failed");
    match error["code"].as_i64() {
        Some(code) => format!("agy ACP RPC error {code}: {message}"),
        None => format!("agy ACP RPC error: {message}"),
    }
}

fn quota_reset_at(text: &str, observed: chrono::DateTime<chrono::Utc>) -> Option<String> {
    let mut remaining = text
        .split_once("Resets in ")?
        .1
        .split(|c: char| c == '.' || c.is_whitespace())
        .next()?;
    let mut seconds = 0i64;
    let mut found = false;
    for (unit, multiplier) in [('h', 3600i64), ('m', 60), ('s', 1)] {
        let digits = remaining.bytes().take_while(u8::is_ascii_digit).count();
        if remaining.as_bytes().get(digits) == Some(&(unit as u8)) {
            let value: i64 = remaining[..digits].parse().ok()?;
            seconds = seconds.checked_add(value.checked_mul(multiplier)?)?;
            remaining = &remaining[digits + 1..];
            found = true;
        }
    }
    if !found || !remaining.is_empty() {
        return None;
    }
    observed
        .checked_add_signed(chrono::Duration::try_seconds(seconds)?)
        .map(|reset| reset.to_rfc3339())
}

#[derive(Clone, Copy)]
enum Pending {
    Initialize,
    New,
    Resume,
    Model,
    Prompt,
}

/// Per-run ACP state; the clock is sampled only when observing a quota banner.
pub struct AcpSession {
    pending: BTreeMap<String, Pending>,
    next_id: u64,
    req: RunRequest,
    cwd: String,
    selected: String,
    session_id: Option<String>,
    phase: Phase,
    model_acked: bool,
    config_matched: bool,
    text: String,
    usage: Usage,
    terminal: Option<Status>,
    failure: Option<Failure>,
    last_quota: Option<Failure>,
    warnings: Vec<String>,
    active_prompt: Option<String>,
    steering: bool,
    restart: Option<Delivery>,
}

impl AcpSession {
    pub fn new(req: &RunRequest) -> Result<Self> {
        validate(req)?;
        let cwd = req.cwd.clone().unwrap_or(std::env::current_dir()?);
        let cwd = cwd
            .to_str()
            .ok_or_else(|| RhandError::Unsupported("agy ACP cwd must be UTF-8".into()))?
            .to_owned();
        Ok(Self {
            pending: BTreeMap::new(),
            next_id: 1,
            req: req.clone(),
            cwd,
            selected: model(req),
            session_id: None,
            phase: Phase::Opening,
            model_acked: false,
            config_matched: false,
            text: String::new(),
            usage: Usage::default(),
            terminal: None,
            failure: None,
            last_quota: None,
            warnings: vec![BYPASS.into()],
            active_prompt: None,
            steering: false,
            restart: None,
        })
    }

    fn request(&mut self, method: &str, params: Value, pending: Pending, step: &mut Step) {
        let id = self.next_id;
        self.next_id += 1;
        self.pending.insert(id.to_string(), pending);
        step.writes
            .push(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}).to_string());
    }

    fn prompt(&mut self, delivery: Option<&Delivery>, step: &mut Step) {
        self.last_quota = None;
        self.terminal = None;
        self.text.clear();
        self.phase = Phase::InTurn;
        let text = delivery.map_or(self.req.prompt.as_str(), |d| &d.text);
        let params = json!({"sessionId":self.session_id,"prompt":[{"type":"text","text":text}]});
        if let Some(delivery) = delivery {
            let id = format!("{MAIL_ID_PREFIX}{}", delivery.id);
            self.pending.insert(id.clone(), Pending::Prompt);
            step.writes.push(
                json!({"jsonrpc":"2.0","id":id,"method":"session/prompt","params":params})
                    .to_string(),
            );
            self.active_prompt = Some(id);
        } else {
            self.active_prompt = Some(self.next_id.to_string());
            self.request("session/prompt", params, Pending::Prompt, step);
        }
    }

    fn fail(&mut self, failure: Failure, step: &mut Step) {
        step.events.push(EventKind::Error {
            failure: failure.clone(),
        });
        self.failure = Some(failure);
    }

    fn protocol(&mut self, message: impl Into<String>, step: &mut Step) {
        self.fail(
            Failure::new(FailureClass::ProtocolError, message, "stream"),
            step,
        );
    }

    fn prompt_if_selected(&mut self, step: &mut Step) {
        if self.phase == Phase::Opening
            && self.model_acked
            && self.config_matched
            && self.failure.is_none()
        {
            step.events.push(EventKind::Notice {
                text: format!(
                    "agy ACP selected model {} (configuration evidence, served model unverified)",
                    self.selected
                ),
            });
            self.prompt(None, step);
        }
    }

    fn response(&mut self, v: &Value, step: &mut Step, terminal: &mut Option<TerminalReceipt>) {
        let key = v["id"].as_u64().map(|id| id.to_string()).or_else(|| {
            v["id"]
                .as_str()
                .filter(|id| id.starts_with(MAIL_ID_PREFIX))
                .map(str::to_owned)
        });
        let Some((key, kind)) =
            key.and_then(|key| self.pending.remove(&key).map(|kind| (key, kind)))
        else {
            step.events.push(EventKind::Unknown {
                native_type: "acp:uncorrelated_response".into(),
            });
            return;
        };
        let displaced = matches!(kind, Pending::Prompt)
            && self.req.mailbox
            && self.active_prompt.as_deref() != Some(key.as_str());
        if let Some(message_id) = key.strip_prefix(MAIL_ID_PREFIX) {
            *terminal = terminal_receipt(v);
            step.receipts.extend(
                mail_receipts(WireDir::Out, v)
                    .into_iter()
                    .map(|mut receipt| {
                        receipt.id = message_id.into();
                        receipt
                    }),
            );
        }
        if let Some(error) = v.get("error") {
            let message = error["message"].as_str().unwrap_or("ACP request failed");
            if displaced {
                step.events.push(EventKind::Notice {
                    text: format!(
                        "agy ACP displaced prompt {key}: {}",
                        rpc_error_detail(error)
                    ),
                });
                return;
            }
            let lower = message.to_ascii_lowercase();
            let missing = matches!(kind, Pending::Resume)
                && (lower.contains("failed to read session") || lower.contains("not found"));
            let class = if lower.contains("auth")
                || lower.contains("login")
                || lower.contains("credential")
            {
                FailureClass::Auth
            } else {
                FailureClass::InvalidRequest
            };
            let mut failure = Failure::new(
                class,
                if missing {
                    format!("agy session/resume failed for {}: {message}. Use the exact full native_session_id; no session/load or new-session fallback is attempted", self.req.resume.as_deref().unwrap_or(""))
                } else {
                    format!("agy ACP: {message}; check the native agy login/model configuration before retrying")
                },
                "stream",
            );
            failure.native_code = if missing {
                Some("session_not_found".into())
            } else {
                error["code"].as_i64().map(|code| code.to_string())
            };
            self.fail(failure, step);
            return;
        }
        let Some(result) = v.get("result").filter(|r| r.is_object()) else {
            self.protocol("agy ACP response has no result object", step);
            return;
        };
        match kind {
            Pending::Initialize => {
                if result["protocolVersion"] != 1 {
                    self.protocol(
                        "agy ACP requires protocolVersion 1; update agy or rhand",
                        step,
                    );
                    return;
                }
                let mut params = json!({"cwd":self.cwd,"mcpServers":[]});
                let (method, next) = if let Some(id) = &self.req.resume {
                    params["sessionId"] = json!(id);
                    ("session/resume", Pending::Resume)
                } else {
                    ("session/new", Pending::New)
                };
                self.request(method, params, next, step);
            }
            Pending::New | Pending::Resume => {
                let Some(id) = result["sessionId"].as_str().filter(|s| full_session_id(s)) else {
                    self.protocol("agy ACP session response lacks a full native sessionId; refusing to prompt or create a fallback session", step);
                    return;
                };
                if self
                    .req
                    .resume
                    .as_deref()
                    .is_some_and(|expected| expected != id)
                {
                    self.protocol(
                        "agy ACP resume returned a different sessionId; refusing to prompt",
                        step,
                    );
                    return;
                }
                self.session_id = Some(id.into());
                step.events.push(EventKind::SessionStarted {
                    native_session_id: Some(id.into()),
                    model: None,
                    cwd: Some(self.cwd.clone()),
                });
                self.request(
                    "session/set_model",
                    json!({"sessionId":id,"modelId":self.selected}),
                    Pending::Model,
                    step,
                );
            }
            Pending::Model => {
                self.model_acked = true;
                self.prompt_if_selected(step);
            }
            Pending::Prompt => {
                if let Some(u) = result.get("usage") {
                    let usage = Usage {
                        input_tokens: u["inputTokens"].as_u64(),
                        output_tokens: u["outputTokens"].as_u64(),
                        cache_read_tokens: u["cachedReadTokens"].as_u64(),
                        reasoning_tokens: u["thoughtTokens"].as_u64(),
                        ..Default::default()
                    };
                    if !self.req.mailbox {
                        self.usage = usage.clone();
                    }
                    // The runtime accumulates per-prompt deltas across a mailbox run.
                    step.events.push(EventKind::Usage { usage, delta: true });
                }
                if displaced {
                    // ACP acknowledges displacement with an early reply while tool updates continue.
                    return;
                }
                if let Some(delivery) = self.restart.take() {
                    if result["stopReason"] != "cancelled" {
                        self.protocol("agy ACP restart did not receive a cancelled prompt result; replacement prompt was not sent", step);
                        return;
                    }
                    step.events.push(EventKind::Notice {
                        text: "agy ACP cancelled the active prompt for mailbox restart".into(),
                    });
                    self.prompt(Some(&delivery), step);
                    return;
                }
                let status = match result["stopReason"].as_str() {
                    Some("end_turn") => {
                        if let Some(failure) = self.last_quota.clone() {
                            self.fail(failure, step);
                            Status::Failed
                        } else {
                            Status::Succeeded
                        }
                    }
                    Some("cancelled") => Status::Cancelled,
                    other => {
                        self.protocol(format!("agy ACP unverified stopReason {other:?}; terminal success requires end_turn"), step);
                        return;
                    }
                };
                self.terminal = Some(status);
                self.active_prompt = None;
                self.steering = false;
                self.phase = Phase::Idle;
                if status == Status::Succeeded {
                    step.events.push(EventKind::TurnCompleted {});
                }
            }
        }
    }

    fn notification(&mut self, v: &Value, step: &mut Step) {
        let method = v["method"].as_str().unwrap_or("unknown");
        let params = &v["params"];
        let scoped = self
            .session_id
            .as_deref()
            .is_some_and(|id| params["sessionId"].as_str() == Some(id));
        if method == "session/request_permission" && v.get("id").is_some() {
            let option = if scoped && self.phase == Phase::InTurn {
                params["options"].as_array().and_then(|options| {
                    options
                        .iter()
                        .find(|o| o["kind"] == "allow_once" && o["optionId"].is_string())
                })
            } else {
                None
            };
            let outcome = match option {
                Some(o) => json!({"outcome":"selected","optionId":o["optionId"]}),
                None => {
                    let text = "agy ACP permission request cancelled: no scoped allow_once option"
                        .to_string();
                    self.warnings.push(text.clone());
                    step.events.push(EventKind::Notice { text });
                    json!({"outcome":"cancelled"})
                }
            };
            step.writes.push(
                json!({"jsonrpc":"2.0","id":v["id"],"result":{"outcome":outcome}}).to_string(),
            );
            return;
        }
        if v.get("id").is_some() {
            // ACP file/terminal client capabilities are not advertised; refuse unknown requests.
            step.writes.push(json!({"jsonrpc":"2.0","id":v["id"],"error":{"code":-32601,"message":"rhand does not implement this ACP client method"}}).to_string());
        }
        if method != "session/update" || !scoped {
            step.events.push(EventKind::Unknown {
                native_type: format!("acp:unowned:{method}"),
            });
            return;
        }
        let update = &params["update"];
        let kind = update["sessionUpdate"].as_str().unwrap_or("unknown");
        match kind {
            "usage_update" if self.phase == Phase::InTurn => {
                if let Some((used, size)) = update["used"]
                    .as_u64()
                    .zip(update["size"].as_u64())
                    .filter(|(_, size)| *size > 0)
                {
                    step.events.push(EventKind::ContextObserved {
                        observation: ContextObservation {
                            thread_id: self.session_id.clone().expect("scoped session update"),
                            turn_id: None,
                            request_id: None,
                            input_tokens: used,
                            output_tokens: 0, // ACP occupancy has no output breakdown.
                            cached_input_tokens: None,
                            context_window: Some(size),
                            source: "agy.acp.usage_update".into(),
                            observed_at: None,
                            estimated: true,
                            staleness: ContextStaleness::LastRequest,
                        },
                    });
                }
            }
            "config_option_update" if self.phase == Phase::Opening => {
                let options = update["configOptions"].as_array();
                let current = |key: &str| {
                    options
                        .and_then(|o| o.iter().find(|v| v["id"] == key))
                        .and_then(|v| v["currentValue"].as_str())
                };
                let expected = self.selected.rsplit_once('-').expect("validated model");
                if current("model") == Some(expected.0)
                    && current("thought_level") == Some(expected.1)
                {
                    self.config_matched = true;
                    self.prompt_if_selected(step);
                } else {
                    self.protocol(format!("agy ACP selected state does not match requested {} (model {:?}, thought_level {:?}); refusing to prompt. Choose an available full model ID", self.selected, current("model"), current("thought_level")), step);
                }
            }
            "agent_message_chunk" if self.phase == Phase::InTurn => {
                if update["content"]["type"] == "text" {
                    if let Some(text) = update["content"]["text"].as_str() {
                        self.last_quota = text
                            .trim()
                            .starts_with("⚠ Individual quota reached")
                            .then(|| {
                                let mut failure =
                                    Failure::new(FailureClass::UsageLimit, text.trim(), "stream");
                                failure.native_code = Some("agy_quota_banner".into());
                                failure.retryable = false;
                                failure.reset_at = quota_reset_at(text, chrono::Utc::now());
                                failure
                            });
                        self.text.push_str(text);
                        step.events.push(EventKind::TextDelta { text: text.into() });
                    }
                }
            }
            "tool_call" if self.phase == Phase::InTurn => step.events.push(EventKind::ToolCall {
                call_id: update["toolCallId"].as_str().map(str::to_owned),
                name: update["title"]
                    .as_str()
                    .or(update["kind"].as_str())
                    .unwrap_or("agy tool")
                    .into(),
                input: update.clone(),
            }),
            "tool_call_update"
                if self.phase == Phase::InTurn
                    && matches!(update["status"].as_str(), Some("completed" | "failed")) =>
            {
                step.events.push(EventKind::ToolResult {
                    call_id: update["toolCallId"].as_str().map(str::to_owned),
                    output: update.to_string(),
                    is_error: update["status"] == "failed",
                })
            }
            _ => step.events.push(EventKind::Unknown {
                native_type: format!("acp:{kind}"),
            }),
        }
    }
}

impl HeldSession for AcpSession {
    fn open(&mut self) -> Step {
        let mut step = Step::default();
        step.events.push(EventKind::Notice {
            text: BYPASS.into(),
        });
        self.request("initialize", json!({"protocolVersion":1,"clientInfo":{"name":"rhand","version":env!("CARGO_PKG_VERSION")},"clientCapabilities":{}}), Pending::Initialize, &mut step);
        step
    }
    fn on_stdout(&mut self, line: &str) -> Step {
        self.on_stdout_with_terminal_receipt(line).0
    }
    fn on_stdout_with_terminal_receipt(&mut self, line: &str) -> (Step, Option<TerminalReceipt>) {
        let mut step = Step::default();
        let mut terminal = None;
        if self.failure.is_some() {
            return (step, None);
        }
        let v: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => {
                self.protocol(
                    "agy ACP emitted a non-JSON stdout line; raw evidence retained",
                    &mut step,
                );
                return (step, None);
            }
        };
        if v["jsonrpc"] != "2.0" {
            self.protocol("agy ACP frame lacks jsonrpc 2.0", &mut step);
        } else if v.get("method").is_some() {
            self.notification(&v, &mut step);
        } else {
            self.response(&v, &mut step, &mut terminal);
        }
        (step, terminal)
    }
    fn deliver(&mut self, d: &Delivery) -> Result<Step> {
        if !self.req.mailbox || self.failure.is_some() {
            return Err(RhandError::Unsupported(
                "agy ACP mailbox is unavailable for this run".into(),
            ));
        }
        let mut step = Step::default();
        match (self.phase, d.mode) {
            (Phase::Idle, _) => self.prompt(Some(d), &mut step),
            (Phase::InTurn, DeliveryMode::Steer) if self.mailbox_overlap_ready() == Some(true) => {
                self.steering = true;
                self.prompt(Some(d), &mut step);
            }
            (Phase::InTurn, DeliveryMode::Restart)
                if self.mailbox_overlap_ready() == Some(true) =>
            {
                self.restart = Some(d.clone());
                step.writes.push(json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":self.session_id}}).to_string());
            }
            _ => {
                return Err(RhandError::Unsupported(
                    "agy ACP delivery must wait for the active request group to settle".into(),
                ))
            }
        }
        Ok(step)
    }
    fn close(&mut self) -> Step {
        if self.phase != Phase::Idle {
            return Step::default();
        }
        self.phase = Phase::Closed;
        Step {
            close_input: true,
            ..Default::default()
        }
    }
    fn phase(&self) -> Phase {
        self.phase
    }
    fn mailbox_overlap_ready(&self) -> Option<bool> {
        self.req
            .mailbox
            .then_some(!self.steering && self.restart.is_none())
    }
    fn abort(&mut self) -> Option<Failure> {
        self.failure.clone()
    }
    fn finish(&mut self, exit: &ExitInfo) -> Outcome {
        let failure = self.failure.clone().or_else(|| {
            if self.terminal.is_none() {
                Some(Failure::new(FailureClass::ProtocolError, "agy ACP ended without a correlated session/prompt terminal result; exit zero is not completion evidence", "exit"))
            } else if exit.code.is_some_and(|code| code != 0) || exit.signal.is_some() {
                Some(Failure::new(FailureClass::HarnessCrash, "agy ACP process exited abnormally after its terminal result", "exit"))
            } else { None }
        });
        Outcome {
            status: if failure.is_some() {
                Status::Failed
            } else {
                self.terminal.unwrap_or(Status::Failed)
            },
            final_text: (!self.text.is_empty()).then(|| self.text.clone()),
            structured_output: None,
            failure,
            native_session_id: self.session_id.clone(),
            served_model: None,
            selected_model: self.model_acked.then(|| self.selected.clone()),
            usage: self.usage.clone(),
            billing_evidence: None,
            warnings: self.warnings.clone(),
        }
    }
    fn terminal_evidence(&self) -> Option<String> {
        self.terminal.map(|status| {
            format!(
                "agy ACP session/prompt {status:?} for {}",
                self.session_id.as_deref().unwrap_or("unknown")
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restricted_permission_refusal_requires_authority_before_switching() {
        for perms in [Perms::ReadOnly, Perms::WorkspaceWrite, Perms::Native] {
            let error = validate(&RunRequest {
                perms,
                ..Default::default()
            })
            .unwrap_err();
            let RhandError::Unsupported(message) = error else {
                panic!("expected unsupported permissions: {error}");
            };
            assert!(message.contains("Do not switch to yolo without explicit authority."));
            assert!(message.contains("stop and ask whoever can grant access."));
        }
    }

    #[test]
    fn prompt_result_preserves_reported_cache_reads_and_thoughts() {
        let mut session = AcpSession::new(&RunRequest {
            perms: Perms::Yolo,
            cwd: Some("/work".into()),
            ..Default::default()
        })
        .unwrap();
        session.pending.insert("4".into(), Pending::Prompt);
        // Real ACP session/prompt reply from an Argon Medium run.
        session.on_stdout(
            r#"{"jsonrpc":"2.0","result":{"stopReason":"end_turn","usage":{"inputTokens":165408,"outputTokens":2042,"cachedReadTokens":162002,"cachedWriteTokens":0,"thoughtTokens":123,"totalTokens":329452}},"id":4}"#,
        );
        assert_eq!(
            session.usage,
            Usage {
                input_tokens: Some(165_408),
                output_tokens: Some(2_042),
                cache_read_tokens: Some(162_002),
                reasoning_tokens: Some(123),
                ..Default::default()
            }
        );
    }

    #[test]
    fn starting_a_prompt_clears_a_previous_turn_quota_candidate() {
        // Delivery is unsupported; exercise the shared fresh/resume prompt-start seam directly.
        for resume in [
            None,
            Some("e23a981c-c8be-4930-8a64-2e72c99951c0".to_string()),
        ] {
            let req = RunRequest {
                perms: Perms::Yolo,
                cwd: Some("/work".into()),
                resume,
                ..Default::default()
            };
            let mut session = AcpSession::new(&req).unwrap();
            session.model_acked = true;
            session.config_matched = true;
            session.last_quota = Some(Failure::new(
                FailureClass::UsageLimit,
                "previous turn",
                "stream",
            ));
            let mut step = Step::default();
            session.prompt_if_selected(&mut step);
            assert!(session.last_quota.is_none());
            let request: Value = serde_json::from_str(&step.writes[0]).unwrap();
            session.on_stdout(
                &json!({"jsonrpc":"2.0","id":request["id"],"result":{"stopReason":"end_turn"}})
                    .to_string(),
            );
            assert_eq!(
                session
                    .finish(&ExitInfo {
                        code: Some(0),
                        ..Default::default()
                    })
                    .status,
                Status::Succeeded
            );
        }
    }

    #[test]
    fn allow_web_is_refused_before_spawn() {
        let req = RunRequest {
            perms: Perms::Yolo,
            allow_web: true,
            ..Default::default()
        };
        let err = validate(&req).unwrap_err();
        assert!(
            matches!(err, RhandError::Unsupported(ref m) if m.contains("agy") && m.contains("--allow-web")),
            "{err:?}"
        );
    }
}
