//! Real-process proofs for parent-facing wait; no mock harnesses.
mod common;

use common::{live_report, parse_json, require_live, Reaper, TestEnv};
use serde_json::{json, Value};
use std::process::Output;
use std::time::{Duration, Instant};

fn env() -> TestEnv {
    let mut env = TestEnv::new();
    // An explicit test-owned config is necessary: NO_USER_CONFIG skips it too.
    env.with_config(
        r#"[harnesses.wait-test]
bin = "/bin/sh"
args = ["-c", "{prompt}"]
prompt = "arg"
output = "text"
success = "exit_code"
"#,
    );
    env
}

fn code(out: &Output, expected: i32) {
    assert_eq!(
        out.status.code(),
        Some(expected),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn start(env: &TestEnv, script: &str, stall_secs: Option<u64>) -> (String, Reaper) {
    let mut cmd = env.rhand_bare();
    cmd.args(["run", "-H", "wait-test", "--detach", "--json", script]);
    if let Some(secs) = stall_secs {
        cmd.env("RHAND_STALL_NOTICE_SECS", secs.to_string());
    }
    let out = cmd.output().unwrap();
    code(&out, 0);
    let value = parse_json(&out.stdout);
    let id = value["run_id"].as_str().unwrap().to_owned();
    let reaper = Reaper::new(&id);
    (id, reaper)
}

fn wait(env: &TestEnv, args: &[&str]) -> Output {
    env.rhand_bare()
        .arg("wait")
        .args(args)
        .timeout(Duration::from_secs(150))
        .output()
        .unwrap()
}

fn status(env: &TestEnv, id: &str) -> Value {
    let out = env.rhand_bare().args(["status", id]).output().unwrap();
    code(&out, 0);
    parse_json(&out.stdout)
}

fn report(row: &str, started: Instant, calls: u64, details: Value) {
    live_report(
        row,
        json!({"test": row, "secs": started.elapsed().as_secs_f64(),
        "status": "passed", "failure_class": null,
        "served": details.get("model").and_then(|model| model.get("served")),
        "calls": calls, "exercised": true, "notes": details}),
    );
}

#[test]
#[ignore = "live: RHAND_LIVE=1; real shell processes, no model spend"]
fn free_wait_native_logs_grow_while_running() {
    let row = "free_wait_native_logs_grow_while_running";
    require_live(row);
    let started = Instant::now();
    let env = env();
    let (id, _reaper) = start(
        &env,
        "for i in 1 2 3 4 5; do echo tick; echo tick >&2; sleep 1; done; sleep 2",
        None,
    );
    let dir = env.home.join("runs").join(&id);
    let mut previous = [None, None];
    let mut grew = [false, false];
    let mut samples = Vec::new();
    while started.elapsed() < Duration::from_secs(6) && !grew.iter().all(|x| *x) {
        for (n, name) in ["stdout.native", "stderr.log"].iter().enumerate() {
            if let Ok(m) = std::fs::metadata(dir.join(name)) {
                let current = (m.len(), m.modified().unwrap());
                if let Some((len, modified)) = previous[n] {
                    if len > 0 && current.0 > len && current.1 > modified {
                        assert_eq!(status(&env, &id)["state"], "running");
                        grew[n] = true;
                        samples.push(json!({"file": name, "before_size": len, "after_size": current.0,
                            "before_mtime": modified.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64(),
                            "after_mtime": current.1.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64()}));
                    }
                }
                previous[n] = Some(current);
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        grew.iter().all(|x| *x),
        "native logs did not both grow live: {samples:?}"
    );
    code(&wait(&env, &[&id, "--timeout", "15"]), 0);
    report(row, started, 0, json!({"run_id": id, "samples": samples}));
}

#[test]
#[ignore = "live: RHAND_LIVE=1; real shell processes, no model spend"]
fn free_wait_returns_first_of_two_and_leaves_other_alive() {
    let row = "free_wait_returns_first_of_two_and_leaves_other_alive";
    require_live(row);
    let started = Instant::now();
    let env = env();
    let (slow, _slow_reaper) = start(&env, "sleep 30", None);
    let (fast, _fast_reaper) = start(&env, "sleep 1; echo ok", None);
    let out = wait(&env, &[&slow, &fast, "--timeout", "10", "--json"]);
    code(&out, 0);
    assert_eq!(parse_json(&out.stdout)["run_id"], fast);
    assert_eq!(status(&env, &slow)["state"], "running");
    let state = status(&env, &slow);
    let child = common::ProcId {
        pid: state["child_pid"].as_u64().unwrap() as u32,
        starttime: state["child_start"].as_u64().unwrap(),
    };
    assert!(child.alive());
    code(
        &env.rhand_bare()
            .args(["cancel", &slow, "--wait", "10"])
            .output()
            .unwrap(),
        130,
    );
    report(row, started, 0, json!({"first": fast, "other": slow}));
}

#[test]
#[ignore = "live: RHAND_LIVE=1; real shell processes, no model spend"]
fn free_wait_idle_after_fires_on_quiet_process() {
    let row = "free_wait_idle_after_fires_on_quiet_process";
    require_live(row);
    let started = Instant::now();
    let env = env();
    let (id, _reaper) = start(&env, "sleep 8; echo ok", None);
    let waiting = Instant::now();
    let out = wait(&env, &[&id, "--idle-after", "3", "--json"]);
    code(&out, 75);
    let value = parse_json(&out.stdout);
    assert_eq!(value["outcome"], "stalled");
    assert_eq!(value["run_id"], id);
    assert!(value["idle_secs"].as_u64().unwrap() >= 3);
    assert!(value["last_native_output_at"].is_null());
    assert!(waiting.elapsed() < Duration::from_secs(6));
    assert_eq!(status(&env, &id)["state"], "running");
    let later = wait(&env, &[&id, "--timeout", "15"]);
    code(&later, 0);
    assert_eq!(parse_json(&later.stdout)["status"], "succeeded");
    report(row, started, 0, value);
}

#[test]
#[ignore = "live: RHAND_LIVE=1; real shell processes, no model spend"]
fn free_wait_raw_output_resets_clock() {
    let row = "free_wait_raw_output_resets_clock";
    require_live(row);
    let started = Instant::now();
    let env = env();
    // Exercise each stream alone, so stdout cannot conceal a broken stderr clock.
    for redirect in ["", ">&2"] {
        let (id, _reaper) = start(
            &env,
            &format!("for i in 1 2 3 4 5 6; do echo tick {redirect}; sleep 1; done; echo ok"),
            None,
        );
        let out = wait(
            &env,
            &[&id, "--idle-after", "3", "--timeout", "15", "--json"],
        );
        code(&out, 0);
        assert_eq!(parse_json(&out.stdout)["status"], "succeeded");
    }
    report(row, started, 0, json!({"streams": ["stdout", "stderr"]}));
}

#[test]
#[ignore = "live: RHAND_LIVE=1; real shell processes, no model spend"]
fn free_wait_empty_stderr_creation_does_not_reset_idle() {
    let row = "free_wait_empty_stderr_creation_does_not_reset_idle";
    require_live(row);
    let started = Instant::now();
    let env = env();
    let (id, _reaper) = start(&env, "echo ready; sleep 30", None);
    let dir = env.home.join("runs").join(&id);
    while std::fs::metadata(dir.join("stdout.native")).map_or(true, |m| m.len() == 0) {
        assert!(started.elapsed() < Duration::from_secs(5), "no stdout");
        std::thread::sleep(Duration::from_millis(50));
    }
    // Retain the real stderr file and its open writer, then create a new empty path.
    std::fs::rename(dir.join("stderr.log"), dir.join("stderr.original")).unwrap();
    let out = std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(1500));
            std::fs::File::create(dir.join("stderr.log")).unwrap();
        });
        wait(
            &env,
            &[&id, "--idle-after", "4", "--timeout", "5", "--json"],
        )
    });
    code(&out, 75);
    let value = parse_json(&out.stdout);
    assert_eq!(value["outcome"], "stalled", "{value}");
    assert!(value["idle_secs"].as_u64().unwrap() >= 4);
    assert_eq!(status(&env, &id)["state"], "running");
    report(row, started, 0, value);
}

#[test]
#[ignore = "live: RHAND_LIVE=1; real shell processes, no model spend"]
fn free_wait_idle_after_beyond_stall_notice() {
    let row = "free_wait_idle_after_beyond_stall_notice";
    require_live(row);
    let started = Instant::now();
    let env = env();
    let (id, _reaper) = start(&env, "sleep 12", Some(1));
    let out = wait(&env, &[&id, "--idle-after", "4", "--json"]);
    code(&out, 75);
    assert_eq!(parse_json(&out.stdout)["outcome"], "stalled");
    assert!(started.elapsed() < Duration::from_secs(8));
    let logs = env.rhand_bare().args(["logs", &id]).output().unwrap();
    code(&logs, 0);
    assert!(String::from_utf8_lossy(&logs.stdout).contains("(stall)"));
    assert_eq!(status(&env, &id)["state"], "running");
    code(
        &env.rhand_bare()
            .args(["cancel", &id, "--wait", "10"])
            .output()
            .unwrap(),
        130,
    );
    report(row, started, 0, parse_json(&out.stdout));
}

#[test]
#[ignore = "live: RHAND_LIVE=1; real Claude CLI, one paid haiku call"]
fn paid_wait_claude_single_id_json_unchanged() {
    let row = "paid_wait_claude_single_id_json_unchanged";
    require_live(row);
    let started = Instant::now();
    let env = TestEnv::new();
    // The smoke-claude preset specifies haiku, with default native permissions.
    let out = env
        .rhand_live()
        .args([
            "run",
            "-H",
            "claude",
            "-m",
            "haiku",
            "--perms",
            "native",
            "--detach",
            "--json",
            "Reply with exactly OK",
        ])
        .output()
        .unwrap();
    code(&out, 0);
    let v = parse_json(&out.stdout);
    let id = v["run_id"].as_str().unwrap();
    let _reaper = Reaper::new(id);
    let plain = wait(&env, &[id, "--timeout", "120"]);
    code(&plain, 0);
    let json_out = wait(&env, &[id, "--json"]);
    code(&json_out, 0);
    let result = env.rhand_live().args(["result", id]).output().unwrap();
    code(&result, 0);
    assert_eq!(plain.stdout, result.stdout);
    assert_eq!(json_out.stdout, result.stdout);
    let value = parse_json(&plain.stdout);
    assert_eq!(value["status"], "succeeded");
    let _: rhand_core::RunResult = serde_json::from_slice(&plain.stdout).unwrap();
    report(
        row,
        started,
        1,
        json!({"run_id": id, "model": value["model"], "usage": value["usage"]}),
    );
}

#[test]
#[ignore = "live: RHAND_LIVE=1; real shell processes, no model spend"]
fn free_wait_timeout_and_invalid_id_leave_runs_running() {
    let row = "free_wait_timeout_and_invalid_id_leave_runs_running";
    require_live(row);
    let started = Instant::now();
    let env = env();
    let (a, _a_reaper) = start(&env, "sleep 15; echo ok", None);
    let (b, _b_reaper) = start(&env, "sleep 15; echo ok", None);
    let out = wait(&env, &[&a, &b, "--timeout", "1", "--json"]);
    code(&out, 75);
    let value = parse_json(&out.stdout);
    assert_eq!(value["outcome"], "still_running");
    assert_eq!(value["states"].as_array().unwrap().len(), 2);
    let single = wait(&env, &[&a, "--timeout", "0"]);
    code(&single, 75);
    assert_eq!(parse_json(&single.stdout)["outcome"], "still_running");
    code(&wait(&env, &[&a, "not-a-run", "--timeout", "0"]), 2);
    code(&wait(&env, &[&a, "--idle-after", "0"]), 2);
    for id in [&a, &b] {
        assert_eq!(status(&env, id)["state"], "running");
        code(
            &env.rhand_bare()
                .args(["cancel", id, "--wait", "10"])
                .output()
                .unwrap(),
            130,
        );
    }
    report(row, started, 0, value);
}

#[test]
#[ignore = "live: RHAND_LIVE=1; real shell processes, no model spend"]
fn free_wait_existing_output_timestamp_and_text_footer() {
    let row = "free_wait_existing_output_timestamp_and_text_footer";
    require_live(row);
    let started = Instant::now();
    let env = env();
    let (id, _reaper) = start(&env, "echo ready; sleep 15", None);
    let log = env.home.join("runs").join(&id).join("stdout.native");
    while std::fs::metadata(&log).map_or(true, |m| m.len() == 0) {
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "native output never appeared"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let at = std::fs::metadata(&log)
        .unwrap()
        .modified()
        .unwrap()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    std::thread::sleep(Duration::from_secs(4));
    let waiting = Instant::now();
    let out = wait(&env, &[&id, "--idle-after", "3", "--json"]);
    code(&out, 75);
    assert!(waiting.elapsed() < Duration::from_secs(2));
    let value = parse_json(&out.stdout);
    assert_eq!(
        value["last_native_output_at"],
        rhand_claude::parse::epoch_to_rfc3339(&json!(at)).unwrap()
    );
    let text = wait(&env, &[&id, "--idle-after", "3"]);
    code(&text, 75);
    assert!(text.stdout.is_empty());
    let footer = String::from_utf8(text.stderr).unwrap();
    assert_eq!(footer.lines().count(), 1);
    assert!(footer.contains("stalled") && footer.contains("nothing cancelled"));
    assert_eq!(status(&env, &id)["state"], "running");
    code(
        &env.rhand_bare()
            .args(["cancel", &id, "--wait", "10"])
            .output()
            .unwrap(),
        130,
    );
    report(row, started, 0, value);
}

#[test]
#[ignore = "live: RHAND_LIVE=1; real shell processes, no model spend"]
fn free_wait_first_failed_run_mirrors_exit() {
    let row = "free_wait_first_failed_run_mirrors_exit";
    require_live(row);
    let started = Instant::now();
    let env = env();
    let (slow, _slow_reaper) = start(&env, "sleep 15; echo ok", None);
    let (failed, _failed_reaper) = start(&env, "sleep 1; echo failed; exit 7", None);
    let out = wait(&env, &[&slow, &failed, "--timeout", "10"]);
    code(&out, 1);
    let value = parse_json(&out.stdout);
    assert_eq!(value["run_id"], failed);
    assert_eq!(value["status"], "failed");
    assert_eq!(status(&env, &slow)["state"], "running");
    code(
        &env.rhand_bare()
            .args(["cancel", &slow, "--wait", "10"])
            .output()
            .unwrap(),
        130,
    );
    report(row, started, 0, value);
}
