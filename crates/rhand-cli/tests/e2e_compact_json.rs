//! Real CLI and shell processes; no model calls or mock harnesses.
mod common;

use common::TestEnv;
use serde_json::Value;
use std::process::Output;

fn env() -> TestEnv {
    let mut env = TestEnv::new();
    env.with_config(
        r#"[harnesses.json-shell]
bin = "/bin/sh"
args = ["-c", "{prompt}"]
prompt = "arg"
output = "text"
success = "exit_code"

[presets.json-a]
harness = "json-shell"
[presets.json-b]
harness = "json-shell"
"#,
    );
    env
}

fn one_document(out: Output) -> Value {
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.ends_with('\n'), "missing trailing newline: {text:?}");
    assert_eq!(text.lines().count(), 1, "expected one JSON line: {text}");
    serde_json::from_str(&text).unwrap()
}

#[test]
fn real_shell_run_json_keeps_multiline_text_inside_one_line() {
    let env = env();
    let result = one_document(
        env.rhand_bare()
            .args([
                "run",
                "-H",
                "json-shell",
                "--json",
                "printf 'line one\\nline two\\n'",
            ])
            .output()
            .unwrap(),
    );
    assert_eq!(result["status"], "succeeded");
    assert_eq!(result["final_text"], "line one\nline two");
    let id = result["run_id"].as_str().unwrap();
    for verb in ["status", "result", "wait"] {
        one_document(
            env.rhand_bare()
                .args([verb, id, "--json"])
                .output()
                .unwrap(),
        );
    }
    let runs = env.rhand_bare().args(["runs", "--json"]).output().unwrap();
    assert_eq!(one_document(runs)["run_id"], id);
    let logs = env
        .rhand_bare()
        .args(["logs", id, "--json"])
        .output()
        .unwrap();
    assert!(logs.status.success(), "{logs:?}");
    let lines = String::from_utf8(logs.stdout).unwrap();
    assert!(lines.lines().count() > 1, "events remain NDJSON");
    for line in lines.lines() {
        serde_json::from_str::<Value>(line).unwrap();
    }
}

#[test]
fn single_document_commands_and_arrays_are_one_line() {
    let env = env();
    for args in [
        vec!["describe", "-H", "json-shell", "hi"],
        vec!["schema", "run-result", "--json"],
        vec!["list", "presets", "--json"],
        vec!["feedback", "--json", "line one\nline two"],
        vec!["feedback", "list", "--json"],
    ] {
        one_document(env.rhand_bare().args(args).output().unwrap());
    }
    let fanout = one_document(
        env.rhand_bare()
            .args(["run", "-c", "json-a", "-c", "json-b", "--json", "printf OK"])
            .output()
            .unwrap(),
    );
    assert_eq!(fanout.as_array().unwrap().len(), 2);
    let detached = one_document(
        env.rhand_bare()
            .args(["run", "-H", "json-shell", "--detach", "--json", "printf OK"])
            .output()
            .unwrap(),
    );
    one_document(
        env.rhand_bare()
            .args(["wait", detached["run_id"].as_str().unwrap(), "--json"])
            .output()
            .unwrap(),
    );
}
