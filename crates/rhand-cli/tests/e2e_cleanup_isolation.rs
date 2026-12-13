//! Supervisor cleanup and child environment isolation through `rhand` and `rhand-mock`.
//! The group guard stays armed through leftover cleanup, so SIGKILLing
//! the supervisor during that grace does not leave a TERM-ignoring member.
//! The detached supervisor's `RHAND_RUNS_DIR` never reaches the harness.

mod common;

use common::*;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

fn wait_for<T>(what: &str, within: Duration, mut f: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + within;
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn kill9(pid: u32) -> bool {
    std::process::Command::new("kill")
        .args(["-KILL", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn detach(env: &TestEnv, harness_bin: &Path, sc: &Path) -> (String, PathBuf) {
    let out = env
        .rhand_bare()
        .env(bin_env("claude"), harness_bin)
        .env("RHAND_MOCK_SCENARIO", sc)
        .args(["run", "--detach", "--json", "-H", "claude", "hi"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    (
        v["run_id"].as_str().unwrap().to_string(),
        PathBuf::from(v["run_dir"].as_str().unwrap()),
    )
}

/// Supervisor cleanup regression: the harness leaves a same-group, TERM-ignoring member that
/// does not hold the output pipes, then exits successfully. Once the member's
/// TERM marker shows cleanup has begun, SIGKILL the supervisor.
#[test]
fn supervisor_killed_during_leftover_cleanup_leaves_no_member() {
    let env = TestEnv::new();
    let marker = env.path("records/leftover-term");
    let pidfile = env.path("records/leftover.pid");
    // `sleep` inherits the ignored TERM; the shell records each TERM it ignores.
    let wrapper = env.write(
        "bin/harness.sh",
        &format!(
            "#!/bin/sh\n\
             case \" $* \" in *\" --version \"*) exec {mock} \"$@\";; esac\n\
             sh -c 'trap \"echo TERM > {marker}\" TERM; echo $$ > {pidfile}.tmp; \
             mv {pidfile}.tmp {pidfile}; while :; do sleep 1; done' </dev/null >/dev/null 2>&1 &\n\
             while [ ! -s {pidfile} ]; do sleep 0.01; done\n\
             exec {mock} \"$@\"\n",
            mock = mock_bin().display(),
            marker = marker.display(),
            pidfile = pidfile.display(),
        ),
    );
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let sc = env.scenario(
        "ok",
        json!({"stdout_file": fixture("claude/synthetic-e2e-success.ndjson")}),
    );
    let (_id, run_dir) = detach(&env, &wrapper, &sc);
    let member: u32 = wait_for("leftover pid", Duration::from_secs(10), || {
        std::fs::read_to_string(&pidfile).ok()?.trim().parse().ok()
    });
    // The member got 's SIGTERM: leftover cleanup (2 s grace) is under way.
    wait_for(
        "leftover cleanup SIGTERM marker",
        Duration::from_secs(10),
        || marker.exists().then_some(()),
    );
    let st: Value =
        serde_json::from_slice(&std::fs::read(run_dir.join("state.json")).unwrap()).unwrap();
    let sup = st["pid"].as_u64().unwrap() as u32;
    assert!(kill9(sup), "cannot SIGKILL supervisor {sup}");
    // The armed guard: TERM (ignored), 3 s grace, KILL. Bound with slack.
    let survived = wait_dead(member, Duration::from_secs(8));
    if survived {
        kill9(member);
    }
    assert!(
        !survived,
        "same-group member {member} outlived a supervisor SIGKILLed during leftover cleanup"
    );
}

/// `rhand __supervise` gets RHAND_RUNS_DIR; its harness child must not.
#[test]
fn detached_harness_does_not_inherit_rhand_runs_dir() {
    let env = TestEnv::new();
    let rec = env.record_path("env");
    let sc = env.scenario(
        "env",
        json!({"stdout_file": fixture("claude/synthetic-e2e-success.ndjson"), "record_to": rec}),
    );
    let (id, _dir) = detach(&env, &mock_bin(), &sc);
    let out = env
        .rhand_bare()
        .args(["wait", &id, "--timeout", "20"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let r = read_record(&rec);
    let env_keys: Vec<&String> = r["env"].as_object().unwrap().keys().collect();
    assert!(
        !env_keys.iter().any(|k| *k == "RHAND_RUNS_DIR"),
        "harness inherited RHAND_RUNS_DIR: {env_keys:?}"
    );
    assert!(
        env_keys.iter().any(|k| *k == "RHAND_RUN_ID"),
        "the documented RHAND_RUN_ID contract must stay: {env_keys:?}"
    );
}
