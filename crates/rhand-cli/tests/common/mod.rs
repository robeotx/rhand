//! Shared E2E helpers for the real `rhand` binary, hermetic scenarios, and live CLIs.
//!
//! Usage:
//! ```ignore
//! mod common;
//! let env = common::TestEnv::new();
//! let sc = env.scenario("ok", serde_json::json!({"stdout_file": common::fixture("claude/synthetic-e2e-success.ndjson")}));
//! let out = env.rhand("claude", &sc).args(["run", "--json", "hi"]).output().unwrap();
//! let res = common::parse_result(&out.stdout);
//! ```
//!
//! Every command gets: RHAND_HOME=<tempdir>/home, RHAND_NO_USER_CONFIG=1 (unless a
//! user config is attached with `with_config`), RHAND_<H>_BIN=rhand-mock,
//! RHAND_MOCK_SCENARIO=<scenario>, cwd=<tempdir>/work (so no stray ./.rhand.toml),
//! and ambient billing-sensitive keys removed (tests add them back explicitly).
#![allow(dead_code)]

use assert_cmd::Command;
use rhand_core::RunResult;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Ambient env removed from every test command so the developer's shell never leaks in.
pub const SCRUBBED_ENV: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_MODEL",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "OPENAI_API_KEY",
    "OPENAI_BASE_URL",
    "CODEX_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "GOOGLE_GENAI_USE_VERTEXAI",
    "RHAND_CONFIG",
    "RHAND_LIVE",
    "RHAND_CLAUDE_BIN",
    "RHAND_CODEX_BIN",
    "RHAND_GEMINI_BIN",
    "RHAND_API_BIN",
    "RHAND_API_KEY",
    "RHAND_API_BASE_URL",
    "RHAND_API_WIRE",
    "RHAND_CURSOR_BIN",
    "RHAND_MUSE_BIN",
    "CURSOR_API_KEY",
];

const NATIVE_HOME_ENV: &[(&str, &str)] = &[
    ("CLAUDE_CONFIG_DIR", ".mock-native-homes/claude"),
    ("CODEX_HOME", ".mock-native-homes/codex"),
];

pub struct TestEnv {
    pub dir: tempfile::TempDir,
    /// RHAND_HOME
    pub home: PathBuf,
    /// cwd for rhand (empty, no project config)
    pub work: PathBuf,
    /// user config file attached via `with_config` (sets RHAND_CONFIG, drops RHAND_NO_USER_CONFIG)
    pub config: Option<PathBuf>,
    pub live_work: Option<tempfile::TempDir>,
}

impl TestEnv {
    /// Fresh cwd, stable Git root: native Codex can persist at most one trust entry.
    pub fn use_codex_live_cwd(&mut self) {
        let state = std::env::var_os("XDG_STATE_HOME")
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                PathBuf::from(std::env::var_os("HOME").expect("live tests need HOME"))
                    .join(".local/state")
            });
        assert!(state.is_absolute(), "XDG_STATE_HOME must be absolute");
        self.use_codex_live_cwd_in(&state.join("rhand/live-cwd"));
    }

    pub fn use_codex_live_cwd_in(&mut self, root: &Path) {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(root)
            .expect("create private live-cwd root");
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(root.join(".init.lock"))
            .unwrap();
        // std::fs::File::lock needs Rust 1.89; the workspace MSRV is 1.88.
        while unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
            let error = std::io::Error::last_os_error();
            assert_eq!(
                error.kind(),
                std::io::ErrorKind::Interrupted,
                "lock live-cwd initialization: {error}"
            );
        }
        for name in [".codex", ".rhand.toml", "AGENTS.md", "AGENTS.override.md"] {
            assert!(
                !root.join(name).exists(),
                "live-cwd root must have no {name}: {}",
                root.display()
            );
        }
        let git = || {
            let mut cmd = std::process::Command::new("git");
            cmd.current_dir(root);
            for (key, _) in std::env::vars_os() {
                if key.to_str().is_some_and(|key| key.starts_with("GIT_")) {
                    cmd.env_remove(key);
                }
            }
            cmd
        };
        if !root.join(".git").exists() {
            let out = git()
                .args(["init", "--quiet", "--template="])
                .output()
                .unwrap();
            assert!(out.status.success(), "live-cwd git init failed: {out:?}");
        }
        let out = git()
            .args(["rev-parse", "--show-toplevel"])
            .output()
            .unwrap();
        assert!(out.status.success(), "invalid live-cwd Git root: {out:?}");
        assert_eq!(
            Path::new(String::from_utf8_lossy(&out.stdout).trim()),
            root.canonicalize().unwrap()
        );
        let work = tempfile::Builder::new()
            .prefix("run-")
            .tempdir_in(root)
            .unwrap();
        self.work = work.path().to_path_buf();
        self.live_work = Some(work);
    }

    pub fn new() -> TestEnv {
        let dir = tempfile::tempdir().expect("tempdir");
        let home = dir.path().join("home");
        let work = dir.path().join("work");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        let codex = dir.path().join(".mock-native-homes/codex");
        std::fs::create_dir_all(&codex).unwrap();
        // Synthetic subscription evidence; mock tests must not read personal credentials.
        std::fs::write(codex.join("auth.json"), r#"{"auth_mode":"chatgpt"}"#).unwrap();
        TestEnv {
            dir,
            home,
            work,
            config: None,
            live_work: None,
        }
    }

    pub fn path(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel)
    }

    /// Write a file under the tempdir (parents created) and return its path.
    pub fn write(&self, rel: &str, content: &str) -> PathBuf {
        let p = self.path(rel);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&p, content).unwrap();
        p
    }

    /// Attach a user config TOML (RHAND_CONFIG). Returns its path.
    pub fn with_config(&mut self, toml: &str) -> PathBuf {
        let p = self.write("config.toml", toml);
        self.config = Some(p.clone());
        p
    }

    /// Write a mock scenario JSON (see docs/ARCHITECTURE.md §7) and return its path.
    pub fn scenario(&self, name: &str, scenario: Value) -> PathBuf {
        self.write(
            &format!("scenarios/{name}.json"),
            &serde_json::to_string_pretty(&scenario).unwrap(),
        )
    }

    /// Admission may resolve the binary but even a version probe should leave a marker.
    pub fn preview_binary(&self) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let binary = self.write(
            "native",
            &format!(
                "#!/bin/sh\ntouch '{}'\nexit 99\n",
                self.path("spawned").display()
            ),
        );
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
        binary
    }

    /// Path where a scenario should record the native command (`record_to`).
    /// Lives OUTSIDE RHAND_HOME so secret-scan assertions over the run dir stay clean.
    pub fn record_path(&self, name: &str) -> PathBuf {
        self.path(&format!("records/{name}.json"))
    }

    /// `rhand` command with the test env and `RHAND_<HARNESS>_BIN` pointing at rhand-mock.
    pub fn rhand(&self, harness: &str, scenario: &Path) -> Command {
        let mut cmd = self.rhand_bare();
        cmd.env(bin_env(harness), mock_bin())
            .env("RHAND_MOCK_SCENARIO", scenario);
        cmd
    }

    /// `rhand` command with the test env but no harness binary override.
    pub fn rhand_bare(&self) -> Command {
        let mut cmd = Command::new(rhand_bin());
        for k in SCRUBBED_ENV {
            cmd.env_remove(k);
        }
        // Hermetic under any ambient rhand env: inside an rhand run the test
        // process inherits e.g. RHAND_RUN_ID/RHAND_DEPTH, and an older rhand also leaked
        // RHAND_RUNS_DIR, which overrides RHAND_HOME and sent test runs into the real
        // store. The test sets every RHAND_* it wants explicitly below.
        for (k, _) in std::env::vars_os() {
            if k.to_str().is_some_and(|k| k.starts_with("RHAND_")) {
                cmd.env_remove(k);
            }
        }
        std::fs::create_dir_all(self.path("records")).unwrap();
        for (name, relative) in NATIVE_HOME_ENV {
            cmd.env(name, self.path(relative));
        }
        cmd.current_dir(&self.work)
            .env("RHAND_HOME", &self.home)
            .timeout(Duration::from_secs(60));
        match &self.config {
            Some(c) => {
                cmd.env_remove("RHAND_NO_USER_CONFIG")
                    .env("RHAND_CONFIG", c);
            }
            None => {
                cmd.env("RHAND_NO_USER_CONFIG", "1");
            }
        }
        cmd
    }

    /// Live calls must exclude synthetic Codex threads from later memory generation.
    pub fn rhand_live(&self) -> Command {
        let mut cmd = self.rhand_bare();
        for (name, _) in NATIVE_HOME_ENV {
            match std::env::var_os(name) {
                Some(value) => {
                    cmd.env(name, value);
                }
                None => {
                    cmd.env_remove(name);
                }
            }
        }
        cmd.env("RHAND_CODEX_BIN", codex_without_memories());
        cmd
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        if std::thread::panicking() {
            if let Some(work) = &mut self.live_work {
                work.disable_cleanup(true);
                eprintln!("failed live cwd retained at {}", work.path().display());
            }
        }
    }
}

pub fn codex_without_memories() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/common/codex-without-memories.sh")
}

pub fn rhand_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_rhand"))
}

pub fn mock_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_rhand-mock"))
}

/// `claude` -> `RHAND_CLAUDE_BIN`
pub fn bin_env(harness: &str) -> String {
    format!(
        "RHAND_{}_BIN",
        harness.to_ascii_uppercase().replace('-', "_")
    )
}

/// Absolute path to `<repo>/fixtures/<rel>`.
pub fn fixture(rel: &str) -> String {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures")
        .join(rel);
    let p = p
        .canonicalize()
        .unwrap_or_else(|e| panic!("fixture {} missing: {e}", p.display()));
    p.display().to_string()
}

/// Read the mock's `record_to` JSON: `{argv, stdin, cwd, env, grandchild_pid?}`.
/// Waits briefly in case the file is still being renamed into place.
pub fn read_record(path: &Path) -> Value {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(s) = std::fs::read_to_string(path) {
            if let Ok(v) = serde_json::from_str(&s) {
                return v;
            }
        }
        if Instant::now() > deadline {
            panic!(
                "mock record {} never appeared (did rhand spawn rhand-mock?)",
                path.display()
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// argv[1..] from a record, as strings.
pub fn record_args(rec: &Value) -> Vec<String> {
    rec["argv"]
        .as_array()
        .expect("record.argv")
        .iter()
        .skip(1)
        .map(|v| v.as_str().unwrap().to_string())
        .collect()
}

/// True if `args` contains `flag` immediately followed by `value`.
pub fn has_pair(args: &[String], flag: &str, value: &str) -> bool {
    args.windows(2).any(|w| w[0] == flag && w[1] == value)
}

/// The value following `flag`, if any.
pub fn arg_after<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    args.windows(2)
        .find(|w| w[0] == flag)
        .map(|w| w[1].as_str())
}

/// Parse `--json` stdout into the frozen RunResult (panics with the raw text on mismatch).
pub fn parse_result(stdout: &[u8]) -> RunResult {
    let s = String::from_utf8_lossy(stdout);
    serde_json::from_str(s.trim())
        .unwrap_or_else(|e| panic!("stdout is not a RunResult ({e}):\n{s}"))
}

/// Parse `--json` stdout as raw JSON (for fields outside the typed struct).
pub fn parse_json(stdout: &[u8]) -> Value {
    let s = String::from_utf8_lossy(stdout);
    serde_json::from_str(s.trim()).unwrap_or_else(|e| panic!("stdout is not JSON ({e}):\n{s}"))
}

/// `<run_dir>/events.ndjson` as JSON values.
pub fn read_events(run_dir: &Path) -> Vec<Value> {
    let p = run_dir.join("events.ndjson");
    let s = std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
    s.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("event line is JSON"))
        .collect()
}

/// `<run_dir>/stdout.native` lines.
pub fn read_native(run_dir: &Path) -> Vec<String> {
    let p = run_dir.join("stdout.native");
    std::fs::read_to_string(&p)
        .unwrap_or_else(|e| panic!("{}: {e}", p.display()))
        .lines()
        .map(String::from)
        .collect()
}

/// True if `needle` appears in any file under `dir` (recursive).
pub fn dir_contains(dir: &Path, needle: &str) -> Vec<PathBuf> {
    let mut hits = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if let Ok(bytes) = std::fs::read(&p) {
                if String::from_utf8_lossy(&bytes).contains(needle) {
                    hits.push(p);
                }
            }
        }
    }
    hits
}

/// Linux: process exists and is not a zombie.
pub fn pid_alive(pid: u32) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Err(_) => false,
        Ok(stat) => {
            // state is the first field after the ")" that closes comm
            let state = stat
                .rsplit_once(')')
                .and_then(|(_, rest)| rest.split_whitespace().next());
            !matches!(state, Some("Z") | Some("X") | None)
        }
    }
}

/// Poll until `pid` is dead or the timeout passes. Returns final liveness.
pub fn wait_dead(pid: u32, within: Duration) -> bool {
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        if !pid_alive(pid) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    pid_alive(pid)
}

/// Refuse forced live execution without explicit consent; `paid_` rows spend real calls.
pub fn require_live(row: &str) {
    assert!(
        std::env::var("RHAND_LIVE").as_deref() == Ok("1"),
        "{row} is a live test: run with RHAND_LIVE=1 cargo test --workspace -- --ignored {row}. paid_ spends real model calls; free_ needs real CLIs/native stores."
    );
}

/// Linux process identity, including the start tick so PID reuse never looks alive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProcId {
    pub pid: u32,
    pub starttime: u64,
}

fn gone(error: &std::io::Error) -> bool {
    matches!(error.raw_os_error(), Some(2 | 3)) // ENOENT / ESRCH
}

pub fn proc_identity(pid: u32) -> std::io::Result<Option<ProcId>> {
    let stat = match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat,
        Err(error) if gone(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    let invalid = || std::io::Error::new(std::io::ErrorKind::InvalidData, "malformed process stat");
    let (_, rest) = stat.rsplit_once(')').ok_or_else(invalid)?;
    let mut fields = rest.split_whitespace();
    let state = fields.next().ok_or_else(invalid)?;
    let starttime = fields
        .nth(18)
        .and_then(|value| value.parse().ok())
        .ok_or_else(invalid)?;
    Ok((!matches!(state, "Z" | "X")).then_some(ProcId { pid, starttime }))
}

impl ProcId {
    /// Gone, zombie, or a reused PID is dead; unreadable process state fails loudly.
    pub fn alive(&self) -> bool {
        proc_identity(self.pid)
            .unwrap_or_else(|e| panic!("cannot inspect process {}: {e}", self.pid))
            == Some(*self)
    }

    /// Wait for verified exit of this identity. Unreadable state stays unknown.
    pub fn wait_dead_strict(&self, deadline: Instant) -> std::io::Result<()> {
        loop {
            let failure = match proc_identity(self.pid) {
                Ok(current) if current != Some(*self) => return Ok(()),
                Ok(_) => std::io::Error::new(std::io::ErrorKind::TimedOut, "process still alive"),
                Err(error) => error,
            };
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(failure);
            }
            std::thread::sleep(remaining.min(Duration::from_millis(100)));
        }
    }
}

/// True when `ancestor` is on `pid`'s parent chain (`/proc/<pid>/stat` field 4).
fn descends_from(pid: u32, ancestor: u32) -> bool {
    let mut cur = pid;
    for _ in 0..64 {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{cur}/stat")) else {
            return false;
        };
        let Some(ppid) = stat
            .rsplit_once(')')
            .and_then(|(_, rest)| rest.split_whitespace().nth(1))
            .and_then(|p| p.parse::<u32>().ok())
        else {
            return false;
        };
        if ppid == ancestor {
            return true;
        }
        if ppid <= 1 {
            return false;
        }
        cur = ppid;
    }
    false
}

fn scan_run_id(id: &str, cleanup: bool) -> Vec<ProcId> {
    let own_status = std::fs::read_to_string("/proc/self/status").expect("read own uid");
    let uid_of = |status: &str| {
        status
            .lines()
            .find_map(|line| {
                line.strip_prefix("Uid:")
                    .and_then(|s| s.split_whitespace().next())
                    .map(str::to_owned)
            })
            .expect("/proc status Uid")
    };
    let uid = uid_of(&own_status);
    let expected = format!("RHAND_RUN_ID={id}");
    let mut found = Vec::new();
    let mut unreadable = Vec::new();
    for entry in std::fs::read_dir("/proc").expect("scan /proc") {
        let entry = entry.expect("read /proc entry");
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let inspect = || -> std::io::Result<Option<ProcId>> {
            use std::os::unix::fs::MetadataExt;
            if entry.metadata()?.uid().to_string() != uid {
                return Ok(None);
            }
            let status = std::fs::read_to_string(entry.path().join("status"))?;
            if uid_of(&status) != uid {
                return Ok(None);
            }
            let Some(identity) = proc_identity(pid)? else {
                return Ok(None);
            };
            let env = std::fs::read(entry.path().join("environ"))?;
            if env.split(|b| *b == 0).any(|v| v == expected.as_bytes())
                && proc_identity(pid)? == Some(identity)
            {
                Ok(Some(identity))
            } else {
                Ok(None)
            }
        };
        match inspect() {
            Ok(Some(identity)) => found.push(identity),
            Ok(None) => (),
            Err(error) if gone(&error) => (),
            Err(error) => unreadable.push((pid, error)),
        }
    }
    if cleanup && !unreadable.is_empty() {
        eprintln!(
            "Reaper could not inspect {} processes; first: {}: {}",
            unreadable.len(),
            unreadable[0].0,
            unreadable[0].1
        );
        return found;
    }
    // Detached supervisors are orphaned; use the completed run-id set as ancestry roots too.
    for (pid, error) in unreadable {
        let related = descends_from(pid, std::process::id())
            || found.iter().any(|process| descends_from(pid, process.pid));
        assert!(
            !related,
            "cannot trust run-id scan: unreadable /proc/{pid} descends from this test or a run process: {error}"
        );
        eprintln!("run-id scan: skipped unreadable unrelated /proc/{pid}: {error}");
    }
    found.sort_by_key(|p| p.pid);
    found
}

/// Same-uid live processes with an exact NUL-delimited `RHAND_RUN_ID=<id>` entry.
/// Vanished processes are skipped. Unreadable processes fail when their ancestry reaches
/// this test or a process found by this scan; unreadable unrelated processes are skipped.
/// This cannot identify an unreadable orphan with no readable run ancestor.
pub fn procs_with_run_id(id: &str) -> Vec<ProcId> {
    scan_run_id(id, false)
}

/// A real tool process whose PID and starttime came from its marker file.
#[derive(Clone, Copy, Debug)]
pub struct Marker {
    pub process: ProcId,
}

impl Marker {
    /// Wait for a tool's PID file and capture its live process identity, or fail.
    pub fn wait(work_dir: &Path, file: &str, timeout: Duration) -> Self {
        let path = work_dir.join(file);
        let deadline = Instant::now() + timeout;
        loop {
            match std::fs::read_to_string(&path) {
                Ok(text) => {
                    // The shell may have opened the file but not written its PID yet.
                    if !text.trim().is_empty() {
                        let pid = text.trim().parse().expect("marker must contain a PID");
                        let process = proc_identity(pid)
                            .expect("read marker process")
                            .unwrap_or_else(|| panic!("marker pid {pid} died before capture"));
                        return Self { process };
                    }
                }
                Err(error) if gone(&error) => (),
                Err(error) => panic!("read marker {}: {error}", path.display()),
            }
            assert!(
                Instant::now() < deadline,
                "marker {} never appeared; tool path was not exercised",
                path.display()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Whether the exact captured tool process is still running.
    pub fn alive(&self) -> bool {
        self.process.alive()
    }
}

/// Blocking foreground tool, with a PID marker; `exec` preserves its identity.
pub const MARKER_CMD: &str = "sh -c 'echo $$ > rhand-marker.pid; exec tail -f /dev/null'";

/// Positive control: the live scan must see both the real tool and harness child.
pub fn assert_tree_visible(id: &str, marker: &Marker, child_pid: u32) {
    let procs = procs_with_run_id(id);
    assert!(
        marker.alive(),
        "marker is dead before signalling: {marker:?}"
    );
    assert!(
        procs.contains(&marker.process),
        "run-id scan missed marker {marker:?}: {procs:?}"
    );
    assert!(
        procs.iter().any(|p| p.pid == child_pid),
        "run-id scan missed child {child_pid}: {procs:?}"
    );
}

fn describe_process(process: ProcId) -> String {
    let cmdline = match std::fs::read(format!("/proc/{}/cmdline", process.pid)) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).replace('\0', " "),
        Err(error) => format!("<cmdline unavailable: {error}>"),
    };
    format!(
        "pid={} starttime={} cmdline={cmdline}",
        process.pid, process.starttime
    )
}

/// Wait for an empty run-id scan and dead marker; failure lists survivor cmdlines.
pub fn assert_no_survivors(id: &str, marker: &Marker, within: Duration) {
    let deadline = Instant::now() + within;
    loop {
        let mut survivors = procs_with_run_id(id);
        if marker.alive() && !survivors.contains(&marker.process) {
            survivors.push(marker.process);
        }
        if survivors.is_empty() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "run {id} survivors: {}",
            survivors
                .into_iter()
                .map(describe_process)
                .collect::<Vec<_>>()
                .join("; ")
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Panic-safe SIGKILL cleanup of run-id processes and explicitly registered identities.
pub struct Reaper {
    id: String,
    registered: Vec<ProcId>,
}

impl Reaper {
    /// Create immediately after learning the run id, before any fallible assertions.
    pub fn new(id: &str) -> Self {
        Self {
            id: id.into(),
            registered: Vec::new(),
        }
    }

    /// Register a captured marker or other process, preserving PID-reuse protection.
    pub fn register(&mut self, process: ProcId) {
        self.registered.push(process);
    }

    /// Capture a newly spawned process for cleanup even if it lacks the run-id env.
    pub fn register_pid(&mut self, pid: u32) {
        self.register(
            proc_identity(pid)
                .expect("capture cleanup process")
                .unwrap_or_else(|| panic!("cleanup process {pid} already dead")),
        );
    }
}

impl Drop for Reaper {
    fn drop(&mut self) {
        // Cleanup keeps inspecting after errors, so one unreadable process cannot
        // prevent registered markers from being killed during unwinding.
        let mut processes = scan_run_id(&self.id, true);
        processes.extend(&self.registered);
        for process in processes {
            match proc_identity(process.pid) {
                Ok(Some(current)) if current == process => {
                    let result = std::process::Command::new("kill")
                        .args(["-KILL", "--", &process.pid.to_string()])
                        .output();
                    match result {
                        Ok(output) if !output.status.success() => eprintln!(
                            "Reaper SIGKILL {}: {}",
                            process.pid,
                            String::from_utf8_lossy(&output.stderr).trim()
                        ),
                        Err(error) => eprintln!("Reaper SIGKILL {}: {error}", process.pid),
                        _ => (),
                    }
                }
                Err(error) => eprintln!("Reaper identity {}: {error}", process.pid),
                _ => (),
            }
        }
    }
}

/// Write a transparent argv observer; caller sets `RHAND_ARGV_TAP` to the returned log.
/// Each call ends with the NUL-delimited sentinel `\n--END--`, including zero-arg calls.
pub fn argv_tap(env: &TestEnv, real_bin: &Path) -> (PathBuf, PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let real_bin = real_bin.canonicalize().unwrap_or_else(|e| {
        panic!(
            "real CLI {}: {e}; install it and pass its absolute path",
            real_bin.display()
        )
    });
    let quoted = format!(
        "'{}'",
        real_bin
            .to_str()
            .expect("CLI path UTF-8")
            .replace('\'', "'\\''")
    );
    let tap = env.write("live-bin/argv-tap.sh", &format!(
        "#!/bin/sh\nset -eu\nif [ \"$#\" -gt 0 ]; then printf '%s\\0' \"$@\" >> \"$RHAND_ARGV_TAP\"; fi\nprintf '\\n--END--\\0' >> \"$RHAND_ARGV_TAP\"\nexec {quoted} \"$@\"\n"
    ));
    std::fs::set_permissions(&tap, std::fs::Permissions::from_mode(0o700)).unwrap();
    (tap, env.path("argv-tap.nul"))
}

/// Read NUL-delimited argv invocations; the sentinel cannot be an argument itself.
pub fn read_argv_tap(log: &Path) -> Vec<Vec<String>> {
    let bytes = std::fs::read(log).expect("read argv tap log");
    let mut calls = Vec::new();
    let mut args = Vec::new();
    let content = bytes.strip_suffix(&[0]).expect("NUL-terminated argv log");
    for arg in content.split(|b| *b == 0) {
        if arg == b"\n--END--" {
            calls.push(std::mem::take(&mut args));
        } else {
            args.push(String::from_utf8(arg.to_vec()).expect("argv UTF-8"));
        }
    }
    assert!(args.is_empty(), "incomplete argv tap invocation");
    calls
}

/// Append a row's JSON object to `$RHAND_LIVE_REPORT` or `<repo>/.tmp/live-report.ndjson`.
pub fn live_report(row: &str, mut json: Value) {
    use std::io::Write;
    let path = std::env::var_os("RHAND_LIVE_REPORT")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.tmp/live-report.ndjson")
        });
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).expect("create live report directory");
    }
    json.as_object_mut()
        .expect("live report JSON object")
        .insert("row".into(), row.into());
    let mut bytes = serde_json::to_vec(&json).unwrap();
    bytes.push(b'\n');
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .unwrap_or_else(|e| panic!("open live report {}: {e}", path.display()));
    file.write_all(&bytes).expect("append live report row");
}

/// Resolve a one-based native source/evidence line, failing on zero or missing lines.
pub fn native_line(run_dir: &Path, n: usize) -> String {
    assert!(n > 0, "native source lines are one-based");
    read_native(run_dir)
        .get(n - 1)
        .unwrap_or_else(|| panic!("stdout.native:{n} missing in {}", run_dir.display()))
        .clone()
}
