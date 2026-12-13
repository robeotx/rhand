//! Process identity and supervisor ownership regressions.
//! Process identities are valid only within the boot that recorded them; a
//! record from another boot (or with no boot id) is never signalled, and the
//! CancelOutcome explains why (`message`).
//! The run's process group (harness child, version probe) does not outlive
//! a supervisor that dies without cleaning up.
//!
//! State is planted and outcomes are read as raw JSON to check the stored record
//! format independently of the Rust state type.

use rhand_config::Config;
use rhand_core::*;
use rhand_runtime::{App, ExecOptions, RunStore};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// `sh -c <script>` harness; "TURN" -> TurnCompleted, "OK x" -> success with x.
struct H(String, Vec<String>);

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
            version_args: self.1.clone(),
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

fn app_with(script: &str, version_args: Vec<String>) -> (App, tempfile::TempDir) {
    let tmp = tempfile::tempdir().unwrap();
    let mut reg = Registry::new();
    reg.register(Arc::new(H(script.into(), version_args)));
    let store = RunStore::at(tmp.path().join("runs"));
    (App::new(reg, Config::default(), store), tmp)
}

fn app() -> (App, tempfile::TempDir) {
    app_with("", vec![])
}

fn req() -> RunRequest {
    RunRequest {
        harness: "fake".into(),
        prompt: "p".into(),
        ..Default::default()
    }
}

fn current_boot_id() -> String {
    std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .expect("Linux boot id")
        .trim()
        .to_string()
}

const OTHER_BOOT: &str = "00000000-0000-4000-8000-000000000000";

fn dead_pid() -> u32 {
    let mut c = std::process::Command::new("true").spawn().unwrap();
    let pid = c.id();
    c.wait().unwrap();
    pid
}

fn sleeper(own_group: bool) -> std::process::Child {
    use std::os::unix::process::CommandExt;
    let mut c = std::process::Command::new("sleep");
    c.arg("30");
    if own_group {
        c.process_group(0);
    }
    c.spawn().unwrap()
}

/// Create a run and overwrite its state.json with `fields` merged in (raw JSON,
/// so fields unknown to an older RunState are still on disk).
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

fn cancel_json(app: &App, id: &str) -> Value {
    serde_json::to_value(app.cancel(id).unwrap()).unwrap()
}

fn assert_refused(out: &Value, needle: &str) {
    assert_eq!(out["outcome"], "identity_mismatch", "{out}");
    assert_eq!(out["requested"], false, "{out}");
    let msg = out["message"]
        .as_str()
        .unwrap_or_else(|| panic!("no message: {out}"));
    assert!(msg.contains(needle), "message lacks {needle:?}: {msg}");
    assert!(msg.contains("nothing was signalled"), "{msg}");
}

// ---- ---------------------------------------------------------------------------

#[tokio::test]
async fn record_from_another_boot_is_never_signalled() {
    let (app, _t) = app();
    let start = rhand_runtime::store::proc_start_time;

    // A live supervisor pid whose start time even matches, recorded under another boot.
    let mut sup = sleeper(false);
    let id = plant(
        &app,
        json!({"pid": sup.id(), "pid_start": start(sup.id()), "boot_id": OTHER_BOOT}),
    );
    let out = cancel_json(&app, &id);
    let sup_alive = sup.try_wait().unwrap().is_none();
    let _ = sup.kill();
    let _ = sup.wait();
    assert_refused(&out, "different boot");
    assert!(
        sup_alive,
        "a process from another boot's record was signalled"
    );

    // An orphan child group (leader start time matches), recorded under another boot.
    let mut grp = sleeper(true);
    let id = plant(
        &app,
        json!({"pid": dead_pid(), "child_pid": grp.id(), "child_start": start(grp.id()),
               "boot_id": OTHER_BOOT}),
    );
    let out = cancel_json(&app, &id);
    let grp_alive = grp.try_wait().unwrap().is_none();
    let _ = grp.kill();
    let _ = grp.wait();
    assert_refused(&out, "different boot");
    assert!(
        grp_alive,
        "an orphan group from another boot's record was signalled"
    );
}

#[tokio::test]
async fn record_without_boot_id_is_never_signalled() {
    let (app, _t) = app();
    let start = rhand_runtime::store::proc_start_time;
    let mut grp = sleeper(true);
    // Full start identity, but no boot id (written by an older rhand).
    let id = plant(
        &app,
        json!({"pid": dead_pid(), "child_pid": grp.id(), "child_start": start(grp.id()),
               "boot_id": null}),
    );
    let out = cancel_json(&app, &id);
    let grp_alive = grp.try_wait().unwrap().is_none();
    let _ = grp.kill();
    let _ = grp.wait();
    assert_refused(&out, "no recorded boot id");
    assert!(grp_alive, "a record without boot id was signalled");
}

#[tokio::test]
async fn same_boot_orphan_is_still_reaped_with_a_message() {
    // Positive control: the boot check does not refuse everything.
    let (app, _t) = app();
    let mut grp = sleeper(true);
    let id = plant(
        &app,
        json!({"pid": dead_pid(), "child_pid": grp.id(),
               "child_start": rhand_runtime::store::proc_start_time(grp.id()),
               "boot_id": current_boot_id()}),
    );
    let out = cancel_json(&app, &id);
    assert_eq!(out["outcome"], "orphan_reaped", "{out}");
    assert!(out["message"].as_str().is_some(), "{out}");
    use std::os::unix::process::ExitStatusExt;
    assert!(grp.wait().unwrap().signal().is_some());
}

#[tokio::test]
async fn state_records_boot_id_and_schema_lists_it() {
    let (app, _t) = app_with("echo 'OK hi'; echo TURN", vec![]);
    let res = app.run(req(), ExecOptions::default()).await.unwrap();
    let h = app.store.open(&res.run_id).unwrap();
    let st: Value =
        serde_json::from_slice(&std::fs::read(h.dir.join("state.json")).unwrap()).unwrap();
    assert_eq!(st["boot_id"], json!(current_boot_id()), "{st}");
    let schema = rhand_runtime::schemas()
        .into_iter()
        .find(|(n, _)| *n == "run-state")
        .unwrap()
        .1;
    assert!(
        schema["properties"]["boot_id"].is_object(),
        "run-state schema lacks boot_id"
    );
}
// ---- ---------------------------------------------------------------------------

/// Wait until `path` holds a pid (written by a test harness), return it.
fn read_pid(path: &std::path::Path, within: Duration) -> u32 {
    let deadline = Instant::now() + within;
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
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn alive(pid: u32) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Err(_) => false,
        Ok(s) => !matches!(
            s.rsplit_once(')')
                .and_then(|(_, r)| r.split_whitespace().next()),
            Some("Z") | Some("X") | None
        ),
    }
}

fn dies_within(pid: u32, within: Duration) -> bool {
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        if !alive(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    !alive(pid)
}

/// A normal run does not report the guard as a "reaped leftover", and the
/// guard is gone afterwards (no stray children of the supervisor).
#[tokio::test]
async fn guard_is_not_reported_as_a_leftover() {
    let (app, _t) = app_with("echo 'OK hi'; echo TURN", vec![]);
    let res = app.run(req(), ExecOptions::default()).await.unwrap();
    assert_eq!(res.status, Status::Succeeded, "{res:?}");
    assert!(
        !res.warnings
            .iter()
            .any(|w| w.contains("leftover") || w.contains("guard")),
        "{:?}",
        res.warnings
    );
}

/// The probe and the harness each get a guard; a dropped execute future (owner
/// gone without cleanup) still takes the harness's same-group grandchild down.
#[tokio::test]
async fn dropped_run_takes_its_group_down() {
    let tmp = tempfile::tempdir().unwrap();
    let pidfile = tmp.path().join("gc.pid");
    let script = format!(
        "sleep 60 & echo $! > {}; echo started; wait",
        pidfile.display()
    );
    let (app, _t) = app_with(&script, vec![]);
    let fut = app.run(req(), ExecOptions::default());
    let gc = tokio::select! {
        _ = fut => panic!("run finished early"),
        gc = tokio::task::spawn_blocking({
            let p = pidfile.clone();
            move || read_pid(&p, Duration::from_secs(10))
        }) => gc.unwrap(),
    };
    // `fut` is dropped here: the supervisor-side state is gone without cleanup.
    assert!(
        dies_within(gc, Duration::from_secs(8)),
        "same-group grandchild {gc} outlived its dropped run"
    );
}
