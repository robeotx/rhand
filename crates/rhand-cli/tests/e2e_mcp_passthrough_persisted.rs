//! E2E: under an operator-authorized `yolo` MCP ceiling, a run whose native
//! passthrough was applied (preset `extra_args`, config-redirecting route env) must carry that
//! qualification on every DURABLE surface, not only in the launch response: the stored
//! `request.json`, the stored `result.json` (RunResult) and a later `rhand_result` from a fresh
//! `rhand mcp` process. Contract: docs/ARCHITECTURE.md §5 (`rhand mcp`), tag
//! `tags.rhand_native_passthrough`.
//!
//! Real `rhand` binary throughout. `free_muse_passthrough_qualification_is_persisted` uses the real
//! `muse` CLI on its offline echo provider (no model call) and is the real-harness proof; the
//! hermetic test uses rhand-mock so the guarantee is also checked in every default `cargo test`
//! (the harness output is irrelevant to what rhand persists, and CI has no `muse`).

mod common;

use assert_cmd::Command;
use common::TestEnv;
use serde_json::{json, Value};
use std::path::PathBuf;

const TAG: &str = "rhand_native_passthrough";

fn init() -> Value {
    json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}})
}

fn call(tool: &str, args: Value) -> Value {
    json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":tool,"arguments":args}})
}

/// One `tools/call` through a fresh `rhand mcp --max-perms yolo` process; returns its tool result.
fn mcp_yolo(mut cmd: Command, tool: &str, args: Value) -> Value {
    let input = format!("{}\n{}\n", init(), call(tool, args));
    let out = cmd
        .args(["mcp", "--max-perms", "yolo"])
        .write_stdin(input)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find(|r| r["id"] == 2)
        .unwrap_or_else(|| {
            panic!(
                "no response to {tool}; stderr: {}",
                String::from_utf8_lossy(&out.stderr)
            )
        })["result"]
        .clone()
}

fn the_run_dir(env: &TestEnv) -> PathBuf {
    let dirs: Vec<PathBuf> = std::fs::read_dir(env.home.join("runs"))
        .expect("runs dir")
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(dirs.len(), 1, "expected exactly one run: {dirs:?}");
    dirs.into_iter().next().unwrap()
}

fn read_json(p: PathBuf) -> Value {
    serde_json::from_str(&std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{p:?}: {e}")))
        .unwrap()
}

/// Every durable surface carries perms 'read-only' AND the passthrough qualification naming each
/// applied channel.
fn assert_qualified_everywhere(env: &TestEnv, bare: Command, launched: &Value, kinds: &[&str]) {
    assert_eq!(launched["isError"], false, "{launched}");
    let run_id = launched["structuredContent"]["run_id"]
        .as_str()
        .unwrap_or_else(|| panic!("no run_id: {launched}"))
        .to_string();
    let dir = the_run_dir(env);
    let request = read_json(dir.join("request.json"));
    let stored = read_json(dir.join("result.json"));
    let later = mcp_yolo(bare, "rhand_result", json!({"run_id": run_id}));
    assert_eq!(later["isError"], false, "{later}");
    let later = &later["structuredContent"];

    for (surface, v) in [
        ("request.json", &request),
        ("result.json", &stored),
        ("rhand_result", later),
    ] {
        assert_eq!(v["perms"], "read-only", "{surface}: {v}");
        let tag = v["tags"][TAG]
            .as_str()
            .unwrap_or_else(|| panic!("{surface} presents bounded perms without {TAG}: {v}"));
        assert!(
            tag.contains("may override perms 'read-only'"),
            "{surface}: {tag}"
        );
        for k in kinds {
            assert!(tag.contains(k), "{surface}: tag does not name {k}: {tag}");
        }
    }
    // Launch response (already warned before the fix; checked last so a regression in the
    // durable surfaces above is what fails first): the warning now points at the tag.
    let warned = launched["structuredContent"]["warnings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(|w| w.contains("may override perms 'read-only'") && w.contains(TAG));
    assert!(warned, "launch warning missing: {launched}");
}

#[test]
fn passthrough_qualification_is_persisted_in_request_result_and_rhand_result() {
    // Mock harness justified: the assertion is about what rhand itself stores, independent of the
    // child; this keeps the guarantee in the default suite. The real-harness proof is the free_ test.
    let sid = "55555555-6666-4777-8888-999999999999";
    let lines: Vec<String> = vec![
        json!({"type":"system","subtype":"init","session_id":sid,"model":"claude-haiku-4-5-20251001","apiKeySource":"none"}).to_string(),
        json!({"type":"result","subtype":"success","is_error":false,"result":"ok","session_id":sid,
               "num_turns":1,"duration_ms":5,"usage":{"input_tokens":1,"output_tokens":1}}).to_string(),
    ];
    let mut env = TestEnv::new();
    env.with_config(
        "[routes.redir]\nharness = \"claude\"\nenv = { CLAUDE_CONFIG_DIR = \"/tmp/rhand-test-elsewhere\" }\n\
         [presets.unsafe]\nharness = \"claude\"\nroute = \"redir\"\nextra_args = [\"--max-budget-usd\", \"2\"]\n",
    );
    let sc = env.scenario("ok", json!({"stdout_lines": lines, "exit_code": 0}));
    let launched = mcp_yolo(
        env.rhand("claude", &sc),
        "rhand_run",
        json!({"prompt":"x","preset":"unsafe","perms":"read-only","wait_secs":30}),
    );
    assert_eq!(
        launched["structuredContent"]["status"], "succeeded",
        "{launched}"
    );
    assert_qualified_everywhere(
        &env,
        env.rhand("claude", &sc),
        &launched,
        &["extra_args", "route_env"],
    );
}

#[test]
fn below_yolo_a_route_refusal_names_the_route_not_a_preset() {
    // the fix must point at the channel's real source. Refused before spawn, so the
    // harness is never run (rhand-mock is only the configured binary; nothing executes it).
    let mut env = TestEnv::new();
    env.with_config(
        "[routes.redir]\nharness = \"claude\"\nenv = { CLAUDE_CONFIG_DIR = \"/tmp/rhand-test-elsewhere\" }\n",
    );
    let sc = env.scenario("unused", json!({"stdout_lines": [], "exit_code": 0}));
    let mut cmd = env.rhand("claude", &sc);
    let input = format!(
        "{}\n{}\n",
        init(),
        call(
            "rhand_start",
            json!({"prompt":"x","harness":"claude","route":"redir","perms":"read-only"})
        )
    );
    let out = cmd
        .args(["mcp", "--max-perms", "read-only"])
        .write_stdin(input)
        .output()
        .unwrap();
    let r: Value = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find(|r| r["id"] == 2)
        .expect("response");
    assert_eq!(r["result"]["isError"], true, "{r}");
    let msg = r["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        msg.contains("Remove CLAUDE_CONFIG_DIR from route 'redir' env_set"),
        "{msg}"
    );
    assert!(!msg.contains("preset"), "no preset is involved: {msg}");
    assert!(msg.contains("rhand mcp --max-perms yolo"), "{msg}");
    assert!(!env.home.join("runs").exists() || the_runs_are_empty(&env));
}

fn the_runs_are_empty(env: &TestEnv) -> bool {
    std::fs::read_dir(env.home.join("runs"))
        .map(|mut d| d.next().is_none())
        .unwrap_or(true)
}

/// Real `muse` (offline echo provider: no account, no model call) behind a yolo ceiling, with the
/// passthrough coming from a preset's `extra_args`.
#[test]
#[ignore = "live: RHAND_LIVE=1 + the real muse CLI (free: offline echo provider)"]
fn free_muse_passthrough_qualification_is_persisted() {
    assert!(
        std::env::var("RHAND_LIVE").as_deref() == Ok("1"),
        "free_muse_passthrough_qualification_is_persisted is a live test: run with RHAND_LIVE=1 \
         cargo test -p rhand-cli --test e2e_mcp_passthrough_persisted -- --ignored. It needs the real muse CLI."
    );
    assert!(
        std::process::Command::new("muse")
            .arg("--help")
            .output()
            .is_ok(),
        "muse is not on PATH; install it or skip this row"
    );
    let mut env = TestEnv::new();
    env.with_config(
        "[presets.echo]\nharness = \"muse\"\ndisable_sandbox = true\nextra_args = [\"--provider\", \"echo\"]\n",
    );
    let launched = mcp_yolo(
        env.rhand_bare(),
        "rhand_run",
        json!({"prompt":"say hi","preset":"echo","perms":"read-only","allow_mcp":true,"wait_secs":90}),
    );
    let r = &launched["structuredContent"];
    assert_eq!(r["status"], "succeeded", "{launched}");
    assert_eq!(r["final_text"], "echo: say hi", "{launched}");
    assert_eq!(r["harness"]["id"], "muse", "{launched}");
    assert_qualified_everywhere(
        &env,
        env.rhand_bare(),
        &launched,
        &["extra_args", "allow_mcp", "disable_sandbox"],
    );
}
