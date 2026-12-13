//! Foreground local event observation, independent of the run store and harnesses.
use crate::guard::GroupGuard;
use crate::store::group_members;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::ffi::OsString;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use tokio::time::Instant;

pub const CONDITION_SCHEMA: &str = "rhand.wait_condition/v1";
pub const WAIT_EVENT_SCHEMA: &str = "rhand.wait_event/v1";
pub const MAX_CONDITION_BYTES: usize = 64 * 1024;
const MAX_ARGV_ITEMS: usize = 1024;
const CHECK_BUDGET: Duration = Duration::from_secs(10);
const GRACE: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub enum ConditionVersion {
    #[serde(rename = "rhand.wait_condition/v1")]
    V1,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum WaitCondition {
    File {
        schema: ConditionVersion,
        #[schemars(length(min = 1), regex(pattern = r"^[^\u0000]+$"))]
        path: String,
    },
    Command {
        schema: ConditionVersion,
        #[schemars(schema_with = "argv_schema")]
        argv: Vec<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WaitOutcomeKind {
    Ready,
    NotReady,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum WaitEvidence {
    File {
        path: String,
        file_type: RegularFile,
    },
    Command {
        #[schemars(range(min = 0, max = 0))]
        exit_code: u8,
    },
}
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub enum RegularFile {
    #[serde(rename = "regular")]
    Regular,
}
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub enum WaitEventVersion {
    #[serde(rename = "rhand.wait_event/v1")]
    V1,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct WaitEvent {
    pub schema: WaitEventVersion,
    pub outcome: WaitOutcomeKind,
    pub elapsed_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub condition: Option<WaitCondition>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence: Option<WaitEvidence>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<WaitEventError>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct WaitEventError {
    pub code: String,
    pub message: String,
    pub hint: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ceiling: Option<String>,
}
impl WaitEventError {
    pub fn new(code: &str, message: impl Into<String>, hint: &str) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            hint: hint.into(),
            ceiling: None,
        }
    }
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new("invalid_request", message, "Use one file or command condition with schema rhand.wait_condition/v1; see rhand wait --help.")
    }
}
impl WaitEvent {
    pub fn failure(
        started: Instant,
        condition: Option<WaitCondition>,
        error: WaitEventError,
    ) -> Self {
        Self {
            schema: WaitEventVersion::V1,
            outcome: WaitOutcomeKind::Error,
            elapsed_ms: started.elapsed().as_millis().min(u64::MAX as u128) as u64,
            condition,
            evidence: None,
            error: Some(error),
        }
    }
}

fn argv_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    let argument = serde_json::json!({"type":"string", "pattern":r"^[^\u0000]*$"});
    let mut program = argument.clone();
    program["minLength"] = serde_json::json!(1);
    schemars::json_schema!({
        "type":"array", "minItems":1, "maxItems":MAX_ARGV_ITEMS,
        "description":"Admission independently limits total UTF-8 argv bytes, including one NUL terminator per element, to 64 KiB (65,536 bytes); this aggregate cap is enforced at runtime.",
        "prefixItems":[program], "items":argument,
    })
}

impl WaitCondition {
    /// The published schema owns structural validity; the aggregate byte budget is admission-only.
    pub fn validate(&self) -> Result<(), WaitEventError> {
        if let Self::Command { argv, .. } = self {
            if argv
                .iter()
                .map(|a| a.len().saturating_add(1))
                .sum::<usize>()
                > MAX_CONDITION_BYTES
            {
                return Err(WaitEventError::invalid("argv exceeds 64 KiB including NUL terminators; shorten the predicate arguments"));
            }
        }
        static VALIDATOR: OnceLock<jsonschema::Validator> = OnceLock::new();
        let validator = VALIDATOR.get_or_init(|| {
            jsonschema::validator_for(&schemars::schema_for!(WaitCondition).to_value())
                .expect("valid generated wait-condition schema")
        });
        let value = serde_json::to_value(self).expect("serializable wait condition");
        if !validator.is_valid(&value) {
            return Err(WaitEventError::invalid("condition must match the published schema: nonempty NUL-free path/program and 1..=1024 NUL-free argv strings (empty later arguments allowed; 64 KiB argv limit)"));
        }
        Ok(())
    }
}

pub fn parse_condition(value: serde_json::Value) -> Result<WaitCondition, WaitEventError> {
    let condition: WaitCondition = serde_json::from_value(value)
        .map_err(|e| WaitEventError::invalid(format!("invalid condition: {e}")))?;
    condition.validate()?;
    Ok(condition)
}

/// Read one regular UTF-8 JSON file, bounded even if it grows after opening.
pub async fn load_condition(path: &Path) -> Result<WaitCondition, WaitEventError> {
    let invalid = |e| {
        WaitEventError::invalid(format!(
            "cannot read condition file {}: {e}",
            path.display()
        ))
    };
    let file = tokio::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .await
        .map_err(invalid)?;
    let meta = file.metadata().await.map_err(invalid)?;
    if !meta.is_file() {
        return Err(WaitEventError::invalid(
            "condition input must be a regular UTF-8 JSON file",
        ));
    }
    if meta.len() > MAX_CONDITION_BYTES as u64 {
        return Err(WaitEventError::invalid(
            "condition file exceeds 64 KiB; shorten it",
        ));
    }
    let mut bytes = Vec::new();
    file.take(MAX_CONDITION_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(invalid)?;
    if bytes.len() > MAX_CONDITION_BYTES {
        return Err(WaitEventError::invalid(
            "condition file exceeds 64 KiB; shorten it",
        ));
    }
    let value = serde_json::from_slice(&bytes)
        .map_err(|e| WaitEventError::invalid(format!("invalid UTF-8 JSON condition: {e}")))?;
    parse_condition(value)
}

struct Admission {
    condition: WaitCondition,
    cwd: PathBuf,
    env: Vec<(OsString, OsString)>,
}
impl Admission {
    async fn resolve(mut condition: WaitCondition) -> Result<Self, WaitEventError> {
        condition.validate()?;
        let cwd = std::env::current_dir()
            .map_err(|e| WaitEventError::invalid(format!("cannot get invocation cwd: {e}")))?;
        let cwd = tokio::fs::canonicalize(cwd)
            .await
            .map_err(|e| WaitEventError::invalid(format!("cannot resolve invocation cwd: {e}")))?;
        let env: Vec<_> = std::env::vars_os()
            .filter(|(k, _)| {
                !crate::supervisor::RHAND_INTERNAL_ENV
                    .iter()
                    .any(|internal| k == internal)
            })
            .collect();
        match &mut condition {
            WaitCondition::File { path, .. } => {
                *path = cwd.join(&*path).to_string_lossy().into_owned()
            }
            WaitCondition::Command { argv, .. } => {
                let program = if argv[0].contains('/') {
                    cwd.join(&argv[0])
                } else {
                    let path = env
                        .iter()
                        .find(|(k, _)| k == "PATH")
                        .map(|(_, v)| v.clone())
                        .unwrap_or_else(|| OsString::from("/bin:/usr/bin"));
                    let mut found = None;
                    for dir in std::env::split_paths(&path) {
                        let p = cwd.join(dir).join(&argv[0]);
                        if let Ok(m) = tokio::fs::metadata(&p).await {
                            use std::os::unix::ffi::OsStrExt;
                            let path = std::ffi::CString::new(p.as_os_str().as_bytes())
                                .expect("OS paths are NUL-free");
                            let executable = unsafe {
                                libc::faccessat(
                                    libc::AT_FDCWD,
                                    path.as_ptr(),
                                    libc::X_OK,
                                    libc::AT_EACCESS,
                                ) == 0
                            };
                            if m.is_file() && executable {
                                found = Some(p);
                                break;
                            }
                        }
                    }
                    found.ok_or_else(|| {
                        WaitEventError::new(
                            "check_spawn_failed",
                            format!(
                                "program '{}' was not found executable on the captured PATH",
                                argv[0]
                            ),
                            "Install the predicate or use an explicit executable path.",
                        )
                    })?
                };
                argv[0] = program.to_string_lossy().into_owned();
            }
        }
        Ok(Self {
            condition,
            cwd,
            env,
        })
    }
}

/// The guard pins the pgid against reuse; Drop kills the WHOLE group on future cancellation.
struct CheckOwner {
    child: Child,
    pgid: u32,
    guard: Option<GroupGuard>,
}
impl Drop for CheckOwner {
    fn drop(&mut self) {
        if self.pgid > 0 {
            unsafe {
                libc::killpg(
                    self.pgid as i32,
                    if self.guard.is_some() {
                        libc::SIGTERM
                    } else {
                        libc::SIGKILL
                    },
                );
            }
        }
    }
}
impl CheckOwner {
    fn spawn(admission: &Admission, argv: &[String]) -> Result<Self, WaitEventError> {
        let mut command = Command::new(&argv[0]);
        command
            .args(&argv[1..])
            .current_dir(&admission.cwd)
            .env_clear()
            .envs(admission.env.iter().cloned())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true);
        let parent = std::process::id() as libc::pid_t;
        unsafe {
            command.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM, 0, 0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::getppid() != parent {
                    return Err(std::io::Error::from_raw_os_error(libc::EPIPE));
                }
                Ok(())
            });
        }
        let child = command.spawn().map_err(|e| {
            WaitEventError::new(
                "check_spawn_failed",
                format!("cannot execute {}: {e}", argv[0]),
                "Fix the predicate path, executable permissions and interpreter.",
            )
        })?;
        let pgid = child.id().expect("spawned predicate has pid");
        let mut owner = Self {
            child,
            pgid,
            guard: None,
        };
        owner.guard = Some(GroupGuard::spawn(pgid, GRACE).map_err(|e| {
            WaitEventError::new(
                "check_cleanup_failed",
                format!("cannot establish predicate group guard: {e}"),
                "Restore /bin/sh and process/pipe capacity before retrying.",
            )
        })?);
        Ok(owner)
    }
    async fn cleanup(&mut self) -> Result<(), WaitEventError> {
        unsafe {
            libc::killpg(self.pgid as i32, libc::SIGTERM);
        }
        let until = Instant::now() + GRACE;
        loop {
            self.child.try_wait().map_err(|e| {
                WaitEventError::new(
                    "check_cleanup_failed",
                    format!("cannot reap predicate: {e}"),
                    "Inspect the predicate process and system process limits.",
                )
            })?;
            if group_members(self.pgid)
                .iter()
                .all(|p| Some(*p) == self.guard.as_ref().and_then(GroupGuard::pid))
            {
                break;
            }
            if Instant::now() >= until {
                unsafe {
                    libc::killpg(self.pgid as i32, libc::SIGKILL);
                }
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // Also kill when /proc inspection missed a member; the guard still pins this group.
        unsafe {
            libc::killpg(self.pgid as i32, libc::SIGKILL);
        }
        tokio::time::timeout(Duration::from_millis(250), self.child.wait())
            .await
            .map_err(|_| {
                WaitEventError::new(
                    "check_cleanup_failed",
                    "predicate did not reap after SIGKILL",
                    "Inspect stuck processes before retrying.",
                )
            })?
            .map_err(|e| {
                WaitEventError::new(
                    "check_cleanup_failed",
                    format!("cannot reap predicate: {e}"),
                    "Inspect system process limits.",
                )
            })?;
        // Keep the guard armed and the pgid pinned until all other live members are gone.
        let until = Instant::now() + Duration::from_millis(250);
        while group_members(self.pgid)
            .iter()
            .any(|p| Some(*p) != self.guard.as_ref().and_then(GroupGuard::pid))
        {
            if Instant::now() >= until {
                return Err(WaitEventError::new(
                    "check_cleanup_failed",
                    "predicate group did not stop after SIGKILL",
                    "Inspect stuck processes before retrying.",
                ));
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // The group is now empty except its guard. Disable Drop's kill before releasing that pin.
        self.pgid = 0;
        if let Some(guard) = self.guard.take() {
            guard.disarm().await;
        }
        Ok(())
    }
}

enum Observation {
    Ready(WaitEvidence),
    Pending,
    Deadline,
    Interrupted,
}

async fn check_command(
    admission: &Admission,
    argv: &[String],
    deadline: Option<Instant>,
    interrupted: &mut std::pin::Pin<&mut impl Future<Output = ()>>,
) -> Result<Observation, WaitEventError> {
    let mut owner = CheckOwner::spawn(admission, argv)?;
    let mut stderr = owner.child.stderr.take().expect("piped stderr");
    let mut tail = VecDeque::with_capacity(4096);
    let mut buffer = [0; 4096];
    let mut eof = false;
    let check_deadline = Instant::now() + CHECK_BUDGET;
    let next_deadline = deadline.map_or(check_deadline, |d| d.min(check_deadline));
    let expired = |child: &mut Child| {
        if deadline.is_some_and(|d| d <= check_deadline) {
            // Evaluate current child state, including success while the waiter was suspended.
            match child.try_wait() {
                Ok(Some(status)) if status.success() => Ok((Observation::Pending, Some(status))),
                Ok(_) => Ok((Observation::Deadline, None)),
                Err(error) => Err(error),
            }
        } else {
            Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "predicate exceeded its 10-second check budget",
            ))
        }
    };
    let result = loop {
        tokio::select! {
            biased;
            // At the wait deadline, a non-blocking current-state observation decides.
            _ = tokio::time::sleep_until(next_deadline) => break expired(&mut owner.child),
            _ = &mut *interrupted => break Ok((Observation::Interrupted, None)),
            status = owner.child.wait() => {
                // The clock may cross the deadline while polling child completion itself.
                if Instant::now() >= next_deadline {
                    break expired(&mut owner.child);
                }
                break status.map(|s| (Observation::Pending, Some(s)));
            },
            read = stderr.read(&mut buffer), if !eof => match read {
                Ok(0) => eof = true,
                Ok(n) => push_tail(&mut tail, &buffer[..n]),
                Err(e) => break Err(e),
            }
        }
    };
    owner.cleanup().await?;
    // Drain only available output; an escaped descendant may retain the pipe (outside ownership).
    let drain = async {
        while let Ok(n) = stderr.read(&mut buffer).await {
            if n == 0 {
                break;
            }
            push_tail(&mut tail, &buffer[..n]);
        }
    };
    let _ = tokio::time::timeout(Duration::from_millis(50), drain).await;
    let stderr = crate::redact_secrets(&String::from_utf8_lossy(
        &tail.into_iter().collect::<Vec<_>>(),
    ));
    match result {
        Ok((_, Some(status))) if !matches!(status.code(), Some(0 | 1)) => Err(WaitEventError::new("check_failed", format!("predicate ended with {status}; stderr tail: {stderr}"), "Fix the predicate; exit 0 means ready, exit 1 only means not ready, other exits/signals are errors.")),
        Ok((_, Some(status))) if status.success() => Ok(Observation::Ready(WaitEvidence::Command { exit_code: 0 })),
        Ok((observation, _)) => Ok(observation),
        Err(e) => Err(WaitEventError::new(if e.kind() == std::io::ErrorKind::TimedOut { "check_timeout" } else { "check_failed" }, format!("{e}; stderr tail: {stderr}"), "Keep the predicate local and cheap; finish within the fixed 10-second check budget.")),
    }
}
fn push_tail(tail: &mut VecDeque<u8>, bytes: &[u8]) {
    for &byte in bytes {
        if tail.len() == 4096 {
            tail.pop_front();
        }
        tail.push_back(byte);
    }
}
async fn sleep_until(deadline: Option<Instant>) {
    match deadline {
        Some(d) => tokio::time::sleep_until(d).await,
        None => std::future::pending().await,
    }
}

/// One local observation loop; cancellation never touches a producer or any run.
pub async fn wait_event(
    condition: WaitCondition,
    timeout: Option<Duration>,
    interrupted: impl Future<Output = ()>,
) -> WaitEvent {
    let started = Instant::now();
    if timeout == Some(Duration::ZERO) {
        return WaitEvent::failure(
            started,
            None,
            WaitEventError::invalid("event timeout must be at least 1 second"),
        );
    }
    let deadline = match timeout {
        Some(t) => match started.checked_add(t) {
            Some(d) => Some(d),
            None => {
                return WaitEvent::failure(
                    started,
                    None,
                    WaitEventError::invalid("event timeout is too large"),
                )
            }
        },
        None => None,
    };
    let admission = match Admission::resolve(condition).await {
        Ok(a) => a,
        Err(e) => return WaitEvent::failure(started, None, e),
    };
    tokio::pin!(interrupted);
    let result = loop {
        if deadline.is_some_and(|d| Instant::now() >= d) {
            break Ok(Observation::Deadline);
        }
        let observation = match &admission.condition {
            WaitCondition::File { path, .. } => tokio::select! {
                biased;
                _ = &mut interrupted => Ok(Observation::Interrupted),
                _ = sleep_until(deadline) => Ok(Observation::Deadline),
                metadata = tokio::fs::metadata(path) => match metadata {
                    Ok(m) if m.is_file() => Ok(Observation::Ready(WaitEvidence::File { path: path.clone(), file_type: RegularFile::Regular })),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Observation::Pending),
                    other => Err(WaitEventError::new("file_observation_failed", format!("cannot observe regular file {path}: {}", match other { Ok(_) => "target is not a regular file".into(), Err(e) => e.to_string() }), "Use a regular file path readable by this Unix user; fix path permissions or the producer.")),
                }
            },
            WaitCondition::Command { argv, .. } => {
                check_command(&admission, argv, deadline, &mut interrupted.as_mut()).await
            }
        };
        match observation {
            Ok(Observation::Pending) => (),
            terminal => break terminal,
        }
        tokio::select! {
            _ = &mut interrupted => break Ok(Observation::Interrupted),
            _ = sleep_until(deadline) => break Ok(Observation::Deadline),
            _ = tokio::time::sleep(Duration::from_secs(1)) => (),
        }
    };
    let (outcome, evidence, error) = match result {
        Ok(Observation::Ready(e)) => (WaitOutcomeKind::Ready, Some(e), None),
        Ok(Observation::Deadline) => (WaitOutcomeKind::NotReady, None, None),
        Ok(Observation::Interrupted) => (
            WaitOutcomeKind::Error,
            None,
            Some(WaitEventError::new(
                "interrupted",
                "event waiter interrupted; owned checks stopped",
                "The producer was not cancelled; leave continuation to your caller.",
            )),
        ),
        Err(e) => (WaitOutcomeKind::Error, None, Some(e)),
        Ok(Observation::Pending) => unreachable!(),
    };
    WaitEvent {
        schema: WaitEventVersion::V1,
        outcome,
        elapsed_ms: started.elapsed().as_millis().min(u64::MAX as u128) as u64,
        condition: Some(admission.condition),
        evidence,
        error,
    }
}
