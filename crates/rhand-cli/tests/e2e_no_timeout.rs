//! Explicit unbounded runs through the real CLI, shell process and MCP server.
mod common;

use common::TestEnv;
use serde_json::{json, Value};
use std::path::Path;
use std::process::Output;

fn env() -> TestEnv {
    let mut env = TestEnv::new();
    env.with_config("[harnesses.shell]\nbin='/bin/sh'\nargs=['-c', '{prompt}']\nprompt='arg'\noutput='text'\nsuccess='exit_code'\n[presets.short]\nharness='shell'\ntimeout_secs=1\n[presets.unbounded]\nharness='shell'\ntimeout_secs=0\n");
    env
}

fn output(env: &TestEnv, args: &[&str]) -> Output {
    env.rhand_bare().args(args).output().unwrap()
}

fn success(env: &TestEnv, args: &[&str]) -> Value {
    let out = output(env, args);
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

fn stored(result: &Value) -> Value {
    let dir = Path::new(result["run_dir"].as_str().expect("run_dir"));
    serde_json::from_slice(&std::fs::read(dir.join("request.json")).unwrap()).unwrap()
}

fn rpc(env: &TestEnv, method: &str, params: Value) -> Value {
    let wire = format!(
        "{}\n{}\n",
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
        "protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"no-timeout-e2e","version":"1"}}}),
        json!({"jsonrpc":"2.0","id":2,"method":method,"params":params})
    );
    let out = env
        .rhand_bare()
        .args(["mcp", "--max-perms", "yolo"])
        .write_stdin(wire)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|reply| reply["id"] == 2)
        .expect("RPC response")["result"]
        .clone()
}

fn call(env: &TestEnv, tool: &str, arguments: Value) -> Value {
    rpc(
        env,
        "tools/call",
        json!({"name":tool,"arguments":arguments}),
    )
}

#[test]
fn cli_no_timeout_overrides_defaults_and_presets_without_changing_zero_rules() {
    let env = env();
    let default = success(&env, &["describe", "-H", "shell", "printf ok"]);
    assert_eq!(default["request"]["timeout_secs"], 3600);
    let unlimited = success(
        &env,
        &["describe", "-H", "shell", "--no-timeout", "printf ok"],
    );
    assert!(unlimited["request"]["timeout_secs"].is_null());
    assert_eq!(unlimited["provenance"]["timeout_secs"], "cli");
    let preset = success(
        &env,
        &["describe", "-c", "short", "--no-timeout", "printf ok"],
    );
    assert!(preset["request"]["timeout_secs"].is_null());
    assert_eq!(preset["provenance"]["timeout_secs"], "cli");
    let result = success(
        &env,
        &[
            "run",
            "-c",
            "short",
            "--no-timeout",
            "--json",
            "sleep 1.1; printf unlimited",
        ],
    );
    assert_eq!(result["status"], "succeeded");
    assert_eq!(result["final_text"], "unlimited");
    assert!(stored(&result)["timeout_secs"].is_null());
    assert!(
        stored(&result).get("no_timeout").is_none(),
        "caller-only option must not extend RunRequest"
    );
    let default = success(&env, &["run", "-H", "shell", "--json", "printf ok"]);
    assert_eq!(stored(&default)["timeout_secs"], 3600);
    let bounded = success(
        &env,
        &[
            "run",
            "-c",
            "short",
            "--timeout",
            "7",
            "--json",
            "printf ok",
        ],
    );
    assert_eq!(stored(&bounded)["timeout_secs"], 7);
    let preset_zero = success(&env, &["describe", "-c", "unbounded", "printf ok"]);
    assert!(preset_zero["request"]["timeout_secs"].is_null());
    assert_eq!(
        preset_zero["provenance"]["timeout_secs"],
        "preset:unbounded"
    );
    for command in ["run", "describe"] {
        let conflict = output(
            &env,
            &[
                command,
                "-H",
                "shell",
                "--no-timeout",
                "--timeout",
                "1",
                "printf ok",
            ],
        );
        assert_eq!(conflict.status.code(), Some(2));
        let message = String::from_utf8_lossy(&conflict.stderr);
        assert!(
            message.contains("--no-timeout") && message.contains("--timeout"),
            "{message}"
        );
        let zero = output(
            &env,
            &[command, "-H", "shell", "--timeout", "0", "printf ok"],
        );
        assert_eq!(zero.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&zero.stderr).contains("timeout must be >= 1 second"));
    }
    assert_eq!(
        output(&env, &["wait", "--no-timeout", "missing"])
            .status
            .code(),
        Some(2)
    );
}

#[test]
fn mcp_no_timeout_is_typed_explicit_and_mutually_exclusive() {
    let env = env();
    let tools = rpc(&env, "tools/list", json!({}));
    for name in ["rhand_run", "rhand_start"] {
        let tool = tools["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == name)
            .unwrap();
        assert_eq!(
            tool["inputSchema"]["properties"]["no_timeout"]["type"],
            "boolean"
        );
    }
    let unlimited = call(
        &env,
        "rhand_run",
        json!({"preset":"short","no_timeout":true,"prompt":"sleep 1.1; printf unlimited"}),
    );
    assert_eq!(unlimited["isError"], false, "{unlimited}");
    let result = &unlimited["structuredContent"];
    assert_eq!(result["status"], "succeeded", "{result}");
    assert!(stored(result)["timeout_secs"].is_null());
    let bounded = call(
        &env,
        "rhand_run",
        json!({"harness":"shell","no_timeout":false,"timeout_secs":7,"prompt":"printf ok"}),
    );
    assert_eq!(bounded["isError"], false, "{bounded}");
    assert_eq!(stored(&bounded["structuredContent"])["timeout_secs"], 7);
    let default = call(
        &env,
        "rhand_run",
        json!({"harness":"shell","prompt":"printf ok"}),
    );
    assert_eq!(default["isError"], false, "{default}");
    assert_eq!(stored(&default["structuredContent"])["timeout_secs"], 3600);
    let started = call(
        &env,
        "rhand_start",
        json!({"preset":"short","no_timeout":true,"prompt":"printf ok"}),
    );
    assert_eq!(started["isError"], false, "{started}");
    assert!(stored(&started["structuredContent"])["timeout_secs"].is_null());
    success(
        &env,
        &[
            "wait",
            started["structuredContent"]["run_id"].as_str().unwrap(),
            "--timeout",
            "10",
        ],
    );
    for tool in ["rhand_run", "rhand_start"] {
        for (invalid, expected) in [
            (
                json!({"harness":"shell","no_timeout":true,"timeout_secs":1,"prompt":"printf ok"}),
                "conflicts with timeout_secs",
            ),
            (
                json!({"harness":"shell","no_timeout":"yes","prompt":"printf ok"}),
                "must be a boolean",
            ),
            (
                json!({"harness":"shell","timeout_secs":0,"prompt":"printf ok"}),
                "must be >= 1",
            ),
        ] {
            let error = call(&env, tool, invalid);
            assert_eq!(error["isError"], true, "{error}");
            let message = error["structuredContent"]["error"].as_str().unwrap();
            assert!(message.contains(expected), "{message}");
        }
    }
}
