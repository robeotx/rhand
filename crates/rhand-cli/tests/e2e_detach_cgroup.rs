//! Real, free process/cgroup proof; no provider calls or mock harnesses.
mod common;

use serde_json::{json, Value};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct Scope {
    unit: String,
    launcher: Child,
}

impl Drop for Scope {
    fn drop(&mut self) {
        let _ = Command::new("systemctl")
            .args(["--user", "kill", "--signal=SIGKILL", &self.unit])
            .output();
        let _ = self.launcher.wait();
    }
}

fn eventually(mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !check() {
        assert!(Instant::now() < deadline, "process condition timed out");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn mcp(env: &common::TestEnv, name: &str, args: Value) -> Value {
    let wire = format!(
        "{}\n{}\n{}\n",
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"cgroup-test","version":"0"}}}),
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":name,"arguments":args}}),
    );
    let out = env
        .rhand_bare()
        .arg("mcp")
        .write_stdin(wire)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let reply: Value = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|v| v["id"] == 2)
        .expect("MCP tool reply");
    assert_ne!(reply["result"]["isError"], true, "{reply}");
    serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
}

#[test]
#[ignore = "requires Linux /proc and a systemd user manager; kills only its own transient scopes"]
fn cgroup_kill_is_settled_by_every_cold_reader() {
    for reader in [
        "status",
        "result",
        "runs",
        "wait",
        "cancel",
        "mcp-status",
        "mcp-result",
        "mcp-runs",
        "concurrent",
    ] {
        let mut env = common::TestEnv::new();
        let config = env.with_config(
            "[harnesses.sleeper]\nbin='/bin/sh'\nargs=['-c', 'exec sleep 300']\nprompt='stdin'\noutput='text'\nsuccess='exit_code'\n",
        );
        let unit = format!("rhand-cgroup-{}-{reader}.scope", std::process::id());
        let mut cmd = Command::new("systemd-run");
        for (key, _) in std::env::vars_os() {
            if key.to_str().is_some_and(|k| k.starts_with("RHAND_")) {
                cmd.env_remove(key);
            }
        }
        let launcher = cmd
            .args(["--user", "--scope", "--quiet", "--unit", &unit])
            .arg(common::rhand_bin())
            .args(["run", "-H", "sleeper", "--detach", "hold"])
            .current_dir(&env.work)
            .env("RHAND_HOME", &env.home)
            .env("RHAND_CONFIG", config)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .expect("systemd-run is required for this explicit integration test");
        let mut scope = Scope { unit, launcher };
        let mut state_path = env.path("not-created");
        let mut state = Value::Null;
        eventually(|| {
            if let Ok(entries) = std::fs::read_dir(env.home.join("runs")) {
                for entry in entries.flatten() {
                    let path = entry.path().join("state.json");
                    if let Ok(bytes) = std::fs::read(&path) {
                        if let Ok(value) = serde_json::from_slice::<Value>(&bytes) {
                            if value["state"] == "running" && value["child_pid"].is_number() {
                                state_path = path;
                                state = value;
                                return true;
                            }
                        }
                    }
                }
            }
            if let Some(exit) = scope.launcher.try_wait().unwrap() {
                assert!(exit.success(), "systemd scope failed: {exit}");
            }
            false
        });
        let id = state["run_id"].as_str().unwrap();
        let owner = state["pid"].as_u64().unwrap() as u32;
        let child = state["child_pid"].as_u64().unwrap() as u32;
        for pid in [owner, child] {
            let cg = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).unwrap();
            assert!(
                cg.contains(&scope.unit),
                "{pid} escaped caller cgroup: {cg}"
            );
        }
        let live = env
            .rhand_bare()
            .args(["status", id, "--json"])
            .output()
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&live.stdout).unwrap()["state"],
            "running"
        );
        assert!(!state_path.with_file_name("result.json").exists());
        let kill = Command::new("systemctl")
            .args(["--user", "kill", "--signal=SIGKILL", &scope.unit])
            .output()
            .unwrap();
        assert!(
            kill.status.success(),
            "{}",
            String::from_utf8_lossy(&kill.stderr)
        );
        scope.launcher.wait().unwrap();
        eventually(|| {
            !rhand_runtime::store::pid_alive(owner)
                && rhand_runtime::store::group_members(child).is_empty()
        });
        assert_eq!(
            serde_json::from_slice::<Value>(&std::fs::read(&state_path).unwrap()).unwrap()["state"],
            "running"
        );
        assert!(!state_path.with_file_name("result.json").exists());

        if reader == "concurrent" {
            let barrier = std::sync::Barrier::new(2);
            std::thread::scope(|s| {
                let first = s.spawn(|| {
                    barrier.wait();
                    env.rhand_bare()
                        .args(["status", id, "--json"])
                        .output()
                        .unwrap()
                });
                barrier.wait();
                let second = env
                    .rhand_bare()
                    .args(["result", id, "--json"])
                    .output()
                    .unwrap();
                assert!(first.join().unwrap().status.success());
                assert_eq!(second.status.code(), Some(1), "{second:?}");
            });
            let events =
                std::fs::read_to_string(state_path.with_file_name("events.ndjson")).unwrap();
            let finished = events
                .lines()
                .filter(|line| line.contains("run_finished"))
                .count();
            assert_eq!(finished, 1, "{events}");
        } else if let Some(name) = reader.strip_prefix("mcp-") {
            let value = match name {
                "runs" => mcp(&env, "rhand_list", json!({"what":"runs"}))[0].clone(),
                "status" => mcp(&env, "rhand_status", json!({"run_id":id})),
                _ => mcp(&env, "rhand_result", json!({"run_id":id})),
            };
            if name == "result" {
                assert_eq!(value["status"], "failed", "{value}");
                assert_eq!(value["failure"]["class"], "harness_crash", "{value}");
            } else {
                assert_eq!(value["state"], "settled", "{value}");
                assert_eq!(value["status"], "failed", "{value}");
            }
        } else {
            let mut cmd = env.rhand_bare();
            cmd.arg(reader);
            if reader != "runs" {
                cmd.arg(id);
            }
            if reader == "wait" {
                cmd.args(["--timeout", "5"]);
            }
            let out = cmd.arg("--json").output().unwrap();
            let expected = if matches!(reader, "result" | "wait") {
                1
            } else {
                0
            };
            assert_eq!(out.status.code(), Some(expected), "{reader}: {out:?}");
            let value: Value = serde_json::from_slice(&out.stdout).unwrap();
            match reader {
                "cancel" => assert_eq!(value["outcome"], "abandoned_settled", "{value}"),
                "wait" | "result" => {
                    assert_eq!(value["failure"]["class"], "harness_crash", "{value}")
                }
                _ => {
                    assert_eq!(value["state"], "settled", "{value}");
                    assert_eq!(value["status"], "failed", "{value}");
                }
            }
        }
        let result: Value = serde_json::from_slice(
            &std::fs::read(state_path.with_file_name("result.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(result["status"], "failed");
        assert_eq!(result["failure"]["class"], "harness_crash");
        assert!(result["failure"]["message"]
            .as_str()
            .unwrap()
            .contains("supervisor and child both gone"));
        assert_eq!(
            serde_json::from_slice::<Value>(&std::fs::read(&state_path).unwrap()).unwrap()["state"],
            "settled"
        );
        let status = env
            .rhand_bare()
            .args(["status", id, "--json"])
            .output()
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&status.stdout).unwrap()["state"],
            "settled"
        );
    }
}
