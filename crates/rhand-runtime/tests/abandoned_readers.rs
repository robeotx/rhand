//! Real process liveness and on-disk recovery; no harness mocks or provider calls.
use rhand_core::{Registry, RunRequest};
use rhand_runtime::{App, Lifecycle, RunHandle, RunStore};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

fn app(dir: &std::path::Path) -> App {
    App::new(
        Registry::new(),
        Default::default(),
        RunStore::at(dir.join("runs")),
    )
}

fn run(app: &App, owner: u32, group: Option<u32>) -> RunHandle {
    let handle = app.store.create(&RunRequest::default()).unwrap();
    let mut state = handle.state().unwrap();
    state.state = Lifecycle::Running;
    state.pid = Some(owner);
    state.pid_start = rhand_runtime::store::proc_start_time(owner);
    state.child_pid = group;
    state.child_start = group.and_then(rhand_runtime::store::proc_start_time);
    handle.write_state(&state).unwrap();
    handle
}

fn dead_owner() -> u32 {
    let mut child = Command::new("true").spawn().unwrap();
    let pid = child.id();
    assert!(child.wait().unwrap().success());
    pid
}

#[test]
fn readers_preserve_a_live_owner() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(dir.path());
    let handle = run(&app, std::process::id(), None);
    assert!(app.result(&handle.run_id).unwrap().is_none());
    assert_eq!(
        app.status(&handle.run_id).unwrap().state,
        Lifecycle::Running
    );
    assert_eq!(app.runs(0).unwrap()[0].state, Lifecycle::Running);
    assert!(!handle.dir.join("result.json").exists());
}

struct Group(Child);
impl Drop for Group {
    fn drop(&mut self) {
        unsafe { libc::kill(-(self.0.id() as i32), libc::SIGKILL) };
        let _ = self.0.wait();
    }
}

#[test]
fn readers_preserve_a_live_group_after_its_leader_exits() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(dir.path());
    let marker = dir.path().join("member");
    let mut group = Group(
        Command::new("/bin/sh")
            .args(["-c", "sleep 30 & echo $! > \"$1\"; wait", "group"])
            .arg(&marker)
            .process_group(0)
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while !marker.exists() || std::fs::read_to_string(&marker).unwrap().trim().is_empty() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    let handle = run(&app, dead_owner(), Some(group.0.id()));
    group.0.kill().unwrap();
    group.0.wait().unwrap();
    assert!(!rhand_runtime::store::pid_alive(group.0.id()));
    assert!(!rhand_runtime::store::group_members(group.0.id()).is_empty());
    assert!(app.result(&handle.run_id).unwrap().is_none());
    assert_eq!(
        app.status(&handle.run_id).unwrap().state,
        Lifecycle::Unknown
    );
    assert_eq!(app.runs(0).unwrap()[0].state, Lifecycle::Unknown);
    assert!(!handle.dir.join("result.json").exists());
}

#[test]
fn concurrent_readers_publish_one_terminal_record() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(dir.path());
    let handle = run(&app, dead_owner(), None);
    let barrier = std::sync::Barrier::new(8);
    std::thread::scope(|scope| {
        for n in 0..8 {
            let app = &app;
            let id = &handle.run_id;
            let barrier = &barrier;
            scope.spawn(move || {
                barrier.wait();
                match n % 3 {
                    0 => assert_eq!(app.status(id).unwrap().state, Lifecycle::Settled),
                    1 => assert!(app.result(id).unwrap().is_some()),
                    _ => assert_eq!(app.runs(0).unwrap()[0].state, Lifecycle::Settled),
                }
            });
        }
    });
    let result = handle.result().unwrap().unwrap();
    assert_eq!(
        result.failure.unwrap().class,
        rhand_core::FailureClass::HarnessCrash
    );
    let state: serde_json::Value =
        serde_json::from_slice(&std::fs::read(handle.dir.join("state.json")).unwrap()).unwrap();
    assert_eq!(state["state"], "settled");
    assert_eq!(state["status"], "failed");
    assert_eq!(
        handle
            .events(None)
            .unwrap()
            .iter()
            .filter(|event| matches!(event.kind, rhand_core::EventKind::RunFinished { .. }))
            .count(),
        1
    );
}
