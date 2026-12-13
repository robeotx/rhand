//! E2E: `run --strict-model` enforces the requested served model.
//! through the real `rhand` binary and `rhand-mock`.

mod common;

use common::*;
use rhand_core::{FailureClass, Status};
use serde_json::json;

const CLAUDE_REAL_SUCCESS: &str = "claude/success.ndjson"; // served claude-haiku-5-5

fn claude_ok(env: &TestEnv, name: &str) -> std::path::PathBuf {
    env.scenario(
        name,
        json!({"stdout_file": fixture(CLAUDE_REAL_SUCCESS), "exit_code": 0}),
    )
}

#[test]
fn strict_model_matching_alias_glob_succeeds() {
    let env = TestEnv::new();
    let sc = claude_ok(&env, "strict-ok");
    let out = env
        .rhand("claude", &sc)
        .args([
            "run",
            "-m",
            "haiku",
            "--strict-model",
            "--json",
            "say AGX_OK",
        ])
        .output()
        .unwrap();
    let res = parse_result(&out.stdout);
    assert_eq!(
        res.status,
        Status::Succeeded,
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(res.model.served.as_deref(), Some("claude-haiku-5-5"));
}

#[test]
fn strict_model_different_served_model_fails_model_mismatch_keeping_outputs() {
    let env = TestEnv::new();
    let sc = claude_ok(&env, "strict-mismatch");
    // The fixture serves claude-haiku-5-5; sonnet's served_match is claude-sonnet-*.
    let out = env
        .rhand("claude", &sc)
        .args([
            "run",
            "-m",
            "sonnet",
            "--strict-model",
            "--json",
            "say AGX_OK",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let res = parse_result(&out.stdout);
    assert_eq!(res.status, Status::Failed);
    let f = res.failure.expect("failure");
    assert_eq!(f.class, FailureClass::ModelMismatch);
    for needle in ["sonnet", "claude-haiku-5-5", "claude-sonnet-*"] {
        assert!(
            f.message.contains(needle),
            "{needle} missing: {}",
            f.message
        );
    }
    assert_eq!(res.final_text.as_deref(), Some("AGX_OK"), "outputs kept");
}

#[test]
fn strict_model_without_flag_is_unchanged() {
    let env = TestEnv::new();
    let sc = claude_ok(&env, "lenient");
    let out = env
        .rhand("claude", &sc)
        .args(["run", "-m", "sonnet", "--json", "say AGX_OK"])
        .output()
        .unwrap();
    assert_eq!(parse_result(&out.stdout).status, Status::Succeeded);
}

#[test]
fn strict_model_on_codex_is_refused_before_spawn() {
    let env = TestEnv::new();
    let rec = env.record_path("codex-strict");
    let sc = env.scenario(
        "codex-strict",
        json!({"stdout_file": fixture("codex/success.ndjson"), "record_to": rec}),
    );
    let out = env
        .rhand("codex", &sc)
        .args([
            "run",
            "-H",
            "codex",
            "-m",
            "gpt-5",
            "--strict-model",
            "--json",
            "say pong",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let res = parse_result(&out.stdout);
    assert_eq!(res.status, Status::Failed);
    let f = res.failure.expect("failure");
    assert_eq!(f.class, FailureClass::InvalidRequest);
    assert!(
        f.message.starts_with(
            "codex does not report the served model; --strict-model cannot be honored"
        ),
        "{}",
        f.message
    );
    assert!(!rec.exists(), "mock must never be spawned");
}
