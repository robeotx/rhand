//! Orphan cleanup, zombie liveness, session lookup and child environment regressions.
//! An orphan reap whose leader dies at SIGTERM still kills the verified,
//! TERM-ignoring members (per-member pidfd), or says it did not.
//! A zombie supervisor is dead, so cancel settles `abandoned_settled`.
//! A native_session_path lookup that exceeds its cap is a warning.
//!
//! State is planted as raw JSON and outcomes read as JSON.

use rhand_config::Config;
use rhand_core::*;
use rhand_runtime::{App, ExecOptions, RunStore};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::{Duration, Instant};

struct H {
    script: String,
    slow_sessions: bool,
}

impl Harness for H {
    fn manifest(&self) -> HarnessManifest {
        HarnessManifest {
            id: "fake".into(),
            display_name: "Fake".into(),
            default_binary: "sh".into(),
            binary_env: String::new(),
            efforts: vec![],
            billing_sensitive_env: vec![],
            capabilities: Capabilities::default(),
            version_args: vec![],
        }
    }
    fn command(&self, _req: &RunRequest, ctx: &LaunchContext) -> Result<CommandSpec, RhandError> {
        Ok(CommandSpec {
            program: ctx.binary.clone(),
            args: vec!["-c".into(), self.script.clone()],
            ..Default::default()
        })
    }
    fn parser(&self, _req: &RunRequest) -> Box<dyn StreamParser> {
        Box::new(P(None))
    }
    fn sessions(&self) -> Option<Box<dyn SessionReader>> {
        self.slow_sessions
            .then(|| Box::new(SlowReader) as Box<dyn SessionReader>)
    }
}

/// A session store that takes longer than rhand's 2 s lookup cap.
struct SlowReader;

impl SessionReader for SlowReader {
    fn list(&self, _f: &SessionFilter) -> Result<Vec<SessionRef>, RhandError> {
        std::thread::sleep(Duration::from_secs(3));
        Ok(vec![])
    }
    fn find(&self, _id: &str) -> Result<Option<SessionRef>, RhandError> {
        std::thread::sleep(Duration::from_secs(3));
        Ok(None)
    }
    fn read(&self, _s: &SessionRef) -> Result<Transcript, RhandError> {
        Err(RhandError::Other("unused".into()))
    }
}

struct P(Option<String>);

impl StreamParser for P {
    fn on_stdout(&mut self, line: &str) -> Vec<EventKind> {
        if line == "TURN" {
            return vec![EventKind::TurnCompleted {}];
        }
        if let Some(t) = line.strip_prefix("OK ") {
            self.0 = Some(t.to_string());
            return vec![EventKind::AssistantText { text: t.into() }];
        }
        vec![EventKind::Notice { text: line.into() }]
    }
    fn finish(&mut self, _e: &ExitInfo) -> Outcome {
        let mut o = Outcome::failed(Failure::new(FailureClass::ProtocolError, "no OK", "stream"));
        if let Some(t) = self.0.take() {
            (o.status, o.final_text, o.failure) = (Status::Succeeded, Some(t), None);
            o.native_session_id = Some("sess-example".into());
        }
        o
    }
}

fn app_with(script: &str, slow_sessions: bool) -> (App, tempfile::TempDir) {
    let tmp = tempfile::tempdir().unwrap();
    let mut reg = Registry::new();
    reg.register(Arc::new(H {
        script: script.into(),
        slow_sessions,
    }));
    let store = RunStore::at(tmp.path().join("runs"));
    (App::new(reg, Config::default(), store), tmp)
}

fn req() -> RunRequest {
    RunRequest {
        harness: "fake".into(),
        prompt: "p".into(),
        ..Default::default()
    }
}

fn boot_id() -> String {
    std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .unwrap()
        .trim()
        .to_string()
}

fn dead_pid() -> u32 {
    let mut c = std::process::Command::new("true").spawn().unwrap();
    let pid = c.id();
    c.wait().unwrap();
    pid
}

fn plant(app: &App, fields: Value) -> String {
    let h = app.store.create(&req()).unwrap();
    let path = h.dir.join("state.json");
    let mut st: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    st["state"] = json!("running");
    for (k, v) in fields.as_object().unwrap() {
        st[k] = v.clone();
    }
    std::fs::write(&path, serde_json::to_vec_pretty(&st).unwrap()).unwrap();
    h.run_id
}

/// /proc/<pid>/stat state field, parsed independently of the runtime helper.
fn proc_state(pid: u32) -> Option<char> {
    let s = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    s.rsplit_once(')')?
        .1
        .split_whitespace()
        .next()?
        .chars()
        .next()
}

fn alive(pid: u32) -> bool {
    proc_state(pid).is_some_and(|s| !matches!(s, 'Z' | 'X'))
}

fn read_pid(path: &std::path::Path) -> u32 {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(p) = std::fs::read_to_string(path)
            .ok()
            .and_then(|s| s.trim().parse().ok())
        {
            return p;
        }
        assert!(
            Instant::now() < deadline,
            "{} never appeared",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Orphan cleanup regression: the group leader dies at SIGTERM (and is reaped), its
/// TERM-ignoring descendant stays. The old delayed-KILL recheck then saw a
/// leaderless group, skipped the KILL and still reported `orphan_reaped`.
#[tokio::test]
async fn orphan_reap_kills_members_that_outlive_the_leader() {
    use std::os::unix::process::CommandExt;
    let (app, tmp) = app_with("", false);
    let gcfile = tmp.path().join("gc.pid");
    let script = format!(
        "sh -c 'trap \"\" TERM; while :; do sleep 1; done' </dev/null >/dev/null 2>&1 & \
         echo $! > {}; while :; do sleep 1; done",
        gcfile.display()
    );
    let mut leader = std::process::Command::new("sh")
        .args(["-c", &script])
        .process_group(0)
        .spawn()
        .unwrap();
    let lpid = leader.id();
    let gc = read_pid(&gcfile);
    let id = plant(
        &app,
        json!({"pid": dead_pid(), "child_pid": lpid,
               "child_start": rhand_runtime::store::proc_start_time(lpid), "boot_id": boot_id()}),
    );
    // Reap the leader as soon as it dies (as its real parent would).
    let reaper = std::thread::spawn(move || leader.wait());
    let out = serde_json::to_value(app.cancel(&id).unwrap()).unwrap();
    let _ = reaper.join();
    let gc_alive = alive(gc);
    if gc_alive {
        unsafe { libc::kill(gc as i32, libc::SIGKILL) };
    }
    assert!(
        !gc_alive,
        "TERM-ignoring member {gc} survived a cancel that answered {out}"
    );
    assert_eq!(out["outcome"], "orphan_reaped", "{out}");
    let h = app.store.open(&id).unwrap();
    assert_eq!(
        h.result().unwrap().map(|r| r.status),
        Some(Status::Cancelled)
    );
}

/// `kill(pid, 0)` succeeds for a zombie, so a dead-but-unreaped
/// supervisor read as alive and cancel "signalled" it.
#[tokio::test]
async fn zombie_supervisor_is_dead() {
    let (app, _t) = app_with("", false);
    let mut z = std::process::Command::new("true").spawn().unwrap();
    let zpid = z.id();
    let deadline = Instant::now() + Duration::from_secs(5);
    while proc_state(zpid) != Some('Z') {
        assert!(Instant::now() < deadline, "no zombie");
        std::thread::sleep(Duration::from_millis(10));
    }
    let id = plant(
        &app,
        json!({"pid": zpid, "pid_start": rhand_runtime::store::proc_start_time(zpid),
               "boot_id": boot_id()}),
    );
    let status = serde_json::to_value(app.status(&id).unwrap()).unwrap();
    let out = serde_json::to_value(app.cancel(&id).unwrap()).unwrap();
    z.wait().unwrap();
    assert_eq!(status["state"], "settled", "{status}");
    assert_eq!(status["status"], "failed", "{status}");
    let result = app.result(&id).unwrap().unwrap();
    assert_eq!(result.failure.unwrap().class, FailureClass::HarnessCrash);
    // App::cancel's existing handle.result() branch returns too_late for settled runs.
    assert_eq!(out["outcome"], "too_late", "{out}");
}

/// a lookup that blows the cap leaves a warning, not silence.
#[tokio::test]
async fn session_path_lookup_timeout_is_a_warning() {
    let (app, _t) = app_with("echo 'OK hi'; echo TURN", true);
    let res = app.run(req(), ExecOptions::default()).await.unwrap();
    assert_eq!(res.status, Status::Succeeded, "{res:?}");
    assert!(res.native_session_path.is_none());
    assert!(
        res.warnings
            .iter()
            .any(|w| w.contains("native_session_path lookup exceeded")),
        "{:?}",
        res.warnings
    );
}

/// rhand-internal env never reaches the harness child.
#[tokio::test]
async fn internal_env_is_not_inherited_by_the_harness() {
    // Only this test in this binary touches RHAND_RUNS_DIR.
    std::env::set_var("RHAND_RUNS_DIR", "/nonexistent/rhand-test-runs");
    let (app, _t) = app_with("echo \"OK [${RHAND_RUNS_DIR-unset}]\"; echo TURN", false);
    let res = app.run(req(), ExecOptions::default()).await.unwrap();
    std::env::remove_var("RHAND_RUNS_DIR");
    assert_eq!(res.final_text.as_deref(), Some("[unset]"), "{res:?}");
}
