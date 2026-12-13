//! Real CLI/read-only retained records, plus a gated real Muse echo/cgroup proof.
mod common;

use common::{parse_json, TestEnv};
use rhand_core::RunRequest;
use rhand_runtime::{scope::Custody, RunStore, SessionIndexEntry};
use serde_json::Value;

const SID: &str = "d17b604a-57ab-418f-a5cc-47f8d71122ae";

fn prior(env: &TestEnv, timeout: Option<u64>, independent: bool) -> String {
    let store = RunStore::at(env.home.join("runs"));
    let handle = store
        .create(&RunRequest {
            harness: "claude".into(),
            cwd: Some(env.work.clone()),
            timeout_secs: timeout,
            on_settle: Some("printf old-hook-must-not-run".into()),
            provenance: [("on_settle".into(), "cli".into())].into(),
            tags: [
                ("row".into(), "test:task-1".into()),
                ("seat".into(), "tester".into()),
                ("rhand_native_passthrough".into(), "old admission".into()),
                ("rhand_isolation".into(), "isolated".into()),
            ]
            .into(),
            ..Default::default()
        })
        .unwrap();
    let mut state = handle.state().unwrap();
    state.native_session_id = Some(SID.into());
    if independent {
        state.custody = Some(Custody {
            mode: "independent".into(),
            ready: true,
            cgroup: Some("/old/rhand.scope".into()),
            memory_max_bytes: Some(2 * 1024 * 1024 * 1024),
            memory_swap_max_bytes: Some(0),
        });
    }
    handle.write_state(&state).unwrap();
    store
        .index_session(&SessionIndexEntry {
            native_session_id: SID.into(),
            harness: "claude".into(),
            run_id: handle.run_id.clone(),
        })
        .unwrap();
    handle.run_id
}

#[test]
fn native_resume_retains_timeout_and_explicit_timeout_choices_win() {
    for timeout in [None, Some(83)] {
        let mut env = TestEnv::new();
        let id = prior(&env, timeout, false);
        env.with_config("[presets.limit]\nharness='claude'\ntimeout_secs=12\n[presets.unlimited]\nharness='claude'\ntimeout_secs=0\n");
        for (flags, expected, source) in [
            (vec![], timeout, format!("run:{id}")),
            (vec!["--timeout", "9"], Some(9), "cli".into()),
            (vec!["--no-timeout"], None, "cli".into()),
            (vec!["-c", "limit"], Some(12), "preset:limit".into()),
            (vec!["-c", "unlimited"], None, "preset:unlimited".into()),
        ] {
            let out = env
                .rhand_bare()
                .env("RHAND_CLAUDE_BIN", "/bin/true")
                .args(["describe", "-H", "claude", "--resume", SID])
                .args(flags)
                .arg("continue")
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            let plan = parse_json(&out.stdout);
            assert_eq!(
                plan["request"]["timeout_secs"],
                serde_json::json!(expected),
                "{plan}"
            );
            assert_eq!(plan["provenance"]["timeout_secs"], source);
            assert!(plan["request"]["on_settle"].is_null());
        }
        assert!(
            !env.home.join("runs").join(id).join("result.json").exists(),
            "read-only lookup recovered the source"
        );
    }
}

#[test]
fn resume_run_clears_old_hook_and_accepts_a_new_launch_hook() {
    let mut env = TestEnv::new();
    let id = prior(&env, None, false);
    for (config, hook, expected, source) in [
        ("[defaults]\n", None, None, Value::Null),
        (
            "[defaults]\non_settle='printf current-default'\n",
            None,
            Some("printf current-default"),
            serde_json::json!("defaults"),
        ),
        (
            "[defaults]\non_settle='printf current-default'\n",
            Some("printf new-hook"),
            Some("printf new-hook"),
            serde_json::json!("cli"),
        ),
    ] {
        env.with_config(config);
        let mut cmd = env.rhand_bare();
        cmd.env("RHAND_CLAUDE_BIN", "/bin/true")
            .args(["describe", "--resume-run", &id]);
        if let Some(hook) = hook {
            cmd.args(["--on-settle", hook, "--tag", "seat=replacement"]);
        }
        let out = cmd.arg("continue").output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let request = &parse_json(&out.stdout)["request"];
        assert_eq!(request["on_settle"], serde_json::json!(expected));
        assert_eq!(request["provenance"]["on_settle"], source);
        assert_eq!(
            request["tags"],
            if hook.is_some() {
                serde_json::json!({"seat":"replacement"})
            } else {
                serde_json::json!({"row":"test:task-1","seat":"tester"})
            }
        );
    }
}

#[test]
fn native_resume_retains_timeout_from_an_unindexed_source() {
    let env = TestEnv::new();
    let handle = RunStore::at(env.home.join("runs"))
        .create(&RunRequest {
            harness: "claude".into(),
            timeout_secs: None,
            cwd: Some(env.work.clone()),
            ..Default::default()
        })
        .unwrap();
    let mut state = handle.state().unwrap();
    state.native_session_id = Some(SID.into());
    handle.write_state(&state).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(2));
    let newer = RunStore::at(env.home.join("runs"))
        .create(&RunRequest {
            harness: "claude".into(),
            cwd: Some(env.work.clone()),
            ..Default::default()
        })
        .unwrap();
    assert!(newer.run_id > handle.run_id);
    // A real directory trips any unnecessary attempt to read this unrelated run's log.
    std::fs::create_dir(newer.events_path()).unwrap();
    let out = env
        .rhand_bare()
        .env("RHAND_CLAUDE_BIN", "/bin/true")
        .args(["describe", "-H", "claude", "--resume", SID, "continue"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let plan = parse_json(&out.stdout);
    assert!(plan["request"]["timeout_secs"].is_null(), "{plan}");
    assert_eq!(
        plan["provenance"]["timeout_secs"],
        format!("run:{}", handle.run_id)
    );
    assert!(!handle.dir.join("result.json").exists());
}

#[test]
fn independent_resume_without_detach_refuses_before_creating_a_run() {
    let env = TestEnv::new();
    let id = prior(&env, None, true);
    let out = env
        .rhand_bare()
        .env("RHAND_CLAUDE_BIN", "/bin/true")
        .args(["run", "--resume-run", &id, "continue"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("pass --detach"));
    assert_eq!(std::fs::read_dir(env.home.join("runs")).unwrap().count(), 1);
}

#[test]
fn mcp_independent_resume_refuses_instead_of_dropping_custody() {
    let env = TestEnv::new();
    let id = prior(&env, None, true);
    let wire = format!(
        "{}\n{}\n",
        serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"r25-custody","version":"1"}}}),
        serde_json::json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"rhand_start","arguments":{"resume_run":id,"prompt":"continue"}}})
    );
    let out = env
        .rhand_bare()
        .args(["mcp", "--max-perms", "yolo"])
        .write_stdin(wire)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let reply: Value = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|v| v["id"] == 2)
        .unwrap();
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    assert!(reply.to_string().contains("independent custody"), "{reply}");
    assert_eq!(std::fs::read_dir(env.home.join("runs")).unwrap().count(), 1);
}

#[test]
fn detached_ack_warns_only_when_wall_clock_default_is_applied() {
    let mut env = TestEnv::new();
    env.with_config("[harnesses.shell]\nbin='/bin/sh'\nargs=['-c','printf ok']\noutput='text'\nsuccess='exit_code'\n[presets.explicit]\nharness='shell'\ntimeout_secs=3600\n");
    for (flags, warns) in [
        (vec![], true),
        (vec!["--no-timeout"], false),
        (vec!["--timeout", "3600"], false),
        (vec!["-c", "explicit"], false),
    ] {
        let out = env
            .rhand_bare()
            .args(["run", "-H", "shell", "--detach", "--json"])
            .args(flags)
            .arg("hi")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stderr).contains(
                "default 3600 s wall-clock applies; pass --no-timeout or --timeout for long legs"
            ),
            warns
        );
        let launch = parse_json(&out.stdout);
        let out = env
            .rhand_bare()
            .args(["wait", launch["run_id"].as_str().unwrap(), "--json"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    }
}

fn muse(env: &TestEnv) -> assert_cmd::Command {
    let mut cmd = env.rhand_bare();
    cmd.env("XDG_DATA_HOME", env.path("data"))
        .env("XDG_CONFIG_HOME", env.path("config"))
        .env("XDG_STATE_HOME", env.path("state"))
        .env("MUSE_AUTH_PATH", env.path("absent-auth.json"))
        .env("MUSE_NO_AUTO_UPDATE", "1");
    cmd
}

fn wait(env: &TestEnv, launch: &Value) -> Value {
    let out = env
        .rhand_bare()
        .args(["wait", launch["run_id"].as_str().unwrap(), "--json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    parse_json(&out.stdout)
}

#[test]
#[ignore = "RHAND_LIVE=1; real Muse binary with offline echo provider"]
fn free_detached_settle_default_fires_once_fresh_and_on_resume() {
    common::require_live("free_detached_settle_default_fires_once_fresh_and_on_resume");
    let mut env = TestEnv::new();
    let launch = |env: &TestEnv, args: &[&str]| {
        let out = muse(env)
            .args(["run", "--detach", "--json"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let launch = parse_json(&out.stdout);
        let result = wait(env, &launch);
        let run_id = result["run_id"].as_str().unwrap();
        let dir = std::path::Path::new(result["run_dir"].as_str().unwrap());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let receipt = loop {
            if let Ok(bytes) = std::fs::read(dir.join("on-settle.json")) {
                let record = parse_json(&bytes);
                if record["finished_at"].is_string() {
                    break record;
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "missing receipt for {run_id}"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        assert_eq!(receipt["exit"], 0);
        for verb in ["status", "result"] {
            env.rhand_bare()
                .args([verb, run_id, "--json"])
                .assert()
                .success();
        }
        let request = parse_json(&std::fs::read(dir.join("request.json")).unwrap());
        assert_eq!(request["provenance"]["on_settle"], "defaults");
        result
    };
    env.with_config(
        "[defaults]\non_settle = '''printf '%s\\n' \"$RHAND_RUN_ID\" >> fresh-hook'''\n",
    );
    let fresh = launch(
        &env,
        &[
            "-H",
            "muse",
            "--perms",
            "yolo",
            "--disable-sandbox",
            "--tag",
            "row=test:task-1",
            "--tag",
            "seat=tester",
            "first",
            "--",
            "--provider",
            "echo",
            "--disable-reminders",
            "--no-foreign-personal-context",
            "--max-model-steps",
            "1",
        ],
    );
    let fresh_id = fresh["run_id"].as_str().unwrap();
    env.with_config(
        "[defaults]\non_settle = '''printf '%s\\n' \"$RHAND_RUN_ID\" >> resumed-hook'''\n",
    );
    let resumed = launch(&env, &["--resume-run", fresh_id, "continue"]);
    let resumed_id = resumed["run_id"].as_str().unwrap();
    assert!(fresh["native_session_id"].is_string());
    assert_eq!(fresh["native_session_id"], resumed["native_session_id"]);
    assert_eq!(fresh["tags"], resumed["tags"]);
    assert_eq!(
        std::fs::read_to_string(env.work.join("fresh-hook")).unwrap(),
        format!("{fresh_id}\n")
    );
    assert_eq!(
        std::fs::read_to_string(env.work.join("resumed-hook")).unwrap(),
        format!("{resumed_id}\n")
    );
    eprintln!(
        "R39 settle evidence fresh={fresh_id} resumed={resumed_id} native={}",
        fresh["native_session_id"]
    );
}

#[test]
#[ignore = "RHAND_LIVE=1; real Muse echo provider and systemd user memory delegation"]
fn free_resume_run_keeps_independent_custody_and_explicit_limits_override() {
    common::require_live("free_resume_run_keeps_independent_custody_and_explicit_limits_override");
    let env = TestEnv::new();
    let out = muse(&env)
        .args([
            "run",
            "-H",
            "muse",
            "--disable-sandbox",
            "--perms",
            "yolo",
            "--detach",
            "--own-scope",
            "--scope-memory-mib",
            "2048",
            "--scope-swap-mib",
            "0",
            "--no-timeout",
            "--json",
            "first",
            "--",
            "--provider",
            "echo",
            "--disable-reminders",
            "--no-foreign-personal-context",
            "--max-model-steps",
            "1",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let original = parse_json(&out.stdout);
    assert!(wait(&env, &original)["native_session_id"].is_string());
    let source = original["run_id"].as_str().unwrap();
    for (flags, memory, inherited) in [
        (vec![], 2048_u64, true),
        (
            vec![
                "--own-scope",
                "--scope-memory-mib",
                "1536",
                "--scope-swap-mib",
                "0",
            ],
            1536,
            false,
        ),
    ] {
        let out = muse(&env)
            .args(["run", "--resume-run", source, "--detach", "--json"])
            .args(flags)
            .arg("continue")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let launch = parse_json(&out.stdout);
        let ack = String::from_utf8_lossy(&out.stderr);
        let custody_source = if inherited {
            format!("run:{source}")
        } else {
            "cli".into()
        };
        assert!(
            ack.contains(&format!("custody=independent({custody_source})")),
            "{ack}"
        );
        let result = wait(&env, &launch);
        let out = env
            .rhand_bare()
            .args(["status", launch["run_id"].as_str().unwrap(), "--json"])
            .output()
            .unwrap();
        let state = parse_json(&out.stdout);
        assert_eq!(state["custody"]["mode"], "independent");
        assert_eq!(state["custody"]["ready"], true);
        assert_eq!(state["custody"]["memory_max_bytes"], memory * 1024 * 1024);
        assert_eq!(state["custody"]["memory_swap_max_bytes"], 0);
        assert!(state["custody"]["cgroup"]
            .as_str()
            .unwrap()
            .contains(&format!(
                "rhand-{}.scope",
                launch["run_id"].as_str().unwrap()
            )));
        common::live_report(
            "free_resume_run_keeps_independent_custody_and_explicit_limits_override",
            serde_json::json!({"result":result,"custody":state["custody"]}),
        );
    }
}
