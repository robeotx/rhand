//! Durable run store. One directory per run:
//!   <root>/<run_id>/request.json   RunRequest (route env AND request env values redacted)
//!   <root>/<run_id>/state.json     RunState (atomic tmp+rename writes)
//!   <root>/<run_id>/events.ndjson  normalized events, appended before delivery
//!   <root>/<run_id>/stdout.native  raw native stdout (line N == Event.src N)
//!   <root>/<run_id>/stderr.log     raw stderr
//!   <root>/<run_id>/result.json    RunResult (written last; its presence = settled)
//!   <root>/<run_id>/on-settle.json optional completion-command receipt, after settlement
//!   <root>/<run_id>/on-settle.claim exclusive claim; completion commands are never replayed
//!   <root>/<run_id>/supervisor.log detached runs only: the supervisor's own stdio
//!   <root>/<run_id>/mail.ndjson    mailbox runs only: the message journal (src/mailbox.rs)
//!   <root>/<run_id>/adoptions.ndjson cooperative claims, appended by `adopt`
//!   <root>/<run_id>/stdin.native   mailbox runs only: intent log of every frame written
//!   <root>/../index/sessions.ndjson  {native_session_id, harness, run_id} per
//!                                  settled run that reported a native session id
//! Secrets never touch disk: a detached supervisor receives them on its stdin pipe.
//! Root: $RHAND_RUNS_DIR (internal; set for detached supervisors), else
//! $RHAND_HOME/runs, else $XDG_STATE_HOME/rhand/runs, else ~/.local/state/rhand/runs.

use rhand_core::{now_rfc3339, Event, EventKind, RhandError, RunRequest, RunResult, Status};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

mod adoption;
pub use adoption::{AdoptionClaim, AdoptionRecord};

/// Placeholder written to disk instead of a route or request env value.
pub const REDACTED: &str = "<redacted>";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Lifecycle {
    Accepted,
    Running,
    Settled,
    /// state says running but the supervisor process is gone and no result exists.
    Unknown,
}

/// Minimal status record (deliberately small).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct RunState {
    /// Completion-command progress, projected from its separate receipt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_settle: Option<String>,
    #[serde(default)]
    pub usage: rhand_core::Usage,
    #[serde(default)]
    pub cost: crate::ledger::Cost,
    /// Served model when reported, otherwise resolved requested ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller: Option<crate::ledger::Caller>,
    /// Latest cooperative adoption claim, projected from its own journal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adopted_by: Option<AdoptionRecord>,
    /// Number of complete claims, when projected from the journal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adoptions: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invoker: Option<rhand_core::Invoker>,
    /// Detached supervisor custody and readiness; absent for legacy/foreground runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custody: Option<crate::scope::Custody>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<rhand_core::ContextObservation>,
    /// Projected from the mailbox journal by status, absent on runs without a journal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mailbox: Option<crate::mailbox::MailboxStatus>,
    /// Launch-time attribution header for agent-bound mailbox text.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub mail_envelope: bool,
    pub run_id: String,
    pub state: Lifecycle,
    pub harness: String,
    /// Absolute resolved request cwd. Absent on older records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tags: BTreeMap<String, String>,
    /// Projected from the settled result or first persisted session-start event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_session_id: Option<String>,
    /// Redacted resolved invocation; absent on legacy records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invocation: Option<crate::admission::InvocationSummary>,
    /// Supervisor process pid (the `rhand` process owning the child).
    pub pid: Option<u32>,
    /// Native harness child pid (its process group id == this pid).
    pub child_pid: Option<u32>,
    pub started_at: String,
    /// Time of the last event parsed from the harness's own output (an event with a
    /// `src` line). rhand's synthesized notices (stall, warnings) do not refresh it.
    pub last_event_at: Option<String>,
    pub finished_at: Option<String>,
    pub status: Option<Status>,
    /// A cancel was requested (by `App::cancel` or a signal) and the run has not
    /// settled yet; distinguishes "cancelling" from plain "running".
    #[serde(default)]
    pub cancel_requested: bool,
    /// Start time (clock ticks since boot, /proc/<pid>/stat field 22) of `pid`,
    /// so a later signal can prove the pid still names the same process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid_start: Option<u64>,
    /// Start time of `child_pid` (same clock).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_start: Option<u64>,
    /// Boot that `pid_start` / `child_start` belong to (`/proc/sys/kernel/random/boot_id`).
    /// Start times restart at every boot, so rhand signals a recorded process only
    /// when this equals the current boot id. Absent in legacy records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_id: Option<String>,
}

/// Resolve request/query cwd alike, retaining an absolute path if it no longer exists.
pub(crate) fn resolved_cwd(cwd: Option<&Path>) -> std::io::Result<PathBuf> {
    let cwd = cwd.unwrap_or_else(|| Path::new("."));
    let path = if cwd.is_absolute() {
        cwd.to_path_buf()
    } else {
        std::env::current_dir()?.join(cwd)
    };
    Ok(path.canonicalize().unwrap_or(path))
}

/// This boot's id (`/proc/sys/kernel/random/boot_id`), or None when unreadable
/// (non-Linux, or a hardened /proc). Without it rhand never signals a recorded pid.
pub fn boot_id() -> Option<String> {
    let id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    let id = id.trim();
    (!id.is_empty()).then(|| id.to_string())
}

/// May identities in `s` be compared with live processes at all?
/// `Err` explains why not: no recorded boot id, or a different boot.
pub fn same_boot(s: &RunState) -> Result<(), String> {
    let now = boot_id();
    match (&s.boot_id, &now) {
        (Some(then), Some(now)) if then == now => Ok(()),
        (Some(then), Some(now)) => Err(format!(
            "the run was recorded during a different boot (boot id {then}, now {now}), so its \
             processes cannot still be running and any live pid or process group with the recorded \
             number is unrelated"
        )),
        (None, _) => Err(
            "the run has no recorded boot id (written by an older rhand, or the boot id \
             was unreadable), so a live pid or process group with the recorded number cannot be \
             proven to be this run's"
                .to_string(),
        ),
        (Some(_), None) => Err(
            "this system's boot id (/proc/sys/kernel/random/boot_id) is unreadable, so a live pid \
             cannot be proven to be this run's"
                .to_string(),
        ),
    }
}

/// The fields of `/proc/<pid>/stat` rhand uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcStat {
    /// Field 3, e.g. 'R', 'S', 'Z' (zombie), 'X' (dead).
    pub state: char,
    /// Field 5: process group id.
    pub pgrp: u32,
    /// Field 22: start time in clock ticks since boot.
    pub start: u64,
}

impl ProcStat {
    pub(crate) fn from_fields(fields: &[&str]) -> Option<Self> {
        Some(Self {
            state: fields.first()?.chars().next()?,
            pgrp: fields.get(2)?.parse().ok()?,
            start: fields.get(19)?.parse().ok()?,
        })
    }

    /// Exited (zombie or dead) but possibly not yet reaped.
    pub fn exited(&self) -> bool {
        matches!(self.state, 'Z' | 'X')
    }
}

/// `/proc/<pid>/stat`, or None when the process is gone (or /proc is unreadable).
pub fn proc_stat(pid: u32) -> Option<ProcStat> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // Fields after ")" of comm start at field 3 (state); field 22 is index 19.
    let f: Vec<&str> = stat.rsplit_once(')')?.1.split_whitespace().collect();
    ProcStat::from_fields(&f)
}

/// Process start time in clock ticks since boot (/proc/<pid>/stat field 22),
/// or None when the process is gone (or /proc is unreadable). A zombie still has one.
pub fn proc_start_time(pid: u32) -> Option<u64> {
    proc_stat(pid).map(|s| s.start)
}

/// True when `pid` is alive (not a zombie) and, if a start time was recorded,
/// still the same process (a reused pid has a different start time).
pub fn same_process(pid: u32, start: Option<u64>) -> bool {
    match start {
        Some(want) => proc_stat(pid).is_some_and(|s| s.start == want && !s.exited()),
        None => pid_alive(pid),
    }
}

/// Live (not exited) processes whose process group is `pgid`, from /proc.
pub fn group_members(pgid: u32) -> Vec<u32> {
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    dir.flatten()
        .filter_map(|e| e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()))
        .filter(|&pid| proc_stat(pid).is_some_and(|s| s.pgrp == pgid && !s.exited()))
        .collect()
}

#[derive(Debug, Clone)]
pub struct RunStore {
    root: PathBuf,
}

#[derive(Debug, Clone, Default)]
pub struct RunFilter {
    pub limit: usize,
    pub cwd: Option<PathBuf>,
    pub cwd_prefix: Option<PathBuf>,
    pub caller_session: Option<String>,
    /// Original caller session or the latest adopter's native session.
    pub mine: Option<crate::ledger::Caller>,
    pub tags: Vec<(String, String)>,
    pub since: Option<chrono::DateTime<chrono::Utc>>,
    pub harness: Option<String>,
    pub status: Option<Status>,
}

#[derive(Debug, Clone)]
pub struct RunHandle {
    pub run_id: String,
    pub dir: PathBuf,
}

// Detached startup already reads request.json. Keep the launch choice there so rebuilding
// mutable state does not depend on that state's readability.
#[derive(Serialize, Deserialize)]
pub(crate) struct StoredRequest {
    #[serde(flatten)]
    pub(crate) request: RunRequest,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) mail_envelope: bool,
}

/// True if a process with this pid exists and has not exited (EPERM counts as
/// alive). A zombie (exited, not yet reaped by its parent) is dead:
/// `kill(pid, 0)` alone succeeds for it.
pub fn pid_alive(pid: u32) -> bool {
    if pid == 0 || pid > i32::MAX as u32 {
        return false;
    }
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    let exists = rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
    exists && !proc_stat(pid).is_some_and(|s| s.exited())
}

/// Copy of a request safe to write to disk: route `env_set` and request `env`
/// values replaced by "<redacted>" (keys kept).
pub fn redact_request(req: &RunRequest) -> RunRequest {
    crate::redact::Scrubber::from_request(req).request(req)
}

/// One line of `<root>/../index/sessions.ndjson`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SessionIndexEntry {
    pub native_session_id: String,
    pub harness: String,
    pub run_id: String,
}

#[cfg(test)]
thread_local! {
    pub(crate) static FAIL_ADVISORY_APPEND: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn write_ceiling_line(file: &mut std::fs::File, line: &[u8]) -> std::io::Result<()> {
    #[cfg(test)]
    if FAIL_ADVISORY_APPEND.take() {
        file.write_all(&line[..line.len() / 2])?;
        return Err(std::io::Error::other("injected partial advisory append"));
    }
    file.write_all(line)
}

fn io_ctx(e: std::io::Error, what: &str, path: &Path) -> RhandError {
    RhandError::Other(format!("{what} {}: {e}", path.display()))
}

/// Create a new private (0600) file without following a planted symlink
/// (O_CREAT|O_EXCL|O_NOFOLLOW); an existing regular file is opened for append,
/// still refusing a symlink at the final component, and only when it (and its
/// run dir) is owned by us and not group/world-writable.
pub(crate) fn open_private_append(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    check_private_parent(path)?;
    let new = std::fs::OpenOptions::new()
        .append(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path);
    match new {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let f = std::fs::OpenOptions::new()
                .append(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(path)
                .map_err(|e| {
                    if e.raw_os_error() == Some(libc::ELOOP) {
                        refuse(
                            path,
                            "it is a symlink; run files are never written through links",
                        )
                    } else {
                        e
                    }
                })?;
            check_private_md(path, &f.metadata()?, false)?;
            Ok(f)
        }
        r => r,
    }
}

/// Open an existing private file read-write for append (`O_RDWR|O_APPEND|O_NOFOLLOW`), with
/// the same owner, mode and parent checks: the mailbox journal validates its tail under the
/// lock, so it needs a readable descriptor (DESIGN §4.1). Never creates.
pub(crate) fn open_private_rw_append(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    check_private_parent(path)?;
    let f = std::fs::OpenOptions::new()
        .read(true)
        .append(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|e| {
            if e.raw_os_error() == Some(libc::ELOOP) {
                refuse(
                    path,
                    "it is a symlink; run files are never written through links",
                )
            } else {
                e
            }
        })?;
    check_private_md(path, &f.metadata()?, false)?;
    Ok(f)
}

/// Create a fresh private file: 0600, O_CREAT|O_EXCL|O_NOFOLLOW, in a private dir.
pub(crate) fn create_private_new(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    check_private_parent(path)?;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
}

fn refuse(path: &Path, why: &str) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::PermissionDenied,
        format!(
            "refusing {}: {why}. Another user may have planted or swapped it; inspect it, remove the run dir if you do not trust it, and rerun.",
            path.display()
        ),
    )
}

/// Owned by the effective uid, not group/world-writable, and (for `dir`) a real
/// directory rather than a symlink; files must be regular files.
fn check_private_md(path: &Path, md: &std::fs::Metadata, dir: bool) -> std::io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let ft = md.file_type();
    if ft.is_symlink() {
        return Err(refuse(
            path,
            "it is a symlink; run files are never written through links",
        ));
    }
    if dir && !ft.is_dir() {
        return Err(refuse(path, "it is not a directory"));
    }
    if !dir && !ft.is_file() {
        return Err(refuse(path, "it is not a regular file"));
    }
    let uid = unsafe { libc::geteuid() };
    if md.uid() != uid {
        return Err(refuse(
            path,
            &format!("owned by uid {}, not you (uid {uid})", md.uid()),
        ));
    }
    if md.mode() & 0o022 != 0 {
        return Err(refuse(
            path,
            &format!(
                "mode {:o} is group/world-writable (expected 0600 files, 0700 dirs)",
                md.mode() & 0o7777
            ),
        ));
    }
    Ok(())
}

fn check_private_parent(path: &Path) -> std::io::Result<()> {
    let dir = match path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d,
        _ => return Ok(()),
    };
    check_private_md(dir, &std::fs::symlink_metadata(dir)?, true)
}

/// Create the store root (0700) or refuse one that another user owns or that
/// group/others can write: run records hold prompts, answers and logs.
fn ensure_private_root(root: &Path) -> Result<(), RhandError> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(root)
        .map_err(|e| io_ctx(e, "cannot create run store", root))?;
    let md = std::fs::metadata(root).map_err(|e| io_ctx(e, "cannot stat run store", root))?;
    let uid = unsafe { libc::geteuid() };
    if md.uid() != uid {
        return Err(RhandError::Config(format!(
            "refusing run store {}: owned by uid {}, not you (uid {uid}); another user could read or plant run records. Point RHAND_HOME at a directory you own.",
            root.display(),
            md.uid()
        )));
    }
    if md.mode() & 0o022 != 0 {
        return Err(RhandError::Config(format!(
            "refusing run store {}: mode {:o} is group/world-writable, so others could plant or swap run records. Fix with `chmod 700 {}`.",
            root.display(),
            md.mode() & 0o7777,
            root.display()
        )));
    }
    Ok(())
}

/// Write via a sibling tmp file + rename so readers never see a partial file.
/// The tmp file is created fresh: 0600, O_EXCL, O_NOFOLLOW.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), RhandError> {
    write_atomic_mode(path, bytes, true).map(|_| ())
}

/// An exclusive hard-link publishes a complete file without replacing a winner.
fn write_atomic_mode(path: &Path, bytes: &[u8], replace: bool) -> Result<bool, RhandError> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let tmp = path.with_extension(format!(
        "tmp.{}.{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    check_private_parent(path).map_err(|e| io_ctx(e, "cannot write", path))?;
    let _ = std::fs::remove_file(&tmp); // stale leftover (removes a link, never its target)
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)
        .and_then(|mut f| f.write_all(bytes))
        .map_err(|e| io_ctx(e, "cannot write", &tmp))?;
    if replace {
        std::fs::rename(&tmp, path).map_err(|e| io_ctx(e, "cannot rename into", path))?;
        return Ok(true);
    }
    let published = match std::fs::hard_link(&tmp, path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(io_ctx(e, "cannot publish into", path)),
    };
    std::fs::remove_file(&tmp).map_err(|e| io_ctx(e, "cannot remove temporary file", &tmp))?;
    published
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T, RhandError> {
    let bytes = std::fs::read(path).map_err(|e| io_ctx(e, "cannot read", path))?;
    serde_json::from_slice(&bytes).map_err(|e| {
        RhandError::Parse(format!(
            "{} is not valid JSON for this record: {e}",
            path.display()
        ))
    })
}

impl RunStore {
    pub fn open_default() -> Result<RunStore, RhandError> {
        let env = |k: &str| {
            std::env::var_os(k)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        };
        let root = if let Some(d) = env("RHAND_RUNS_DIR") {
            d
        } else if let Some(h) = env("RHAND_HOME") {
            h.join("runs")
        } else if let Some(x) = env("XDG_STATE_HOME") {
            x.join("rhand").join("runs")
        } else if let Some(home) = dirs::home_dir() {
            home.join(".local/state/rhand/runs")
        } else {
            return Err(RhandError::Config(
                "cannot locate a run store: set RHAND_HOME (runs go to $RHAND_HOME/runs)".into(),
            ));
        };
        Ok(RunStore { root })
    }
    pub fn at(root: impl Into<PathBuf>) -> RunStore {
        RunStore { root: root.into() }
    }
    pub fn root(&self) -> &Path {
        &self.root
    }
    /// `<root>/../index/sessions.ndjson`: native sessions launched by rhand.
    pub fn session_index_path(&self) -> PathBuf {
        let base = self
            .root
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(&self.root);
        base.join("index").join("sessions.ndjson")
    }
    /// Append `{native_session_id, harness, run_id}` to the session index.
    pub fn index_session(&self, e: &SessionIndexEntry) -> Result<(), RhandError> {
        let path = self.session_index_path();
        if let Some(d) = path.parent() {
            use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(d)
                .map_err(|err| io_ctx(err, "cannot create", d))?;
            // Tighten a legacy index dir we own (made under a permissive umask).
            if let Ok(md) = std::fs::symlink_metadata(d) {
                if md.is_dir() && md.uid() == unsafe { libc::geteuid() } && md.mode() & 0o022 != 0 {
                    std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o700))
                        .map_err(|err| io_ctx(err, "cannot chmod", d))?;
                }
            }
        }
        let mut line = serde_json::to_vec(e)?;
        line.push(b'\n');
        open_private_append(&path)
            .and_then(|mut f| f.write_all(&line))
            .map_err(|err| io_ctx(err, "cannot append to", &path))
    }
    /// The rhand run that launched this native session, if rhand recorded one
    /// (exact id match; the newest entry wins). Unreadable lines are skipped.
    pub fn lookup_session(&self, native_session_id: &str) -> Option<String> {
        let text = std::fs::read_to_string(self.session_index_path()).ok()?;
        text.lines()
            .rev()
            .filter_map(|l| serde_json::from_str::<SessionIndexEntry>(l).ok())
            .find(|e| e.native_session_id == native_session_id)
            .map(|e| e.run_id)
    }
    /// New ULID run id + directory + request.json + state.json(accepted).
    pub fn create(&self, req: &RunRequest) -> Result<RunHandle, RhandError> {
        self.create_scrubbed(req, &crate::redact::Scrubber::from_request(req))
    }

    pub(crate) fn create_scrubbed(
        &self,
        req: &RunRequest,
        scrub: &crate::redact::Scrubber,
    ) -> Result<RunHandle, RhandError> {
        self.create_priced(req, scrub, &rhand_config::Config::builtin().prices, false)
    }

    pub(crate) fn create_priced(
        &self,
        req: &RunRequest,
        scrub: &crate::redact::Scrubber,
        prices: &BTreeMap<String, rhand_config::Price>,
        mail_envelope: bool,
    ) -> Result<RunHandle, RhandError> {
        if mail_envelope && !req.mailbox {
            return Err(RhandError::Config(
                "a mail envelope requires a mailbox; enable --mailbox (MCP: mailbox: true)".into(),
            ));
        }
        ensure_private_root(&self.root)?;
        let run_id = ulid::Ulid::new().to_string();
        let dir = self.root.join(&run_id);
        {
            use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&dir)
                .map_err(|e| io_ctx(e, "cannot create run dir", &dir))?;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
                .map_err(|e| io_ctx(e, "cannot chmod run dir", &dir))?;
        }
        let handle = RunHandle {
            run_id: run_id.clone(),
            dir,
        };
        let mut redacted = scrub.request(req);
        if req.allow_mcp {
            redacted
                .tags
                .insert("rhand_mcp_isolation".into(), "none".into());
        }
        let stored = StoredRequest {
            request: redacted,
            mail_envelope,
        };
        write_atomic(
            &handle.dir.join("request.json"),
            &serde_json::to_vec_pretty(&stored)?,
        )?;
        let redacted = stored.request;
        handle.write_state(&RunState {
            on_settle: None,
            usage: Default::default(),
            cost: Default::default(),
            model: redacted.model.clone(),
            caller: crate::ledger::current_caller(),
            adopted_by: None,
            adoptions: None,
            invoker: Some(crate::supervisor::current_invoker()),
            custody: None,
            context: None,
            mailbox: None,
            mail_envelope,
            run_id,
            state: Lifecycle::Accepted,
            harness: req.harness.clone(),
            cwd: resolved_cwd(redacted.cwd.as_deref()).ok(),
            tags: redacted.tags.clone(),
            native_session_id: None,
            invocation: Some(crate::admission::invocation(req, scrub)),
            pid: None,
            child_pid: None,
            started_at: now_rfc3339(),
            last_event_at: None,
            finished_at: None,
            status: None,
            cancel_requested: false,
            pid_start: None,
            child_start: None,
            boot_id: boot_id(),
        })?;
        write_atomic(
            &handle.dir.join("prices.json"),
            &serde_json::to_vec(prices)?,
        )?;
        // Created now, so a `send` right after `--detach` has a target (DESIGN §4.1).
        if req.mailbox {
            crate::mailbox::Mailbox::create(&handle)?;
        }
        Ok(handle)
    }
    /// Open by full id or unique prefix (case-insensitive; ULIDs are uppercase).
    pub fn open(&self, run_id_or_prefix: &str) -> Result<RunHandle, RhandError> {
        let want = run_id_or_prefix.trim().to_ascii_uppercase();
        if want.is_empty() || want.contains('/') || want.contains("..") {
            return Err(RhandError::NotFound(format!(
                "invalid run id '{run_id_or_prefix}'"
            )));
        }
        let exact = self.root.join(&want);
        if exact.join("state.json").exists() {
            return Ok(RunHandle {
                run_id: want,
                dir: exact,
            });
        }
        let mut matches: Vec<String> = self
            .ids()?
            .into_iter()
            .filter(|id| id.starts_with(&want))
            .collect();
        match matches.len() {
            0 => Err(RhandError::NotFound(format!(
                "no run matching '{run_id_or_prefix}' in {} (list runs with `rhand runs`){}",
                self.root.display(),
                if crate::host::active().is_none() {
                    ". Runs started in a hosted environment live in that host's store: repeat with the same RHAND_HOST"
                } else {
                    ""
                }
            ))),
            1 => {
                let id = matches.remove(0);
                Ok(RunHandle { dir: self.root.join(&id), run_id: id })
            }
            _ => Err(RhandError::Other(format!(
                "run id prefix '{run_id_or_prefix}' is ambiguous; matches: {}. Use more characters.",
                matches.join(", ")
            ))),
        }
    }
    /// Newest first. `limit` 0 = all.
    pub fn list(&self, limit: usize) -> Result<Vec<RunState>, RhandError> {
        self.list_filtered(limit, None, &[])
    }

    /// Filter before limiting; old records without metadata cannot match a metadata filter.
    pub fn list_filtered(
        &self,
        limit: usize,
        cwd: Option<&Path>,
        tags: &[(String, String)],
    ) -> Result<Vec<RunState>, RhandError> {
        self.query(&RunFilter {
            limit,
            cwd: cwd.map(Path::to_path_buf),
            tags: tags.to_vec(),
            ..Default::default()
        })
    }

    pub fn query(&self, filter: &RunFilter) -> Result<Vec<RunState>, RhandError> {
        let cwd = filter
            .cwd
            .as_deref()
            .map(|path| resolved_cwd(Some(path)))
            .transpose()?;
        let cwd_prefix = filter
            .cwd_prefix
            .as_deref()
            .map(|path| resolved_cwd(Some(path)))
            .transpose()?;
        let mut ids = self.ids()?;
        ids.sort_unstable_by(|a, b| b.cmp(a)); // ULIDs sort by creation time
        let mut out = Vec::new();
        for id in ids {
            if filter.limit > 0 && out.len() >= filter.limit {
                break;
            }
            let h = RunHandle {
                dir: self.root.join(&id),
                run_id: id,
            };
            {
                let mut s = h.state()?;
                if cwd.as_ref().is_some_and(|cwd| s.cwd.as_ref() != Some(cwd))
                    || cwd_prefix.as_ref().is_some_and(|prefix| {
                        !s.cwd.as_ref().is_some_and(|cwd| cwd.starts_with(prefix))
                    })
                    || filter.caller_session.as_ref().is_some_and(|session| {
                        s.caller.as_ref().map(|caller| &caller.session_id) != Some(session)
                    })
                    || filter
                        .harness
                        .as_ref()
                        .is_some_and(|harness| &s.harness != harness)
                    || filter.status.is_some_and(|status| s.status != Some(status))
                    || !filter
                        .tags
                        .iter()
                        .all(|(key, value)| s.tags.get(key) == Some(value))
                {
                    continue;
                }
                if let Some(since) = filter.since {
                    let started =
                        chrono::DateTime::parse_from_rfc3339(&s.started_at).map_err(|e| {
                            RhandError::Parse(format!(
                                "{}: invalid started_at: {e}",
                                h.dir.join("state.json").display()
                            ))
                        })?;
                    if started < since {
                        continue;
                    }
                }
                if let Some(mine) = &filter.mine {
                    h.project_adoptions(&mut s)?;
                    let launched = s
                        .caller
                        .as_ref()
                        .is_some_and(|caller| caller.session_id == mine.session_id);
                    let adopted = s
                        .adopted_by
                        .as_ref()
                        .is_some_and(|claim| claim.adopter.same_session(mine));
                    if !launched && !adopted {
                        continue;
                    }
                }
                out.push(s);
            }
        }
        Ok(out)
    }
    /// Run ids present in the store (dirs with a state.json), unordered.
    fn ids(&self) -> Result<Vec<String>, RhandError> {
        let rd = match std::fs::read_dir(&self.root) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(io_ctx(e, "cannot read run store", &self.root)),
        };
        Ok(rd
            .filter_map(|e| e.ok())
            .filter(|e| e.path().join("state.json").exists())
            .filter_map(|e| e.file_name().into_string().ok())
            .collect())
    }
}

impl RunHandle {
    /// The store this run lives in (its directory's parent).
    pub fn store(&self) -> RunStore {
        RunStore::at(self.dir.parent().unwrap_or(&self.dir))
    }
    pub fn request(&self) -> Result<RunRequest, RhandError> {
        read_json(&self.dir.join("request.json"))
    }

    pub(crate) fn startup_request(&self) -> Result<StoredRequest, RhandError> {
        read_json(&self.dir.join("request.json"))
    }

    pub(crate) fn prices(&self) -> Result<BTreeMap<String, rhand_config::Price>, RhandError> {
        let path = self.dir.join("prices.json");
        if !path.try_exists()? {
            return Ok(BTreeMap::new());
        }
        let prices: BTreeMap<String, rhand_config::Price> = read_json(&path)?;
        for (model, price) in &prices {
            price.validate(model)?;
        }
        Ok(prices)
    }
    /// Reads state.json; reports `Unknown` if Running but pid is dead and no result.
    /// If result.json exists but state.json was not yet updated, reports Settled.
    pub fn state(&self) -> Result<RunState, RhandError> {
        self.state_with_boot_id(boot_id().as_deref())
    }

    fn state_with_boot_id(&self, current_boot_id: Option<&str>) -> Result<RunState, RhandError> {
        let mut s: RunState = read_json(&self.dir.join("state.json"))?;
        s.on_settle = crate::on_settle::status(self, &s)?;
        if let Some(r) = self.result()? {
            s.state = Lifecycle::Settled;
            s.status = Some(r.status);
            s.finished_at = Some(r.finished_at.clone());
            s.usage = r.usage.clone();
            s.model = r
                .model
                .served
                .clone()
                .or(r.model.requested.clone())
                .or(s.model);
            s.native_session_id = r.native_session_id.clone().or(s.native_session_id);
            s.invoker = r.invoker.clone().or(s.invoker);
            // Reconstruct from the acceptance snapshot if result publication outran
            // the final state write; legacy runs have no table and are not repriced.
            s.cost = crate::ledger::cost_for(
                &r.usage,
                &s.harness,
                s.model.as_deref(),
                r.route.effective_billing,
                &self.prices()?,
            );
            return Ok(s);
        }
        if s.usage.cost_usd.is_some() {
            // Live native cost is already evidence; billing is only settled in the result.
            s.cost = crate::ledger::cost_for(
                &s.usage,
                &s.harness,
                s.model.as_deref(),
                rhand_core::Billing::Unknown,
                &BTreeMap::new(),
            );
        }
        if s.state == Lifecycle::Settled {
            return Ok(s);
        }
        if let Some(pid) = s.pid {
            // A record from another boot cannot have a live supervisor.
            let other_boot = s.boot_id.is_some() && s.boot_id.as_deref() != current_boot_id;
            if other_boot || !same_process(pid, s.pid_start) {
                s.state = Lifecycle::Unknown;
            }
        }
        Ok(s)
    }
    /// Recovery needs positive absence, including when /proc is partially unreadable.
    pub(crate) fn abandoned_state(&self) -> Result<Option<RunState>, RhandError> {
        self.abandoned_state_with_boot_id(boot_id().as_deref())
    }

    fn abandoned_state_with_boot_id(
        &self,
        current_boot_id: Option<&str>,
    ) -> Result<Option<RunState>, RhandError> {
        let state = self.state_with_boot_id(current_boot_id)?;
        if state.state != Lifecycle::Unknown {
            return Ok(None);
        }
        if state.pid.is_some_and(|pid| {
            pid_alive(pid)
                && (proc_stat(pid).is_none()
                    || (state.boot_id.is_some() && current_boot_id.is_none()))
        }) {
            return Ok(None);
        }
        if let Some(pgid) = state.child_pid {
            let Ok(entries) = std::fs::read_dir("/proc") else {
                return Ok(None);
            };
            for entry in entries {
                let Ok(entry) = entry else { return Ok(None) };
                let Some(pid) = entry
                    .file_name()
                    .to_str()
                    .and_then(|s| s.parse::<u32>().ok())
                else {
                    continue;
                };
                match proc_stat(pid) {
                    Some(stat) if stat.pgrp == pgid && !stat.exited() => return Ok(None),
                    None if entry.path().try_exists().unwrap_or(true) => return Ok(None),
                    _ => {}
                }
            }
        }
        Ok(Some(state))
    }
    pub fn write_state(&self, s: &RunState) -> Result<(), RhandError> {
        write_atomic(&self.dir.join("state.json"), &serde_json::to_vec_pretty(s)?)
    }
    pub fn append_event(&self, e: &Event) -> Result<(), RhandError> {
        self.append_required_event(e, false)
    }

    pub(crate) fn append_required_event(
        &self,
        e: &Event,
        isolate_tail: bool,
    ) -> Result<(), RhandError> {
        let path = self.events_path();
        // An invalidated optional fragment cannot consume or duplicate a required record.
        let mut line = if isolate_tail {
            b"!\n".to_vec()
        } else {
            Vec::new()
        };
        serde_json::to_writer(&mut line, e)?;
        line.push(b'\n');
        let mut file =
            open_private_append(&path).map_err(|err| io_ctx(err, "cannot open", &path))?;
        file.write_all(&line)
            .map_err(|err| io_ctx(err, "cannot append to", &path))
    }

    /// The supervisor owns this writer. Roll back any optional fragment on the same open file.
    /// If truncation fails, the caller must isolate the fragment in its next required append.
    pub(crate) fn append_ceiling_event(&self, e: &Event) -> Result<(), (RhandError, bool)> {
        let path = self.events_path();
        let mut line = serde_json::to_vec(e).map_err(|err| (err.into(), false))?;
        line.push(b'\n');
        let mut file =
            open_private_append(&path).map_err(|err| (io_ctx(err, "cannot open", &path), false))?;
        let start = file
            .metadata()
            .map_err(|err| (io_ctx(err, "cannot inspect", &path), false))?
            .len();
        if let Err(error) = write_ceiling_line(&mut file, &line) {
            let error = io_ctx(error, "cannot append to", &path);
            return match file.set_len(start) {
                Ok(()) => Err((error, false)),
                Err(rollback) => Err((
                    RhandError::Other(format!(
                        "{error}. Cannot truncate the optional fragment in {}: {rollback}",
                        path.display()
                    )),
                    true,
                )),
            };
        }
        Ok(())
    }
    /// Events with seq > after_seq (all if None). A trailing partial line (a
    /// writer mid-append) is skipped; undecodable interior lines are skipped
    /// (see `events_counted` for how many).
    pub fn events(&self, after_seq: Option<u64>) -> Result<Vec<Event>, RhandError> {
        self.events_counted(after_seq).map(|(evs, _)| evs)
    }
    /// Like `events`, plus the number of complete lines that did not decode as
    /// an `Event` (e.g. written by a newer rhand). Never fails on content.
    pub fn events_counted(&self, after_seq: Option<u64>) -> Result<(Vec<Event>, u64), RhandError> {
        let path = self.events_path();
        let text = match std::fs::read(&path) {
            Ok(b) => String::from_utf8_lossy(&b).into_owned(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((Vec::new(), 0)),
            Err(e) => return Err(io_ctx(e, "cannot read", &path)),
        };
        let complete = match text.rfind('\n') {
            Some(i) => &text[..i],
            None => "",
        };
        let (mut out, mut skipped) = (Vec::new(), 0u64);
        for line in complete.lines() {
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<Event>(line) {
                Ok(ev) if after_seq.is_none_or(|a| ev.seq > a) => out.push(ev),
                Ok(_) => {}
                Err(_) => skipped += 1,
            }
        }
        Ok((out, skipped))
    }
    /// Stop at the first complete session-start event without loading the whole log.
    // shortcut: absent session IDs require a full log scan per status request; cache only if profiling warrants it.
    pub fn native_session_id(&self) -> Result<Option<String>, RhandError> {
        let path = self.events_path();
        let file = match std::fs::File::open(&path) {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(io_ctx(err, "cannot read", &path)),
        };
        let mut reader = BufReader::new(file);
        let mut line = Vec::new();
        loop {
            line.clear();
            reader
                .read_until(b'\n', &mut line)
                .map_err(|err| io_ctx(err, "cannot read", &path))?;
            if !line.ends_with(b"\n") {
                return Ok(None);
            }
            if let Ok(Event {
                kind:
                    EventKind::SessionStarted {
                        native_session_id: Some(id),
                        ..
                    },
                ..
            }) = serde_json::from_str::<Event>(&String::from_utf8_lossy(&line))
            {
                return Ok(Some(id));
            }
        }
    }

    pub fn result(&self) -> Result<Option<RunResult>, RhandError> {
        let path = self.dir.join("result.json");
        if !path.exists() {
            return Ok(None);
        }
        read_json(&path).map(Some)
    }
    pub fn write_result(&self, r: &RunResult) -> Result<(), RhandError> {
        write_atomic(
            &self.dir.join("result.json"),
            &serde_json::to_vec_pretty(r)?,
        )
    }
    pub(crate) fn write_recovered_result(&self, r: &RunResult) -> Result<RunResult, RhandError> {
        let path = self.dir.join("result.json");
        if write_atomic_mode(&path, &serde_json::to_vec_pretty(r)?, false)? {
            Ok(r.clone())
        } else {
            read_json(&path)
        }
    }
    /// Only a verified, successful orphan reap records this, under settlement.lock.
    pub(crate) fn mark_orphan_reaped(&self) -> Result<(), RhandError> {
        write_atomic(&self.dir.join("orphan-reaped"), b"cancelled\n")
    }
    pub(crate) fn orphan_reaped(&self) -> Result<bool, RhandError> {
        let path = self.dir.join("orphan-reaped");
        match std::fs::read(&path) {
            Ok(bytes) if bytes == b"cancelled\n" => Ok(true),
            Ok(_) => Err(RhandError::Parse(format!(
                "invalid orphan reap evidence in {}",
                path.display()
            ))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(io_ctx(e, "cannot read orphan reap evidence", &path)),
        }
    }
    pub fn events_path(&self) -> PathBuf {
        self.dir.join("events.ndjson")
    }
    pub fn stdout_path(&self) -> PathBuf {
        self.dir.join("stdout.native")
    }
    pub fn stderr_path(&self) -> PathBuf {
        self.dir.join("stderr.log")
    }
    pub fn supervisor_log_path(&self) -> PathBuf {
        self.dir.join("supervisor.log")
    }
    /// The mailbox journal (`mail.ndjson`); present only for `--mailbox` runs.
    pub fn mail_path(&self) -> PathBuf {
        self.dir.join(crate::mailbox::MAIL_FILE)
    }
    /// The intent log of every frame rhand wrote to a held child's stdin.
    pub fn stdin_native_path(&self) -> PathBuf {
        self.dir.join(crate::mailbox::STDIN_NATIVE_FILE)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_id_scan_skips_missing_malformed_unknown_and_no_id_events() {
        let dir = tempfile::tempdir().unwrap();
        let handle = RunStore::at(dir.path().join("runs"))
            .create(&RunRequest::default())
            .unwrap();
        assert_eq!(handle.native_session_id().unwrap(), None);
        std::fs::write(handle.events_path(), b"\nnot json\n\xff\n{\"seq\":0,\"type\":\"newer_event\"}\n{\"seq\":1,\"type\":\"session_started\"}\n").unwrap();
        assert_eq!(handle.native_session_id().unwrap(), None);
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(handle.events_path())
            .unwrap();
        file.write_all(b"{\"seq\":2,\"type\":\"session_started\",\"native_session_id\":\"first\"}\n{\"seq\":3,\"type\":\"session_started\",\"native_session_id\":\"second\"}\n").unwrap();
        assert_eq!(
            handle.native_session_id().unwrap().as_deref(),
            Some("first")
        );
    }

    #[test]
    fn session_id_scan_waits_for_a_complete_newline_terminated_event() {
        let dir = tempfile::tempdir().unwrap();
        let handle = RunStore::at(dir.path().join("runs"))
            .create(&RunRequest::default())
            .unwrap();
        std::fs::write(
            handle.events_path(),
            b"{\"seq\":1,\"type\":\"session_started\",\"native_session_id\":\"complete\"}",
        )
        .unwrap();
        assert_eq!(handle.native_session_id().unwrap(), None);
        std::fs::OpenOptions::new()
            .append(true)
            .open(handle.events_path())
            .unwrap()
            .write_all(b"\n")
            .unwrap();
        assert_eq!(
            handle.native_session_id().unwrap().as_deref(),
            Some("complete")
        );
    }

    #[test]
    fn session_id_scan_surfaces_io_errors_with_the_event_path() {
        let dir = tempfile::tempdir().unwrap();
        let handle = RunStore::at(dir.path().join("runs"))
            .create(&RunRequest::default())
            .unwrap();
        std::fs::create_dir(handle.events_path()).unwrap();
        let error = handle.native_session_id().unwrap_err().to_string();
        assert!(error.contains("cannot read"), "{error}");
        assert!(
            error.contains(handle.events_path().to_str().unwrap()),
            "{error}"
        );
    }

    #[test]
    fn unreadable_boot_id_preserves_a_potentially_live_owner() {
        // Masking the real root-owned boot-id file requires a mount namespace;
        // this host refuses unprivileged uid_map writes, so inject only its read result.
        let dir = tempfile::tempdir().unwrap();
        let handle = RunStore::at(dir.path().join("runs"))
            .create(&RunRequest::default())
            .unwrap();
        let mut state = handle.state().unwrap();
        state.state = Lifecycle::Running;
        state.pid = Some(std::process::id());
        state.pid_start = proc_start_time(std::process::id());
        state.boot_id = Some(boot_id().expect("real boot-id fixture"));
        handle.write_state(&state).unwrap();

        assert_eq!(
            handle.state_with_boot_id(None).unwrap().state,
            Lifecycle::Unknown
        );
        assert!(handle.abandoned_state_with_boot_id(None).unwrap().is_none());
        assert!(handle.result().unwrap().is_none());
    }
}
