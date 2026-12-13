//! The normalized data model. Every frontend (CLI, MCP, library) and every
//! adapter speaks these types. Changing a serialized shape is a contract change:
//! bump the schema string and record it in docs/ARCHITECTURE.md.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::str::FromStr;

pub const RESULT_SCHEMA: &str = "rhand.run_result/v1";
pub const EVENT_SCHEMA: &str = "rhand.event/v1";

/// Parse a kebab/snake-case enum from a CLI string using its serde names.
fn parse_enum<T: serde::de::DeserializeOwned>(
    s: &str,
    what: &str,
    allowed: &str,
) -> Result<T, String> {
    serde_json::from_value(Value::String(s.replace('_', "-")))
        .or_else(|_| serde_json::from_value(Value::String(s.replace('-', "_"))))
        .map_err(|_| format!("unknown {what} '{s}' (expected one of: {allowed})"))
}

/// Permission posture. Each adapter maps it onto native flags; `Native` passes
/// nothing and keeps the harness's own default.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default, schemars::JsonSchema,
)]
#[serde(rename_all = "kebab-case")]
pub enum Perms {
    #[default]
    Native,
    ReadOnly,
    WorkspaceWrite,
    Yolo,
}

impl FromStr for Perms {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        parse_enum(s, "perms", "native, read-only, workspace-write, yolo")
    }
}

/// Who pays. Declared by a route; `Unknown` never counts as subscription.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Billing {
    Subscription,
    CodingPlan,
    ApiCredits,
    Payg,
    #[default]
    Unknown,
}

impl FromStr for Billing {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        parse_enum(
            s,
            "billing",
            "subscription, coding_plan, api_credits, payg, unknown",
        )
    }
}

/// A behavior persona (system prompt), resolved to content before launch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Persona {
    pub name: String,
    pub system_prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<PathBuf>,
}

/// A provider/billing route: an env overlay plus an honest billing declaration.
/// `env_set` values are secrets-bearing: never log them, only their keys.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default, schemars::JsonSchema)]
pub struct Route {
    pub name: String,
    #[serde(default)]
    pub billing: Billing,
    #[serde(default)]
    pub env_set: BTreeMap<String, String>,
    #[serde(default)]
    pub env_unset: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// One visible change from a prior resolved invocation. Values never contain credentials.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct InvocationChange {
    pub before: Value,
    pub after: Value,
}

/// Continuation provenance, separate from the native session identifier.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ResumePolicy {
    pub source_run_id: String,
    pub changes: BTreeMap<String, InvocationChange>,
}

/// A fully resolved request. Adapters receive this; nothing in it is an alias.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default, schemars::JsonSchema)]
pub struct RunRequest {
    pub prompt: String,
    /// Explicit per-launch shell command, executed after the terminal result is persisted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_settle: Option<String>,
    pub harness: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default)]
    pub perms: Perms,
    /// Explicitly permit user MCP servers outside the shell/filesystem permission posture.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_mcp: bool,
    /// Explicitly permit the harness's native web search and fetch tools.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_web: bool,
    /// Explicit Muse sandbox opt-out. Absent on older requests means native posture.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub disable_sandbox: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persona: Option<Persona>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route: Option<Route>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    /// JSON Schema the final answer must satisfy (structured output).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Value>,
    /// Native session id to continue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_policy: Option<ResumePolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    /// Watchdog: kill the run (failed/timeout, native_code "first_event") when the
    /// harness prints no stdout line within this many seconds of spawn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_event_timeout_secs: Option<u64>,
    /// Watchdog: kill the run (failed/timeout, native_code "idle") after this many
    /// seconds with no stdout/stderr output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_timeout_secs: Option<u64>,
    /// Refuse (before spawn) or fail (after settle) the run unless who pays is
    /// this billing. failed/billing_mismatch on contradiction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub require_billing: Option<Billing>,
    /// Require the served model to match `expected_served`: refuse before spawn
    /// when the harness cannot report it, fail (model_mismatch) at settle when the
    /// served model is absent or matches no pattern.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub strict_model: bool,
    /// Glob patterns (`*` only) the served model must match under `strict_model`.
    /// From the model alias's `served_match`; for a raw id, the id itself.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expected_served: Vec<String>,
    /// Escape hatch: native args appended verbatim.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_args: Vec<String>,
    /// Extra env for the child (in addition to the route overlay).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Provenance: the preset that produced this request, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<String>,
    /// User-configured role selected for this run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// Resolution sources for non-secret invocation fields; absent on older requests.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub provenance: BTreeMap<String, String>,
    /// Caller labels, carried through to the result untouched.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tags: BTreeMap<String, String>,
    /// Keep the child's stdin open and accept messages (mailbox). Wire-additive; a Rust
    /// source break only for exhaustive `RunRequest { .. }` literals (DESIGN §7.5).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub mailbox: bool,
    /// Optional, qualified context control; never a cumulative usage limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_budget: Option<ContextBudget>,
}

/// Native last-request evidence, not a measurement of all currently buffered context.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ContextObservation {
    pub thread_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    /// Includes cached input. Never subtract cached_input_tokens from occupancy.
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_at: Option<String>,
    pub estimated: bool,
    pub staleness: ContextStaleness,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ContextStaleness {
    LastRequest,
    Historical,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ContextEnforcement {
    RefuseNewTurn,
    ReactiveInterrupt,
    RequestGate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContextBudget {
    /// Threshold for native last-request input, including cached input.
    pub max_input_tokens: u64,
    pub enforcement: ContextEnforcement,
}

/// Token/cost accounting. Every field is optional: never manufacture a value
/// the harness did not report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default, schemars::JsonSchema)]
pub struct Usage {
    /// Uncached input tokens: the prompt tokens that were neither read from nor
    /// written to a cache. The input classes are disjoint, so the full prompt is
    /// `input_tokens + cache_read_tokens + cache_write_tokens`. Claude, Codex,
    /// Gemini and the api harness normalize to this (codex and OpenAI-compatible
    /// endpoints natively report a total that includes the cached part, and rhand
    /// subtracts it). agy ACP reports `inputTokens` separately from
    /// `cachedReadTokens`. Muse Code passes its counter through verbatim: whether
    /// it includes `cached_tokens` is not documented.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    /// Output tokens as the harness reports them. Whether this includes
    /// `reasoning_tokens` is not normalized by rhand. In agy ACP prompt results,
    /// `outputTokens` includes `thoughtTokens`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    /// Prompt tokens served from a cache (disjoint from `input_tokens`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<u64>,
    /// Prompt tokens written to a cache (disjoint from `input_tokens`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    /// Where cost_usd came from, e.g. "native_reported". Absent = no cost known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_source: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// The harness reported terminal success evidence. (A completed turn,
    /// not proof the task was done well.)
    Succeeded,
    Failed,
    Cancelled,
    TimedOut,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FailureClass {
    /// Plan/subscription window exhausted. Pair with `reset_at` when known.
    UsageLimit,
    RateLimit,
    /// Provider overloaded / 5xx; usually retryable.
    Overloaded,
    Auth,
    InvalidRequest,
    ModelUnavailable,
    ContextOverflow,
    /// Direct evidence of a resource limit killing the run (for example cgroup OOM).
    ResourceExhausted,
    Timeout,
    Cancelled,
    /// The harness binary could not be found or executed.
    HarnessMissing,
    /// The harness exited abnormally without a typed error.
    HarnessCrash,
    /// Stream ended without terminal evidence, or was malformed.
    ProtocolError,
    /// The request asked for something this adapter cannot do.
    Unsupported,
    /// `require_billing` was set and the route, env or native evidence says
    /// someone else would pay (or paid).
    BillingMismatch,
    /// `strict_model` was set and the served model was absent or matched none
    /// of `expected_served`.
    ModelMismatch,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Failure {
    pub class: FailureClass,
    pub message: String,
    #[serde(default)]
    pub retryable: bool,
    /// RFC 3339 time the limit resets, if the harness said so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_code: Option<String>,
    /// "stream" | "stderr" | "exit" | "supervisor" | "adapter"
    pub source: String,
}

impl Failure {
    pub fn new(class: FailureClass, message: impl Into<String>, source: &str) -> Self {
        Failure {
            class,
            message: message.into(),
            retryable: false,
            reset_at: None,
            native_code: None,
            source: source.to_string(),
        }
    }
}

/// One normalized event. Live runs and historical session reads produce the
/// same vocabulary. `src` points at the native line (1-based) the event came
/// from, so raw evidence is always recoverable without duplicating it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Event {
    pub seq: u64,
    /// RFC 3339. For historical reads, the native timestamp when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ts: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub src: Option<u64>,
    #[serde(flatten)]
    pub kind: EventKind,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EventKind {
    /// Emitted by the supervisor when the child is spawned.
    RunStarted {
        harness: String,
        pid: Option<u32>,
    },
    SessionStarted {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        native_session_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
    },
    UserMessage {
        text: String,
    },
    /// A complete assistant text block.
    AssistantText {
        text: String,
    },
    /// A streaming fragment (only when the harness streams partials).
    TextDelta {
        text: String,
    },
    Thinking {
        text: String,
    },
    ToolCall {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        call_id: Option<String>,
        name: String,
        input: Value,
    },
    ToolResult {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        call_id: Option<String>,
        output: String,
        #[serde(default)]
        is_error: bool,
    },
    /// A usage snapshot (cumulative for the run unless `delta` is true).
    Usage {
        usage: Usage,
        #[serde(default)]
        delta: bool,
    },
    ContextObserved {
        observation: ContextObservation,
    },
    /// Advisory role ceiling crossing based on verified prior input.
    ContextCeiling {
        phase: String,
        role: String,
        last_input_tokens: u64,
        threshold_tokens: u64,
        context_ceiling: u64,
        reserve_tokens: u64,
    },
    /// Nonterminal retry evidence (kept separate from terminal failure).
    Retry {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attempt: Option<u32>,
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        delay_ms: Option<u64>,
    },
    Error {
        failure: Failure,
    },
    Notice {
        text: String,
    },
    TurnCompleted {},
    /// A native record the adapter does not (yet) understand.
    Unknown {
        native_type: String,
    },
    /// Emitted by the supervisor last.
    RunFinished {
        status: Status,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default, schemars::JsonSchema)]
pub struct HarnessInfo {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default, schemars::JsonSchema)]
pub struct ModelInfo {
    /// What the caller asked for (after alias resolution).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested: Option<String>,
    /// Provider-reported identity of the model served. Absent = not reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub served: Option<String>,
    /// The native client's selected model: client-side configuration evidence; not proof of serving.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected: Option<String>,
    /// Why provider-served identity is unverified. Present exactly when `served` is absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub served_unverified: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default, schemars::JsonSchema)]
pub struct RouteInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub declared_billing: Billing,
    /// Native evidence about the auth/billing path (e.g. `apiKeySource: none`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<String>,
    /// Env keys the route removed from the child environment.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env_unset_applied: Vec<String>,
    /// Ambient env keys that could silently change billing (reported, not hidden).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflicts: Vec<String>,
    /// Who pays, as rhand settled it: the route's declaration when given, else what
    /// native evidence proves, else `unknown`. Never `subscription` from absence
    /// of evidence alone.
    #[serde(default)]
    pub effective_billing: Billing,
    /// What `effective_billing` rests on: "declared" | "evidence" |
    /// "declared+evidence" | "none".
    #[serde(default)]
    pub billing_basis: String,
    /// One full sentence explaining `effective_billing` (and, when it is unknown,
    /// how to make it certain).
    #[serde(default)]
    pub billing_note: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default, schemars::JsonSchema)]
pub struct ExitInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
    #[serde(default)]
    pub timed_out: bool,
    #[serde(default)]
    pub cancelled: bool,
    /// Last few KB of stderr, for adapters that type errors from it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub stderr_tail: String,
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum InvokerKind {
    Agent,
    Human,
    #[default]
    Unknown,
}

/// Who started a run, with the observations that decided it (env var names,
/// never values; TTY facts; an explicit `RHAND_INVOKER` override).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default, schemars::JsonSchema)]
pub struct Invoker {
    pub kind: InvokerKind,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence: Vec<String>,
}

/// The single answer to "what happened?" for one run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct RunResult {
    pub schema: String,
    pub run_id: String,
    pub status: Status,
    #[serde(default)]
    pub final_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_output: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<Failure>,
    pub harness: HarnessInfo,
    pub model: ModelInfo,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    pub perms: Perms,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persona: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<String>,
    pub route: RouteInfo,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_policy: Option<ResumePolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_session_id: Option<String>,
    /// The harness's own session file for `native_session_id`, when its
    /// SessionReader found it right after the run (best effort, time-capped).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_session_path: Option<PathBuf>,
    /// What justified `status: succeeded`, e.g. "turn_completed@stdout.native:12"
    /// or a parser-declared string. Absent for every non-succeeded run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<String>,
    /// Who invoked this run (agent / human / unknown, with evidence).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invoker: Option<Invoker>,
    /// The rhand run that (transitively) launched this one, from inherited `RHAND_RUN_ID`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_run_id: Option<String>,
    pub usage: Usage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<ContextObservation>,
    pub exit: ExitInfo,
    pub started_at: String,
    pub finished_at: String,
    pub duration_ms: u64,
    pub run_dir: PathBuf,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tags: BTreeMap<String, String>,
}

/// A native session on disk, as found by a SessionReader.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SessionRef {
    pub harness: String,
    pub native_session_id: String,
    pub path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    /// Short snippet of the first user message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct SessionFilter {
    /// Only sessions whose cwd equals this path.
    pub cwd: Option<PathBuf>,
    /// Max sessions to return (newest first). 0 = no limit.
    pub limit: usize,
}

/// Source accounting: every native line is either parsed, unknown, or malformed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default, schemars::JsonSchema)]
pub struct ReadStats {
    pub lines: u64,
    pub parsed: u64,
    pub unknown: u64,
    pub malformed: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Transcript {
    pub session: SessionRef,
    pub events: Vec<Event>,
    pub stats: ReadStats,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completion_hook_is_wire_additive() {
        let mut request: RunRequest =
            serde_json::from_str(r#"{"prompt":"hi","harness":"shell"}"#).unwrap();
        assert!(request.on_settle.is_none());
        assert!(serde_json::to_value(&request)
            .unwrap()
            .get("on_settle")
            .is_none());
        request.on_settle = Some("printf settled".into());
        let decoded: RunRequest =
            serde_json::from_value(serde_json::to_value(&request).unwrap()).unwrap();
        assert_eq!(decoded.on_settle, request.on_settle);
    }
}
