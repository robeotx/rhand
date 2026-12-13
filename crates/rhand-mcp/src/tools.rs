//! Tool catalogue (names, descriptions, JSON Schemas) and argument parsing.

use rhand_config::{CallOptions, Overrides};
use rhand_core::{Perms, RhandError};
use serde_json::{json, Map, Value};
use std::str::FromStr;

pub const DEFAULT_WAIT_SECS: u64 = 600;
pub const DEFAULT_LIST_LIMIT: usize = 50;
pub const DEFAULT_SESSIONS_LIMIT: usize = 20;

/// Argument names shared by rhand_run and rhand_start.
const RUN_KEYS: [&str; 24] = [
    "prompt",
    "preset",
    "role",
    "harness",
    "model",
    "effort",
    "perms",
    "route",
    "persona",
    "cwd",
    "timeout_secs",
    "no_timeout",
    "output_schema",
    "resume",
    "resume_run",
    "require_billing",
    "first_event_timeout_secs",
    "idle_timeout_secs",
    "strict_model",
    "allow_mcp",
    "disable_sandbox",
    "mailbox",
    "mail_envelope",
    "context_budget",
];

const CALL_KEYS: &[&str] = &[
    "provider",
    "prompt",
    "model",
    "effort",
    "output_schema",
    "system",
    "max_tokens",
    "body",
    "require_billing",
    "timeout_secs",
    "tags",
];

fn call_schema() -> Value {
    let run = run_properties();
    let mut properties = Map::new();
    for key in [
        "prompt",
        "effort",
        "output_schema",
        "require_billing",
        "timeout_secs",
    ] {
        properties.insert(key.into(), run[key].clone());
    }
    properties.extend([
        ("provider".into(), json!({"type":"string","description":"Name of an api route"})),
        ("model".into(), json!({"type":"string","description":"Native model ID; defaults to the provider's model"})),
        ("system".into(), json!({"type":"string","description":"System prompt"})),
        ("max_tokens".into(), json!({"type":"integer","minimum":1})),
        ("body".into(), json!({"type":"object","description":"Extra top-level API fields; rhand-owned and provider-tool fields are refused"})),
        ("tags".into(), json!({"type":"object","additionalProperties":{"type":"string"}})),
    ]);
    schema(properties, &["provider", "prompt"])
}

fn run_properties() -> Map<String, Value> {
    let p = json!({
        "prompt": {"type": "string", "description": "The task for the agent. Be self-contained: the target harness sees only this text (plus files under cwd)."},
        "preset": {"type": "string", "description": "Named bundle of harness/model/effort/perms/route/persona (see rhand_list what=presets). Other arguments override the preset."},
        "role": {"type": "string", "description": "User-configured run settings and advisory resume context ceiling. Conflicts with preset."},
        "harness": {"type": "string", "description": "Which coding agent runs the task, e.g. claude, codex, agy, muse, cursor (see rhand_list what=harnesses). Usually implied by preset/model."},
        "model": {"type": "string", "description": "Model alias or native model id (see rhand_list what=models)."},
        "effort": {"type": "string", "description": "Reasoning effort in the harness's own vocabulary (listed per harness under rhand_list what=harnesses, field 'efforts'). Unsupported efforts fail loudly rather than being ignored."},
        "perms": {"type": "string", "enum": ["native", "read-only", "workspace-write", "yolo"], "description": "Permission posture. 'read-only' for analysis/review; 'workspace-write' to let it edit files under cwd; 'yolo' removes all guards (disposable sandboxes only). 'native' means the harness's own default, which rhand cannot bound. The server operator sets a ceiling (default workspace-write): a level above it is refused. Under any ceiling below yolo, an explicit 'native' is refused, and omitting perms (or a preset that says native) runs at the ceiling level, with a warning in the result. 'native' passes only when the operator has set the ceiling to yolo. Prefer an explicit level."},
        "route": {"type": "string", "description": "Named provider/billing route (see rhand_list what=routes), e.g. a coding-plan endpoint. Omit to use the harness's own login."},
        "persona": {"type": "string", "description": "Named persona (system prompt) to apply (see rhand_list what=personas)."},
        "cwd": {"type": "string", "description": "Absolute working directory for the agent. Defaults to the server's cwd."},
        "timeout_secs": {"type": "integer", "minimum": 1, "description": "Hard limit on the RUN itself; the agent is killed and the run settles as timed_out. Distinct from wait_secs, which only bounds how long this call blocks."},
        "no_timeout": {"type": "boolean", "description": "Explicitly remove the run's wall-clock limit (default false, default limit 3600 seconds). Conflicts with timeout_secs when true; first-event and idle watchdogs still apply. Does not change wait_secs."},
        "output_schema": {"type": "object", "description": "JSON Schema the final answer must satisfy. The validated object comes back as structured_output. Harnesses without support fail loudly with class 'unsupported'."},
        "resume_run": {"type":"string", "minLength":1, "description":"Prior rhand run ID. Retains its resolved invocation and reports explicit policy differences. Conflicts with resume; requires a new prompt."},
        "resume": {"type": "string", "description": "Native session id (a previous result's native_session_id) to continue."},
        "require_billing": {"type": "string", "enum": ["subscription", "coding_plan", "api_credits", "payg"], "description": "Refuse the run unless rhand can guarantee this payer (e.g. subscription). A mismatch settles failed/billing_mismatch, before spawn when knowable."},
        "first_event_timeout_secs": {"type": "integer", "minimum": 1, "description": "Watchdog: kill the run if the harness emits no output event within this many seconds of launch (failed/timeout, native_code first_event)."},
        "idle_timeout_secs": {"type": "integer", "minimum": 1, "description": "Watchdog: kill the run after this many seconds with no output event (failed/timeout, native_code idle)."},
        "mailbox": {"type": "boolean", "description": "Keep the agent's input open so rhand_send can steer or queue messages into it mid-run (claude, codex, agy in yolo, or a declared harness with a [mailbox] table; any other harness is refused before launch). The run settles at the first idle point with nothing pending, so you can send, then rhand_wait. Default false: the run is unchanged."},
        "mail_envelope": {"type": "boolean", "description": "Prefix agent-bound mail with observed sender attribution for this run. Requires mailbox: true. Default false delivers raw text."},
        "allow_mcp": {"type": "boolean", "description": "Requires explicit authority. Permits user MCP servers outside read-only shell/file restrictions. Records MCP isolation as none."},
        "disable_sandbox": {"type": "boolean", "description": "Explicit Muse sandbox opt-out; recorded, requires a yolo MCP ceiling."},
        "context_budget": {"type":"object","additionalProperties":false,"required":["max_input_tokens","enforcement"],"properties":{"max_input_tokens":{"type":"integer","minimum":1},"enforcement":{"enum":["reactive_interrupt","refuse_new_turn","request_gate"]}},"description":"Qualified context control. Only codex mailbox reactive_interrupt is verified; stronger admission modes fail unsupported. Counts cached input. Last-request input is a stale occupancy estimate, not cumulative billing."},
        "strict_model": {"type": "boolean", "description": "Require the served model to match the requested model (alias served_match globs, else the exact id). Refused before spawn when the harness cannot report it (codex); an absent or different served model settles failed/model_mismatch with outputs kept."}
    });
    match p {
        Value::Object(m) => m,
        _ => unreachable!(),
    }
}

fn schema(props: Map<String, Value>, required: &[&str]) -> Value {
    json!({"type": "object", "properties": props, "required": required, "additionalProperties": false})
}

fn run_id_prop() -> Value {
    json!({"type": "string", "description": "Run id as returned by rhand_start / rhand_run (a unique prefix is accepted)."})
}

fn wait_prop(what: &str) -> Value {
    json!({"type": "integer", "minimum": 0, "default": DEFAULT_WAIT_SECS, "description": what})
}

/// The `tools` array for tools/list.
pub fn tool_list() -> Vec<Value> {
    enabled_tools(false)
}

pub(crate) fn enabled_tools(local_feedback: bool) -> Vec<Value> {
    let mut run_props = run_properties();
    let start_props = run_props.clone();
    run_props.insert(
        "wait_secs".into(),
        wait_prop("Max seconds to block waiting for the run to finish. If it has not finished, you get {\"outcome\":\"still_running\",\"run_id\":...} and the run KEEPS GOING; poll with rhand_wait. Waiting never cancels."),
    );

    let id_only = || {
        schema(
            Map::from_iter([("run_id".to_string(), run_id_prop())]),
            &["run_id"],
        )
    };
    let mut event_schema = rhand_runtime::schemas()
        .into_iter()
        .find(|(name, _)| *name == "wait-condition")
        .expect("wait condition schema")
        .1;
    event_schema
        .as_object_mut()
        .expect("schema object")
        .remove("$id");
    let dialect = event_schema
        .as_object_mut()
        .expect("schema object")
        .remove("$schema");
    let definitions = event_schema
        .as_object_mut()
        .expect("schema object")
        .remove("$defs");
    let wait_props = Map::from_iter([
        ("event".to_string(), event_schema),
        ("run_id".to_string(), run_id_prop()),
        (
            "wait_secs".to_string(),
            wait_prop("Max seconds to block (default 600). 0 = just check once."),
        ),
        (
            "mail".to_string(),
            json!({"type": "boolean", "default": false, "description": "Also return early, with {\"outcome\":\"mail\",\"run_id\",\"messages\"}, when the run has pending mail for you (sent by its agent with `rhand send caller`). Nothing is changed; read it with rhand_inbox take=true. A settled result wins over mail."}),
        ),
    ]);

    let mut wait_schema = schema(wait_props, &[]);
    if let Some(dialect) = dialect {
        wait_schema["$schema"] = dialect;
    }
    wait_schema["oneOf"] = json!([
        {"required":["run_id"],"not":{"required":["event"]}},
        {"required":["event"],"not":{"anyOf":[{"required":["run_id"]},{"required":["mail"]}]},"properties":{"wait_secs":{"type":"integer","minimum":1}}}
    ]);
    if let Some(defs) = definitions {
        wait_schema["$defs"] = defs;
    }

    let mut tools = vec![
        json!({
            "name": "rhand_run",
            "description": "Run a task on another coding agent (Claude Code, Codex, agy, Muse, Cursor or a declared CLI). Use rhand_call for direct API requests. Blocks up to wait_secs (default 600): if the run settles you get the RunResult (status succeeded|failed|timed_out|cancelled, final_text, structured_output, typed failure, served model, usage, billing evidence); otherwise {\"outcome\":\"still_running\",\"run_id\"} and the run continues in the background (poll with rhand_wait). 'succeeded' means the harness emitted terminal success evidence, not that the task is correct: verify the work. A failed run is a normal result with a 'failure' field, not a tool error.",
            "inputSchema": schema(run_props, &["prompt"]),
        }),
        json!({
            "name": "rhand_start",
            "description": "Start a task on another coding agent in the background and return immediately with {run_id, run_dir}. Same arguments as rhand_run minus wait_secs. Use for fan-out (start several, then rhand_wait each) or work longer than you want to block for.",
            "inputSchema": schema(start_props.clone(), &["prompt"]),
        }),
        json!({
            "name": "rhand_call",
            "description": "Send one stateless request to an API provider and return its RunResult JSON. Use an api route from rhand_list as provider. On-settle hooks and detach are CLI-only.",
            "inputSchema": call_schema(),
        }),
        json!({
            "name": "rhand_describe",
            "description": "Resolve and preview a run without creating a run, writing files, invoking callbacks or spawning a harness. Same arguments as rhand_start, prompt optional. Returns redacted native argv, resolution provenance, invocation evidence, environment names and allowed/refused/unverified checks, including the operator ceiling. A refused plan isError; allowed checks are local observations, never an authorization token or account entitlement guarantee. Launch repeats time-sensitive checks.",
            "inputSchema": schema(start_props, &[]),
        }),
        json!({
            "name": "rhand_status",
            "description": "Lifecycle state of a run (accepted|running|settled|unknown), pids, timestamps. Cheap; does not return the result. 'unknown' means the supervisor died without writing a result.",
            "inputSchema": id_only(),
        }),
        json!({
            "name": "rhand_adopt",
            "description": "Record a cooperative claim on a running or settled run, using the MCP server's observed caller session. Retrying as the latest adopter returns the original claim. The predecessor retains access and routing stays as before.",
            "inputSchema": schema(Map::from_iter([
                ("run_id".to_string(), json!({"type": "string", "description": "Run ID, or unambiguous prefix."})),
                ("reason".to_string(), json!({"type": "string", "description": "Optional reason to keep in the adoption record."})),
            ]), &["run_id"]),
        }),
        json!({
            "name": "rhand_wait",
            "description": "Block for a run to settle OR one local event (exactly one of run_id/event).\nEvent kinds: file or command. wait_secs defaults to 600; event mode requires >=1.\nA timeout returns not_ready and never cancels a watched run or event producer.\nCommands use the server cwd/PATH/environment, run about once a second, and require\nan operator-set yolo ceiling; below it they are refused before any execution.\nBlock once, never poll; for long waits, checkpoint and end your turn.\nThe caller must arrange continuation; this tool does not schedule a wake.",
            "inputSchema": wait_schema,
        }),
        json!({
            "name": "rhand_send",
            "description": "Put a message in a RUNNING run's mailbox; the run must have been started with mailbox=true (rhand_start/rhand_run) and still be running, else this is an error that names the fix. Returns the message (rhand.message/v1: id, state, mode, duplicate). A new message is `pending` (cancellable); the run's supervisor then moves it pending -> reserved -> sent -> delivered -> consumed, or to failed (proved never delivered), cancelled, or unknown (written, but the run ended before proof; rhand never resends). mode: auto (default) = steer into an active turn, or start a turn if idle; steer = into the active turn now (claude: at its next tool boundary); queue = after the current turn ends; restart = interrupt the current turn, then start one with this message. wait_secs blocks until the message is consumed/failed/cancelled/unknown or the time passes; timing out never withdraws it. key makes retries safe, even after the run settled: the same key, text and mode returns the first message (duplicate: true); a different text or mode under that key is key_conflict; a deliberate new delivery needs a new key and may duplicate a message whose state is unknown. The text goes to the agent as user input (max 64 KiB). A target launched with mail_envelope=true prefixes a sender header and reports the exact delivery as rendered_text. Claude runs refuse original text that starts with '/' (it would run as a slash command). Permission ceiling: a run launched above this server's ceiling, or with native passthrough arguments/env, cannot be messaged through MCP below a yolo ceiling; the error names the channels. Messages never change a run's permissions.",
            "inputSchema": schema(Map::from_iter([
                ("run_id".to_string(), run_id_prop()),
                ("text".to_string(), json!({"type": "string", "description": "Original message text. Max 64 KiB. Not empty."})),
                ("mode".to_string(), json!({"type": "string", "enum": ["auto", "steer", "queue", "restart"], "default": "auto", "description": "auto = steer into an active turn, or start a turn if idle. steer = into the active turn now. queue = after the current turn ends. restart = interrupt, then start a turn with this message."})),
                ("key".to_string(), json!({"type": "string", "description": "Idempotency key, scoped to this run's direction. Retries with the same key, text and mode return the first message."})),
                ("wait_secs".to_string(), json!({"type": "integer", "minimum": 0, "description": "Block up to this many seconds for the message to reach a terminal state. Omit to return as soon as it is accepted."})),
            ]), &["run_id", "text"]),
        }),
        json!({
            "name": "rhand_inbox",
            "description": "A run's mailbox. With no options: list every message (both directions) with its state. take=true prints the pending mail the run's agent sent to its caller (via `rhand send caller`) and marks it consumed. cancel=<message id> withdraws a message that is still `pending` (too late once reserved). steer=<message id> turns a pending queued message into a steer (subject to the same permission-ceiling check as rhand_send). At most one of take, cancel, steer. Message ids are the full ids rhand_send returned.",
            "inputSchema": schema(Map::from_iter([
                ("run_id".to_string(), run_id_prop()),
                ("take".to_string(), json!({"type": "boolean", "description": "Read and consume the pending mail addressed to you (the caller of the run)."})),
                ("cancel".to_string(), json!({"type": "string", "description": "Message id to withdraw while it is still pending."})),
                ("steer".to_string(), json!({"type": "string", "description": "Message id of a pending queued message to turn into a steer."})),
            ]), &["run_id"]),
        }),
        json!({
            "name": "rhand_cancel",
            "description": "Ask a running run to stop (SIGTERM to its process group, then kill). Returns {requested, outcome: cancel_requested|too_late|not_running|orphan_reaped|abandoned_settled|identity_mismatch, note?}. The run then settles as 'cancelled'; fetch it with rhand_result.",
            "inputSchema": id_only(),
        }),
        json!({
            "name": "rhand_result",
            "description": "Fetch the stored RunResult of a settled run without blocking. If the run has not settled you get {\"outcome\":\"not_settled\",\"state\":...}.",
            "inputSchema": id_only(),
        }),
        json!({
            "name": "rhand_list",
            "description": "Discover what rhand can do here: harnesses (with capabilities and effort vocabularies), presets, models (aliases), routes (env keys only, never secret values), personas, or recent runs. Call this before guessing a preset/model/route name.",
            "inputSchema": schema(Map::from_iter([
                ("what".to_string(), json!({"type": "string", "enum": crate::backend::LIST_KINDS, "description": "Which catalogue to list."})),
                ("limit".to_string(), json!({"type": "integer", "minimum": 1, "default": DEFAULT_LIST_LIMIT, "description": "Max entries for what=runs (newest first)."})),
            ]), &["what"]),
        }),
        json!({
            "name": "rhand_logs",
            "description": "A run's events (rhand.event/v1: run_started, session_started, assistant_text, tool_call, tool_result, usage, error, notice, run_finished, ...) with seq > after_seq. Returns {events, last_seq, settled}. For live progress: call repeatedly with after_seq = last_seq until settled is true. Never blocks.",
            "inputSchema": schema(Map::from_iter([
                ("run_id".to_string(), run_id_prop()),
                ("after_seq".to_string(), json!({"type": "integer", "minimum": 0, "description": "Only events with seq greater than this (omit for all)."})),
            ]), &["run_id"]),
        }),
        json!({
            "name": "rhand_sessions",
            "description": "Read native session stores (Claude Code, Codex, Gemini CLI) in rhand's event vocabulary. action=list: recent sessions newest first (rows started by rhand carry run_id). action=show: one session's transcript by native id or unique prefix (e.g. a RunResult's native_session_id); unrecognized native records are dropped and counted in unknown_hidden.",
            "inputSchema": schema(Map::from_iter([
                ("action".to_string(), json!({"type": "string", "enum": ["list", "show"]})),
                ("harness".to_string(), json!({"type": "string", "description": "Only this harness (default: every harness with a session reader)."})),
                ("id".to_string(), json!({"type": "string", "description": "action=show: native session id or unique prefix."})),
                ("limit".to_string(), json!({"type": "integer", "minimum": 0, "default": DEFAULT_SESSIONS_LIMIT, "description": "action=list: max sessions (0 = no limit)."})),
            ]), &["action"]),
        }),
    ];
    if local_feedback {
        tools.extend([
        json!({
            "name": "rhand_feedback",
            "description": "After using rhand, record firsthand issues, usage, workarounds and feature ideas; include the command and run id when available. Pass text or a report file (path, size and SHA-256 only); feedback stays local and nothing is uploaded.",
            "inputSchema": schema(Map::from_iter([
                ("kind".to_string(), json!({"type":"string", "enum":rhand_runtime::feedback::KINDS, "default":"other"})),
                ("text".to_string(), json!({"type":"string", "description":"Inline feedback; pass exactly one of text or file."})),
                ("file".to_string(), json!({"type":"string", "description":"Existing regular report file, resolved against the MCP server's cwd; stored by reference, never copied. Pass exactly one of text or file; missing files are refused."})),
                ("command".to_string(), json!({"type":"string", "description":"The rhand command or MCP tool call you used."})),
                ("run_id".to_string(), run_id_prop()),
            ]), &[]),
        }),
        json!({
            "name": "rhand_feedback_list",
            "description": "Read recent local rhand.feedback/v1 records, newest first, as a JSON array. Reads the same journal as CLI rhand feedback list --json; missing storage is an empty list.",
            "inputSchema": schema(Map::from_iter([
                ("limit".to_string(), json!({"type":"integer", "minimum":0, "default":20, "description":"Max records (0 returns an empty list)."})),
            ]), &[]),
        }),
    ]);
    }
    tools
}

pub fn tool_exists(name: &str) -> bool {
    tool_list().iter().any(|t| t["name"] == name)
}

fn bad(msg: String) -> RhandError {
    RhandError::Config(msg)
}

/// Normalise `arguments` to an object and reject keys outside `allowed`
/// (typos like `model_name` must fail loudly, not be silently ignored).
pub fn check_args<'a>(
    args: &'a Value,
    allowed: &[&str],
) -> Result<&'a Map<String, Value>, RhandError> {
    static EMPTY: std::sync::OnceLock<Map<String, Value>> = std::sync::OnceLock::new();
    let obj = match args {
        Value::Null => EMPTY.get_or_init(Map::new),
        Value::Object(m) => m,
        _ => return Err(bad("tool arguments must be a JSON object".into())),
    };
    if let Some(k) = obj.keys().find(|k| !allowed.contains(&k.as_str())) {
        return Err(bad(format!(
            "unknown argument '{k}'. Allowed: {}",
            allowed.join(", ")
        )));
    }
    Ok(obj)
}

pub fn opt_str(m: &Map<String, Value>, key: &str) -> Result<Option<String>, RhandError> {
    match m.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(bad(format!("argument '{key}' must be a string"))),
    }
}

pub fn req_str(m: &Map<String, Value>, key: &str) -> Result<String, RhandError> {
    opt_str(m, key)?.ok_or_else(|| bad(format!("missing required argument '{key}'")))
}

pub fn opt_bool(m: &Map<String, Value>, key: &str) -> Result<Option<bool>, RhandError> {
    match m.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(bad(format!("argument '{key}' must be a boolean"))),
    }
}

/// `auto|steer|queue|restart`; absent = auto.
pub fn parse_mail_mode(
    mode: Option<String>,
) -> Result<rhand_runtime::mailbox::MailMode, RhandError> {
    use rhand_runtime::mailbox::MailMode;
    match mode.as_deref() {
        None | Some("auto") => Ok(MailMode::Auto),
        Some("steer") => Ok(MailMode::Steer),
        Some("queue") => Ok(MailMode::Queue),
        Some("restart") => Ok(MailMode::Restart),
        Some(other) => Err(bad(format!(
            "unknown mode '{other}'. Use one of: auto, steer, queue, restart"
        ))),
    }
}

pub fn opt_u64(m: &Map<String, Value>, key: &str) -> Result<Option<u64>, RhandError> {
    match m.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .map(Some)
            .ok_or_else(|| bad(format!("argument '{key}' must be a non-negative integer"))),
    }
}

/// Parsed rhand_run / rhand_start arguments.
pub struct RunArgs {
    pub overrides: Overrides,
    pub wait_secs: u64,
    pub mail_envelope: bool,
}

/// Parse the stateless API call controls.
pub fn parse_call_args(args: &Value) -> Result<RunArgs, RhandError> {
    let m = check_args(args, CALL_KEYS)?;
    let prompt = req_str(m, "prompt")?;
    if prompt.trim().is_empty() {
        return Err(bad("argument 'prompt' must not be empty".into()));
    }
    let object = |key: &str| match m.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(fields)) => Ok(Some(fields.clone())),
        Some(_) => Err(bad(format!("argument '{key}' must be an object"))),
    };
    let positive = |key| match opt_u64(m, key)? {
        Some(0) => Err(bad(format!("argument '{key}' must be >= 1"))),
        value => Ok(value),
    };
    let tags = object("tags")?
        .unwrap_or_default()
        .into_iter()
        .map(|(key, value)| {
            value
                .as_str()
                .map(|value| (key, value.to_string()))
                .ok_or_else(|| bad("argument 'tags' must contain string values".into()))
        })
        .collect::<Result<_, _>>()?;
    let require_billing = opt_str(m, "require_billing")?
        .map(|billing| rhand_core::Billing::from_str(&billing).map_err(bad))
        .transpose()?;
    Ok(RunArgs {
        overrides: Overrides {
            call: Some(CallOptions {
                system: opt_str(m, "system")?,
                max_tokens: positive("max_tokens")?,
                body: object("body")?,
            }),
            prompt,
            harness: Some("api".into()),
            route: Some(req_str(m, "provider")?),
            model: opt_str(m, "model")?,
            effort: opt_str(m, "effort")?,
            perms: Some(Perms::ReadOnly),
            output_schema: object("output_schema")?.map(Value::Object),
            require_billing,
            timeout_secs: positive("timeout_secs")?,
            tags,
            ..Overrides::default()
        },
        wait_secs: 0,
        mail_envelope: false,
    })
}

/// Map agent tool arguments to config overrides. Only rhand_run admits wait_secs.
pub fn parse_run_args(args: &Value, with_wait: bool) -> Result<RunArgs, RhandError> {
    parse_invocation_args(args, with_wait, false)
}

pub fn parse_describe_args(args: &Value) -> Result<RunArgs, RhandError> {
    parse_invocation_args(args, false, true)
}

fn parse_invocation_args(
    args: &Value,
    with_wait: bool,
    preview: bool,
) -> Result<RunArgs, RhandError> {
    let mut allowed = RUN_KEYS.to_vec();
    if with_wait {
        allowed.push("wait_secs");
    }
    let m = check_args(args, &allowed)?;
    let mailbox = opt_bool(m, "mailbox")?;
    let mail_envelope = opt_bool(m, "mail_envelope")?.unwrap_or(false);
    if mail_envelope && mailbox != Some(true) {
        return Err(bad("mail_envelope requires mailbox: true".into()));
    }
    let prompt = if preview {
        opt_str(m, "prompt")?.unwrap_or_default()
    } else {
        req_str(m, "prompt")?
    };
    if !preview && prompt.trim().is_empty() {
        return Err(bad("argument 'prompt' must not be empty".into()));
    }
    let perms = match opt_str(m, "perms")? {
        Some(s) => Some(Perms::from_str(&s).map_err(bad)?),
        None => None,
    };
    let output_schema = match m.get("output_schema") {
        None | Some(Value::Null) => None,
        Some(v @ Value::Object(_)) => Some(v.clone()),
        Some(_) => {
            return Err(bad(
                "argument 'output_schema' must be a JSON Schema object".into()
            ))
        }
    };
    for key in [
        "timeout_secs",
        "first_event_timeout_secs",
        "idle_timeout_secs",
    ] {
        if opt_u64(m, key)? == Some(0) {
            return Err(bad(format!("argument '{key}' must be >= 1")));
        }
    }
    let require_billing = match opt_str(m, "require_billing")? {
        Some(s) => Some(rhand_core::Billing::from_str(&s).map_err(bad)?),
        None => None,
    };
    let context_budget = m
        .get("context_budget")
        .filter(|v| !v.is_null())
        .map(|v| {
            serde_json::from_value::<rhand_core::ContextBudget>(v.clone())
                .map_err(|e| bad(format!("invalid context_budget: {e}")))
        })
        .transpose()?;
    let overrides = Overrides {
        agent_only: true,
        context_budget,
        prompt,
        preset: opt_str(m, "preset")?,
        role: opt_str(m, "role")?,
        harness: opt_str(m, "harness")?,
        model: opt_str(m, "model")?,
        effort: opt_str(m, "effort")?,
        perms,
        route: opt_str(m, "route")?,
        persona: opt_str(m, "persona")?,
        timeout_secs: opt_u64(m, "timeout_secs")?,
        no_timeout: opt_bool(m, "no_timeout")?.unwrap_or(false),
        require_billing,
        first_event_timeout_secs: opt_u64(m, "first_event_timeout_secs")?,
        idle_timeout_secs: opt_u64(m, "idle_timeout_secs")?,
        mailbox: mailbox.unwrap_or(false),
        mailbox_override: mailbox,
        allow_mcp: opt_bool(m, "allow_mcp")?.unwrap_or(false),
        disable_sandbox: opt_bool(m, "disable_sandbox")?,
        allow_mcp_override: opt_bool(m, "allow_mcp")?,
        strict_model_override: opt_bool(m, "strict_model")?,
        strict_model: match m.get("strict_model") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => return Err(bad("argument 'strict_model' must be a boolean".into())),
        },
        cwd: opt_str(m, "cwd")?.map(Into::into),
        output_schema,
        resume: opt_str(m, "resume")?,
        resume_run: opt_str(m, "resume_run")?,
        ..Overrides::default()
    };
    Ok(RunArgs {
        overrides,
        mail_envelope,
        wait_secs: opt_u64(m, "wait_secs")?.unwrap_or(DEFAULT_WAIT_SECS),
    })
}
