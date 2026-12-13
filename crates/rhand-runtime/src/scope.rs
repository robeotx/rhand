//! Opt-in independent lifetime with operator-allocated limits, checked before native spawn.
use crate::store::RunHandle;
use rhand_core::RhandError;
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ScopeLimits {
    pub memory_max_bytes: u64,
    pub memory_swap_max_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Custody {
    /// `inherited` or `independent`; neither mode promises survival of logout or reboot.
    pub mode: String,
    pub ready: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cgroup: Option<String>,
    /// Read back from this cgroup; null means unlimited or unavailable, not zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_max_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_swap_max_bytes: Option<u64>,
}

pub(crate) fn refusal(reason: impl std::fmt::Display) -> RhandError {
    RhandError::Other(format!("detached_launch_failed: --own-scope requires Linux, a working systemd user manager and delegated cgroup-v2 memory control: {reason}. Check `systemctl --user status` and memory-controller delegation; no unbounded fallback was launched"))
}

pub(crate) fn parent_slice() -> Result<String, RhandError> {
    if !cfg!(target_os = "linux") {
        return Err(refusal(
            "independent scopes are unavailable on this operating system",
        ));
    }
    let membership = std::fs::read_to_string("/proc/self/cgroup").map_err(refusal)?;
    let group = membership
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .ok_or_else(|| refusal("cgroup v2 membership is unavailable"))?;
    let end = group
        .rfind(".slice/")
        .map(|i| i + ".slice/".len())
        .ok_or_else(|| {
            refusal("cannot prove a containing systemd slice; launch from a systemd user scope")
        })?;
    Ok(group[..end].into())
}

pub(crate) fn observe(
    handle: &RunHandle,
    limits: Option<ScopeLimits>,
    parent_slice: Option<&str>,
) -> Result<Custody, RhandError> {
    let cgroup = process_cgroup(std::process::id());
    let root = cgroup
        .as_ref()
        .map(|group| Path::new("/sys/fs/cgroup").join(group.trim_start_matches('/')));
    let read_limit = |file: &str| {
        root.as_ref()
            .and_then(|root| std::fs::read_to_string(root.join(file)).ok())
            .and_then(|s| s.trim().parse::<u64>().ok())
    };
    let custody = Custody {
        mode: if limits.is_some() {
            "independent"
        } else {
            "inherited"
        }
        .into(),
        ready: true,
        cgroup,
        memory_max_bytes: read_limit("memory.max"),
        memory_swap_max_bytes: read_limit("memory.swap.max"),
    };
    if let Some(limits) = limits {
        if !cfg!(target_os = "linux") {
            return Err(refusal(
                "independent scopes are unavailable on this operating system",
            ));
        }
        if !custody
            .cgroup
            .as_ref()
            .is_some_and(|group| group.ends_with(&format!("/rhand-{}.scope", handle.run_id)))
        {
            return Err(refusal("the supervisor did not enter its requested scope"));
        }
        if !parent_slice.is_some_and(|slice| {
            custody
                .cgroup
                .as_ref()
                .is_some_and(|group| group == &format!("{slice}rhand-{}.scope", handle.run_id))
        }) {
            return Err(refusal("cannot verify retention of the caller's containing slice and its ancestor controls"));
        }
        if custody.memory_max_bytes != Some(limits.memory_max_bytes)
            || custody.memory_swap_max_bytes != Some(limits.memory_swap_max_bytes)
        {
            return Err(refusal(
                "kernel memory.max or memory.swap.max differs from the operator allocation",
            ));
        }
    }
    Ok(custody)
}

pub(crate) fn process_cgroup(pid: u32) -> Option<String> {
    let membership = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    membership.lines().find_map(|line| {
        line.strip_prefix("0::")
            .filter(|path| path.starts_with('/'))
            .map(str::to_owned)
    })
}

pub(crate) fn live_independent_cgroup(handle: &RunHandle) -> Result<String, RhandError> {
    use crate::store::{same_boot, same_process, Lifecycle};
    let state = handle.state()?;
    let reject = |reason: &str| {
        RhandError::Config(format!(
            "freeze_unverified: {} needs a live, verified independent scope ({reason}). Inspect `rhand status {}`; start a detached run with --own-scope to get independent custody.",
            handle.run_id, handle.run_id,
        ))
    };
    if !matches!(state.state, Lifecycle::Accepted | Lifecycle::Running) {
        return Err(reject("the run is no longer live"));
    }
    same_boot(&state).map_err(|why| reject(&why))?;
    let custody = state
        .custody
        .filter(|c| c.ready && c.mode == "independent")
        .ok_or_else(|| reject("independent custody is absent"))?;
    let cgroup = custody
        .cgroup
        .filter(|path| path.ends_with(&format!("/rhand-{}.scope", handle.run_id)))
        .ok_or_else(|| reject("the recorded cgroup is not this run's scope"))?;
    let pid = state
        .pid
        .ok_or_else(|| reject("supervisor PID is absent"))?;
    if state.pid_start.is_none()
        || !same_process(pid, state.pid_start)
        || process_cgroup(pid).as_deref() != Some(cgroup.as_str())
        || !same_process(pid, state.pid_start)
    {
        return Err(reject("supervisor or cgroup identity changed"));
    }
    Ok(cgroup)
}

/// Only this run's independent scope can establish its OOM cause. Never guess from SIGKILL.
pub(crate) fn oom_failure(
    handle: &RunHandle,
    custody: Option<&Custody>,
) -> Option<rhand_core::Failure> {
    let custody = custody.filter(|c| c.mode == "independent" && c.ready)?;
    let group = custody.cgroup.as_deref()?;
    if !group.starts_with('/')
        || !group.ends_with(&format!("/rhand-{}.scope", handle.run_id))
        || Path::new(group)
            .components()
            .any(|p| matches!(p, std::path::Component::ParentDir))
    {
        return None;
    }
    let events = std::fs::read_to_string(
        Path::new("/sys/fs/cgroup")
            .join(group.trim_start_matches('/'))
            .join("memory.events"),
    )
    .ok()?;
    if !events.lines().any(|line| {
        let mut fields = line.split_whitespace();
        fields.next() == Some("oom_kill")
            && fields
                .next()
                .and_then(|v| v.parse::<u64>().ok())
                .is_some_and(|n| n > 0)
    }) {
        return None;
    }
    let cap = custody
        .memory_max_bytes
        .map(|bytes| format!("--scope-memory-mib {}", bytes / (1024 * 1024)))
        .unwrap_or_else(|| "memory cap unavailable".into());
    let mut failure = rhand_core::Failure::new(
        rhand_core::FailureClass::ResourceExhausted,
        format!("scope {group} was OOM-killed ({cap}; memory.events oom_kill > 0); retry with a larger allocation or reduce memory use"),
        "supervisor",
    );
    failure.native_code = Some("oom_killed".into());
    failure.retryable = true;
    Some(failure)
}

/// Launch failure must terminate the whole scope, independent of the launcher's PID model.
/// Bound each manager call so unavailable or unresponsive containment cannot hang rollback.
pub(crate) fn stop(run_id: &str) -> Result<(), String> {
    let unit = format!("rhand-{run_id}.scope");
    let mut errors = Vec::new();
    for args in [
        vec!["kill", "--signal=SIGKILL", "--kill-whom=all", &unit],
        vec!["stop", &unit],
    ] {
        if let Err(error) = control(&args) {
            errors.push(error);
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

pub(crate) fn control(args: &[&str]) -> Result<(), String> {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};
    let mut child = Command::new("systemctl")
        .args(["--user", "--no-ask-password"])
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("systemctl {}: {e}", args.join(" ")))?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => {
                let output = child.wait_with_output().map_err(|e| e.to_string())?;
                return if output.status.success() {
                    Ok(())
                } else {
                    Err(format!(
                        "systemctl {}: {}: {}",
                        args.join(" "),
                        output.status,
                        String::from_utf8_lossy(&output.stderr)
                            .chars()
                            .take(2048)
                            .collect::<String>()
                            .trim()
                    ))
                };
            }
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            status => {
                let killed = child.kill();
                let reaped = child.wait();
                return Err(format!("systemctl {} did not complete within 5s ({status:?}); stop: {killed:?}; reap: {reaped:?}", args.join(" ")));
            }
        }
    }
}
