//! Real local shell processes, durable run state and MCP stdio; no models or mocks.
mod common;

use common::TestEnv;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

fn env() -> TestEnv {
    let mut env = TestEnv::new();
    env.with_config("[harnesses.shell]\nbin='/bin/sh'\nargs=['-c', '{prompt}']\nprompt='arg'\noutput='text'\nsuccess='exit_code'\n[presets.a]\nharness='shell'\n[presets.b]\nharness='shell'\n");
    env
}

fn output(env: &TestEnv, args: &[&str]) -> Output {
    let out = env.rhand_bare().args(args).output().unwrap();
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn value(env: &TestEnv, args: &[&str]) -> Value {
    serde_json::from_slice(&output(env, args).stdout).unwrap()
}

#[test]
fn describe_known_run_ids_teaches_status_and_resume_without_launching() {
    let env = env();
    let run = value(&env, &["run", "-H", "shell", "--json", "printf done"]);
    let id = run["run_id"].as_str().unwrap();
    for arg in [
        id.to_string(),
        id[..8].to_ascii_lowercase(),
        format!("  {id}  "),
    ] {
        let out = env
            .rhand_bare()
            .args(["describe", "-H", "shell", &arg])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2));
        assert!(out.stdout.is_empty());
        let error = String::from_utf8(out.stderr).unwrap();
        let trimmed = arg.trim();
        assert!(error.contains(&format!("'{trimmed}' is a run id, not a prompt. Inspect that run with `rhand status {id}`; preview continuing it with `rhand describe --resume-run {id} \"<prompt>\"`.")), "{error}");
    }
    for prompt in ["01ZZZZZZZZZZZZZZZZZZZZZZZZ", &id[..7], "ordinary prompt"] {
        let preview = value(&env, &["describe", "-H", "shell", prompt]);
        assert_eq!(preview["admission"], "allowed");
    }
    let runs = String::from_utf8(output(&env, &["runs", "--limit", "0"]).stdout).unwrap();
    assert_eq!(runs.lines().count(), 1, "describe must not create runs");
}

fn until(what: &str, mut ready: impl FnMut() -> bool) {
    let stop = Instant::now() + Duration::from_secs(15);
    while !ready() {
        assert!(Instant::now() < stop, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

struct Running(Option<Child>);

impl Drop for Running {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

// Reuse TestEnv's complete per-command environment for streaming process inspection.
fn command(env: &TestEnv) -> Command {
    let configured = env.rhand_bare();
    let mut cmd = Command::new(configured.get_program());
    cmd.current_dir(configured.get_current_dir().unwrap());
    for (key, value) in configured.get_envs() {
        match value {
            Some(value) => {
                cmd.env(key, value);
            }
            None => {
                cmd.env_remove(key);
            }
        }
    }
    cmd
}

fn announcements(stderr: &str) -> Vec<String> {
    stderr
        .lines()
        .filter_map(|line| line.strip_prefix("rhand: run_id="))
        .filter_map(|ack| ack.split_whitespace().next())
        .map(str::to_owned)
        .collect()
}

#[test]
fn live_run_is_announced_before_settlement_with_cli_and_mcp_metadata() {
    let env = env();
    let mut child = command(&env)
        .args([
            "run",
            "-H",
            "shell",
            "--json",
            "--tag",
            "team=discovery",
            "--tag",
            "batch=live",
            "touch started; while [ ! -f release ]; do sleep 0.02; done; printf done",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stderr = child.stderr.take().unwrap();
    let mut child = Running(Some(child));
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines() {
            if tx.send(line.unwrap()).is_err() {
                break;
            }
        }
    });
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut seen = Vec::new();
    let id = loop {
        let line = rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("launch run_id before the gated child finishes");
        let found = line
            .strip_prefix("rhand: run_id=")
            .and_then(|ack| ack.split_whitespace().next())
            .map(str::to_owned);
        seen.push(line);
        if let Some(id) = found {
            break id;
        }
    };
    let state_file = env.home.join("runs").join(&id).join("state.json");
    let initial: Value = serde_json::from_slice(&std::fs::read(&state_file).unwrap()).unwrap();
    let check_metadata = |state: &Value| {
        assert_eq!(state["cwd"], env.work.to_str().unwrap());
        assert_eq!(state["tags"]["team"], "discovery");
        assert_eq!(state["tags"]["batch"], "live");
    };
    check_metadata(&initial);
    until("real shell has started", || {
        env.work.join("started").exists()
    });
    assert!(child.0.as_mut().unwrap().try_wait().unwrap().is_none());
    let state = value(&env, &["status", &id]);
    assert_eq!(state["state"], "running", "{state}");
    check_metadata(&state);
    let wire = format!(
        "{}\n{}\n",
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"discovery-e2e","version":"1"}}}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{
            "name":"rhand_status","arguments":{"run_id":id}}})
    );
    let mcp = env
        .rhand_bare()
        .arg("mcp")
        .write_stdin(wire)
        .output()
        .unwrap();
    assert!(
        mcp.status.success(),
        "{}",
        String::from_utf8_lossy(&mcp.stderr)
    );
    let reply = String::from_utf8_lossy(&mcp.stdout)
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|line| line["id"] == 2)
        .expect("MCP status response");
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    check_metadata(&reply["result"]["structuredContent"]);
    assert!(child.0.as_mut().unwrap().try_wait().unwrap().is_none());
    std::fs::write(env.work.join("release"), "go").unwrap();
    until("gated run finishes", || {
        child.0.as_mut().unwrap().try_wait().unwrap().is_some()
    });
    let out = child.0.take().unwrap().wait_with_output().unwrap();
    assert!(out.status.success());
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["run_id"], id);
    assert_eq!(result["final_text"], "done");
    seen.extend(rx.iter());
    assert_eq!(announcements(&seen.join("\n")), vec![id]);
}

#[test]
fn discovery_filters_precede_limit_and_legacy_states_remain_readable() {
    let env = env();
    std::fs::create_dir(env.work.join("nested")).unwrap();
    let run = |batch: &str, cwd: &str| {
        value(
            &env,
            &[
                "run",
                "-H",
                "shell",
                "--json",
                "--tag",
                "team=discovery",
                "--tag",
                batch,
                "--cwd",
                cwd,
                "printf ok",
            ],
        )
    };
    let older = run("batch=match", ".");
    let newer = run("batch=match", ".");
    let nested = run("batch=match", "nested");
    let _nonmatch = run("batch=other", ".");
    let list = |extra: &[&str]| {
        let mut args = vec!["runs"];
        args.extend(extra);
        String::from_utf8(output(&env, &args).stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>()
    };
    let one = list(&[
        "--tag",
        "team=discovery",
        "--tag",
        "batch=match",
        "--cwd",
        ".",
        "--limit",
        "1",
    ]);
    assert_eq!(one.len(), 1);
    assert_eq!(one[0]["run_id"], newer["run_id"]);
    let all = list(&[
        "--tag",
        "team=discovery",
        "--tag",
        "batch=match",
        "--cwd",
        env.work.to_str().unwrap(),
        "--limit",
        "0",
    ]);
    assert_eq!(
        all.iter().map(|s| &s["run_id"]).collect::<Vec<_>>(),
        vec![&newer["run_id"], &older["run_id"]]
    );
    let sub = list(&["--cwd", "nested", "--tag", "batch=match", "--limit", "0"]);
    assert_eq!(sub.len(), 1);
    assert_eq!(sub[0]["run_id"], nested["run_id"]);
    assert!(list(&[
        "--tag",
        "team=discovery",
        "--tag",
        "team=other",
        "--limit",
        "0"
    ])
    .is_empty());
    let dir = std::path::Path::new(older["run_dir"].as_str().unwrap());
    let file = dir.join("state.json");
    let mut legacy: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    legacy.as_object_mut().unwrap().remove("cwd");
    legacy.as_object_mut().unwrap().remove("tags");
    std::fs::write(&file, legacy.to_string()).unwrap();
    let request = std::fs::read(dir.join("request.json")).unwrap();
    let status = value(&env, &["status", older["run_id"].as_str().unwrap()]);
    assert_eq!(status["run_id"], older["run_id"]);
    assert!(
        status["cwd"].is_null(),
        "legacy state must not backfill request cwd"
    );
    assert!(status["tags"].is_null() || status["tags"] == json!({}));
    assert_eq!(std::fs::read(dir.join("request.json")).unwrap(), request);
    assert!(list(&["--limit", "0"])
        .iter()
        .any(|s| s["run_id"] == older["run_id"]));
}

#[test]
fn single_fanout_and_detached_announce_each_returned_id_once() {
    let env = env();
    for (fanout, detached) in [(false, false), (true, false), (false, true), (true, true)] {
        let mut args = vec!["run", "--json"];
        if fanout {
            args.extend(["-c", "a", "-c", "b"]);
        } else {
            args.extend(["-H", "shell"]);
        }
        if detached {
            args.push("--detach");
        }
        args.push("printf ok");
        let out = output(&env, &args);
        let result: Value = serde_json::from_slice(&out.stdout).unwrap();
        let rows = result.as_array().cloned().unwrap_or_else(|| vec![result]);
        assert_eq!(rows.len(), if fanout { 2 } else { 1 });
        let mut ids = rows
            .iter()
            .map(|row| row["run_id"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        let mut announced = announcements(&String::from_utf8_lossy(&out.stderr));
        ids.sort();
        announced.sort();
        assert_eq!(announced, ids, "fanout={fanout}, detached={detached}");
        if detached {
            for id in ids {
                output(&env, &["wait", &id, "--timeout", "10"]);
            }
        }
    }
}
