//! Managed native writers share an inode independently of the rhand run store.
use crate::store::{boot_id, pid_alive, proc_start_time, proc_stat};
use rhand_core::{CommandSpec, Failure, FailureClass, Harness, LocatorKind, RunRequest};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::ffi::{CStr, CString};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

#[derive(Serialize, Deserialize)]
struct Owner {
    pid: u32,
    start: u64,
    boot: String,
    run_id: String,
    child: Option<(u32, Option<u64>)>,
}

pub(crate) struct SessionLock {
    file: File,
    path: PathBuf,
    owner: Owner,
    session_id: String,
}

fn refusal(code: &str, message: impl Into<String>) -> Failure {
    let mut failure = Failure::new(FailureClass::InvalidRequest, message, "supervisor");
    failure.native_code = Some(code.into());
    failure.retryable = code == "session_busy";
    failure
}

fn busy(session_id: &str, detail: &str) -> Failure {
    refusal("session_busy", format!(
        "native session '{session_id}' already has a managed writer ({detail}); wait for that run's native process and capture cleanup to finish, or cancel its owning rhand run before resuming"
    ))
}

fn session_identity(harness: &str, id: &str, requested: bool) -> Result<String, Failure> {
    let uuid = id.len() == 36
        && id.bytes().enumerate().all(|(index, byte)| {
            if [8, 13, 18, 23].contains(&index) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        });
    if requested && matches!(harness, "codex" | "gemini") && !uuid {
        return Err(refusal("session_identity_unverified", format!(
            "cannot serialize native session alias '{id}' for {harness}: a name, prefix, latest selector or index can refer to another writer's session; use --resume-run <run_id> or the exact native_session_id UUID instead"
        )));
    }
    Ok(
        if uuid && matches!(harness, "codex" | "claude" | "gemini" | "muse") {
            id.to_ascii_lowercase()
        } else {
            id.into()
        },
    )
}

fn private(metadata: &std::fs::Metadata, directory: bool) -> std::io::Result<()> {
    let expected_type = if directory {
        metadata.is_dir()
    } else {
        metadata.is_file()
    };
    if !expected_type
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o077 != 0
        || (!directory && metadata.nlink() != 1)
    {
        return Err(std::io::Error::other("session locks require an owned private directory (0700) and singly linked regular private files (0600); inspect the lock path and repair its ownership/permissions"));
    }
    Ok(())
}

fn lock_path(harness: &str, home: &Path, session_id: &str) -> PathBuf {
    // Fixed per-uid roots serialize different HOME/RHAND_HOME/TMPDIR values. The verified
    // runtime root prevents another user pre-creating our directory in shared /tmp.
    let uid = unsafe { libc::geteuid() };
    let runtime = PathBuf::from(format!("/run/user/{uid}"));
    let verified = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&runtime)
        .and_then(|directory| private(&directory.metadata()?, true))
        .is_ok();
    let directory = if verified {
        runtime.join("rhand-session-locks")
    } else {
        PathBuf::from(format!("/tmp/rhand-session-locks-{uid}"))
    };
    let mut digest = Sha256::new();
    for value in [
        harness.as_bytes(),
        home.as_os_str().as_bytes(),
        session_id.as_bytes(),
    ] {
        digest.update((value.len() as u64).to_le_bytes());
        digest.update(value);
    }
    directory.join(format!("{:x}.lock", digest.finalize()))
}

fn lock_file(path: &Path) -> std::io::Result<File> {
    let name = CString::new(path.file_name().unwrap().as_bytes()).unwrap();
    open_lock(path.parent().unwrap(), &name)
}

fn unverified(path: &Path, error: impl std::fmt::Display) -> Failure {
    refusal("session_lock_unverified", format!(
        "cannot establish exclusive native-session ownership at {}: {error}; inspect this exact lock file and its ownership/permissions before retrying; do not unlink a lock inode while callers may have it open", path.display()
    ))
}

fn open_lock(directory: &Path, name: &CStr) -> std::io::Result<File> {
    match std::fs::DirBuilder::new().mode(0o700).create(directory) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let dir = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(directory)?;
    private(&dir.metadata()?, true)?;
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDWR | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let file = unsafe { File::from_raw_fd(fd) };
    private(&file.metadata()?, false)?;
    Ok(file)
}

fn canonical_home(path: &Path) -> std::io::Result<PathBuf> {
    match std::fs::canonicalize(path) {
        Ok(path) => Ok(path),
        // Fresh native homes may not exist yet; resolve the existing ancestor without writes.
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound && path.file_name().is_some() =>
        {
            if std::fs::symlink_metadata(path).is_ok() {
                return Err(error);
            }
            Ok(canonical_home(path.parent().unwrap())?.join(path.file_name().unwrap()))
        }
        Err(error) => Err(error),
    }
}

fn process_group(pid: u32) -> std::io::Result<libc::pid_t> {
    // SAFETY: getpgid takes only an integer and never signals the process.
    let group = unsafe { libc::getpgid(pid as libc::pid_t) };
    if group < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(group)
    }
}

fn outside_group(group: u32, observed: std::io::Result<libc::pid_t>) -> bool {
    match observed {
        Ok(actual) => actual != group as libc::pid_t,
        Err(error) => error.raw_os_error() == Some(libc::ESRCH),
    }
}

fn group_alive(group: u32) -> std::io::Result<bool> {
    for entry in std::fs::read_dir("/proc")? {
        let entry = entry?;
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        match proc_stat(pid) {
            Some(stat) if stat.pgrp == group && !stat.exited() => return Ok(true),
            Some(_) => {}
            None => match entry.metadata() {
                Ok(metadata) if metadata.uid() == unsafe { libc::geteuid() } => {
                    if !outside_group(group, process_group(pid)) {
                        return Err(std::io::Error::other(format!(
                            "cannot verify owned process {pid} while checking prior native group {group}"
                        )));
                    }
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            },
        }
    }
    Ok(false)
}

pub(crate) fn native_home(
    harness: &dyn Harness,
    req: &RunRequest,
    spec: &CommandSpec,
    env: &BTreeMap<String, String>,
) -> Result<PathBuf, Failure> {
    let unresolved = |detail: String| {
        refusal("session_home_unverified", format!(
        "cannot safely serialize native resume for '{}': {detail}; use a harness with a declared native session home and a readable home path", req.harness))
    };
    let Some(home) = harness.home() else {
        // No home facts means one conservative per-user scope, never an invented path.
        return Ok(PathBuf::from("<undeclared-home>"));
    };
    let locator = [
        LocatorKind::Sessions,
        LocatorKind::Data,
        LocatorKind::Config,
    ]
    .into_iter()
    .find_map(|kind| home.locators.iter().find(|locator| locator.kind == kind))
    .ok_or_else(|| unresolved("adapter declares no session/data/config home".into()))?;
    let (path, _) = crate::host::resolve_locator(locator, env)
        .ok_or_else(|| unresolved("effective child environment has no native home".into()))?;
    let path =
        if path.is_absolute() {
            path
        } else {
            let cwd =
                spec.cwd.as_ref().or(req.cwd.as_ref()).cloned().unwrap_or(
                    std::env::current_dir().map_err(|error| unresolved(error.to_string()))?,
                );
            cwd.join(path)
        };
    canonical_home(&path).map_err(|error| unresolved(format!("{}: {error}", path.display())))
}

/// Read-only admission: no lock directory/file access, process inspection or writes.
pub(crate) fn validate_resume(
    harness: &dyn Harness,
    req: &RunRequest,
    spec: &CommandSpec,
    env: &BTreeMap<String, String>,
) -> Result<(), Failure> {
    if let Some(id) = &req.resume {
        session_identity(&req.harness, id, true)?;
        native_home(harness, req, spec, env)?;
    }
    Ok(())
}

impl SessionLock {
    pub(crate) fn acquire(
        harness: &dyn Harness,
        req: &RunRequest,
        spec: &CommandSpec,
        env: &BTreeMap<String, String>,
        session_id: &str,
        requested: bool,
        run_id: &str,
    ) -> Result<Self, Failure> {
        let session_id = session_identity(&req.harness, session_id, requested)?;
        let home = native_home(harness, req, spec, env)?;
        let path = lock_path(&req.harness, &home, &session_id);
        let unverified = |error: std::io::Error| unverified(&path, error);
        let mut file = lock_file(&path).map_err(unverified)?;
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let error = std::io::Error::last_os_error();
            return Err(if error.raw_os_error() == Some(libc::EWOULDBLOCK) {
                busy(
                    &session_id,
                    "another supervisor or native child holds its lock",
                )
            } else {
                unverified(error)
            });
        }
        let mut bytes = Vec::new();
        (&mut file)
            .take(16 * 1024)
            .read_to_end(&mut bytes)
            .map_err(unverified)?;
        let boot = boot_id()
            .ok_or_else(|| unverified(std::io::Error::other("cannot read boot identity")))?;
        if !bytes.is_empty() {
            let claim = bytes
                .len()
                .checked_sub(8)
                .filter(|&offset| &bytes[offset..offset + 4] == b"\nPID");
            let mut previous: Owner =
                serde_json::from_slice(&bytes[..claim.unwrap_or(bytes.len())])
                    .map_err(|error| unverified(std::io::Error::other(error)))?;
            if let Some(offset) = claim {
                previous.child = Some((
                    u32::from_le_bytes(bytes[offset + 4..].try_into().unwrap()),
                    None,
                ));
            }
            if previous.boot == boot {
                if let Some((pid, start)) = previous.child {
                    let leader = proc_stat(pid);
                    if leader.is_none() && pid_alive(pid) {
                        return Err(unverified(std::io::Error::other(format!(
                            "prior native pid {pid} is alive but its identity is unreadable"
                        ))));
                    }
                    let same_leader = leader.is_some_and(|stat| {
                        start.is_none_or(|start| stat.start == start) && !stat.exited()
                    });
                    let leader_reused =
                        leader.is_some_and(|stat| start.is_some_and(|start| stat.start != start));
                    if same_leader || (!leader_reused && group_alive(pid).map_err(unverified)?) {
                        return Err(busy(
                            &session_id,
                            &format!(
                                "prior run {} still has native processes in group {pid}",
                                previous.run_id
                            ),
                        ));
                    }
                }
            }
        }
        let pid = std::process::id();
        let owner = Owner {
            pid,
            start: proc_start_time(pid).ok_or_else(|| {
                unverified(std::io::Error::other("cannot read supervisor identity"))
            })?,
            boot,
            run_id: run_id.into(),
            child: None,
        };
        let mut lock = Self {
            file,
            path: path.clone(),
            owner,
            session_id,
        };
        lock.record().map_err(unverified)?;
        Ok(lock)
    }

    fn record(&mut self) -> std::io::Result<()> {
        let bytes = serde_json::to_vec(&self.owner)?;
        self.file.seek(SeekFrom::Start(0))?;
        self.file.write_all(&bytes)?;
        self.file.set_len(bytes.len() as u64)?;
        self.file.sync_data()
    }

    pub(crate) fn child_started(&mut self, pid: u32) -> std::io::Result<()> {
        self.owner.child = match proc_stat(pid) {
            Some(stat) => Some((pid, Some(stat.start))),
            None if pid_alive(pid) => {
                return Err(std::io::Error::other(
                    "native child is alive but its identity is unreadable",
                ))
            }
            None if group_alive(pid)? => Some((pid, None)),
            None => None,
        };
        self.record()
    }

    pub(crate) fn cleanup_finished(&mut self) -> std::io::Result<()> {
        let Some((pid, start)) = self.owner.child else {
            return Ok(());
        };
        let leader = proc_stat(pid);
        if leader
            .is_some_and(|stat| !stat.exited() && start.is_none_or(|start| stat.start == start))
        {
            return Ok(());
        }
        if leader.is_none() && pid_alive(pid) {
            return Err(std::io::Error::other(
                "native identity is unreadable after cleanup",
            ));
        }
        let reused = leader.is_some_and(|stat| start.is_some_and(|start| stat.start != start));
        if !reused && group_alive(pid)? {
            return Ok(());
        }
        self.owner.child = None;
        self.record()
    }

    pub(crate) fn fd(&self) -> RawFd {
        self.file.as_raw_fd()
    }

    pub(crate) fn failure(&self, error: impl std::fmt::Display) -> Failure {
        unverified(&self.path, error)
    }

    pub(crate) fn refresh(&self) -> std::io::Result<()> {
        self.file
            .set_times(std::fs::FileTimes::new().set_modified(std::time::SystemTime::now()))
    }

    pub(crate) fn refresh_warning(&self, error: std::io::Error) -> String {
        format!("native-session lock mtime refresh failed at {}: {error}; flock remains held; ageing protection may be degraded", self.path.display())
    }

    /// Only async-signal-safe syscalls: called after fork and before native exec.
    pub(crate) unsafe fn claim_child(fd: RawFd) -> std::io::Result<()> {
        let mut claim = *b"\nPID\0\0\0\0";
        claim[4..].copy_from_slice(&(libc::getpid() as u32).to_le_bytes());
        if libc::lseek(fd, 0, libc::SEEK_END) == -1 {
            return Err(std::io::Error::last_os_error());
        }
        let written = libc::write(fd, claim.as_ptr().cast(), claim.len());
        if written < 0 {
            return Err(std::io::Error::last_os_error());
        }
        if written != claim.len() as isize {
            return Err(std::io::Error::from_raw_os_error(libc::EIO));
        }
        if libc::fsync(fd) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
    pub(crate) fn matches(&self, harness: &str, id: &str) -> bool {
        session_identity(harness, id, false).is_ok_and(|id| self.session_id == id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::os::unix::process::CommandExt;

    #[test]
    fn unreadable_stat_requires_proof_of_nonmembership() {
        let group = 123;
        assert!(outside_group(group, Ok(456)));
        assert!(outside_group(
            group,
            Err(std::io::Error::from_raw_os_error(libc::ESRCH))
        ));
        assert!(!outside_group(group, Ok(group as i32)));
        for error in [libc::EPERM, libc::EACCES, libc::EIO] {
            assert!(!outside_group(
                group,
                Err(std::io::Error::from_raw_os_error(error))
            ));
        }
    }

    #[test]
    fn process_groups_remain_distinct() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        let group = child.id();
        let member = process_group(group);
        let other = process_group(std::process::id());
        let alive = group_alive(group);
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(member.unwrap(), group as i32);
        assert!(outside_group(group, other));
        assert!(alive.unwrap());
    }

    // Concurrent forks inherit O_CLOEXEC lock descriptors until exec, even from other tests.
    // After our drop, wait only for that transient flock EWOULDBLOCK refusal to clear.
    fn reacquire_after_drop(
        mut acquire: impl FnMut() -> Result<SessionLock, Failure>,
    ) -> Result<SessionLock, Failure> {
        let mut result = acquire();
        for _ in 1..100 {
            if !matches!(&result, Err(failure)
                if failure.native_code.as_deref() == Some("session_busy")
                    && failure.message.contains("(another supervisor or native child holds its lock)"))
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
            result = acquire();
        }
        result
    }

    #[test]
    fn verified_runtime_directory_is_preferred_over_shared_tmp() {
        let runtime = PathBuf::from(format!("/run/user/{}", unsafe { libc::geteuid() }));
        let verified = std::fs::symlink_metadata(&runtime)
            .is_ok_and(|metadata| private(&metadata, true).is_ok());
        let scratch = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.tmp");
        std::fs::create_dir_all(&scratch).unwrap();
        let temp = tempfile::tempdir_in(scratch).unwrap();
        let file = lock_file(&lock_path("lock-root-test", temp.path(), "session")).unwrap();
        let actual = std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd())).unwrap();
        let expected = if verified {
            runtime.join("rhand-session-locks")
        } else {
            PathBuf::from(format!("/tmp/rhand-session-locks-{}", unsafe {
                libc::geteuid()
            }))
        };
        assert_eq!(actual.parent().unwrap(), expected);
    }

    #[test]
    fn corrupt_metadata_failure_names_exact_lock_file() {
        let scratch = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.tmp");
        std::fs::create_dir_all(&scratch).unwrap();
        let temp = tempfile::tempdir_in(scratch).unwrap();
        let env = BTreeMap::from([(
            "CODEX_HOME".into(),
            temp.path().join("native").display().to_string(),
        )]);
        let request = RunRequest {
            harness: "codex".into(),
            ..Default::default()
        };
        let spec = CommandSpec::default();
        let id = "aabbccdd-1234-5678-9012-aabbccddeeff";
        let lock = SessionLock::acquire(
            &rhand_codex::Codex,
            &request,
            &spec,
            &env,
            id,
            false,
            "metadata-owner",
        )
        .unwrap();
        let path = std::fs::read_link(format!("/proc/self/fd/{}", lock.fd())).unwrap();
        let original = std::fs::read(&path).unwrap();
        drop(lock);
        std::fs::write(&path, "incomplete metadata").unwrap();
        let failure = reacquire_after_drop(|| {
            SessionLock::acquire(
                &rhand_codex::Codex,
                &request,
                &spec,
                &env,
                id,
                false,
                "contender",
            )
        })
        .err()
        .unwrap();
        // Restore this test's unique inode before asserting; never unlink a flock inode.
        std::fs::write(&path, original).unwrap();
        assert_eq!(
            failure.native_code.as_deref(),
            Some("session_lock_unverified")
        );
        assert!(
            failure.message.contains(path.to_str().unwrap()),
            "{}",
            failure.message
        );
    }

    #[test]
    fn refresh_updates_held_inode_mtime_without_rewriting_ownership() {
        let scratch = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.tmp");
        std::fs::create_dir_all(&scratch).unwrap();
        let temp = tempfile::tempdir_in(scratch).unwrap();
        let env = BTreeMap::from([(
            "CODEX_HOME".into(),
            temp.path().join("native").display().to_string(),
        )]);
        let request = RunRequest {
            harness: "codex".into(),
            ..Default::default()
        };
        let lock = SessionLock::acquire(
            &rhand_codex::Codex,
            &request,
            &CommandSpec::default(),
            &env,
            "aabbccdd-1234-5678-9012-aabbccddeeff",
            false,
            "mtime-owner",
        )
        .unwrap();
        let bytes = std::fs::read(&lock.path).unwrap();
        let inode = lock.file.metadata().unwrap().ino();
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1);
        lock.file
            .set_times(std::fs::FileTimes::new().set_modified(old))
            .unwrap();
        lock.refresh().unwrap();
        assert!(lock.file.metadata().unwrap().modified().unwrap() > old);
        assert_eq!(lock.file.metadata().unwrap().ino(), inode);
        assert_eq!(std::fs::read(&lock.path).unwrap(), bytes);
    }

    #[test]
    fn lock_files_refuse_links_and_nonprivate_permissions_without_touching_target() {
        let scratch = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.tmp");
        std::fs::create_dir_all(&scratch).unwrap();
        let temp = tempfile::tempdir_in(scratch).unwrap();
        let root = temp.path();
        let name = CString::new("session.lock").unwrap();
        let file = open_lock(&root.join("locks"), &name).unwrap();
        assert_eq!(file.metadata().unwrap().mode() & 0o777, 0o600);
        drop(file);
        symlink(root.join("locks"), root.join("dir-link")).unwrap();
        assert!(open_lock(&root.join("dir-link"), &name).is_err());
        let target = root.join("target");
        std::fs::write(&target, "untouched").unwrap();
        symlink(&target, root.join("locks/link.lock")).unwrap();
        assert!(open_lock(&root.join("locks"), &CString::new("link.lock").unwrap()).is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "untouched");
        std::fs::set_permissions(
            root.join("locks/session.lock"),
            std::fs::Permissions::from_mode(0o640),
        )
        .unwrap();
        assert!(open_lock(&root.join("locks"), &name).is_err());
        std::fs::set_permissions(
            root.join("locks/session.lock"),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        std::fs::hard_link(root.join("locks/session.lock"), root.join("second-link")).unwrap();
        assert!(open_lock(&root.join("locks"), &name).is_err());
        std::fs::set_permissions(root.join("locks"), std::fs::Permissions::from_mode(0o750))
            .unwrap();
        assert!(open_lock(&root.join("locks"), &name).is_err());
    }

    #[test]
    fn native_aliases_refuse_without_imposing_uuid_on_opaque_adapters() {
        for harness in ["codex", "gemini"] {
            for alias in ["latest", "1", "named-thread", "01abcdef"] {
                assert_eq!(
                    session_identity(harness, alias, true)
                        .unwrap_err()
                        .native_code
                        .as_deref(),
                    Some("session_identity_unverified")
                );
            }
            assert_eq!(
                session_identity(harness, "AABBCCDD-1234-5678-9012-AABBCCDDEEFF", true).unwrap(),
                "aabbccdd-1234-5678-9012-aabbccddeeff"
            );
        }
        assert_eq!(
            session_identity("cursor", "opaque-ID", true).unwrap(),
            "opaque-ID"
        );
        assert_eq!(session_identity("codex", "T1", false).unwrap(), "T1");
    }

    #[test]
    fn already_reaped_native_process_needs_no_live_owner_record() {
        let scratch = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.tmp");
        std::fs::create_dir_all(&scratch).unwrap();
        let temp = tempfile::tempdir_in(scratch).unwrap();
        let env = BTreeMap::from([(
            "CODEX_HOME".into(),
            temp.path().join("native").display().to_string(),
        )]);
        let request = RunRequest {
            harness: "codex".into(),
            ..Default::default()
        };
        let spec = CommandSpec::default();
        let id = "aabbccdd-1234-5678-9012-aabbccddeeff";
        let mut lock = SessionLock::acquire(
            &rhand_codex::Codex,
            &request,
            &spec,
            &env,
            id,
            false,
            "fast-owner",
        )
        .unwrap();
        let mut native = std::process::Command::new("/bin/true")
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = native.id();
        assert!(native.wait().unwrap().success());
        lock.child_started(pid).unwrap();
        assert!(lock.owner.child.is_none());
        let mut native = std::process::Command::new("/bin/true")
            .process_group(0)
            .spawn()
            .unwrap();
        lock.child_started(native.id()).unwrap();
        assert!(native.wait().unwrap().success());
        lock.cleanup_finished().unwrap();
        assert!(lock.owner.child.is_none());
        drop(lock);
        assert!(reacquire_after_drop(|| {
            SessionLock::acquire(
                &rhand_codex::Codex,
                &request,
                &spec,
                &env,
                id,
                false,
                "next-owner",
            )
        })
        .is_ok());
    }

    #[test]
    fn pre_exec_pid_claim_protects_writer_before_full_parent_identity_record() {
        let scratch = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.tmp");
        std::fs::create_dir_all(&scratch).unwrap();
        let temp = tempfile::tempdir_in(scratch).unwrap();
        let env = BTreeMap::from([(
            "CODEX_HOME".into(),
            temp.path().join("native").display().to_string(),
        )]);
        let request = RunRequest {
            harness: "codex".into(),
            ..Default::default()
        };
        let spec = CommandSpec::default();
        let id = "aabbccdd-1234-5678-9012-aabbccddeeff";
        let lock = SessionLock::acquire(
            &rhand_codex::Codex,
            &request,
            &spec,
            &env,
            id,
            false,
            "claim-owner",
        )
        .unwrap();
        let fd = lock.fd();
        let mut command = std::process::Command::new("/bin/sleep");
        command.arg("8").process_group(0);
        unsafe {
            command.pre_exec(move || SessionLock::claim_child(fd));
        }
        let mut native = command.spawn().unwrap();
        // CLOEXEC is retained here: only the pre-exec claim survives, with no full parent
        // child_started record and no native flock descriptor.
        drop(lock);
        let refusal = SessionLock::acquire(
            &rhand_codex::Codex,
            &request,
            &spec,
            &env,
            id,
            false,
            "contender",
        )
        .err();
        native.kill().unwrap();
        native.wait().unwrap();
        assert_eq!(
            refusal.unwrap().native_code.as_deref(),
            Some("session_busy")
        );
        assert!(reacquire_after_drop(|| {
            SessionLock::acquire(
                &rhand_codex::Codex,
                &request,
                &spec,
                &env,
                id,
                false,
                "recovered",
            )
        })
        .is_ok());
    }
}
