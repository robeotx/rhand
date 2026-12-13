//! Capture replays drive the real binary and processes; paid rows drive real harnesses.
//! Replay provenance and projections are in fixtures/served-model/README.md.
mod common;

use common::TestEnv;
use serde_json::Value;
use std::os::unix::fs::PermissionsExt;

fn script(env: &TestEnv, name: &str, text: &str) -> std::path::PathBuf {
    let path = env.write(name, text);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    path
}

fn result(out: std::process::Output) -> Value {
    assert!(
        out.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

fn assert_client_only(r: &Value, selected: &str) {
    assert_eq!(r["status"], "succeeded");
    assert_eq!(r["model"]["selected"], selected);
    assert!(r["model"].get("served").is_none());
    assert!(!r["model"]["served_unverified"].as_str().unwrap().is_empty());
}

#[test]
fn replay_codex_fleet_rollout_selects_native_model_without_claiming_serving() {
    for unreadable in [false, true] {
        let env = TestEnv::new();
        let home = env.path("codex-home");
        let day = home.join("sessions/2026/11/12");
        std::fs::create_dir_all(&day).unwrap();
        let stdout =
            std::fs::read_to_string(common::fixture("served-model/codex-stdout.jsonl")).unwrap();
        let first: Value = serde_json::from_str(stdout.lines().next().unwrap()).unwrap();
        let sid = first["thread_id"].as_str().unwrap();
        let rollout = day.join(format!("rollout-2026-11-12T21-44-44-{sid}.jsonl"));
        // Constructed metadata points the reader at this isolated copy of the real capture.
        let meta = serde_json::json!({"type":"session_meta","payload":{"id":sid,"cwd":env.work}});
        let content = if unreadable {
            "{".into()
        } else {
            std::fs::read_to_string(common::fixture("served-model/codex-rollout.jsonl")).unwrap()
        };
        std::fs::write(&rollout, format!("{meta}\n{content}")).unwrap();
        let native = script(
            &env,
            "codex",
            "#!/bin/sh\ncat >/dev/null\ncat \"$R21_STDOUT\"\n",
        );
        let r = result(
            env.rhand_bare()
                .env("RHAND_CODEX_BIN", native)
                .env("CODEX_HOME", &home)
                .env(
                    "R21_STDOUT",
                    common::fixture("served-model/codex-stdout.jsonl"),
                )
                .args([
                    "run",
                    "-H",
                    "codex",
                    "-m",
                    "requested-model",
                    "--perms",
                    "yolo",
                    "--json",
                    "hi",
                ])
                .output()
                .unwrap(),
        );
        if unreadable {
            assert!(r["model"].get("selected").is_none());
            assert!(r["model"].get("served").is_none());
            assert!(r["model"]["served_unverified"]
                .as_str()
                .unwrap()
                .contains("rollout is unreadable"));
        } else {
            assert_client_only(&r, "gpt-6-luna");
        }
        assert_eq!(r["model"]["requested"], "requested-model");
        assert_eq!(r["native_session_path"], rollout.to_str().unwrap());
        let saved: Value = serde_json::from_slice(
            &std::fs::read(
                std::path::Path::new(r["run_dir"].as_str().unwrap()).join("result.json"),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(saved["model"], r["model"]);
    }
}

#[test]
fn replay_agy_fleet_ack_records_client_selection_without_claiming_serving() {
    let env = TestEnv::new();
    // The peer only correlates request IDs with captured responses; no invented model reply.
    let native = script(
        &env,
        "agy",
        r#"#!/usr/bin/env python3
import json, os, sys
rows = [json.loads(l) for l in open(os.environ['R21_STDOUT'])]
responses = [v for v in rows if 'id' in v]
config = next(v for v in rows if 'method' in v)
for line in sys.stdin:
    request = json.loads(line)
    if 'id' not in request:
        continue
    reply = responses.pop(0)
    reply['id'] = request['id']
    print(json.dumps(reply), flush=True)
    if request['method'] == 'session/set_model':
        print(json.dumps(config), flush=True)
    if request['method'] == 'session/prompt':
        break
"#,
    );
    let r = result(
        env.rhand_bare()
            .env("RHAND_AGY_BIN", native)
            .env(
                "R21_STDOUT",
                common::fixture("served-model/agy-stdout.jsonl"),
            )
            .args([
                "run",
                "-H",
                "agy",
                "-m",
                "gemini-4-argon-high",
                "--perms",
                "yolo",
                "--json",
                "hi",
            ])
            .output()
            .unwrap(),
    );
    assert_client_only(&r, "gemini-4-argon-high");
}

#[test]
fn replay_claude_fleet_keeps_provider_identity_without_an_unverified_reason() {
    let env = TestEnv::new();
    let native = script(
        &env,
        "claude",
        "#!/bin/sh\ncat >/dev/null\ncat \"$R21_STDOUT\"\n",
    );
    let r = result(
        env.rhand_bare()
            .env("RHAND_CLAUDE_BIN", native)
            .env(
                "R21_STDOUT",
                common::fixture("served-model/claude-stdout.jsonl"),
            )
            .args(["run", "-H", "claude", "-m", "haiku", "--json", "hi"])
            .output()
            .unwrap(),
    );
    assert_eq!(r["model"]["served"], "claude-haiku-5-5");
    assert!(r["model"].get("served_unverified").is_none());
    assert!(r["model"].get("selected").is_none());
}

#[test]
fn real_process_without_model_evidence_explains_the_absence_on_failure() {
    let env = TestEnv::new();
    let out = env
        .rhand_bare()
        .env("RHAND_CODEX_BIN", "/bin/true")
        .args([
            "run",
            "-H",
            "codex",
            "-m",
            "requested-only",
            "--perms",
            "yolo",
            "--json",
            "hi",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let r: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(r["model"].get("served").is_none());
    assert!(r["model"].get("selected").is_none());
    assert!(r["model"]["served_unverified"]
        .as_str()
        .unwrap()
        .contains("no native"));
}

#[test]
#[ignore = "RHAND_LIVE=1; real Codex Luna Low turn"]
fn paid_r21_codex_selected_is_rollout_configuration() {
    common::require_live("R21 Codex model evidence");
    let mut env = TestEnv::new();
    env.use_codex_live_cwd();
    let r = result(
        env.rhand_live()
            .args([
                "run",
                "-m",
                "luna",
                "-e",
                "low",
                "--json",
                "Reply OK without tools.",
            ])
            .output()
            .unwrap(),
    );
    common::live_report(
        "paid_r21_codex_selected_is_rollout_configuration",
        serde_json::json!({"status":r["status"],"model":r["model"],"run_id":r["run_id"]}),
    );
    let path = r["native_session_path"].as_str().unwrap();
    let selected = std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .rfind(|v| v["type"] == "turn_context")
        .unwrap()["payload"]["model"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_client_only(&r, &selected);
}

#[test]
#[ignore = "RHAND_LIVE=1; real agy Hydrogen Low turn"]
fn paid_r21_agy_selected_is_acked_configuration() {
    common::require_live("R21 agy model evidence");
    let env = TestEnv::new();
    let r = result(
        env.rhand_live()
            .args([
                "run",
                "-m",
                "hydrogen",
                "-e",
                "low",
                "--perms",
                "yolo",
                "--json",
                "Reply OK without tools.",
            ])
            .output()
            .unwrap(),
    );
    common::live_report(
        "paid_r21_agy_selected_is_acked_configuration",
        serde_json::json!({"status":r["status"],"model":r["model"],"run_id":r["run_id"]}),
    );
    assert_client_only(&r, "gemini-4-hydrogen-low");
    let dir = std::path::Path::new(r["run_dir"].as_str().unwrap());
    let input = std::fs::read_to_string(dir.join("stdin.native")).unwrap();
    let select = input
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .find(|v| v["method"] == "session/set_model")
        .unwrap();
    assert_eq!(select["params"]["modelId"], r["model"]["selected"]);
    let output = std::fs::read_to_string(dir.join("stdout.native")).unwrap();
    assert!(output
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .any(|v| v["id"] == select["id"] && v["result"].is_object() && v.get("error").is_none()));
}

#[test]
#[ignore = "RHAND_LIVE=1; real Claude Haiku Low turn"]
fn paid_r21_claude_keeps_provider_served_identity() {
    common::require_live("R21 Claude model evidence");
    let env = TestEnv::new();
    let r = result(
        env.rhand_live()
            .args([
                "run",
                "-m",
                "haiku",
                "-e",
                "low",
                "--json",
                "Reply OK without tools.",
            ])
            .output()
            .unwrap(),
    );
    common::live_report(
        "paid_r21_claude_keeps_provider_served_identity",
        serde_json::json!({"status":r["status"],"model":r["model"],"run_id":r["run_id"]}),
    );
    assert!(r["model"]["served"].is_string());
    assert!(r["model"].get("served_unverified").is_none());
    let output = std::fs::read_to_string(
        std::path::Path::new(r["run_dir"].as_str().unwrap()).join("stdout.native"),
    )
    .unwrap();
    assert!(output
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .any(|v| v["message"]["model"] == r["model"]["served"]));
}
