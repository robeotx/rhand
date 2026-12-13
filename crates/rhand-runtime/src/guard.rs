//! A process-group guard. The run's process group must not outlive a
//! supervisor that dies without cleaning up (SIGKILL, OOM, a dropped future);
//! PDEATHSIG covers only the direct child.
//!
//! The guard is `/bin/sh` placed INTO the owned group, blocked reading a pipe
//! whose write end only the supervisor process holds (CLOEXEC, never written).
//! When the supervisor is gone the read hits EOF and the guard TERMs its group,
//! waits `grace`, then KILLs it (itself included). It ignores TERM/INT/HUP/QUIT,
//! so the supervisor's own group SIGTERM leaves it armed. No identity check is
//! needed: a pgid cannot be reused while the guard is still a member of it.
//!
//! A normal run keeps the guard armed through the leftover reap (excluding its
//! pid from the count) and calls `disarm()` (SIGKILL + reap) only once
//! the other members are gone, so it is never counted as a leftover. Dropping a
//! `GroupGuard` without disarming closes the write end: the guard fires.

use std::io::PipeWriter;
use std::time::Duration;

const SCRIPT: &str = "trap '' TERM INT HUP QUIT; read -r x; \
                      kill -TERM -\"$1\" 2>/dev/null; sleep \"$2\"; kill -KILL -\"$1\" 2>/dev/null";

pub(crate) struct GroupGuard {
    child: Option<tokio::process::Child>,
    _arm: PipeWriter,
}

impl GroupGuard {
    /// Spawn a guard into process group `pgid` (which must exist in this session).
    pub(crate) fn spawn(pgid: u32, grace: Duration) -> std::io::Result<GroupGuard> {
        let pgid_i = i32::try_from(pgid)
            .ok()
            .filter(|p| *p > 0)
            .ok_or_else(|| std::io::Error::other(format!("invalid process group {pgid}")))?;
        let (read, arm) = std::io::pipe()?;
        let child = tokio::process::Command::new("/bin/sh")
            .args(["-c", SCRIPT, "rhand-group-guard"])
            .arg(pgid.to_string())
            .arg(grace.as_secs().max(1).to_string())
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .current_dir("/")
            .stdin(read)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .process_group(pgid_i)
            .kill_on_drop(false)
            .spawn()?;
        Ok(GroupGuard {
            child: Some(child),
            _arm: arm,
        })
    }

    /// The guard's pid (a member of the guarded group), while not yet reaped.
    pub(crate) fn pid(&self) -> Option<u32> {
        self.child.as_ref().and_then(|c| c.id())
    }

    /// Normal end of the owner: kill and reap the guard WITHOUT it firing.
    /// The guard dies before the write end closes (`self` drops after this).
    pub(crate) async fn disarm(mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.start_kill();
            let _ = c.wait().await;
        }
    }
}
