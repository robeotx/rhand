//! The one place that spawns harness processes. Responsibilities:
//! binary resolution (manifest.binary_env override, else PATH), version probe,
//! route env overlay + billing-conflict detection, CommandSpec execution in its
//! own process group with PR_SET_PDEATHSIG, stdin delivery, concurrent
//! stdout/stderr capture, event normalization + log-before-delivery, timeout and
//! signal-driven cancellation (SIGTERM group -> grace -> SIGKILL), and RunResult
//! assembly. Missing binaries become a typed `HarnessMissing` RunResult, not Err.
//!
//! Honesty rules enforced here (not trusted to adapters):
//! - Evidence: `Succeeded` stands only if the parser emitted `TurnCompleted`
//!   during the run or `StreamParser::terminal_evidence()` names something;
//!   otherwise it is downgraded to failed/protocol_error. `RunResult.evidence`
//!   records which.
//! - Attribution: `RunResult.invoker` + `parent_run_id`; children always get
//!   `RHAND_RUN_ID` (and `RHAND_PARENT_RUN_ID` when nested).
//! - Billing guard: billing-sensitive ambient env is a warning, or a refusal
//!   to launch under `RHAND_BILLING_GUARD=strict`.

use crate::billing;
use crate::guard::GroupGuard;
use crate::redact;
use crate::redact::Scrubber;
use crate::store::SessionIndexEntry;
use crate::store::{group_members, proc_start_time};
use crate::store::{Lifecycle, ProcStat, RunHandle, RunState};
use rhand_core::{
    now_rfc3339, Billing, CommandSpec, ContextObservation, ContextStaleness, Event, EventKind,
    ExitInfo, Failure, FailureClass, Harness, HarnessInfo, HarnessManifest, Invoker, InvokerKind,
    LaunchContext, ModelInfo, Outcome, RhandError, RouteInfo, RunRequest, RunResult, RunTransport,
    SessionFilter, Status, Support, Usage, RESULT_SCHEMA,
};
use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, Notify};
use tokio::time::sleep_until;

/// SIGTERM -> SIGKILL grace when the supervisor kills the child group.
const KILL_GRACE: Duration = Duration::from_secs(3);
/// After the child exits, how long to keep reading pipes held open by descendants
/// before killing the group (and then, one more second, before giving up).
const DRAIN_GRACE: Duration = Duration::from_secs(2);
const VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const STDERR_TAIL_BYTES: usize = 8 * 1024;
const STATE_THROTTLE: Duration = Duration::from_secs(1);
/// Cap on the post-run native session file lookup (best effort; skipped past this).
const SESSION_LOOKUP_CAP: Duration = Duration::from_secs(2);

/// Run adapter code, turning a panic into `Err("<panic message>")` so a buggy
/// adapter settles the run instead of leaving it `running` forever.
pub(crate) fn guarded<T>(f: impl FnOnce() -> T) -> Result<T, String> {
    catch_unwind(AssertUnwindSafe(f)).map_err(|p| {
        p.downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| p.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "non-string panic payload".into())
    })
}

pub(crate) fn adapter_panic(id: &str, msg: &str) -> Failure {
    Failure::new(
        FailureClass::ProtocolError,
        format!("adapter {id} panicked: {msg}"),
        "adapter",
    )
}

/// Live event callback (called after the event is persisted).
pub type EventSink = Arc<dyn Fn(&Event) + Send + Sync>;
pub type RunCreatedSink = Arc<dyn Fn(&RunHandle) + Send + Sync>;

#[derive(Clone, Default)]
pub struct ExecOptions {
    /// Called for every event after it is persisted (live streaming to callers).
    pub on_event: Option<EventSink>,
    /// Acceptance notification, before native command/probe work (App::run only).
    pub on_created: Option<RunCreatedSink>,
    /// Install SIGINT/SIGTERM handlers that cancel the child and settle the run.
    pub handle_signals: bool,
    /// Who invoked the run, when the caller already knows (a detached supervisor
    /// gets it from its parent, whose TTYs it no longer has). `None` = detect
    /// from this process's env and TTYs.
    pub invoker: Option<Invoker>,
    /// Single-run supervisor processes only (`App::supervise`, a foreground
    /// non-fan-out `rhand run`): become a child subreaper, reap adopted children
    /// while running and, after killing the child group on timeout/cancel/watchdog,
    /// SIGKILL every remaining direct child of this process (descendants that
    /// escaped via `setsid` are reparented here). NEVER set it in a process
    /// hosting several runs (MCP server, fan-out): the sweep would kill the
    /// other runs' children.
    pub reap_descendants: bool,
}

// ---------------------------------------------------------------------------
// Attribution.

/// Env var names whose presence means a coding agent is the caller. Names only.
fn agent_marker(name: &str) -> bool {
    matches!(
        name,
        "CLAUDECODE"
            | "CLAUDE_CODE_ENTRYPOINT"
            | "GEMINI_CLI"
            | "MUSE_SESSION_ID"
            | "MUSE_THREAD_ID"
    ) || (name.starts_with("CODEX_") && (name.contains("THREAD") || name.contains("SANDBOX")))
}

/// Pure invoker classification. Precedence: `RHAND_INVOKER` override, nested rhand
/// (`RHAND_RUN_ID`), agent env markers, both stdin+stdout TTYs => human, else unknown.
pub fn detect_invoker(
    env: &BTreeMap<String, String>,
    stdin_tty: bool,
    stdout_tty: bool,
) -> Invoker {
    let inv = |kind, evidence: Vec<String>| Invoker { kind, evidence };
    match env
        .get("RHAND_INVOKER")
        .map(|v| v.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("agent") => return inv(InvokerKind::Agent, vec!["RHAND_INVOKER=agent".into()]),
        Some("human") => return inv(InvokerKind::Human, vec!["RHAND_INVOKER=human".into()]),
        _ => {}
    }
    let mut ev = Vec::new();
    if let Some(id) = env.get("RHAND_RUN_ID").filter(|v| !v.is_empty()) {
        ev.push(parent_run_evidence(id));
    }
    ev.extend(
        env.keys()
            .filter(|k| agent_marker(k))
            .map(|k| format!("env {k} present")),
    );
    if !ev.is_empty() {
        return inv(InvokerKind::Agent, ev);
    }
    if stdin_tty && stdout_tty {
        return inv(
            InvokerKind::Human,
            vec!["stdin and stdout are TTYs; no agent env markers".into()],
        );
    }
    inv(
        InvokerKind::Unknown,
        vec![format!(
            "no agent env markers; stdin_tty={stdin_tty} stdout_tty={stdout_tty}"
        )],
    )
}

fn parent_run_evidence(id: &str) -> String {
    format!("parent rhand run {id}")
}

pub(crate) fn process_env() -> BTreeMap<String, String> {
    std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .collect()
}

/// Classify this process's caller from its env and TTYs.
pub fn current_invoker() -> Invoker {
    // Hosted mode classified the caller from its own env before replacing it (host::apply).
    if let Some(i) = crate::host::pinned_invoker() {
        return i;
    }
    let tty = |fd| unsafe { libc::isatty(fd) == 1 };
    detect_invoker(&process_env(), tty(0), tty(1))
}

/// Default cap on nested rhand launches (`RHAND_MAX_DEPTH` overrides).
pub const DEFAULT_MAX_DEPTH: u32 = 8;

/// Depth guard (pure): the depth a child launched from `env` would run at, or a
/// teaching refusal when it would exceed `RHAND_MAX_DEPTH` (default 8).
pub fn launch_depth(env: &BTreeMap<String, String>) -> Result<u32, String> {
    let depth = env
        .get("RHAND_DEPTH")
        .and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(0)
        + 1;
    let max = env
        .get("RHAND_MAX_DEPTH")
        .and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(DEFAULT_MAX_DEPTH);
    if depth > max {
        let parent = env
            .get("RHAND_RUN_ID")
            .filter(|v| !v.is_empty())
            .map(String::as_str)
            .unwrap_or("unknown");
        return Err(format!(
            "refused to launch: rhand nesting depth {depth} exceeds RHAND_MAX_DEPTH={max} (parent_run_id {parent}; \
             walk the chain with rhand status <id> / parent_run_id). This usually means agents are recursively \
             delegating; stop the loop, or raise RHAND_MAX_DEPTH if the nesting is intended."
        ));
    }
    Ok(depth)
}

fn parent_run_id() -> Option<String> {
    std::env::var("RHAND_RUN_ID").ok().filter(|v| !v.is_empty())
}

// ---------------------------------------------------------------------------
// In-process cancellation: App::cancel on a run supervised by this same process
// (e.g. the MCP server) must not SIGTERM itself; it notifies the run instead.

fn cancel_registry() -> &'static Mutex<HashMap<String, Arc<Notify>>> {
    static REG: OnceLock<Mutex<HashMap<String, Arc<Notify>>>> = OnceLock::new();
    REG.get_or_init(Default::default)
}

/// Returns true if `run_id` is executing in this process and was notified.
pub(crate) fn cancel_in_process(run_id: &str) -> bool {
    match cancel_registry().lock().unwrap().get(run_id) {
        Some(n) => {
            n.notify_one();
            true
        }
        None => false,
    }
}

/// Record a cancel for a run that may not have reached `execute` yet (a detached
/// supervisor signalled while still reading its stdin payload). `Notify` keeps
/// the permit, so `execute` (which reuses this entry) kills the child at once.
pub(crate) fn request_cancel_early(run_id: &str) {
    cancel_registry()
        .lock()
        .unwrap()
        .entry(run_id.to_string())
        .or_default()
        .notify_one();
}

struct CancelGuard(String);
impl Drop for CancelGuard {
    fn drop(&mut self) {
        cancel_registry().lock().unwrap().remove(&self.0);
    }
}

// ---------------------------------------------------------------------------
// Event recording: persist first, deliver second.

struct Recorder<'a> {
    handle: &'a RunHandle,
    on_event: Option<EventSink>,
    seq: u64,
    state: RunState,
    last_state_write: Instant,
    /// Exact-value secret scrubber.
    scrub: Scrubber,
    /// A possible credential prefix must not be persisted as separate text deltas.
    pending_delta: String,
    /// Set when events.ndjson could not be written: nothing further is delivered.
    broken: Option<String>,
    advisory_warnings: Vec<String>,
    isolate_advisory_tail: bool,
}

impl<'a> Recorder<'a> {
    fn emit(&mut self, kind: EventKind, src: Option<u64>) -> Result<(), RhandError> {
        let native = src.is_some();
        if matches!(kind, EventKind::ContextCeiling { .. }) {
            if let Err(error) = self.emit_event(kind, src, native) {
                self.advisory_warning(error);
            }
            return Ok(());
        }
        self.emit_event(kind, src, native)
    }

    fn advisory_warning(&mut self, error: RhandError) {
        let warning = format!("context ceiling event could not be recorded: {error}");
        let warning = redact::redact_secrets(&self.scrub.str(&warning));
        let _ = writeln!(std::io::stderr().lock(), "rhand: {warning}");
        self.advisory_warnings.push(warning);
    }

    fn emit_admission_ceiling(&mut self) {
        if let Some(event) = crate::resume_policy::retained_ceiling_event(self.handle) {
            // Optional evidence never poisons this recorder or gates the launch.
            let _ = self.emit(event, None);
        }
    }
    /// An event the parser derived from a harness stderr line: it has no stdout `src`,
    /// but it is still the harness's own activity.
    fn emit_from_stderr(&mut self, kind: EventKind) -> Result<(), RhandError> {
        self.emit_event(kind, None, true)
    }
    fn emit_event(
        &mut self,
        mut kind: EventKind,
        src: Option<u64>,
        native: bool,
    ) -> Result<(), RhandError> {
        if let EventKind::TextDelta { text } = &mut kind {
            *text = self
                .scrub
                .credential_delta(&mut self.pending_delta, text, false);
            if text.is_empty() {
                return Ok(());
            }
        } else if !self.pending_delta.is_empty()
            && matches!(
                kind,
                EventKind::TurnCompleted { .. }
                    | EventKind::RunFinished { .. }
                    | EventKind::AssistantText { .. }
            )
        {
            let text = self
                .scrub
                .credential_delta(&mut self.pending_delta, "", true);
            self.record_event(EventKind::TextDelta { text }, src, native)?;
        }
        self.record_event(kind, src, native)
    }

    fn record_event(
        &mut self,
        mut kind: EventKind,
        src: Option<u64>,
        native: bool,
    ) -> Result<(), RhandError> {
        match &mut kind {
            EventKind::Error { failure } => {
                failure.message = redact::redact_failure_message(&failure.message)
            }
            EventKind::Notice { text } => *text = redact::redact_secrets(text),
            EventKind::Retry { reason, .. } => *reason = redact::redact_secrets(reason),
            _ => {}
        }
        if !self.scrub.is_empty() && !matches!(kind, EventKind::TextDelta { .. }) {
            let answer = matches!(kind, EventKind::AssistantText { .. });
            kind = self.scrub.typed(
                &kind,
                &[
                    "/type",
                    "/status",
                    "/failure/class",
                    "/failure/native_code",
                    "/failure/source",
                    "/usage/cost_source",
                    "/observation/source",
                    "/observation/staleness",
                    "/phase",
                    "/harness",
                    "/cwd",
                ],
                answer,
            )?;
        }
        if self.broken.is_some() {
            return Ok(()); // evidence capture already failed: deliver nothing unsaved
        }
        let ts = now_rfc3339();
        if let EventKind::ContextObserved { observation } = &mut kind {
            observation.observed_at = Some(ts.clone());
            self.state.context = Some(observation.clone());
        }
        let ev = Event {
            seq: self.seq + 1,
            ts: Some(ts.clone()),
            src,
            kind,
        };
        if matches!(ev.kind, EventKind::ContextCeiling { .. }) {
            match self.handle.append_ceiling_event(&ev) {
                Ok(()) => {
                    self.seq = ev.seq;
                    if let Some(cb) = &self.on_event {
                        cb(&ev);
                    }
                }
                Err((error, isolate_tail)) => {
                    self.isolate_advisory_tail |= isolate_tail;
                    self.advisory_warning(error);
                }
            }
            return Ok(());
        }
        if let Err(e) = self
            .handle
            .append_required_event(&ev, self.isolate_advisory_tail)
        {
            self.broken = Some(e.to_string());
            return Ok(());
        }
        self.seq = ev.seq;
        self.isolate_advisory_tail = false;
        if let EventKind::Usage { usage, delta } = &ev.kind {
            crate::ledger::observe(&mut self.state.usage, usage, *delta)?;
        }
        // Only events parsed from the harness's own output (stdout lines carry `src`;
        // stderr-derived events are flagged by `emit_from_stderr`) count as activity:
        // rhand's synthesized notices (stall, warnings) must not make a silent run look
        // active in `status`.
        if native {
            self.state.last_event_at = Some(ts);
        }
        if matches!(
            ev.kind,
            EventKind::ContextObserved { .. } | EventKind::Usage { .. }
        ) || self.last_state_write.elapsed() >= STATE_THROTTLE
        {
            self.write_state()?;
        }
        if let Some(cb) = &self.on_event {
            cb(&ev);
        }
        Ok(())
    }
    fn scrub_invoker(scrub: &Scrubber, invoker: &mut Option<Invoker>) {
        if let Some(invoker) = invoker {
            for evidence in &mut invoker.evidence {
                *evidence = redact::redact_secrets(&scrub.str(evidence));
            }
        }
    }

    fn write_state(&mut self) -> Result<(), RhandError> {
        Self::scrub_invoker(&self.scrub, &mut self.state.invoker);
        self.handle.write_state(&self.state)?;
        self.last_state_write = Instant::now();
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Binary resolution, version probe, env.

fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

/// Absolute path with a canonical directory (relative paths resolve against
/// rhand's own cwd NOW, not the request cwd the child later runs in). The file
/// name is kept, not symlink-resolved, so argv[0]-dispatching tools still work.
fn absolutize(p: &Path) -> Option<PathBuf> {
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(p)
    };
    let name = abs.file_name()?.to_owned();
    Some(std::fs::canonicalize(abs.parent()?).ok()?.join(name))
}

/// Resolve to an absolute executable path: a relative `name` or a relative
/// PATH entry (including the empty entry) resolves against rhand's cwd.
fn which(name: &str) -> Option<PathBuf> {
    if name.contains('/') {
        let p = absolutize(Path::new(name))?;
        return is_executable(&p).then_some(p);
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(name))
        .filter_map(|p| absolutize(&p))
        .find(|p| is_executable(p))
}

/// Manifest `default_binary` meaning "this rhand executable" (e.g. the api harness).
pub const SELF_BINARY: &str = "@self";

/// `Ok(path)` or `Err(teaching message)` for a HarnessMissing failure.
/// Order: `$<binary_env>` override, then `@self` (current exe), then PATH.
pub fn resolve_binary(m: &HarnessManifest) -> Result<PathBuf, String> {
    if !m.binary_env.is_empty() {
        if let Some(v) = std::env::var_os(&m.binary_env).filter(|v| !v.is_empty()) {
            let v = v.to_string_lossy().to_string();
            return which(&v).ok_or_else(|| {
                if m.id == "muse" && m.binary_env == "RHAND_MUSE_BIN" {
                    if let Some(message) =
                        rhand_muse::sandbox::stale_override_message(Path::new(&v))
                    {
                        return message;
                    }
                }
                format!(
                    "${} is set to '{v}', which is not an executable file. Fix or unset {}.",
                    m.binary_env, m.binary_env
                )
            });
        }
    }
    if m.default_binary == SELF_BINARY {
        return std::env::current_exe().map_err(|e| {
            format!("harness '{}' runs rhand itself ('@self'), but the rhand executable cannot be located: {e}", m.id)
        });
    }
    which(&m.default_binary).ok_or_else(|| {
        let env_hint = if m.binary_env.is_empty() { String::new() } else { format!(", or set {}=/path/to/binary", m.binary_env) };
        format!(
            "harness '{}' not found: '{}' is not on PATH. Install {}{env_hint}. Run `rhand doctor` to check all harnesses.",
            m.id, m.default_binary, m.display_name
        )
    })
}

/// Best effort: first non-empty line of stdout (else stderr), within 5s.
/// Runs with the child's effective env (route unsets applied), never ambient.
/// Owned like the main child: own process group, PR_SET_PDEATHSIG, and the whole
/// group is SIGKILLed on timeout, completion or drop. The returned line is
/// secret-scrubbed and pattern-redacted before it can reach any record.
async fn probe_version(
    binary: PathBuf,
    args: Vec<String>,
    env: BTreeMap<String, String>,
    scrub: Scrubber,
    reaped: Arc<AtomicBool>,
) -> Option<String> {
    if args.is_empty() {
        reaped.store(true, Ordering::Release);
        return None;
    }
    let mut cmd = tokio::process::Command::new(binary);
    cmd.args(args)
        .env_clear()
        .envs(env)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);
    let parent_pid = std::process::id() as libc::pid_t;
    unsafe {
        cmd.pre_exec(move || {
            if libc::prctl(
                libc::PR_SET_PDEATHSIG,
                libc::SIGKILL as libc::c_ulong,
                0,
                0,
                0,
            ) != 0
            {
                return Err(std::io::Error::last_os_error());
            }
            if libc::getppid() != parent_pid {
                return Err(std::io::Error::from_raw_os_error(libc::EPIPE));
            }
            Ok(())
        });
    }
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(_) => {
            reaped.store(true, Ordering::Release);
            return None;
        }
    };
    struct KillGroupOnDrop(Option<u32>);
    impl KillGroupOnDrop {
        fn kill(&self) {
            if let Some(pgid) = self.0 {
                #[cfg(test)]
                assert!(killpg(pgid, 0), "version probe group already released");
                killpg(pgid, libc::SIGKILL);
            }
        }
        fn disarm(&mut self) {
            self.0 = None;
        }
    }
    impl Drop for KillGroupOnDrop {
        fn drop(&mut self) {
            self.kill();
        }
    }
    // On cancellation the kill must run before the group pin drops.
    let Some(guard) = child
        .id()
        .and_then(|pgid| GroupGuard::spawn(pgid, KILL_GRACE).ok())
    else {
        // Without a guard, stop while the unreaped leader still pins the group.
        drop(KillGroupOnDrop(child.id()));
        reaped.store(child.wait().await.is_ok(), Ordering::Release);
        return None;
    };
    let mut kill_on_drop = KillGroupOnDrop(child.id());
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let mut stdout_bytes = Vec::new();
    let mut stderr_bytes = Vec::new();
    // Borrow the Child so timeout cancels its wait, never drops its ownership.
    let out = tokio::time::timeout(VERSION_PROBE_TIMEOUT, async {
        tokio::try_join!(
            child.wait(),
            async {
                match &mut stdout {
                    Some(pipe) => pipe.read_to_end(&mut stdout_bytes).await,
                    None => Ok(0),
                }
            },
            async {
                match &mut stderr {
                    Some(pipe) => pipe.read_to_end(&mut stderr_bytes).await,
                    None => Ok(0),
                }
            },
        )
    })
    .await;
    kill_on_drop.kill();
    kill_on_drop.disarm();
    let child_reaped = matches!(&out, Ok(Ok(_))) || child.wait().await.is_ok();
    guard.disarm().await; // reap before a later descendant sweep
    reaped.store(child_reaped, Ordering::Release);
    out.ok()?.ok()?;
    let pick = |b: &[u8]| {
        String::from_utf8_lossy(b)
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .map(|l| {
                redact::redact_secrets(&scrub.str(l))
                    .chars()
                    .take(200)
                    .collect()
            })
    };
    pick(&stdout_bytes).or_else(|| pick(&stderr_bytes))
}

pub(crate) struct ChildEnv {
    pub env: BTreeMap<String, String>,
    pub conflicts: Vec<String>,
    pub unset_applied: Vec<String>,
}

/// Env vars that are rhand-internal plumbing, removed from every harness child.
/// `RHAND_RUNS_DIR` exists only to point `rhand __supervise` at its
/// launcher's store; completion metadata belongs only to the hook. The child contract (`RHAND_RUN_ID`,
/// `RHAND_PARENT_RUN_ID`, `RHAND_DEPTH`) is assigned below, and user settings
/// (`RHAND_HOME`, `RHAND_CONFIG`, `RHAND_*_BIN`, ...) pass through like any env.
pub const RHAND_INTERNAL_ENV: &[&str] = &[
    "RHAND_RUNS_DIR",
    "RHAND_RUN_DIR",
    "RHAND_RUN_EXIT",
    "RHAND_RUN_STATUS",
];

/// Inherited env after route and adapter unsets and noninteractive Git defaults, then
/// route.env_set + spec.env_set + req.env,
/// then attribution: `RHAND_RUN_ID=<run_id>`, `RHAND_PARENT_RUN_ID=<inherited RHAND_RUN_ID>`
/// (removed when not nested), `RHAND_INTERNAL_ENV` removed, and `RHAND_INVOKER` removed (an override applies to
/// one invocation; a nested rhand must still see itself as agent-invoked).
/// Conflicts: billing-sensitive names present in the FINAL env that the route did not set.
pub(crate) fn child_env(
    m: &HarnessManifest,
    req: &RunRequest,
    spec: &CommandSpec,
    run_id: &str,
) -> ChildEnv {
    child_env_from(process_env(), m, req, spec, run_id)
}

fn child_env_from(
    mut env: BTreeMap<String, String>,
    m: &HarnessManifest,
    req: &RunRequest,
    spec: &CommandSpec,
    run_id: &str,
) -> ChildEnv {
    let depth = launch_depth(&env).unwrap_or(DEFAULT_MAX_DEPTH + 1);
    let inherited_run = env.get("RHAND_RUN_ID").filter(|v| !v.is_empty()).cloned();
    let route = req.route.as_ref();
    let route_unset: Vec<String> = route.map(|r| r.env_unset.clone()).unwrap_or_default();
    // Visibility: declared route unsets and names removed by the adapter or Git scrub.
    let mut unset_applied = route_unset.clone();
    for k in &spec.env_unset {
        if env.contains_key(k) && !unset_applied.contains(k) {
            unset_applied.push(k.clone());
        }
    }
    for k in route_unset.iter().chain(spec.env_unset.iter()) {
        env.remove(k);
    }
    let host = crate::host::active();
    let host_declares = |name: &str| {
        host.as_ref()
            .is_some_and(|snapshot| snapshot.declared.iter().any(|key| key == name))
    };
    for name in ["SSH_ASKPASS", "GIT_ASKPASS"] {
        if !host_declares(name)
            && env.remove(name).is_some()
            && !unset_applied.iter().any(|key| key == name)
        {
            unset_applied.push(name.into());
        }
    }
    if !host_declares("GIT_TERMINAL_PROMPT") {
        env.insert("GIT_TERMINAL_PROMPT".into(), "0".into());
    }
    if let Some(r) = route {
        env.extend(r.env_set.iter().map(|(k, v)| (k.clone(), v.clone())));
    }
    env.extend(spec.env_set.iter().map(|(k, v)| (k.clone(), v.clone())));
    env.extend(req.env.iter().map(|(k, v)| (k.clone(), v.clone())));
    env.remove("RHAND_INVOKER");
    // rhand-internal plumbing never reaches a harness: a nested rhand must
    // resolve its own store from RHAND_HOME / XDG, not this supervisor's.
    for k in RHAND_INTERNAL_ENV {
        env.remove(*k);
    }
    env.remove("RHAND_PARENT_RUN_ID");
    if let Some(p) = inherited_run {
        env.insert("RHAND_PARENT_RUN_ID".into(), p);
    }
    env.insert("RHAND_RUN_ID".into(), run_id.to_string());
    // Depth is the supervisor's to assign: a caller-supplied RHAND_DEPTH is overwritten.
    env.insert("RHAND_DEPTH".into(), depth.to_string());
    let conflicts = m
        .billing_sensitive_env
        .iter()
        .filter(|k| env.contains_key(*k) && !route.is_some_and(|r| r.env_set.contains_key(*k)))
        .cloned()
        .collect();
    ChildEnv {
        env,
        conflicts,
        unset_applied,
    }
}

/// The serde name of a billing value (e.g. "subscription").
pub(crate) fn billing_name(b: Billing) -> String {
    serde_json::to_value(b)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_else(|| format!("{b:?}"))
}

/// Pre-spawn `require_billing` check: `Some(message)` when the route's declared
/// billing or billing-sensitive ambient env contradicts the requirement.
pub(crate) fn billing_refusal(req: &RunRequest, conflicts: &[String]) -> Option<String> {
    let want = req.require_billing?;
    let w = billing_name(want);
    if let Some(r) = &req.route {
        if !billing::agrees(want, r.billing) {
            return Some(format!(
                "require_billing={w} refused to launch: route '{}' declares billing {}. \
                 Pick a route that declares {w} (rhand list routes; e.g. --route claude-subscription strips API keys) \
                 or drop --require-billing.",
                r.name,
                billing_name(r.billing)
            ));
        }
    }
    if req.harness == "api" && !billing::agrees(want, Billing::Payg) {
        let Some(r) = &req.route else {
            return Some(format!(
                "require_billing={w} refused to launch: the api harness only supports metered API billing \
                 (payg or api_credits) without a route; pass a route declaring {w} with a custom \
                 RHAND_API_BASE_URL and RHAND_API_KEY, use a native subscription/coding-plan harness, \
                 or change --require-billing."
            ));
        };
        let effective_base_url = req
            .env
            .get("RHAND_API_BASE_URL")
            .or_else(|| r.env_set.get("RHAND_API_BASE_URL"))
            .map(String::as_str);
        if !effective_base_url.is_some_and(rhand_api::is_custom_endpoint) {
            let reason = match effective_base_url.map(str::trim) {
                None | Some("") => "effective RHAND_API_BASE_URL is unset or blank",
                Some(_) => {
                    "effective RHAND_API_BASE_URL points at a default metered provider endpoint"
                }
            };
            return Some(format!(
                "require_billing={w} refused to launch: route '{}' on the api harness cannot satisfy {w} \
                 because {reason}. Configure a custom (non-default) RHAND_API_BASE_URL on the route \
                 (and do not override it to blank or a default endpoint via --env), or change --require-billing.",
                r.name
            ));
        }
        let route_sets_key = r
            .env_set
            .get("RHAND_API_KEY")
            .is_some_and(|v| !v.trim().is_empty());
        let cleared_by_env = req
            .env
            .get("RHAND_API_KEY")
            .is_some_and(|v| v.trim().is_empty());
        if !route_sets_key || cleared_by_env {
            let reason = if !route_sets_key {
                "route does not set a non-empty RHAND_API_KEY"
            } else {
                "request --env clears RHAND_API_KEY"
            };
            return Some(format!(
                "require_billing={w} refused to launch: route '{}' on the api harness cannot satisfy {w} \
                 because {reason} (it could fall back to an ambient metered ANTHROPIC_API_KEY/OPENAI_API_KEY). \
                 Set RHAND_API_KEY on the route (and do not clear it via --env), or change --require-billing.",
                r.name
            ));
        }
    }
    if !conflicts.is_empty() {
        let names = conflicts.join(", ");
        let route = req
            .route
            .as_ref()
            .map(|r| format!("route '{}' does not set or strip them", r.name));
        return Some(format!(
            "require_billing={w} refused to launch: billing-sensitive env present: {names} ({}), so the harness \
             could bill someone else. Unset {names}, or use a route whose env_unset strips them \
             (--route claude-subscription strips API keys).",
            route.unwrap_or_else(|| "no route given".into())
        ));
    }
    None
}

/// `*`-only glob: `*` matches any run of characters (including none).
pub(crate) fn glob_match(pattern: &str, text: &str) -> bool {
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

/// Pre-spawn `strict_model` check: `Some(message)` when the guarantee can never hold.
pub(crate) fn strict_model_refusal(req: &RunRequest, served_support: Support) -> Option<String> {
    if !req.strict_model {
        return None;
    }
    if served_support == Support::Unsupported {
        return Some(format!(
            "{} does not report the served model; --strict-model cannot be honored. \
             Drop --strict-model, or use a harness that reports it (rhand doctor shows served_model support).",
            req.harness
        ));
    }
    if req.expected_served.is_empty() {
        return Some(
            "--strict-model needs a requested model to check against: pass -m <model or alias>."
                .to_string(),
        );
    }
    None
}

/// Settle-time `strict_model` check: `Some(message)` when the served model is
/// absent or matches none of `expected_served`.
pub(crate) fn strict_model_mismatch(req: &RunRequest, served: Option<&str>) -> Option<String> {
    if !req.strict_model {
        return None;
    }
    let requested = req.model.as_deref().unwrap_or("(none)");
    let patterns = req.expected_served.join(", ");
    match served {
        Some(s) if req.expected_served.iter().any(|p| glob_match(p, s)) => None,
        Some(s) => Some(format!(
            "strict_model: requested '{requested}' but the harness served '{s}', which matches none of [{patterns}]. \
             Outputs are kept; pin a full model id with -m, or drop --strict-model."
        )),
        None => Some(format!(
            "strict_model: requested '{requested}' but the harness reported no served model, so [{patterns}] \
             could not be checked. Outputs are kept; drop --strict-model to accept unverified models."
        )),
    }
}

/// Settle-time warning when `strict_model` is off and the harness served a model that
/// matches none of `expected_served` (a requested haiku served as sonnet must
/// never pass silently). `None` when strict (that path fails instead), when nothing was
/// requested, or when the served model is unknown.
pub(crate) fn served_model_divergence(req: &RunRequest, served: Option<&str>) -> Option<String> {
    if req.strict_model || req.expected_served.is_empty() {
        return None;
    }
    let s = served?;
    if req.expected_served.iter().any(|p| glob_match(p, s)) {
        return None;
    }
    Some(format!(
        "served model differs from the request: requested '{}' but the harness served '{s}' (expected [{}]). \
         Pass --strict-model to fail on this instead.",
        req.model.as_deref().unwrap_or("(none)"),
        req.expected_served.join(", ")
    ))
}

pub(crate) fn route_info_base(req: &RunRequest) -> RouteInfo {
    RouteInfo {
        name: req.route.as_ref().map(|r| r.name.clone()),
        declared_billing: req
            .route
            .as_ref()
            .map(|r| r.billing)
            .unwrap_or(Billing::Unknown),
        ..Default::default()
    }
}

// ---------------------------------------------------------------------------
// Settlement.

struct Settle<'a> {
    req: &'a RunRequest,
    harness: HarnessInfo,
    route: RouteInfo,
    started_at: String,
    started: Instant,
    invoker: Option<Invoker>,
    /// What justified Succeeded (set by `execute` after the evidence check).
    evidence: Option<String>,
    /// The adapter's reading of its own billing evidence (`Harness::billing_from_evidence`).
    from_evidence: Option<Billing>,
    native_session_path: Option<PathBuf>,
    served_model_support: Support,
    selected_issue: Option<String>,
    /// Hosted-mode tags (`host::check_run`), merged over the request's own.
    host_tags: BTreeMap<String, String>,
    recovering: bool,
}

impl<'a> Settle<'a> {
    fn new(
        req: &'a RunRequest,
        harness: HarnessInfo,
        opts: &ExecOptions,
        started_at: String,
        started: Instant,
    ) -> Self {
        Settle {
            req,
            harness,
            route: route_info_base(req),
            started_at,
            started,
            invoker: Some(opts.invoker.clone().unwrap_or_else(current_invoker)),
            evidence: None,
            from_evidence: None,
            native_session_path: None,
            served_model_support: Support::Unverified,
            selected_issue: None,
            host_tags: BTreeMap::new(),
            recovering: false,
        }
    }

    fn finish(
        self,
        rec: &mut Recorder,
        mut outcome: Outcome,
        exit: ExitInfo,
    ) -> Result<RunResult, RhandError> {
        outcome.warnings.append(&mut rec.advisory_warnings);
        outcome
            .warnings
            .extend(crate::resume_policy::retained_warnings(rec.handle));
        if self.req.allow_mcp {
            outcome.warnings.push("MCP isolation: none (--allow-mcp / allow_mcp=true); configured user MCP servers may remain reachable outside shell/file permission restrictions".into());
        }
        let mut route = RouteInfo {
            evidence: outcome.billing_evidence.clone(),
            ..self.route
        };
        let v = billing::settle_billing(
            &self.harness.id,
            route.name.as_deref(),
            route.declared_billing,
            route.evidence.as_deref(),
            self.from_evidence,
        );
        (
            route.effective_billing,
            route.billing_basis,
            route.billing_note,
        ) = (v.effective, v.basis.to_string(), v.note);
        if let Some(w) = v.warning {
            outcome.warnings.push(w);
        }
        if outcome.usage == rhand_core::Usage::default() {
            outcome.usage = rec.state.usage.clone();
        } else {
            crate::ledger::retain_observed(&mut outcome.usage, &rec.state.usage);
        }
        billing::label_cost(&mut outcome.usage, route.effective_billing);
        if let Some(want) = self.req.require_billing {
            let got = self.from_evidence.unwrap_or(route.effective_billing);
            if !billing::agrees(want, got) && got != Billing::Unknown {
                let f = Failure::new(
                    FailureClass::BillingMismatch,
                    format!(
                        "require_billing={} but this run was billed as {} ({}): {}",
                        billing_name(want),
                        billing_name(got),
                        if self.from_evidence.is_some() {
                            "native evidence"
                        } else {
                            &route.billing_basis
                        },
                        route.evidence.as_deref().unwrap_or("no native evidence")
                    ),
                    "supervisor",
                );
                if outcome.status == Status::Succeeded {
                    rec.emit(EventKind::Error { failure: f.clone() }, None)?;
                    outcome.status = Status::Failed;
                    outcome.failure = Some(f);
                } else {
                    outcome.warnings.push(f.message);
                }
            } else if got == Billing::Unknown {
                // Opt-in guarantee: absent evidence is a refusal, not a pass.
                let msg = format!(
                    "require_billing={} could not establish billing: billing is unknown ({}). \
                     Use a route that declares the billing (rhand list routes) or drop --require-billing.",
                    billing_name(want),
                    route.billing_note
                );
                if outcome.status == Status::Succeeded {
                    let f = Failure::new(FailureClass::BillingMismatch, msg, "supervisor");
                    rec.emit(EventKind::Error { failure: f.clone() }, None)?;
                    outcome.status = Status::Failed;
                    outcome.failure = Some(f);
                } else {
                    outcome.warnings.push(msg);
                }
            }
        }
        if let Some(w) = served_model_divergence(self.req, outcome.served_model.as_deref()) {
            outcome.warnings.push(w);
        }
        if let Some(msg) = strict_model_mismatch(self.req, outcome.served_model.as_deref()) {
            let f = Failure::new(FailureClass::ModelMismatch, msg, "supervisor");
            if outcome.status == Status::Succeeded {
                rec.emit(EventKind::Error { failure: f.clone() }, None)?;
                outcome.status = Status::Failed;
                outcome.failure = Some(f);
            } else {
                outcome.warnings.push(f.message);
            }
        }
        if let Some(sid) = &outcome.native_session_id {
            let entry = SessionIndexEntry {
                native_session_id: rec.scrub.credential_str(sid),
                harness: self.harness.id.clone(),
                run_id: rec.handle.run_id.clone(),
            };
            if let Err(e) = rec.handle.store().index_session(&entry) {
                outcome
                    .warnings
                    .push(format!("session index not updated: {e}"));
            }
        }
        let evidence = if outcome.status == Status::Succeeded {
            self.evidence
        } else {
            None
        };
        if outcome.status == Status::Failed {
            let exit_reason = match (exit.code, exit.signal) {
                (Some(code), _) => format!("exit {code}"),
                (_, Some(signal)) => format!("signal {signal}"),
                _ => "run failed without an exit code".into(),
            };
            if outcome.failure.is_none() {
                let class = if exit.code == Some(0) {
                    FailureClass::ProtocolError
                } else {
                    FailureClass::HarnessCrash
                };
                let failure = Failure::new(class, &exit_reason, "exit");
                rec.emit(
                    EventKind::Error {
                        failure: failure.clone(),
                    },
                    None,
                )?;
                outcome.failure = Some(failure);
            }
            if let Some(failure) = outcome.failure.as_mut() {
                if failure.message.trim().is_empty() {
                    failure.message = exit_reason;
                }
                if failure.class == FailureClass::ContextOverflow || failure.source == "exit" {
                    if let Some(context) = &rec.state.context {
                        let size = match context.context_window.filter(|window| *window > 0) {
                            Some(window) => format!(
                                "{} of {window} tokens ({:.0}%)",
                                context.input_tokens,
                                context.input_tokens as f64 * 100.0 / window as f64
                            ),
                            None => format!("{} tokens (window unreported)", context.input_tokens),
                        };
                        failure
                            .message
                            .push_str(&format!("; last observed context {size}"));
                    }
                }
            }
        }
        // Redact failure records (never final_text / structured_output).
        let sc = rec.scrub.clone();
        let mut exit = exit;
        exit.stderr_tail = redact::redact_secrets(&sc.str(&exit.stderr_tail));
        if let Some(f) = outcome.failure.as_mut() {
            f.message = redact::redact_failure_message(&sc.str(&f.message));
        }
        for w in outcome.warnings.iter_mut() {
            *w = redact::redact_secrets(&sc.str(w));
        }
        route.billing_note = redact::redact_secrets(&sc.str(&route.billing_note));
        route.evidence = route.evidence.map(|e| redact::redact_secrets(&sc.str(&e)));
        let finished_at = now_rfc3339();
        let served_unverified = outcome.served_model.is_none().then(|| {
            served_model_unverified(
                &self.harness.id,
                self.served_model_support,
                outcome.selected_model.as_deref(),
                self.selected_issue.as_deref(),
            )
        });
        let mut result = RunResult {
            schema: RESULT_SCHEMA.to_string(),
            run_id: rec.handle.run_id.clone(),
            status: outcome.status,
            final_text: outcome.final_text,
            structured_output: outcome.structured_output,
            failure: outcome.failure,
            harness: self.harness,
            model: ModelInfo {
                requested: self.req.model.clone(),
                served: outcome.served_model,
                selected: outcome.selected_model,
                served_unverified,
            },
            effort: self.req.effort.clone(),
            perms: self.req.perms,
            persona: self.req.persona.as_ref().map(|p| p.name.clone()),
            preset: self.req.preset.clone(),
            route,
            resume_policy: self.req.resume_policy.clone(),
            native_session_id: outcome.native_session_id,
            native_session_path: self.native_session_path,
            evidence,
            invoker: self.invoker,
            parent_run_id: parent_run_id(),
            usage: outcome.usage,
            context: rec.state.context.clone(),
            exit,
            started_at: self.started_at,
            finished_at: finished_at.clone(),
            duration_ms: self.started.elapsed().as_millis() as u64,
            run_dir: rec.handle.dir.clone(),
            warnings: outcome.warnings,
            tags: {
                let mut t = self.req.tags.clone();
                t.extend(self.host_tags);
                if self.req.allow_mcp {
                    t.insert("rhand_mcp_isolation".into(), "none".into());
                }
                t
            },
        };
        rec.emit(
            EventKind::RunFinished {
                status: result.status,
            },
            None,
        )?;
        // any events.ndjson append failure (including RunFinished's own)
        // makes the evidence incomplete, so the run cannot settle as anything else.
        if let Some(err) = rec.broken.clone() {
            if let Some(prev) = result.failure.take() {
                result.warnings.push(prev.message);
            }
            let f = capture_failure(&err);
            result.failure = Some(Failure {
                message: redact::redact_failure_message(&rec.scrub.str(&f.message)),
                ..f
            });
            result.status = Status::Failed;
            result.evidence = None;
        }
        Recorder::scrub_invoker(&rec.scrub, &mut result.invoker);
        result = rec.scrub.typed(
            &result,
            &[
                "/schema",
                "/status",
                "/perms",
                "/route/declared_billing",
                "/route/effective_billing",
                "/invoker/kind",
                "/failure/class",
                "/failure/native_code",
                "/failure/source",
                "/usage/cost_source",
                "/context/source",
                "/context/staleness",
                "/route/billing_basis",
                "/route/name",
                "/route/conflicts",
                "/route/env_unset_applied",
                "/run_id",
                "/run_dir",
                "/parent_run_id",
                "/harness",
                "/native_session_path",
            ],
            true,
        )?;
        if self.recovering {
            result = rec.handle.write_recovered_result(&result)?;
        } else {
            rec.handle.write_result(&result)?;
        }
        rec.state.state = Lifecycle::Settled;
        rec.state.status = Some(result.status);
        rec.state.finished_at = Some(result.finished_at.clone());
        rec.state.usage = result.usage.clone();
        rec.state.model = result
            .model
            .served
            .clone()
            .or(result.model.requested.clone());
        rec.state.invoker = result.invoker.clone().or(rec.state.invoker.clone());
        rec.state.cost = crate::ledger::cost_for(
            &result.usage,
            &result.harness.id,
            rec.state.model.as_deref(),
            result.route.effective_billing,
            &rec.handle.prices()?,
        );
        let state_write = rec.write_state();
        if !self.recovering {
            crate::on_settle::run(rec.handle, self.req, &result, &rec.scrub);
        }
        state_write?;
        Ok(result)
    }

    /// Settle a run that never launched a child: RunStarted, Error, RunFinished.
    fn unlaunched(self, rec: &mut Recorder, failure: Failure) -> Result<RunResult, RhandError> {
        rec.emit(
            EventKind::RunStarted {
                harness: self.harness.id.clone(),
                pid: None,
            },
            None,
        )?;
        rec.emit_admission_ceiling();
        rec.emit(
            EventKind::Error {
                failure: failure.clone(),
            },
            None,
        )?;
        let mut outcome = Outcome::failed(failure);
        outcome.billing_evidence = self.route.evidence.clone();
        self.finish(rec, outcome, ExitInfo::default())
    }
}

fn new_recorder<'a>(
    handle: &'a RunHandle,
    req: &RunRequest,
    opts: &ExecOptions,
    started_at: &str,
    mail_envelope: bool,
) -> Recorder<'a> {
    let accepted = handle.state().ok();
    Recorder {
        handle,
        on_event: opts.on_event.clone(),
        seq: 0,
        state: RunState {
            on_settle: None,
            usage: accepted
                .as_ref()
                .map(|s| s.usage.clone())
                .unwrap_or_default(),
            cost: accepted
                .as_ref()
                .map(|s| s.cost.clone())
                .unwrap_or_default(),
            model: req.model.clone(),
            caller: accepted.as_ref().and_then(|s| s.caller.clone()),
            adopted_by: None,
            adoptions: None,
            invoker: opts
                .invoker
                .clone()
                .or_else(|| accepted.as_ref().and_then(|s| s.invoker.clone())),
            custody: accepted.as_ref().and_then(|s| s.custody.clone()),
            context: accepted.as_ref().and_then(|s| s.context.clone()),
            mailbox: None,
            mail_envelope,
            run_id: handle.run_id.clone(),
            state: Lifecycle::Running,
            harness: req.harness.clone(),
            native_session_id: None,
            invocation: accepted.as_ref().and_then(|state| state.invocation.clone()),
            cwd: accepted.as_ref().and_then(|state| state.cwd.clone()),
            tags: accepted
                .map(|state| state.tags)
                .unwrap_or_else(|| req.tags.clone()),
            pid: Some(std::process::id()),
            child_pid: None,
            started_at: started_at.to_string(),
            last_event_at: None,
            finished_at: None,
            status: None,
            cancel_requested: false,
            pid_start: proc_start_time(std::process::id()),
            child_start: None,
            boot_id: crate::store::boot_id(),
        },
        last_state_write: Instant::now(),
        scrub: Scrubber::from_request(req),
        pending_delta: String::new(),
        broken: None,
        advisory_warnings: Vec::new(),
        isolate_advisory_tail: false,
    }
}

/// Settle a run as failed without a Harness object (e.g. `supervise` could not
/// find the harness in the registry, or secrets were missing).
pub(crate) fn settle_failed(
    handle: &RunHandle,
    req: &RunRequest,
    failure: Failure,
    opts: &ExecOptions,
    mail_envelope: bool,
) -> Result<RunResult, RhandError> {
    let started_at = now_rfc3339();
    let mut rec = new_recorder(handle, req, opts, &started_at, mail_envelope);
    rec.write_state()?;
    let harness = HarnessInfo {
        id: req.harness.clone(),
        ..Default::default()
    };
    Settle::new(req, harness, opts, started_at, Instant::now()).unlaunched(&mut rec, failure)
}

/// Settle a run whose supervisor died and whose orphaned child group `App::cancel`
/// just killed, so it stops reporting `unknown`. Appends Error + RunFinished
/// after the events the dead supervisor already wrote.
/// `None` defers recovery; a previously persisted result wins unchanged.
pub(crate) fn settle_orphan(
    handle: &RunHandle,
    req: &RunRequest,
    harness: Option<&dyn Harness>,
) -> Result<Option<RunResult>, RhandError> {
    settle_dead(handle, req, true, harness)
}

/// Settle a run whose supervisor AND child are both gone (state `unknown`,
/// nothing left to kill) as failed, using a recorded cleanup cause or falling back
/// to harness_crash, so it stops reporting unknown.
/// A mailbox run's journal is reconciled first (DESIGN §4.6), with `harness`'s
/// `held_receipts` reading the receipts the dead supervisor persisted.
/// A recorded orphan reap retains cancelled; inconclusive recovery returns `None`.
pub(crate) fn settle_abandoned(
    handle: &RunHandle,
    req: &RunRequest,
    harness: Option<&dyn Harness>,
) -> Result<Option<RunResult>, RhandError> {
    settle_dead(handle, req, false, harness)
}

fn settle_dead(
    handle: &RunHandle,
    req: &RunRequest,
    orphan_reaped: bool,
    adapter: Option<&dyn Harness>,
) -> Result<Option<RunResult>, RhandError> {
    use std::os::fd::AsRawFd;
    let lock_path = handle.dir.join("settlement.lock");
    let lock = crate::store::open_private_append(&lock_path)
        .map_err(|e| RhandError::Other(format!("cannot open {}: {e}", lock_path.display())))?;
    // Hold through mailbox reconciliation, terminal events, result and state publication.
    while unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
        let e = std::io::Error::last_os_error();
        if e.kind() != std::io::ErrorKind::Interrupted {
            return Err(RhandError::Other(format!(
                "cannot lock {}: {e}",
                lock_path.display()
            )));
        }
    }
    if let Some(result) = handle.result()? {
        return Ok(Some(result));
    }
    if orphan_reaped {
        // Retain the completed kill even if liveness or receipt recovery must wait.
        handle.mark_orphan_reaped()?;
    }
    if req.mailbox && adapter.is_none() {
        // Without its decoder, an attempted write can look like it was never written.
        return Ok(None);
    }
    let Some(state) = handle.abandoned_state()? else {
        return Ok(None);
    };
    let oom = crate::scope::oom_failure(handle, state.custody.as_ref());
    let cancelled = oom.is_none() && handle.orphan_reaped()?;
    let cleanup_cause = match std::fs::read(handle.dir.join("killed-by-run-cleanup.json")) {
        Ok(bytes) => Some(serde_json::from_slice::<CleanupCause>(&bytes)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    let oom_evidenced = oom.is_some();
    let (status, f) = if let Some(failure) = oom {
        (Status::Failed, failure)
    } else if let Some(cause) = cleanup_cause {
        let mut failure = Failure::new(
            FailureClass::Cancelled,
            format!(
                "killed by run {} escaped-descendant cleanup: {}",
                cause.killing_run_id, cause.reason
            ),
            "supervisor",
        );
        failure.native_code = Some("killed_by_run_cleanup".into());
        (Status::Failed, failure)
    } else if cancelled {
        (
            Status::Cancelled,
            Failure::new(
                FailureClass::Cancelled,
                "supervisor was gone; rhand reaped the orphaned child process group",
                "supervisor",
            ),
        )
    } else {
        (Status::Failed, Failure::new(
            FailureClass::HarnessCrash,
            "supervisor and child both gone: the run ended without settling (the supervisor was killed or crashed); \
             see the run's stdout.native and supervisor log",
            "supervisor",
        ))
    };
    let seq = handle
        .events(None)
        .ok()
        .and_then(|e| e.last().map(|e| e.seq))
        .unwrap_or(0);
    let elapsed = chrono::DateTime::parse_from_rfc3339(&state.started_at)
        .ok()
        .and_then(|t| {
            (chrono::Utc::now() - t.with_timezone(&chrono::Utc))
                .to_std()
                .ok()
        })
        .unwrap_or_default();
    let started = Instant::now()
        .checked_sub(elapsed)
        .unwrap_or_else(Instant::now);
    let started_at = state.started_at.clone();
    let mut rec = Recorder {
        handle,
        on_event: None,
        seq,
        state: RunState {
            state: Lifecycle::Running,
            cancel_requested: !oom_evidenced && (cancelled || state.cancel_requested),
            ..state
        },
        last_state_write: Instant::now(),
        scrub: Scrubber::from_request(req),
        pending_delta: String::new(),
        broken: None,
        advisory_warnings: Vec::new(),
        isolate_advisory_tail: false,
    };
    let harness = HarnessInfo {
        id: req.harness.clone(),
        ..Default::default()
    };
    // The canceller is not the invoker; the original invoker died with the supervisor.
    let opts = ExecOptions {
        invoker: Some(Invoker::default()),
        ..Default::default()
    };
    let mut settle = Settle::new(req, harness, &opts, started_at, started);
    settle.invoker = None;
    settle.recovering = true;
    // Replay durable observations: state writes may have lagged the last Usage event.
    let mut observed = rhand_core::Usage::default();
    for event in handle.events(None)? {
        if let EventKind::Usage { usage, delta } = event.kind {
            crate::ledger::observe(&mut observed, &usage, delta)?;
        }
    }
    if let Some(adapter) = adapter {
        let path = handle.stdout_path();
        if path.try_exists()? {
            // Adapters may report message counters before their terminal Usage event.
            // Replay only: no process, native session scan or success inference.
            let pending = guarded(|| -> Result<_, RhandError> {
                let mut parser = adapter.parser(req);
                for line in
                    std::io::BufRead::lines(std::io::BufReader::new(std::fs::File::open(&path)?))
                {
                    parser.on_stdout(&line?);
                }
                Ok(parser.pending_usage())
            })
            .map_err(|error| {
                RhandError::Parse(format!(
                    "cannot recover pending adapter usage in {}: {error}",
                    path.display()
                ))
            })??;
            if let Some(pending) = pending {
                crate::ledger::observe(&mut observed, &pending, true)?;
            }
        }
    }
    if observed != rhand_core::Usage::default() {
        rec.state.usage = observed;
    }
    rec.emit(EventKind::Error { failure: f.clone() }, None)?;
    let mut outcome = Outcome::failed(f);
    outcome.status = status;
    // Before the result exists, so admission stays refused throughout (owner not running).
    outcome
        .warnings
        .extend(reconcile_dead(handle, req, adapter, status));
    if req.mailbox {
        settle.host_tags.insert(
            "rhand_mailbox".into(),
            held_transport(&req.harness).to_string(),
        );
    }
    settle
        .finish(
            &mut rec,
            outcome,
            ExitInfo {
                cancelled,
                ..Default::default()
            },
        )
        .map(Some)
}

// ---------------------------------------------------------------------------
// The supervisor.

#[derive(Clone, Copy, PartialEq)]
enum Kill {
    Timeout,
    Cancel,
    /// The run's own scope reported a kernel OOM kill.
    Oom,
    /// The adapter's parser panicked; the child is killed and the run fails.
    AdapterPanic,
    /// The parser asked to stop (`StreamParser::abort`) with a failure.
    Abort,
    /// A watchdog fired: "first_event" or "idle".
    Watchdog(&'static str),
    /// A raw-evidence write failed.
    Capture,
}

#[derive(Clone, Copy)]
enum Stream {
    Out,
    Err,
}

/// What a pump sends: a whole line (<= cap), or a long line in pieces: its
/// first `cap` bytes (`Long`), the rest as it streams (`Spill`), then `LongEnd`.
/// Only `cap` bytes of any one line are ever held in memory.
enum Piece {
    Line(Vec<u8>),
    Long(Vec<u8>),
    Spill(Vec<u8>),
    LongEnd,
}

/// Default cap on one stdout/stderr line held in memory (`RHAND_MAX_LINE_BYTES`).
pub const DEFAULT_MAX_LINE_BYTES: usize = 16 * 1024 * 1024;

fn max_line_bytes() -> usize {
    std::env::var("RHAND_MAX_LINE_BYTES")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(DEFAULT_MAX_LINE_BYTES)
}

async fn pump<R: AsyncRead + Unpin>(
    r: R,
    s: Stream,
    tx: mpsc::Sender<(Stream, Piece)>,
    cap: usize,
) {
    use tokio::io::AsyncBufRead;
    let mut br = BufReader::new(r);
    let mut held: Vec<u8> = Vec::new();
    let mut long = false;
    loop {
        let (chunk, eol) = match std::pin::Pin::new(&mut br).fill_buf().await {
            Ok(b) if !b.is_empty() => match b.iter().position(|c| *c == b'\n') {
                Some(i) => (b[..=i].to_vec(), true),
                None => (b.to_vec(), false),
            },
            _ => break,
        };
        std::pin::Pin::new(&mut br).consume(chunk.len());
        let mut out: Vec<Piece> = Vec::new();
        if long {
            out.push(Piece::Spill(chunk));
        } else if held.len() + chunk.len() <= cap {
            held.extend_from_slice(&chunk);
        } else {
            let room = cap - held.len();
            held.extend_from_slice(&chunk[..room]);
            out.push(Piece::Long(std::mem::take(&mut held)));
            out.push(Piece::Spill(chunk[room..].to_vec()));
            long = true;
        }
        if eol {
            out.push(if std::mem::take(&mut long) {
                Piece::LongEnd
            } else {
                Piece::Line(std::mem::take(&mut held))
            });
        }
        for p in out {
            if tx.send((s, p)).await.is_err() {
                return;
            }
        }
    }
    let last = if long {
        Some(Piece::LongEnd)
    } else {
        (!held.is_empty()).then_some(Piece::Line(held))
    };
    if let Some(p) = last {
        let _ = tx.send((s, p)).await;
    }
}

/// Writes every piece to its native file (full bytes, newline-terminated) and
/// returns a complete line for the parser: `(stream, bytes held, Some(total) if truncated)`.
#[derive(Default)]
struct LineAssembler {
    /// Per stream (0 = out, 1 = err): a long line's head, its total bytes, last byte.
    long: [Option<(Vec<u8>, u64, u8)>; 2],
    /// Native bytes withheld only for credential matches across pump pieces.
    redaction_tail: [Vec<u8>; 2],
    native_delta_prefixes: [BTreeMap<String, String>; 2],
}

/// A completed line handed to the parser: stream, bytes, and the
/// full line length (newline excluded) when the line exceeded the cap and
/// only its head is kept.
type AssembledLine = (Stream, Vec<u8>, Option<u64>);

impl LineAssembler {
    /// Write errors are returned, never swallowed. Bytes on disk are
    /// secret-scrubbed; the parser gets the original bytes.
    fn accept(
        &mut self,
        s: Stream,
        p: Piece,
        files: &mut [&mut std::fs::File; 2],
        scrub: &Scrubber,
    ) -> std::io::Result<Option<AssembledLine>> {
        let i = matches!(s, Stream::Err) as usize;
        Ok(match p {
            Piece::Line(b) => {
                files[i].write_all(&scrub.native_line(&b, &mut self.native_delta_prefixes[i]))?;
                if b.last() != Some(&b'\n') {
                    files[i].write_all(b"\n")?;
                }
                Some((s, b, None))
            }
            Piece::Long(head) => {
                if scrub.has_credentials() {
                    files[i].write_all(b"<redacted>")?;
                } else {
                    files[i].write_all(&scrub.chunk(&mut self.redaction_tail[i], &head, false))?;
                }
                let last = *head.last().unwrap_or(&0);
                self.long[i] = Some((head.clone(), head.len() as u64, last));
                None
            }
            Piece::Spill(b) => {
                if !scrub.has_credentials() {
                    files[i].write_all(&scrub.chunk(&mut self.redaction_tail[i], &b, false))?;
                }
                if let Some((_, n, last)) = self.long[i].as_mut() {
                    *n += b.len() as u64;
                    *last = *b.last().unwrap_or(last);
                }
                None
            }
            Piece::LongEnd => {
                files[i].write_all(&scrub.chunk(&mut self.redaction_tail[i], &[], true))?;
                let Some((head, total, last)) = self.long[i].take() else {
                    return Ok(None);
                };
                if last != b'\n' {
                    files[i].write_all(b"\n")?;
                }
                Some((s, head, Some(total - (last == b'\n') as u64)))
            }
        })
    }
}

fn killpg(pgid: u32, sig: libc::c_int) -> bool {
    unsafe { libc::killpg(pgid as libc::pid_t, sig) == 0 }
}

async fn recv_signal(s: &mut Option<tokio::signal::unix::Signal>) {
    match s {
        Some(s) => {
            s.recv().await;
        }
        None => std::future::pending::<()>().await,
    }
}

fn strip_eol(bytes: &[u8]) -> String {
    let mut end = bytes.len();
    while end > 0 && (bytes[end - 1] == b'\n' || bytes[end - 1] == b'\r') {
        end -= 1;
    }
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

fn open_append(p: &Path) -> Result<std::fs::File, String> {
    crate::store::open_private_append(p).map_err(|e| format!("cannot open {}: {e}", p.display()))
}

fn capture_failure(err: &str) -> Failure {
    Failure::new(
        FailureClass::ProtocolError,
        format!("evidence capture failed: {err}"),
        "supervisor",
    )
}

/// After the child exits, the run's process group dies with it: SIGTERM
/// any leftovers, SIGKILL after DRAIN_GRACE. Returns how many were left.
/// `guard` (the group guard's pid) stays armed throughout and is not counted:
/// it ignores the SIGTERM, and the final group SIGKILL reaches every
/// member at once, the guard included, so no member outlives a supervisor that
/// dies during this grace.
async fn reap_leftover_group(pgid: u32, guard: Option<u32>) -> usize {
    let others = || {
        group_members(pgid)
            .into_iter()
            .filter(|p| Some(*p) != guard)
            .count()
    };
    let n = others();
    if n == 0 {
        return 0;
    }
    killpg(pgid, libc::SIGTERM);
    let deadline = Instant::now() + DRAIN_GRACE;
    while Instant::now() < deadline {
        if others() == 0 {
            return n;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    killpg(pgid, libc::SIGKILL);
    n
}

/// Seconds of silence between "no output for N s (stall)" notices (default 300;
/// `RHAND_STALL_NOTICE_SECS` overrides, mainly for tests).
fn stall_notice_interval() -> Duration {
    let secs = std::env::var("RHAND_STALL_NOTICE_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|s| *s > 0);
    Duration::from_secs(secs.unwrap_or(300))
}

pub async fn execute(
    harness: Arc<dyn Harness>,
    handle: &RunHandle,
    req: &RunRequest,
    opts: ExecOptions,
) -> Result<RunResult, RhandError> {
    let scrub = Scrubber::for_launch(req, harness.as_ref())?;
    let mail_envelope = handle.startup_request()?.mail_envelope;
    execute_scrubbed(harness, handle, req, opts, scrub, mail_envelope).await
}

pub(crate) async fn execute_scrubbed(
    harness: Arc<dyn Harness>,
    handle: &RunHandle,
    req: &RunRequest,
    opts: ExecOptions,
    scrub: Scrubber,
    mail_envelope: bool,
) -> Result<RunResult, RhandError> {
    let started = Instant::now();
    let started_at = now_rfc3339();
    let manifest = harness.manifest();

    // Reuse an entry left by `request_cancel_early` so an early cancel is not lost.
    let cancel = cancel_registry()
        .lock()
        .unwrap()
        .entry(handle.run_id.clone())
        .or_default()
        .clone();
    let _guard = CancelGuard(handle.run_id.clone());
    // Install signal handlers before anything slow so an early Ctrl-C still settles.
    let (mut sigint, mut sigterm) = if opts.handle_signals {
        use tokio::signal::unix::{signal, SignalKind};
        (
            Some(signal(SignalKind::interrupt())?),
            Some(signal(SignalKind::terminate())?),
        )
    } else {
        (None, None)
    };

    if opts.reap_descendants {
        unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1 as libc::c_ulong, 0, 0, 0) };
    }
    let mut rec = new_recorder(handle, req, &opts, &started_at, mail_envelope);
    rec.scrub = scrub;
    rec.write_state()?;
    let harness_info = HarnessInfo {
        id: manifest.id.clone(),
        binary: None,
        version: None,
    };
    let mut settle = Settle::new(req, harness_info, &opts, started_at.clone(), started);
    settle.served_model_support = manifest.capabilities.served_model;
    // Refusals before the hosted checks still carry rhand_host / rhand_isolation.
    settle.host_tags = crate::host::run_tags(harness.as_ref(), req);

    let admission = crate::admission::prepare_request(
        harness.as_ref(),
        req,
        None,
        &handle.run_id,
        &handle.dir,
        rec.scrub.clone(),
    )?;
    settle.route = admission.plan.route.info.clone();
    settle.from_evidence = admission.from_evidence;
    rec.scrub = admission.scrub;
    rec.state.invocation = Some(admission.plan.invocation);
    rec.write_state()?;
    if admission.plan.binary_found == Some(true) {
        settle.harness.binary = resolve_binary(&manifest).ok();
    }
    let crate::admission::Launch {
        binary,
        mut spec,
        cenv,
        host_tags,
    } = match admission.launch {
        Ok(launch) => launch,
        Err(failure) => return settle.unlaunched(&mut rec, failure),
    };
    settle.harness.binary = Some(binary.clone());
    settle.host_tags = host_tags;
    let mut warnings = admission.plan.warnings;
    warnings.retain(|w| w != crate::admission::MCP_CHECK_NOTE);
    let mut session_locks = Vec::new();
    // Claude supplies its fresh identity before spawn; other harnesses report it later.
    let initial_session = req.resume.as_deref().or_else(|| {
        (manifest.id == "claude")
            .then(|| {
                spec.args
                    .iter()
                    .find_map(|arg| arg.strip_prefix("--session-id="))
            })
            .flatten()
    });
    if let Some(session_id) = initial_session {
        match crate::session_lock::SessionLock::acquire(
            harness.as_ref(),
            req,
            &spec,
            &cenv.env,
            session_id,
            req.resume.is_some(),
            &handle.run_id,
        ) {
            Ok(lock) => session_locks.push(lock),
            Err(failure) => return settle.unlaunched(&mut rec, failure),
        }
    }
    let held = match guarded(|| req.mailbox || harness.run_transport() == RunTransport::Duplex) {
        Ok(held) => held,
        Err(msg) => return settle.unlaunched(&mut rec, adapter_panic(&manifest.id, &msg)),
    };
    let ctx = LaunchContext {
        binary: binary.clone(),
        run_dir: handle.dir.clone(),
    };
    // Held: the session factory runs only now, after `child_env` and `host::check_run`, so an
    // adapter's billing reader never opens a path a hosted check rejects (MB-H2). Plain runs
    // build the parser here as before.
    let mut drive = if held {
        let session = match guarded(|| harness.held_session(req, &ctx)) {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => {
                let class = if matches!(e, RhandError::Unsupported(_)) {
                    FailureClass::Unsupported
                } else {
                    FailureClass::InvalidRequest
                };
                let msg = e.to_string();
                let mut f = Failure::new(class, msg.clone(), "adapter");
                // The held-codex git check names its code in the message (L4 note §4.2).
                if msg.contains("git_repo_required") {
                    f.native_code = Some("git_repo_required".into());
                }
                return settle.unlaunched(&mut rec, f);
            }
            Err(msg) => {
                return settle.unlaunched(&mut rec, adapter_panic(&manifest.id, &msg));
            }
        };
        let mb = if req.mailbox {
            let mb = match crate::mailbox::Mailbox::open(handle) {
                Ok(mb) => mb,
                Err(e) => {
                    let f = Failure::new(
                        FailureClass::InvalidRequest,
                        format!("held run without a usable mailbox journal: {e}"),
                        "supervisor",
                    );
                    return settle.unlaunched(&mut rec, f);
                }
            };
            settle.host_tags.insert(
                "rhand_mailbox".into(),
                held_transport(&manifest.id).to_string(),
            );
            Some(mb)
        } else {
            None
        };
        Drive::Held(Box::new(HeldRt::new(
            session,
            harness.clone(),
            mb,
            rec.state.mail_envelope,
        )))
    } else {
        match guarded(|| harness.parser(req)) {
            Ok(p) => Drive::Plain(p),
            Err(msg) => {
                return settle.unlaunched(&mut rec, adapter_panic(&manifest.id, &msg));
            }
        }
    };
    // Probe only after billing validation, with the child's effective env.
    let version_reaped = Arc::new(AtomicBool::new(false));
    let version_task = tokio::spawn(probe_version(
        binary.clone(),
        manifest.version_args.clone(),
        cenv.env.clone(),
        rec.scrub.clone(),
        version_reaped.clone(),
    ));
    // Keep anonymous inputs alive through child exit and the final pipe drain.
    let _confidential_launch_inputs = match rec.scrub.protect_launch_files(&mut spec) {
        Ok(inputs) => inputs,
        Err(error) => {
            return settle.unlaunched(
                &mut rec,
                Failure::new(
                    FailureClass::Unknown,
                    format!("cannot prepare confidential native input: {error}"),
                    "supervisor",
                ),
            )
        }
    };
    for (path, content) in &spec.files {
        let res = path
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|_| write_private_file(path, content.as_bytes()));
        if let Err(e) = res {
            let f = Failure::new(
                FailureClass::Unknown,
                format!("cannot write launch file {}: {e}", path.display()),
                "supervisor",
            );
            return settle.unlaunched(&mut rec, f);
        }
    }
    let cwd = spec.cwd.clone().or_else(|| req.cwd.clone());
    if let Some(d) = &cwd {
        if !d.is_dir() {
            let f = Failure::new(
                FailureClass::InvalidRequest,
                format!("cwd '{}' is not a directory", d.display()),
                "supervisor",
            );
            return settle.unlaunched(&mut rec, f);
        }
    }

    // Raw evidence files exist before the child does.
    let (mut stdout_file, mut stderr_file) = match open_append(&handle.stdout_path())
        .and_then(|o| Ok((o, open_append(&handle.stderr_path())?)))
    {
        Ok(f) => f,
        Err(e) => return settle.unlaunched(&mut rec, capture_failure(&e)),
    };

    // 4. Spawn: own process group, die with the supervisor thread (PDEATHSIG).
    let mut cmd = tokio::process::Command::new(&spec.program);
    cmd.args(&spec.args)
        .env_clear()
        .envs(&cenv.env)
        .stdin(if spec.stdin.is_some() || held {
            std::process::Stdio::piped()
        } else {
            std::process::Stdio::null()
        })
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);
    if let Some(d) = &cwd {
        cmd.current_dir(d);
    }
    let parent_pid = std::process::id() as libc::pid_t;
    let session_lock_fds: Vec<_> = session_locks
        .iter()
        .map(crate::session_lock::SessionLock::fd)
        .collect();
    unsafe {
        cmd.pre_exec(move || {
            // Claim the native pid before exec, but keep CLOEXEC so unrelated descendants
            // cannot retain this run's lock after its writer and captures are finished.
            for fd in &session_lock_fds {
                crate::session_lock::SessionLock::claim_child(*fd)?;
            }
            if libc::prctl(
                libc::PR_SET_PDEATHSIG,
                libc::SIGTERM as libc::c_ulong,
                0,
                0,
                0,
            ) != 0
            {
                return Err(std::io::Error::last_os_error());
            }
            if libc::getppid() != parent_pid {
                return Err(std::io::Error::from_raw_os_error(libc::EPIPE));
            }
            Ok(())
        });
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let class = match e.kind() {
                std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied => {
                    FailureClass::HarnessMissing
                }
                _ => FailureClass::HarnessCrash,
            };
            let f = Failure::new(
                class,
                format!("cannot execute {}: {e}", spec.program.display()),
                "supervisor",
            );
            settle.harness.version = version_task.await.ok().flatten();
            return settle.unlaunched(&mut rec, f);
        }
    };
    let pid = child.id().unwrap_or(0);
    for lock in &mut session_locks {
        if let Err(error) = lock.child_started(pid) {
            killpg(pid, libc::SIGKILL);
            let _ = child.wait().await;
            settle.harness.version = version_task.await.ok().flatten();
            let failure = lock.failure(format!("cannot record native session owner: {error}; native process group killed before continuing"));
            return settle.unlaunched(&mut rec, failure);
        }
    }
    // the group dies even if this supervisor is SIGKILLed (see guard.rs).
    let group_guard = match GroupGuard::spawn(pid, KILL_GRACE) {
        Ok(g) => Some(g),
        Err(e) => {
            warnings.push(format!(
                "process-group guard unavailable ({e}): if this supervisor is killed, members of \
                 the run's process group other than the harness itself can outlive it"
            ));
            None
        }
    };
    rec.state.child_pid = Some(pid);
    rec.state.child_start = proc_start_time(pid);
    rec.write_state()?;
    rec.emit(
        EventKind::RunStarted {
            harness: manifest.id.clone(),
            pid: Some(pid),
        },
        None,
    )?;

    rec.emit_admission_ceiling();

    // 5. stdin, then close. A held run keeps it: the writer task owns it, with no shutdown
    //    after the prompt (the prompt is the session's first frame).
    let (wrep_tx, mut wrep_rx) = mpsc::unbounded_channel::<WriterReport>();
    let mut wrep_open = held;
    let mut pending_events: Vec<EventKind> = Vec::new();
    if let Some(h) = drive.held() {
        pending_events = h.start(child.stdin.take(), handle, rec.scrub.clone(), wrep_tx);
    } else {
        drop(wrep_tx);
    }
    for k in pending_events.drain(..) {
        rec.emit(k, None)?;
    }
    if let (Some(payload), Some(mut si)) = (spec.stdin.clone(), child.stdin.take()) {
        tokio::spawn(async move {
            let _ = si.write_all(payload.as_bytes()).await;
            let _ = si.shutdown().await;
        });
    }

    // 6. Concurrent capture through one channel (serializes parser access).
    let (tx, mut rx) = mpsc::channel::<(Stream, Piece)>(256);
    let line_cap = max_line_bytes();
    if let Some(o) = child.stdout.take() {
        tokio::spawn(pump(o, Stream::Out, tx.clone(), line_cap));
    }
    if let Some(e) = child.stderr.take() {
        tokio::spawn(pump(e, Stream::Err, tx.clone(), line_cap));
    }
    let mut assembler = LineAssembler::default();
    drop(tx);
    let mut capture_failed: Option<String> = None;
    let mut line_no: u64 = 0;
    let mut panicked: Option<String> = None;
    let mut aborted: Option<Failure> = None;
    // Whether terminal success evidence was already in when the supervisor started killing.
    let mut turn_done_at_kill: Option<bool> = None;
    let mut stderr_tail = String::new();
    // Plain runs only: the sticky turn_completed evidence. A held run has no local copy: its
    // terminal evidence is always read from `HeldRt::proof`, the one source of truth that
    // stdout, mail polls and writer reports all update (MB-H3, MBS-M1).
    let mut plain_done: Option<String> = None;

    let far = || tokio::time::Instant::now() + Duration::from_secs(86_400 * 365);
    let timeout_secs = req.timeout_secs.filter(|s| *s > 0);
    let timeout_at = timeout_secs.map(|s| tokio::time::Instant::now() + Duration::from_secs(s));
    let spawned_at = tokio::time::Instant::now();
    let first_event_at = req
        .first_event_timeout_secs
        .map(|s| spawned_at + Duration::from_secs(s));
    let mut saw_stdout = false;
    let idle = req.idle_timeout_secs.map(Duration::from_secs);
    let stall_every = stall_notice_interval();
    let mut last_output = spawned_at;
    let mut stall_notices = 0u64;
    let mut kill: Option<Kill> = None;
    let mut oom_failure = None;
    let mut sigkill_at: Option<tokio::time::Instant> = None;
    let mut drain_at: Option<tokio::time::Instant> = None;
    let mut drain_phase = 0u8;
    let mut exit_status: Option<std::process::ExitStatus> = None;
    let mut streams_open = true;
    let mut mail_tick = tokio::time::interval(MAIL_POLL);
    mail_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut reap_tick = tokio::time::interval(Duration::from_millis(100));
    reap_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut lock_tick = tokio::time::interval(Duration::from_secs(60));
    lock_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    let writer_stop = drive.held().map(|h| h.stop.clone());
    let start_kill =
        |why: Kill, kill: &mut Option<Kill>, sigkill_at: &mut Option<tokio::time::Instant>| {
            if kill.is_none() {
                *kill = Some(why);
                // Stop queued frames before SIGTERM can unblock an in-flight write.
                if let Some(stop) = &writer_stop {
                    stop.store(true, std::sync::atomic::Ordering::SeqCst);
                }
                killpg(pid, libc::SIGTERM);
                *sigkill_at = Some(tokio::time::Instant::now() + KILL_GRACE);
            }
        };

    while streams_open || exit_status.is_none() {
        let running = exit_status.is_none();
        let mail_live = running
            && kill.is_none()
            && matches!(&drive, Drive::Held(h) if !h.closed && !h.stopped);
        tokio::select! {
            _ = lock_tick.tick(), if !session_locks.is_empty() => {
                for lock in &session_locks {
                    if let Err(error) = lock.refresh() {
                        let warning = lock.refresh_warning(error);
                        if !warnings.contains(&warning) {
                            warnings.push(warning);
                        }
                    }
                }
            },
            // The probe and its guard have their own Tokio waits. Once they finish,
            // only the harness and its guard still own direct-child exit statuses.
            _ = reap_tick.tick(), if opts.reap_descendants => {
                if version_task.is_finished() && version_reaped.load(Ordering::Acquire) {
                    reap_adopted_children(pid, group_guard.as_ref().and_then(GroupGuard::pid))?;
                }
            },
            m = rx.recv(), if streams_open => match m {
                None => streams_open = false,
                Some((s, piece)) => {
                last_output = tokio::time::Instant::now();
                stall_notices = 0;
                saw_stdout |= matches!(s, Stream::Out);
                if capture_failed.is_some() {
                    continue; // drain without parsing: nothing unsaved is delivered
                }
                let accepted = match assembler.accept(s, piece, &mut [&mut stdout_file, &mut stderr_file], &rec.scrub) {
                    Ok(a) => a,
                    Err(e) => {
                        let file = if matches!(s, Stream::Out) { "stdout.native" } else { "stderr.log" };
                        capture_failed = Some(format!("cannot write {file}: {e}"));
                        if running { start_kill(Kill::Capture, &mut kill, &mut sigkill_at); }
                        None
                    }
                };
                let Some((s, bytes, truncated)) = accepted else {
                    continue;
                };
                if let Some(total) = truncated {
                    let which = if matches!(s, Stream::Out) { format!("stdout line {}", line_no + 1) } else { "a stderr line".into() };
                    rec.emit(EventKind::Notice {
                        text: format!("{which} was {total} bytes; the parser saw only the first {line_cap} (RHAND_MAX_LINE_BYTES); full bytes are in the native log"),
                    }, None)?;
                }
                match (s, bytes) {
                (Stream::Out, bytes) => {
                    line_no += 1;
                    let kinds = if panicked.is_some() { Ok(Vec::new()) } else { drive.on_stdout(&strip_eol(&bytes), line_no, &rec.scrub) };
                    match kinds {
                        Ok(kinds) => {
                            for (k, source) in kinds {
                                if let EventKind::SessionStarted { native_session_id: Some(id), .. } = &k {
                                    if !session_locks.iter().any(|lock| lock.matches(&manifest.id, id)) {
                                        match crate::session_lock::SessionLock::acquire(harness.as_ref(), req, &spec, &cenv.env, id, false, &handle.run_id) {
                                            Ok(mut lock) => match lock.child_started(pid) {
                                                Ok(()) => session_locks.push(lock),
                                                Err(error) => {
                                                    let failure = lock.failure(error);
                                                    session_locks.push(lock);
                                                    aborted = Some(failure);
                                                    if running { start_kill(Kill::Abort, &mut kill, &mut sigkill_at); }
                                                }
                                            },
                                            Err(failure) => {
                                                aborted = Some(failure);
                                                if running { start_kill(Kill::Abort, &mut kill, &mut sigkill_at); }
                                            }
                                        }
                                    }
                                }
                                if !held && matches!(k, EventKind::TurnCompleted {}) {
                                    plain_done = Some(format!("turn_completed@stdout.native:{line_no}"));
                                }
                                rec.emit(k, Some(source))?;
                            }
                            if aborted.is_none() {
                                match drive.abort() {
                                    Ok(Some(f)) => {
                                        aborted = Some(f);
                                        if running { start_kill(Kill::Abort, &mut kill, &mut sigkill_at); }
                                    }
                                    Ok(None) => {}
                                    Err(msg) => {
                                        panicked = Some(msg);
                                        if running { start_kill(Kill::AdapterPanic, &mut kill, &mut sigkill_at); }
                                    }
                                }
                            }
                        }
                        Err(msg) => {
                            panicked = Some(msg);
                            if running { start_kill(Kill::AdapterPanic, &mut kill, &mut sigkill_at); }
                        }
                    }
                }
                (Stream::Err, bytes) => {
                    let line = strip_eol(&bytes);
                    stderr_tail.push_str(&line);
                    stderr_tail.push('\n');
                    if stderr_tail.len() > STDERR_TAIL_BYTES {
                        let mut cut = stderr_tail.len() - STDERR_TAIL_BYTES;
                        while !stderr_tail.is_char_boundary(cut) {
                            cut += 1;
                        }
                        stderr_tail.drain(..cut);
                    }
                    let kinds = if panicked.is_some() { Ok(Vec::new()) } else { drive.on_stderr(&line) };
                    match kinds {
                        Ok(kinds) => for k in kinds {
                            if !held && matches!(k, EventKind::TurnCompleted {}) {
                                plain_done = Some("turn_completed@stderr".into());
                            }
                            rec.emit_from_stderr(k)?;
                        },
                        Err(msg) => {
                            panicked = Some(msg);
                            if running { start_kill(Kill::AdapterPanic, &mut kill, &mut sigkill_at); }
                        }
                    }
                }
                }
                }
            },
            st = child.wait(), if running => {
                exit_status = Some(st?);
                if kill.is_some() {
                    killpg(pid, libc::SIGKILL); // sweep descendants that ignored SIGTERM
                }
                if streams_open {
                    drain_at = Some(tokio::time::Instant::now() + DRAIN_GRACE);
                }
            },
            _ = sleep_until(timeout_at.unwrap_or_else(far)), if running && timeout_at.is_some() && kill.is_none() => {
                start_kill(Kill::Timeout, &mut kill, &mut sigkill_at);
            },
            _ = sleep_until(first_event_at.unwrap_or_else(far)), if running && first_event_at.is_some() && !saw_stdout && kill.is_none() => {
                start_kill(Kill::Watchdog("first_event"), &mut kill, &mut sigkill_at);
            },
            _ = sleep_until(last_output + idle.unwrap_or(Duration::ZERO)), if running && idle.is_some() && kill.is_none() => {
                start_kill(Kill::Watchdog("idle"), &mut kill, &mut sigkill_at);
            },
            _ = sleep_until(last_output + stall_every * (stall_notices as u32 + 1)), if running && kill.is_none() => {
                stall_notices += 1;
                let secs = (stall_every * stall_notices as u32).as_secs();
                rec.emit(EventKind::Notice { text: format!("no output for {secs} s (stall)") }, None)?;
            },
            _ = sleep_until(sigkill_at.unwrap_or_else(far)), if running && sigkill_at.is_some() => {
                killpg(pid, libc::SIGKILL);
                sigkill_at = None;
            },
            _ = sleep_until(drain_at.unwrap_or_else(far)), if streams_open && drain_at.is_some() => {
                if drain_phase == 0 {
                    // Descendants still hold the pipes after the harness exited: they die with the run.
                    let signalled = killpg(pid, libc::SIGKILL);
                    drain_phase = 1;
                    drain_at = Some(tokio::time::Instant::now() + Duration::from_secs(1));
                    if signalled {
                        warnings.push(format!("pipe drain: sent SIGKILL to harness process group {pid}"));
                    }
                } else {
                    warnings.push("output pipes held open by a descendant outside the process group; stopped reading".into());
                    streams_open = false;
                }
            },
            _ = mail_tick.tick(), if mail_live => {
                if let Some(h) = drive.held() {
                    for k in h.pump(false) {
                        rec.emit(k, None)?;
                    }
                }
            },
            r = wrep_rx.recv(), if wrep_open => match (r, drive.held()) {
                (Some(r), Some(h)) => {
                    for k in h.on_report(r) {
                        rec.emit(k, None)?;
                    }
                }
                _ => wrep_open = false,
            },
            _ = cancel.notified(), if running && kill.is_none() => start_kill(Kill::Cancel, &mut kill, &mut sigkill_at),
            _ = recv_signal(&mut sigint), if running && kill.is_none() => start_kill(Kill::Cancel, &mut kill, &mut sigkill_at),
            _ = recv_signal(&mut sigterm), if running && kill.is_none() => start_kill(Kill::Cancel, &mut kill, &mut sigkill_at),
        }
        if let Some(h) = drive.held() {
            if let Some(msg) = h.panicked.take() {
                panicked.get_or_insert(msg);
                if exit_status.is_none() {
                    start_kill(Kill::AdapterPanic, &mut kill, &mut sigkill_at);
                }
            }
            if let Some(e) = h.fault.take() {
                capture_failed.get_or_insert(e);
                if exit_status.is_none() {
                    start_kill(Kill::Capture, &mut kill, &mut sigkill_at);
                }
            }
            // Cancel, timeout, kill, watchdog, or the child gone: stop the writer before any
            // reservation is classified (MB2-H1). It is joined once the group is dead.
            if kill.is_some() || exit_status.is_some() {
                h.stop_writer();
            }
        }
        if capture_failed.is_none() {
            if let Some(e) = rec.broken.clone() {
                capture_failed = Some(e);
                if exit_status.is_none() {
                    start_kill(Kill::Capture, &mut kill, &mut sigkill_at);
                }
            }
        }
        if kill.is_some() && turn_done_at_kill.is_none() {
            turn_done_at_kill = Some(drive.terminal_proof(&plain_done).is_some());
        }
        if kill == Some(Kill::Cancel) {
            if let Some(failure) = crate::scope::oom_failure(handle, rec.state.custody.as_ref()) {
                oom_failure = Some(failure);
                kill = Some(Kill::Oom);
                rec.state.cancel_requested = false;
                rec.write_state()?;
            }
        }
        if kill == Some(Kill::Cancel) && !rec.state.cancel_requested {
            rec.state.cancel_requested = true;
            rec.write_state()?;
        }
    }
    if let Err(e) = stdout_file.flush().and_then(|_| stderr_file.flush()) {
        capture_failed.get_or_insert(format!("cannot flush raw logs: {e}"));
    }
    // the run owns its process group; nothing in it outlives the run. The
    // guard stays armed until the other members are gone, then is
    // retired before the descendant sweep so it is never counted.
    let leftovers = reap_leftover_group(pid, group_guard.as_ref().and_then(GroupGuard::pid)).await;
    if let Some(g) = group_guard {
        g.disarm().await;
    }
    if leftovers > 0 {
        warnings.push(format!(
            "reaped {leftovers} leftover processes from the run's process group"
        ));
    }
    // Held: join the writer (the group is dead, so a blocked write has returned EPIPE), then
    // record every write report, so each frame is "never started", "completed" or "error
    // after N bytes" before anything is classified.
    if let Some(h) = drive.held() {
        if let Some(w) = h.join_writer().await {
            warnings.push(w);
        }
        while let Ok(r) = wrep_rx.try_recv() {
            for k in h.on_report(r) {
                rec.emit(k, None)?;
            }
        }
        warnings.append(&mut h.warnings);
        if let Some(e) = h.fault.take() {
            capture_failed.get_or_insert(e);
        }
    }

    for lock in &mut session_locks {
        if let Err(error) = lock.cleanup_finished() {
            warnings.push(format!("cannot clear completed native session ownership: {}; retained process evidence will be rechecked on the next resume", lock.failure(error).message));
        }
    }

    // 7. Outcome.
    use std::os::unix::process::ExitStatusExt;
    let st = exit_status.expect("loop exits only after child exit");
    if oom_failure.is_none() {
        oom_failure = crate::scope::oom_failure(handle, rec.state.custody.as_ref());
    }
    if oom_failure.is_some() {
        kill = Some(Kill::Oom);
        rec.state.cancel_requested = false;
    }
    let exit = ExitInfo {
        code: st.code(),
        signal: st.signal(),
        timed_out: matches!(kill, Some(Kill::Timeout | Kill::Watchdog(_))),
        cancelled: kill == Some(Kill::Cancel),
        stderr_tail,
    };
    let finished = match panicked.take() {
        Some(msg) => Err(msg),
        None => drive.finish(&exit),
    };
    let mut outcome = match finished {
        Ok(o) => o,
        Err(msg) => {
            let f = adapter_panic(&manifest.id, &msg);
            rec.emit(EventKind::Error { failure: f.clone() }, None)?;
            Outcome::failed(f)
        }
    };
    outcome.warnings.extend(warnings);
    // The proof current now, after every stdout line, poll claim and writer report (held), or
    // the sticky turn_completed evidence (plain).
    let proof_now = drive.terminal_proof(&plain_done);
    // Held: an answer belongs to the turn that proved idle (DESIGN §2.3 item 3). With no proof
    // current at exit, withhold it unless the context stop explicitly kept current-turn partial text.
    if held
        && proof_now.is_none()
        && !outcome.failure.as_ref().is_some_and(|f| {
            f.class == FailureClass::ContextOverflow
                && f.native_code.as_deref() == Some("context_budget_exceeded")
        })
        && (outcome.final_text.is_some() || outcome.structured_output.is_some())
    {
        outcome.final_text = None;
        outcome.structured_output = None;
        outcome.warnings.push(
            "held run: final_text withheld: no idle proof was current when the harness exited \
             (a turn advanced after the last proof), so the kept answer belonged to an earlier turn"
                .into(),
        );
    }
    if outcome.status == Status::Succeeded {
        // Held: only the current proof backs success. The session's own terminal_evidence can
        // name an earlier turn's boundary after later work advanced, so it is no fallback.
        settle.evidence = if held {
            proof_now
        } else {
            proof_now.or_else(|| drive.terminal_evidence())
        };
        if settle.evidence.is_none() && kill.is_none() {
            let msg = if held {
                "held adapter reported success but no idle proof was current when the harness exited \
                 (later work advanced after the last proof)"
            } else {
                "adapter reported success without terminal evidence (no turn_completed event and no parser terminal_evidence)"
            };
            let f = Failure::new(FailureClass::ProtocolError, msg, "supervisor");
            rec.emit(EventKind::Error { failure: f.clone() }, None)?;
            outcome.status = Status::Failed;
            outcome.failure = Some(f);
        }
    }
    let turn_before_kill = turn_done_at_kill == Some(true);
    match kill {
        Some(why @ (Kill::Timeout | Kill::Cancel | Kill::Watchdog(_)))
            if outcome.status == Status::Succeeded && turn_before_kill =>
        {
            // The work was done before we were asked to stop: settle on the evidence.
            let what = match why {
                Kill::Timeout => "timeout fired",
                Kill::Watchdog(_) => "watchdog fired",
                _ => "cancel requested",
            };
            outcome.warnings.push(format!(
                "{what} after the turn completed; the harness process group was killed after its success evidence"
            ));
        }
        Some(why @ (Kill::Timeout | Kill::Cancel | Kill::Watchdog(_))) => {
            if outcome.status == Status::Succeeded {
                outcome.warnings.push(
                    "harness reported terminal success before the supervisor killed it".into(),
                );
            }
            let (status, failure) = if let Kill::Watchdog(which) = why {
                let msg = if which == "first_event" {
                    format!(
                        "no output event within first_event_timeout_secs={}s of launch; harness process group killed",
                        req.first_event_timeout_secs.unwrap_or(0)
                    )
                } else {
                    format!(
                        "no output for idle_timeout_secs={}s; harness process group killed",
                        req.idle_timeout_secs.unwrap_or(0)
                    )
                };
                let mut f = Failure::new(FailureClass::Timeout, msg, "supervisor");
                f.retryable = true;
                f.native_code = Some(which.to_string());
                (Status::Failed, f)
            } else if why == Kill::Timeout {
                let mut f = Failure::new(
                    FailureClass::Timeout,
                    format!(
                        "timed out after {}s; harness process group killed",
                        timeout_secs.unwrap_or(0)
                    ),
                    "supervisor",
                );
                f.retryable = true;
                (Status::TimedOut, f)
            } else {
                (
                    Status::Cancelled,
                    Failure::new(
                        FailureClass::Cancelled,
                        "cancelled; harness process group killed",
                        "supervisor",
                    ),
                )
            };
            rec.emit(
                EventKind::Error {
                    failure: failure.clone(),
                },
                None,
            )?;
            outcome.status = status;
            outcome.failure = Some(failure);
        }
        // AdapterPanic: the outcome is already the panic failure. Abort: below.
        _ => {}
    }
    if let Some(failure) = oom_failure {
        rec.emit(
            EventKind::Error {
                failure: failure.clone(),
            },
            None,
        )?;
        outcome.status = Status::Failed;
        outcome.failure = Some(failure);
    }
    if let Some(f) = aborted.take() {
        // The parser vetoed the run (even if the child had already exited).
        rec.emit(EventKind::Error { failure: f.clone() }, None)?;
        outcome.status = Status::Failed;
        outcome.failure = Some(f);
    }
    if let Some(e) = capture_failed.take() {
        // Evidence that could not be saved cannot back any status but failed.
        let f = capture_failure(&e);
        rec.emit(EventKind::Error { failure: f.clone() }, None)?;
        outcome.status = Status::Failed;
        outcome.failure = Some(f);
    }
    if let (Some(schema), Status::Succeeded) = (&req.output_schema, outcome.status) {
        if let Some(f) = check_output_schema(schema, &outcome) {
            rec.emit(EventKind::Error { failure: f.clone() }, None)?;
            outcome.status = Status::Failed;
            outcome.failure = Some(f);
        }
    }
    // Held: the ordered reconcile (repair, receipts, states, close), before the result exists.
    if let Some(held) = drive.held() {
        let agy = held.transport == "agy-acp";
        if let Some(mb) = held.mb.as_mut() {
            let mut failure_message = None;
            if agy && outcome.status == Status::Succeeded && !held.closed {
                failure_message = Some("agy exited before the live mailbox could close");
            }
            let reconcile_status = if failure_message.is_some() {
                Status::Failed
            } else {
                outcome.status
            };
            let (warnings, reconciled) =
                reconcile_mailbox(mb, Some(harness.as_ref()), reconcile_status);
            outcome.warnings.extend(warnings);
            if agy && outcome.status == Status::Succeeded && !reconciled {
                failure_message.get_or_insert(
                    "agy mailbox success requires every unwithdrawn agent delivery to be consumed",
                );
            }
            if let Some(message) = failure_message {
                let failure = Failure::new(FailureClass::ProtocolError, message, "supervisor");
                rec.emit(
                    EventKind::Error {
                        failure: failure.clone(),
                    },
                    None,
                )?;
                outcome.status = Status::Failed;
                outcome.failure = Some(failure);
            }
        }
    }
    let keys: Vec<String> = cenv
        .env
        .iter()
        .filter(|(k, v)| k.as_str() != "RHAND_API_BASE_URL" || rhand_api::is_custom_endpoint(v))
        .map(|(k, _)| k.clone())
        .collect();
    settle.from_evidence = outcome.billing_evidence.as_deref().and_then(|e| {
        guarded(|| harness.billing_from_evidence(e, &keys))
            .ok()
            .flatten()
    });
    if let Some(sid) = outcome.native_session_id.clone() {
        let exec_receipt =
            if req.harness == "codex" && !req.mailbox && outcome.status == Status::Succeeded {
                crate::session_lock::native_home(harness.as_ref(), req, &spec, &cenv.env)
                    .ok()
                    .map(|home| CodexExecReceipt {
                        home,
                        started_at: settle.started_at.clone(),
                        finished_at: now_rfc3339(),
                        usage: outcome.usage.clone(),
                    })
            } else {
                None
            };
        match find_session_path(&harness, sid, req.cwd.clone(), exec_receipt).await {
            Ok(Some(native)) => {
                settle.native_session_path = Some(native.path);
                if native.selected.is_some() {
                    outcome.selected_model = native.selected;
                }
                settle.selected_issue = native.selected_issue;
                if let Some(observation) = native.context {
                    rec.emit(EventKind::ContextObserved { observation }, None)?;
                }
            }
            Ok(None) => {}
            // a failed lookup is visible, never a silently absent path.
            Err(w) => outcome.warnings.push(w),
        }
    }
    settle.harness.version = version_task.await.ok().flatten();
    if opts.reap_descendants && !version_reaped.load(Ordering::Acquire) {
        outcome.warnings.push(
            "version probe was not reaped; adopted-child reaping stayed disabled to preserve exit-status ownership".into(),
        );
    }
    if opts.reap_descendants || kill.is_none() || kill == Some(Kill::Watchdog("idle")) {
        account_live_legs(
            handle,
            opts.reap_descendants,
            kill,
            pid,
            outcome.native_session_id.as_deref(),
            &mut outcome.warnings,
        );
    }
    settle.finish(&mut rec, outcome, exit)
}

/// Reap exited adoptees without consuming either of the remaining Tokio child statuses.
/// Enumerate every thread's children: Linux attaches adoptees to a particular thread.
fn reap_adopted_children(child: u32, guard: Option<u32>) -> std::io::Result<()> {
    for task in std::fs::read_dir("/proc/self/task")? {
        let children = match std::fs::read_to_string(task?.path().join("children")) {
            Ok(children) => children,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        for pid in children.split_whitespace() {
            let pid: u32 = pid.parse().map_err(std::io::Error::other)?;
            if pid == child || Some(pid) == guard {
                continue;
            }
            // A specific PID avoids wait(-1) stealing the harness/guard exit status;
            // WNOHANG leaves living adopted descendants alone.
            if unsafe { libc::waitpid(pid as libc::pid_t, std::ptr::null_mut(), libc::WNOHANG) } < 0
            {
                let error = std::io::Error::last_os_error();
                if !matches!(error.raw_os_error(), Some(libc::ECHILD) | Some(libc::EINTR)) {
                    return Err(error);
                }
            }
        }
    }
    Ok(())
}

#[derive(serde::Serialize, serde::Deserialize)]
struct CleanupCause {
    killing_run_id: String,
    reason: String,
}

#[derive(Clone, Copy)]
struct Adoption {
    stat: ProcStat,
    sid: u32,
}

fn stat_parent(stat: &str) -> Option<&str> {
    stat.rsplit_once(')')?.1.split_whitespace().nth(1)
}

fn decode_adoption(stat: &str) -> Option<Adoption> {
    #[cfg(test)]
    settlement_reporting_tests::IDENTITY_DECODES.with(|count| count.set(count.get() + 1));
    let fields: Vec<_> = stat.rsplit_once(')')?.1.split_whitespace().collect();
    Some(Adoption {
        stat: ProcStat::from_fields(&fields)?,
        sid: fields.get(3)?.parse().ok()?,
    })
}

const SETTLEMENT_DETAIL_LIMIT: usize = 16;
const REPORT_SCAN_LIMIT: usize = 4096;

type AdoptedChild = (u32, Option<Adoption>);

struct SelectedChild {
    pid: u32,
    stat: String,
    signalled: Option<bool>,
}

#[derive(Default)]
struct ChildSelection {
    children: Vec<SelectedChild>,
    unreadable: bool,
    truncated: bool,
}

impl ChildSelection {
    fn decode(self, harness_pgid: u32) -> (ChildCensus, SweepReport) {
        let mut unreadable = self.unreadable;
        let mut sweep = SweepReport::default();
        let children = self
            .children
            .into_iter()
            .map(|child| {
                let identity = decode_adoption(&child.stat);
                unreadable |= identity.is_none();
                if let Some(signalled) = child.signalled {
                    sweep.record(identity, signalled, harness_pgid);
                }
                (child.pid, identity)
            })
            .collect();
        (
            ChildCensus {
                children,
                unreadable,
                truncated: self.truncated,
            },
            sweep,
        )
    }
}

struct ChildCensus {
    children: Vec<AdoptedChild>,
    unreadable: bool,
    truncated: bool,
}

impl ChildCensus {
    fn is_complete(&self) -> bool {
        !self.truncated && !self.unreadable
    }
}

/// Select by PPID alone and retain the raw observations for reporting after cleanup.
fn direct_children(proc_root: &Path, reporting_only: bool) -> std::io::Result<ChildSelection> {
    let mut entries = std::fs::read_dir(proc_root)?;
    if reporting_only {
        let mut selection = select_direct_children(entries.by_ref().take(REPORT_SCAN_LIMIT))?;
        selection.truncated = entries.next().is_some();
        return Ok(selection);
    }
    select_direct_children(entries)
}

fn select_direct_children(
    entries: impl Iterator<Item = std::io::Result<std::fs::DirEntry>>,
) -> std::io::Result<ChildSelection> {
    let me = std::process::id().to_string();
    let mut selection = ChildSelection::default();
    for entry in entries {
        let entry = entry?;
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            selection.unreadable = true;
            continue;
        };
        match stat_parent(&stat) {
            Some(parent) if parent == me => selection.children.push(SelectedChild {
                pid,
                stat,
                signalled: None,
            }),
            Some(_) => {}
            None => selection.unreadable = true,
        }
    }
    Ok(selection)
}

fn current_adoptee(pid: u32, parent: &str) -> Option<Adoption> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    if stat_parent(&stat) != Some(parent) {
        return None;
    }
    decode_adoption(&stat)
}

#[derive(Default)]
struct SettlementDetails {
    observations: Vec<String>,
    errors: Vec<String>,
    error_count: usize,
    omitted_survivors: usize,
    omitted_links: usize,
}

impl SettlementDetails {
    fn run_detail(&mut self, label: &str, id: &str, state: &RunState) {
        if self.observations.len() == SETTLEMENT_DETAIL_LIMIT {
            self.omitted_links += 1;
            return;
        }
        let mut warning = format!("{label}: {id}; they continue");
        if state.custody.as_ref().is_some_and(|custody| custody.ready) {
            warning.push_str(&format!(" (rhand cancel {id} to stop)"));
        }
        self.observations.push(warning);
    }

    fn inspection_error(&mut self, describe: impl FnOnce() -> String) {
        self.error_count += 1;
        if self.errors.len() < SETTLEMENT_DETAIL_LIMIT {
            self.errors.push(format!(
                "settlement store inspection incomplete: {}",
                describe()
            ));
        }
    }

    fn finish(mut self, warnings: &mut Vec<String>) {
        let errors_shown =
            (SETTLEMENT_DETAIL_LIMIT - self.observations.len()).min(self.errors.len());
        self.observations
            .extend(self.errors.into_iter().take(errors_shown));
        warnings.append(&mut self.observations);
        let omitted_errors = self.error_count - errors_shown;
        if omitted_errors + self.omitted_links + self.omitted_survivors > 0 {
            warnings.push(format!(
                "settlement inspection incomplete: detail limit omitted {omitted_errors} inspection error(s), {} linked run ID(s), and {} survivor candidate(s)",
                self.omitted_links, self.omitted_survivors
            ));
        }
    }
}

fn report_adopted_survivors(
    candidates: impl IntoIterator<Item = (AdoptedChild, &'static str)>,
    census_stage: &str,
    details: &mut SettlementDetails,
    warnings: &mut Vec<String>,
) {
    const MAX_CGROUP_CHARS: usize = 256;
    let parent = std::process::id().to_string();
    let mut incomplete = false;
    for (index, ((pid, initial), stage)) in candidates
        .into_iter()
        .filter(|((_, observed), _)| observed.is_none_or(|p| !p.stat.exited()))
        .enumerate()
    {
        if index >= SETTLEMENT_DETAIL_LIMIT || details.observations.len() == SETTLEMENT_DETAIL_LIMIT
        {
            details.omitted_survivors += 1;
            continue;
        }
        let cgroup = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok();
        let Some(observed) = current_adoptee(pid, &parent).filter(|p| {
            !p.stat.exited()
                && initial.is_some_and(|initial| {
                    p.stat.start == initial.stat.start
                        && p.stat.pgrp == initial.stat.pgrp
                        && p.sid == initial.sid
                })
        }) else {
            incomplete = true;
            continue;
        };
        let group = cgroup
            .as_deref()
            .and_then(|membership| membership.lines().find_map(|line| line.strip_prefix("0::")));
        incomplete |= group.is_none();
        let mut chars = group.unwrap_or("unavailable").chars();
        let mut cgroup: String = chars.by_ref().take(MAX_CGROUP_CHARS).collect();
        if chars.next().is_some() {
            cgroup.push('…');
        }
        details.observations.push(format!(
            "{stage}: pid={pid} start_ticks={} pgid={} sid={} cgroup={cgroup:?} observed_at={}",
            observed.stat.start,
            observed.stat.pgrp,
            observed.sid,
            now_rfc3339()
        ));
    }
    if incomplete {
        warnings.push(format!("{census_stage}: inspection incomplete"));
    }
}

fn after_sweep(
    before: Option<&ChildCensus>,
    after: ChildCensus,
) -> impl Iterator<Item = (AdoptedChild, &'static str)> + '_ {
    let prior: BTreeMap<_, _> = before
        .into_iter()
        .flat_map(|c| c.children.iter().copied())
        .collect();
    after
        .children
        .into_iter()
        .filter_map(move |child @ (pid, observed)| {
            if prior
                .get(&pid)
                .and_then(|p| *p)
                .zip(observed)
                .is_some_and(|(left, right)| left.stat.start == right.stat.start)
            {
                return None;
            }
            let stage = if before.is_some_and(ChildCensus::is_complete) && observed.is_some() {
                "newly adopted survivor after escaped sweep"
            } else {
                "survivor observed after sweep"
            };
            Some((child, stage))
        })
}

fn read_reporting_state(path: &Path) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;

    const MAX_STATE_BYTES: u64 = 1024 * 1024;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(std::io::Error::other("state is not a regular file"));
    }
    let too_large = || std::io::Error::other("state exceeds the reporting size limit (1 MiB)");
    if metadata.len() > MAX_STATE_BYTES {
        return Err(too_large());
    }
    let mut bytes = Vec::new();
    file.take(MAX_STATE_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_STATE_BYTES {
        return Err(too_large());
    }
    Ok(bytes)
}

/// Read passive records only: cleanup must not invoke abandoned-run settlement.
fn unsettled_runs(
    handle: &RunHandle,
    selecting_targets: bool,
    details: &mut SettlementDetails,
) -> Vec<(RunHandle, RunState)> {
    let store = handle.store();
    let entries = match std::fs::read_dir(store.root()) {
        Ok(entries) => entries,
        Err(error) => {
            details.inspection_error(|| {
                format!(
                    "cannot inspect launched runs in {}: {error}",
                    store.root().display()
                )
            });
            return Vec::new();
        }
    };
    let mut runs = Vec::new();
    let mut inspected = 0;
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                details.inspection_error(|| format!("cannot inspect run entry: {error}"));
                continue;
            }
        };
        if entry.file_name() == handle.run_id.as_str() || entry.path().join("result.json").exists()
        {
            continue;
        }
        let path = entry.path().join("state.json");
        // Keep the base record reads when the result can affect signal selection.
        let bytes = if selecting_targets {
            std::fs::read(&path)
        } else {
            if inspected == REPORT_SCAN_LIMIT {
                details.inspection_error(|| "run census reached its entry limit".into());
                break;
            }
            inspected += 1;
            read_reporting_state(&path)
        };
        let state = match bytes {
            Ok(bytes) => serde_json::from_slice::<RunState>(&bytes)
                .map_err(|_| std::io::Error::other("invalid state JSON")),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => Err(error),
        };
        match state {
            Ok(state)
                if state.state != Lifecycle::Settled
                    && entry.file_name() == state.run_id.as_str() =>
            {
                runs.push((
                    RunHandle {
                        dir: entry.path(),
                        run_id: state.run_id.clone(),
                    },
                    state,
                ));
            }
            Ok(_) => {}
            Err(error) => details
                .inspection_error(|| format!("cannot inspect {:?}: {error}", entry.file_name())),
        }
    }
    runs
}

fn verified_supervisor(state: &RunState) -> bool {
    crate::store::same_boot(state).is_ok()
        && state.pid_start.is_some()
        && state
            .pid
            .is_some_and(|pid| crate::store::same_process(pid, state.pid_start))
}

#[derive(Default)]
struct SweepReport {
    outside_group: usize,
    in_group: usize,
    exited: usize,
    unverified: usize,
    successful_signals: usize,
}

impl SweepReport {
    fn record(&mut self, observed: Option<Adoption>, signalled: bool, harness_pgid: u32) {
        self.successful_signals += usize::from(signalled);
        match observed {
            Some(p) if p.stat.exited() => self.exited += 1,
            Some(p) if p.stat.pgrp == harness_pgid => self.in_group += 1,
            Some(_) => self.outside_group += 1,
            None => self.unverified += 1,
        }
    }

    fn finish(self, warnings: &mut Vec<String>) {
        let Self {
            outside_group,
            in_group,
            exited,
            unverified,
            successful_signals,
        } = self;
        let attempted = outside_group + in_group + exited + unverified;
        if attempted > 0 {
            warnings.push(format!(
                "escaped sweep: before individual signals, the census observed {outside_group} live outside the harness group (escaped descendants), {in_group} live in the harness group, and {exited} already-exited adoptee(s). SIGKILL succeeded for {successful_signals} target(s) out of {attempted} attempted"
            ));
        }
        if unverified > 0 {
            warnings.push(format!(
                "escaped sweep: inspection incomplete for {unverified} pre-signal observation(s)"
            ));
        }
    }
}

fn note_census_gaps(census: &ChildCensus, stage: &str, warnings: &mut Vec<String>) {
    if census.unreadable {
        warnings.push(format!(
            "{stage}: inspection incomplete (unreadable or malformed process stat record)"
        ));
    }
    if census.truncated {
        warnings.push(format!(
            "{stage}: inspection incomplete (process census reached its entry limit)"
        ));
    }
}

fn account_live_legs(
    handle: &RunHandle,
    reap_descendants: bool,
    kill: Option<Kill>,
    harness_pgid: u32,
    native_session: Option<&str>,
    warnings: &mut Vec<String>,
) {
    let idle = kill == Some(Kill::Watchdog("idle"));
    let idle_session = native_session.filter(|_| idle);
    const CLEAN_STAGE: &str = "adopted survivor at settlement";
    const BEFORE_SWEEP: &str = "adoptee census before sweep";
    const AFTER_SWEEP: &str = "survivor observed after sweep";
    let proc_root = Path::new("/proc");
    let mut selection = if reap_descendants {
        match direct_children(proc_root, kill.is_none()) {
            Ok(selection) => Some(selection),
            Err(error) => {
                let stage = if kill.is_none() {
                    CLEAN_STAGE
                } else {
                    BEFORE_SWEEP
                };
                warnings.push(format!("{stage}: inspection incomplete ({error})"));
                None
            }
        }
    } else {
        None
    };
    let children = selection
        .as_mut()
        .map_or(&mut [][..], |selection| selection.children.as_mut_slice());
    let mut details = SettlementDetails::default();
    let runs = if children.is_empty() && idle_session.is_none() && kill.is_some() {
        Vec::new()
    } else {
        unsettled_runs(handle, kill.is_some() && !children.is_empty(), &mut details)
    };
    let mut spared = BTreeMap::new();
    for child in children {
        let pid = child.pid;
        let matches: Vec<_> = runs
            .iter()
            .filter(|(_, state)| state.pid == Some(pid))
            .collect();
        // Only a same-boot PID+start match can exempt a live process from hygiene.
        if let Some((run, state)) = matches.iter().find(|(_, state)| verified_supervisor(state)) {
            spared.insert(run.run_id.clone(), state);
            continue;
        }
        if kill.is_none() {
            continue;
        }
        let mut cause_recorded = true;
        for (run, state) in matches {
            // A stale PID alone cannot attribute this kill to an old unsettled run.
            let identifies_run = std::fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|argv| {
                argv.split(|byte| *byte == 0)
                    .collect::<Vec<_>>()
                    .windows(2)
                    .any(|args| args == [b"__supervise".as_slice(), run.run_id.as_bytes()])
            });
            // Foreground `rhand run` has no ID in argv; its native child's attribution
            // and actual parent link can identify it without exempting it from cleanup.
            let child_identifies_run = state.child_pid.is_some_and(|child| {
                let parent_matches = std::fs::read_to_string(format!("/proc/{child}/stat"))
                    .is_ok_and(|stat| {
                        stat.rsplit_once(')').and_then(|(_, rest)| {
                            rest.split_whitespace()
                                .nth(1)
                                .and_then(|ppid| ppid.parse::<u32>().ok())
                        }) == Some(pid)
                    });
                parent_matches
                    && std::fs::read(format!("/proc/{child}/environ")).is_ok_and(|env| {
                        env.split(|byte| *byte == 0)
                            .any(|entry| entry == format!("RHAND_RUN_ID={}", run.run_id).as_bytes())
                    })
            });
            if !identifies_run && !child_identifies_run {
                continue;
            }
            let reason = crate::store::same_boot(state).err().unwrap_or_else(|| {
                "supervisor process start time is missing, mismatched, or unverifiable".into()
            });
            let cause = CleanupCause {
                killing_run_id: handle.run_id.clone(),
                reason,
            };
            // Publish before SIGKILL, so even the first cold reader can explain the death.
            let saved = serde_json::to_vec(&cause)
                .map_err(RhandError::from)
                .and_then(|bytes| {
                    crate::store::write_atomic(&run.dir.join("killed-by-run-cleanup.json"), &bytes)
                });
            if let Err(error) = saved {
                cause_recorded = false;
                warnings.push(format!(
                    "escaped-descendant cleanup incomplete: run {} was not killed because its cleanup cause could not be recorded: {error}; inspect its identity before using rhand cancel {} to stop it",
                    run.run_id, run.run_id
                ));
            }
        }
        if !cause_recorded {
            continue; // A durable named cause is a precondition for killing an identifiable run.
        }
        let signalled = unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) } == 0;
        if signalled {
            unsafe {
                libc::waitpid(pid as libc::pid_t, std::ptr::null_mut(), 0);
            }
        }
        child.signalled = Some(signalled);
    }
    // No reporting identity is decoded until every SIGKILL/wait pair has finished.
    let (census, sweep) = selection
        .map(|samples| samples.decode(harness_pgid))
        .unzip();
    if let Some(sweep) = sweep {
        sweep.finish(warnings);
    }
    if let Some(census) = &census {
        note_census_gaps(
            census,
            if kill.is_none() {
                CLEAN_STAGE
            } else {
                BEFORE_SWEEP
            },
            warnings,
        );
    }
    let parent_evidence = parent_run_evidence(&handle.run_id);
    let is_linked = |state: &RunState| {
        state
            .invoker
            .as_ref()
            .is_some_and(|i| i.evidence.contains(&parent_evidence))
    };
    if kill.is_none() {
        let children = census
            .as_ref()
            .map_or(&[][..], |census| census.children.as_slice());
        report_adopted_survivors(
            children.iter().copied().map(|child| (child, CLEAN_STAGE)),
            CLEAN_STAGE,
            &mut details,
            warnings,
        );
        for (run, state) in &runs {
            if !spared.contains_key(&run.run_id)
                && is_linked(state)
                && state.custody.as_ref().is_none_or(|c| c.ready)
                && verified_supervisor(state)
            {
                details.run_detail(
                    "live rhand child at settlement (same-store parent linkage)",
                    &run.run_id,
                    state,
                );
            }
        }
    } else if reap_descendants {
        match direct_children(proc_root, true) {
            Ok(samples) => {
                let (after, _) = samples.decode(harness_pgid);
                note_census_gaps(&after, AFTER_SWEEP, warnings);
                report_adopted_survivors(
                    after_sweep(census.as_ref(), after),
                    AFTER_SWEEP,
                    &mut details,
                    warnings,
                );
            }
            Err(error) => warnings.push(format!("{AFTER_SWEEP}: inspection incomplete ({error})")),
        }
    }
    if idle {
        if let Some(session) = idle_session {
            for (run, state) in &runs {
                if state
                    .caller
                    .as_ref()
                    .is_some_and(|caller| caller.session_id == session)
                    && verified_supervisor(state)
                {
                    spared.entry(run.run_id.clone()).or_insert(state);
                }
            }
        }
    }
    let label = if idle {
        format!(
            "settled idle while {} runs it launched were still running",
            spared.len()
        )
    } else {
        "spared live rhand supervisor(s)".into()
    };
    for (id, state) in spared {
        details.run_detail(&label, &id, state);
    }
    details.finish(warnings);
}

/// Validate a succeeded run's answer against `output_schema`: `structured_output`,
/// else `final_text` parsed as JSON. `Some(failure)` = failed/protocol_error
/// native_code "schema_mismatch" (the output is kept; no repair, no retry).
pub(crate) fn check_output_schema(
    schema: &serde_json::Value,
    outcome: &Outcome,
) -> Option<Failure> {
    let mismatch = |msg: String| {
        let mut f = Failure::new(FailureClass::ProtocolError, msg, "supervisor");
        f.native_code = Some("schema_mismatch".into());
        f
    };
    let validator = match jsonschema::validator_for(schema) {
        Ok(v) => v,
        Err(e) => {
            return Some(Failure::new(
                FailureClass::InvalidRequest,
                format!("output_schema is not a valid JSON Schema: {e}"),
                "supervisor",
            ))
        }
    };
    let parsed;
    let instance = match (&outcome.structured_output, &outcome.final_text) {
        (Some(v), _) => v,
        (None, Some(t)) => match serde_json::from_str::<serde_json::Value>(t.trim()) {
            Ok(v) => {
                parsed = v;
                &parsed
            }
            Err(e) => {
                return Some(mismatch(format!(
                    "output_schema set but final_text is not JSON ({e}); output kept as final_text"
                )))
            }
        },
        (None, None) => {
            return Some(mismatch(
                "output_schema set but the harness returned no output".into(),
            ))
        }
    };
    let errors: Vec<String> = validator
        .iter_errors(instance)
        .take(5)
        .map(|e| e.to_string())
        .collect();
    if errors.is_empty() {
        return None;
    }
    Some(mismatch(format!(
        "output does not match output_schema: {}; output kept",
        errors.join("; ")
    )))
}

struct NativeSessionEvidence {
    path: PathBuf,
    selected: Option<String>,
    selected_issue: Option<String>,
    context: Option<ContextObservation>,
}

struct CodexExecReceipt {
    home: PathBuf,
    started_at: String,
    finished_at: String,
    usage: Usage,
}

fn codex_rollout_evidence(
    path: &std::path::Path,
    exec: Option<(&str, &CodexExecReceipt)>,
) -> std::io::Result<(Option<String>, Option<ContextObservation>)> {
    let file = std::fs::File::open(path)?;
    let launch = exec.and_then(|(_, receipt)| {
        let start = chrono::DateTime::parse_from_rfc3339(&receipt.started_at).ok()?;
        let end = chrono::DateTime::parse_from_rfc3339(&receipt.finished_at).ok()?;
        Some(start..=end)
    });
    let mut selected = None;
    let mut turn = None;
    let mut ambiguous = false;
    let mut completed = false;
    let mut last_request = None;
    let mut window = None;
    for line in std::io::BufRead::lines(std::io::BufReader::new(file)) {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let record: serde_json::Value = serde_json::from_str(&line)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        if record["type"] == "turn_context" {
            selected = record
                .pointer("/payload/model")
                .and_then(serde_json::Value::as_str)
                .filter(|m| !m.trim().is_empty())
                .map(str::to_owned);
        }
        let Some(launch) = &launch else { continue };
        let payload = &record["payload"];
        let turn_id = payload["turn_id"].as_str().filter(|id| !id.is_empty());
        match (record["type"].as_str(), payload["type"].as_str()) {
            (Some("event_msg"), Some("task_started")) => {
                let Some(at) = record["timestamp"]
                    .as_str()
                    .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
                else {
                    ambiguous = true;
                    continue;
                };
                if !launch.contains(&at) {
                    continue;
                }
                ambiguous |= turn.is_some() || turn_id.is_none();
                turn = turn_id.map(str::to_owned);
                completed = false;
                last_request = None;
                window = payload["model_context_window"].as_u64();
            }
            (Some("token_usage_record"), _) if turn.is_some() && turn.as_deref() == turn_id => {
                ambiguous |= completed;
                last_request = Some(payload.clone());
            }
            (Some("event_msg"), Some("task_complete"))
                if turn.is_some() && turn.as_deref() == turn_id =>
            {
                completed = true;
            }
            _ => {}
        }
    }
    let context = exec.and_then(|(session_id, receipt)| {
        let terminal = &receipt.usage;
        let last = last_request.filter(|_| completed && !ambiguous)?;
        let total = &last["turn_token_usage"];
        let cached = total["cached_input_tokens"].as_u64();
        let input = total["input_tokens"]
            .as_u64()?
            .checked_sub(cached.unwrap_or(0))?;
        if last["thread_id"].as_str() != Some(session_id)
            || Some(input) != terminal.input_tokens
            || cached != terminal.cache_read_tokens
            || total["cache_write_input_tokens"].as_u64() != terminal.cache_write_tokens
            || total["output_tokens"].as_u64()? != terminal.output_tokens?
            || total["reasoning_output_tokens"].as_u64() != terminal.reasoning_tokens
        {
            return None;
        }
        let usage = &last["usage"];
        Some(ContextObservation {
            thread_id: session_id.into(),
            turn_id: turn,
            request_id: last["response_id"].as_str().map(str::to_owned),
            input_tokens: usage["input_tokens"].as_u64()?,
            output_tokens: usage["output_tokens"].as_u64()?,
            cached_input_tokens: usage["cached_input_tokens"].as_u64(),
            context_window: window,
            source: "codex.rollout.token_usage".into(),
            observed_at: None,
            estimated: true,
            staleness: ContextStaleness::LastRequest,
        })
    });
    Ok((selected, context))
}

fn served_model_unverified(
    harness: &str,
    support: Support,
    selected: Option<&str>,
    issue: Option<&str>,
) -> String {
    let mut reason = match (harness, support) {
        ("codex", Support::Unsupported) => "codex exec/app-server reports no server-side model identity; `selected` is client-side".into(),
        ("agy", Support::Unverified) => "agy ACP reports only the selected model; served identity is not exposed".into(),
        (_, Support::Supported) => "harness reported no served model for this run".into(),
        (_, Support::Unsupported) => format!("{harness} does not support reporting provider-served model identity"),
        (_, Support::Unverified) => format!("{harness} reported no served model for this run; provider identity reporting is unverified"),
    };
    if let Some(issue) = issue {
        reason.push_str("; ");
        reason.push_str(issue);
    } else if harness == "codex" && selected.is_none() {
        reason.push_str("; no native turn_context.model or acknowledged thread model was found");
    }
    reason
}

/// Best effort: the harness's own session file for `sid`, via its SessionReader
/// filtered to the run's cwd (newest 200), abandoned after SESSION_LOOKUP_CAP.
/// `Ok(None)`: the harness has no session reader, or the session was not found.
/// `Err(warning)`: the lookup timed out, errored or panicked.
async fn find_session_path(
    harness: &Arc<dyn Harness>,
    sid: String,
    cwd: Option<PathBuf>,
    exec_receipt: Option<CodexExecReceipt>,
) -> Result<Option<NativeSessionEvidence>, String> {
    let Some(reader) = guarded(|| harness.sessions()).map_err(|m| {
        format!("native_session_path lookup failed: the session reader panicked: {m}")
    })?
    else {
        return Ok(None);
    };
    let cwd = cwd.or_else(|| std::env::current_dir().ok());
    let codex = harness.manifest().id == "codex";
    let task = tokio::task::spawn_blocking(move || {
        let evidence = |path: PathBuf| {
            let (selected, selected_issue, context) = if codex {
                let exec = exec_receipt
                    .as_ref()
                    .filter(|receipt| {
                        path.canonicalize()
                            .is_ok_and(|path| path.starts_with(&receipt.home))
                    })
                    .map(|receipt| (sid.as_str(), receipt));
                match codex_rollout_evidence(&path, exec) {
                    Ok((selected, context)) => (selected, None, context),
                    Err(_) => (
                        None,
                        Some(
                            "native rollout is unreadable; rollout selection is unavailable".into(),
                        ),
                        None,
                    ),
                }
            } else {
                (None, None, None)
            };
            NativeSessionEvidence {
                path,
                selected,
                selected_issue,
                context,
            }
        };
        // `find` by exact id first: codex/claude match on the file name, so it stays
        // cheap on a store with thousands of sessions. `list` (which opens every
        // file when the cwd filter rarely matches) blew the 2 s cap and left
        // codex's native_session_path empty.
        if let Ok(Some(s)) = reader.find(&sid) {
            if s.native_session_id == sid {
                return Ok(Some(evidence(s.path)));
            }
        }
        let found = reader
            .list(&SessionFilter { cwd, limit: 200 })
            .map_err(|e| format!("native_session_path lookup failed: {e}"))?;
        Ok(found
            .into_iter()
            .find(|s| s.native_session_id == sid)
            .map(|s| evidence(s.path)))
    });
    match tokio::time::timeout(SESSION_LOOKUP_CAP, task).await {
        Err(_) => Err(format!(
            "native_session_path lookup exceeded {}s and was abandoned; the session id is still \
             in native_session_id (find the file with `rhand sessions show <id>`)",
            SESSION_LOOKUP_CAP.as_secs()
        )),
        Ok(Err(e)) => Err(format!("native_session_path lookup failed: {e}")),
        Ok(Ok(r)) => r,
    }
}

/// Launch files (persona, schema) are created 0600 with O_EXCL|O_NOFOLLOW;
/// an existing regular file is truncated and forced to 0600; a symlink is refused.
fn write_private_file(path: &std::path::Path, content: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let open = |create_new: bool| {
        let mut o = std::fs::OpenOptions::new();
        o.write(true).mode(0o600).custom_flags(libc::O_NOFOLLOW);
        if create_new {
            o.create_new(true);
        } else {
            o.truncate(true);
        }
        o.open(path)
    };
    let mut f = match open(true) {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => open(false)?,
        r => r?,
    };
    f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    f.write_all(content)
}

// ---------------------------------------------------------------------------
// Held runs (mailbox slice 1, DESIGN §3, §4). The held branch lives inside the one
// `execute`: every existing guard (abort, watchdogs, --timeout, capture failure, the kill
// ladder, the hosted run invariant) keeps a single owner. What is added here:
// - a writer task that owns the child's stdin: each frame is logged to `stdin.native`
//   (intent) first, then written to the pipe, and its start and finish are reported back;
// - the mail poll, which claims pending messages with `Mailbox::reserve` under the journal
//   lock, hands them to `HeldSession::deliver`, and never holds the lock across a pipe write;
// - the close frontier (MB2-H1) and the ordered reconcile at settle (MB2-H2).

/// Mail-poll period (DESIGN §4.2).
const MAIL_POLL: Duration = Duration::from_millis(200);
/// Bound on joining the writer once the child group is dead (a write blocked on a pipe whose
/// readers are all dead returns EPIPE at once; this only guards an unexpected holder).
const WRITER_JOIN: Duration = Duration::from_secs(5);

/// `tags.rhand_mailbox` and the journal `open` record's transport (DESIGN §5.5).
fn held_transport(harness_id: &str) -> &'static str {
    match harness_id {
        "claude" => "claude-stream-json",
        "codex" => "codex-app-server",
        "agy" => "agy-acp",
        _ => "declared",
    }
}

/// One native frame for the writer. `msg` is set only for a frame carrying a mailbox
/// message this supervisor reserved (decoded with `held_receipts(In, ..)`, the same decoder
/// recovery uses), so its write outcome is recorded against that message.
struct HeldFrame {
    line: String,
    msg: Option<String>,
    native_ref: Option<String>,
}

enum WriterCmd {
    Frame(HeldFrame),
    /// End the child's input (`HeldSession::close` asked for it).
    Close,
}

enum WriterReport {
    Started,
    Done {
        msg: Option<String>,
        native_ref: Option<String>,
        report: crate::mailbox::WriteReport,
    },
    /// The intent log could not be written: nothing more may be written (log before delivery).
    Fault(String),
}

/// The writer task. It is the only owner of the child's stdin, so the select loop, watchdogs,
/// cancel and polling stay responsive when the child stops reading (R MB-H5). A frame that
/// observes `stop` is reported `NeverStarted`. Admission is the stop check, not the intent
/// append: a frame admitted just before a kill can still log its intent after the flag is set.
async fn held_writer(
    stdin: tokio::process::ChildStdin,
    mut rx: mpsc::UnboundedReceiver<WriterCmd>,
    tx: mpsc::UnboundedSender<WriterReport>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    handle: RunHandle,
    scrub: Scrubber,
) {
    use crate::mailbox::WriteReport;
    use std::sync::atomic::Ordering;
    // `shutdown` only flushes a pipe; dropping the handle closes it (the child sees EOF).
    let mut stdin = Some(stdin);
    while let Some(cmd) = rx.recv().await {
        let f = match cmd {
            WriterCmd::Close => {
                if let Some(mut si) = stdin.take() {
                    let _ = si.flush().await;
                }
                continue;
            }
            WriterCmd::Frame(f) => f,
        };
        let done = |report| WriterReport::Done {
            msg: f.msg.clone(),
            native_ref: f.native_ref.clone(),
            report,
        };
        let Some(si) = stdin.as_mut().filter(|_| !stop.load(Ordering::SeqCst)) else {
            let _ = tx.send(done(WriteReport::NeverStarted));
            continue;
        };
        // Log before delivery: the intent line is fsynced before any byte reaches the pipe,
        // with the exact-value scrub every persisted native log gets.
        if let Err(e) = crate::mailbox::append_intent(&handle, &scrub.str(&f.line)) {
            stop.store(true, Ordering::SeqCst);
            let _ = tx.send(done(WriteReport::NeverStarted));
            let _ = tx.send(WriterReport::Fault(format!(
                "cannot log a frame to stdin.native before writing it, so nothing more is written: {e}"
            )));
            continue;
        }
        let _ = tx.send(WriterReport::Started);
        let mut buf = f.line.clone().into_bytes();
        buf.push(b'\n');
        let (mut n, mut error) = (0usize, None);
        while n < buf.len() {
            match si.write(&buf[n..]).await {
                Ok(0) => {
                    error = Some("the pipe accepted 0 bytes".to_string());
                    break;
                }
                Ok(k) => n += k,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => {
                    error = Some(e.to_string());
                    break;
                }
            }
        }
        let report = match error {
            None => WriteReport::Completed { bytes: n as u64 },
            Some(error) => WriteReport::Failed {
                bytes: n as u64,
                error,
            },
        };
        let _ = tx.send(done(report));
    }
}

/// The supervisor's half of a held run.
struct HeldRt {
    session: Box<dyn rhand_core::held::HeldSession>,
    harness: Arc<dyn Harness>,
    // Native duplex runs keep stdin open without opting into mailbox delivery.
    mb: Option<crate::mailbox::Mailbox>,
    mail_envelope: bool,
    caps: rhand_core::held::HeldCaps,
    transport: &'static str,
    cmd_tx: Option<mpsc::UnboundedSender<WriterCmd>>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    writer: Option<tokio::task::JoinHandle<()>>,
    /// Frames handed to the writer whose final report is not back: queued or in flight.
    outstanding: usize,
    /// Frames the writer has started and not finished (diagnostics; `outstanding` counts them).
    in_flight: usize,
    /// Message ids this supervisor reserved (only these are recorded as written).
    reserved: std::collections::HashSet<String>,
    /// Pending messages that arrived during a serial adapter's overlap.
    queued_during_overlap: std::collections::HashMap<String, crate::mailbox::MailMode>,
    /// The journal `close` record is appended (by this supervisor's close protocol).
    closed: bool,
    /// The writer was stopped (cancel, timeout, kill, child exit): no more claims.
    stopped: bool,
    /// A journal failure: the evidence cannot be saved, so the run fails (capture rule).
    fault: Option<String>,
    panicked: Option<String>,
    warnings: Vec<String>,
    /// The idle proof current now (`None` once a turn advanced or a claim was made); the
    /// close keeps the proof it closed on.
    proof: Option<String>,
}

impl HeldRt {
    fn new(
        session: Box<dyn rhand_core::held::HeldSession>,
        harness: Arc<dyn Harness>,
        mb: Option<crate::mailbox::Mailbox>,
        mail_envelope: bool,
    ) -> HeldRt {
        let caps = harness.held_caps().unwrap_or_default();
        let transport = held_transport(&harness.id());
        HeldRt {
            session,
            harness,
            mb,
            mail_envelope,
            caps,
            transport,
            cmd_tx: None,
            stop: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            writer: None,
            outstanding: 0,
            in_flight: 0,
            reserved: Default::default(),
            queued_during_overlap: Default::default(),
            closed: false,
            stopped: false,
            fault: None,
            panicked: None,
            warnings: Vec::new(),
            proof: None,
        }
    }

    fn update_proof(&mut self, line: Option<u64>) {
        use rhand_core::held::Phase;
        match self.session.phase() {
            Phase::Idle => {
                self.proof = Some(
                    guarded(|| self.session.terminal_evidence())
                        .ok()
                        .flatten()
                        .unwrap_or_else(|| {
                            format!("held_idle@stdout.native:{}", line.unwrap_or(0))
                        }),
                );
            }
            Phase::Closed => {}
            Phase::Opening | Phase::InTurn => self.proof = None,
        }
    }

    /// After spawn: start the writer, append the journal `open` record, and write the
    /// session's opening frames (the prompt is the first frame).
    fn start(
        &mut self,
        stdin: Option<tokio::process::ChildStdin>,
        handle: &RunHandle,
        scrub: Scrubber,
        reports: mpsc::UnboundedSender<WriterReport>,
    ) -> Vec<EventKind> {
        let Some(stdin) = stdin else {
            self.fault = Some("held run: the child's stdin pipe is missing".into());
            return Vec::new();
        };
        let (tx, rx) = mpsc::unbounded_channel();
        self.cmd_tx = Some(tx);
        self.writer = Some(tokio::spawn(held_writer(
            stdin,
            rx,
            reports,
            self.stop.clone(),
            handle.clone(),
            scrub,
        )));
        if let Some(mb) = self.mb.as_mut() {
            if let Err(e) = mb.record_open(self.transport, self.caps) {
                self.journal_error(e);
            }
        }
        match guarded(|| self.session.open()) {
            Ok(step) => self.absorb(step, None),
            Err(msg) => {
                self.panicked = Some(msg);
                Vec::new()
            }
        }
    }

    fn journal_error(&mut self, e: crate::mailbox::MailError) {
        use crate::mailbox::MailCode;
        match e.code {
            // A refused transition is a bookkeeping disagreement, not lost evidence: say it.
            MailCode::Invalid | MailCode::NotFound | MailCode::Stale => self
                .warnings
                .push(format!("mailbox journal refused a supervisor record: {e}")),
            _ => {
                self.fault.get_or_insert(format!(
                    "cannot update the mailbox journal mail.ndjson: {e}"
                ));
            }
        }
    }

    /// Apply one session step: record receipts (citing `stdout.native:<line>`), queue writes,
    /// end input if asked. Returns the events to emit.
    fn absorb(&mut self, step: rhand_core::held::Step, line: Option<u64>) -> Vec<EventKind> {
        use rhand_core::held::{ReceiptKind, WireDir};
        for (i, r) in step.receipts.iter().enumerate() {
            let source = step.receipt_sources.get(&i).copied().or(line).unwrap_or(0);
            if let Some(mb) = self.mb.as_mut() {
                if let Err(e) = mb.record_receipt(r, source) {
                    self.journal_error(e);
                }
            }
        }
        for w in step.writes {
            let tag = guarded(|| self.harness.held_receipts(WireDir::In, &w))
                .unwrap_or_default()
                .into_iter()
                .find(|r| r.kind == ReceiptKind::Attempted && self.reserved.contains(&r.id));
            let frame = HeldFrame {
                line: w,
                msg: tag.as_ref().map(|r| r.id.clone()),
                native_ref: tag.and_then(|r| r.native_ref),
            };
            match &self.cmd_tx {
                Some(tx) if tx.send(WriterCmd::Frame(frame)).is_ok() => self.outstanding += 1,
                // The writer is stopped: the frame was never started (no intent line), which
                // recovery classifies as never written.
                _ => {}
            }
        }
        if step.close_input {
            if let Some(tx) = &self.cmd_tx {
                let _ = tx.send(WriterCmd::Close);
            }
        }
        step.events
    }

    fn on_stdout(
        &mut self,
        line: &str,
        n: u64,
        scrub: &Scrubber,
    ) -> Result<Vec<(EventKind, u64)>, String> {
        use rhand_core::held::Phase;
        let was = self.session.phase();
        let overlap_was_busy = guarded(|| self.session.mailbox_overlap_ready())? == Some(false);
        let (mut step, terminal) = guarded(|| self.session.on_stdout_with_terminal_receipt(line))?;
        if let (Some(mb), Some(mut receipt)) = (self.mb.as_mut(), terminal) {
            // The adapter sees the original line. Journal only credential-scrubbed diagnostics.
            receipt.detail = scrub.str(&receipt.detail);
            if let Err(error) = mb.record_terminal_receipt(&receipt, n) {
                self.journal_error(error);
            }
        }
        let sources = std::mem::take(&mut step.event_sources);
        let mut events = self.absorb(step, Some(n));
        self.update_proof(Some(n));
        let overlap_reopened =
            overlap_was_busy && guarded(|| self.session.mailbox_overlap_ready())? == Some(true);
        if (was != Phase::Idle && self.session.phase() == Phase::Idle) || overlap_reopened {
            // A new proved boundary: deliver what waits, or close.
            events.extend(self.pump(overlap_was_busy));
        }
        Ok(events
            .into_iter()
            .enumerate()
            .map(|(i, e)| (e, sources.get(&i).copied().unwrap_or(n)))
            .collect())
    }

    fn on_report(&mut self, r: WriterReport) -> Vec<EventKind> {
        match r {
            WriterReport::Started => {
                self.in_flight += 1;
                Vec::new()
            }
            WriterReport::Done {
                msg,
                native_ref,
                report,
            } => {
                use crate::mailbox::WriteReport;
                self.outstanding = self.outstanding.saturating_sub(1);
                if !matches!(report, WriteReport::NeverStarted) {
                    self.in_flight = self.in_flight.saturating_sub(1);
                }
                if let Some(id) = msg {
                    if let Some(mb) = self.mb.as_mut() {
                        if let Err(e) = mb.record_write(&id, &report, native_ref.as_deref()) {
                            self.journal_error(e);
                        }
                    }
                }
                if self.outstanding == 0 {
                    self.pump(false)
                } else {
                    Vec::new()
                }
            }
            WriterReport::Fault(e) => {
                self.fault.get_or_insert(e);
                Vec::new()
            }
        }
    }

    /// The mail poll (DESIGN §2.1, §4.4): repair the tail as owner, claim what the plan says
    /// for the current phase, hand each claim to the session, then try to close.
    fn pump(&mut self, overlap_was_busy: bool) -> Vec<EventKind> {
        use crate::mailbox::{plan, plan_single_overlap, MailCode, WriteReport};
        use rhand_core::held::Delivery;
        let mut events = Vec::new();
        if self.closed || self.stopped || self.panicked.is_some() || self.fault.is_some() {
            return events;
        }
        if self.mb.is_none() {
            self.update_proof(None);
            return self.try_close();
        }
        let fold = match self.mb.as_mut().expect("mailbox checked").poll_as_owner() {
            Ok(f) => f,
            Err(e) => {
                self.journal_error(e);
                return events;
            }
        };
        let phase = self.session.phase();
        let deliveries = match guarded(|| self.session.mailbox_overlap_ready()) {
            Ok(Some(ready)) => plan_single_overlap(
                &fold,
                phase,
                ready,
                overlap_was_busy,
                &mut self.queued_during_overlap,
            )
            .into_iter()
            .collect(),
            Ok(None) => plan(&fold, phase, self.caps),
            Err(msg) => {
                self.panicked = Some(msg);
                return events;
            }
        };
        for p in deliveries {
            let m = match self
                .mb
                .as_mut()
                .expect("mailbox checked")
                .reserve_for_delivery(&p, self.mail_envelope)
            {
                Ok(m) => m,
                // Cancelled, re-moded or otherwise changed since the fold: re-plan next poll.
                Err(e) if e.code == MailCode::Stale => continue,
                Err(e) => {
                    self.journal_error(e);
                    return events;
                }
            };
            // The claim is on record; from here the message is in the close frontier.
            self.reserved.insert(m.id.clone());
            let d = Delivery {
                id: m.id,
                text: m.text,
                mode: p.mode,
            };
            match guarded(|| self.session.deliver(&d)) {
                Ok(Ok(step)) => events.extend(self.absorb(step, None)),
                Ok(Err(e)) => {
                    // Refused by the session before any byte was written: proved never
                    // delivered.
                    let report = WriteReport::Failed {
                        bytes: 0,
                        error: format!("not written: the held session refused it: {e}"),
                    };
                    if let Err(e) = self
                        .mb
                        .as_mut()
                        .expect("mailbox checked")
                        .record_write(&d.id, &report, None)
                    {
                        self.journal_error(e);
                    }
                }
                Err(msg) => {
                    self.panicked = Some(msg);
                    return events;
                }
            }
        }
        self.update_proof(None);
        events.extend(self.try_close());
        events
    }

    /// The close protocol (DESIGN §3.2, §4.4, MB2-H1). The supervisor's half of the frontier
    /// must be empty: nothing queued in or in flight through the writer, and a session that
    /// proves idle (a deferred restart frame keeps `phase()` at `InTurn`). Every claim calls
    /// `deliver` synchronously, which invalidates the session's earlier proof, so an `Idle`
    /// here is a boundary observed after every claimed frame. The journal half is checked
    /// under the lock by `try_close`.
    fn try_close(&mut self) -> Vec<EventKind> {
        use crate::mailbox::CloseOutcome;
        use rhand_core::held::Phase;
        if self.closed
            || self.stopped
            || self.outstanding > 0
            || self.session.phase() != Phase::Idle
        {
            return Vec::new();
        }
        let closed = match self.mb.as_mut() {
            None => true,
            Some(mb) => match mb.try_close("idle") {
                Ok(CloseOutcome::Closed | CloseOutcome::AlreadyClosed) => true,
                Ok(CloseOutcome::Outstanding(_)) => false,
                Err(e) => {
                    self.journal_error(e);
                    false
                }
            },
        };
        if !closed {
            return Vec::new();
        }
        self.closed = true;
        match guarded(|| self.session.close()) {
            Ok(step) => self.absorb(step, None),
            Err(msg) => {
                self.panicked = Some(msg);
                Vec::new()
            }
        }
    }

    /// Stop new claims and set the writer's stop flag (cancel, timeout, kill, watchdog, exit).
    /// The check and intent append are not atomic: an already admitted frame can still log
    /// intent; a frame that observes the flag is reported `NeverStarted`.
    fn stop_writer(&mut self) {
        if !self.stopped {
            self.stopped = true;
            self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
            self.cmd_tx = None;
        }
    }

    /// Join the writer after group death. A completed join leaves no live writer. After the
    /// 5 s timeout, abort is requested but not joined; intent logs classify started frames.
    async fn join_writer(&mut self) -> Option<String> {
        self.stop_writer();
        let w = self.writer.take()?;
        let abort = w.abort_handle();
        match tokio::time::timeout(WRITER_JOIN, w).await {
            Ok(_) => None,
            Err(_) => {
                abort.abort();
                Some(format!(
                    "the held-input writer did not finish within {}s after the harness group died \
                     (a process outside the group may hold the input pipe); frames it had \
                     started are classified from stdin.native",
                    WRITER_JOIN.as_secs()
                ))
            }
        }
    }
}

fn status_str(s: Status) -> String {
    serde_json::to_value(s)
        .ok()
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_else(|| format!("{s:?}").to_lowercase())
}

/// The ordered reconcile at settle (DESIGN §4.6, MB2-H2):
/// repair, then receipts from `stdin.native` / `stdout.native` via the harness's pure
/// `held_receipts`, then the remaining states, then `close`. Never resends. Returns the
/// warnings for `RunResult.warnings` and whether every unwithdrawn agent delivery was consumed.
fn reconcile_mailbox(
    mb: &mut crate::mailbox::Mailbox,
    harness: Option<&dyn Harness>,
    status: Status,
) -> (Vec<String>, bool) {
    let st = status_str(status);
    let mut warnings = Vec::new();
    if harness.is_none() {
        warnings.push(
            "mailbox reconcile ran without the run's harness (not in the registry), so no native \
             receipt was read"
                .into(),
        );
    }
    let mut reconciled = false;
    match mb.recover_for_harness_details(harness, &st, &format!("settled: {st}")) {
        Ok(details) => {
            reconciled = details.all_agent_mail_consumed;
            let rep = details.report;
            if rep.repaired > 0 {
                warnings.push(format!(
                    "mailbox: repaired {} torn journal tail(s) before settling",
                    rep.repaired
                ));
            }
            if !rep.unknown.is_empty() {
                warnings.push(format!(
                    "mailbox: {} message(s) ended unknown (written, but the run ended before a \
                     conclusive receipt; rhand never resends): {}",
                    rep.unknown.len(),
                    rep.unknown.join(", ")
                ));
            }
            if !rep.failed.is_empty() {
                warnings.push(format!(
                    "mailbox: {} message(s) failed (proved never delivered): {}",
                    rep.failed.len(),
                    rep.failed.join(", ")
                ));
            }
            if !details.native_cancelled.is_empty() {
                warnings.push(format!(
                    "mailbox: {} message(s) cancelled by the native harness: {}",
                    details.native_cancelled.len(),
                    details.native_cancelled.join(", ")
                ));
            }
            if rep.unread_caller > 0 {
                warnings.push(format!(
                    "mailbox: {} message(s) to the caller were never read; read them with \
                     `rhand inbox {} --take`",
                    rep.unread_caller,
                    mb.handle().run_id
                ));
            }
        }
        Err(e) => warnings.push(format!(
            "mailbox reconcile failed ({e}); the journal may hold unsettled messages. Run \
             `rhand inbox {}` to inspect it",
            mb.handle().run_id
        )),
    }
    (warnings, reconciled)
}

/// Reconcile the journal of a run settled without its supervisor (abandoned or orphaned).
fn reconcile_dead(
    handle: &RunHandle,
    req: &RunRequest,
    harness: Option<&dyn Harness>,
    status: Status,
) -> Vec<String> {
    if !req.mailbox {
        return Vec::new();
    }
    match crate::mailbox::Mailbox::open(handle) {
        Ok(mut mb) => reconcile_mailbox(&mut mb, harness, status).0,
        Err(e) => vec![format!("mailbox reconcile skipped: {e}")],
    }
}

/// How the supervisor drives the child's output: the plain parser, or a held session.
enum Drive {
    Plain(Box<dyn rhand_core::StreamParser>),
    Held(Box<HeldRt>),
}

impl Drive {
    fn held(&mut self) -> Option<&mut HeldRt> {
        match self {
            Drive::Held(h) => Some(h),
            Drive::Plain(_) => None,
        }
    }
    fn on_stdout(
        &mut self,
        line: &str,
        n: u64,
        scrub: &Scrubber,
    ) -> Result<Vec<(EventKind, u64)>, String> {
        match self {
            Drive::Plain(p) => guarded(|| p.on_stdout(line))
                .map(|events| events.into_iter().map(|e| (e, n)).collect()),
            Drive::Held(h) => h.on_stdout(line, n, scrub),
        }
    }
    fn on_stderr(&mut self, line: &str) -> Result<Vec<EventKind>, String> {
        match self {
            Drive::Plain(p) => guarded(|| p.on_stderr(line)),
            Drive::Held(h) => guarded(|| h.session.on_stderr(line)),
        }
    }
    fn abort(&mut self) -> Result<Option<Failure>, String> {
        match self {
            Drive::Plain(p) => guarded(|| p.abort()),
            Drive::Held(h) => guarded(|| h.session.abort()),
        }
    }
    fn finish(&mut self, exit: &ExitInfo) -> Result<Outcome, String> {
        match self {
            Drive::Plain(p) => guarded(|| p.finish(exit)),
            Drive::Held(h) => guarded(|| h.session.finish(exit)),
        }
    }
    fn terminal_evidence(&self) -> Option<String> {
        match self {
            Drive::Plain(p) => guarded(|| p.terminal_evidence()).ok().flatten(),
            Drive::Held(h) => guarded(|| h.session.terminal_evidence()).ok().flatten(),
        }
    }
    /// Terminal evidence current now: a held run's live idle proof (cleared by any claim or
    /// advance), or a plain run's sticky turn_completed (`plain`).
    fn terminal_proof(&self, plain: &Option<String>) -> Option<String> {
        match self {
            Drive::Plain(_) => plain.clone(),
            Drive::Held(h) => h.proof.clone(),
        }
    }
}

#[cfg(test)]
mod probe_tests {
    use super::*;

    // Exercise both an otherwise empty group (the signal-site assertions check
    // ownership) and a successful leader that leaves a real child behind.
    fn probe_commands(pidfile: &Path) -> [Vec<String>; 2] {
        [
            "echo version",
            "sleep 10 >/dev/null 2>&1 & echo $! > \"$1\"; echo version",
        ]
        .map(|script| {
            vec![
                "-c".into(),
                script.into(),
                "probe".into(),
                pidfile.display().to_string(),
            ]
        })
    }

    fn assert_sleeper_stopped(pidfile: &Path) {
        let pid = std::fs::read_to_string(pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        for _ in 0..100 {
            if !crate::store::pid_alive(pid) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("background probe child {pid} survived");
    }

    #[tokio::test]
    async fn version_probe_kills_leftovers_before_group_release() {
        let tmp = tempfile::tempdir().unwrap();
        let pidfile = tmp.path().join("pid");
        for args in probe_commands(&pidfile) {
            let reaped = Arc::new(AtomicBool::new(false));
            let version = probe_version(
                "/bin/sh".into(),
                args,
                BTreeMap::new(),
                Scrubber::default(),
                reaped.clone(),
            )
            .await;
            assert_eq!(version.as_deref(), Some("version"));
            assert!(reaped.load(Ordering::Acquire));
        }
        assert_sleeper_stopped(&pidfile);
    }

    #[test]
    fn sandbox_probe_kills_leftovers_before_group_release() {
        let tmp = tempfile::tempdir().unwrap();
        let pidfile = tmp.path().join("pid");
        for args in probe_commands(&pidfile) {
            let probe = rhand_core::SandboxProbe {
                verifies_sandbox: true,
                command: CommandSpec {
                    program: "/bin/sh".into(),
                    args,
                    ..Default::default()
                },
                failure: Failure::new(FailureClass::InvalidRequest, "probe failed", "sandbox"),
            };
            crate::sandbox::check(&probe, &BTreeMap::new(), true).unwrap();
        }
        assert_sleeper_stopped(&pidfile);
    }
}

#[cfg(test)]
mod settlement_reporting_tests {
    use super::*;

    #[test]
    fn one_partial_ceiling_write_does_not_poison_settlement() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::RunStore::at(dir.path().join("runs"));
        let req = RunRequest {
            harness: "fixture".into(),
            ..Default::default()
        };
        let handle = store.create(&req).unwrap();
        std::fs::write(handle.dir.join("resume-policy.json"), r#"{"authority":{}}"#).unwrap();
        let opts = ExecOptions::default();
        let at = now_rfc3339();
        let mut rec = new_recorder(&handle, &req, &opts, &at, false);
        rec.emit(
            EventKind::RunStarted {
                harness: req.harness.clone(),
                pid: None,
            },
            None,
        )
        .unwrap();
        crate::store::FAIL_ADVISORY_APPEND.set(true);
        rec.emit(
            EventKind::ContextCeiling {
                phase: "admission".into(),
                role: "lead".into(),
                last_input_tokens: 20,
                threshold_tokens: 10,
                context_ceiling: 11,
                reserve_tokens: 1,
            },
            None,
        )
        .unwrap();
        assert!(
            !crate::store::FAIL_ADVISORY_APPEND.get(),
            "fault must be exercised"
        );
        rec.emit(EventKind::AssistantText { text: "OK".into() }, None)
            .unwrap();
        rec.emit(EventKind::TurnCompleted {}, None).unwrap();
        let settle = Settle::new(&req, HarnessInfo::default(), &opts, at, Instant::now());
        let mut outcome =
            Outcome::failed(Failure::new(FailureClass::ProtocolError, "fixture", "test"));
        outcome.status = Status::Succeeded;
        outcome.failure = None;
        outcome.final_text = Some("OK".into());
        let result = settle
            .finish(&mut rec, outcome, ExitInfo::default())
            .unwrap();
        assert_eq!(result.status, Status::Succeeded, "{result:?}");
        assert!(
            result
                .warnings
                .iter()
                .any(|w| w.contains("injected partial advisory append")),
            "{result:?}"
        );
        let (events, malformed) = handle.events_counted(None).unwrap();
        assert_eq!(malformed, 0);
        assert_eq!(
            events.iter().map(|event| event.seq).collect::<Vec<_>>(),
            [1, 2, 3, 4]
        );
        assert!(matches!(events[1].kind, EventKind::AssistantText { .. }));
        assert!(matches!(
            events[3].kind,
            EventKind::RunFinished {
                status: Status::Succeeded
            }
        ));
    }

    thread_local! {
        pub(super) static IDENTITY_DECODES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    #[test]
    fn selection_captures_raw_stat_without_decoding_identity() {
        let dir = tempfile::tempdir().unwrap();
        let pid = std::process::id();
        let path = dir.path().join(pid.to_string());
        std::fs::create_dir(&path).unwrap();
        // In the private census fixture, PPID is enough to select this record.
        std::fs::write(path.join("stat"), format!("{pid} (fixture) S {pid}\n")).unwrap();
        let unreadable = dir.path().join("900001");
        let malformed = dir.path().join("900002");
        std::fs::create_dir(&unreadable).unwrap();
        std::fs::create_dir(&malformed).unwrap();
        std::fs::write(unreadable.join("stat"), [0xff]).unwrap();
        std::fs::write(malformed.join("stat"), "malformed").unwrap();
        IDENTITY_DECODES.with(|count| count.set(0));
        let selection = direct_children(dir.path(), false).unwrap();
        assert_eq!(selection.children.len(), 1);
        // Failed entries only set a flag; selection retains no per-miss records.
        let _: bool = selection.unreadable;
        assert!(selection.unreadable);
        IDENTITY_DECODES.with(|count| assert_eq!(count.get(), 0));
        let (census, _) = selection.decode(0);
        assert!(!census.is_complete());
        IDENTITY_DECODES.with(|count| assert_eq!(count.get(), 1));
    }

    #[test]
    fn unreadable_before_sweep_is_only_observed_afterwards() {
        let dir = tempfile::tempdir().unwrap();
        let mut child = std::process::Command::new("sleep")
            .arg("5")
            .spawn()
            .unwrap();
        let pid = child.id();
        let path = dir.path().join((pid + 1).to_string());
        std::fs::create_dir(&path).unwrap();
        let stat = path.join("stat");
        // A miss for a different PID makes the earlier census inconclusive for this child too.
        std::fs::write(&stat, [0xff]).unwrap();
        let (before, _) = direct_children(dir.path(), false).unwrap().decode(0);
        let path = dir.path().join(pid.to_string());
        std::fs::create_dir(&path).unwrap();
        let stat = path.join("stat");
        std::fs::write(&stat, std::fs::read(format!("/proc/{pid}/stat")).unwrap()).unwrap();
        let (after, _) = direct_children(dir.path(), true).unwrap().decode(0);
        let mut details = SettlementDetails::default();
        let mut warnings = Vec::new();
        note_census_gaps(&before, "adoptee census before sweep", &mut warnings);
        report_adopted_survivors(
            after_sweep(Some(&before), after),
            "after sweep",
            &mut details,
            &mut warnings,
        );
        details.finish(&mut warnings);
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(before.children.is_empty() && !before.is_complete());
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("inspection incomplete")),
            "{warnings:?}"
        );
        assert!(
            warnings.iter().any(|warning| warning
                .starts_with(&format!("survivor observed after sweep: pid={pid} "))),
            "{warnings:?}"
        );
        assert!(
            warnings
                .iter()
                .all(|warning| !warning.contains("newly adopted")),
            "{warnings:?}"
        );
    }

    #[test]
    fn missing_pre_signal_identity_is_incomplete_even_on_failed_signal() {
        let mut report = SweepReport::default();
        report.record(None, false, 10);
        let mut warnings = Vec::new();
        report.finish(&mut warnings);
        assert!(warnings.iter().any(
            |warning| warning.contains("SIGKILL succeeded for 0 target(s) out of 1 attempted")
        ));
        assert!(warnings.iter().any(
            |warning| warning.contains("inspection incomplete for 1 pre-signal observation(s)")
        ));
    }

    #[test]
    fn exited_census_sample_is_not_counted_as_live_signal() {
        let dir = tempfile::tempdir().unwrap();
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !crate::store::proc_stat(pid).is_some_and(|stat| stat.exited()) {
            assert!(Instant::now() < deadline, "child {pid} did not exit");
            std::thread::sleep(Duration::from_millis(5));
        }
        let path = dir.path().join(pid.to_string());
        std::fs::create_dir(&path).unwrap();
        std::fs::write(
            path.join("stat"),
            std::fs::read(format!("/proc/{pid}/stat")).unwrap(),
        )
        .unwrap();
        let mut selection = direct_children(dir.path(), false).unwrap();
        // Reap after sampling. This fixture has no supervisor reap tick.
        child.wait().unwrap();
        let [target] = selection.children.as_mut_slice() else {
            panic!("expected one selected zombie")
        };
        target.signalled = Some(true);
        let (_, sweep) = selection.decode(pid);
        let mut warnings = Vec::new();
        sweep.finish(&mut warnings);
        assert!(
            warnings[0].contains("observed 0 live outside the harness group"),
            "{warnings:?}"
        );
        assert!(
            warnings[0].contains("1 already-exited adoptee(s). SIGKILL succeeded for 1 target(s)"),
            "{warnings:?}"
        );
    }
}

#[cfg(test)]
mod strict_model_tests {
    use super::*;

    fn strict(model: &str, pats: &[&str]) -> RunRequest {
        RunRequest {
            harness: "claude".into(),
            model: Some(model.into()),
            strict_model: true,
            expected_served: pats.iter().map(|p| p.to_string()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn glob_star_only() {
        assert!(glob_match("claude-haiku-*", "claude-haiku-5-5"));
        assert!(glob_match("claude-haiku-*", "claude-haiku-"));
        assert!(!glob_match("claude-haiku-*", "claude-sonnet-5"));
        assert!(glob_match("exact", "exact"));
        assert!(!glob_match("exact", "exactly"));
        assert!(glob_match("*-5-*", "claude-haiku-5-5"));
        assert!(glob_match("a*b*c", "abc"));
        assert!(!glob_match("ab*ba", "aba"));
        assert!(glob_match("*", ""));
    }

    #[test]
    fn mismatch_rules() {
        let r = strict("haiku", &["claude-haiku-*"]);
        assert_eq!(strict_model_mismatch(&r, Some("claude-haiku-5-5")), None);
        let m = strict_model_mismatch(&r, Some("claude-opus-5-5")).unwrap();
        assert!(
            m.contains("haiku") && m.contains("claude-opus-5-5") && m.contains("claude-haiku-*")
        );
        assert!(strict_model_mismatch(&r, None)
            .unwrap()
            .contains("no served model"));
        let off = RunRequest {
            strict_model: false,
            ..r
        };
        assert_eq!(strict_model_mismatch(&off, None), None);
    }

    #[test]
    fn served_divergence_warns_without_strict() {
        let strict_req = strict("haiku", &["claude-haiku-*"]);
        let r = RunRequest {
            strict_model: false,
            ..strict_req.clone()
        };
        assert_eq!(served_model_divergence(&r, Some("claude-haiku-5-5")), None);
        let w = served_model_divergence(&r, Some("claude-sonnet-5-5")).unwrap();
        assert!(
            w.contains("haiku") && w.contains("claude-sonnet-5-5") && w.contains("--strict-model"),
            "{w}"
        );
        // Unknown served model: nothing to compare, no warning (strict mode reports it).
        assert_eq!(served_model_divergence(&r, None), None);
        // Strict mode fails instead (strict_model_mismatch), so no duplicate warning.
        assert_eq!(
            served_model_divergence(&strict_req, Some("claude-sonnet-5-5")),
            None
        );
        // No expectation (no model requested): nothing to compare.
        let none = RunRequest {
            expected_served: Vec::new(),
            ..r
        };
        assert_eq!(
            served_model_divergence(&none, Some("claude-sonnet-5-5")),
            None
        );
    }

    #[test]
    fn refusal_rules() {
        let mut r = strict("gpt-5", &["gpt-5"]);
        r.harness = "codex".into();
        let m = strict_model_refusal(&r, Support::Unsupported).unwrap();
        assert!(m.starts_with(
            "codex does not report the served model; --strict-model cannot be honored"
        ));
        assert_eq!(strict_model_refusal(&r, Support::Supported), None);
        r.expected_served.clear();
        assert!(strict_model_refusal(&r, Support::Supported)
            .unwrap()
            .contains("-m"));
    }
}

#[cfg(test)]
mod credential_recording_tests {
    use super::*;

    #[test]
    fn notice_cannot_release_a_credential_prefix_between_text_deltas() {
        // Exact provider chunk boundaries cannot be forced on a free native CLI;
        // drive its normalized events into the real recorder and real run files.
        let temp = tempfile::tempdir().unwrap();
        let store = crate::store::RunStore::at(temp.path().join("runs"));
        let req = RunRequest {
            harness: "unit".into(),
            extra_args: vec![
                "--header".into(),
                "X-Credential: DistinctHeaderCanary123".into(),
            ],
            ..Default::default()
        };
        let handle = store.create(&req).unwrap();
        let mut rec = new_recorder(
            &handle,
            &req,
            &ExecOptions::default(),
            &now_rfc3339(),
            false,
        );
        rec.emit(
            EventKind::TextDelta {
                text: "DistinctHeader".into(),
            },
            Some(1),
        )
        .unwrap();
        rec.emit(
            EventKind::Notice {
                text: "progress".into(),
            },
            None,
        )
        .unwrap();
        rec.emit(
            EventKind::TextDelta {
                text: "Canary123".into(),
            },
            Some(2),
        )
        .unwrap();
        rec.emit(EventKind::TurnCompleted {}, Some(3)).unwrap();
        let text = std::fs::read_to_string(handle.dir.join("events.ndjson")).unwrap();
        assert!(!text.contains("DistinctHeader") && !text.contains("Canary123"));
        assert!(text.contains("progress") && text.contains("<redacted>"));
        for line in text.lines() {
            serde_json::from_str::<Event>(line).unwrap();
        }
    }
}

#[cfg(test)]
mod served_model_tests {
    use super::*;

    #[test]
    fn codex_rollout_uses_last_native_turn_context_not_requested_or_session_meta() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollout.jsonl");
        let capture = include_str!("../../../fixtures/served-model/codex-rollout.jsonl");
        std::fs::write(&path, capture).unwrap();
        assert_eq!(
            codex_rollout_evidence(&path, None).unwrap().0.as_deref(),
            Some("gpt-6-luna")
        );
        // Constructed continuation: a later turn supersedes the captured selection.
        std::fs::write(
            &path,
            format!(
                "{capture}{{\"type\":\"turn_context\",\"payload\":{{\"model\":\"next-model\"}}}}\n"
            ),
        )
        .unwrap();
        assert_eq!(
            codex_rollout_evidence(&path, None).unwrap().0.as_deref(),
            Some("next-model")
        );
        std::fs::write(
            &path,
            "{\"type\":\"session_meta\",\"payload\":{\"model\":\"settings-only\"}}\n",
        )
        .unwrap();
        assert!(codex_rollout_evidence(&path, None).unwrap().0.is_none());
    }

    #[test]
    fn unreadable_or_partial_rollouts_never_return_a_stale_selection() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing");
        assert!(codex_rollout_evidence(&path, None).is_err());
        std::fs::write(
            &path,
            "{\"type\":\"turn_context\",\"payload\":{\"model\":\"old\"}}\n{",
        )
        .unwrap();
        assert!(codex_rollout_evidence(&path, None).is_err());
    }

    #[test]
    fn codex_exec_context_requires_a_fresh_completed_turn_with_matching_totals() {
        // Reduced native shapes let us isolate mismatches we cannot request from Codex.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollout.jsonl");
        let start = r#"{"timestamp":"2026-12-11T14:00:01.000Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn","model_context_window":100}}"#;
        let earlier = r#"{"type":"token_usage_record","payload":{"thread_id":"thread","turn_id":"turn","usage":{"input_tokens":9,"output_tokens":1},"turn_token_usage":{"input_tokens":9,"output_tokens":1}}}"#;
        let last = r#"{"type":"token_usage_record","payload":{"thread_id":"thread","turn_id":"turn","response_id":"last","usage":{"input_tokens":12,"output_tokens":2,"cached_input_tokens":5},"turn_token_usage":{"input_tokens":21,"output_tokens":3,"cached_input_tokens":5}}}"#;
        let complete =
            r#"{"type":"event_msg","payload":{"type":"task_complete","turn_id":"turn"}}"#;
        let mut receipt = CodexExecReceipt {
            home: dir.path().into(),
            started_at: "2026-12-11T14:00:00.000Z".into(),
            finished_at: "2026-12-11T14:00:05.000Z".into(),
            usage: Usage {
                input_tokens: Some(16),
                output_tokens: Some(3),
                cache_read_tokens: Some(5),
                ..Default::default()
            },
        };
        let read = |thread: &str, receipt: &CodexExecReceipt| {
            codex_rollout_evidence(&path, Some((thread, receipt)))
                .unwrap()
                .1
        };
        std::fs::write(&path, [start, earlier, last, complete].join("\n")).unwrap();
        let observation = read("thread", &receipt).unwrap();
        assert_eq!(observation.input_tokens, 12);
        assert_eq!(observation.request_id.as_deref(), Some("last"));
        let offset_start = start.replace("14:00:01.000Z", "06:00:01-08:00");
        std::fs::write(
            &path,
            [offset_start.as_str(), earlier, last, complete].join("\n"),
        )
        .unwrap();
        assert_eq!(read("thread", &receipt), Some(observation));
        let invalid_start = start.replace("14:00:01.000Z", "invalid");
        std::fs::write(
            &path,
            [invalid_start.as_str(), earlier, last, complete].join("\n"),
        )
        .unwrap();
        assert!(read("thread", &receipt).is_none());
        std::fs::write(&path, [start, earlier, last, complete].join("\n")).unwrap();
        assert!(read("another-thread", &receipt).is_none());
        receipt.usage.input_tokens = Some(17);
        assert!(read("thread", &receipt).is_none());
        receipt.usage.input_tokens = Some(16);
        std::fs::write(&path, [start, earlier, last].join("\n")).unwrap();
        assert!(read("thread", &receipt).is_none());
        std::fs::write(&path, [start, earlier, last, complete].join("\n")).unwrap();
        receipt.started_at = "2026-12-11T14:00:02.000Z".into();
        assert!(read("thread", &receipt).is_none());
    }

    #[test]
    fn absent_served_identity_has_a_capability_and_observation_reason() {
        assert_eq!(
            served_model_unverified("claude", Support::Supported, None, None),
            "harness reported no served model for this run"
        );
        assert!(
            served_model_unverified("custom", Support::Unsupported, None, None)
                .contains("does not support")
        );
        assert!(
            served_model_unverified("custom", Support::Unverified, None, None)
                .contains("is unverified")
        );
        assert!(served_model_unverified(
            "codex",
            Support::Unsupported,
            None,
            Some("native rollout is unreadable")
        )
        .contains("rollout is unreadable"));
        assert!(
            served_model_unverified("agy", Support::Unverified, Some("native"), None)
                .contains("selected model")
        );
    }
}

#[cfg(test)]
mod child_env_tests {
    use super::*;

    #[test]
    fn git_prompt_defaults_report_only_askpass_names_that_were_present() {
        let child = child_env_from(
            [
                ("SSH_ASKPASS".into(), "/inherited".into()),
                ("GIT_TERMINAL_PROMPT".into(), "1".into()),
            ]
            .into(),
            &rhand_claude::Claude.manifest(),
            &RunRequest::default(),
            &CommandSpec::default(),
            "run",
        );
        assert!(!child.env.contains_key("SSH_ASKPASS"));
        assert!(!child.env.contains_key("GIT_ASKPASS"));
        assert_eq!(child.env["GIT_TERMINAL_PROMPT"], "0");
        assert_eq!(child.unset_applied, ["SSH_ASKPASS"]);
    }

    #[test]
    fn route_adapter_and_request_values_win_over_git_prompt_defaults() {
        let req = RunRequest {
            route: Some(rhand_core::Route {
                name: "local".into(),
                billing: Billing::Unknown,
                env_set: [("SSH_ASKPASS".into(), "/route".into())].into(),
                env_unset: vec!["SSH_ASKPASS".into()],
                note: None,
            }),
            env: [("GIT_TERMINAL_PROMPT".into(), "1".into())].into(),
            ..Default::default()
        };
        let spec = CommandSpec {
            env_set: [("GIT_ASKPASS".into(), "/adapter".into())].into(),
            ..Default::default()
        };
        let child = child_env_from(
            [
                ("SSH_ASKPASS".into(), "/inherited".into()),
                ("GIT_ASKPASS".into(), "/inherited".into()),
            ]
            .into(),
            &rhand_claude::Claude.manifest(),
            &req,
            &spec,
            "run",
        );
        assert_eq!(child.env["SSH_ASKPASS"], "/route");
        assert_eq!(child.env["GIT_ASKPASS"], "/adapter");
        assert_eq!(child.env["GIT_TERMINAL_PROMPT"], "1");
        assert_eq!(child.unset_applied, ["SSH_ASKPASS", "GIT_ASKPASS"]);
    }
}

#[cfg(test)]
mod billing_refusal_tests {
    use super::*;

    fn api_req(
        require_billing: Billing,
        route: Option<(&str, Billing, Option<&str>)>,
    ) -> RunRequest {
        RunRequest {
            harness: "api".into(),
            require_billing: Some(require_billing),
            route: route.map(|(name, billing, base_url)| {
                let mut env_set = BTreeMap::new();
                if let Some(url) = base_url {
                    env_set.insert("RHAND_API_BASE_URL".into(), url.into());
                }
                env_set.insert("RHAND_API_KEY".into(), "dummy-route-key".into());
                rhand_core::Route {
                    name: name.into(),
                    billing,
                    env_set,
                    env_unset: Vec::new(),
                    note: None,
                }
            }),
            ..Default::default()
        }
    }

    #[test]
    fn billing_refusal_allows_coding_plan_with_route_and_base_url_on_api() {
        let req = api_req(
            Billing::CodingPlan,
            Some((
                "minimax-api",
                Billing::CodingPlan,
                Some("https://api.minimax.io/anthropic"),
            )),
        );
        assert_eq!(billing_refusal(&req, &[]), None);
    }

    #[test]
    fn billing_refusal_refuses_non_metered_route_without_base_url_on_api() {
        for want in [Billing::CodingPlan, Billing::Subscription] {
            let msg = billing_refusal(&api_req(want, Some(("local", want, None))), &[])
                .expect("api non-metered route without RHAND_API_BASE_URL must refuse");
            assert!(msg.contains("RHAND_API_BASE_URL"), "{msg}");
            let blank = billing_refusal(&api_req(want, Some(("local", want, Some("  ")))), &[])
                .expect("api non-metered route with blank RHAND_API_BASE_URL must refuse");
            assert!(blank.contains("RHAND_API_BASE_URL"), "{blank}");
        }
    }

    #[test]
    fn billing_refusal_still_refuses_non_metered_without_route_on_api() {
        for want in [Billing::CodingPlan, Billing::Subscription] {
            let msg = billing_refusal(&api_req(want, None), &[])
                .expect("api without route must refuse non-metered require_billing");
            assert!(
                msg.contains("only supports metered API billing")
                    && msg.contains("RHAND_API_BASE_URL"),
                "{msg}"
            );
        }
        for want in [Billing::Payg, Billing::ApiCredits] {
            assert_eq!(billing_refusal(&api_req(want, None), &[]), None);
        }
    }

    #[test]
    fn billing_refusal_refuses_env_override_to_blank_or_default_and_missing_key() {
        let base_minimax = || {
            let mut env_set = BTreeMap::new();
            env_set.insert(
                "RHAND_API_BASE_URL".into(),
                "https://api.minimax.io/anthropic".into(),
            );
            env_set.insert("RHAND_API_KEY".into(), "dummy-minimax".into());
            RunRequest {
                harness: "api".into(),
                require_billing: Some(Billing::CodingPlan),
                route: Some(rhand_core::Route {
                    name: "minimax-api".into(),
                    billing: Billing::CodingPlan,
                    env_set,
                    env_unset: Vec::new(),
                    note: None,
                }),
                ..Default::default()
            }
        };

        // Valid minimax-api route (matching billing + custom base URL + RHAND_API_KEY) is allowed.
        assert_eq!(billing_refusal(&base_minimax(), &[]), None);

        // --env RHAND_API_BASE_URL='' overrides route base URL -> refused before spawn.
        let mut blank_override = base_minimax();
        blank_override
            .env
            .insert("RHAND_API_BASE_URL".into(), String::new());
        let msg = billing_refusal(&blank_override, &[])
            .expect("blank --env RHAND_API_BASE_URL must refuse");
        assert!(msg.contains("RHAND_API_BASE_URL"), "{msg}");

        // --env RHAND_API_BASE_URL=https://api.anthropic.com overrides route base URL -> refused.
        let mut default_override = base_minimax();
        default_override.env.insert(
            "RHAND_API_BASE_URL".into(),
            "https://api.anthropic.com".into(),
        );
        let msg = billing_refusal(&default_override, &[])
            .expect("default endpoint --env RHAND_API_BASE_URL must refuse");
        assert!(msg.contains("RHAND_API_BASE_URL"), "{msg}");

        // Route setting RHAND_API_BASE_URL to a default metered endpoint -> refused.
        let mut default_route = base_minimax();
        default_route.route.as_mut().unwrap().env_set.insert(
            "RHAND_API_BASE_URL".into(),
            "HTTPS://API.OPENAI.COM/v1/".into(),
        );
        let msg = billing_refusal(&default_route, &[])
            .expect("route with default metered endpoint must refuse");
        assert!(msg.contains("RHAND_API_BASE_URL"), "{msg}");

        // Route lacking RHAND_API_KEY -> refused so it cannot fall back to ambient metered key.
        let mut no_key = base_minimax();
        no_key
            .route
            .as_mut()
            .unwrap()
            .env_set
            .remove("RHAND_API_KEY");
        let msg = billing_refusal(&no_key, &[])
            .expect("non-metered api route lacking RHAND_API_KEY must refuse");
        assert!(msg.contains("RHAND_API_KEY"), "{msg}");

        // --env RHAND_API_KEY='' clearing the route's key -> refused.
        let mut cleared_key = base_minimax();
        cleared_key
            .env
            .insert("RHAND_API_KEY".into(), String::new());
        let msg = billing_refusal(&cleared_key, &[])
            .expect("clearing RHAND_API_KEY via --env must refuse");
        assert!(msg.contains("RHAND_API_KEY"), "{msg}");
    }

    #[test]
    fn billing_refusal_still_refuses_mismatched_route_on_api() {
        let req = api_req(
            Billing::CodingPlan,
            Some(("deepseek", Billing::Payg, Some("https://api.deepseek.com"))),
        );
        let msg = billing_refusal(&req, &[]).expect("mismatched route must be refused");
        assert!(msg.contains("deepseek") && msg.contains("payg"), "{msg}");
    }
}
