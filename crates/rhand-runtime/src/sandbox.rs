//! Local, quota-free probes declared by adapters. No run files or provider calls.
use rhand_core::{Failure, FailureClass, SandboxProbe};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::{fs::MetadataExt, process::CommandExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

fn key(
    probe: &SandboxProbe,
    env: &BTreeMap<String, String>,
    writer_context: &[u8],
) -> Option<Vec<u8>> {
    let spec = &probe.command;
    let meta = std::fs::metadata(&spec.program).ok()?;
    let mut hash = Sha256::new();
    hash.update(writer_context);
    hash.update(format!(
        "{:?}:{:?}:{:?}:{}:{}:{}:{}:{}",
        spec.program,
        spec.args,
        spec.cwd,
        meta.dev(),
        meta.ino(),
        meta.len(),
        meta.mtime(),
        meta.mtime_nsec()
    ));
    for (k, v) in env.iter().filter(|(k, _)| !k.starts_with("RHAND_")) {
        hash.update(k);
        hash.update([0]);
        hash.update(v);
        hash.update([0]);
    }
    // A changed profile or namespace must not reuse a success from a different context.
    for file in [
        "/proc/sys/kernel/apparmor_restrict_unprivileged_userns",
        "/proc/self/attr/current",
        "/sys/kernel/security/apparmor/profiles",
    ] {
        hash.update(std::fs::read(file).unwrap_or_default());
    }
    for ns in ["user", "net", "mnt"] {
        hash.update(format!(
            "{:?}",
            std::fs::read_link(format!("/proc/self/ns/{ns}"))
        ));
    }
    Some(hash.finalize().to_vec())
}

/// Only successful checks are cached, in this runtime process. A refusal is always
/// rechecked so a human's setup can take effect immediately, including after an upgrade.
pub fn check(
    probe: &SandboxProbe,
    env: &BTreeMap<String, String>,
    fresh: bool,
) -> Result<(), Failure> {
    check_with_context(probe, env, fresh, &[])
}

/// Revalidate writers before executing Muse OR looking up a cached success.
/// This is admission only: it cannot revoke an already loaded kernel grant.
pub fn check_muse(
    probe: &SandboxProbe,
    env: &BTreeMap<String, String>,
    fresh: bool,
) -> Result<(), Failure> {
    if !cfg!(target_os = "linux") {
        return check(probe, env, fresh);
    }
    let uid = unsafe { libc::geteuid() };
    let permissions = muse_path_permissions(&probe.command.program, uid, false)?;
    check_muse_with_permissions(probe, env, fresh, &permissions, uid)
}

fn check_muse_with_permissions(
    probe: &SandboxProbe,
    env: &BTreeMap<String, String>,
    fresh: bool,
    permissions: &[PathPermission],
    uid: u32,
) -> Result<(), Failure> {
    if let Some(failure) = permission_failure(permissions, uid) {
        return Err(failure);
    }
    let context = serde_json::to_vec(permissions).expect("serializable writer evidence");
    check_with_context(probe, env, fresh, &context)
}

fn check_with_context(
    probe: &SandboxProbe,
    env: &BTreeMap<String, String>,
    fresh: bool,
    writer_context: &[u8],
) -> Result<(), Failure> {
    static CACHE: OnceLock<Mutex<HashMap<Vec<u8>, Instant>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    let mut env = env.clone();
    for name in &probe.command.env_unset {
        env.remove(name);
    }
    env.extend(probe.command.env_set.clone());
    let identity = key(probe, &env, writer_context);
    // Share immediate describe/launch/supervisor checks, but do not retain stale
    // authority after an administrator changes a policy we cannot read unprivileged.
    if !fresh
        && identity.as_ref().is_some_and(|k| {
            cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(k)
                .is_some_and(|at| at.elapsed() < Duration::from_secs(1))
        })
    {
        return Ok(());
    }
    let result = execute(probe, &env);
    if result.is_ok() {
        if let Some(key) = identity {
            cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(key, Instant::now());
        }
    }
    result
}

fn execute(probe: &SandboxProbe, env: &BTreeMap<String, String>) -> Result<(), Failure> {
    let spec = &probe.command;
    let mut command = Command::new(&spec.program);
    command
        .args(&spec.args)
        .env_clear()
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .process_group(0);
    if let Some(cwd) = &spec.cwd {
        command.current_dir(cwd);
    }
    #[cfg(target_os = "linux")]
    unsafe {
        let parent = std::process::id() as libc::pid_t;
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::getppid() != parent {
                return Err(std::io::Error::from_raw_os_error(libc::EPIPE));
            }
            Ok(())
        });
    }
    let failed = |detail: String| {
        let mut failure = probe.failure.clone();
        if !(failure.native_code.as_deref() == Some("sandbox_unavailable")
            && failure
                .message
                .starts_with("Muse is blocked by this host's AppArmor restriction ("))
        {
            failure.message.push_str(&format!(" Probe: {detail}"));
        }
        failure
    };
    struct Owned(Option<std::process::Child>);
    impl Owned {
        fn finish(&mut self) -> std::io::Result<std::process::ExitStatus> {
            let mut child = self.0.take().expect("probe still owned");
            let pid = child.id() as libc::pid_t;
            unsafe {
                #[cfg(test)]
                assert_eq!(
                    libc::getpgid(pid),
                    pid,
                    "sandbox probe leader already reaped"
                );
                libc::kill(-pid, libc::SIGKILL);
            }
            child.wait()
        }
    }
    impl Drop for Owned {
        fn drop(&mut self) {
            if self.0.is_some() {
                let _ = self.finish();
            }
        }
    }
    let mut child = command.spawn().map_err(|e| failed(e.to_string()))?;
    let pid = child.id();
    let stderr = child.stderr.take().expect("piped stderr");
    let mut owned = Owned(Some(child));
    let reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        stderr.take(2048).read_to_end(&mut bytes).map(|_| bytes)
    });
    let start = Instant::now();
    let status = loop {
        // WNOWAIT leaves the leader pinning its group until finish kills any descendants.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let flags = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
        if unsafe { libc::waitid(libc::P_PID, pid, &mut info, flags) } != 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ECHILD) {
                owned.0 = None;
            }
            break Err(error.to_string());
        }
        if unsafe { info.si_pid() } != 0 {
            break owned.finish().map_err(|e| e.to_string());
        }
        if start.elapsed() >= Duration::from_secs(5) {
            break Err("local sandbox probe exceeded 5 seconds".into());
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    drop(owned);
    let stderr = reader
        .join()
        .map_err(|_| failed("sandbox probe stderr reader panicked".into()))?
        .map_err(|e| failed(format!("cannot read sandbox probe stderr: {e}")))?;
    match status {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(failed(format!(
            "{status}: {}",
            String::from_utf8_lossy(&stderr).trim()
        ))),
        Err(detail) => Err(failed(detail)),
    }
}

#[derive(Debug, serde::Serialize)]
pub struct PathPermission {
    pub path: PathBuf,
    pub owner_uid: u32,
    pub owner_gid: u32,
    pub mode: String,
    pub unsafe_write: bool,
    pub group_write_reason: Option<String>,
    pub acl_write_reason: Option<String>,
    pub writer_fingerprint: String,
}

struct PrivateGroup {
    gid: u32,
    user: String,
    group: String,
    fingerprint: String,
}

fn system_database(database: &str) -> Result<String, String> {
    let output = std::process::Command::new("/usr/bin/getent")
        .arg(database)
        .output()
        .map_err(|e| format!("Cannot read system {database} database with /usr/bin/getent: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "Cannot read system {database} database: getent exited {}",
            output.status
        ));
    }
    String::from_utf8(output.stdout)
        .map_err(|e| format!("Cannot decode system {database} database: {e}"))
}

fn private_group(
    invoking_uid: u32,
    read_database: impl Fn(&str) -> Result<String, String>,
) -> Result<PrivateGroup, String> {
    let passwd = read_database("passwd")?;
    let groups = read_database("group")?;
    let accounts = passwd
        .lines()
        .map(|line| {
            let fields: Vec<_> = line.split(':').collect();
            if fields.len() != 7 {
                return Err(
                    "Cannot establish private group: malformed system passwd record".to_string(),
                );
            }
            let uid = fields[2]
                .parse::<u32>()
                .map_err(|_| "Invalid uid in system passwd database")?;
            let gid = fields[3]
                .parse::<u32>()
                .map_err(|_| "Invalid gid in system passwd database")?;
            Ok((fields[0], uid, gid))
        })
        .collect::<Result<Vec<_>, String>>()?;
    let invoking: Vec<_> = accounts
        .iter()
        .filter(|(_, uid, _)| *uid == invoking_uid)
        .collect();
    let (user, _, gid) = match invoking.as_slice() {
        [account] => **account,
        _ => return Err(format!("Cannot establish a unique invoking account for uid {invoking_uid} in system passwd database")),
    };
    if accounts.iter().any(|(name, uid, primary_gid)| {
        (*name != user || *uid != invoking_uid) && *primary_gid == gid
    }) {
        return Err(format!(
            "gid {gid} is not private: another account has it as primary gid"
        ));
    }
    let mut group_name = None;
    for line in groups.lines() {
        let fields: Vec<_> = line.split(':').collect();
        if fields.len() != 4 {
            return Err("Cannot establish private group: malformed system group record".into());
        }
        let group_gid = fields[2]
            .parse::<u32>()
            .map_err(|_| "Invalid gid in system group database")?;
        if group_gid == gid {
            if fields[3]
                .split(',')
                .any(|member| !member.is_empty() && member != user)
            {
                return Err(format!(
                    "gid {gid} is not private: its group record lists another supplementary member"
                ));
            }
            group_name = Some(fields[0].to_string());
        }
    }
    let group = group_name
        .ok_or_else(|| format!("Cannot find primary gid {gid} in system group database"))?;
    Ok(PrivateGroup {
        gid,
        user: user.into(),
        group,
        fingerprint: format!("{:x}", Sha256::digest(format!("{passwd}\0{groups}"))),
    })
}

fn unsafe_mode(owner: u32, mode: u32, invoking_uid: u32, private_group: bool) -> bool {
    (owner != 0 && owner != invoking_uid)
        || mode & 0o002 != 0
        || (mode & 0o020 != 0 && !private_group)
}

#[cfg(test)]
fn path_permissions(binary: &Path, invoking_uid: u32) -> Result<Vec<PathPermission>, Failure> {
    path_permissions_with_group(
        binary,
        invoking_uid,
        &private_group(invoking_uid, system_database),
    )
}

fn path_permissions_with_group(
    binary: &Path,
    invoking_uid: u32,
    private_group: &Result<PrivateGroup, String>,
) -> Result<Vec<PathPermission>, Failure> {
    binary.ancestors().map(|path| {
        let metadata = std::fs::metadata(path).map_err(|error| {
            unsafe_path(format!("Cannot establish owner/mode for {}: {error}; setup will not grant this path until its permissions can be verified", path.display()))
        })?;
        let group_is_private = private_group.as_ref().is_ok_and(|group| group.gid == metadata.gid());
        let group_write_reason = if metadata.mode() & 0o020 != 0 {
            Some(match private_group {
                Ok(group) if group_is_private => format!(
                    "Accepted group write: gid {} ({}) is the verified private group of {} (uid {invoking_uid}): primary gid matches, no other supplementary members, no other account has it as primary gid", group.gid, group.group, group.user),
                Ok(group) => format!("Refused group write: gid {} is not the invoking user's primary gid {}", metadata.gid(), group.gid),
                Err(reason) => format!("Refused group write: private group could not be established. {reason}. Check the system group/passwd databases; setup will not assume membership is private"),
            })
        } else { None };
        let acl = acl_evidence(path)?;
        let acl_write_reason = acl_writer(&acl, group_is_private);
        // A directory's size and times move on every entry create/remove, which is not a
        // writer change; its owner, mode and ACL are hashed directly. Files keep them all.
        let content = if metadata.is_dir() {
            (0, 0, 0, 0, 0)
        } else {
            (metadata.len(), metadata.mtime(), metadata.mtime_nsec(), metadata.ctime(), metadata.ctime_nsec())
        };
        let writer_fingerprint = format!("{:x}", Sha256::digest(format!(
            "{}:{}:{}:{}:{}:{}:{}:{}:{}:{}:{acl}:{:?}", metadata.dev(), metadata.ino(),
            content.0, content.1, content.2, content.3, content.4, metadata.mode(),
            metadata.uid(), metadata.gid(),
            private_group.as_ref().map(|g| &g.fingerprint)
        )));
        Ok(PathPermission {
            path: path.into(), owner_uid: metadata.uid(), owner_gid: metadata.gid(),
            mode: format!("{:04o}", metadata.mode() & 0o7777),
            unsafe_write: unsafe_mode(metadata.uid(), metadata.mode(), invoking_uid, group_is_private) || acl_write_reason.is_some(),
            acl_write_reason, writer_fingerprint,
            group_write_reason,
        })
    }).collect()
}

fn acl_evidence(path: &Path) -> Result<String, Failure> {
    let out = Command::new("/usr/bin/getfacl").args(["-cpnE", "--absolute-names", "--"])
        .arg(path).env("LC_ALL", "C").output()
        .map_err(|e| unsafe_path(format!("Cannot inspect ACLs for {}: {e}. Install getfacl (acl package); no executable was probed", path.display())))?;
    if !out.status.success() {
        return Err(unsafe_path(format!(
            "Cannot inspect ACLs for {}: {}",
            path.display(),
            String::from_utf8_lossy(&out.stderr)
        )));
    }
    String::from_utf8(out.stdout)
        .map_err(|e| unsafe_path(format!("Cannot decode ACLs for {}: {e}", path.display())))
}

fn acl_writer(acl: &str, private_group: bool) -> Option<String> {
    if !["user::", "group::", "other::"]
        .iter()
        .all(|prefix| acl.lines().any(|line| line.starts_with(prefix)))
    {
        return Some("Refused incomplete ACL evidence".into());
    }
    for line in acl.lines().filter(|line| !line.is_empty()) {
        let entry = line.strip_prefix("default:").unwrap_or(line);
        let fields: Vec<_> = entry.split(':').collect();
        if fields.len() != 3
            || !matches!(fields[0], "user" | "group" | "other" | "mask")
            || fields[2].len() != 3
            || !fields[2]
                .bytes()
                .zip(b"rwx")
                .all(|(actual, allowed)| actual == b'-' || actual == *allowed)
        {
            return Some(format!("Refused unsupported ACL evidence: {line}"));
        }
        // Refuse named writers even when today's mask suppresses write access.
        if fields[2].contains('w')
            && (!fields[1].is_empty()
                || fields[0] == "other"
                || (fields[0] == "group" && !private_group))
        {
            return Some(format!("Refused foreign/shared ACL writer: {line}"));
        }
    }
    None
}

/// The selected binary and canonical ancestors; installation also checks every
/// matching executable, including names outside the selected-version grammar.
pub fn muse_path_permissions(
    binary: &Path,
    uid: u32,
    all_versions: bool,
) -> Result<Vec<PathPermission>, Failure> {
    let metadata = std::fs::symlink_metadata(binary).map_err(|e| {
        unsafe_path(format!(
            "Cannot inspect selected Muse executable {}: {e}",
            binary.display()
        ))
    })?;
    if !metadata.is_file()
        || metadata.mode() & 0o111 == 0
        || binary.canonicalize().ok().as_deref() != Some(binary)
    {
        return Err(unsafe_path(format!("Selected Muse binary must be a canonical regular executable directly in its installation directory: {}", binary.display())));
    }
    let group = private_group(uid, system_database);
    let mut permissions = path_permissions_with_group(binary, uid, &group)?;
    if all_versions {
        let directory = binary
            .parent()
            .ok_or_else(|| unsafe_path("Muse binary has no installation directory".into()))?;
        for entry in std::fs::read_dir(directory)
            .map_err(|e| unsafe_path(format!("Cannot inspect Muse installation directory: {e}")))?
        {
            let entry = entry
                .map_err(|e| unsafe_path(format!("Cannot inspect Muse directory entry: {e}")))?;
            if entry.path() == binary || !entry.file_name().as_bytes().starts_with(b"muse-bin-") {
                continue;
            }
            let metadata = entry.path().symlink_metadata().map_err(|e| {
                unsafe_path(format!("Cannot inspect {}: {e}", entry.path().display()))
            })?;
            if metadata.file_type().is_symlink() {
                return Err(unsafe_path(format!("Refusing matching symlink {} during installation; inspect its target before granting this directory", entry.path().display())));
            }
            if metadata.is_file() && metadata.mode() & 0o111 != 0 {
                // Ancestors were checked above; keep one entry per matching file.
                permissions
                    .push(path_permissions_with_group(&entry.path(), uid, &group)?.remove(0));
            }
        }
    }
    Ok(permissions)
}

pub fn permission_failure(permissions: &[PathPermission], uid: u32) -> Option<Failure> {
    permissions.iter().find(|p| p.unsafe_write).map(|p| unsafe_path(format!(
        "Unsafe Muse path: {} has owner uid={}, gid={} and mode={}. Every component must be owned by uid {uid} or root, forbid world-write, allow group-write only for a verified private primary group, and have no foreign ACL writers. {} {} No permissions were changed; no executable was probed.",
        p.path.display(), p.owner_uid, p.owner_gid, p.mode,
        p.group_write_reason.as_deref().unwrap_or(""), p.acl_write_reason.as_deref().unwrap_or("")
    )))
}

fn unsafe_path(message: String) -> Failure {
    let mut failure = Failure::new(FailureClass::InvalidRequest, message, "sandbox_preflight");
    failure.native_code = Some("unsafe_sandbox_path".into());
    failure
}

#[cfg(test)]
mod tests {
    use super::*;
    use rhand_core::{CommandSpec, FailureClass};
    use std::os::unix::fs::PermissionsExt;
    #[test]
    fn real_probe_cache_invalidates_when_executable_changes_and_failure_stays_typed() {
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("probe");
        let counter = dir.path().join("counter");
        let script = "#!/bin/sh\nprintf . >> \"$1\"\n";
        std::fs::write(&binary, script).unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut probe = SandboxProbe {
            verifies_sandbox: true,
            command: CommandSpec {
                program: binary.clone(),
                args: vec![counter.display().to_string()],
                ..Default::default()
            },
            failure: Failure::new(
                FailureClass::InvalidRequest,
                "sandbox refused",
                "sandbox_preflight",
            ),
        };
        let env = BTreeMap::new();
        // Retry only this test's transient exec contention after a script write.
        let check_after_write = |probe: &SandboxProbe| {
            let mut result = check(probe, &env, false);
            for _ in 0..10 {
                if !matches!(&result, Err(failure) if failure.message.contains("(os error 26)")) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
                result = check(probe, &env, false);
            }
            result
        };
        // An open writer produces real ETXTBSY without relying on the parallel-suite race.
        let writer = std::fs::OpenOptions::new()
            .write(true)
            .open(&binary)
            .unwrap();
        let busy = check(&probe, &env, false).unwrap_err();
        assert!(busy.message.contains("(os error 26)"));
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(40));
            drop(writer);
        });
        check_after_write(&probe).unwrap();
        release.join().unwrap();
        check(&probe, &env, false).unwrap();
        assert_eq!(std::fs::read(&counter).unwrap(), b".");
        std::fs::write(&binary, format!("{script}# upgraded\n")).unwrap();
        check_after_write(&probe).unwrap();
        assert_eq!(std::fs::read(&counter).unwrap(), b"..");
        probe.command.program = "/bin/false".into();
        probe.command.args.clear();
        let failure = check(&probe, &env, false).unwrap_err();
        assert_eq!(failure.class, FailureClass::InvalidRequest);
        assert!(failure.message.contains("sandbox refused"));
        probe.failure.native_code = Some("sandbox_unavailable".into());
        let failure = check(&probe, &env, true).unwrap_err();
        assert!(failure.message.contains("Probe:"));
        probe.failure.message = "Muse is blocked by this host's AppArmor restriction (/opt/muse-bin-v). Run once: rhand setup muse (or pass --disable-sandbox to run without Muse's sandbox; this choice is recorded).".into();
        let failure = check(&probe, &env, true).unwrap_err();
        assert_eq!(failure, probe.failure);
    }
    #[test]
    fn group_name_cannot_substitute_for_the_invoking_primary_gid() {
        let passwd = "alice:x:1000:1000:Alice:/home/alice:/bin/sh\n";
        for (groups, valid) in [
            ("alice:x:2000:\n", false),
            ("alice:x:2000:\nprimary:x:1000:\n", true),
        ] {
            let proof = private_group(1000, |db| {
                Ok(if db == "passwd" { passwd } else { groups }.into())
            });
            assert_eq!(proof.is_ok(), valid);
            if let Ok(group) = proof {
                assert_eq!(group.gid, 1000);
                assert_eq!(group.group, "primary");
            }
        }
    }
    #[test]
    fn real_filesystem_path_gid_must_match_the_verified_private_group() {
        let (_root, binary) = private_group_tree();
        let uid = unsafe { libc::geteuid() };
        let mut group = private_group(uid, system_database).unwrap();
        assert_eq!(std::fs::metadata(&binary).unwrap().gid(), group.gid);
        // Inject another proven gid instead of requiring privileged chown on the host.
        group.gid = group.gid.checked_add(1).unwrap();
        let permissions = path_permissions_with_group(&binary, uid, &Ok(group)).unwrap();
        assert!(permissions[0].unsafe_write);
        assert!(group_reason(&permissions, &binary).contains("not the invoking user's primary gid"));
    }
    #[test]
    fn path_mode_guard_requires_trusted_owners_and_checks_group_and_world_write() {
        for owner in [0, 1000] {
            assert!(!unsafe_mode(owner, 0o755, 1000, false));
        }
        assert!(!unsafe_mode(1000, 0o775, 1000, true));
        assert!(unsafe_mode(1000, 0o777, 1000, true));
        for (owner, mode) in [(2000, 0o555), (1000, 0o775), (0, 0o777), (0, 0o1777)] {
            assert!(unsafe_mode(owner, mode, 1000, false));
        }
    }
    // Real permissions; adversarial DB contents are injected instead of changing host accounts.
    fn private_group_tree() -> (tempfile::TempDir, PathBuf) {
        let root = tempfile::Builder::new()
            .prefix("private-group-")
            // The real probe rejects every world-writable ancestor, including /tmp.
            .tempdir_in(dirs::home_dir().expect("a private home for the permission fixture"))
            .unwrap();
        let directory = root.path().join("bin");
        std::fs::create_dir(&directory).unwrap();
        let binary = directory.join("muse-bin-permissions");
        std::fs::write(&binary, "").unwrap();
        for path in [root.path(), directory.as_path(), binary.as_path()] {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o775)).unwrap();
        }
        (root, std::fs::canonicalize(binary).unwrap())
    }
    fn group_reason(permissions: &[PathPermission], path: &Path) -> String {
        let entry = permissions.iter().find(|entry| entry.path == path).unwrap();
        serde_json::to_value(entry).unwrap()["group_write_reason"]
            .as_str()
            .unwrap_or_default()
            .into()
    }
    #[test]
    fn real_filesystem_private_group_writable_tree_is_accepted() {
        let (_root, binary) = private_group_tree();
        let uid = unsafe { libc::geteuid() };
        let proof = private_group(uid, system_database)
            .expect("test requires the real invoking user's private primary group");
        assert_eq!(std::fs::metadata(&binary).unwrap().gid(), proof.gid);
        let permissions = path_permissions(&binary, uid).unwrap();
        assert!(
            permissions.iter().all(|entry| !entry.unsafe_write),
            "private-group 0775 tree refused"
        );
        assert!(group_reason(&permissions, &binary).contains("verified private group"));
    }
    #[test]
    fn real_filesystem_group_with_another_member_is_refused() {
        let (_root, binary) = private_group_tree();
        let uid = unsafe { libc::geteuid() };
        let gid = private_group(uid, system_database).unwrap().gid;
        let proof = private_group(uid, |database| {
            let text = system_database(database)?;
            if database != "group" {
                return Ok(text);
            }
            Ok(text
                .lines()
                .map(|line| {
                    let mut fields: Vec<_> = line.split(':').map(str::to_owned).collect();
                    if fields[2] == gid.to_string() {
                        fields[3] = "rhand-other-member".into();
                    }
                    fields.join(":")
                })
                .collect::<Vec<_>>()
                .join("\n"))
        });
        assert!(proof.is_err());
        let permissions = path_permissions_with_group(&binary, uid, &proof).unwrap();
        assert!(permissions[0].unsafe_write);
        assert!(group_reason(&permissions, &binary).contains("another supplementary member"));
    }
    #[test]
    fn real_filesystem_another_primary_account_is_refused() {
        let (_root, binary) = private_group_tree();
        let uid = unsafe { libc::geteuid() };
        let invoking = private_group(uid, system_database).unwrap();
        for name in ["rhand-other-account", invoking.user.as_str()] {
            let proof = private_group(uid, |database| {
                let mut text = system_database(database)?;
                if database == "passwd" {
                    text.push_str(&format!(
                        "{name}:x:4294967000:{}:test:/nonexistent:/bin/false\n",
                        invoking.gid
                    ));
                }
                Ok(text)
            });
            assert!(
                proof.is_err(),
                "a different uid sharing a name must still count as another account"
            );
            let permissions = path_permissions_with_group(&binary, uid, &proof).unwrap();
            assert!(permissions[0].unsafe_write);
            assert!(group_reason(&permissions, &binary)
                .contains("another account has it as primary gid"));
        }
    }
    #[test]
    fn real_filesystem_world_writable_path_is_refused_even_with_private_group() {
        let (_root, binary) = private_group_tree();
        let uid = unsafe { libc::geteuid() };
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o777)).unwrap();
        let permissions = path_permissions(&binary, uid).unwrap();
        assert!(permissions[0].unsafe_write);
    }
    #[test]
    fn real_filesystem_unreadable_group_database_refuses_group_write() {
        let (root, binary) = private_group_tree();
        let uid = unsafe { libc::geteuid() };
        let group_file = root.path().join("unreadable-group");
        std::fs::write(&group_file, system_database("group").unwrap()).unwrap();
        std::fs::set_permissions(&group_file, std::fs::Permissions::from_mode(0o000)).unwrap();
        let proof = private_group(uid, |database| {
            if database == "group" {
                std::fs::read_to_string(&group_file)
                    .map_err(|e| format!("Cannot read system group database: {e}"))
            } else {
                system_database(database)
            }
        });
        assert!(
            proof.is_err(),
            "unreadable file must actually be unreadable to this test user"
        );
        let permissions = path_permissions_with_group(&binary, uid, &proof).unwrap();
        assert!(permissions[0].unsafe_write);
        assert!(group_reason(&permissions, &binary).contains("Cannot read system group database"));
    }

    #[test]
    fn real_muse_writer_check_precedes_cache_and_tracks_acl_and_ancestor_changes() {
        let (root, binary) = private_group_tree();
        let marker = root.path().join("probe-count");
        std::fs::write(&marker, "").unwrap();
        std::fs::write(&binary, "#!/bin/sh\nprintf . >> \"$MARKER\"\n").unwrap();
        let probe = SandboxProbe {
            verifies_sandbox: true,
            command: CommandSpec {
                program: binary.clone(),
                ..Default::default()
            },
            failure: Failure::new(
                FailureClass::InvalidRequest,
                "probe failed",
                "sandbox_preflight",
            ),
        };
        let env = BTreeMap::from([("MARKER".into(), marker.display().to_string())]);
        check_muse(&probe, &env, false).unwrap();
        check_muse(&probe, &env, false).unwrap();
        assert_eq!(std::fs::read(&marker).unwrap(), b".");
        // A safe permission change also changes the key, without rewriting the binary.
        std::fs::set_permissions(
            binary.parent().unwrap(),
            std::fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        check_muse(&probe, &env, false).unwrap();
        assert_eq!(std::fs::read(&marker).unwrap(), b"..");
        std::fs::set_permissions(
            binary.parent().unwrap(),
            std::fs::Permissions::from_mode(0o777),
        )
        .unwrap();
        assert_eq!(
            check_muse(&probe, &env, false)
                .unwrap_err()
                .native_code
                .as_deref(),
            Some("unsafe_sandbox_path")
        );
        assert_eq!(std::fs::read(&marker).unwrap(), b"..");
        std::fs::set_permissions(
            binary.parent().unwrap(),
            std::fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        assert!(Command::new("/usr/bin/setfacl")
            .args(["-m", "u:65534:rwx"])
            .arg(&binary)
            .status()
            .unwrap()
            .success());
        assert_eq!(
            check_muse(&probe, &env, false)
                .unwrap_err()
                .native_code
                .as_deref(),
            Some("unsafe_sandbox_path")
        );
        assert_eq!(std::fs::read(&marker).unwrap(), b"..");
    }

    #[test]
    fn real_muse_cache_ignores_entry_churn_in_ancestor_directories() {
        // Directory mtime/ctime move whenever any entry is created or removed (for example
        // parallel tests sharing TMPDIR, or files written into $HOME). That is not a writer
        // change, so it must not bust the success cache; mode/owner/ACL changes still do.
        let (root, binary) = private_group_tree();
        let marker = root.path().join("probe-count");
        std::fs::write(&marker, "").unwrap();
        std::fs::write(&binary, "#!/bin/sh\nprintf . >> \"$MARKER\"\n").unwrap();
        let probe = SandboxProbe {
            verifies_sandbox: true,
            command: CommandSpec {
                program: binary.clone(),
                ..Default::default()
            },
            failure: Failure::new(
                FailureClass::InvalidRequest,
                "probe failed",
                "sandbox_preflight",
            ),
        };
        let env = BTreeMap::from([("MARKER".into(), marker.display().to_string())]);
        check_muse(&probe, &env, false).unwrap();
        std::fs::write(binary.parent().unwrap().join("sibling"), "").unwrap();
        std::fs::create_dir(root.path().join("churn")).unwrap();
        check_muse(&probe, &env, false).unwrap();
        assert_eq!(std::fs::read(&marker).unwrap(), b".");
    }

    #[test]
    fn real_foreign_owner_and_shared_group_refuse_before_probe() {
        let (root, binary) = private_group_tree();
        let marker = root.path().join("executed");
        std::fs::write(
            &binary,
            format!("#!/bin/sh\nprintf . >> '{}'\n", marker.display()),
        )
        .unwrap();
        std::fs::write(&marker, "").unwrap();
        let probe = SandboxProbe {
            verifies_sandbox: true,
            command: CommandSpec {
                program: binary.clone(),
                ..Default::default()
            },
            failure: Failure::new(
                FailureClass::InvalidRequest,
                "probe failed",
                "sandbox_preflight",
            ),
        };
        check_muse(&probe, &BTreeMap::new(), false).unwrap();
        assert_eq!(std::fs::read(&marker).unwrap(), b".");
        let uid = unsafe { libc::geteuid() };
        // Checking this real tree as another invoker creates the foreign-owner case
        // without privileged chown; injected DB failure represents an unverified/shared group.
        for (invoker, group) in [
            (
                uid.checked_add(1).unwrap(),
                private_group(uid, system_database),
            ),
            (
                uid,
                Err("gid is shared: another supplementary member".into()),
            ),
        ] {
            let permissions = path_permissions_with_group(&binary, invoker, &group).unwrap();
            assert_eq!(
                check_muse_with_permissions(&probe, &BTreeMap::new(), false, &permissions, invoker)
                    .unwrap_err()
                    .native_code
                    .as_deref(),
                Some("unsafe_sandbox_path")
            );
            assert_eq!(std::fs::read(&marker).unwrap(), b".");
        }
    }

    #[test]
    fn real_install_scan_ignores_nonmatching_siblings_and_subdirectories_and_refuses_symlink_outside(
    ) {
        let (root, binary) = private_group_tree();
        let uid = unsafe { libc::geteuid() };
        let outside = root.path().join("outside");
        std::fs::write(&outside, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o777)).unwrap();
        let subdir = binary.parent().unwrap().join("muse-bin-directory");
        std::fs::create_dir(&subdir).unwrap();
        let nested = subdir.join("child");
        std::fs::write(&nested, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&nested, std::fs::Permissions::from_mode(0o777)).unwrap();
        let access = muse_path_permissions(&binary, uid, true).unwrap();
        assert!(permission_failure(&access, uid).is_none());
        assert!(!access.iter().any(|p| p.path == outside || p.path == nested));
        let link = binary.parent().unwrap().join("muse-bin-symlink");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        assert!(muse_path_permissions(&binary, uid, true)
            .unwrap_err()
            .message
            .contains("matching symlink"));
        assert!(muse_path_permissions(&link, uid, false).is_err());
    }

    #[test]
    fn acl_guard_refuses_named_and_default_writers_even_with_masked_write() {
        let base = "user::rwx\ngroup::r-x\nother::---\n";
        assert!(acl_writer(base, false).is_none());
        for extra in [
            "user:65534:rw-\nmask::r--\n",
            "default:user:65534:rwx\n",
            "default:other::rwx\n",
            "default:group::rwx\n",
        ] {
            assert!(acl_writer(&format!("{base}{extra}"), false).is_some());
        }
        assert!(acl_writer(&format!("{base}user:65534:r--\nmask::r--\n"), false).is_none());
        assert!(acl_writer("", true).is_some());
    }
    #[test]
    fn real_selected_native_must_be_regular_executable_and_canonical() {
        let (root, binary) = private_group_tree();
        let uid = unsafe { libc::geteuid() };
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(muse_path_permissions(&binary, uid, false).is_err());
        assert!(muse_path_permissions(root.path(), uid, false).is_err());
        let alias = root.path().join("muse-bin-alias");
        std::os::unix::fs::symlink(&binary, &alias).unwrap();
        assert!(muse_path_permissions(&alias, uid, false).is_err());
    }
}
