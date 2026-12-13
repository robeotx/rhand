//! Event persistence, process identity and private-file security regressions.
//! an events.ndjson append failure settles the run failed/protocol_error.
//! a legacy record without start identity is never signalled on liveness alone.

use rhand_config::Config;
use rhand_core::*;
use rhand_runtime::{App, ExecOptions, RunStore};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// `sh -c <script>` harness. "TURN" -> TurnCompleted, "OK x" -> AssistantText x
/// (and success), anything else -> Notice.
struct H(String);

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
            args: vec!["-c".into(), self.0.clone()],
            ..Default::default()
        })
    }
    fn parser(&self, _req: &RunRequest) -> Box<dyn StreamParser> {
        Box::new(P(None))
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
        }
        o
    }
}

fn app(script: &str) -> (App, tempfile::TempDir) {
    let tmp = tempfile::tempdir().unwrap();
    let mut reg = Registry::new();
    reg.register(Arc::new(H(script.into())));
    let store = RunStore::at(tmp.path().join("runs"));
    (App::new(reg, Config::default(), store), tmp)
}

fn req() -> RunRequest {
    RunRequest {
        prompt: "hi".into(),
        harness: "fake".into(),
        ..Default::default()
    }
}

fn events_files(runs: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(runs)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path().join("events.ndjson"))
                .filter(|p| p.exists())
                .collect()
        })
        .unwrap_or_default()
}

#[tokio::test]
async fn event_append_failure_after_turn_completed_settles_failed() {
    let (app, tmp) = app("echo 'OK hi'; echo TURN; echo after; echo more");
    let runs = tmp.path().join("runs");
    let delivered: Arc<Mutex<Vec<EventKind>>> = Arc::default();
    let sink = {
        let delivered = delivered.clone();
        let runs = runs.clone();
        Arc::new(move |ev: &Event| {
            delivered.lock().unwrap().push(ev.kind.clone());
            if matches!(ev.kind, EventKind::TurnCompleted {}) {
                // Evidence log becomes unappendable once the turn has completed.
                for p in events_files(&runs) {
                    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o400)).unwrap();
                }
            }
        })
    };
    let opts = ExecOptions {
        on_event: Some(sink),
        ..Default::default()
    };
    let res = app.run(req(), opts).await.unwrap();
    for p in events_files(&runs) {
        let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600));
    }
    assert_ne!(res.status, Status::Succeeded, "{res:?}");
    let f = res.failure.as_ref().expect("capture failure");
    assert_eq!(
        (res.status, f.class),
        (Status::Failed, FailureClass::ProtocolError),
        "{res:?}"
    );
    assert!(
        f.message.starts_with("evidence capture failed: "),
        "{}",
        f.message
    );
    assert!(res.evidence.is_none(), "{res:?}");
    // Log-before-delivery: nothing is delivered after the first append failure.
    let kinds = delivered.lock().unwrap().clone();
    assert!(
        matches!(kinds.last(), Some(EventKind::TurnCompleted {})),
        "deliveries after the append failure: {kinds:?}"
    );
}

#[tokio::test]
async fn legacy_record_without_identity_is_not_signalled() {
    use std::os::unix::process::CommandExt;
    let (app, _t) = app("");
    let mut sleeper = std::process::Command::new("sleep")
        .arg("30")
        .process_group(0)
        .spawn()
        .unwrap();
    let pid = sleeper.id();

    // Legacy state.json: live supervisor pid, no pid_start / child_start.
    let h = app.store.create(&req()).unwrap();
    let mut st = h.state().unwrap();
    st.state = rhand_runtime::Lifecycle::Running;
    st.pid = Some(pid);
    st.pid_start = None;
    st.child_pid = Some(pid);
    st.child_start = None;
    h.write_state(&st).unwrap();
    let out = app.cancel(&h.run_id).unwrap();
    let alive = sleeper.try_wait().unwrap().is_none();

    // Legacy orphan: supervisor gone, child group alive, no child_start.
    let mut dead = std::process::Command::new("true").spawn().unwrap();
    let dead_pid = dead.id();
    dead.wait().unwrap();
    let h2 = app.store.create(&req()).unwrap();
    let mut st = h2.state().unwrap();
    st.state = rhand_runtime::Lifecycle::Running;
    st.pid = Some(dead_pid);
    st.pid_start = None;
    st.child_pid = Some(pid);
    st.child_start = None;
    h2.write_state(&st).unwrap();
    let out2 = app.cancel(&h2.run_id).unwrap();
    let alive2 = sleeper.try_wait().unwrap().is_none();

    let _ = sleeper.kill();
    let _ = sleeper.wait();
    assert_eq!(
        (out.requested, out.outcome.as_str()),
        (false, "identity_mismatch"),
        "{out:?}"
    );
    assert!(alive, "legacy supervisor pid was signalled");
    assert_eq!(
        (out2.requested, out2.outcome.as_str()),
        (false, "identity_mismatch"),
        "{out2:?}"
    );
    assert!(alive2, "legacy orphan group was signalled");
}

/// `sh -c <script>` harness whose `--version` probe is `sh -c <probe>`.
struct HV(String, String);

impl Harness for HV {
    fn manifest(&self) -> HarnessManifest {
        HarnessManifest {
            version_args: vec!["-c".into(), self.1.clone()],
            ..H(String::new()).manifest()
        }
    }
    fn command(&self, req: &RunRequest, ctx: &LaunchContext) -> Result<CommandSpec, RhandError> {
        H(self.0.clone()).command(req, ctx)
    }
    fn parser(&self, _req: &RunRequest) -> Box<dyn StreamParser> {
        Box::new(P(None))
    }
}

fn app_v(script: &str, probe: &str) -> (App, tempfile::TempDir) {
    let tmp = tempfile::tempdir().unwrap();
    let mut reg = Registry::new();
    reg.register(Arc::new(HV(script.into(), probe.into())));
    let store = RunStore::at(tmp.path().join("runs"));
    (App::new(reg, Config::default(), store), tmp)
}

#[tokio::test]
async fn version_probe_output_is_scrubbed_from_result() {
    let secret = "injected-secret-value-0123456789abcdef";
    let (app, tmp) = app_v("echo 'OK hi'", "echo \"tool 1.0 $RHAND_TEST_PROBE_SECRET\"");
    let mut r = req();
    r.env
        .insert("RHAND_TEST_PROBE_SECRET".into(), secret.into());
    let res = app.run(r, ExecOptions::default()).await.unwrap();
    let v = res.harness.version.clone().expect("probe ran");
    assert!(v.starts_with("tool 1.0"), "{v}");
    assert!(!v.contains(secret), "{v}");
    let runs = tmp.path().join("runs");
    for e in std::fs::read_dir(&runs).unwrap().flatten() {
        for f in ["result.json", "state.json", "events.ndjson"] {
            if let Ok(body) = std::fs::read_to_string(e.path().join(f)) {
                assert!(!body.contains(secret), "{f} leaked the secret: {body}");
            }
        }
    }
}

#[tokio::test]
async fn version_probe_group_is_killed_on_timeout() {
    let tmp = tempfile::tempdir().unwrap();
    let pidfile = tmp.path().join("sleeper.pid");
    let probe = format!("sleep 300 & echo $! > {}; sleep 300", pidfile.display());
    let (app, _t) = app_v("echo 'OK hi'", &probe);
    let t0 = std::time::Instant::now();
    let res = app.run(req(), ExecOptions::default()).await.unwrap();
    assert!(
        t0.elapsed() < std::time::Duration::from_secs(20),
        "probe not bounded"
    );
    assert_eq!(res.harness.version, None, "{res:?}");
    let pid: i32 = std::fs::read_to_string(&pidfile)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    // The backgrounded sleeper shares the probe's group: it must be gone (or a zombie).
    let mut alive = true;
    for _ in 0..40 {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
        let state = stat
            .rsplit(')')
            .next()
            .and_then(|r| r.split_whitespace().next());
        if stat.is_empty() || state == Some("Z") || !stat.contains("(sleep)") {
            alive = false;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    if alive {
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }
    assert!(
        !alive,
        "probe group member {pid} survived the probe timeout"
    );
}

/// Plant `plant` over events.ndjson after the first event, then expect the run to
/// refuse further appends: failed/protocol_error with a teaching message.
async fn run_with_planted_events(
    plant: impl Fn(&Path) + Send + Sync + 'static,
) -> (RunResult, tempfile::TempDir) {
    let (app, tmp) = app("echo first; echo 'OK hi'; echo TURN");
    let runs = tmp.path().join("runs");
    let planted = Arc::new(Mutex::new(false));
    let sink = {
        let runs = runs.clone();
        Arc::new(move |_ev: &Event| {
            let mut done = planted.lock().unwrap();
            if !*done {
                *done = true;
                for p in events_files(&runs) {
                    plant(&p);
                }
            }
        })
    };
    let opts = ExecOptions {
        on_event: Some(sink),
        ..Default::default()
    };
    let res = app.run(req(), opts).await.unwrap();
    (res, tmp)
}

fn assert_refused(res: &RunResult) {
    let f = res.failure.as_ref().expect("refusal failure");
    assert_eq!(
        (res.status, f.class),
        (Status::Failed, FailureClass::ProtocolError),
        "{res:?}"
    );
    assert!(f.message.contains("refusing"), "{}", f.message);
}

#[tokio::test]
async fn world_writable_events_file_is_refused() {
    let (res, _tmp) = run_with_planted_events(|p| {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o666)).unwrap();
    })
    .await;
    assert_refused(&res);
}

#[tokio::test]
async fn symlinked_events_file_is_not_written_through() {
    let outside = tempfile::tempdir().unwrap();
    let target = outside.path().join("victim");
    std::fs::write(&target, "untouched\n").unwrap();
    let t = target.clone();
    let (res, _tmp) = run_with_planted_events(move |p| {
        std::fs::remove_file(p).unwrap();
        std::os::unix::fs::symlink(&t, p).unwrap();
    })
    .await;
    assert_refused(&res);
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "untouched\n");
}

#[tokio::test]
async fn leaderless_group_is_never_signalled() {
    use std::io::BufRead;
    use std::os::unix::process::CommandExt;
    let (app, _t) = app("");
    // Leader starts a disposable sleeper in its own group, prints its pid, and exits.
    let mut leader = std::process::Command::new("sh")
        .args(["-c", "sleep 30 </dev/null >/dev/null 2>&1 & echo $!"])
        .stdout(std::process::Stdio::piped())
        .process_group(0)
        .spawn()
        .unwrap();
    let pgid = leader.id();
    let mut line = String::new();
    std::io::BufReader::new(leader.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let member: i32 = line.trim().parse().unwrap();
    leader.wait().unwrap();
    let mut dead = std::process::Command::new("true").spawn().unwrap();
    let dead_pid = dead.id();
    dead.wait().unwrap();

    // Stale record: supervisor dead, leader dead, earlier timestamp than the member.
    let h = app.store.create(&req()).unwrap();
    let mut st = h.state().unwrap();
    st.state = rhand_runtime::Lifecycle::Running;
    st.pid = Some(dead_pid);
    st.child_pid = Some(pgid);
    st.child_start = Some(1);
    h.write_state(&st).unwrap();
    let out = app.cancel(&h.run_id).unwrap();
    let alive = unsafe { libc::kill(member, 0) } == 0;
    unsafe { libc::kill(member, libc::SIGKILL) };
    assert_eq!(
        (out.requested, out.outcome.as_str()),
        (false, "identity_mismatch"),
        "{out:?}"
    );
    assert!(alive, "leaderless group member was signalled");
}

/// Harness that asks for a persona launch file in the run dir.
struct HF;

impl Harness for HF {
    fn manifest(&self) -> HarnessManifest {
        H(String::new()).manifest()
    }
    fn command(&self, _req: &RunRequest, ctx: &LaunchContext) -> Result<CommandSpec, RhandError> {
        Ok(CommandSpec {
            program: ctx.binary.clone(),
            args: vec!["-c".into(), "echo 'OK hi'".into()],
            files: vec![(ctx.run_dir.join("persona.md"), "secret persona".into())],
            ..Default::default()
        })
    }
    fn parser(&self, _req: &RunRequest) -> Box<dyn StreamParser> {
        Box::new(P(None))
    }
}

#[tokio::test]
async fn launch_files_are_0600_under_umask_002() {
    let tmp = tempfile::tempdir().unwrap();
    let mut reg = Registry::new();
    reg.register(Arc::new(HF));
    let runs = tmp.path().join("runs");
    let app = App::new(reg, Config::default(), RunStore::at(runs.clone()));
    let old = unsafe { libc::umask(0o002) };
    let res = app.run(req(), ExecOptions::default()).await;
    unsafe { libc::umask(old) };
    res.unwrap();
    let files: Vec<PathBuf> = std::fs::read_dir(&runs)
        .unwrap()
        .flatten()
        .map(|e| e.path().join("persona.md"))
        .filter(|p| p.exists())
        .collect();
    assert_eq!(files.len(), 1, "{files:?}");
    let mode = std::fs::metadata(&files[0]).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "persona file mode {mode:o}");
}

/// Harness whose manifest marks ANTHROPIC_API_KEY billing-sensitive and which echoes it.
struct HB;

impl Harness for HB {
    fn manifest(&self) -> HarnessManifest {
        HarnessManifest {
            billing_sensitive_env: vec!["ANTHROPIC_API_KEY".into()],
            ..H(String::new()).manifest()
        }
    }
    fn command(&self, _req: &RunRequest, ctx: &LaunchContext) -> Result<CommandSpec, RhandError> {
        let script =
            "echo \"key=$ANTHROPIC_API_KEY\"; echo \"key=$ANTHROPIC_API_KEY\" >&2; echo 'OK hi'; echo TURN";
        Ok(CommandSpec {
            program: ctx.binary.clone(),
            args: vec!["-c".into(), script.into()],
            ..Default::default()
        })
    }
    fn parser(&self, _req: &RunRequest) -> Box<dyn StreamParser> {
        Box::new(P(None))
    }
}

fn all_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let p = e.path();
        if p.is_dir() {
            all_files(&p, out);
        } else {
            out.push(p);
        }
    }
}

#[tokio::test]
async fn ambient_billing_sensitive_value_is_scrubbed() {
    const SECRET: &str = "sk-w6s5-AmbientXyz9Q";
    std::env::set_var("ANTHROPIC_API_KEY", SECRET);
    let tmp = tempfile::tempdir().unwrap();
    let mut reg = Registry::new();
    reg.register(Arc::new(HB));
    let runs = tmp.path().join("runs");
    let app = App::new(reg, Config::default(), RunStore::at(runs.clone()));
    let res = app.run(req(), ExecOptions::default()).await.unwrap();
    assert_eq!(res.status, Status::Succeeded, "{res:?}");
    let mut files = Vec::new();
    all_files(&runs, &mut files);
    assert!(!files.is_empty());
    let mut saw_placeholder = false;
    for f in &files {
        let body = String::from_utf8_lossy(&std::fs::read(f).unwrap()).into_owned();
        assert!(
            !body.contains(SECRET),
            "ambient secret leaked into {}",
            f.display()
        );
        saw_placeholder |= body.contains("<redacted:ANTHROPIC_API_KEY>");
    }
    assert!(
        saw_placeholder,
        "echoed key not found scrubbed in {files:?}"
    );
}
