//! Real CLI/live process plus recorded native session evidence projected from legacy state.
//! No model calls or fake harness: session evidence is parsed from the real Claude fixture.
mod common;

use common::TestEnv;
use rhand_core::{Event, EventKind, Harness, Registry, RunRequest};
use rhand_runtime::{store, App, Lifecycle, RunStore};
use serde_json::Value;
use std::process::{Child, Command};
use std::time::Duration;

struct LiveChild(Child);
impl Drop for LiveChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn env() -> TestEnv {
    let mut env = TestEnv::new();
    env.with_config("[harnesses.shell]\nbin='/bin/sh'\nargs=['-c', '{prompt}']\nprompt='arg'\noutput='text'\nsuccess='exit_code'\n");
    env
}

fn session_event() -> Event {
    let fixture = std::fs::read_to_string(common::fixture("claude/success.ndjson")).unwrap();
    let mut parser = rhand_claude::Claude.parser(&RunRequest::default());
    let kind = fixture
        .lines()
        .flat_map(|line| parser.on_stdout(line))
        .find(|kind| {
            matches!(
                kind,
                EventKind::SessionStarted {
                    native_session_id: Some(_),
                    ..
                }
            )
        })
        .expect("real native fixture has a session start");
    Event {
        seq: 1,
        ts: None,
        src: None,
        kind,
    }
}

fn status(env: &TestEnv, id: &str) -> Value {
    let out = env.rhand_bare().args(["status", id]).output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

#[tokio::test]
async fn older_live_state_projects_persisted_session_id_without_state_writes() {
    let env = env();
    let mut child = LiveChild(
        Command::new("/bin/sh")
            .current_dir(&env.work)
            .args(["-c", "while [ ! -f release ]; do sleep 0.02; done"])
            .spawn()
            .unwrap(),
    );
    let store = RunStore::at(env.home.join("runs"));
    let handle = store
        .create(&RunRequest {
            harness: "shell".into(),
            cwd: Some(env.work.clone()),
            ..Default::default()
        })
        .unwrap();
    let mut state = handle.state().unwrap();
    state.state = Lifecycle::Running;
    state.pid = Some(std::process::id());
    state.pid_start =
        Some(store::proc_start_time(std::process::id()).expect("owner birth identity"));
    state.child_pid = Some(child.0.id());
    state.child_start = Some(store::proc_start_time(child.0.id()).expect("child birth identity"));
    handle.write_state(&state).unwrap();
    let state_path = handle.dir.join("state.json");
    let mut old: Value = serde_json::from_slice(&std::fs::read(&state_path).unwrap()).unwrap();
    old.as_object_mut().unwrap().remove("native_session_id");
    std::fs::write(&state_path, old.to_string()).unwrap();
    let before = std::fs::read(&state_path).unwrap();
    assert!(status(&env, &handle.run_id)["native_session_id"].is_null());
    let event = session_event();
    let expected = serde_json::to_value(&event).unwrap()["native_session_id"].clone();
    handle.append_event(&event).unwrap();
    let live = status(&env, &handle.run_id);
    assert_eq!(live["state"], "running");
    assert_eq!(live["native_session_id"], expected);
    assert!(child.0.try_wait().unwrap().is_none());
    let app = App::new(Registry::new(), rhand_config::Config::default(), store);
    let waited = serde_json::to_value(
        app.wait(&handle.run_id, Some(Duration::ZERO))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(waited["outcome"], "still_running");
    assert_eq!(waited["state"]["native_session_id"], expected);
    assert_eq!(
        std::fs::read(&state_path).unwrap(),
        before,
        "status/wait projections must not rewrite state"
    );
    std::fs::write(env.work.join("release"), "go").unwrap();
}

#[test]
fn settled_status_prefers_result_session_id_over_earlier_event() {
    let env = env();
    let out = env
        .rhand_bare()
        .args(["run", "-H", "shell", "--json", "printf ok"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mut result: rhand_core::RunResult = serde_json::from_slice(&out.stdout).unwrap();
    let store = RunStore::at(env.home.join("runs"));
    let handle = store.open(&result.run_id).unwrap();
    handle.append_event(&session_event()).unwrap();
    result.native_session_id = Some("settled-result-id".into());
    handle.write_result(&result).unwrap();
    assert_eq!(
        status(&env, &result.run_id)["native_session_id"],
        "settled-result-id"
    );
}
