//! Real binary, files, stdin and shell processes; no model calls or mock harnesses.
mod common;

use common::{parse_json, TestEnv};
use predicates::prelude::*;
use serde_json::Value;
use std::os::unix::fs::{symlink, PermissionsExt};

fn save(env: &TestEnv, text: &str) -> Value {
    let out = env
        .rhand_bare()
        .args(["feedback", "--json", text])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    parse_json(&out.stdout)
}

#[test]
fn shell_markers_attribute_persisted_feedback_without_a_parent_run() {
    let env = TestEnv::new();
    for marker in [
        "CLAUDECODE",
        "CLAUDE_CODE_ENTRYPOINT",
        "CODEX_THREAD_ID",
        "GEMINI_CLI",
        "MUSE_SESSION_ID",
        "MUSE_THREAD_ID",
    ] {
        let out = env
            .rhand_bare()
            .env_clear()
            .env("RHAND_HOME", &env.home)
            .env("RHAND_NO_USER_CONFIG", "1")
            .env(marker, "probe-session")
            .args(["feedback", "--json", "shell marker probe"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{marker}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let record = parse_json(&out.stdout);
        assert_eq!(record["invoker"]["kind"], "agent", "{marker}");
        assert_eq!(
            record["invoker"]["evidence"],
            serde_json::json!([format!("env {marker} present")])
        );
        assert!(record.get("rhand_run_id").is_none());
        let journal = std::fs::read_to_string(env.home.join("feedback.jsonl")).unwrap();
        let stored: Value = serde_json::from_str(journal.lines().last().unwrap()).unwrap();
        assert_eq!(stored, record);
    }
}

#[test]
fn text_record_is_private_and_carries_provenance() {
    let env = TestEnv::new();
    let out = env
        .rhand_bare()
        .env("RHAND_INVOKER", "agent")
        .env("RHAND_RUN_ID", "caller")
        .env("RHAND_PARENT_RUN_ID", "grandparent")
        .args([
            "feedback",
            "-k",
            "friction",
            "--command",
            "rhand runs",
            "--json",
            "line one\nline two",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let r = parse_json(&out.stdout);
    assert_eq!(r["schema"], "rhand.feedback/v1");
    assert_eq!(r["kind"], "friction");
    assert_eq!(r["text"], "line one\nline two");
    assert_eq!(r["command"], "rhand runs");
    assert_eq!(r["cwd"], env.work.to_str().unwrap());
    assert_eq!(r["invoker"]["kind"], "agent");
    assert!(!r["invoker"]["evidence"].as_array().unwrap().is_empty());
    assert_eq!(r["rhand_run_id"], "caller");
    assert_eq!(r["rhand_parent_run_id"], "grandparent");
    assert_eq!(r["id"].as_str().unwrap().len(), 26);
    assert!(r["at"].as_str().unwrap().ends_with('Z'));
    let version = env.rhand_bare().arg("--version").output().unwrap();
    assert_eq!(
        r["rhand_version"],
        String::from_utf8_lossy(&version.stdout).trim()
    );
    let path = env.home.join("feedback.jsonl");
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let log = std::fs::read_to_string(path).unwrap();
    assert_eq!(log.lines().count(), 1);
    assert_eq!(serde_json::from_str::<Value>(log.trim()).unwrap(), r);
    assert!(r.get("file").is_none());
}

#[test]
fn file_records_absolute_path_size_and_sha256_without_contents() {
    let env = TestEnv::new();
    env.write("work/report.md", "abc");
    let r = save(&env, "report.md");
    assert_eq!(r["kind"], "other");
    assert_eq!(
        r["file"]["path"],
        env.work.join("report.md").to_str().unwrap()
    );
    assert_eq!(r["file"]["bytes"], 3);
    assert_eq!(
        r["file"]["sha256"],
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert!(r.get("text").is_none());
    assert!(!std::fs::read_to_string(env.home.join("feedback.jsonl"))
        .unwrap()
        .contains("abc"));
    env.rhand_bare()
        .args(["feedback", "."])
        .assert()
        .failure()
        .stderr(predicate::str::contains("regular file"));
}

#[test]
fn stdin_and_text_confirmation_work_and_blank_input_is_rejected() {
    let env = TestEnv::new();
    let out = env
        .rhand_bare()
        .args(["feedback", "--json", "-"])
        .write_stdin("stdin\nreport")
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(parse_json(&out.stdout)["text"], "stdin\nreport");
    env.rhand_bare()
        .args(["feedback", "plain report"])
        .assert()
        .success()
        .stdout(
            predicate::str::starts_with("feedback ").and(predicate::str::contains(" saved to ")),
        );
    for text in ["", " \n\t"] {
        env.rhand_bare()
            .args(["feedback", text])
            .assert()
            .failure()
            .stderr(predicate::str::contains("empty"));
    }
    env.rhand_bare()
        .args(["feedback", "-"])
        .write_stdin("  ")
        .assert()
        .failure()
        .stderr(predicate::str::contains("empty"));
    assert_eq!(
        std::fs::read_to_string(env.home.join("feedback.jsonl"))
            .unwrap()
            .lines()
            .count(),
        2
    );
}

#[test]
fn invalid_kind_and_missing_run_fail_without_writing() {
    let env = TestEnv::new();
    env.rhand_bare()
        .args(["feedback", "-k", "wrong", "report"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "bug, friction, suggestion, docs, praise, other",
        ));
    env.rhand_bare()
        .args(["feedback", "--run", "MISSING", "report"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("rhand runs"));
    assert!(!env.home.join("feedback.jsonl").exists());
    env.rhand_bare().arg("feedback").assert().failure();
}

#[test]
fn list_is_newest_first_limited_and_json_is_an_array() {
    let env = TestEnv::new();
    let empty = env
        .rhand_bare()
        .args(["feedback", "list", "--json"])
        .output()
        .unwrap();
    assert!(empty.status.success());
    assert_eq!(parse_json(&empty.stdout), serde_json::json!([]));
    let first = save(&env, "first");
    let last = save(&env, "last");
    let out = env
        .rhand_bare()
        .args(["feedback", "list", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(parse_json(&out.stdout), serde_json::json!([last, first]));
    let out = env
        .rhand_bare()
        .args(["feedback", "list", "--limit", "1", "--json"])
        .output()
        .unwrap();
    assert_eq!(parse_json(&out.stdout), serde_json::json!([last]));
    let out = env
        .rhand_bare()
        .args(["feedback", "list", "--limit", "1"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert_eq!(text.lines().count(), 1);
    assert!(text.contains(last["id"].as_str().unwrap()) && text.contains("last"));
    let out = env
        .rhand_bare()
        .args(["feedback", "list", "--limit", "0", "--json"])
        .output()
        .unwrap();
    assert_eq!(parse_json(&out.stdout), serde_json::json!([]));
}

#[test]
fn shell_runs_never_solicit_feedback_but_accept_explicit_run_anchors() {
    let mut env = TestEnv::new();
    env.with_config("[harnesses.shell]\nbin='/bin/sh'\nargs=['-c', '{prompt}']\nprompt='arg'\noutput='text'\nsuccess='exit_code'\n");
    for format in ["--json", "--stream", ""] {
        let mut cmd = env.rhand_bare();
        cmd.args(["run", "-H", "shell"]);
        if !format.is_empty() {
            cmd.arg(format);
        }
        let out = cmd.arg("exit 7").output().unwrap();
        assert!(!out.status.success());
        let states = env.rhand_bare().arg("runs").output().unwrap();
        let state: Value = serde_json::from_str(
            String::from_utf8_lossy(&states.stdout)
                .lines()
                .next()
                .unwrap(),
        )
        .unwrap();
        let id = state["run_id"].as_str().unwrap();
        assert!(!String::from_utf8_lossy(&out.stderr).contains("rhand feedback"));
        assert!(!String::from_utf8_lossy(&out.stdout).contains("hint: tell"));
        if format == "--json" {
            assert_eq!(parse_json(&out.stdout)["status"], "failed");
        }
        let saved = env
            .rhand_bare()
            .args(["feedback", "--run", id, "--json", "expected success"])
            .output()
            .unwrap();
        assert!(saved.status.success());
        assert_eq!(parse_json(&saved.stdout)["run_id"], id);
    }
    env.with_config("[harnesses.shell]\nbin='/bin/sh'\nargs=['-c', '{prompt}']\nprompt='arg'\noutput='text'\nsuccess='exit_code'\n[presets.shell]\nharness='shell'\n");
    let fanout = env
        .rhand_bare()
        .args(["run", "-c", "shell", "-c", "shell", "--json", "exit 7"])
        .output()
        .unwrap();
    assert!(!fanout.status.success());
    let results = parse_json(&fanout.stdout);
    assert_eq!(results.as_array().unwrap().len(), 2);
    let stderr = String::from_utf8_lossy(&fanout.stderr);
    assert!(!stderr.contains("rhand feedback"));
    let ok = env
        .rhand_bare()
        .args(["run", "-H", "shell", "--json", "printf ok"])
        .output()
        .unwrap();
    assert!(ok.status.success());
    assert!(!String::from_utf8_lossy(&ok.stderr).contains("hint: tell"));
}

#[test]
fn concurrent_writes_remain_complete_json_lines() {
    let env = TestEnv::new();
    let children: Vec<_> = (0..12)
        .map(|n| {
            let mut cmd = env.rhand_bare();
            cmd.args(["feedback", "--json", &format!("report {n}\nsecond line")]);
            let mut real = std::process::Command::new(cmd.get_program());
            real.args(cmd.get_args())
                .envs(cmd.get_envs().filter_map(|(k, v)| v.map(|v| (k, v))));
            // Use the hermetic helper's environment removals as well.
            for (k, v) in cmd.get_envs() {
                if v.is_none() {
                    real.env_remove(k);
                }
            }
            real.current_dir(&env.work)
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap()
        })
        .collect();
    for mut child in children {
        assert!(child.wait().unwrap().success());
    }
    let log = std::fs::read_to_string(env.home.join("feedback.jsonl")).unwrap();
    let rows: Vec<Value> = log
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(rows.len(), 12);
    let ids: std::collections::HashSet<_> =
        rows.iter().map(|r| r["id"].as_str().unwrap()).collect();
    assert_eq!(ids.len(), 12);
}

#[test]
fn journal_refuses_symlinks_and_surfaces_corruption() {
    let env = TestEnv::new();
    let target = env.write("target.txt", "keeper");
    symlink(&target, env.home.join("feedback.jsonl")).unwrap();
    env.rhand_bare()
        .args(["feedback", "report"])
        .assert()
        .failure();
    assert_eq!(std::fs::read_to_string(target).unwrap(), "keeper");
    let broken = TestEnv::new();
    broken.write("home/feedback.jsonl", "broken\n");
    broken
        .rhand_bare()
        .args(["feedback", "list", "--json"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("feedback.jsonl"));
}

#[test]
fn state_directory_creation_and_xdg_default_follow_the_run_store() {
    let env = TestEnv::new();
    let custom = env.path("nested/custom-state");
    env.rhand_bare()
        .env("RHAND_HOME", &custom)
        .args(["feedback", "custom root"])
        .assert()
        .success();
    assert!(custom.join("feedback.jsonl").is_file());
    let xdg = env.path("xdg-state");
    env.rhand_bare()
        .env_remove("RHAND_HOME")
        .env("XDG_STATE_HOME", &xdg)
        .args(["feedback", "xdg root"])
        .assert()
        .success();
    assert!(xdg.join("rhand/feedback.jsonl").is_file());
    assert!(!env.home.join("feedback.jsonl").exists());
}
