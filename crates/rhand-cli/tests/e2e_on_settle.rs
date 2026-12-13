//! Real local shell processes and files; no provider calls or mock harnesses.
mod common;

use common::{parse_json, TestEnv};
use serde_json::{json, Value};
use std::path::Path;
use std::time::{Duration, Instant};

fn env() -> TestEnv {
    let mut env = TestEnv::new();
    env.with_config(SHELL_CONFIG);
    env
}

const SHELL_CONFIG: &str = "[harnesses.shell]\nbin='/bin/sh'\nargs=['-c','{prompt}']\nprompt='arg'\noutput='text'\nsuccess='exit_code'\n";

fn eventually(mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !check() {
        assert!(Instant::now() < deadline, "hook condition did not complete");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn record(dir: &Path) -> Value {
    parse_json(&std::fs::read(dir.join("on-settle.json")).unwrap())
}

#[test]
fn hook_receives_final_result_and_environment_once_for_success_and_failure() {
    for (prompt, status, exit) in [("printf ok", "succeeded", 0), ("exit 7", "failed", 1)] {
        let env = env();
        let hook = "test -f \"$RHAND_RUN_DIR/result.json\" || exit 99; cat > hook-input.json; printf '%s\\n' \"$RHAND_RUN_ID\" \"$RHAND_RUN_STATUS\" \"$RHAND_RUN_DIR\" \"$RHAND_RUN_EXIT\" > hook-env; printf x >> hook-count; printf hook-stderr >&2";
        let out = env
            .rhand_bare()
            .args(["run", "-H", "shell", "--json", "--on-settle", hook, prompt])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(exit), "{out:?}");
        let result = parse_json(&out.stdout);
        let dir = Path::new(result["run_dir"].as_str().unwrap());
        assert_eq!(result["status"], status);
        assert_eq!(
            parse_json(&std::fs::read(env.work.join("hook-input.json")).unwrap()),
            parse_json(&std::fs::read(dir.join("result.json")).unwrap())
        );
        assert_eq!(
            std::fs::read_to_string(env.work.join("hook-env")).unwrap(),
            format!(
                "{}\n{status}\n{}\n{exit}\n",
                result["run_id"].as_str().unwrap(),
                dir.display()
            )
        );
        let receipt = record(dir);
        assert_eq!(receipt["exit"], 0);
        assert_eq!(receipt["stderr_tail"], "hook-stderr");
        assert_eq!(receipt["command_sha256"].as_str().unwrap().len(), 64);
        assert!(receipt["started_at"].is_string() && receipt["finished_at"].is_string());
        for verb in ["status", "wait", "result"] {
            let _ = env
                .rhand_bare()
                .args([verb, result["run_id"].as_str().unwrap(), "--json"])
                .output()
                .unwrap();
        }
        assert_eq!(std::fs::read(env.work.join("hook-count")).unwrap(), b"x");
    }
}

#[test]
fn failing_hook_preserves_success_and_records_bounded_stderr() {
    let env = env();
    let out = env
        .rhand_bare()
        .args([
            "run",
            "-H",
            "shell",
            "--json",
            "--on-settle",
            "head -c 20000 /dev/zero | tr '\\0' x >&2; exit 9",
            "printf ok",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let result = parse_json(&out.stdout);
    let receipt = record(Path::new(result["run_dir"].as_str().unwrap()));
    assert_eq!(result["status"], "succeeded");
    assert_eq!(receipt["exit"], 9);
    assert!(receipt["stderr_tail"].as_str().unwrap().len() <= 8192);
}

#[test]
fn completion_metadata_is_not_inherited_by_native_children() {
    let env = env();
    let out = env.rhand_bare().env("RHAND_RUN_DIR", "old-dir")
        .env("RHAND_RUN_STATUS", "old-status").env("RHAND_RUN_EXIT", "99")
        .args(["run", "-H", "shell", "--json", "printf '%s' \"${RHAND_RUN_DIR-unset}:${RHAND_RUN_STATUS-unset}:${RHAND_RUN_EXIT-unset}\""])
        .output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(parse_json(&out.stdout)["final_text"], "unset:unset:unset");
}

#[test]
fn hook_command_and_stderr_use_request_redaction() {
    let env = env();
    let secret = "r25-private-value";
    let hook = format!("printf '{secret}' >&2");
    let out = env
        .rhand_bare()
        .args([
            "run",
            "-H",
            "shell",
            "--json",
            "--env",
            "R25_AUTH_TOKEN=r25-private-value",
            "--on-settle",
            &hook,
            "printf ok",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let result = parse_json(&out.stdout);
    let dir = Path::new(result["run_dir"].as_str().unwrap());
    for name in ["request.json", "on-settle.json"] {
        assert!(
            !std::fs::read_to_string(dir.join(name))
                .unwrap()
                .contains(secret),
            "{name} exposed the command credential"
        );
    }
}

#[test]
fn detached_hook_outlives_caller_and_wait_does_not_wait_for_hook() {
    let mut env = env();
    env.with_config(&format!(
        "{SHELL_CONFIG}\n[defaults]\non_settle = '''cat > hook-input.json; while [ ! -e release-hook ] && [ -d \"$PWD\" ]; do sleep 0.02; done; printf x >> hook-count'''\n"
    ));
    let out = env
        .rhand_bare()
        .args([
            "run",
            "-H",
            "shell",
            "--detach",
            "--json",
            "while [ ! -e settle-run ] && [ -d \"$PWD\" ]; do sleep 0.02; done; printf done",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let launch = parse_json(&out.stdout);
    let id = launch["run_id"].as_str().unwrap();
    let dir = Path::new(launch["run_dir"].as_str().unwrap());
    let request = parse_json(&std::fs::read(dir.join("request.json")).unwrap());
    assert_eq!(request["provenance"]["on_settle"], "defaults");
    assert!(
        !dir.join("result.json").exists(),
        "native settled before its caller exited"
    );
    std::fs::write(env.work.join("settle-run"), b"").unwrap();
    eventually(|| dir.join("on-settle.json").exists() && env.work.join("hook-input.json").exists());
    let status = env
        .rhand_bare()
        .args(["status", id, "--json"])
        .output()
        .unwrap();
    let status = parse_json(&status.stdout);
    assert_eq!(status["status"], "succeeded");
    assert_eq!(status["on_settle"], "running");
    let waited = env
        .rhand_bare()
        .args(["wait", id, "--json"])
        .output()
        .unwrap();
    assert!(waited.status.success(), "{waited:?}");
    std::fs::write(env.work.join("release-hook"), b"").unwrap();
    eventually(|| record(dir)["finished_at"].is_string());
    // Active readers do not replay a completed command.
    for verb in ["status", "wait", "result"] {
        env.rhand_bare().args([verb, id]).assert().success();
    }
    assert_eq!(std::fs::read(env.work.join("hook-count")).unwrap(), b"x");
}

#[test]
fn abandoned_run_recovery_does_not_dispatch_the_settle_default() {
    let mut env = env();
    let hook = "printf x >> hook-count";
    env.with_config(&format!("{SHELL_CONFIG}\n[defaults]\non_settle='{hook}'\n"));
    let handle = rhand_runtime::RunStore::at(env.home.join("runs"))
        .create(&rhand_core::RunRequest {
            harness: "shell".into(),
            cwd: Some(env.work.clone()),
            on_settle: Some(hook.into()),
            provenance: [("on_settle".into(), "defaults".into())].into(),
            ..Default::default()
        })
        .unwrap();
    let mut state = handle.state().unwrap();
    state.state = rhand_runtime::store::Lifecycle::Unknown;
    handle.write_state(&state).unwrap();
    for _ in 0..2 {
        env.rhand_bare()
            .args(["status", &handle.run_id])
            .assert()
            .success();
    }
    let recovered = handle.result().unwrap().expect("reader recovered the run");
    assert_eq!(
        recovered.failure.unwrap().class,
        rhand_core::FailureClass::HarnessCrash
    );
    assert!(!handle.dir.join("on-settle.claim").exists());
    assert!(!env.work.join("hook-count").exists());
}

#[test]
fn settle_default_is_cli_only_and_explicit_flag_wins() {
    let mut env = env();
    for (config, flags, marker, source) in [
        (SHELL_CONFIG.to_string(), vec![], None, Value::Null),
        (
            format!("{SHELL_CONFIG}\n[defaults]\non_settle='printf default >> hook-count'\n"),
            vec!["--on-settle", "printf explicit >> hook-count"],
            Some("explicit"),
            json!("cli"),
        ),
    ] {
        env.with_config(&config);
        let out = env
            .rhand_bare()
            .args(["run", "-H", "shell", "--json"])
            .args(flags)
            .arg("printf done")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let run = parse_json(&out.stdout);
        let dir = Path::new(run["run_dir"].as_str().unwrap());
        let request = parse_json(&std::fs::read(dir.join("request.json")).unwrap());
        assert_eq!(request["provenance"]["on_settle"], source);
        assert_eq!(
            std::fs::read_to_string(env.work.join("hook-count"))
                .ok()
                .as_deref(),
            marker
        );
        assert_eq!(dir.join("on-settle.json").exists(), marker.is_some());
    }

    let input = format!(
        "{}\n{}\n",
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"settle-test","version":"1"}}}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"rhand_run","arguments":{"harness":"shell","prompt":"printf done"}}}),
    );
    let out = env
        .rhand_bare()
        .args(["mcp", "--max-perms", "yolo"])
        .write_stdin(input)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let reply = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|line| parse_json(line.as_bytes()))
        .find(|value| value["id"] == 2)
        .unwrap();
    assert_eq!(
        reply["result"]["structuredContent"]["status"], "succeeded",
        "{reply}"
    );
    assert_eq!(
        std::fs::read_to_string(env.work.join("hook-count")).unwrap(),
        "explicit"
    );
}

#[test]
fn trusted_project_cannot_set_the_operator_hook() {
    let env = env();
    env.write("work/.rhand.toml", "[defaults]\non_settle='exit 0'\n");
    for trust in ["1", "full"] {
        env.rhand_bare()
            .env("RHAND_TRUST_PROJECT", trust)
            .args(["describe", "-H", "shell", "printf done"])
            .assert()
            .code(2)
            .stderr(predicates::str::contains("[defaults].on_settle"));
    }
}

#[test]
fn hook_runs_for_timeout_cancellation_and_preflight_failure() {
    for mode in ["timeout", "cancel", "unlaunched"] {
        let env = env();
        let hook = "cat > hook-input.json; printf '%s' \"$RHAND_RUN_EXIT\" > hook-exit";
        let mut cmd = env.rhand_bare();
        cmd.args([
            "run",
            "-H",
            "shell",
            "--detach",
            "--json",
            "--on-settle",
            hook,
        ]);
        if mode == "timeout" {
            cmd.args(["--timeout", "1"]);
        }
        if mode == "unlaunched" {
            cmd.env("RHAND_SHELL_BIN", "/missing-r25-shell");
        }
        let out = cmd.arg("exec sleep 300").output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let launch = parse_json(&out.stdout);
        let id = launch["run_id"].as_str().unwrap();
        if mode == "cancel" {
            let out = env.rhand_bare().args(["cancel", id]).output().unwrap();
            assert!(out.status.success(), "{out:?}");
        }
        let waited = env
            .rhand_bare()
            .args(["wait", id, "--json"])
            .output()
            .unwrap();
        let result = parse_json(&waited.stdout);
        let expected = match mode {
            "timeout" => ("timed_out", "124"),
            "cancel" => ("cancelled", "130"),
            _ => ("failed", "1"),
        };
        assert_eq!(result["status"], expected.0, "{result}");
        let dir = Path::new(launch["run_dir"].as_str().unwrap());
        eventually(|| {
            dir.join("on-settle.json").exists() && record(dir)["finished_at"].is_string()
        });
        assert_eq!(
            std::fs::read_to_string(env.work.join("hook-exit")).unwrap(),
            expected.1
        );
    }
}

#[test]
fn failing_hook_stderr_notice_names_last_line_and_empty_keeps_inspect_wording() {
    let env = env();
    let out = env
        .rhand_bare()
        .args([
            "run",
            "-H",
            "shell",
            "--json",
            "--on-settle",
            "printf 'preamble\\ncause: needs seat tag\\n\\n' >&2; exit 1",
            "printf ok",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let result = parse_json(&out.stdout);
    let dir = Path::new(result["run_dir"].as_str().unwrap());
    let receipt = record(dir);
    assert_eq!(result["status"], "succeeded");
    assert_eq!(receipt["exit"], 1);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let receipt_path = dir.join("on-settle.json");
    let expected = format!(
        "rhand: on-settle for {} failed (exit 1): cause: needs seat tag; full output: {}",
        result["run_id"].as_str().unwrap(),
        receipt_path.display()
    );
    assert!(
        stderr.contains(&expected),
        "expected `{expected}` in stderr:\n{stderr}"
    );

    let out = env
        .rhand_bare()
        .args([
            "run",
            "-H",
            "shell",
            "--json",
            "--on-settle",
            "exit 3",
            "printf ok",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let result = parse_json(&out.stdout);
    let dir = Path::new(result["run_dir"].as_str().unwrap());
    assert_eq!(record(dir)["exit"], 3);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let receipt_path = dir.join("on-settle.json");
    let expected = format!(
        "rhand: on-settle for {} failed (exit 3); inspect {}",
        result["run_id"].as_str().unwrap(),
        receipt_path.display()
    );
    assert!(
        stderr.contains(&expected),
        "expected `{expected}` in stderr:\n{stderr}"
    );
}
