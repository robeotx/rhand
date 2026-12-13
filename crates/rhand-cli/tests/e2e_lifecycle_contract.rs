//! Real local generic harnesses, real subprocesses and durable run records; no mocks.
mod common;

use common::{parse_json, TestEnv};
use serde_json::Value;
use std::time::{Duration, Instant};

const DRIVER: &str = r#"
import json, os, pathlib, subprocess, sys, time, signal
mode, binary = sys.argv[1:]
w = pathlib.Path.cwd()
if mode == 'worker':
    (w / 'worker-ready').touch()
    while not (w / 'release-worker').exists(): time.sleep(.02)
    print('LEG_OK', flush=True)
    sys.exit(0)
frame = json.loads(sys.stdin.readline()) if mode == 'idle' else None
if mode == 'idle': signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
if mode == 'foreground':
    with open(w / 'leg-output', 'w') as out:
        subprocess.Popen(['setsid', 'nohup', binary, 'run', '-H', 'worker', '--json', 'leg'], stdout=out, stderr=subprocess.DEVNULL)
    while True:
        records = [json.loads(p.read_text()) for p in pathlib.Path(os.environ['RHAND_HOME']).glob('runs/*/state.json')]
        found = next((r for r in records if r['harness'] == 'worker' and r.get('child_pid')), None)
        if found:
            (w / 'leg.json').write_text(json.dumps({'run_id':found['run_id']}))
            break
        time.sleep(.02)
else:
    with open(w / 'leg.json', 'w') as out:
        subprocess.run(['setsid', 'nohup', binary, 'run', '-H', 'worker', '--detach', '--json', 'leg'], stdout=out, stderr=subprocess.DEVNULL, check=True)
while not (w / 'worker-ready').exists(): time.sleep(.02)
# An argv lookalike has no corresponding recorded supervisor identity.
with open(os.devnull, 'w') as sink:
    sibling = subprocess.Popen(['/bin/bash', '-c', 'exec -a "rhand __supervise LOOKALIKE" sleep 90'], start_new_session=True, stdin=subprocess.DEVNULL, stdout=sink, stderr=sink)
(w / 'sibling.pid').write_text(str(sibling.pid))
(w / 'parent-ready').touch()
if mode == 'idle':
    print(json.dumps({'id': frame['id']}), flush=True)
    print(json.dumps({'type':'idle'}), flush=True)
while not (w / 'release-parent').exists(): time.sleep(.02)
print('PARENT_OK', flush=True)
"#;

fn until(mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !check() {
        assert!(
            Instant::now() < deadline,
            "lifecycle condition did not become true"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn json_file(env: &TestEnv, id: &str, file: &str) -> Option<Value> {
    std::fs::read(env.home.join("runs").join(id).join(file))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
}

fn result(env: &TestEnv, id: &str) -> Value {
    let mut result = None;
    until(|| {
        // Exercise abandoned-run recovery through the public reader as well.
        let out = env
            .rhand_bare()
            .args(["result", id, "--json"])
            .output()
            .unwrap();
        result = serde_json::from_slice::<Value>(&out.stdout)
            .ok()
            .filter(|v| v["status"].is_string());
        result.is_some()
    });
    result.unwrap()
}

fn warnings(result: &Value) -> String {
    result["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w.as_str().unwrap())
        .collect::<Vec<_>>()
        .join("\n")
}

struct Runs {
    env: TestEnv,
    parent: String,
    leg: String,
    sibling: u32,
    processes: Vec<(u32, u64)>,
}

impl Runs {
    fn new(mode: &str) -> Self {
        let mut env = TestEnv::new();
        let python = env.write("driver.py", DRIVER);
        let driver = env.write(
            "driver.sh",
            &format!("exec python3 '{}' \"$@\"\n", python.display()),
        );
        let bin = common::rhand_bin();
        let table = |name: &str, mode: &str| {
            format!(
            "[harnesses.{name}]\nbin='/bin/sh'\nargs=[{driver:?},'{mode}',{bin:?}]\nprompt='stdin'\n",
            driver=driver.to_str().unwrap(), bin=bin.to_str().unwrap())
        };
        let mut config = table("parent", mode);
        if mode == "idle" {
            config.push_str("output='jsonl'\ntext_pointer='/text'\n[harnesses.parent.mailbox]\nreceipt_pointer='/id'\nidle_pointer='/type'\nidle_equals='idle'\n");
        } else {
            config.push_str("output='text'\nsuccess='exit_code'\n");
        }
        config.push_str(&table("worker", "worker"));
        config.push_str("output='text'\nsuccess='exit_code'\n");
        env.with_config(&config);
        let mut cmd = env.rhand_bare();
        cmd.args(["run", "-H", "parent", "--detach", "--json"]);
        if mode == "timeout" {
            cmd.args(["--timeout", "3"]);
        }
        if mode == "idle" {
            cmd.args(["--mailbox", "--idle-timeout", "3"]);
        }
        let out = cmd.arg("parent").output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let parent = parse_json(&out.stdout)["run_id"]
            .as_str()
            .unwrap()
            .to_owned();
        until(|| env.work.join("parent-ready").exists());
        let leg = parse_json(&std::fs::read(env.work.join("leg.json")).unwrap())["run_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let sibling: u32 = std::fs::read_to_string(env.work.join("sibling.pid"))
            .unwrap()
            .parse()
            .unwrap();
        let mut processes = vec![];
        for id in [&parent, &leg] {
            let state = json_file(&env, id, "state.json").unwrap();
            for key in ["pid", "child_pid"] {
                let pid = state[key].as_u64().unwrap() as u32;
                processes.push((pid, rhand_runtime::store::proc_start_time(pid).unwrap()));
            }
        }
        processes.push((
            sibling,
            rhand_runtime::store::proc_start_time(sibling).unwrap(),
        ));
        Self {
            env,
            parent,
            leg,
            sibling,
            processes,
        }
    }

    fn cancel(&self) {
        self.env
            .rhand_bare()
            .args(["cancel", &self.parent, "--wait", "10", "--json"])
            .output()
            .unwrap();
    }

    fn finish_leg(&self) {
        std::fs::write(self.env.work.join("release-worker"), "go").unwrap();
        let result = result(&self.env, &self.leg);
        assert_eq!(result["status"], "succeeded", "{result}");
        assert!(result["final_text"].as_str().unwrap().contains("LEG_OK"));
    }
}

impl Drop for Runs {
    fn drop(&mut self) {
        // Only signal this test's processes while their recorded start times still match.
        for &(pid, start) in &self.processes {
            if rhand_runtime::store::same_process(pid, Some(start)) {
                unsafe {
                    libc::kill(pid as i32, libc::SIGKILL);
                }
            }
        }
    }
}

#[test]
fn real_completed_parent_names_live_leg_and_leg_finishes() {
    let runs = Runs::new("complete");
    std::fs::write(runs.env.work.join("release-parent"), "go").unwrap();
    let parent = result(&runs.env, &runs.parent);
    runs.finish_leg();
    assert_eq!(parent["status"], "succeeded");
    assert!(
        warnings(&parent).contains(&format!("rhand cancel {}", runs.leg)),
        "{parent}"
    );
}

fn spared_after_kill(mode: &str) {
    let runs = Runs::new(mode);
    if mode == "cancel" {
        runs.cancel();
    }
    let parent = result(&runs.env, &runs.parent);
    assert_eq!(
        parent["status"],
        if mode == "cancel" {
            "cancelled"
        } else {
            "timed_out"
        },
        "{parent}"
    );
    until(|| !rhand_runtime::store::pid_alive(runs.sibling));
    runs.finish_leg();
    assert!(
        warnings(&parent).contains(&format!("rhand cancel {}", runs.leg)),
        "{parent}"
    );
    assert!(warnings(&parent).contains("escaped descendant"), "{parent}");
}

#[test]
fn real_cancel_spares_verified_leg_and_kills_argv_lookalike() {
    spared_after_kill("cancel");
}

#[test]
fn real_timeout_spares_verified_leg_and_kills_escaped_sibling() {
    spared_after_kill("timeout");
}

#[test]
fn real_unverifiable_leg_recovers_named_cleanup_cause() {
    for mode in ["cancel", "foreground"] {
        let runs = Runs::new(mode);
        let path = runs
            .env
            .home
            .join("runs")
            .join(&runs.leg)
            .join("state.json");
        let mut state = json_file(&runs.env, &runs.leg, "state.json").unwrap();
        // Synthetic identity corruption: a real boot/start mismatch cannot be scheduled on demand.
        state["pid_start"] = Value::from(state["pid_start"].as_u64().unwrap() + 1);
        std::fs::write(&path, serde_json::to_vec(&state).unwrap()).unwrap();
        runs.cancel();
        let leg = result(&runs.env, &runs.leg);
        assert_eq!(leg["status"], "failed", "{leg}");
        assert_eq!(
            leg["failure"]["native_code"], "killed_by_run_cleanup",
            "{leg}"
        );
        assert_ne!(leg["failure"]["class"], "harness_crash", "{leg}");
        assert!(
            leg["failure"]["message"]
                .as_str()
                .unwrap()
                .contains(&runs.parent),
            "{leg}"
        );
    }
}

#[test]
fn real_idle_mailbox_settlement_names_live_leg() {
    let runs = Runs::new("idle");
    let parent = result(&runs.env, &runs.parent);
    runs.finish_leg();
    assert_eq!(parent["status"], "succeeded", "{parent}");
    assert!(
        warnings(&parent).contains(&format!(
            "settled idle while 1 runs it launched were still running: {}",
            runs.leg
        )),
        "{parent}"
    );
    assert!(
        warnings(&parent).contains(&format!("rhand cancel {}", runs.leg)),
        "{parent}"
    );
}

#[test]
fn idle_caller_session_only_foreground_leg_has_no_stop_hint() {
    let mut env = TestEnv::new();
    let script = env.write(
        "linked.py",
        r#"
import json, os, pathlib, signal, sys, time
signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
print(json.dumps({'session':'r20-local-session', 'text':'done'}), flush=True)
pathlib.Path('linked-ready').touch()
while not pathlib.Path('release-linked').exists(): time.sleep(.02)
"#,
    );
    let worker = env.write(
        "worker.sh",
        "while [ ! -f release-worker ]; do sleep .02; done; echo LEG_OK",
    );
    env.with_config(&format!(
        "[harnesses.controller]\nbin='python3'\nargs=[{script:?}]\nprompt='stdin'\noutput='jsonl'\nsession_id_pointer='/session'\ntext_pointer='/text'\n[harnesses.worker]\nbin='/bin/sh'\nargs=[{worker:?}]\nprompt='stdin'\noutput='text'\nsuccess='exit_code'\n",
        script=script.to_str().unwrap(), worker=worker.to_str().unwrap()
    ));
    let out = env
        .rhand_bare()
        .args([
            "run",
            "-H",
            "controller",
            "--detach",
            "--json",
            "--idle-timeout",
            "3",
            "start",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let launch = parse_json(&out.stdout);
    let parent = launch["run_id"].as_str().unwrap();
    until(|| env.work.join("linked-ready").exists());
    // This worker is launched by the test process, never adopted by the controller.
    let mut worker = std::process::Command::new(common::rhand_bin());
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("RHAND_") {
            worker.env_remove(key);
        }
    }
    let mut worker = worker
        .current_dir(&env.work)
        .env("RHAND_HOME", &env.home)
        .env("RHAND_CONFIG", env.config.as_ref().unwrap())
        .env("CLAUDE_CODE_SESSION_ID", "r20-local-session")
        .args(["run", "-H", "worker", "--timeout", "15", "start"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut leg = None;
    until(|| {
        leg = std::fs::read_dir(env.home.join("runs"))
            .unwrap()
            .flatten()
            .find_map(|entry| {
                let id = entry.file_name().into_string().ok()?;
                let state = json_file(&env, &id, "state.json")?;
                (state["pid"] == worker.id() && state["child_pid"].is_u64()).then_some((id, state))
            });
        leg.is_some()
    });
    let (leg, worker_state) = leg.unwrap();
    let parent_result = result(&env, parent);
    std::fs::write(env.work.join("release-worker"), "go").unwrap();
    assert!(worker.wait().unwrap().success());
    assert_eq!(result(&env, &leg)["status"], "succeeded");
    assert!(worker_state["custody"].is_null());
    assert_eq!(worker_state["caller"]["session_id"], "r20-local-session");
    assert!(worker_state["invoker"]["evidence"]
        .as_array()
        .unwrap()
        .iter()
        .all(|item| !item.as_str().unwrap().starts_with("parent rhand run ")));
    assert_eq!(parent_result["native_session_id"], "r20-local-session");
    assert!(
        warnings(&parent_result).contains(&format!(
            "settled idle while 1 runs it launched were still running: {leg}"
        )),
        "{parent_result}"
    );
    assert!(
        !warnings(&parent_result).contains("rhand cancel"),
        "{parent_result}"
    );
}

#[test]
fn real_foreground_leg_survives_parent_cancel() {
    let runs = Runs::new("foreground");
    runs.cancel();
    let parent = result(&runs.env, &runs.parent);
    runs.finish_leg();
    assert_eq!(parent["status"], "cancelled", "{parent}");
    assert!(warnings(&parent).contains(&runs.leg), "{parent}");
    assert!(
        !warnings(&parent).contains(&format!("rhand cancel {}", runs.leg)),
        "{parent}"
    );
}

#[test]
fn real_marker_write_failure_leaves_target_alive_and_names_it() {
    let runs = Runs::new("cancel");
    let dir = runs.env.home.join("runs").join(&runs.leg);
    let mut state = json_file(&runs.env, &runs.leg, "state.json").unwrap();
    // Identity corruption is synthetic; the filesystem collision and all processes are real.
    state["pid_start"] = Value::from(state["pid_start"].as_u64().unwrap() + 1);
    std::fs::write(dir.join("state.json"), serde_json::to_vec(&state).unwrap()).unwrap();
    std::fs::create_dir(dir.join("killed-by-run-cleanup.json")).unwrap();
    runs.cancel();
    let parent = result(&runs.env, &runs.parent);
    let owner = state["pid"].as_u64().unwrap() as u32;
    assert!(
        rhand_runtime::store::pid_alive(owner),
        "target killed without a durable cause: {parent}"
    );
    assert!(warnings(&parent).contains("was not killed"), "{parent}");
    assert!(
        warnings(&parent).contains(&format!("rhand cancel {}", runs.leg)),
        "{parent}"
    );
    runs.finish_leg();
}
