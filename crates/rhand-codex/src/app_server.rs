//! Held codex driver: `codex app-server --listen stdio://`, selected only by `--mailbox`
//! (mailbox DESIGN §3.3). Verified against codex-cli 0.163.0 (`codex app-server
//! generate-json-schema` plus the wire captures in `fixtures/codex/app-server-*.wire.jsonl`).
//!
//! Wire: JSON-RPC over JSONL with no `jsonrpc` header. `initialize` -> `initialized` ->
//! `thread/start` (or `thread/resume`) -> `turn/start` for the prompt, then `turn/start`,
//! `turn/steer` or `turn/interrupt` per delivery, each carrying `clientUserMessageId` = the
//! rhand message id. The session is pure: it only turns stdout lines and deliveries into
//! frames, events and receipts; the supervisor owns every pipe, file and clock.
//!
//! Receipts (DESIGN §1.2): `delivered` = the JSON-RPC success response to the request that
//! carried the message, naming the turn it started (`turn/start`) or the steered turn
//! (`turn/steer`); any other success shape is a `protocol_error`, never delivery (MBS-H1);
//! `consumed` = `item/started{userMessage, clientId:<id>}`; `rejected` =
//! a JSON-RPC error. The one stale-steer retry: a `turn/steer` refused with `no active turn to
//! steer` yields a `Rejected` receipt whose detail starts with [`RETRY_AS_TURN`]; the next
//! delivery of that id is always sent as a `turn/start`, which cannot hit that error, so a second
//! rejection of the same message is final.
//!
//! Outcome honesty (MBS-H1): every delivery is a numbered claim. A native refusal of a claim newer
//! than every accepted one bars success on any earlier turn until newer work is accepted, so a
//! run whose latest work could not start never settles `succeeded` with an earlier answer.

use crate::parse::classify;
use rhand_core::*;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

/// Every held codex run warns (DESIGN §3.3).
pub const EXPERIMENTAL_WARNING: &str =
    "codex app-server is experimental upstream; held codex runs use it";

/// Every held codex run warns: held mode always sends `approvalPolicy: never` (DESIGN §3.3,
/// conservative and unconditional; rhand builds no profile or config resolver).
pub const APPROVAL_NEVER_WARNING: &str = "held codex uses approval policy never; codex exec may instead route approvals through auto review if your config or profile enables it";

/// exec's git-repo opt-out. In held mode rhand consumes it (app-server has no such flag).
pub const SKIP_GIT_REPO_CHECK: &str = "--skip-git-repo-check";

/// `clientUserMessageId` prefix of the prompt turn; never a mailbox message id (UUIDv7).
pub const PROMPT_ID_PREFIX: &str = "prompt:";

/// Detail prefix of the one retryable rejection (a stale steer, B P4). Any other `Rejected`
/// receipt from this adapter is final.
pub const RETRY_AS_TURN: &str = "retry_as_turn:";

/// The native refusal of a steer that lost the race against `turn/completed` (B P4, free probe).
pub const STALE_STEER: &str = "no active turn to steer";

/// `-c` keys whose value rhand sets over RPC, and when it does (DESIGN §3.3 `-c` row).
const RPC_FIELDS: &[(&str, &str)] = &[
    ("model", "thread/start.model (from --model)"),
    (
        "model_reasoning_effort",
        "turn/start.effort (from --effort)",
    ),
    ("sandbox_mode", "thread/start.sandbox (from --perms)"),
    (
        "approval_policy",
        "thread/start.approvalPolicy (always \"never\" in held mode)",
    ),
    (
        "developer_instructions",
        "thread/start.developerInstructions (from --persona)",
    ),
];

fn rpc_field_is_set(key: &str, req: &RunRequest) -> bool {
    match key {
        "model" => req.model.is_some(),
        "model_reasoning_effort" => req.effort.is_some(),
        "sandbox_mode" => req.perms != Perms::Native,
        "approval_policy" => true,
        "developer_instructions" => req.persona.is_some(),
        _ => false,
    }
}

/// The `key` of every `-c key=value` / `--config key=value` / `--config=key=value` /
/// `-ckey=value` / `-c=key=value` in `args`. The last is clap's optional `=` after a short
/// option, which the real codex parser accepts and applies (MBS-M2).
fn config_keys(args: &[String]) -> Vec<String> {
    let mut keys = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        let kv = if a == "-c" || a == "--config" {
            i += 1;
            args.get(i).map(String::as_str)
        } else if let Some(rest) = a.strip_prefix("--config=") {
            Some(rest)
        } else if a.starts_with("-c") && !a.starts_with("--") && a.len() > 2 {
            let rest = &a[2..];
            Some(rest.strip_prefix('=').unwrap_or(rest))
        } else {
            None
        };
        if let Some(kv) = kv {
            let key = kv.split_once('=').map_or(kv, |(k, _)| k).trim();
            keys.push(key.to_string());
        }
        i += 1;
    }
    keys
}

/// The sandbox `thread/start` gets, from exec's perms table (`lib.rs` `command`): `native`
/// passes nothing; yolo is exec's `--dangerously-bypass-approvals-and-sandbox`.
pub fn sandbox_for(perms: Perms) -> Option<&'static str> {
    match perms {
        Perms::Native => None,
        Perms::ReadOnly => Some("read-only"),
        Perms::WorkspaceWrite => Some("workspace-write"),
        Perms::Yolo => Some("danger-full-access"),
    }
}

/// Request checks shared by `held_command` and `held_session`. Pure.
fn validate(req: &RunRequest) -> Result<(), RhandError> {
    crate::validate_resume(req).map_err(|failure| RhandError::Unsupported(failure.message))?;
    if req.persona.is_some() && req.resume.is_some() {
        return Err(RhandError::Unsupported(
            "codex persona on --resume is unverified: a live capture showed persona instructions had no observable effect on a resumed thread. Start a fresh run with the persona, or put the instructions in the prompt".into(),
        ));
    }
    if let Some(effort) = &req.effort {
        if !crate::EFFORTS.contains(&effort.as_str()) {
            return Err(RhandError::Unsupported(format!(
                "codex effort '{effort}' is not one of: {} (model-dependent; for another value pass it natively via extra args: -c model_reasoning_effort={effort})",
                crate::EFFORTS.join(", ")
            )));
        }
    }
    let keys = config_keys(&req.extra_args);
    for (key, field) in RPC_FIELDS {
        if rpc_field_is_set(key, req) && keys.iter().any(|k| k == key) {
            return Err(RhandError::Other(format!(
                "held codex: extra args set `-c {key}=...`, but rhand already sets {field} over RPC; set it once (drop the `-c {key}` override, or drop the rhand option). Which one codex would apply is not something rhand relies on"
            )));
        }
    }
    Ok(())
}

/// Stage 1 (DESIGN §3.1): the pure held command. Reads no files; `stdin: None` (the supervisor
/// keeps the pipe). `--skip-git-repo-check` is consumed here, never forwarded.
pub fn command(req: &RunRequest, ctx: &LaunchContext) -> Result<CommandSpec, RhandError> {
    validate(req)?;
    let mut args: Vec<String> = vec!["app-server".into(), "--listen".into(), "stdio://".into()];
    crate::add_web_search_args(req, &mut args);
    args.extend(
        req.extra_args
            .iter()
            .filter(|a| a.as_str() != SKIP_GIT_REPO_CHECK)
            .cloned(),
    );
    Ok(CommandSpec {
        program: ctx.binary.clone(),
        args,
        stdin: None,
        env_set: Default::default(),
        env_unset: session_env::unset(),
        cwd: req.cwd.clone(),
        files: Vec::new(),
    })
}

/// Codex 0.165.0's repo-root check: an ancestor `.git` file, or a directory containing HEAD.
pub fn in_git_work_tree(dir: &Path) -> bool {
    let base = if dir.is_dir() {
        dir
    } else if let Some(parent) = dir.parent() {
        parent
    } else {
        return false;
    };
    base.ancestors().any(|ancestor| {
        let dot_git = ancestor.join(".git");
        dot_git.exists() && (!dot_git.is_dir() || dot_git.join("HEAD").exists())
    })
}

/// exec's git check, reproduced before spawn (DESIGN §3.3, F13): required unless `--perms yolo`
/// or `-- --skip-git-repo-check`. Reads the filesystem, so it runs in stage 2.
pub fn git_check(req: &RunRequest) -> Result<(), RhandError> {
    if req.perms == Perms::Yolo || req.extra_args.iter().any(|a| a == SKIP_GIT_REPO_CHECK) {
        return Ok(());
    }
    let cwd = match &req.cwd {
        Some(c) => c.clone(),
        None => std::env::current_dir()?,
    };
    if in_git_work_tree(&cwd) {
        return Ok(());
    }
    Err(RhandError::Other(format!(
        "git_repo_required: held codex keeps codex exec's git-repo check, and {} is not inside a git work tree. To run here anyway, opt out per run: `rhand run ... -- --skip-git-repo-check` (rhand consumes the flag; app-server has none), or use `--perms yolo`, which skips the check as exec's bypass flag does. Do not move the run into an unrelated git repository to satisfy the check",
        cwd.display()
    )))
}

/// Billing evidence and the `require_billing` refusal, shared with the exec parser. Reads
/// `$CODEX_HOME/auth.json` (`auth_mode` only), so in held mode it runs only after the hosted
/// checks (DESIGN §3.1 step 3).
pub fn billing_check(req: &RunRequest) -> (Option<String>, Option<Failure>) {
    let billing = crate::codex_home(Some(req))
        .and_then(|h| crate::auth_mode(&h))
        .map(|m| format!("codex auth.json auth_mode={m}"));
    let keys = crate::BILLING_SENSITIVE_ENV
        .iter()
        .filter(|k| crate::child_env_var(Some(req), k).is_some())
        .map(|k| k.to_string())
        .collect::<Vec<_>>();
    let mut abort = None;
    if req.require_billing == Some(Billing::Subscription) {
        if let Some(e) = billing
            .clone()
            .filter(|e| crate::billing_of(e, &keys) == Some(Billing::Payg))
        {
            let mut f = Failure::new(
                FailureClass::BillingMismatch,
                format!("require_billing=subscription, but {e} (an API key pays). Run `codex login` with ChatGPT, or point CODEX_HOME at a ChatGPT login"),
                "adapter",
            );
            f.native_code = Some(e.rsplit('=').next().unwrap_or_default().to_string());
            abort = Some(f);
        }
    }
    (billing, abort)
}

/// Stage 2 (DESIGN §3.1): the session factory, called only after `child_env` and
/// `host::check_run`. This is where the git check and the billing reader run.
pub fn session(req: &RunRequest, ctx: &LaunchContext) -> Result<Box<dyn HeldSession>, RhandError> {
    validate(req)?;
    git_check(req)?;
    let run = ctx
        .run_dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut cfg = HeldConfig::from_request(req, format!("{PROMPT_ID_PREFIX}{run}"));
    let (billing, abort) = billing_check(req);
    cfg.billing = billing;
    cfg.abort = abort;
    Ok(Box::new(AppServerSession::new(cfg)))
}

/// Everything the session needs from the request, resolved once. Public so replay tests can
/// build a session without a run dir.
#[derive(Debug, Clone, Default)]
pub struct HeldConfig {
    pub prompt: String,
    /// `clientUserMessageId` of the prompt turn.
    pub prompt_id: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub sandbox: Option<&'static str>,
    pub developer_instructions: Option<String>,
    pub output_schema: Option<Value>,
    pub cwd: Option<String>,
    pub resume: Option<String>,
    pub billing: Option<String>,
    pub abort: Option<Failure>,
    pub context_budget: Option<ContextBudget>,
}

impl HeldConfig {
    pub fn from_request(req: &RunRequest, prompt_id: String) -> Self {
        HeldConfig {
            prompt: req.prompt.clone(),
            prompt_id,
            model: req.model.clone(),
            effort: req.effort.clone(),
            sandbox: sandbox_for(req.perms),
            developer_instructions: req.persona.as_ref().map(|p| p.system_prompt.clone()),
            output_schema: req.output_schema.clone(),
            cwd: req.cwd.as_ref().map(|c| c.to_string_lossy().into_owned()),
            resume: req.resume.clone(),
            billing: None,
            abort: None,
            context_budget: req.context_budget,
        }
    }
}

/// One of our requests awaiting its response.
#[derive(Debug, Clone)]
enum Pending {
    Initialize,
    Thread,
    /// `msg` is `None` for the prompt turn.
    TurnStart {
        msg: Option<String>,
    },
    /// `turn` is the `expectedTurnId` the steer named; the response must name the same turn.
    Steer {
        msg: String,
        turn: String,
    },
    /// `turn` is the turn the interrupt targeted; its response touches only that turn.
    Interrupt {
        turn: String,
    },
}

/// A frame held until the turn state allows it (counts toward the close frontier: `phase()`
/// stays `InTurn` while any is held).
#[derive(Debug, Clone)]
enum Deferred {
    /// Steer into the turn whose `turn/start` response has not arrived yet.
    Steer { msg: String, text: String },
    /// Start a turn once the active one ends (restart, a queue item while busy, a stale-steer retry).
    Start { msg: String, text: String },
}

/// The newest turn this process saw begin.
#[derive(Debug, Clone)]
struct CurrentTurn {
    id: String,
    /// It began by `turn/started` while a `turn/start` was outstanding, and no response has
    /// named it yet: the one response that may still claim it.
    claimable: bool,
    /// Its `turn/completed` arrived; `last_turn` holds the outcome.
    ended: bool,
}

#[derive(Debug, Clone)]
enum TurnEnd {
    Completed,
    Failed(Failure),
}

/// codex `TokenUsageBreakdown` (camelCase), kept raw so the resume baseline can be subtracted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct RawUsage {
    input: u64,
    cached: u64,
    cache_write: u64,
    output: u64,
    reasoning: u64,
}

impl RawUsage {
    fn from(v: &Value) -> Option<Self> {
        let g = |k: &str| v.get(k).and_then(Value::as_u64);
        Some(RawUsage {
            input: g("inputTokens")?,
            cached: g("cachedInputTokens").unwrap_or(0),
            cache_write: g("cacheWriteInputTokens").unwrap_or(0),
            output: g("outputTokens")?,
            reasoning: g("reasoningOutputTokens").unwrap_or(0),
        })
    }
    fn minus(self, b: RawUsage) -> RawUsage {
        RawUsage {
            input: self.input.saturating_sub(b.input),
            cached: self.cached.saturating_sub(b.cached),
            cache_write: self.cache_write.saturating_sub(b.cache_write),
            output: self.output.saturating_sub(b.output),
            reasoning: self.reasoning.saturating_sub(b.reasoning),
        }
    }
    /// codex `inputTokens` includes the cached part; rhand's classes are disjoint (exec parity,
    /// `parse::usage_from_native`).
    fn to_usage(self) -> Usage {
        Usage {
            input_tokens: Some(self.input.saturating_sub(self.cached)),
            output_tokens: Some(self.output),
            cache_read_tokens: Some(self.cached),
            cache_write_tokens: Some(self.cache_write),
            reasoning_tokens: Some(self.reasoning),
            cost_usd: None,
            cost_source: None,
        }
    }
}

/// The held codex session (DESIGN §3.3, §2.3 "Codex").
pub struct AppServerSession {
    cfg: HeldConfig,
    context_stop: Option<Failure>,
    context_interrupted_turn: Option<String>,
    partial_text: String,
    context_seen: bool,
    peak_context_input: u64,
    next_id: u64,
    pending: BTreeMap<u64, Pending>,
    deferred: Vec<Deferred>,
    /// Interrupt the active turn as soon as its id is known (restart during a pending turn/start).
    interrupt_when_known: bool,
    thread_id: Option<String>,
    selected_model: Option<String>,
    source_line: u64,
    terminal_line: Option<u64>,
    /// Notifications awaiting correlated thread/turn responses, bounded independently of raw capture.
    early: Vec<(u64, String, Value)>,
    early_bytes: usize,
    ignored_notifications: u64,
    ambiguous_terminal: Option<u64>,
    session_started: bool,
    /// The one current turn (MBD-H1): the newest turn this process saw begin. Only its end,
    /// answer and failure count; a signal naming any other turn is a Notice.
    current: Option<CurrentTurn>,
    /// Turns this process started or saw start (for the usage baseline and `finish`).
    own_turns: HashSet<String>,
    turns_started: u32,
    restart_interrupts: HashSet<String>,
    delivered_ids: HashSet<String>,
    consumed: HashSet<String>,
    stale_rejections: HashMap<String, u32>,
    retry_as_turn: HashSet<String>,
    idle_proved: bool,
    /// Claim order of each message id's latest delivery (the prompt turn is claim 0). Success
    /// is judged on the latest claimed work only (MBS-H1).
    claims: HashMap<String, u64>,
    next_claim: u64,
    /// The newest claim the harness accepted with a well-formed response.
    accepted_claim: u64,
    /// The newest refused claim that is newer than every accepted one. While set, no earlier
    /// turn can stand as the run's success: later work was claimed and could not start.
    refused_claim: Option<(u64, Failure)>,
    last_turn: Option<(String, TurnEnd)>,
    turn_final_answer: Option<String>,
    turn_plain_text: Option<String>,
    proved_text: Option<String>,
    turn_failure: Option<Failure>,
    fatal: Option<Failure>,
    closed: bool,
    total: Option<RawUsage>,
    baseline: Option<RawUsage>,
    own_usage_seen: bool,
    warnings: Vec<String>,
    declined_methods: HashSet<String>,
}

fn text_input(text: &str) -> Value {
    json!([{ "type": "text", "text": text, "text_elements": [] }])
}

fn frame(v: &Value) -> String {
    serde_json::to_string(v).expect("serde_json::Value always serializes")
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        s.chars().take(n).collect::<String>() + "…"
    }
}

fn s(v: &Value, k: &str) -> Option<String> {
    v.get(k).and_then(Value::as_str).map(str::to_string)
}

/// A failure from codex's `TurnError{message, codexErrorInfo, additionalDetails}`. The message is
/// classified first (reset times, fixed native refusals), then `codexErrorInfo` sets the class.
pub fn failure_from_turn_error(err: &Value, source: &str) -> Failure {
    let message = s(err, "message").unwrap_or_else(|| "codex turn error with no message".into());
    let details = s(err, "additionalDetails").filter(|d| !d.is_empty() && *d != message);
    let full = match &details {
        Some(d) => format!("{message} ({d})"),
        None => message.clone(),
    };
    let mut f = classify(&message, source);
    if f.class == FailureClass::Unknown {
        if let Some(d) = &details {
            f = classify(d, source);
        }
    }
    if f.native_code.as_deref() == Some("session_busy") {
        return f;
    }
    f.message = truncate(&full, 1000);
    use FailureClass::*;
    let set = |f: &mut Failure, class, retryable, code: String| {
        f.class = class;
        f.retryable = retryable;
        f.native_code = Some(code);
    };
    match err.get("codexErrorInfo") {
        Some(Value::String(code)) => {
            let mapped = match code.as_str() {
                "contextWindowExceeded" => Some((ContextOverflow, false)),
                "sessionBudgetExceeded" | "usageLimitExceeded" => Some((UsageLimit, false)),
                "rateLimitExceeded" => Some((RateLimit, true)),
                "flexUnavailable" | "serverOverloaded" | "internalServerError" => {
                    Some((Overloaded, true))
                }
                "unauthorized" => Some((Auth, false)),
                "badRequest"
                | "misalignmentPolicyViolation"
                | "tooManyDenials"
                | "sandboxError" => Some((InvalidRequest, false)),
                "cyberPolicy" => {
                    set(&mut f, InvalidRequest, false, "content_flagged".into());
                    None
                }
                "threadRollbackFailed" => Some((ProtocolError, false)),
                // "other" and future values keep the message classification.
                _ => None,
            };
            if let Some((class, retryable)) = mapped {
                set(&mut f, class, retryable, code.clone());
            } else if f.native_code.is_none() {
                f.native_code = Some(code.clone());
            }
        }
        Some(Value::Object(m)) => {
            if let Some((key, inner)) = m.iter().next() {
                let status = inner.get("httpStatusCode").and_then(Value::as_u64);
                let code = match status {
                    Some(st) => format!("{key}:{st}"),
                    None => key.clone(),
                };
                let mapped = match (key.as_str(), status) {
                    ("activeTurnNotSteerable", _) => Some((InvalidRequest, false)),
                    (_, Some(401 | 403)) => Some((Auth, false)),
                    (_, Some(429)) => Some((RateLimit, true)),
                    (_, Some(st)) if st >= 500 => Some((Overloaded, true)),
                    (_, Some(400)) => Some((InvalidRequest, false)),
                    _ => None,
                };
                match mapped {
                    Some((class, retryable)) => set(&mut f, class, retryable, code),
                    None => {
                        if f.native_code.is_none() {
                            f.native_code = Some(code);
                        }
                    }
                }
            }
        }
        _ => {}
    }
    if f.class == UsageLimit && f.reset_at.is_none() {
        f.reset_at =
            crate::parse::parse_try_again_at(&message, chrono::Local::now()).map(|(t, _)| t);
    }
    f
}

/// The immediate answer to a server->client request rhand does not serve (DESIGN §3.3
/// "Unattended client requests", NT §4.1): a decline in the request's own response shape where
/// one exists (schema of codex 0.163.0), else a JSON-RPC error. Never left unanswered.
pub fn decline_response(method: &str, id: &Value) -> Value {
    let result = match method {
        "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" => {
            Some(json!({ "decision": "decline" }))
        }
        // Grants nothing: the decline of a permission request.
        "item/permissions/requestApproval" => Some(json!({ "permissions": {}, "scope": "turn" })),
        "mcpServer/elicitation/request" => Some(json!({ "action": "decline", "content": null })),
        "item/tool/call" => Some(json!({
            "contentItems": [{ "type": "inputText", "text": "rhand held session serves no client-side tools" }],
            "success": false
        })),
        // v1 approval requests.
        "applyPatchApproval" | "execCommandApproval" => Some(json!({ "decision": "denied" })),
        // No decline shape (user input, auth refresh, attestation, current time, unknown): error.
        _ => None,
    };
    match result {
        Some(r) => json!({ "id": id, "result": r }),
        None => json!({
            "id": id,
            "error": {
                "code": -32601,
                "message": format!("rhand held session does not serve `{method}`; answer it natively (codex config) or run without --mailbox")
            }
        }),
    }
}

/// Notifications that carry nothing rhand normalizes (status, progress, deltas, account).
const QUIET_METHODS: &[&str] = &[
    "thread/status/changed",
    "thread/readState/changed",
    "thread/settings/updated",
    "thread/name/updated",
    "thread/goal/updated",
    "thread/goal/cleared",
    "thread/queue/changed",
    "thread/environment/connected",
    "thread/environment/disconnected",
    "mcpServer/startupStatus/updated",
    "account/rateLimits/updated",
    "account/updated",
    "remoteControl/status/changed",
    "turn/moderationMetadata",
    "turn/diff/updated",
    "turn/plan/updated",
    "item/agentMessage/delta",
    "item/plan/delta",
    "item/reasoning/summaryTextDelta",
    "item/reasoning/summaryPartAdded",
    "item/reasoning/textDelta",
    "item/commandExecution/outputDelta",
    "item/commandExecution/terminalInteraction",
    "item/fileChange/outputDelta",
    "item/fileChange/patchUpdated",
    "item/mcpToolCall/progress",
    "serverRequest/resolved",
    "hook/started",
    "hook/completed",
    "skills/changed",
    "app/list/updated",
    "fs/changed",
    "model/safetyBuffering/updated",
];

fn tool_call(item: &Value) -> Option<EventKind> {
    let call_id = s(item, "id");
    let input = |k: &str| item.get(k).cloned().unwrap_or(Value::Null);
    let (name, input) = match item.get("type")?.as_str()? {
        "commandExecution" => ("shell".to_string(), json!({ "command": input("command") })),
        "mcpToolCall" => (
            format!(
                "{}.{}",
                s(item, "server").unwrap_or_default(),
                s(item, "tool").unwrap_or_default()
            ),
            input("arguments"),
        ),
        "fileChange" => ("file_change".into(), input("changes")),
        "webSearch" => ("web_search".into(), json!({ "query": input("query") })),
        "dynamicToolCall" => (
            format!("dynamic.{}", s(item, "tool").unwrap_or_default()),
            input("arguments"),
        ),
        "collabAgentToolCall" => (
            format!("collab.{}", s(item, "tool").unwrap_or_default()),
            json!({ "prompt": input("prompt"), "receivers": input("receiverThreadIds") }),
        ),
        _ => return None,
    };
    Some(EventKind::ToolCall {
        call_id,
        name,
        input,
    })
}

fn tool_result(item: &Value) -> Option<EventKind> {
    let call_id = s(item, "id");
    let status = s(item, "status").unwrap_or_default();
    let failed = matches!(status.as_str(), "failed" | "declined");
    let (output, is_error) = match item.get("type")?.as_str()? {
        "commandExecution" => (
            s(item, "aggregatedOutput").unwrap_or_default(),
            failed
                || item
                    .get("exitCode")
                    .and_then(Value::as_i64)
                    .is_some_and(|c| c != 0),
        ),
        "mcpToolCall" => {
            let out = match (item.get("error"), item.get("result")) {
                (Some(e), _) if !e.is_null() => s(e, "message").unwrap_or_else(|| e.to_string()),
                (_, Some(r)) if !r.is_null() => {
                    r.get("content").map(|c| c.to_string()).unwrap_or_default()
                }
                _ => String::new(),
            };
            (out, failed)
        }
        "dynamicToolCall" => (
            item.get("contentItems")
                .map(|c| c.to_string())
                .unwrap_or_default(),
            failed || item.get("success").and_then(Value::as_bool) == Some(false),
        ),
        "fileChange" | "collabAgentToolCall" => (status, failed),
        "webSearch" => return None,
        _ => return None,
    };
    Some(EventKind::ToolResult {
        call_id,
        output,
        is_error,
    })
}

fn joined_text(v: Option<&Value>) -> String {
    match v {
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(|x| x.as_str().map(str::to_string).or_else(|| s(x, "text")))
            .collect::<Vec<_>>()
            .join("\n"),
        Some(Value::String(t)) => t.clone(),
        _ => String::new(),
    }
}

impl AppServerSession {
    pub fn new(cfg: HeldConfig) -> Self {
        AppServerSession {
            cfg,
            next_id: 1,
            pending: BTreeMap::new(),
            deferred: Vec::new(),
            context_stop: None,
            context_interrupted_turn: None,
            partial_text: String::new(),
            context_seen: false,
            peak_context_input: 0,
            interrupt_when_known: false,
            thread_id: None,
            selected_model: None,
            source_line: 0,
            terminal_line: None,
            early: Vec::new(),
            early_bytes: 0,
            ignored_notifications: 0,
            ambiguous_terminal: None,
            session_started: false,
            current: None,
            own_turns: HashSet::new(),
            turns_started: 0,
            restart_interrupts: HashSet::new(),
            delivered_ids: HashSet::new(),
            consumed: HashSet::new(),
            stale_rejections: HashMap::new(),
            retry_as_turn: HashSet::new(),
            idle_proved: false,
            claims: HashMap::new(),
            next_claim: 0,
            accepted_claim: 0,
            refused_claim: None,
            last_turn: None,
            turn_final_answer: None,
            turn_plain_text: None,
            proved_text: None,
            turn_failure: None,
            fatal: None,
            closed: false,
            total: None,
            baseline: None,
            own_usage_seen: false,
            warnings: vec![
                EXPERIMENTAL_WARNING.to_string(),
                APPROVAL_NEVER_WARNING.to_string(),
            ],
            declined_methods: HashSet::new(),
        }
    }

    fn request(&mut self, step: &mut Step, method: &str, params: Value, p: Pending) {
        let id = self.next_id;
        self.next_id += 1;
        step.writes.push(frame(
            &json!({ "id": id, "method": method, "params": params }),
        ));
        if !matches!(p, Pending::Initialize | Pending::Thread) {
            // Any claim on work invalidates every earlier idle proof (DESIGN §2.3 item 2).
            self.idle_proved = false;
        }
        self.pending.insert(id, p);
    }

    fn thread(&self) -> String {
        self.thread_id.clone().unwrap_or_default()
    }

    fn turn_start(&mut self, step: &mut Step, client_id: &str, text: &str, msg: Option<String>) {
        let mut params = json!({
            "threadId": self.thread(),
            "clientUserMessageId": client_id,
            "input": text_input(text),
        });
        if let Some(e) = &self.cfg.effort {
            params["effort"] = json!(e);
        }
        if let Some(schema) = &self.cfg.output_schema {
            params["outputSchema"] = schema.clone();
        }
        self.request(step, "turn/start", params, Pending::TurnStart { msg });
    }

    fn steer(&mut self, step: &mut Step, turn: &str, msg: &str, text: &str) {
        let params = json!({
            "threadId": self.thread(),
            "expectedTurnId": turn,
            "clientUserMessageId": msg,
            "input": text_input(text),
        });
        self.request(
            step,
            "turn/steer",
            params,
            Pending::Steer {
                msg: msg.to_string(),
                turn: turn.to_string(),
            },
        );
    }

    fn interrupt(&mut self, step: &mut Step, turn: &str) {
        self.restart_interrupts.insert(turn.to_string());
        let params = json!({ "threadId": self.thread(), "turnId": turn });
        self.request(
            step,
            "turn/interrupt",
            params,
            Pending::Interrupt {
                turn: turn.to_string(),
            },
        );
    }

    fn interrupt_for_context(&mut self, step: &mut Step, turn: String) {
        self.context_interrupted_turn = Some(turn.clone());
        self.request(
            step,
            "turn/interrupt",
            json!({"threadId": self.thread(), "turnId": turn}),
            Pending::Interrupt { turn },
        );
    }

    fn turn_start_pending(&self) -> bool {
        self.pending
            .values()
            .any(|p| matches!(p, Pending::TurnStart { .. }))
    }

    /// The current turn while it runs.
    fn active_turn(&self) -> Option<String> {
        self.current
            .as_ref()
            .filter(|c| !c.ended)
            .map(|c| c.id.clone())
    }

    /// Whether `turn` is the current, still-running turn.
    fn is_active(&self, turn: &str) -> bool {
        self.current
            .as_ref()
            .is_some_and(|c| !c.ended && c.id == turn)
    }

    /// No active turn and no turn starting: a delivery can start one now.
    fn can_start_turn(&self) -> bool {
        self.active_turn().is_none() && !self.turn_start_pending()
    }

    fn open_thread(&mut self, step: &mut Step) {
        let mut params = json!({ "approvalPolicy": "never" });
        if let Some(c) = &self.cfg.cwd {
            params["cwd"] = json!(c);
        }
        if let Some(m) = &self.cfg.model {
            params["model"] = json!(m);
        }
        if let Some(sb) = self.cfg.sandbox {
            params["sandbox"] = json!(sb);
        }
        match self.cfg.resume.clone() {
            Some(id) => {
                params["threadId"] = json!(id);
                self.request(step, "thread/resume", params, Pending::Thread);
            }
            None => {
                if let Some(di) = &self.cfg.developer_instructions {
                    params["developerInstructions"] = json!(di);
                }
                params["ephemeral"] = json!(false);
                self.request(step, "thread/start", params, Pending::Thread);
            }
        }
    }

    fn die(&mut self, step: &mut Step, f: Failure) {
        step.events.push(EventKind::Error { failure: f.clone() });
        self.fatal = Some(f);
        step.close_input = true;
    }

    fn warn_once(&mut self, w: String) {
        if !self.warnings.contains(&w) {
            self.warnings.push(w);
        }
    }

    /// Release held frames the turn state now allows.
    fn release(&mut self, step: &mut Step) {
        if self.context_stop.is_some() {
            if self.interrupt_when_known {
                if let Some(turn) = self.active_turn() {
                    self.interrupt_when_known = false;
                    self.interrupt_for_context(step, turn);
                }
            }
            return;
        }
        if let (Some(turn), true) = (self.active_turn(), self.interrupt_when_known) {
            self.interrupt_when_known = false;
            self.interrupt(step, &turn);
            return;
        }
        if let Some(turn) = self.active_turn() {
            if self.restart_interrupts.contains(&turn) {
                return; // waiting for the interrupted turn to complete
            }
            let steers: Vec<Deferred> = self
                .deferred
                .iter()
                .filter(|d| matches!(d, Deferred::Steer { .. }))
                .cloned()
                .collect();
            self.deferred
                .retain(|d| !matches!(d, Deferred::Steer { .. }));
            for d in steers {
                if let Deferred::Steer { msg, text } = d {
                    self.steer(step, &turn, &msg, &text);
                }
            }
            return;
        }
        if !self.can_start_turn() || self.deferred.is_empty() {
            return;
        }
        // The first held frame starts the turn; the rest steer into it (DESIGN §2.1 ordering).
        let mut held = std::mem::take(&mut self.deferred).into_iter();
        if let Some(first) = held.next() {
            let (Deferred::Start { msg, text } | Deferred::Steer { msg, text }) = first;
            self.turn_start(step, &msg.clone(), &text, Some(msg));
        }
        for d in held {
            let (Deferred::Start { msg, text } | Deferred::Steer { msg, text }) = d;
            self.deferred.push(Deferred::Steer { msg, text });
        }
    }

    fn claim_of(&self, msg: &str) -> u64 {
        self.claims.get(msg).copied().unwrap_or(0)
    }

    /// `msg`'s request got a well-formed success response: it supersedes every older refusal.
    fn accept_claim(&mut self, msg: &str) {
        let n = self.claim_of(msg);
        self.accepted_claim = self.accepted_claim.max(n);
        if self.refused_claim.as_ref().is_some_and(|(r, _)| *r < n) {
            self.refused_claim = None;
        }
    }

    /// `msg`'s request was refused natively. If it is newer than every accepted claim, the run
    /// cannot succeed on any earlier turn until newer work is accepted (the one stale-steer
    /// retry, or a later message, clears it by being accepted).
    fn refuse_claim(&mut self, msg: &str, method: &str, e: &Value) {
        let n = self.claim_of(msg);
        if n <= self.accepted_claim || self.refused_claim.as_ref().is_some_and(|(r, _)| *r > n) {
            return;
        }
        let text = s(e, "message").unwrap_or_default();
        let mut f = classify(&text, "stream");
        if f.class == FailureClass::Unknown {
            f.class = FailureClass::InvalidRequest;
            f.retryable = false;
        }
        if f.native_code.is_none() {
            f.native_code = e.get("code").map(|c| c.to_string());
        }
        f.message = truncate(
            &format!(
                "codex refused message {msg} ({method}: {}); the latest claimed work never started, so the run is not judged on an earlier turn", f.message
            ),
            1000,
        );
        self.refused_claim = Some((n, f));
    }

    /// A success response with no usable evidence: a protocol error, never a delivery receipt
    /// (MBS-H1). rhand cannot tell whether the work started, so the message stays `sent` and
    /// settles `unknown`.
    fn malformed_reply(
        &mut self,
        step: &mut Step,
        method: &str,
        id: u64,
        msg: Option<&str>,
        v: &Value,
    ) {
        let what = match msg {
            Some(m) => format!("message {m}"),
            None => "the prompt".to_string(),
        };
        self.die(
            step,
            Failure::new(
                FailureClass::ProtocolError,
                format!(
                    "codex app-server answered {method} for {what} (rpc:{id}) without the expected result: {}. That is no delivery evidence and rhand cannot tell whether the work started, so the run is not judged on an earlier turn",
                    truncate(&v.to_string(), 200)
                ),
                "stream",
            ),
        );
    }

    fn try_prove_idle(&mut self) {
        if !self.idle_proved
            && self.thread_id.is_some()
            && self.fatal.is_none()
            && self.turns_started > 0
            && self.last_turn.is_some()
            && self.active_turn().is_none()
            && self.deferred.is_empty()
            && !self.interrupt_when_known
            && !self.pending.values().any(|p| {
                matches!(
                    p,
                    Pending::TurnStart { .. } | Pending::Steer { .. } | Pending::Interrupt { .. }
                )
            })
        {
            self.idle_proved = true;
            self.ambiguous_terminal = None;
            self.proved_text = self
                .turn_final_answer
                .clone()
                .or_else(|| self.turn_plain_text.clone());
        }
    }

    fn run_usage(&self) -> Usage {
        match (self.cfg.resume.is_some(), self.total, self.baseline) {
            (false, Some(t), _) => t.to_usage(),
            (true, Some(t), Some(b)) if self.own_usage_seen => t.minus(b).to_usage(),
            _ => Usage::default(),
        }
    }

    fn ignored(&mut self, method: &str, thread: Option<&str>, turn: Option<&str>, step: &mut Step) {
        self.ignored_notifications += 1;
        if self.ignored_notifications == 1 {
            step.events.push(EventKind::Notice {
                text: format!("codex ignored unowned notification {method} thread={thread:?} turn={turn:?} at stdout.native:{}; target thread={:?}; raw evidence retained", self.source_line, self.thread_id),
            });
        }
    }

    fn buffer(&mut self, method: &str, params: &Value, step: &mut Step) {
        let bytes = method.len() + params.to_string().len();
        if self.early.len() >= 256 || self.early_bytes + bytes > 1024 * 1024 {
            return self.die(step, Failure::new(
                FailureClass::ProtocolError,
                "codex ownership response did not arrive within 256 notifications / 1 MiB; inspect stdout.native and update the adapter for this app-server protocol",
                "stream",
            ));
        }
        self.early_bytes += bytes;
        self.early
            .push((self.source_line, method.to_string(), params.clone()));
    }

    fn replay_early(&mut self, step: &mut Step) {
        let line = self.source_line;
        let early = std::mem::take(&mut self.early);
        self.early_bytes = 0;
        for (src, method, params) in early {
            if self.fatal.is_some() {
                break;
            }
            self.source_line = src;
            let (events, receipts) = (step.events.len(), step.receipts.len());
            self.on_notification(&method, &params, step);
            for i in events..step.events.len() {
                step.event_sources.insert(i, src);
            }
            for i in receipts..step.receipts.len() {
                step.receipt_sources.insert(i, src);
            }
        }
        self.source_line = line;
    }

    fn on_notification(&mut self, m: &str, params: &Value, step: &mut Step) {
        if self.fatal.is_some() {
            return;
        }
        let thread = params
            .get("threadId")
            .and_then(Value::as_str)
            .or_else(|| params.pointer("/thread/id").and_then(Value::as_str));
        let turn = params
            .get("turnId")
            .and_then(Value::as_str)
            .or_else(|| params.pointer("/turn/id").and_then(Value::as_str));
        let scoped = thread.is_some()
            || m.starts_with("thread/")
            || m.starts_with("turn/")
            || m.starts_with("item/")
            || matches!(m, "error" | "model/rerouted");
        if scoped {
            if self.thread_id.is_none() {
                self.buffer(m, params, step);
                return;
            }
            if thread.is_none() || thread != self.thread_id.as_deref() {
                if thread.is_none() && m == "turn/completed" {
                    self.ambiguous_terminal = Some(self.source_line);
                }
                self.ignored(m, thread, turn, step);
                return;
            }
            let turn_scoped = m.starts_with("turn/")
                || m.starts_with("item/")
                || matches!(m, "error" | "thread/tokenUsage/updated");
            if turn_scoped {
                // A resume baseline is historical by definition, but only for the pinned thread
                // before this invocation's first turn. Owned turn starts are processed immediately,
                // including during early replay, so turns_started is sufficient here.
                let baseline = m == "thread/tokenUsage/updated"
                    && self.cfg.resume.is_some()
                    && self.turns_started == 0;
                let started = m == "turn/started" && turn.is_some_and(|t| !t.is_empty());
                let usage = m == "thread/tokenUsage/updated"
                    && turn.is_some_and(|t| self.current.as_ref().is_some_and(|c| c.id == t));
                if !baseline && !started && !usage && !turn.is_some_and(|t| self.is_active(t)) {
                    if turn.is_some_and(|t| !self.own_turns.contains(t))
                        && self.turn_start_pending()
                    {
                        self.buffer(m, params, step);
                        return;
                    }
                    if turn.is_none() && m == "turn/completed" {
                        self.ambiguous_terminal = Some(self.source_line);
                    }
                    self.ignored(m, thread, turn, step);
                    return;
                }
            }
        }
        match m {
            "thread/started" => {}
            "turn/started" => {
                if let Some(t) = params.pointer("/turn/id").and_then(Value::as_str) {
                    if self.begin_turn(t, false) {
                        self.release(step);
                    } else {
                        step.events.push(EventKind::Notice {
                                    text: format!("codex reported turn/started for earlier turn {t:?}; ignored (it cannot become the current turn again)"),
                                });
                    }
                }
            }
            "turn/completed" => self.on_turn_completed(params, step),
            "item/started" | "item/completed" => self.on_item(m, params, step),
            "thread/tokenUsage/updated" => self.on_token_usage(params, step),
            "error" => {
                let err = params.get("error").cloned().unwrap_or(Value::Null);
                let message = s(&err, "message").unwrap_or_default();
                if params.get("willRetry").and_then(Value::as_bool) == Some(true) {
                    step.events.push(EventKind::Retry {
                        attempt: None,
                        reason: message,
                        delay_ms: None,
                    });
                } else {
                    let f = failure_from_turn_error(&err, "stream");
                    // Only the running current turn's error can type its end.
                    if s(params, "turnId").is_some_and(|t| self.is_active(&t)) {
                        self.turn_failure = Some(f.clone());
                    }
                    step.events.push(EventKind::Error { failure: f });
                }
            }
            "warning"
            | "configWarning"
            | "guardianWarning"
            | "deprecationNotice"
            | "windows/worldWritableWarning" => {
                let text = s(params, "message")
                    .or_else(|| s(params, "summary"))
                    .unwrap_or_else(|| params.to_string());
                if m != "deprecationNotice" {
                    self.warn_once(text.clone());
                }
                step.events.push(EventKind::Notice { text });
            }
            "model/rerouted" | "thread/compacted" => step.events.push(EventKind::Notice {
                text: format!("codex {m}: {}", truncate(&params.to_string(), 300)),
            }),
            "item/agentMessage/delta" if self.cfg.context_budget.is_some() => {
                if let Some(delta) = s(params, "delta") {
                    self.partial_text.push_str(&delta);
                }
            }
            m if QUIET_METHODS.contains(&m) => {}
            m => step.events.push(EventKind::Unknown {
                native_type: m.to_string(),
            }),
        }
    }

    fn on_response(&mut self, v: &Value, id: u64, step: &mut Step) {
        let Some(p) = self.pending.remove(&id) else {
            step.events.push(EventKind::Notice {
                text: format!("codex app-server answered request id {id}, which rhand did not send or already settled"),
            });
            return;
        };
        let native_ref = format!("rpc:{id}");
        let error = v.get("error").filter(|e| !e.is_null());
        let err_text = |e: &Value| {
            format!(
                "{} ({})",
                s(e, "message").unwrap_or_default(),
                e.get("code").map(|c| c.to_string()).unwrap_or_default()
            )
        };
        match p {
            Pending::Initialize => match error {
                Some(e) => self.die(
                    step,
                    Failure::new(
                        FailureClass::ProtocolError,
                        format!("codex app-server refused initialize: {}", err_text(e)),
                        "stream",
                    ),
                ),
                None => {
                    step.writes.push(frame(&json!({ "method": "initialized" })));
                    self.open_thread(step);
                }
            },
            Pending::Thread => match error {
                Some(e) => {
                    let msg = s(e, "message").unwrap_or_default();
                    let mut f = classify(&msg, "stream");
                    if f.class == FailureClass::Unknown {
                        f.class = FailureClass::ProtocolError;
                        f.message = format!(
                            "codex app-server refused the thread request: {}",
                            err_text(e)
                        );
                    }
                    self.die(step, f);
                }
                None => {
                    let thread = v.pointer("/result/thread");
                    let tid = thread.and_then(|t| s(t, "id"));
                    let Some(tid) = tid else {
                        return self.die(
                            step,
                            Failure::new(
                                FailureClass::ProtocolError,
                                "codex app-server thread response carried no thread id",
                                "stream",
                            ),
                        );
                    };
                    if tid.is_empty() || self.cfg.resume.as_ref().is_some_and(|r| r != &tid) {
                        let method = if self.cfg.resume.is_some() {
                            "thread/resume"
                        } else {
                            "thread/start"
                        };
                        return self.die(step, Failure::new(
                            FailureClass::ProtocolError,
                            format!("codex {method} answered thread {tid:?}, expected {:?}; rhand will not attribute another thread's events to this run", self.cfg.resume),
                            "stream",
                        ));
                    }
                    self.thread_id = Some(tid.clone());
                    self.selected_model = v
                        .pointer("/result/model")
                        .and_then(Value::as_str)
                        .or_else(|| thread.and_then(|t| t.get("model")).and_then(Value::as_str))
                        .filter(|m| !m.trim().is_empty())
                        .map(str::to_owned);
                    if !self.session_started {
                        self.session_started = true;
                        step.events.push(EventKind::SessionStarted {
                            native_session_id: Some(tid),
                            model: None,
                            cwd: thread.and_then(|t| s(t, "cwd")),
                        });
                    }
                    if self.cfg.resume.is_some()
                        && thread
                            .and_then(|t| t.get("ephemeral"))
                            .and_then(Value::as_bool)
                            == Some(true)
                    {
                        self.warn_once("codex resumed an ephemeral thread: its rollout may not be readable by `rhand sessions`".into());
                    }
                    let (pid, prompt) = (self.cfg.prompt_id.clone(), self.cfg.prompt.clone());
                    self.turn_start(step, &pid, &prompt, None);
                    self.replay_early(step);
                }
            },
            Pending::TurnStart { msg } => match error {
                Some(e) => {
                    if self.context_stop.is_some() {
                        self.interrupt_when_known = false;
                    }
                    match msg {
                        Some(m) => {
                            self.refuse_claim(&m, "turn/start", e);
                            step.receipts.push(Receipt {
                                id: m,
                                kind: ReceiptKind::Rejected,
                                native_ref: Some(native_ref),
                                detail: format!("turn/start rejected: {}", err_text(e)),
                            });
                        }
                        None => {
                            let f = classify(&s(e, "message").unwrap_or_default(), "stream");
                            self.die(step, f);
                        }
                    }
                }
                None => {
                    // Delivery evidence is the response naming the turn it started (Q4 l.21).
                    let turn = v
                        .pointer("/result/turn/id")
                        .and_then(Value::as_str)
                        .filter(|t| !t.is_empty())
                        .map(str::to_string);
                    // ...and that turn must be new: a reply naming an earlier turn would let
                    // that turn's end stand for this message (MBD-H1).
                    let Some(turn) = turn.filter(|t| self.begin_turn(t, true)) else {
                        return self.malformed_reply(step, "turn/start", id, msg.as_deref(), v);
                    };
                    if let Some(m) = msg {
                        self.accept_claim(&m);
                        step.receipts.push(Receipt {
                            id: m,
                            kind: ReceiptKind::Delivered,
                            native_ref: Some(native_ref),
                            detail: format!("turn/start response turn={turn}"),
                        });
                    }
                    self.replay_early(step);
                    self.release(step);
                }
            },
            Pending::Steer { msg, turn } => match error {
                Some(e) => {
                    self.refuse_claim(&msg, "turn/steer", e);
                    let text = s(e, "message").unwrap_or_default();
                    let stale = text.contains(STALE_STEER);
                    let n = if stale {
                        let n = self.stale_rejections.entry(msg.clone()).or_insert(0);
                        *n += 1;
                        *n
                    } else {
                        0
                    };
                    let detail = if stale && n == 1 {
                        self.retry_as_turn.insert(msg.clone());
                        format!("{RETRY_AS_TURN} turn/steer rejected: {} (the steer lost the race against turn/completed; the one retry is a turn/start)", err_text(e))
                    } else if stale {
                        format!("turn/steer rejected again: {} (second native rejection of this message; final)", err_text(e))
                    } else {
                        format!("turn/steer rejected: {}", err_text(e))
                    };
                    step.receipts.push(Receipt {
                        id: msg,
                        kind: ReceiptKind::Rejected,
                        native_ref: Some(native_ref.clone()),
                        detail,
                    });
                }
                None => {
                    // Evidence is the response naming the turn the steer went into (q4b l.24);
                    // any other turn means its completion would not cover this message.
                    if v.pointer("/result/turnId").and_then(Value::as_str) != Some(turn.as_str()) {
                        return self.malformed_reply(step, "turn/steer", id, Some(&msg), v);
                    }
                    self.accept_claim(&msg);
                    step.receipts.push(Receipt {
                        id: msg,
                        kind: ReceiptKind::Delivered,
                        native_ref: Some(native_ref.clone()),
                        detail: format!("turn/steer response turnId={turn}"),
                    });
                }
            },
            Pending::Interrupt { turn } => {
                if let Some(e) = error {
                    // The target turn already ended natively. Its own turn/completed ends it
                    // here; a refusal is no evidence of how it ended, so the turn is not dropped.
                    // Only the target's restart marker is cleared (MBE-M3): a late refusal must
                    // not unmark a newer turn whose own restart is pending.
                    step.events.push(EventKind::Notice {
                        text: format!(
                            "codex refused rhand's turn/interrupt of turn {turn}: {}",
                            err_text(e)
                        ),
                    });
                    if self.context_stop.is_some() && self.is_active(&turn) {
                        self.cfg.abort = self.context_stop.clone();
                    }
                    self.restart_interrupts.remove(&turn);
                    self.release(step);
                }
            }
        }
    }

    /// `turn` began (a `turn/start` response if `from_response`, else `turn/started`). A new
    /// turn becomes the current turn and clears every earlier outcome. Returns false when
    /// `turn` cannot be the current turn: an earlier turn, or a second response naming it.
    fn begin_turn(&mut self, turn: &str, from_response: bool) -> bool {
        let start_pending = self.turn_start_pending();
        if let Some(c) = self.current.as_mut().filter(|c| c.id == turn) {
            // turn/started may precede the response that names the same turn (even its end may).
            if from_response {
                if !c.claimable {
                    return false;
                }
                c.claimable = false;
            }
            return true;
        }
        if !self.own_turns.insert(turn.to_string()) {
            return false;
        }
        self.turns_started += 1;
        self.ambiguous_terminal = None;
        self.turn_final_answer = None;
        self.turn_plain_text = None;
        self.partial_text.clear();
        self.turn_failure = None;
        self.last_turn = None;
        self.terminal_line = None;
        self.current = Some(CurrentTurn {
            id: turn.to_string(),
            claimable: !from_response && start_pending,
            ended: false,
        });
        self.idle_proved = false;
        true
    }

    fn on_turn_completed(&mut self, params: &Value, step: &mut Step) {
        let Some(turn) = params.get("turn") else {
            return;
        };
        let id = s(turn, "id").unwrap_or_default();
        if !self.is_active(&id) {
            // An earlier turn, a repeat, or a turn rhand never saw start: never the run's
            // outcome, never a release or an idle proof (MBD-H1).
            let current = self.current.as_ref().map(|c| c.id.as_str());
            step.events.push(EventKind::Notice {
                text: format!("codex reported turn/completed for turn {id:?}, which is not the running current turn (current: {current:?}); ignored"),
            });
            return;
        }
        if let Some(c) = self.current.as_mut() {
            c.ended = true;
        }
        self.terminal_line = Some(self.source_line);
        let status = s(turn, "status").unwrap_or_default();
        match status.as_str() {
            "completed" => {
                self.last_turn = Some((id.clone(), TurnEnd::Completed));
                step.events.push(EventKind::TurnCompleted {});
            }
            "interrupted" if self.context_interrupted_turn.as_deref() == Some(id.as_str()) => {
                self.context_interrupted_turn = None;
                self.restart_interrupts.remove(&id);
                let failure = self
                    .context_stop
                    .clone()
                    .expect("a context interrupt has a context stop");
                step.events.push(EventKind::Notice {
                    text: format!("turn {id} interrupted by rhand (context_budget_exceeded)"),
                });
                self.last_turn = Some((id.clone(), TurnEnd::Failed(failure)));
            }
            "interrupted" if self.restart_interrupts.remove(&id) => {
                step.events.push(EventKind::Notice {
                    text: format!("turn {id} interrupted by rhand (restart delivery); the run is judged on the turn that follows"),
                });
                self.last_turn = Some((
                    id.clone(),
                    TurnEnd::Failed(Failure::new(
                        FailureClass::ProtocolError,
                        "the turn rhand interrupted for a restart was the last turn",
                        "stream",
                    )),
                ));
            }
            other => {
                let f = match (other, turn.get("error").filter(|e| !e.is_null())) {
                    (_, Some(e)) => failure_from_turn_error(e, "stream"),
                    ("interrupted", None) => {
                        let mut f = Failure::new(
                            FailureClass::ProtocolError,
                            format!("codex interrupted turn {id} without a rhand restart"),
                            "stream",
                        );
                        f.native_code = Some("turn_interrupted".into());
                        f
                    }
                    _ => self.turn_failure.clone().unwrap_or_else(|| {
                        Failure::new(
                            FailureClass::ProtocolError,
                            format!("codex turn {id} ended with status {other:?} and no error"),
                            "stream",
                        )
                    }),
                };
                let dup = self
                    .turn_failure
                    .as_ref()
                    .is_some_and(|t| t.message == f.message);
                if !dup {
                    step.events.push(EventKind::Error { failure: f.clone() });
                }
                self.last_turn = Some((id.clone(), TurnEnd::Failed(f)));
            }
        }
        self.release(step);
    }

    fn on_item(&mut self, method: &str, params: &Value, step: &mut Step) {
        let Some(item) = params.get("item") else {
            step.events.push(EventKind::Unknown {
                native_type: method.to_string(),
            });
            return;
        };
        let ity = item.get("type").and_then(Value::as_str).unwrap_or("");
        let started = method == "item/started";
        match (started, ity) {
            (true, "userMessage") => {
                step.events.push(EventKind::UserMessage {
                    text: joined_text(item.get("content")),
                });
                if let Some(cid) = s(item, "clientId") {
                    if self.delivered_ids.contains(&cid) && self.consumed.insert(cid.clone()) {
                        step.receipts.push(Receipt {
                            id: cid,
                            kind: ReceiptKind::Consumed,
                            native_ref: None,
                            detail: "item/started userMessage clientId".into(),
                        });
                    }
                }
            }
            (false, "userMessage") => {}
            (false, "agentMessage") => {
                let text = s(item, "text").unwrap_or_default();
                // Only the active turn's message can become its answer (MBS-H1 class).
                let current = s(params, "turnId").is_some_and(|t| self.is_active(&t));
                match item.get("phase").and_then(Value::as_str) {
                    Some("final_answer") if current => self.turn_final_answer = Some(text.clone()),
                    None if current => self.turn_plain_text = Some(text.clone()),
                    _ => {}
                }
                step.events.push(EventKind::AssistantText { text });
            }
            (false, "reasoning") => {
                let mut text = joined_text(item.get("summary"));
                if text.is_empty() {
                    text = joined_text(item.get("content"));
                }
                step.events.push(EventKind::Thinking { text });
            }
            (false, "contextCompaction") => step.events.push(EventKind::Notice {
                text: "codex compacted the thread context".into(),
            }),
            (true, _) => step.events.extend(tool_call(item)),
            (false, _) => {
                if let Some(r) = tool_result(item) {
                    step.events.push(r);
                } else if !matches!(
                    ity,
                    "plan"
                        | "hookPrompt"
                        | "functionCallOutput"
                        | "subAgentActivity"
                        | "imageView"
                        | "sleep"
                        | "imageGeneration"
                        | "enteredReviewMode"
                        | "exitedReviewMode"
                        | "webSearch"
                ) {
                    step.events.push(EventKind::Unknown {
                        native_type: format!("item/completed/{ity}"),
                    });
                }
            }
        }
    }

    fn on_token_usage(&mut self, params: &Value, step: &mut Step) {
        if let Some(last) = params.pointer("/tokenUsage/last") {
            if let (Some(input), Some(output)) =
                (last["inputTokens"].as_u64(), last["outputTokens"].as_u64())
            {
                self.peak_context_input = self.peak_context_input.max(input);
                let historical = self.cfg.resume.is_some() && self.turns_started == 0;
                self.context_seen |= !historical;
                step.events.push(EventKind::ContextObserved {
                    observation: ContextObservation {
                        thread_id: self.thread(),
                        turn_id: s(params, "turnId"),
                        request_id: s(params, "requestId"),
                        input_tokens: input,
                        output_tokens: output,
                        cached_input_tokens: last["cachedInputTokens"].as_u64(),
                        context_window: params
                            .pointer("/tokenUsage/modelContextWindow")
                            .and_then(Value::as_u64),
                        source: "codex.app_server.tokenUsage.last".into(),
                        observed_at: None,
                        estimated: true,
                        staleness: if historical {
                            ContextStaleness::Historical
                        } else {
                            ContextStaleness::LastRequest
                        },
                    },
                });
                if let Some(budget) = self
                    .cfg
                    .context_budget
                    .filter(|b| input >= b.max_input_tokens)
                {
                    let first = self.context_stop.is_none();
                    let mut f = Failure::new(FailureClass::ContextOverflow,
                        format!("context budget crossed: peak observed input (including historical baselines)={} threshold={} observed overshoot={} tokens; enforcement={:?}; later growth is unmeasured until another observation", self.peak_context_input, budget.max_input_tokens, self.peak_context_input.saturating_sub(budget.max_input_tokens), budget.enforcement), "adapter");
                    f.native_code = Some("context_budget_exceeded".into());
                    self.context_stop = Some(f.clone());
                    if first {
                        step.events.push(EventKind::Error { failure: f });
                        if budget.enforcement == ContextEnforcement::ReactiveInterrupt {
                            if let Some(turn) = self.active_turn() {
                                self.interrupt_for_context(step, turn);
                            } else if self.turn_start_pending() {
                                self.interrupt_when_known = true;
                            }
                        }
                        for d in self.deferred.drain(..) {
                            let id = match d {
                                Deferred::Steer { msg, .. } | Deferred::Start { msg, .. } => msg,
                            };
                            step.receipts.push(Receipt {
                                id,
                                kind: ReceiptKind::Rejected,
                                native_ref: None,
                                detail: "context_budget_exceeded: queued work was not dispatched"
                                    .into(),
                            });
                        }
                    }
                }
            }
        }

        let Some(total) = params.pointer("/tokenUsage/total").and_then(RawUsage::from) else {
            return;
        };
        let turn = s(params, "turnId");
        let own = turn.as_ref().is_some_and(|t| self.own_turns.contains(t));
        if self.cfg.resume.is_some() && !own && !self.own_usage_seen {
            // The resumed thread's prior total, reported before any turn of this process
            // (free probe: right after the thread/resume response).
            self.baseline = Some(total);
            return;
        }
        self.own_usage_seen = self.own_usage_seen || own;
        self.total = Some(total);
        let usage = self.run_usage();
        if usage != Usage::default() {
            step.events.push(EventKind::Usage {
                usage,
                delta: false,
            });
        }
    }

    fn on_server_request(&mut self, method: &str, id: &Value, step: &mut Step) {
        step.writes.push(frame(&decline_response(method, id)));
        step.events.push(EventKind::Notice {
            text: format!("rhand declined codex server request `{method}` (id {id}): a held run answers no native approvals or questions"),
        });
        if self.declined_methods.insert(method.to_string()) {
            self.warn_once(format!("held codex declined server request `{method}`; codex asked for something no one could answer (set --perms, or the native config, so codex does not ask)"));
        }
    }
}

impl HeldSession for AppServerSession {
    fn open(&mut self) -> Step {
        let mut step = Step::default();
        let params = json!({
            "clientInfo": { "name": "rhand", "version": env!("CARGO_PKG_VERSION") },
            "capabilities": { "experimentalApi": true },
        });
        self.request(&mut step, "initialize", params, Pending::Initialize);
        step
    }

    fn on_stdout(&mut self, line: &str) -> Step {
        self.source_line += 1;
        let mut step = Step::default();
        let line = line.trim();
        if line.is_empty() {
            return step;
        }
        let v: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => {
                step.events.push(EventKind::Notice {
                    text: format!("malformed codex app-server line: {}", truncate(line, 200)),
                });
                return step;
            }
        };
        let method = s(&v, "method");
        let id = v.get("id").filter(|i| !i.is_null());
        match (method.as_deref(), id) {
            // A server->client request: answered at once, never left hanging.
            (Some(m), Some(id)) => {
                let (m, id) = (m.to_string(), id.clone());
                self.on_server_request(&m, &id, &mut step);
            }
            (None, Some(id)) => match id.as_u64() {
                Some(n) => self.on_response(&v, n, &mut step),
                None => step.events.push(EventKind::Notice {
                    text: format!("codex app-server response with a non-numeric id {id}"),
                }),
            },
            (Some(m), None) => {
                let params = v.get("params").cloned().unwrap_or(Value::Null);
                self.on_notification(m, &params, &mut step);
            }
            (None, None) => step.events.push(EventKind::Unknown {
                native_type: "<untyped>".into(),
            }),
        }
        self.try_prove_idle();
        step
    }

    fn deliver(&mut self, d: &Delivery) -> Result<Step, RhandError> {
        if let Some(f) = &self.context_stop {
            return Err(RhandError::Other(format!(
                "context_budget_exceeded: {}",
                f.message
            )));
        }
        if self.closed || self.fatal.is_some() {
            return Err(RhandError::Other(format!(
                "held codex session is closed; message {} was not written",
                d.id
            )));
        }
        if self.thread_id.is_none() {
            return Err(RhandError::Other(format!(
                "held codex session is still opening (no thread yet); deliver message {} after open",
                d.id
            )));
        }
        let mut step = Step::default();
        self.delivered_ids.insert(d.id.clone());
        self.next_claim += 1;
        self.claims.insert(d.id.clone(), self.next_claim);
        let (id, text) = (d.id.clone(), d.text.clone());
        // The stale-steer retry is always a turn/start (DESIGN §1.2): structurally bounded.
        if self.retry_as_turn.remove(&id) {
            if self.can_start_turn() && self.deferred.is_empty() {
                self.turn_start(&mut step, &id, &text, Some(id.clone()));
            } else {
                self.deferred.push(Deferred::Start { msg: id, text });
            }
            return Ok(step);
        }
        match d.mode {
            DeliveryMode::Steer => match self.active_turn() {
                Some(t) if !self.restart_interrupts.contains(&t) => {
                    self.steer(&mut step, &t, &id, &text)
                }
                Some(_) => self.deferred.push(Deferred::Start { msg: id, text }),
                None if self.turn_start_pending() => {
                    self.deferred.push(Deferred::Steer { msg: id, text })
                }
                None => self.turn_start(&mut step, &id, &text, Some(id.clone())),
            },
            DeliveryMode::Queue => {
                if self.can_start_turn() && self.deferred.is_empty() {
                    self.turn_start(&mut step, &id, &text, Some(id.clone()));
                } else {
                    self.deferred.push(Deferred::Start { msg: id, text });
                }
            }
            DeliveryMode::Restart => match self.active_turn() {
                Some(t) => {
                    if !self.restart_interrupts.contains(&t) {
                        self.interrupt(&mut step, &t);
                    }
                    self.deferred.push(Deferred::Start { msg: id, text });
                }
                None if self.turn_start_pending() => {
                    self.interrupt_when_known = true;
                    self.deferred.push(Deferred::Start { msg: id, text });
                }
                None => self.turn_start(&mut step, &id, &text, Some(id.clone())),
            },
        }
        self.idle_proved = false;
        Ok(step)
    }

    fn close(&mut self) -> Step {
        self.closed = true;
        Step {
            close_input: true,
            ..Default::default()
        }
    }

    fn phase(&self) -> Phase {
        if self.closed || self.fatal.is_some() {
            Phase::Closed
        } else if self.thread_id.is_none() {
            Phase::Opening
        } else if self.idle_proved {
            Phase::Idle
        } else {
            Phase::InTurn
        }
    }

    fn abort(&mut self) -> Option<Failure> {
        self.cfg.abort.take()
    }

    fn finish(&mut self, exit: &ExitInfo) -> Outcome {
        let mut warnings = std::mem::take(&mut self.warnings);
        let usage = self.run_usage();
        if self.ignored_notifications > 0 {
            warnings.push(format!("codex ignored {} foreign, stale or ambiguous notifications; target thread={:?}; see stdout.native", self.ignored_notifications, self.thread_id));
        }
        if self.cfg.resume.is_some() && usage == Usage::default() {
            warnings.push("codex token usage after --resume is unknown: app-server reported no baseline total for the resumed thread before this run's first turn (or no usage for this run's turns)".into());
        }
        let mut out = Outcome {
            status: Status::Failed,
            final_text: None,
            structured_output: None,
            failure: None,
            native_session_id: self.thread_id.clone(),
            served_model: None,
            selected_model: self.selected_model.clone(),
            usage,
            billing_evidence: self.cfg.billing.clone(),
            warnings: Vec::new(),
        };
        let failure = if let Some(f) = self.context_stop.clone() {
            out.final_text = self
                .turn_final_answer
                .clone()
                .or(self.turn_plain_text.clone())
                .or_else(|| (!self.partial_text.is_empty()).then(|| self.partial_text.clone()));
            Some(f)
        } else if let Some(f) = self.fatal.clone() {
            Some(f)
        } else if let Some(line) = self.ambiguous_terminal.filter(|_| !self.idle_proved) {
            Some(Failure::new(FailureClass::ProtocolError,
                format!("codex terminal ownership is ambiguous at stdout.native:{}; expected thread={:?} turn={:?}. Raw evidence retained; use codex exec without --mailbox until the native stream supplies threadId and turn id", line, self.thread_id, self.current.as_ref().map(|c| &c.id)),
                "stream"))
        } else if self.turns_started == 0 {
            Some(match (exit.code, exit.signal) {
                (Some(0), _) => Failure::new(
                    FailureClass::ProtocolError,
                    "codex app-server exited 0 before any turn started (no terminal success evidence)",
                    "exit",
                ),
                (code, signal) => Failure::new(
                    FailureClass::HarnessCrash,
                    format!(
                        "codex app-server exited (code {code:?}, signal {signal:?}) before any turn started; stderr: {}",
                        truncate(exit.stderr_tail.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").trim(), 300)
                    ),
                    "exit",
                ),
            })
        } else if !self.idle_proved {
            // A turn advanced after the last idle proof: never judged on an earlier turn.
            Some(self.turn_failure.clone().unwrap_or_else(|| {
                let mut f = Failure::new(
                    FailureClass::ProtocolError,
                    format!(
                        "turn {} was in flight when the harness exited (code {:?}, signal {:?}); the run is not judged on an earlier turn",
                        self.turns_started, exit.code, exit.signal
                    ),
                    "exit",
                );
                f.native_code = Some("turn_in_flight".into());
                f
            }))
        } else if let Some((_, f)) = self.refused_claim.clone() {
            // Later work was claimed and refused: never judged on an earlier turn (MBS-H1).
            Some(f)
        } else {
            match self.last_turn.clone() {
                Some((_, TurnEnd::Completed)) => None,
                Some((_, TurnEnd::Failed(f))) => Some(f),
                None => Some(Failure::new(
                    FailureClass::ProtocolError,
                    "no turn completed",
                    "exit",
                )),
            }
        };
        match failure {
            None if self.cfg.context_budget.is_some() && !self.context_seen => {
                let mut f = Failure::new(FailureClass::Unsupported, "context control requested but no scoped last-request observation arrived; enforcement could not be verified", "adapter");
                f.native_code = Some("context_observation_missing".into());
                out.failure = Some(f);
            }
            None => {
                out.status = Status::Succeeded;
                out.final_text = self.proved_text.clone();
                if self.cfg.output_schema.is_some() {
                    match out.final_text.as_deref().map(serde_json::from_str::<Value>) {
                        Some(Ok(v)) => out.structured_output = Some(v),
                        _ => warnings.push(
                            "output_schema was requested but the final message is not valid JSON"
                                .into(),
                        ),
                    }
                }
            }
            Some(f) => out.failure = Some(f),
        }
        out.warnings = warnings;
        out
    }

    fn terminal_evidence(&self) -> Option<String> {
        match (
            &self.last_turn,
            self.idle_proved && self.refused_claim.is_none() && self.context_stop.is_none(),
        ) {
            (Some((id, TurnEnd::Completed)), true) => Some(format!(
                "codex turn/completed status=completed thread={} turn={id} stdout.native:{}",
                self.thread_id.as_deref()?,
                self.terminal_line?
            )),
            _ => None,
        }
    }
}

/// Recovery scan of one native line (DESIGN §4.6 step 2). `In` decodes an intent line from
/// `stdin.native` (the complete frame) into `Attempted{msg id, rpc:<id>}`; `Out` decodes error
/// responses by `native_ref` (resolved through the `In` map). A lone user item is not scoped
/// consumption proof: only the live thread/turn-aware driver emits those receipts.
///
/// Parity with the live path (rounds 2-3, MBD-M1 / MBE-M1): live `Delivered` needs context a
/// single line does not carry (the steer's expected turn; that a start names a new turn). The
/// scan is stateless per line and the runtime joins by exact `native_ref`, so recovery never
/// derives `Delivered` from a success reply alone: such a message settles `unknown` unless its
/// consumption was durably proved live. A refusal needs no context (an error reply to the recorded request
/// proves it was not accepted), so `Rejected` is joined by RPC id for starts and steers alike.
pub fn receipts(dir: WireDir, line: &str) -> Vec<Receipt> {
    let Ok(v) = serde_json::from_str::<Value>(line.trim()) else {
        return Vec::new();
    };
    let rpc = |v: &Value| {
        v.get("id")
            .and_then(Value::as_u64)
            .map(|n| format!("rpc:{n}"))
    };
    match dir {
        WireDir::In => {
            let method = v.get("method").and_then(Value::as_str).unwrap_or("");
            let cid = v
                .pointer("/params/clientUserMessageId")
                .and_then(Value::as_str);
            match (method, cid, rpc(&v)) {
                ("turn/start" | "turn/steer", Some(cid), Some(r))
                    if !cid.starts_with(PROMPT_ID_PREFIX) =>
                {
                    vec![Receipt {
                        id: cid.to_string(),
                        kind: ReceiptKind::Attempted,
                        native_ref: Some(r),
                        detail: format!("intent {method}"),
                    }]
                }
                _ => Vec::new(),
            }
        }
        WireDir::Out => {
            if v.get("method").is_none() {
                let Some(r) = rpc(&v) else {
                    return Vec::new();
                };
                if let Some(e) = v.get("error").filter(|e| !e.is_null()) {
                    let m = s(e, "message").unwrap_or_default();
                    let detail = if m.contains(STALE_STEER) {
                        format!("{RETRY_AS_TURN} rejected: {m}")
                    } else {
                        format!("rejected: {m}")
                    };
                    return vec![Receipt {
                        id: String::new(),
                        kind: ReceiptKind::Rejected,
                        native_ref: Some(r),
                        detail,
                    }];
                }
                // No success reply alone is recovered delivery evidence (see the doc above).
                return Vec::new();
            }
            // A stateless line scan cannot bind this item to the correlated thread/turn
            // response. Live scoped receipts remain durable; unproved recovery stays unknown.
            Vec::new()
        }
    }
}
