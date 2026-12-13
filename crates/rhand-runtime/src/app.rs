//! App: the frontend-agnostic facade. CLI and MCP are thin shells over this.
//!
//! Detached runs and secrets: request.json stores route `env_set` and request
//! `env` values redacted. `start_detached` spawns `__supervise <run_id>` with a
//! piped stdin, records the supervisor pid in state.json, then writes the
//! unredacted values as one JSON object (`DetachedPayload`) and closes the pipe.
//! `supervise` reads stdin to EOF (empty = no secrets). No secret touches disk.
//! A request still carrying "<redacted>" values after that settles as failed:
//! it never launches with placeholder values.

use crate::mailbox::{
    AdmitPolicy, CloseInfo, MailCode, MailError, MailFrom, Mailbox, MailboxStatus, Message,
    SendOutcome, SendRequest, To,
};
use crate::pidfd::Pidfd;
use crate::store::{
    pid_alive, Lifecycle, ProcStat, RunHandle, RunState, RunStore, StoredRequest, REDACTED,
};
use crate::supervisor::{self, ExecOptions};
use rhand_config::Config;
use rhand_core::{Failure, FailureClass, Invoker, Registry, RhandError, RunRequest, RunResult};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

const WAIT_POLL: Duration = Duration::from_millis(150);
/// Fixed payload/acknowledgement budget; cleanup has its own bounded scope-control calls.
const DETACHED_READY_TIMEOUT: Duration = Duration::from_secs(30);
/// SIGTERM -> SIGKILL grace when cancel reaps an orphaned child process group.
const ORPHAN_KILL_GRACE: Duration = Duration::from_secs(3);

/// What a detached supervisor receives on stdin (never written to disk).
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct DetachedPayload {
    /// Containing slice whose ancestor controls independent custody must retain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_parent_slice: Option<String>,
    /// Opt-in replacement bound, verified inside the new systemd user scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_limits: Option<crate::scope::ScopeLimits>,
    /// Original request, including credential-bearing argv, sent only over stdin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request: Option<RunRequest>,
    /// Unredacted `route.env_set`.
    #[serde(default)]
    pub route_env: BTreeMap<String, String>,
    /// Unredacted `RunRequest.env`.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// The caller's invoker classification (the detached supervisor has no TTYs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invoker: Option<Invoker>,
    /// Hosted mode: the launcher's host snapshot (parsed host file + E). The supervisor never
    /// re-reads the host file, so an edit after launch cannot move the run (DESIGN §2.3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<crate::host::HostSnapshot>,
}

impl DetachedPayload {
    /// The payload `start_detached` would send for this request.
    pub fn for_request(req: &RunRequest) -> DetachedPayload {
        DetachedPayload {
            scope_parent_slice: None,
            scope_limits: None,
            request: Some(req.clone()),
            route_env: req
                .route
                .as_ref()
                .map(|r| r.env_set.clone())
                .unwrap_or_default(),
            env: req.env.clone(),
            invoker: Some(supervisor::current_invoker()),
            host: crate::host::active().map(|s| (*s).clone()),
        }
    }
}
/// Install before acknowledging readiness; carry early SIGTERM/SIGINT into execute().
fn catch_early_signals(store: &RunStore, run_id: &str) -> Result<(), RhandError> {
    use tokio::signal::unix::{signal, SignalKind};
    let (mut term, mut int) = (
        signal(SignalKind::terminate())?,
        signal(SignalKind::interrupt())?,
    );
    let id = store.open(run_id)?.run_id;
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = term.recv() => {},
                _ = int.recv() => {},
            }
            supervisor::request_cancel_early(&id);
        }
    });
    Ok(())
}

/// The `DetachedPayload` on stdin, read to EOF (empty or a TTY = none).
async fn read_payload() -> Result<Option<DetachedPayload>, RhandError> {
    if unsafe { libc::isatty(0) } == 1 {
        return Ok(None);
    }
    use tokio::io::AsyncReadExt;
    let mut buf = Vec::new();
    tokio::io::stdin()
        .read_to_end(&mut buf)
        .await
        .map_err(|e| RhandError::Other(format!("cannot read the secrets payload on stdin: {e}")))?;
    if buf.iter().all(u8::is_ascii_whitespace) {
        return Ok(None);
    }
    serde_json::from_slice::<DetachedPayload>(&buf)
        .map(Some)
        .map_err(|e| {
            RhandError::Parse(format!(
                "__supervise stdin is not a DetachedPayload JSON object: {e}"
            ))
        })
}

fn detached_launch_failed(
    handle: &RunHandle,
    req: &RunRequest,
    reason: String,
    mail_envelope: bool,
) -> Result<RhandError, RhandError> {
    let error = RhandError::Other(format!(
        "detached_launch_failed: {reason}; inspect {}. For --own-scope check the systemd user manager and memory-controller delegation; no fallback was launched",
        handle.supervisor_log_path().display()
    ));
    if handle.result()?.is_none() {
        let mut failure = Failure::new(
            FailureClass::InvalidRequest,
            error.to_string(),
            "supervisor",
        );
        failure.native_code = Some("detached_launch_failed".into());
        // The launcher cannot execute a hook on behalf of a supervisor that never became ready.
        let mut unlaunched = req.clone();
        unlaunched.on_settle = None;
        supervisor::settle_failed(
            handle,
            &unlaunched,
            failure,
            &ExecOptions::default(),
            mail_envelope,
        )?;
    }
    Ok(error)
}

fn snapshot_missing(why: &str) -> Failure {
    let mut f = Failure::new(
        FailureClass::ProtocolError,
        format!("detached supervisor got no host snapshot ({why}; launcher and supervisor are different rhand versions?); start the run again with the same rhand"),
        "supervisor",
    );
    f.native_code = Some("host_snapshot_missing".into());
    f
}

/// The hidden `rhand __supervise <run_id>` under `RHAND_HOST` (DESIGN §2.3, §16.6; H2S-M4).
/// Order: open the launcher's pinned store (`RHAND_RUNS_DIR`) and refuse a pin inside a
/// personal anchor; read the payload; install its snapshot and check the pin is that
/// snapshot's store, or settle `host_snapshot_missing`; only then `make_app` (config load and
/// registry validation, with the snapshot active). A missing or malformed snapshot, and a
/// guard error in `make_app`, settle the record with a terminal result. A pin that fails its
/// check is refused without touching it.
pub async fn supervise_hosted(
    run_id: &str,
    make_app: impl FnOnce() -> Result<App, String>,
) -> Result<RunResult, RhandError> {
    let store = RunStore::open_default()?;
    crate::host::check_runs_pin_anchors(store.root()).map_err(RhandError::Config)?;
    let payload = read_payload().await;
    let handle = store.open(run_id)?;
    if let Some(r) = handle.result()? {
        return Err(RhandError::Other(format!(
            "run {} is already settled ({:?})",
            handle.run_id, r.status
        )));
    }
    let StoredRequest {
        request: mut req,
        mail_envelope,
    } = handle.startup_request()?;
    req.on_settle = None;
    let mut opts = ExecOptions {
        on_event: None,
        on_created: None,
        handle_signals: true,
        invoker: None,
        reap_descendants: true,
    };
    let mut payload = match payload {
        Ok(Some(p)) => p,
        Ok(None) => {
            return supervisor::settle_failed(
                &handle,
                &req,
                snapshot_missing("empty stdin"),
                &opts,
                mail_envelope,
            )
        }
        Err(e) => {
            let why = format!("unreadable payload: {e}");
            return supervisor::settle_failed(
                &handle,
                &req,
                snapshot_missing(&why),
                &opts,
                mail_envelope,
            );
        }
    };
    opts.invoker = payload.invoker.clone();
    let Some(snapshot) = payload.host.take() else {
        return supervisor::settle_failed(
            &handle,
            &req,
            snapshot_missing("the payload has no host field"),
            &opts,
            mail_envelope,
        );
    };
    crate::host::install(snapshot);
    crate::host::check_runs_pin(store.root()).map_err(RhandError::Config)?;
    let app = match make_app() {
        Ok(app) => app,
        Err(msg) => {
            let mut f = Failure::new(FailureClass::InvalidRequest, msg, "supervisor");
            f.native_code = Some("host_guard".into());
            return supervisor::settle_failed(&handle, &req, f, &opts, mail_envelope);
        }
    };
    app.supervise_with(run_id, Some(payload)).await
}

#[derive(Clone)]
pub struct App {
    pub registry: Arc<Registry>,
    pub config: Arc<Config>,
    pub store: RunStore,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "outcome", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)] // boxing would change every match site; values are short-lived
pub enum WaitOutcome {
    Settled {
        result: RunResult,
    },
    /// The wait timed out. A wait timeout never cancels the run.
    StillRunning {
        state: RunState,
    },
}

/// What [`App::wait_mail`] returns (`rhand wait --mail`, DESIGN §5.2). A settled result
/// takes precedence over mail; mail is reported, never consumed, by the wait.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "outcome", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)] // as WaitOutcome
pub enum MailWaitOutcome {
    Settled {
        result: RunResult,
    },
    /// A listed run has unread `to: caller` mail (CLI exit 76).
    Mail {
        run_id: String,
        messages: Vec<Message>,
    },
    /// The wait timed out. It never cancels anything.
    StillRunning {
        state: RunState,
    },
}

/// `rhand inbox` without `--take`: every message in append order, plus the reader warning
/// (`journal_corrupt` or a torn tail) when there is one.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct InboxView {
    pub run_id: String,
    pub messages: Vec<Message>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    /// The journal has a `close` record: no new message is admitted.
    pub closed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub close: Option<CloseInfo>,
}

fn no_mailbox(run_id: &str, e: RhandError) -> MailError {
    MailError {
        code: MailCode::NoMailbox,
        message: format!(
            "no run '{run_id}' with a mailbox ({e}). Start one with `rhand run --mailbox ...`"
        ),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CancelOutcome {
    pub run_id: String,
    pub requested: bool,
    /// "signalled" | "too_late" (already settled) | "orphan_reaped" (supervisor
    /// dead, its child process group was killed, and the run settled cancelled)
    /// | "orphan_incomplete" (supervisor dead; rhand signalled the verified group
    /// members but live processes remain in the group; the run is NOT settled)
    /// | "abandoned_settled" (supervisor and child both gone; settled
    /// failed/harness_crash) | "not_running" | "identity_mismatch" (the live
    /// pid/pgid is not provably this run's process; nothing was signalled)
    pub outcome: String,
    /// One human-readable sentence on what happened and, for `identity_mismatch`,
    /// exactly which identity check failed and what to do.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl App {
    pub fn new(registry: Registry, config: Config, store: RunStore) -> App {
        App {
            registry: Arc::new(registry),
            config: Arc::new(config),
            store,
        }
    }

    /// Run in-process to completion.
    pub async fn run(&self, req: RunRequest, opts: ExecOptions) -> Result<RunResult, RhandError> {
        self.run_with_mail_envelope(req, opts, false).await
    }

    /// Run in-process, optionally enabling the attribution header for this mailbox.
    pub async fn run_with_mail_envelope(
        &self,
        req: RunRequest,
        opts: ExecOptions,
        mail_envelope: bool,
    ) -> Result<RunResult, RhandError> {
        let advice = self.report_request_resume(&req);
        self.run_with_advice(req, opts, mail_envelope, advice).await
    }

    pub async fn run_with_advice(
        &self,
        mut req: RunRequest,
        opts: ExecOptions,
        mail_envelope: bool,
        advice: crate::resume_policy::ResumeAdvice,
    ) -> Result<RunResult, RhandError> {
        advice.authorize(&mut req)?;
        let harness = self.registry.get(&req.harness)?;
        req.tags
            .extend(crate::host::run_tags(harness.as_ref(), &req));
        let scrub =
            crate::redact::Scrubber::for_config_request(&req, harness.as_ref(), &self.config)?;
        let handle = self
            .store
            .create_priced(&req, &scrub, &self.config.prices, mail_envelope)?;
        if let Some(on_created) = &opts.on_created {
            on_created(&handle);
        }
        crate::resume_policy::retain(self, &handle, &req, &scrub, advice);
        supervisor::execute_scrubbed(harness, &handle, &req, opts, scrub, mail_envelope).await
    }

    /// Create the run dir (request.json redacted). Does not spawn.
    /// `start_detached` = this + spawn + stdin payload; tests call this then
    /// `supervise_with(run_id, DetachedPayload::for_request(..))`.
    pub fn prepare_detached(&self, req: &RunRequest) -> Result<RunHandle, RhandError> {
        let advice = self.report_request_resume(req);
        let mut req = req.clone();
        advice.authorize(&mut req)?;
        self.prepare_detached_run(&req, false, advice)
    }

    fn prepare_detached_run(
        &self,
        req: &RunRequest,
        mail_envelope: bool,
        advice: crate::resume_policy::ResumeAdvice,
    ) -> Result<RunHandle, RhandError> {
        let harness = self.registry.get(&req.harness)?;
        let mut tagged = req.clone();
        tagged
            .tags
            .extend(crate::host::run_tags(harness.as_ref(), req));
        let scrub =
            crate::redact::Scrubber::for_config_request(&tagged, harness.as_ref(), &self.config)?;
        let handle =
            self.store
                .create_priced(&tagged, &scrub, &self.config.prices, mail_envelope)?;
        crate::resume_policy::retain(self, &handle, &tagged, &scrub, advice);
        Ok(handle)
    }

    /// Create the run, then spawn `<current_exe> __supervise <run_id>` detached
    /// (setsid, stdout/stderr to supervisor.log, secrets on the stdin pipe) and
    /// return after the supervisor installs signal handlers and records verified custody.
    pub fn start_detached(&self, req: RunRequest) -> Result<RunHandle, RhandError> {
        self.start_detached_in_scope(req, None)
    }

    /// Explicit own-scope launch. None preserves the caller's cgroup.
    pub fn start_detached_in_scope(
        &self,
        req: RunRequest,
        limits: Option<crate::scope::ScopeLimits>,
    ) -> Result<RunHandle, RhandError> {
        self.start_detached_with_mail_envelope(req, limits, false)
    }

    /// Detached launch with optional independent custody and mailbox attribution.
    pub fn start_detached_with_mail_envelope(
        &self,
        req: RunRequest,
        limits: Option<crate::scope::ScopeLimits>,
        mail_envelope: bool,
    ) -> Result<RunHandle, RhandError> {
        let advice = self.report_request_resume(&req);
        self.start_detached_with_advice(req, limits, mail_envelope, advice)
    }

    pub fn start_detached_with_advice(
        &self,
        req: RunRequest,
        limits: Option<crate::scope::ScopeLimits>,
        mail_envelope: bool,
        advice: crate::resume_policy::ResumeAdvice,
    ) -> Result<RunHandle, RhandError> {
        self.start_detached_using(
            req,
            limits,
            mail_envelope,
            advice,
            || std::env::current_exe().map_err(RhandError::from),
            DETACHED_READY_TIMEOUT,
        )
    }

    /// Shared launch path; the executable resolver also lets process tests use a stalled entrypoint.
    fn start_detached_using(
        &self,
        mut req: RunRequest,
        limits: Option<crate::scope::ScopeLimits>,
        mail_envelope: bool,
        advice: crate::resume_policy::ResumeAdvice,
        supervisor_exe: impl FnOnce() -> Result<std::path::PathBuf, RhandError>,
        readiness_timeout: Duration,
    ) -> Result<RunHandle, RhandError> {
        advice.authorize(&mut req)?;
        if limits.is_some_and(|l| l.memory_max_bytes == 0) {
            return Err(crate::scope::refusal("memory bound must be positive"));
        }
        let parent_slice = limits.map(|_| crate::scope::parent_slice()).transpose()?;
        let handle = self.prepare_detached_run(&req, mail_envelope, advice)?;
        let deadline = Instant::now() + readiness_timeout;
        let mut child = None;
        let launch = (|| -> Result<(), RhandError> {
            let mut payload = DetachedPayload::for_request(&req);
            payload.scope_limits = limits;
            payload.scope_parent_slice = parent_slice;
            let payload = serde_json::to_vec(&payload)?;
            let exe = supervisor_exe()?;
            let log_path = handle.supervisor_log_path();
            let log = crate::store::create_private_new(&log_path).map_err(|e| {
                RhandError::Other(format!("cannot create {}: {e}", log_path.display()))
            })?;
            let mut cmd = if let Some(limits) = limits {
                let mut cmd = std::process::Command::new("systemd-run");
                cmd.args([
                    "--user",
                    "--scope",
                    "--slice-inherit",
                    "--quiet",
                    "--collect",
                    "--expand-environment=no",
                ])
                .arg(format!("--unit=rhand-{}", handle.run_id))
                .arg(format!("--property=MemoryMax={}", limits.memory_max_bytes))
                .arg(format!(
                    "--property=MemorySwapMax={}",
                    limits.memory_swap_max_bytes
                ))
                .arg("--property=OOMPolicy=stop")
                .arg("--")
                .arg(exe);
                cmd
            } else {
                std::process::Command::new(exe)
            };
            cmd.args(["__supervise", &handle.run_id])
                // The detached supervisor must open the same store this App uses.
                .env("RHAND_RUNS_DIR", self.store.root())
                .stdin(std::process::Stdio::piped())
                .stdout(log.try_clone()?)
                .stderr(log);
            unsafe {
                use std::os::unix::process::CommandExt;
                cmd.pre_exec(|| {
                    if libc::setsid() < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            child = Some(cmd.spawn()?);
            let child = child.as_mut().expect("spawned child");
            // The child is blocked on stdin; only the supervisor's later acknowledgement
            // establishes its final identity (systemd-run may exec or wait for a supervisor).
            let mut state = handle.state()?;
            state.pid = Some(child.id());
            state.pid_start = crate::store::proc_start_time(child.id());
            state.boot_id = crate::store::boot_id();
            state.custody = Some(crate::scope::Custody {
                mode: if limits.is_some() {
                    "independent"
                } else {
                    "inherited"
                }
                .into(),
                ready: false,
                cgroup: None,
                memory_max_bytes: None,
                memory_swap_max_bytes: None,
            });
            handle.write_state(&state)?;
            {
                use std::io::Write;
                use std::os::fd::AsRawFd;
                let mut stdin = child.stdin.take().expect("stdin was piped");
                let flags = unsafe { libc::fcntl(stdin.as_raw_fd(), libc::F_GETFL) };
                if flags < 0
                    || unsafe {
                        libc::fcntl(stdin.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK)
                    } < 0
                {
                    return Err(std::io::Error::last_os_error().into());
                }
                let mut left = payload.as_slice();
                while !left.is_empty() {
                    if Instant::now() >= deadline {
                        return Err(RhandError::Other("readiness deadline exceeded during payload handoff (30s in normal launches)".into()));
                    }
                    match stdin.write(left) {
                        Ok(0) => {
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::WriteZero,
                                "detached payload pipe made no progress",
                            )
                            .into())
                        }
                        Ok(n) => left = &left[n..],
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(10))
                        }
                        Err(e) => return Err(e.into()),
                    }
                }
            } // EOF hands control to the supervisor.
            loop {
                if Instant::now() >= deadline {
                    return Err(RhandError::Other("readiness deadline exceeded waiting for supervisor acknowledgement (30s in normal launches)".into()));
                }
                if handle.state()?.custody.is_some_and(|c| c.ready) {
                    return Ok(());
                }
                if let Some(exit) = child.try_wait()? {
                    // A fast run may acknowledge and settle between the state read and wait.
                    if handle.state()?.custody.is_some_and(|c| c.ready) {
                        return Ok(());
                    }
                    return Err(RhandError::Other(format!(
                        "supervisor launcher exited {exit} before readiness"
                    )));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        })();
        if let Err(error) = launch {
            let mut reason = error.to_string();
            if let Some(mut child) = child {
                let stop = child.kill();
                let reaped = child.wait();
                reason.push_str(&format!("; launcher stop: {stop:?}; reap: {reaped:?}"));
            }
            if limits.is_some() {
                if let Err(error) = crate::scope::stop(&handle.run_id) {
                    reason.push_str(&format!("; independent scope cleanup failed: {error}"));
                }
            }
            return Err(detached_launch_failed(
                &handle,
                &req,
                reason,
                mail_envelope,
            )?);
        }
        let mut child = child.expect("successful launch has a child");
        // Reap it if this process outlives it (MCP server), so pid liveness stays truthful.
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(handle)
    }

    /// Entry point for the hidden `rhand __supervise <run_id>` subcommand: reads
    /// the `DetachedPayload` from stdin to EOF (empty or a TTY = none).
    pub async fn supervise(&self, run_id: &str) -> Result<RunResult, RhandError> {
        let payload = read_payload().await?;
        self.supervise_with(run_id, payload).await
    }

    /// `supervise` with the payload already in hand (tests, embedders).
    pub async fn supervise_with(
        &self,
        run_id: &str,
        payload: Option<DetachedPayload>,
    ) -> Result<RunResult, RhandError> {
        catch_early_signals(&self.store, run_id)?;
        let handle = self.store.open(run_id)?;
        if let Some(r) = handle.result()? {
            return Err(RhandError::Other(format!(
                "run {} is already settled ({:?})",
                handle.run_id, r.status
            )));
        }
        let StoredRequest {
            request: mut req,
            mail_envelope,
        } = handle.startup_request()?;
        let mut payload = payload.unwrap_or_default();
        // Only the launcher's stdin payload authorizes executing its original command.
        req.on_settle = None;
        let custody = match crate::scope::observe(
            &handle,
            payload.scope_limits,
            payload.scope_parent_slice.as_deref(),
        ) {
            Ok(custody) => custody,
            Err(e) => {
                let mut failure =
                    Failure::new(FailureClass::InvalidRequest, e.to_string(), "supervisor");
                failure.native_code = Some("detached_launch_failed".into());
                return supervisor::settle_failed(
                    &handle,
                    &req,
                    failure,
                    &ExecOptions::default(),
                    mail_envelope,
                );
            }
        };
        let mut state = handle.state()?;
        state.pid = Some(std::process::id());
        state.pid_start = crate::store::proc_start_time(std::process::id());
        state.boot_id = crate::store::boot_id();
        if state.pid_start.is_none() || state.boot_id.is_none() {
            return Err(detached_launch_failed(&handle, &req,
                "cannot verify supervisor start-time/boot identity; make /proc process identity and boot_id readable before detaching".into(), mail_envelope)?);
        }
        state.custody = Some(custody);
        handle.write_state(&state)?;
        let opts = ExecOptions {
            on_event: None,
            on_created: None,
            handle_signals: true,
            invoker: payload.invoker.clone(),
            reap_descendants: true,
        };
        // A ready supervisor notifies even when the subsequent host check refuses the run.
        if let Some(original) = payload.request.take() {
            req = original;
        }
        // Hosted: install the launcher's snapshot before any check that depends on it. The
        // store stays the one this App opened (the launcher's RHAND_RUNS_DIR pin).
        match payload.host.take() {
            Some(snapshot) => crate::host::install(snapshot),
            None if std::env::var_os(crate::host::HOST_VAR).is_some_and(|v| !v.is_empty())
                && crate::host::active().is_none() =>
            {
                let mut f = Failure::new(
                    FailureClass::ProtocolError,
                    "detached supervisor got no host snapshot (launcher and supervisor are different rhand versions?); start the run again with the same rhand",
                    "supervisor",
                );
                f.native_code = Some("host_snapshot_missing".into());
                return supervisor::settle_failed(&handle, &req, f, &opts, mail_envelope);
            }
            None => {}
        }
        if let Some(route) = req.route.as_mut() {
            route.env_set.extend(payload.route_env);
        }
        req.env.extend(payload.env);
        let route_left = req.route.iter().flat_map(|r| r.env_set.iter());
        let left: Vec<&String> = route_left
            .chain(req.env.iter())
            .filter(|(_, v)| v.contains(REDACTED))
            .map(|(k, _)| k)
            .collect();
        let missing_argv =
            req.extra_args.iter().any(|a| a.contains(REDACTED)) || req.prompt.contains(REDACTED);
        if !left.is_empty() || missing_argv {
            let names = left
                .iter()
                .map(|k| k.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            let f = Failure::new(
                FailureClass::InvalidRequest,
                format!(
                    "request credentials (env: {names}, or native arguments/prompt) are redacted on disk and were not handed to this supervisor on stdin \
                     (secrets never touch disk). Start the run again with `rhand run --detach`."
                ),
                "supervisor",
            );
            return supervisor::settle_failed(&handle, &req, f, &opts, mail_envelope);
        }
        let harness = match self.registry.get(&req.harness) {
            Ok(h) => h,
            Err(e) => {
                let f = Failure::new(FailureClass::HarnessMissing, e.to_string(), "supervisor");
                return supervisor::settle_failed(&handle, &req, f, &opts, mail_envelope);
            }
        };
        let scrub =
            crate::redact::Scrubber::for_config_request(&req, harness.as_ref(), &self.config)?;
        supervisor::execute_scrubbed(harness, &handle, &req, opts, scrub, mail_envelope).await
    }

    pub fn adopt(
        &self,
        run_id: &str,
        reason: Option<&str>,
    ) -> Result<crate::store::AdoptionClaim, RhandError> {
        let adopter = crate::ledger::current_caller().ok_or_else(|| RhandError::Config(
            "adopt could not detect an adopter session; run it with your native session identity in CLAUDE_CODE_SESSION_ID, CODEX_SESSION_ID, CODEX_THREAD_ID, MUSE_SESSION_ID or MUSE_THREAD_ID.".into()
        ))?;
        self.store.open(run_id)?.adopt(adopter, reason)
    }

    pub fn status(&self, run_id: &str) -> Result<RunState, RhandError> {
        let handle = self.store.open(run_id)?;
        let mut state = self.status_for(&handle)?;
        handle.project_adoptions(&mut state)?;
        Ok(state)
    }

    fn status_for(&self, handle: &RunHandle) -> Result<RunState, RhandError> {
        let result = self.read_result(handle)?;
        let mut state = Self::project_session_id(handle, handle.state()?, result)?;
        state.mailbox = match Mailbox::open(handle) {
            Ok(mb) => Some(
                mb.read()?
                    .close
                    .map_or(MailboxStatus::Open, MailboxStatus::Closed),
            ),
            Err(e) if e.code == MailCode::NoMailbox => None,
            Err(e) => return Err(e.into()),
        };
        Ok(state)
    }

    fn project_session_id(
        handle: &RunHandle,
        mut state: RunState,
        result: Option<RunResult>,
    ) -> Result<RunState, RhandError> {
        state.context = result
            .as_ref()
            .and_then(|r| r.context.clone())
            .or(state.context);
        state.native_session_id = result
            .and_then(|result| result.native_session_id)
            .or(state.native_session_id);
        if state.native_session_id.is_none() {
            state.native_session_id = handle.native_session_id()?;
        }
        Ok(state)
    }

    pub fn result(&self, run_id: &str) -> Result<Option<RunResult>, RhandError> {
        self.read_result(&self.store.open(run_id)?)
    }

    /// Newest first; recover only the runs included in the requested page.
    pub fn runs(&self, limit: usize) -> Result<Vec<RunState>, RhandError> {
        self.runs_filtered(limit, None, &[])
    }

    pub fn runs_filtered(
        &self,
        limit: usize,
        cwd: Option<&std::path::Path>,
        tags: &[(String, String)],
    ) -> Result<Vec<RunState>, RhandError> {
        self.runs_query(&crate::store::RunFilter {
            limit,
            cwd: cwd.map(std::path::Path::to_path_buf),
            tags: tags.to_vec(),
            ..Default::default()
        })
    }

    pub fn runs_query(
        &self,
        filter: &crate::store::RunFilter,
    ) -> Result<Vec<RunState>, RhandError> {
        self.store
            .query(filter)?
            .into_iter()
            .map(|selected| {
                if filter.mine.is_none() {
                    return self.status(&selected.run_id);
                }
                let handle = self.store.open(&selected.run_id)?;
                let mut state = self.status_for(&handle)?;
                // Keep the same claim snapshot used to decide membership in the page.
                state.adopted_by = selected.adopted_by;
                state.adoptions = selected.adoptions;
                Ok(state)
            })
            .collect()
    }

    fn read_result(&self, handle: &RunHandle) -> Result<Option<RunResult>, RhandError> {
        if let Some(result) = handle.result()? {
            return Ok(Some(result));
        }
        if handle.abandoned_state()?.is_some() {
            let req = handle.request()?;
            let harness = self.registry.get(&req.harness).ok();
            return supervisor::settle_abandoned(handle, &req, harness.as_deref());
        }
        // Another reader may have published while abandoned_state read the state.
        handle.result()
    }

    /// Wait for settlement. `None` timeout = wait forever. Unknown runs whose
    /// child is still alive (orphaned) return StillRunning immediately; unknown
    /// runs whose child is gone too are settled failed/harness_crash.
    pub async fn wait(
        &self,
        run_id: &str,
        timeout: Option<Duration>,
    ) -> Result<WaitOutcome, RhandError> {
        let handle = self.store.open(run_id)?;
        let deadline = timeout.map(|t| Instant::now() + t);
        loop {
            if let Some(result) = self.read_result(&handle)? {
                return Ok(WaitOutcome::Settled { result });
            }
            let state = handle.state()?;
            if state.state == Lifecycle::Unknown || deadline.is_some_and(|d| Instant::now() >= d) {
                let state = Self::project_session_id(&handle, state, None)?;
                return Ok(WaitOutcome::StillRunning { state });
            }
            tokio::time::sleep(WAIT_POLL).await;
        }
    }

    // ---- mailbox (DESIGN §4-§6; thin shells for L5's CLI and MCP) ----

    fn mailbox(&self, run_id: &str) -> Result<(Mailbox, RunRequest), MailError> {
        let handle = self.store.open(run_id).map_err(|e| no_mailbox(run_id, e))?;
        let req = handle.request().map_err(|e| no_mailbox(run_id, e))?;
        let resume_supported = self
            .registry
            .get(&req.harness)
            .is_ok_and(|h| h.manifest().capabilities.resume == rhand_core::Support::Supported);
        Ok((Mailbox::open_with_resume(&handle, resume_supported)?, req))
    }

    /// The target-specific admission inputs: the target harness's held caps (until the
    /// journal's `open` record exists), the claude slash refusal for agent mail (§8c), and
    /// the caller's target-authority check (MCP, §7.2).
    fn admit_policy<'a>(
        &self,
        req: &RunRequest,
        to: To,
        authority: Option<&'a dyn Fn() -> Result<(), String>>,
    ) -> AdmitPolicy<'a> {
        AdmitPolicy {
            caps: self
                .registry
                .get(&req.harness)
                .ok()
                .and_then(|h| h.held_caps()),
            refuse_leading_slash: to == To::Agent && req.harness == "claude",
            authority,
        }
    }

    /// `rhand send`: put a message in `run_id`'s mailbox (`to: agent`), or, for `to: caller`,
    /// in the sender's own run (`run_id` = the sender's `RHAND_RUN_ID`).
    pub fn send(
        &self,
        run_id: &str,
        send: &SendRequest,
        authority: Option<&dyn Fn() -> Result<(), String>>,
    ) -> Result<SendOutcome, MailError> {
        let (mut mb, req) = self.mailbox(run_id)?;
        let policy = self.admit_policy(&req, send.to, authority);
        mb.send(send, &policy)
    }

    /// `rhand inbox <run>`: list both directions with their states.
    pub fn inbox(&self, run_id: &str) -> Result<InboxView, MailError> {
        let (mb, _) = self.mailbox(run_id)?;
        let fold = mb.read()?;
        Ok(InboxView {
            run_id: mb.handle().run_id.clone(),
            warning: fold.reader_warning(),
            closed: fold.is_closed(),
            close: fold.close,
            messages: fold.messages,
        })
    }

    /// `rhand inbox <run> --take`: mark pending caller mail consumed (`pull`) and return it.
    pub fn take_caller_mail(&self, run_id: &str) -> Result<Vec<Message>, MailError> {
        self.mailbox(run_id)?.0.take()
    }

    /// `rhand inbox <run> --cancel <msg>`: only while `pending`.
    pub fn cancel_message(
        &self,
        run_id: &str,
        msg_id: &str,
        from: &MailFrom,
    ) -> Result<Message, MailError> {
        self.mailbox(run_id)?.0.cancel(msg_id, from)
    }

    /// `rhand inbox <run> --steer <msg>`: re-mode a pending queued message to steer, under
    /// the same target-authority check as `send` (§7.2).
    pub fn remode_message(
        &self,
        run_id: &str,
        msg_id: &str,
        from: &MailFrom,
        authority: Option<&dyn Fn() -> Result<(), String>>,
    ) -> Result<Message, MailError> {
        let (mut mb, req) = self.mailbox(run_id)?;
        let policy = self.admit_policy(&req, To::Agent, authority);
        mb.steer(msg_id, from, &policy)
    }

    /// `rhand send --wait`: poll until the message is terminal or `timeout` passes, and
    /// return its current view (not terminal = still in flight, CLI exit 75). Never cancels.
    pub async fn wait_message(
        &self,
        run_id: &str,
        msg_id: &str,
        timeout: Option<Duration>,
    ) -> Result<Message, MailError> {
        let (mb, _) = self.mailbox(run_id)?;
        let deadline = timeout.map(|t| Instant::now() + t);
        loop {
            let m = mb.read()?.get(msg_id).cloned().ok_or_else(|| MailError {
                code: MailCode::NotFound,
                message: format!("no message {msg_id} in run {run_id}'s mailbox"),
            })?;
            if m.state.is_terminal() || deadline.is_some_and(|d| Instant::now() >= d) {
                return Ok(m);
            }
            tokio::time::sleep(WAIT_POLL).await;
        }
    }

    /// `rhand wait <ids…> --mail`: return when a listed run settles (precedence) or has unread
    /// caller mail. Abandoned runs are settled as in [`App::wait`].
    pub async fn wait_mail(
        &self,
        run_ids: &[String],
        timeout: Option<Duration>,
    ) -> Result<MailWaitOutcome, RhandError> {
        let handles: Vec<RunHandle> = run_ids
            .iter()
            .map(|id| self.store.open(id))
            .collect::<Result<_, _>>()?;
        let Some(first) = handles.first() else {
            return Err(RhandError::Other(
                "wait --mail needs at least one run id".into(),
            ));
        };
        let deadline = timeout.map(|t| Instant::now() + t);
        loop {
            for h in &handles {
                if let Some(result) = self.read_result(h)? {
                    return Ok(MailWaitOutcome::Settled { result });
                }
            }
            for h in &handles {
                if let Ok(mb) = Mailbox::open(h) {
                    let unread: Vec<Message> = mb
                        .read()
                        .map_err(RhandError::from)?
                        .unread_for_caller()
                        .into_iter()
                        .cloned()
                        .collect();
                    if !unread.is_empty() {
                        return Ok(MailWaitOutcome::Mail {
                            run_id: h.run_id.clone(),
                            messages: unread,
                        });
                    }
                }
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return Ok(MailWaitOutcome::StillRunning {
                    state: first.state()?,
                });
            }
            tokio::time::sleep(WAIT_POLL).await;
        }
    }

    /// SIGTERM the supervisor (which kills the child group and settles as Cancelled).
    /// A run supervised by this same process is cancelled in-process instead.
    /// Nothing is signalled unless the record's boot id equals this boot's and
    /// the target's start time equals the recorded one; otherwise the outcome is
    /// `identity_mismatch` with a `message` naming the failed check.
    pub fn cancel(&self, run_id: &str) -> Result<CancelOutcome, RhandError> {
        let handle = self.store.open(run_id)?;
        let id = handle.run_id.clone();
        let out = |requested: bool, outcome: &str, message: String| CancelOutcome {
            run_id: id.clone(),
            requested,
            outcome: outcome.to_string(),
            message: Some(message),
        };
        let refuse = |why: String| {
            out(
                false,
                "identity_mismatch",
                format!(
                    "{why}; nothing was signalled. The run record is left as is. If a process of \
                     this run is really still running, stop it yourself (kill <pid>)."
                ),
            )
        };
        if let Some(r) = handle.result()? {
            return Ok(out(
                false,
                "too_late",
                format!("run already settled ({:?}); nothing to cancel", r.status).to_lowercase(),
            ));
        }
        if supervisor::cancel_in_process(&handle.run_id) {
            return Ok(out(
                true,
                "signalled",
                "cancel delivered to the in-process supervisor; the run settles cancelled".into(),
            ));
        }
        let state = handle.state()?;
        let me = std::process::id();
        let live_sup = state.pid.filter(|&p| p != me && pid_alive(p));
        let live_grp = state.child_pid.filter(|&c| pgid_alive(c));
        // Start times are clock ticks since boot, so they identify a process
        // only within the boot that recorded them. Something with the recorded
        // number is alive: refuse unless the boot is provably the same.
        if live_sup.is_some() || live_grp.is_some() {
            if let Err(why) = crate::store::same_boot(&state) {
                return Ok(refuse(why));
            }
        }
        // No recorded start identity (legacy record) means a live pid cannot be
        // proven to be our supervisor; refuse instead of falling back to liveness.
        if let Some(pid) = live_sup {
            if state.pid_start.is_none() {
                return Ok(refuse(format!(
                    "supervisor pid {pid} is alive but the run recorded no start time for it, so it \
                     cannot be proven to be this run's supervisor"
                )));
            }
        }
        if let Some(pid) = live_sup {
            // Open before checking identity: the descriptor cannot follow PID reuse.
            let fd = match Pidfd::open(pid) {
                Ok(fd) => Some(fd),
                Err(e) if e.raw_os_error() == Some(libc::ESRCH) => None,
                Err(e) => {
                    return Ok(refuse(format!(
                        "pidfd_open({pid}) failed ({e}); cannot safely signal the supervisor"
                    )))
                }
            };
            if let Some(fd) = fd.filter(|_| crate::store::same_process(pid, state.pid_start)) {
                match fd.signal(libc::SIGTERM) {
                    Ok(()) => {
                        let mut st = handle.state()?;
                        if st.state != Lifecycle::Settled {
                            st.cancel_requested = true;
                            handle.write_state(&st)?;
                        }
                        return Ok(out(
                            true,
                            "signalled",
                            format!(
                                "SIGTERM sent through a pidfd to supervisor pid {pid}; it kills the harness process \
                                 group and settles the run cancelled (rhand wait {})",
                                handle.run_id
                            ),
                        ));
                    }
                    // It exited after verification: evaluate the orphaned child group below.
                    Err(e) if e.raw_os_error() == Some(libc::ESRCH) => {}
                    Err(e) => {
                        return Err(RhandError::Other(format!(
                            "cannot signal supervisor pid {pid}: {e}"
                        )))
                    }
                }
            }
        }
        match live_grp {
            // Supervisor gone, child group still alive: verify before reaping.
            Some(pgid) => {
                if let Err(why) = child_group_is_ours(pgid, &state) {
                    return Ok(refuse(why));
                }
                match reap_group(pgid, &state) {
                    Ok(n) => {
                        let req = handle.request()?;
                        let harness = self.registry.get(&req.harness).ok();
                        match supervisor::settle_orphan(&handle, &req, harness.as_deref())? {
                            Some(result) if result.status == rhand_core::Status::Cancelled => Ok(out(
                                true,
                                "orphan_reaped",
                                format!(
                                    "the supervisor was gone; rhand killed the run's harness process \
                                     group {pgid} ({n} verified member(s): SIGTERM, then SIGKILL \
                                     after {}s, each through a pidfd) and settled the run cancelled",
                                    ORPHAN_KILL_GRACE.as_secs()
                                ),
                            )),
                            // too_late adds a shared "nothing signalled" note; we did reap.
                            Some(result) => Ok(out(
                                true,
                                "not_running",
                                format!(
                                    "the orphan group was reaped, but a concurrent reader already \
                                     settled the run ({:?}); its persisted result is unchanged",
                                    result.status,
                                ).to_lowercase(),
                            )),
                            None => Ok(out(
                                true,
                                "orphan_incomplete",
                                format!(
                                    "the orphan group was reaped; settlement is deferred until \
                                     owner/group absence and the harness adapter can be verified. \
                                     The completed reap is retained for cancelled recovery; retry \
                                     with the run's original harness configuration: rhand cancel {}",
                                    handle.run_id,
                                ),
                            )),
                        }
                    }
                    Err(Reap::Refused(why)) => Ok(refuse(why)),
                    // Never claim a reap that did not complete. The run
                    // is left unsettled (recoverable); nothing is persisted as cancelled.
                    Err(Reap::Incomplete(why)) => Ok(out(
                        true,
                        "orphan_incomplete",
                        format!(
                            "the supervisor was gone and rhand signalled the run's verified \
                                 process-group members, but {why}. The run was NOT settled; stop \
                                 the listed processes yourself, then `rhand cancel {}` again",
                            handle.run_id
                        ),
                    )),
                }
            }
            // Supervisor and child both gone without a result: settle it.
            None if state.state == Lifecycle::Unknown => {
                let req = handle.request()?;
                let harness = self.registry.get(&req.harness).ok();
                match supervisor::settle_abandoned(&handle, &req, harness.as_deref())? {
                    Some(result) if result.failure.as_ref().is_some_and(|f| f.class == FailureClass::HarnessCrash) => Ok(out(
                    false,
                    "abandoned_settled",
                    "supervisor and harness were both already gone without a result; nothing \
                         was signalled and the run was settled failed/harness_crash"
                        .into(),
                    )),
                    Some(result) => Ok(out(
                        false,
                        "too_late",
                        format!("run already settled ({:?}); nothing to cancel", result.status).to_lowercase(),
                    )),
                    None => Ok(out(
                        false,
                        "not_running",
                        "settlement is deferred: owner/group absence or the harness adapter could not be verified. Retry with the run's original harness configuration".into(),
                    )),
                }
            }
            None => Ok(out(
                false,
                "not_running",
                format!(
                    "the run is {:?} with no live supervisor or harness process group; nothing \
                         was signalled",
                    state.state
                )
                .to_lowercase(),
            )),
        }
    }
}

/// May rhand signal process group `pgid` as this run's child group?
/// Same boot, and the group leader alive with exactly the recorded start time.
/// A leaderless group, a different leader, a different boot, or no recorded
/// identity (legacy run) is refused; `Err` says which.
fn child_group_is_ours(pgid: u32, state: &RunState) -> Result<(), String> {
    crate::store::same_boot(state)?;
    let Some(want) = state.child_start else {
        return Err(format!(
            "process group {pgid} is alive but the run recorded no start time for its harness \
             child, so it cannot be proven to be this run's"
        ));
    };
    match crate::store::proc_stat(pgid) {
        // A zombie leader (exited, unreaped) still pins its pid and the pgid.
        Some(st) if st.start == want && st.pgrp == pgid => Ok(()),
        Some(st) if st.start == want => Err(format!(
            "the harness child {pgid} has left its process group (now in {}), so the group's \
             remaining members cannot be proven to be this run's",
            st.pgrp
        )),
        Some(ProcStat { start: t, .. }) => Err(format!(
            "pid {pgid} is now a different process (start time {t}, recorded {want}): the pid was \
             reused"
        )),
        // Leaderless group: member timestamp ordering does not prove ownership.
        None => Err(format!(
            "process group {pgid} has no leader (the recorded harness child is gone), so its \
             remaining members cannot be proven to be this run's"
        )),
    }
}

/// Does process group `pgid` have a live (not exited) member? Zombies do not count.
fn pgid_alive(pgid: u32) -> bool {
    pgid != 0 && !crate::store::group_members(pgid).is_empty()
}

/// A process verified as a member of the run's group, held by pidfd.
struct Member {
    fd: Pidfd,
    start: u64,
}

impl Member {
    /// Still this process (pidfd), not exited, and still in `pgid`.
    fn in_group(&self, pgid: u32) -> bool {
        self.fd.signal(0).is_ok()
            && crate::store::proc_stat(self.fd.pid)
                .is_some_and(|s| s.start == self.start && s.pgrp == pgid && !s.exited())
    }
}

/// Per-member identity for the orphan reap. Add every live member of
/// `pgid` not yet held, each opened as a pidfd BEFORE its group is read, and only
/// while a member already verified (`anchor`) is provably still in the group: a
/// pgid cannot be reused while any member exists, so a process found in `pgid`
/// while the anchor is alive in it belongs to this run's group.
fn collect_members(pgid: u32, held: &mut Vec<Member>) {
    for pid in crate::store::group_members(pgid) {
        if held.iter().any(|m| m.fd.pid == pid) {
            continue;
        }
        let Ok(fd) = Pidfd::open(pid) else {
            continue; // already gone
        };
        let Some(st) = crate::store::proc_stat(pid).filter(|s| s.pgrp == pgid && !s.exited())
        else {
            continue;
        };
        if !held
            .iter()
            .any(|m| m.in_group(pgid) || m.fd.pid == pgid && m.fd.signal(0).is_ok())
        {
            return; // no live anchor: the group is no longer provably ours
        }
        held.push(Member {
            fd,
            start: st.start,
        });
    }
}

/// Kill the run's orphaned group: SIGTERM every verified member, wait up to
/// ORPHAN_KILL_GRACE, SIGKILL the verified members still alive. Every signal goes
/// through a pidfd, so it can only reach a process verified as a member (no
/// check-then-kill race with pid reuse). The leader is verified against the
/// identity first; members are verified while the leader (or another verified
/// member) still anchors the group, including members that outlive the leader.
/// `Ok(n)`: n members were signalled and the group is empty. `Err`: live
/// processes remain in the group (never verified, or not dead after SIGKILL).
fn reap_group(pgid: u32, state: &RunState) -> Result<usize, Reap> {
    let leader = Pidfd::open(pgid).map_err(|e| {
        Reap::Refused(format!(
            "pidfd_open({pgid}) failed ({e}), so the group cannot be signalled without a \
             pid-reuse race"
        ))
    })?;
    // Re-verify through the pidfd: the identity check and the kill now name the
    // same process.
    child_group_is_ours(pgid, state).map_err(Reap::Refused)?;
    let leader_start = crate::store::proc_start_time(pgid).unwrap_or_default();
    let mut held = vec![Member {
        fd: leader,
        start: leader_start,
    }];
    collect_members(pgid, &mut held);
    for m in &held {
        let _ = m.fd.signal(libc::SIGTERM);
    }
    let deadline = Instant::now() + ORPHAN_KILL_GRACE;
    while Instant::now() < deadline && pgid_alive(pgid) {
        let before = held.len();
        collect_members(pgid, &mut held);
        for m in &held[before..] {
            let _ = m.fd.signal(libc::SIGTERM);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    collect_members(pgid, &mut held);
    for m in &held {
        let _ = m.fd.signal(libc::SIGKILL);
    }
    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline && pgid_alive(pgid) {
        std::thread::sleep(Duration::from_millis(20));
    }
    let left = crate::store::group_members(pgid);
    if left.is_empty() {
        Ok(held.len())
    } else {
        Err(Reap::Incomplete(format!(
            "process(es) {left:?} are still alive in process group {pgid} and could not be \
             proven to be this run's, so they were not killed"
        )))
    }
}

/// Why `reap_group` did not empty the group.
enum Reap {
    /// Nothing was signalled (identity unprovable): `identity_mismatch`.
    Refused(String),
    /// Verified members were signalled, but live processes remain.
    Incomplete(String),
}

#[cfg(test)]
mod detached_launch_review_tests {
    use super::*;
    use rhand_core::{
        CommandSpec, Harness, HarnessManifest, HeldCaps, LaunchContext, Receipt, StreamParser,
        WireDir,
    };
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::process::Command;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn app(root: &Path) -> App {
        let mut registry = Registry::new();
        registry.register(Arc::new(rhand_claude::Claude));
        App::new(registry, Config::default(), RunStore::at(root.join("runs")))
    }

    fn request() -> RunRequest {
        RunRequest {
            harness: "claude".into(),
            prompt: "not executed".into(),
            ..Default::default()
        }
    }

    fn make_state_unreadable(handle: &RunHandle) {
        let path = handle.dir.join("state.json");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        assert_eq!(
            std::fs::read(path).unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
    }

    struct EnvelopeFixture {
        harness: rhand_generic::Generic,
        detached: Option<RunHandle>,
        faulted: AtomicBool,
    }

    impl Harness for EnvelopeFixture {
        fn manifest(&self) -> HarnessManifest {
            // The detached startup's mandatory custody read has succeeded by this point.
            if let Some(handle) = &self.detached {
                if !self.faulted.load(Ordering::Relaxed)
                    && handle.state().unwrap().custody.is_some_and(|c| c.ready)
                {
                    make_state_unreadable(handle);
                    self.faulted.store(true, Ordering::Relaxed);
                }
            }
            self.harness.manifest()
        }

        fn command(
            &self,
            req: &RunRequest,
            ctx: &LaunchContext,
        ) -> Result<CommandSpec, RhandError> {
            self.harness.command(req, ctx)
        }

        fn parser(&self, req: &RunRequest) -> Box<dyn StreamParser> {
            self.harness.parser(req)
        }

        fn held_caps(&self) -> Option<HeldCaps> {
            self.harness.held_caps()
        }

        fn held_command(
            &self,
            req: &RunRequest,
            ctx: &LaunchContext,
        ) -> Result<CommandSpec, RhandError> {
            self.harness.held_command(req, ctx)
        }

        fn held_session(
            &self,
            req: &RunRequest,
            ctx: &LaunchContext,
        ) -> Result<Box<dyn rhand_core::held::HeldSession>, RhandError> {
            self.harness.held_session(req, ctx)
        }

        fn held_receipts(&self, dir: WireDir, line: &str) -> Vec<Receipt> {
            self.harness.held_receipts(dir, line)
        }
    }

    fn envelope_fixture(
        store: RunStore,
        detached: Option<RunHandle>,
    ) -> (App, Arc<EnvelopeFixture>) {
        let script = r#"while IFS= read -r line; do
id=$(printf '%s\n' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
printf '{"got":"%s","text":"ok","frame":%s}\n{"idle":true}\n' "$id" "$line"
done"#;
        let harness = rhand_generic::Generic::from_spec(
            "r36",
            &serde_json::json!({
                "bin":"/bin/sh", "args":["-c", script], "prompt":"stdin", "output":"jsonl",
                "text_pointer":"/text", "mailbox":{"receipt_pointer":"/got", "idle_pointer":"/idle"}
            }),
        )
        .unwrap();
        let fixture = Arc::new(EnvelopeFixture {
            harness,
            detached,
            faulted: AtomicBool::new(false),
        });
        let mut registry = Registry::new();
        registry.register(fixture.clone());
        (App::new(registry, Config::default(), store), fixture)
    }

    #[test]
    fn review_r36_unreadable_recorder_state_preserves_envelope_delivery() {
        const OBSERVER_ROOT: &str = "R36_TEST_OBSERVER_ROOT";
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let req = RunRequest {
            harness: "r36".into(),
            prompt: "start".into(),
            mailbox: true,
            timeout_secs: Some(5),
            ..Default::default()
        };
        if let Some(root) = std::env::var_os(OBSERVER_ROOT) {
            let store = RunStore::at(root);
            let handle = store.open(&store.list(0).unwrap()[0].run_id).unwrap();
            let (app, fixture) = envelope_fixture(store, Some(handle.clone()));
            let result = runtime
                .block_on(
                    app.supervise_with(&handle.run_id, Some(DetachedPayload::for_request(&req))),
                )
                .unwrap();
            assert!(fixture.faulted.load(Ordering::Relaxed));
            assert_eq!(result.status, rhand_core::Status::Succeeded);
            return;
        }

        for detached in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let (app, _) = envelope_fixture(RunStore::at(root.path().join("runs")), None);
            let queue = {
                let app = app.clone();
                move |handle: &RunHandle| {
                    assert!(handle.state().unwrap().mail_envelope);
                    let send = SendRequest {
                        to: To::Agent,
                        mode: crate::mailbox::MailMode::Queue,
                        text: "queued before startup".into(),
                        key: None,
                        from: MailFrom::default(),
                    };
                    app.send(&handle.run_id, &send, None).unwrap();
                }
            };
            if detached {
                let handle = app
                    .prepare_detached_run(&req, true, Default::default())
                    .unwrap();
                queue(&handle);
                let observer = Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", "app::detached_launch_review_tests::review_r36_unreadable_recorder_state_preserves_envelope_delivery", "--nocapture"])
                    .env(OBSERVER_ROOT, app.store.root()).output().unwrap();
                assert!(observer.status.success(), "{observer:?}");
            } else {
                let opts = ExecOptions {
                    on_created: Some(Arc::new(move |handle| {
                        queue(handle);
                        make_state_unreadable(handle);
                    })),
                    ..Default::default()
                };
                let result = runtime
                    .block_on(app.run_with_mail_envelope(req.clone(), opts, true))
                    .unwrap();
                assert_eq!(result.status, rhand_core::Status::Succeeded);
            }
            let handle = handle(&app);
            assert!(
                app.status(&handle.run_id).unwrap().mail_envelope,
                "detached={detached}"
            );
            let inbox = app.inbox(&handle.run_id).unwrap();
            let message = &inbox.messages[0];
            assert_eq!(message.state, crate::mailbox::MailState::Consumed);
            let raw = std::fs::read_to_string(handle.stdout_path()).unwrap();
            let received = raw
                .lines()
                .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
                .find(|line| line["frame"]["id"] == message.id)
                .unwrap();
            let expected = format!("[rhand mail {}: sent via rhand by sender unknown; not typed by the user]\n\nqueued before startup", message.id);
            assert_eq!(received["frame"]["text"], expected, "detached={detached}");
        }
    }

    #[test]
    fn review_r36_public_execute_reads_saved_envelope_choice() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let req = RunRequest {
            harness: "r36".into(),
            prompt: "start".into(),
            mailbox: true,
            timeout_secs: Some(5),
            ..Default::default()
        };
        for case in ["opted-in", "legacy", "unreadable-state", "missing-request"] {
            let mail_envelope = case != "legacy";
            let root = tempfile::tempdir().unwrap();
            let store_root = root.path().join("runs");
            let (launcher, _) = envelope_fixture(RunStore::at(&store_root), None);
            let handle = launcher
                .prepare_detached_run(&req, mail_envelope, Default::default())
                .unwrap();
            let admitted = launcher
                .send(
                    &handle.run_id,
                    &SendRequest {
                        to: To::Agent,
                        mode: crate::mailbox::MailMode::Queue,
                        text: "queued before public execute".into(),
                        key: None,
                        from: MailFrom::default(),
                    },
                    None,
                )
                .unwrap()
                .message;
            assert_eq!(admitted.rendered_text.is_some(), mail_envelope);
            let request_path = handle.dir.join("request.json");
            let request: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&request_path).unwrap()).unwrap();
            assert_eq!(
                request
                    .get("mail_envelope")
                    .and_then(serde_json::Value::as_bool),
                mail_envelope.then_some(true)
            );
            drop(launcher);

            let store = RunStore::at(&store_root);
            let handle = store.open(&handle.run_id).unwrap();
            let (embedder, harness) = envelope_fixture(store, None);
            let initial_state = std::fs::read(handle.dir.join("state.json")).unwrap();
            let initial_mail = std::fs::read(handle.mail_path()).unwrap();
            if case == "missing-request" {
                std::fs::rename(&request_path, handle.dir.join("request.saved")).unwrap();
            }
            if case == "unreadable-state" {
                make_state_unreadable(&handle);
            }
            let outcome = runtime.block_on(crate::execute(
                harness,
                &handle,
                &req,
                ExecOptions::default(),
            ));
            if case == "missing-request" {
                assert!(outcome.unwrap_err().to_string().contains("request.json"));
                assert_eq!(
                    std::fs::read(handle.dir.join("state.json")).unwrap(),
                    initial_state
                );
                assert_eq!(std::fs::read(handle.mail_path()).unwrap(), initial_mail);
                assert!(handle.result().unwrap().is_none());
                assert!(!handle.stdin_native_path().exists());
                continue;
            }
            assert_eq!(outcome.unwrap().status, rhand_core::Status::Succeeded);
            assert_eq!(handle.state().unwrap().mail_envelope, mail_envelope);
            assert_eq!(
                embedder.inbox(&handle.run_id).unwrap().messages[0].state,
                crate::mailbox::MailState::Consumed
            );
            let raw = std::fs::read_to_string(handle.stdout_path()).unwrap();
            let received = raw
                .lines()
                .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
                .find(|line| line["frame"]["id"] == admitted.id)
                .unwrap();
            assert_eq!(
                received["frame"]["text"],
                admitted.rendered_text.as_deref().unwrap_or(&admitted.text)
            );
        }
    }

    #[test]
    fn review_r25_hook_follows_verified_readiness() {
        let Ok(case) = std::env::var("R25_READINESS_CASE") else {
            for case in ["post_ready_host", "pre_ready_host", "pre_ready_scope"] {
                let out = Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", "app::detached_launch_review_tests::review_r25_hook_follows_verified_readiness", "--nocapture"])
                    .env("R25_READINESS_CASE", case)
                    .env_remove(crate::host::HOST_VAR)
                    .stdin(std::process::Stdio::null())
                    .output().unwrap();
                assert!(out.status.success(), "{case}: {out:?}");
            }
            return;
        };
        // Each case owns a process because host state and signal handlers are process-global.
        let root = tempfile::tempdir().unwrap();
        let app = app(root.path());
        let mut req = request();
        req.cwd = Some(root.path().into());
        req.on_settle = Some("printf settled > hook-marker".into());
        let handle = app.prepare_detached(&req).unwrap();
        let mut payload = DetachedPayload::for_request(&req);
        std::env::set_var(crate::host::HOST_VAR, root.path().join("missing-host.toml"));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let result = if case == "pre_ready_host" {
            std::env::set_var("RHAND_RUNS_DIR", app.store.root());
            runtime
                .block_on(supervise_hosted(&handle.run_id, || {
                    panic!("missing snapshot must refuse before config load")
                }))
                .unwrap()
        } else {
            if case == "pre_ready_scope" {
                payload.scope_limits = Some(crate::scope::ScopeLimits {
                    memory_max_bytes: 1,
                    memory_swap_max_bytes: 0,
                });
            }
            runtime
                .block_on(app.supervise_with(&handle.run_id, Some(payload)))
                .unwrap()
        };
        assert_eq!(result.status, rhand_core::Status::Failed);
        assert_eq!(
            result.failure.unwrap().native_code.as_deref(),
            Some(if case == "pre_ready_scope" {
                "detached_launch_failed"
            } else {
                "host_snapshot_missing"
            })
        );
        let ready = case == "post_ready_host";
        assert_eq!(
            handle.state().unwrap().custody.is_some_and(|c| c.ready),
            ready
        );
        assert_eq!(root.path().join("hook-marker").exists(), ready);
        assert_eq!(handle.dir.join("on-settle.json").exists(), ready);
        if ready {
            assert_eq!(
                std::fs::read_to_string(root.path().join("hook-marker")).unwrap(),
                "settled"
            );
        }
    }

    fn script(root: &Path, body: &str) -> std::path::PathBuf {
        let path = root.join("supervisor.sh");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        path
    }

    fn handle(app: &App) -> RunHandle {
        let rows = app.store.list(0).unwrap();
        assert_eq!(rows.len(), 1);
        app.store.open(&rows[0].run_id).unwrap()
    }

    fn failed(app: &App) {
        let h = handle(app);
        assert_eq!(h.state().unwrap().state, Lifecycle::Settled);
        let result = h.result().unwrap().unwrap();
        assert_eq!(result.status, rhand_core::Status::Failed);
        assert_eq!(
            result.failure.unwrap().native_code.as_deref(),
            Some("detached_launch_failed")
        );
    }

    fn until(mut predicate: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !predicate() {
            assert!(
                Instant::now() < deadline,
                "process condition did not become true"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn deadline_case(large_payload: bool) {
        let root = tempfile::tempdir().unwrap();
        let app = app(root.path());
        // A real embedding entrypoint stalls before reading/acknowledging; no provider mock.
        let exe = script(root.path(), "kill -STOP $$; exec sleep 60");
        let worker = app.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            let mut req = request();
            if large_payload {
                req.prompt = "not executed".repeat(20_000);
            }
            tx.send(
                worker
                    .start_detached_using(
                        req,
                        None,
                        false,
                        Default::default(),
                        || Ok(exe),
                        Duration::from_millis(150),
                    )
                    .map(|_| ())
                    .map_err(|e| e.to_string()),
            )
            .unwrap();
        });
        until(|| {
            app.store
                .list(0)
                .is_ok_and(|rows| rows.first().is_some_and(|s| s.pid.is_some()))
        });
        let pid = handle(&app).state().unwrap().pid.unwrap();
        let observed = rx.recv_timeout(Duration::from_secs(2));
        // RED's external hang guard cannot count as the launcher's own deadline.
        if observed.is_err() {
            unsafe {
                libc::kill(pid as i32, libc::SIGKILL);
            }
        }
        let result = observed.unwrap_or_else(|_| rx.recv_timeout(Duration::from_secs(2)).unwrap());
        thread.join().unwrap();
        let error = result.unwrap_err();
        assert!(error.contains("readiness deadline"), "{error}");
        assert!(!pid_alive(pid), "unacknowledged supervisor survived");
        assert!(
            error.contains(if large_payload {
                "payload handoff"
            } else {
                "acknowledgement"
            }),
            "{error}"
        );
        failed(&app);
    }

    #[test]
    fn review_b1_alive_without_ack_has_a_deadline_and_is_reaped() {
        deadline_case(false);
    }

    #[test]
    fn review_b1_blocked_payload_shares_the_deadline() {
        deadline_case(true);
    }

    #[test]
    #[ignore = "requires RHAND_LIVE=1 and real systemd user scopes"]
    fn free_review_b2_launcher_death_stops_the_scope_before_settling() {
        let root = tempfile::tempdir().unwrap();
        let app = app(root.path());
        let member_file = root.path().join("scope-member");
        let exe = script(
            root.path(),
            &format!(
                "sleep 60 &\necho $! > '{}'\nexec sleep 60",
                member_file.display()
            ),
        );
        let worker = app.clone();
        let limits = crate::scope::ScopeLimits {
            memory_max_bytes: 256 * 1024 * 1024,
            memory_swap_max_bytes: 0,
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            let mut req = request();
            req.prompt = "not executed".repeat(20_000); // payload exceeds pipe capacity
            tx.send(
                worker
                    .start_detached_using(
                        req,
                        Some(limits),
                        false,
                        Default::default(),
                        || Ok(exe),
                        Duration::from_secs(3),
                    )
                    .map(|_| ())
                    .map_err(|e| e.to_string()),
            )
            .unwrap();
        });
        until(|| {
            std::fs::read_to_string(&member_file)
                .is_ok_and(|text| text.trim().parse::<u32>().is_ok())
        });
        let h = handle(&app);
        let child = h.state().unwrap().pid.unwrap();
        let member: u32 = std::fs::read_to_string(&member_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let membership = std::fs::read_to_string(format!("/proc/{member}/cgroup")).unwrap();
        let cgroup = membership
            .lines()
            .find_map(|line| line.strip_prefix("0::"))
            .unwrap();
        let procs = Path::new("/sys/fs/cgroup")
            .join(cgroup.trim_start_matches('/'))
            .join("cgroup.procs");
        assert_eq!(unsafe { libc::kill(child as i32, libc::SIGKILL) }, 0);
        let error = rx
            .recv_timeout(Duration::from_secs(10))
            .unwrap()
            .unwrap_err();
        thread.join().unwrap();
        let survived = pid_alive(member);
        let scope_empty = match std::fs::read_to_string(&procs) {
            Ok(text) => text.trim().is_empty(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
            Err(e) => panic!("cannot inspect {}: {e}", procs.display()),
        };
        // Preserve RED hygiene: only stop this test's own named scope.
        let unit = format!("rhand-{}.scope", h.run_id);
        let _ = Command::new("systemctl")
            .args(["--user", "stop", &unit])
            .output();
        assert!(
            !survived && scope_empty,
            "scope was not empty after failed launch: {error}"
        );
        assert!(
            !h.stdout_path().exists(),
            "native child unexpectedly started"
        );
        failed(&app);
    }

    #[test]
    fn review_s1_executable_resolution_failure_is_settled() {
        let root = tempfile::tempdir().unwrap();
        let app = app(root.path());
        let error = app
            .start_detached_using(
                request(),
                None,
                false,
                Default::default(),
                || Err(RhandError::Other("injected current_exe failure".into())),
                Duration::from_millis(150),
            )
            .unwrap_err();
        assert!(
            error.to_string().contains("detached_launch_failed"),
            "{error}"
        );
        failed(&app);
    }

    #[test]
    fn review_s1_log_creation_failure_is_settled() {
        let root = tempfile::tempdir().unwrap();
        let app = app(root.path());
        let resolver_app = app.clone();
        let error = app
            .start_detached_using(
                request(),
                None,
                false,
                Default::default(),
                || {
                    std::fs::write(
                        handle(&resolver_app).supervisor_log_path(),
                        "existing private log",
                    )?;
                    Ok(std::path::PathBuf::from("/bin/true"))
                },
                Duration::from_millis(150),
            )
            .unwrap_err();
        assert!(
            error.to_string().contains("detached_launch_failed"),
            "{error}"
        );
        failed(&app);
    }

    #[test]
    fn review_s1_state_read_error_stops_and_settles_the_child() {
        let root = tempfile::tempdir().unwrap();
        let app = app(root.path());
        let exe = script(root.path(), "kill -STOP $$; exec sleep 60");
        let worker = app.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            tx.send(
                worker
                    .start_detached_using(
                        request(),
                        None,
                        false,
                        Default::default(),
                        || Ok(exe),
                        Duration::from_secs(3),
                    )
                    .map(|_| ())
                    .map_err(|e| e.to_string()),
            )
            .unwrap();
        });
        until(|| {
            app.store
                .list(0)
                .is_ok_and(|rows| rows.first().is_some_and(|s| s.pid.is_some()))
        });
        let h = handle(&app);
        let pid = h.state().unwrap().pid.unwrap();
        std::fs::write(h.dir.join("state.json"), "invalid JSON from a failed read").unwrap();
        let error = rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap_err();
        thread.join().unwrap();
        let survived = pid_alive(pid);
        if survived {
            unsafe {
                libc::kill(pid as i32, libc::SIGKILL);
                libc::waitpid(pid as i32, std::ptr::null_mut(), 0);
            }
        }
        assert!(error.contains("detached_launch_failed"), "{error}");
        assert!(!survived, "state-read error left a supervisor alive");
        failed(&app);
    }

    #[test]
    fn review_s2_direct_supervise_with_installs_handlers() {
        const HELPER: &str = "TEST_R06_DIRECT_SUPERVISE_WITH";
        if std::env::var_os(HELPER).is_some() {
            let root = tempfile::tempdir().unwrap();
            let app = app(root.path());
            let req = RunRequest {
                harness: "missing-native-harness".into(),
                ..Default::default()
            };
            let h = app.store.create(&req).unwrap();
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    // This publishes readiness then settles without entering execute's handlers.
                    app.supervise_with(&h.run_id, Some(DetachedPayload::for_request(&req)))
                        .await
                        .unwrap();
                    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
                    assert_eq!(
                        unsafe { libc::sigaction(libc::SIGTERM, std::ptr::null(), &mut action) },
                        0
                    );
                    assert_ne!(
                        action.sa_sigaction,
                        libc::SIG_DFL,
                        "supervise_with acknowledged without early SIGTERM handling"
                    );
                });
            return;
        }
        let out = Command::new(std::env::current_exe().unwrap()).args(["--exact", "app::detached_launch_review_tests::review_s2_direct_supervise_with_installs_handlers", "--nocapture"])
            .env(HELPER, "1").output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        );
    }
}
