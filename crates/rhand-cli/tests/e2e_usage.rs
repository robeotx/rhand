//! Real CLI processes over private run-store files; no harness substitutes.
use rhand_core::{RunRequest, Status};
use rhand_runtime::{Lifecycle, RunStore};
use serde_json::Value;
use std::process::{Command, Output};

fn command(home: &std::path::Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rhand"));
    for (key, _) in std::env::vars_os() {
        if key.to_str().is_some_and(|key| key.starts_with("RHAND_")) {
            command.env_remove(key);
        }
    }
    command
        .env("RHAND_HOME", home)
        .env("RHAND_NO_USER_CONFIG", "1");
    command
}

fn json(output: Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn runs_exact_filter_and_usage_session_totals_agree() {
    let temp = tempfile::tempdir().unwrap();
    let store = RunStore::at(temp.path().join("runs"));
    let mut muse_ids = Vec::new();
    for (harness, tokens) in [("muse", 7), ("codex", 90), ("muse", 5)] {
        let handle = store
            .create(&RunRequest {
                harness: harness.into(),
                cwd: Some(temp.path().join("sample-project")),
                ..Default::default()
            })
            .unwrap();
        let mut state = handle.state().unwrap();
        state.state = Lifecycle::Settled;
        state.status = Some(Status::Succeeded);
        state.native_session_id = Some("same-native-id".into());
        state.usage.input_tokens = Some(tokens);
        state.started_at = "2026-11-11T00:00:00Z".into();
        handle.write_state(&state).unwrap();
        if harness == "muse" {
            muse_ids.push(handle.run_id);
        }
    }
    let output = command(temp.path())
        .args([
            "runs",
            "--harness",
            "muse",
            "--since",
            "2026-11-10",
            "--limit",
            "0",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let rows: Vec<Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(rows.len(), 2);
    assert!(rows
        .iter()
        .all(|s| muse_ids.contains(&s["run_id"].as_str().unwrap().to_string())));
    let report = json(
        command(temp.path())
            .args([
                "usage",
                "--since",
                "2026-11-10",
                "--by",
                "harness",
                "--by",
                "session",
                "--json",
            ])
            .output()
            .unwrap(),
    );
    let schema = json(
        command(temp.path())
            .args(["schema", "usage", "--json"])
            .output()
            .unwrap(),
    );
    jsonschema::validator_for(&schema)
        .unwrap()
        .validate(&report)
        .unwrap();
    assert_eq!(report["groups"].as_array().unwrap().len(), 2);
    let muse = report["groups"]
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["keys"]["harness"] == "muse")
        .unwrap();
    assert_eq!(muse["runs"], 2);
    assert_eq!(muse["usage"]["input_tokens"], 12);
    assert_eq!(muse["costs"]["unknown"], 2);
    assert!(muse["usage"].get("output_tokens").is_none());
    let table = command(temp.path())
        .args(["usage", "--by", "harness"])
        .output()
        .unwrap();
    assert!(table.status.success());
    let text = String::from_utf8(table.stdout).unwrap();
    assert!(
        text.contains("native_usd") && text.contains("estimate_usd") && text.contains("unknown")
    );
}

#[test]
fn invalid_filters_are_usage_errors_and_do_not_create_runs() {
    let temp = tempfile::tempdir().unwrap();
    for args in [
        vec!["runs", "--since", "nonsense"],
        vec!["runs", "--status", "finished"],
        vec!["usage", "--by", "tag:"],
    ] {
        let output = command(temp.path()).args(&args).output().unwrap();
        assert_eq!(
            output.status.code(),
            Some(2),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    assert!(!temp.path().join("runs").exists());
}
