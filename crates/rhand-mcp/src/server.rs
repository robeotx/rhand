//! Pure JSON-RPC / MCP dispatch over a `Backend`. No I/O here.

use crate::backend::{Backend, InboxOp};
use crate::tools::{
    self, check_args, opt_u64, parse_run_args, req_str, DEFAULT_LIST_LIMIT, DEFAULT_WAIT_SECS,
};
use rhand_config::{perms_exceeds, Overrides};
use rhand_core::{Invoker, Perms, RhandError, RunRequest};
use rhand_runtime::resume_policy::RolePolicy;
use rhand_runtime::WaitOutcome;
use serde_json::{json, Value};
use std::cell::RefCell;
use std::time::Duration;

pub const SUPPORTED_VERSIONS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];

/// `RunRequest.tags` key recording that the ceiling replaced a native request.
pub const SUBSTITUTION_TAG: &str = "rhand_perms_substituted";

pub const PARSE_ERROR: i64 = -32700;
pub const INVALID_REQUEST: i64 = -32600;
pub const METHOD_NOT_FOUND: i64 = -32601;
pub const INVALID_PARAMS: i64 = -32602;

/// Route env keys that redirect a harness to a different native config directory (where its own
/// permission settings and profiles live). Not exhaustive: rhand cannot enumerate every variable a
/// harness reads, so this closes the known redirects and ARCHITECTURE "Known limits" says the rest.
pub const CONFIG_REDIRECT_ENV: [&str; 6] = [
    "RHAND_HOST",
    "CLAUDE_CONFIG_DIR",
    "CODEX_HOME",
    "HOME",
    "XDG_CONFIG_HOME",
    "GEMINI_CLI_HOME",
];

/// `RunRequest.tags` key recording, under a yolo ceiling, that native passthrough was applied and
/// may override the reported `perms`. Persisted like `SUBSTITUTION_TAG`, so
/// `request.json`, the stored `RunResult` and a later `rhand_result` never show bounded perms alone.
pub const PASSTHROUGH_TAG: &str = "rhand_native_passthrough";

/// One native channel in a RESOLVED request that rhand's permission flags do not control.
struct NativeChannel {
    /// Short channel name for the tag: `extra_args`, `request_env`, `route_env` or `allow_mcp`.
    kind: &'static str,
    /// What was applied and where it came from (named in warnings and refusals).
    what: String,
    /// How the caller removes it at its actual source.
    fix: String,
}

/// Native channels in a RESOLVED request that rhand's permission flags do not control: passthrough
/// arguments (appended after rhand's own flags, so they win), request env, and route env that
/// redirects the harness's config directory.
fn unverified_native_channels(req: &RunRequest, include_args: bool) -> Vec<NativeChannel> {
    let mut out = Vec::new();
    if req.disable_sandbox {
        out.push(NativeChannel {
            kind: "disable_sandbox",
            what: "disable_sandbox=true disables Muse's sandbox".into(),
            fix: "Remove disable_sandbox".into(),
        });
    }
    if req.allow_mcp {
        out.push(NativeChannel {
            kind: "allow_mcp",
            what: "allow_mcp=true permits user MCP outside shell/file restrictions".into(),
            fix: "Remove allow_mcp (when resuming a run that had it, set allow_mcp: false)".into(),
        });
    }
    if !req.extra_args.is_empty() {
        let (from, fix) = match &req.preset {
            Some(p) => (
                format!("preset '{p}'"),
                "Remove them from that preset (or choose another one)".to_string(),
            ),
            None => (
                req.role.as_ref().map_or_else(
                    || "the resolved configuration".to_string(),
                    |role| format!("role '{role}'"),
                ),
                "Remove them from the configuration that supplies them".to_string(),
            ),
        };
        out.push(NativeChannel {
            kind: "extra_args",
            what: if include_args {
                format!(
                    "native arguments `{}` (from {from})",
                    req.extra_args.join(" ")
                )
            } else {
                format!("native arguments (from {from})")
            },
            fix,
        });
    }
    if !req.env.is_empty() {
        let keys: Vec<&str> = req.env.keys().map(String::as_str).collect();
        out.push(NativeChannel {
            kind: "request_env",
            what: format!("request env ({})", keys.join(", ")),
            fix: "Launch without request env".to_string(),
        });
    }
    if let Some(route) = &req.route {
        let hits: Vec<&str> = CONFIG_REDIRECT_ENV
            .iter()
            .copied()
            .filter(|k| route.env_set.contains_key(*k))
            .collect();
        if !hits.is_empty() {
            out.push(NativeChannel {
                kind: "route_env",
                what: format!(
                    "route '{}' env {} (points the harness at a different native config)",
                    route.name,
                    hits.join(", ")
                ),
                fix: format!(
                    "Remove {} from route '{}' env_set in the config that defines it, or choose another \
                     route",
                    hits.join(", "),
                    route.name
                ),
            });
        }
        // Removing a redirect variable moves the harness just as surely (an unset HOME gives
        // the child no home at all).
        let unset: Vec<&str> = CONFIG_REDIRECT_ENV
            .iter()
            .copied()
            .filter(|k| route.env_unset.iter().any(|u| u == k))
            .collect();
        if !unset.is_empty() {
            out.push(NativeChannel {
                kind: "route_env",
                what: format!(
                    "route '{}' env_unset {} (moves the harness off its native config)",
                    route.name,
                    unset.join(", ")
                ),
                fix: format!(
                    "Remove {} from route '{}' env_unset in the config that defines it, or choose another \
                     route",
                    unset.join(", "),
                    route.name
                ),
            });
        }
    }
    out
}

/// What a ceiling check is deciding about.
enum CeilingSubject<'a> {
    /// A run about to launch (`rhand_run` / `rhand_start`). `explicit_native`: the caller sent
    /// `perms: "native"` itself, so it is refused rather than replaced by the ceiling level.
    Launch { explicit_native: bool },
    /// A run that already exists and is about to receive a message or a steer (DESIGN §7.2,
    /// R MB-H1). Its `request.json` is final, so nothing can be substituted: `native` is refused.
    Target { run_id: &'a str },
}

/// The ONE ceiling rule set. It runs at launch ([`resolve_launch`]) and, on the TARGET
/// run's `request.json`, for `rhand_send` and `rhand_inbox{steer}` ([`target_authority`]), so a
/// message can never steer a run that a launch under this ceiling would have been refused.
///
/// `native` passes no flags, so the child gets the harness's own default, which rhand cannot
/// bound. Hence, with ceiling C:
/// - C == yolo: nothing to bound; the request passes unchanged (with a warning when it carries
///   unverified native channels, so a bounded-looking `perms` is never the whole story).
/// - any unverified native channel (passthrough args, request env, config-redirecting route env)
///   under C < yolo: refused. A CLI-launched run can record `perms=workspace-write` while carrying
///   `--dangerously-skip-permissions`, so the request itself is inspected, not a tag.
/// - `native` under C < yolo: refused when explicit or when the subject is an existing run;
///   replaced by C, with a warning, when a launch omitted it or a preset set it.
/// - a level above C: refused. A `native` ceiling admits nothing, for the same reason.
///
/// Applies launch substitutions and returns an optional warning.
fn check_ceiling(
    req: &mut RunRequest,
    ceiling: Perms,
    subject: CeilingSubject<'_>,
) -> Result<Option<String>, RhandError> {
    let word = |p: Perms| {
        serde_json::to_value(p)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default()
    };
    let (this, target_note) = match &subject {
        CeilingSubject::Launch { .. } => ("this run".to_string(), String::new()),
        CeilingSubject::Target { run_id } => (
            format!("run {run_id}"),
            " The run is already launched, so its channels cannot be removed; a person at a \
             terminal can still message it with the `rhand` CLI, which has no ceiling."
                .to_string(),
        ),
    };
    let raise = "Only the operator can raise the ceiling: restart the server as \
                 `rhand mcp --max-perms yolo`, or set [mcp] max_perms = \"yolo\" in the user config \
                 (~/.config/rhand/config.toml; project files cannot raise it)";
    let channels = unverified_native_channels(req, ceiling == Perms::Yolo);
    let whats = channels
        .iter()
        .map(|c| c.what.as_str())
        .collect::<Vec<_>>()
        .join("; ");
    if ceiling == Perms::Yolo {
        // Passthrough is the operator's call here, but no surface may look bounded: the
        // launch response gets a warning, and the tag persists the same qualification in
        // request.json and the stored RunResult (so a later rhand_result shows it too).
        if channels.is_empty() {
            return Ok(None);
        }
        let perms = word(req.perms);
        let kinds = channels
            .iter()
            .map(|c| c.kind)
            .collect::<Vec<_>>()
            .join(",");
        req.tags.insert(
            PASSTHROUGH_TAG.into(),
            format!(
                "{kinds}: applied after rhand's flags under the operator's yolo ceiling; may override \
                 perms '{perms}', which describes rhand's own flags only"
            ),
        );
        let warning = match &subject {
            CeilingSubject::Launch { .. } => format!(
                "unverified native channels applied: {whats}; they are applied after rhand's flags and may \
                 override perms '{perms}', which describes rhand's own flags only (recorded in \
                 tags.{PASSTHROUGH_TAG})"
            ),
            CeilingSubject::Target { run_id } => format!(
                "run {run_id} carries unverified native channels: {whats}; they were applied after \
                 rhand's flags and may override its recorded perms '{perms}'. This message is bounded \
                 only by the operator's yolo ceiling"
            ),
        };
        return Ok(Some(warning));
    }
    if !channels.is_empty() {
        let fixes = channels
            .iter()
            .map(|c| c.fix.as_str())
            .collect::<Vec<_>>()
            .join(". ");
        let c = word(ceiling);
        let guidance = if req.allow_mcp {
            match &subject {
                CeilingSubject::Launch { .. } => "allow_mcp requires explicit authority and does not isolate MCP. Do not bypass this refusal with broader permissions or a different tool. If the task requires MCP access, stop and ask whoever can grant it.".into(),
                CeilingSubject::Target { .. } => "allow_mcp requires explicit authority and does not isolate MCP. The run is already launched, so this cannot be removed. Do not bypass this refusal with broader permissions or a different tool. Stop and ask whoever can grant access.".into(),
            }
        } else {
            format!("{raise}.")
        };
        let target_note = if req.allow_mcp { "" } else { &target_note };
        return Err(RhandError::Config(match &subject {
            CeilingSubject::Launch { .. } => format!(
                "refused: {this} carries {whats}. rhand cannot verify native arguments against the ceiling '{c}': \
                 they are applied after rhand's own permission flags and could override them. \
                 {fixes}. {guidance}"
            ),
            CeilingSubject::Target { .. } => format!(
                "refused: {this} carries {whats}. rhand cannot verify native arguments against the ceiling '{c}': \
                 they were applied after rhand's own permission flags and could override them, so a message \
                 or steer could drive that run beyond the ceiling. {guidance}{target_note}"
            ),
        }));
    }
    if ceiling == Perms::Native {
        return Err(RhandError::Config(format!(
            "refused: this MCP server's ceiling 'native' bounds nothing: native means \
             \"the harness's own default, which rhand cannot bound\", so no request can be shown to stay \
             under it. {raise}; to run with a real bound, set the ceiling to 'read-only' or \
             'workspace-write'.{target_note}"
        )));
    }
    if req.perms == Perms::Native {
        let c = word(ceiling);
        match subject {
            CeilingSubject::Launch {
                explicit_native: true,
            } => {
                return Err(RhandError::Config(format!(
                    "refused: perms 'native' is not allowed under this MCP server's ceiling '{c}'. \
                     Native means \"the harness's own default, which rhand cannot bound\". \
                     Request an explicit level '{c}' or lower (omit perms to get '{c}'). {raise}."
                )));
            }
            CeilingSubject::Target { run_id } => {
                return Err(RhandError::Config(format!(
                    "refused: run {run_id} has perms 'native' (the harness's own default, which rhand cannot \
                     bound), so a message or steer cannot be shown to stay within this MCP server's \
                     ceiling '{c}'. {raise}.{target_note}"
                )));
            }
            CeilingSubject::Launch {
                explicit_native: false,
            } => {}
        }
        req.perms = ceiling;
        req.provenance.insert("perms".into(), "mcp_ceiling".into());
        // Persisted in request.json and the RunResult, so a later rhand_result shows why.
        req.tags.insert(
            SUBSTITUTION_TAG.into(),
            format!("native->{}", word(ceiling)),
        );
        let warning = format!(
            "perms native -> {c} under the MCP ceiling: the request did not choose an explicit \
             level, and native (the harness's own default) cannot be bounded"
        );
        return Ok(Some(warning));
    }
    if perms_exceeds(req.perms, ceiling) {
        let (req_p, ceiling) = (word(req.perms), word(ceiling));
        return Err(RhandError::Config(match &subject {
            CeilingSubject::Launch { .. } => format!(
                "refused: this run resolves to perms '{req_p}', above this MCP server's ceiling '{ceiling}'. \
                 Request perms '{ceiling}' or lower. Only the operator can raise the ceiling: restart the server \
                 as `rhand mcp --max-perms {req_p}`, or set [mcp] max_perms = \"{req_p}\" in the user config \
                 (~/.config/rhand/config.toml; project files cannot raise it)."
            ),
            CeilingSubject::Target { run_id } => format!(
                "refused: run {run_id} was launched with perms '{req_p}', above this MCP server's ceiling \
                 '{ceiling}', so a message or steer could drive it beyond the ceiling. {raise}.{target_note}"
            ),
        }));
    }
    Ok(None)
}

/// The MCP target-authority check (DESIGN §7.2, R MB-H1): is `rhand_send` / `rhand_inbox{steer}`
/// to the run whose `request.json` is `req` within `ceiling`? Non-mutating. `Ok` carries the
/// passthrough warning a yolo ceiling attaches; `Err` names the target's channels, its perms and
/// the ceiling. The caller supplies the TARGET's request, never the caller's own.
pub fn target_authority(
    req: &RunRequest,
    run_id: &str,
    ceiling: Perms,
) -> Result<Option<String>, String> {
    check_ceiling(&mut req.clone(), ceiling, CeilingSubject::Target { run_id })
        .map_err(|e| e.to_string())
}

pub struct Server<B: Backend> {
    backend: B,
    client_info: RefCell<Option<Value>>,
    launcher_invoker: Invoker,
    tools: Vec<Value>,
}

/// Gate the resolved launch using request metadata before runtime or adapter inspection.
pub(crate) fn resolve_launch(
    backend: &impl Backend,
    overrides: &Overrides,
) -> Result<(RunRequest, Vec<String>, RolePolicy), RhandError> {
    backend.resolve_with_launch_authority(overrides, |req| {
        let preset_or_role_perms = req
            .provenance
            .get("perms")
            .is_some_and(|source| source.starts_with("preset:") || source.starts_with("role:"));
        let explicit_native = overrides.perms == Some(Perms::Native)
            || (overrides.resume_run.is_some()
                && req.perms == Perms::Native
                && !preset_or_role_perms);
        // These two values are typed call controls for the built-in API adapter.
        // Only that path may carry them under a bounded ceiling.
        let call_env: Vec<_> = if overrides.call.is_some() && req.harness == "api" {
            [rhand_config::API_BODY_ENV, "RHAND_API_MAX_TOKENS"]
                .into_iter()
                .filter_map(|name| req.env.remove_entry(name))
                .collect()
        } else {
            Vec::new()
        };
        let ceiling = check_ceiling(
            req,
            backend.max_perms(),
            CeilingSubject::Launch { explicit_native },
        );
        req.env.extend(call_env);
        ceiling.map_err(|error| {
            let scrub = rhand_runtime::redact::Scrubber::from_request_metadata(req);
            RhandError::Other(rhand_runtime::redact_secrets(
                &scrub.str(&error.to_string()),
            ))
        })
    })
}

fn error_response(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message.into()}})
}

fn ok_response(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

/// MCP tool result: pretty JSON as text (for clients that only read `content`)
/// plus the same JSON as `structuredContent`.
fn tool_result(outcome: Result<Value, RhandError>) -> Value {
    match outcome {
        Ok(payload) => json!({
            "content": [{"type": "text", "text": serde_json::to_string_pretty(&payload).unwrap_or_default()}],
            "structuredContent": payload,
            "isError": payload.get("admission").is_some_and(|v| v == "refused"),
        }),
        Err(RhandError::Admission(failure)) => tool_result(Ok(json!({
            "admission": "refused", "failure": failure,
            "checks": [{"name": "extra_args", "status": "refused", "failure": failure}],
        }))),
        Err(e) => {
            let payload = json!({"error": e.to_string()});
            json!({
                "content": [{"type": "text", "text": e.to_string()}],
                "structuredContent": payload,
                "isError": true,
            })
        }
    }
}

/// Put config-resolution warnings in the payload's `warnings` (ahead of a RunResult's own).
fn with_config_warnings(mut v: Value, config: Vec<String>) -> Value {
    if config.is_empty() {
        return v;
    }
    if let Value::Object(o) = &mut v {
        let mut all: Vec<Value> = config.into_iter().map(Value::String).collect();
        if let Some(Value::Array(own)) = o.get("warnings") {
            all.extend(own.iter().cloned());
        }
        o.insert("warnings".into(), Value::Array(all));
    }
    v
}

/// Payload for a wait that may not have settled.
fn wait_payload(
    outcome: WaitOutcome,
    run_dir: Option<&std::path::Path>,
) -> Result<Value, RhandError> {
    Ok(match outcome {
        WaitOutcome::Settled { result } => {
            let v = serde_json::to_value(&result)?;
            crate::hints::with_failure_hint(&result, v)
        }
        WaitOutcome::StillRunning { state } => json!({
            "outcome": "still_running",
            "run_id": state.run_id,
            "run_dir": run_dir,
            "state": state,
            "hint": "The run is still going and was NOT cancelled. Call rhand_wait with this run_id to keep waiting, or rhand_cancel to stop it.",
        }),
    })
}

struct PreparedLaunch {
    request: RunRequest,
    warnings: Vec<String>,
    plan: Option<rhand_runtime::admission::LaunchPlan>,
    role_policy: rhand_runtime::resume_policy::RolePolicy,
}

impl<B: Backend> Server<B> {
    pub fn new(backend: B) -> Self {
        Self::with_feedback(backend, false)
    }

    pub(crate) fn with_feedback(backend: B, local_feedback: bool) -> Self {
        let mut launcher_invoker = rhand_runtime::current_invoker();
        for evidence in &mut launcher_invoker.evidence {
            *evidence = format!("MCP server launcher at startup: {evidence}");
        }
        launcher_invoker.evidence.push(
            "invoker.kind describes the MCP server launcher; feedback submitter kind is unknown"
                .into(),
        );
        Server {
            backend,
            client_info: RefCell::new(None),
            launcher_invoker,
            tools: tools::enabled_tools(local_feedback),
        }
    }

    /// One raw input line -> optional response. Malformed JSON -> -32700.
    pub async fn handle_line(&self, line: &str) -> Option<Value> {
        match serde_json::from_str::<Value>(line) {
            Ok(v) => self.handle(v).await,
            Err(e) => Some(error_response(
                Value::Null,
                PARSE_ERROR,
                format!("parse error: {e}"),
            )),
        }
    }

    /// One parsed message -> optional response (`None` for notifications).
    pub async fn handle(&self, msg: Value) -> Option<Value> {
        let Some(obj) = msg.as_object() else {
            return Some(error_response(
                Value::Null,
                INVALID_REQUEST,
                "request must be a JSON object (batches are not supported)",
            ));
        };
        let method = obj.get("method").and_then(Value::as_str);
        let id = obj.get("id").cloned();
        // No method: a client response to something we never sent. Ignore.
        let method = method?;
        // No id (or a notifications/* method): notification, never answered.
        if id.is_none() || method.starts_with("notifications/") {
            return None;
        }
        let id = id.unwrap();
        let params = obj.get("params").cloned().unwrap_or(Value::Null);
        Some(match method {
            "initialize" => ok_response(id, self.initialize(&params)),
            "ping" => ok_response(id, json!({})),
            "tools/list" => ok_response(id, json!({"tools": self.tools})),
            "tools/call" => self.tools_call(id, &params).await,
            other => error_response(id, METHOD_NOT_FOUND, format!("method not found: {other}")),
        })
    }

    fn initialize(&self, params: &Value) -> Value {
        // Client identity is supplied by the client, never authentication or agent evidence.
        *self.client_info.borrow_mut() = params.get("clientInfo").cloned();
        let requested = params.get("protocolVersion").and_then(Value::as_str);
        let version = requested
            .filter(|v| SUPPORTED_VERSIONS.contains(v))
            .unwrap_or(SUPPORTED_VERSIONS[0]);
        json!({
            "protocolVersion": version,
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "rhand", "version": env!("CARGO_PKG_VERSION")},
            "instructions": "rhand runs other coding agents (Claude Code, Codex, Gemini CLI, declared CLIs) and reports honest, typed results. Start with rhand_list to see harnesses/presets/models, then rhand_run (blocking up to wait_secs) or rhand_start + rhand_wait for long work."
        })
    }

    async fn tools_call(&self, id: Value, params: &Value) -> Value {
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            return error_response(id, INVALID_PARAMS, "tools/call requires params.name");
        };
        if !self.tools.iter().any(|tool| tool["name"] == name) {
            return error_response(id, INVALID_PARAMS, format!("unknown tool '{name}'"));
        }
        let args = params.get("arguments").cloned().unwrap_or(Value::Null);
        if name == "rhand_wait" && args.get("event").is_some() {
            let payload = self.wait_event(&args).await;
            let is_error = matches!(
                payload.outcome,
                rhand_runtime::wait_event::WaitOutcomeKind::Error
            );
            return ok_response(
                id,
                json!({
                    "content": [{"type":"text", "text":serde_json::to_string_pretty(&payload).expect("serializable event")}],
                    "structuredContent":payload, "isError":is_error,
                }),
            );
        }
        ok_response(id, tool_result(self.dispatch(name, &args).await))
    }

    async fn wait_event(&self, args: &Value) -> rhand_runtime::WaitEvent {
        use rhand_runtime::wait_event::{
            parse_condition, WaitCondition, WaitEvent, WaitEventError,
        };
        let started = tokio::time::Instant::now();
        let parse = || {
            let m = check_args(args, &["run_id", "event", "wait_secs", "mail"])
                .map_err(|e| WaitEventError::invalid(e.to_string()))?;
            if m.contains_key("run_id") || m.contains_key("mail") {
                return Err(WaitEventError::invalid(
                    "event wait cannot include run_id or any mail field",
                ));
            }
            let secs = match m.get("wait_secs") {
                None => DEFAULT_WAIT_SECS,
                Some(v) => v.as_u64().filter(|s| *s >= 1).ok_or_else(|| {
                    WaitEventError::invalid("event wait_secs must be an integer >=1")
                })?,
            };
            let condition = parse_condition(m.get("event").cloned().unwrap_or(Value::Null))?;
            Ok((condition, secs))
        };
        let (condition, secs) = match parse() {
            Ok(a) => a,
            Err(e) => return WaitEvent::failure(started, None, e),
        };
        // The single effective source includes operator flag, user config and hosted host config.
        let ceiling = self.backend.max_perms();
        if matches!(condition, WaitCondition::Command { .. }) && ceiling != Perms::Yolo {
            let ceiling = serde_json::to_value(ceiling)
                .expect("serializable perms")
                .as_str()
                .unwrap()
                .to_owned();
            let mut error = WaitEventError::new("refused", format!("command event execution is not allowed under MCP ceiling '{ceiling}'"), "Use a file event or have the operator run the predicate externally. Only the operator may change the MCP ceiling.");
            error.ceiling = Some(ceiling);
            return WaitEvent::failure(started, None, error);
        }
        match self
            .backend
            .wait_event(condition, Duration::from_secs(secs))
            .await
        {
            Ok(event) => event,
            Err(e) => WaitEvent::failure(
                started,
                None,
                WaitEventError::new(
                    "check_failed",
                    e.to_string(),
                    "Use a backend that supports local event waits.",
                ),
            ),
        }
    }

    /// Resolve arguments and enforce the ceiling for both preview and launch.
    /// Keeps resolution warnings and the ceiling substitution in the preview and launch.
    fn prepare(&self, a: &tools::RunArgs) -> Result<PreparedLaunch, RhandError> {
        let (mut req, mut warnings, mut role_policy) = resolve_launch(&self.backend, &a.overrides)?;
        let scrub = self.backend.scrubber(&req)?;
        let scrub_error = |error: RhandError| RhandError::Other(scrub.str(&error.to_string()));
        // Mailbox runs need a harness that can hold its input open: refused before any run
        // record exists (DESIGN §9). The ceiling above is unchanged by `mailbox`.
        if req.mailbox {
            self.backend.check_mailbox(&req).map_err(scrub_error)?;
        }
        if a.mail_envelope {
            self.backend.check_mail_envelope().map_err(scrub_error)?;
        }
        if a.overrides.resume.is_some() {
            self.backend
                .recover_native_role(&mut req, &mut role_policy)
                .map_err(scrub_error)?;
        }
        for warning in &mut warnings {
            *warning = scrub.str(warning);
        }
        let mut plan = self.backend.prepare(&req).map_err(scrub_error)?;
        if let Some(plan) = &mut plan {
            plan.checks.insert(
                0,
                rhand_runtime::admission::AdmissionCheck {
                    name: "mcp_ceiling".into(),
                    status: rhand_runtime::admission::CheckStatus::Allowed,
                    failure: None,
                },
            );
            warnings.extend(plan.warnings.iter().cloned());
            plan.warnings = warnings.clone();
        }
        Ok(PreparedLaunch {
            request: req,
            warnings,
            plan,
            role_policy,
        })
    }

    fn launch(
        &self,
        args: &tools::RunArgs,
    ) -> Result<(rhand_runtime::RunHandle, Vec<String>, String), RhandError> {
        let PreparedLaunch {
            request: req,
            warnings,
            role_policy,
            ..
        } = self.prepare(args)?;
        let scrub = self.backend.scrubber(&req)?;
        let ack_request = req.clone();
        let handle = self
            .backend
            .start_with_role(req, args.mail_envelope, role_policy)
            .map_err(|e| RhandError::Other(scrub.str(&e.to_string())))?;
        let ack = scrub.str(&rhand_runtime::launch_ack::launch_ack(
            &handle.run_id,
            &ack_request,
            &args.overrides,
            &warnings,
        ));
        Ok((handle, warnings, ack))
    }

    /// `rhand_wait{mail:true}`: also returns when the run has pending mail for its caller. A
    /// settled result takes precedence (ARCHITECTURE §5). Changes nothing; never cancels.
    async fn wait_with_mail(&self, run_id: &str, secs: u64) -> Result<Value, RhandError> {
        let deadline = std::time::Instant::now() + Duration::from_secs(secs);
        loop {
            match self.backend.wait(run_id, Some(Duration::ZERO)).await? {
                settled @ WaitOutcome::Settled { .. } => return wait_payload(settled, None),
                still @ WaitOutcome::StillRunning { .. } => {
                    let messages = self.backend.caller_mail(run_id)?;
                    if !messages.is_empty() {
                        let id = match &still {
                            WaitOutcome::StillRunning { state } => state.run_id.clone(),
                            WaitOutcome::Settled { .. } => run_id.to_string(),
                        };
                        return Ok(json!({
                            "outcome": "mail",
                            "run_id": id,
                            "messages": messages,
                            "hint": "The run has mail for you and is still going (nothing was changed). Call rhand_inbox with take=true to read and consume it, then rhand_wait again.",
                        }));
                    }
                    if std::time::Instant::now() >= deadline {
                        return wait_payload(still, None);
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    async fn dispatch(&self, name: &str, args: &Value) -> Result<Value, RhandError> {
        match name {
            "rhand_describe" => {
                let a = tools::parse_describe_args(args)?;
                let PreparedLaunch {
                    request: req, plan, ..
                } = match self.prepare(&a) {
                    Ok(prepared) => prepared,
                    Err(error @ RhandError::Admission(_)) => return Err(error),
                    Err(error) => {
                        return Ok(json!({
                            "admission": "refused",
                            "checks": [{"name":"resolution_or_authority", "status":"refused",
                                "failure":{"message":error.to_string()}}],
                            "error": error.to_string(),
                        }))
                    }
                };
                let plan = plan.ok_or_else(|| {
                    RhandError::Unsupported(
                        "this backend does not support admission preview".into(),
                    )
                })?;
                let mut preview = plan.for_mcp(&req)?;
                if a.mail_envelope {
                    preview["mail_envelope"] = json!(true);
                }
                Ok(preview)
            }
            "rhand_run" | "rhand_call" => {
                let (a, foreground) = if name == "rhand_call" {
                    (tools::parse_call_args(args)?, true)
                } else {
                    (parse_run_args(args, true)?, false)
                };
                let (handle, warnings, ack) = self.launch(&a)?;
                let out = self
                    .backend
                    .wait(
                        &handle.run_id,
                        (!foreground).then(|| Duration::from_secs(a.wait_secs)),
                    )
                    .await?;
                let mut payload =
                    with_config_warnings(wait_payload(out, Some(&handle.dir))?, warnings);
                payload["ack"] = json!(ack);
                Ok(payload)
            }
            "rhand_start" => {
                let a = parse_run_args(args, false)?;
                let (handle, warnings, ack) = self.launch(&a)?;
                Ok(with_config_warnings(
                    json!({"run_id": handle.run_id, "run_dir": handle.dir, "ack": ack}),
                    warnings,
                ))
            }
            "rhand_status" => {
                let m = check_args(args, &["run_id"])?;
                Ok(serde_json::to_value(
                    self.backend.status(&req_str(m, "run_id")?)?,
                )?)
            }
            "rhand_adopt" => {
                let m = check_args(args, &["run_id", "reason"])?;
                let run_id = req_str(m, "run_id")?;
                let reason = tools::opt_str(m, "reason")?;
                Ok(serde_json::to_value(
                    self.backend.adopt(&run_id, reason.as_deref())?,
                )?)
            }
            "rhand_wait" => {
                let m = check_args(args, &["run_id", "wait_secs", "mail"])?;
                let secs = opt_u64(m, "wait_secs")?.unwrap_or(DEFAULT_WAIT_SECS);
                if tools::opt_bool(m, "mail")?.unwrap_or(false) {
                    return self.wait_with_mail(&req_str(m, "run_id")?, secs).await;
                }
                let out = self
                    .backend
                    .wait(&req_str(m, "run_id")?, Some(Duration::from_secs(secs)))
                    .await?;
                wait_payload(out, None)
            }
            "rhand_send" => {
                let m = check_args(args, &["run_id", "text", "mode", "key", "wait_secs"])?;
                let run_id = req_str(m, "run_id")?;
                let spec = crate::mail::SendSpec {
                    text: req_str(m, "text")?,
                    mode: tools::parse_mail_mode(tools::opt_str(m, "mode")?)?,
                    key: tools::opt_str(m, "key")?,
                };
                let wait = opt_u64(m, "wait_secs")?.map(Duration::from_secs);
                let ceiling = self.backend.max_perms();
                let authority = |req: &RunRequest| target_authority(req, &run_id, ceiling);
                self.backend
                    .send_mail(&run_id, &spec, wait, &authority)
                    .await
            }
            "rhand_inbox" => {
                let m = check_args(args, &["run_id", "take", "cancel", "steer"])?;
                let run_id = req_str(m, "run_id")?;
                let take = tools::opt_bool(m, "take")?.unwrap_or(false);
                let cancel = tools::opt_str(m, "cancel")?;
                let steer = tools::opt_str(m, "steer")?;
                let op = match (take, cancel, steer) {
                    (false, None, None) => InboxOp::List,
                    (true, None, None) => InboxOp::Take,
                    (false, Some(id), None) => InboxOp::Cancel(id),
                    (false, None, Some(id)) => InboxOp::Steer(id),
                    _ => return Err(RhandError::Config(
                        "rhand_inbox takes at most one of take, cancel, steer. Omit all three to \
                             list the mailbox"
                            .into(),
                    )),
                };
                let ceiling = self.backend.max_perms();
                let authority = |req: &RunRequest| target_authority(req, &run_id, ceiling);
                self.backend.inbox(&run_id, &op, &authority)
            }
            "rhand_cancel" => {
                let m = check_args(args, &["run_id"])?;
                let mut c = self.backend.cancel(&req_str(m, "run_id")?)?;
                let note = crate::hints::cancel_outcome_note(&c.outcome);
                c.outcome = crate::hints::cancel_outcome_word(&c.outcome).to_string();
                let mut v = serde_json::to_value(c)?;
                if let (Value::Object(o), Some(n)) = (&mut v, note) {
                    o.insert("note".into(), json!(n));
                }
                Ok(v)
            }
            "rhand_result" => {
                let m = check_args(args, &["run_id"])?;
                let run_id = req_str(m, "run_id")?;
                match self.backend.result(&run_id)? {
                    Some(r) => Ok(crate::hints::with_failure_hint(
                        &r,
                        serde_json::to_value(&r)?,
                    )),
                    None => Ok(json!({
                        "outcome": "not_settled",
                        "run_id": run_id,
                        "state": self.backend.status(&run_id)?,
                        "hint": "No result yet. Use rhand_wait to block for it.",
                    })),
                }
            }
            "rhand_list" => {
                let m = check_args(args, &["what", "limit"])?;
                let limit = opt_u64(m, "limit")?
                    .map(|n| n as usize)
                    .unwrap_or(DEFAULT_LIST_LIMIT);
                self.backend.list(&req_str(m, "what")?, limit)
            }
            "rhand_logs" => {
                let m = check_args(args, &["run_id", "after_seq"])?;
                self.backend
                    .logs(&req_str(m, "run_id")?, opt_u64(m, "after_seq")?)
            }
            "rhand_sessions" => {
                let m = check_args(args, &["action", "harness", "id", "limit"])?;
                let q = crate::backend::SessionsQuery {
                    action: req_str(m, "action")?,
                    harness: tools::opt_str(m, "harness")?,
                    id: tools::opt_str(m, "id")?,
                    limit: opt_u64(m, "limit")?
                        .map(|n| n as usize)
                        .unwrap_or(tools::DEFAULT_SESSIONS_LIMIT),
                };
                self.backend.sessions(&q)
            }
            "rhand_feedback" => {
                let m = check_args(args, &["kind", "text", "file", "command", "run_id"])?;
                let kind = tools::opt_str(m, "kind")?
                    .unwrap_or_else(|| "other".into())
                    .parse()?;
                let text = tools::opt_str(m, "text")?;
                let file = tools::opt_str(m, "file")?;
                let source = match (&text, &file) {
                    (Some(text), None) => rhand_runtime::feedback::Source::Text(text),
                    (None, Some(file)) => {
                        rhand_runtime::feedback::Source::File(std::path::Path::new(file))
                    }
                    _ => {
                        return Err(RhandError::Config(
                            "pass exactly one of 'text' or 'file' for feedback".into(),
                        ))
                    }
                };
                let run_id = tools::opt_str(m, "run_id")?;
                if run_id.as_ref().is_some_and(|id| id.trim().is_empty()) {
                    return Err(RhandError::Config("feedback 'run_id' must be non-empty; omit it or list ids with rhand_list what=runs".into()));
                }
                let mut invoker = self.launcher_invoker.clone();
                invoker.evidence.push("submitted via MCP".into());
                invoker
                    .evidence
                    .push(match self.client_info.borrow().as_ref() {
                        Some(info) => format!("MCP clientInfo (self-reported): {info}"),
                        None => "MCP clientInfo not provided; client identity unknown".into(),
                    });
                self.backend.feedback(
                    rhand_runtime::feedback::Submission {
                        kind,
                        source,
                        command: tools::opt_str(m, "command")?,
                        run_id: run_id.as_deref(),
                    },
                    invoker,
                )
            }
            "rhand_feedback_list" => {
                let m = check_args(args, &["limit"])?;
                let limit = opt_u64(m, "limit")?.unwrap_or(20) as usize;
                self.backend.feedback_list(limit)
            }
            other => Err(RhandError::Other(format!("tool '{other}' has no handler"))),
        }
    }
}
