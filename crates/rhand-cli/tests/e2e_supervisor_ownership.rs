//! Supervisor ownership through the real `rhand` binary and `rhand-mock`: when the detached
//! supervisor is SIGKILLed (no cleanup runs), its process groups still die. Both
//! the harness child's same-group grandchild and the version probe's same-group
//! grandchild are gone within a bounded time. PDEATHSIG alone kills only the
//! direct children.

mod common;

use common::*;
use serde_json::{json, Value};
use std::path::Path;
use std::time::{Duration, Instant};

fn wait_for<T>(what: &str, within: Duration, mut f: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + within;
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn kill9(pid: u32) -> bool {
    std::process::Command::new("kill")
        .args(["-KILL", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Live (non-zombie) members of process group `pgid`, from /proc.
fn group_members(pgid: u32) -> usize {
    std::fs::read_dir("/proc")
        .unwrap()
        .flatten()
        .filter(|e| {
            let Ok(stat) = std::fs::read_to_string(e.path().join("stat")) else {
                return false;
            };
            let mut f = stat
                .rsplit_once(')')
                .map(|(_, r)| r.split_whitespace())
                .into_iter()
                .flatten();
            let state = f.next();
            let pgrp = f.nth(1);
            state != Some("Z") && pgrp == Some(pgid.to_string().as_str())
        })
        .count()
}

fn read_u32(path: &Path) -> Option<u32> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn recover_abandoned(within: Duration, mut cancel: impl FnMut() -> Value) -> Value {
    wait_for("abandoned recovery after group death", within, || {
        let response = cancel();
        let deferred = response["outcome"] == "not_running"
            && response["message"]
                .as_str()
                .is_some_and(|message| message.starts_with("settlement is deferred:"));
        (!deferred).then_some(response)
    })
}

#[test]
fn deferred_group_recovery_is_retried() {
    // The first receipt is the transient response seen under partial /proc visibility.
    let mut responses = [
        json!({"outcome":"not_running", "message":"settlement is deferred: owner/group absence or the harness adapter could not be verified"}),
        json!({"outcome":"abandoned_settled", "message":"recovered"}),
    ].into_iter();
    let response = recover_abandoned(Duration::from_secs(1), || responses.next().unwrap());
    assert_eq!(response["outcome"], "abandoned_settled");
    assert!(responses.next().is_none());
}

#[test]
fn sigkilled_detached_supervisor_does_not_leave_its_process_groups_running() {
    let env = TestEnv::new();
    let rec = env.record_path("hang");
    let probe_gc = env.path("records/probe-grandchild.pid");
    let first_line = std::fs::read_to_string(fixture("claude/synthetic-e2e-no-result.ndjson"))
        .unwrap()
        .lines()
        .next()
        .unwrap()
        .to_string();
    let sc = env.scenario(
        "hang",
        json!({"stdout_lines": [first_line], "hang_secs": 60,
               "spawn_grandchild_sleep_secs": 120, "record_to": rec,
               "version_grandchild_pid_to": probe_gc, "version_hang_secs": 30}),
    );
    let out = env
        .rhand("claude", &sc)
        .args(["run", "--detach", "--json", "-H", "claude", "hi"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let run_dir = Path::new(v["run_dir"].as_str().unwrap()).to_path_buf();

    // Both grandchildren exist and the supervisor has recorded the harness child.
    let wait = Duration::from_secs(5);
    let harness_gc = wait_for("harness grandchild pid", wait, || {
        std::fs::read_to_string(&rec)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .and_then(|r| r["grandchild_pid"].as_u64())
            .map(|p| p as u32)
    });
    let probe_gc = wait_for("probe grandchild pid", wait, || read_u32(&probe_gc));
    let (sup, child) = wait_for("state.json pid + child_pid", wait, || {
        let st: Value =
            serde_json::from_slice(&std::fs::read(run_dir.join("state.json")).ok()?).ok()?;
        Some((st["pid"].as_u64()? as u32, st["child_pid"].as_u64()? as u32))
    });
    let processes = [
        (child, "harness child"),
        (harness_gc, "harness same-group grandchild"),
        (probe_gc, "version-probe same-group grandchild"),
    ]
    .map(|(pid, role)| {
        let identity = proc_identity(pid)
            .unwrap_or_else(|error| panic!("cannot inspect {role} {pid}: {error}"))
            .unwrap_or_else(|| panic!("{role} {pid} died before supervisor SIGKILL"));
        (identity, role)
    });

    // The supervisor dies without running any cleanup.
    assert!(kill9(sup), "cannot SIGKILL supervisor {sup}");

    // Guard: TERM at once, KILL after 3 s. Bound: 3 s grace + slack.
    let bound = Duration::from_secs(8);
    let deadline = Instant::now() + bound;
    let failures: Vec<_> = processes
        .iter()
        .filter_map(|(identity, role)| {
            identity
                .wait_dead_strict(deadline)
                .err()
                .map(|error| format!("{role} {identity:?}: {error}"))
        })
        .collect();
    if !failures.is_empty() {
        let mut cleanup = Reaper::new(v["run_id"].as_str().unwrap());
        for (identity, _) in processes {
            cleanup.register(identity);
        }
        panic!("guard did not establish process death: {failures:?}");
    }

    // The guard leaves last (its final SIGKILL includes itself): the group is empty.
    wait_for("the harness process group to empty", bound, || {
        (group_members(child) == 0).then_some(())
    });

    // A transiently unreadable /proc entry can defer recovery after the group is gone.
    let c = recover_abandoned(bound, || {
        let out = env
            .rhand_bare()
            .args(["cancel", v["run_id"].as_str().unwrap()])
            .output()
            .unwrap();
        serde_json::from_slice(&out.stdout).unwrap()
    });
    assert_eq!(c["outcome"], "abandoned_settled", "{c}");
    assert!(c["message"].as_str().is_some(), "{c}");
}
