//! Free UAT regressions: real binary, declared shell harnesses, processes and files.
//! No replay, mock harnesses or paid calls.
mod common;

use common::TestEnv;
use predicates::prelude::PredicateBooleanExt;
use serde_json::Value;
use std::time::{Duration, Instant};

struct Run<'a> {
    env: &'a TestEnv,
    id: String,
}

impl<'a> Run<'a> {
    fn start(env: &'a TestEnv, harness: &str) -> Self {
        let out = env
            .rhand_bare()
            .args(["run", "-H", harness, "--mailbox", "--detach", "start"])
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        Self {
            env,
            id: String::from_utf8(out).unwrap().trim().to_string(),
        }
    }
}

impl Drop for Run<'_> {
    fn drop(&mut self) {
        let _ = self
            .env
            .rhand_bare()
            .args(["cancel", &self.id, "--wait", "10"])
            .output();
    }
}

#[test]
fn template_mailbox_example_consumes_two_messages() {
    let mut env = TestEnv::new();
    let template = env
        .rhand_bare()
        .args(["list", "harnesses", "--template"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let template = String::from_utf8(template).unwrap();
    let example = template
        .split_once("# BEGIN mailbox example\n")
        .expect("template must include a worked mailbox example")
        .1
        .split_once("# END mailbox example")
        .unwrap()
        .0
        .lines()
        .map(|line| line.strip_prefix("# ").expect("commented example"))
        .collect::<Vec<_>>()
        .join("\n");
    env.with_config(&example);
    env.rhand_bare()
        .args(["describe", "-H", "mailbox-demo", "start"])
        .assert()
        .success();
    let out = env
        .rhand_bare()
        .args([
            "run",
            "-H",
            "mailbox-demo",
            "--mailbox",
            "--detach",
            "start",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let id = String::from_utf8(out).unwrap().trim().to_string();
    let _run = Run {
        env: &env,
        id: id.clone(),
    };
    for text in ["first", "done"] {
        env.rhand_bare()
            .args(["send", &id, text])
            .assert()
            .success();
    }
    env.rhand_bare()
        .args(["wait", &id, "--timeout", "10"])
        .assert()
        .success();
    let out = env
        .rhand_bare()
        .args(["inbox", &id, "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let messages: Vec<Value> = String::from_utf8(out)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(messages.len(), 2);
    for message in messages {
        assert_eq!(message["state"], "consumed");
        let states: Vec<_> = message["history"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["state"].as_str().unwrap())
            .collect();
        assert_eq!(states, ["pending", "reserved", "sent", "consumed"]);
    }
    let out = env
        .rhand_bare()
        .args(["status", &id, "--json"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let status: Value = serde_json::from_slice(&out.stdout).unwrap();
    let mailbox = &status["mailbox"];
    assert_eq!(mailbox["state"], "closed", "{status}");
    assert_eq!(mailbox["reason"], "idle", "{status}");
    let closed_at = mailbox["at"].as_str().expect("mailbox close time");
    let human_closure = format!("mailbox closed at {closed_at} (reason: idle)");
    env.rhand_bare()
        .args(["inbox", &id])
        .assert()
        .success()
        .stdout(predicates::str::contains(&human_closure));
    env.rhand_bare()
        .args(["status", &id, "--brief"])
        .assert()
        .success()
        .stdout(predicates::str::contains(format!(
            "mailbox=closed reason=idle at={closed_at}"
        )));
    env.rhand_bare()
        .args(["guide"])
        .assert()
        .success()
        .stdout(predicates::str::contains("Mailbox on a declared harness"));
}

#[test]
fn invalid_declared_stdout_is_visible_in_logs_and_inbox_without_a_receipt() {
    let mut env = TestEnv::new();
    env.with_config(
        r#"[harnesses.plain]
bin = "sh"
args = ["-c", '''printf '{}\n'; while IFS= read -r line; do printf 'plain output\nmore plain output\n'; done''']
output = "jsonl"
text_pointer = "/text"
[harnesses.plain.mailbox]
receipt_pointer = "/received"
idle_pointer = "/state"
idle_equals = "idle"
steer = true
"#,
    );
    let run = Run::start(&env, "plain");
    env.rhand_bare()
        .args(["send", &run.id, "hello"])
        .assert()
        .success();
    let deadline = Instant::now() + Duration::from_secs(5);
    let notices = loop {
        let out = env
            .rhand_bare()
            .args(["logs", &run.id])
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        let notices: Vec<Value> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|event| {
                event["type"] == "notice" && event["text"].as_str().unwrap().contains("unparseable")
            })
            .collect();
        if !notices.is_empty() {
            break notices;
        }
        assert!(
            Instant::now() < deadline,
            "missing parse diagnostic in logs"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(
        notices.len(),
        1,
        "warn once, without flooding the event log"
    );
    let warning = notices[0]["text"].as_str().unwrap();
    assert!(warning.contains("stdout.native:2"), "{warning}");
    assert!(warning.contains("JSON"), "{warning}");
    assert!(warning.contains("/received"), "{warning}");
    let out = env
        .rhand_bare()
        .args(["inbox", &run.id, "--json"])
        .assert()
        .success()
        .get_output()
        .clone();
    assert!(String::from_utf8_lossy(&out.stderr).contains(warning));
    let message: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(matches!(
        message["state"].as_str(),
        Some("pending" | "reserved" | "sent")
    ));
    assert!(!message["history"]
        .as_array()
        .unwrap()
        .iter()
        .any(|entry| { matches!(entry["state"].as_str(), Some("delivered" | "consumed")) }));
    let state = env.rhand_bare().args(["status", &run.id]).output().unwrap();
    let state: Value = serde_json::from_slice(&state.stdout).unwrap();
    assert_eq!(state["state"], "running");
}

#[test]
fn blank_run_ids_fail_before_reading_open_stdin_and_name_runs() {
    use std::process::{Command, Stdio};

    let env = TestEnv::new();
    for blank in ["", " \t "] {
        let mut cases = Vec::new();
        for verb in [
            "send", "inbox", "wait", "status", "cancel", "logs", "result",
        ] {
            cases.push(vec![verb, blank]);
        }
        cases.extend([
            vec!["send", blank, "hello"],
            vec!["send", blank, "-"],
            vec!["feedback", "--run", blank, "observed"],
        ]);
        for args in cases {
            let mut child = Command::new(common::rhand_bin())
                .args(&args)
                .env_clear()
                .env("RHAND_HOME", &env.home)
                .env("RHAND_NO_USER_CONFIG", "1")
                .current_dir(&env.work)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(3);
            while child.try_wait().unwrap().is_none() {
                if Instant::now() >= deadline {
                    child.kill().unwrap();
                    child.wait().unwrap();
                    panic!("{args:?} blocked with stdin still open");
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let out = child.wait_with_output().unwrap();
            assert_eq!(out.status.code(), Some(2), "{args:?}: {out:?}");
            assert!(
                String::from_utf8_lossy(&out.stderr).contains("rhand runs"),
                "{args:?}: {out:?}"
            );
        }
        env.rhand_bare()
            .env("RHAND_RUN_ID", blank)
            .args(["inbox"])
            .assert()
            .code(2)
            .stderr(predicates::str::contains("rhand runs"));
    }
    env.rhand_bare()
        .args(["wait", "some-valid-prefix", " "])
        .assert()
        .code(2)
        .stderr(predicates::str::contains("rhand runs"));
}

#[test]
fn closed_mailbox_advice_uses_the_recorded_harness_resume_capability() {
    let mut env = TestEnv::new();
    env.with_config(
        r#"[harnesses.echo]
bin = "sh"
args = ["-c", '''IFS= read -r line; printf '%s\n' "$line"; printf '{"state":"idle"}\n'; cat >/dev/null''']
output = "jsonl"
text_pointer = "/text"
[harnesses.echo.mailbox]
receipt_pointer = "/id"
idle_pointer = "/state"
idle_equals = "idle"
"#,
    );
    let run = Run::start(&env, "echo");
    env.rhand_bare()
        .args(["wait", &run.id, "--timeout", "10"])
        .assert()
        .success();
    let out = env
        .rhand_bare()
        .args(["send", &run.id, "late"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(error.contains("mailbox_closed"), "{error}");
    assert!(error.contains("Start a new run"), "{error}");
    assert!(!error.contains("--resume"), "{error}");
    env.rhand_bare()
        .env("RHAND_NO_USER_CONFIG", "1")
        .args(["send", &run.id, "late"])
        .assert()
        .code(2)
        .stderr(predicates::str::contains("Start a new run"))
        .stderr(predicates::str::contains("--resume").not());

    // Exercise the built-in capability lookup with persisted metadata, without a paid launch.
    let path = env.home.join("runs").join(&run.id).join("request.json");
    let mut request: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    request["harness"] = "claude".into();
    std::fs::write(&path, serde_json::to_vec(&request).unwrap()).unwrap();
    env.rhand_bare()
        .args(["send", &run.id, "late"])
        .assert()
        .code(2)
        .stderr(predicates::str::contains("Start a new run"))
        .stderr(predicates::str::contains("--resume").not());

    // Set the persisted native session to exercise a settled, resumable conversation.
    let result_path = path.with_file_name("result.json");
    let mut result: Value = serde_json::from_slice(&std::fs::read(&result_path).unwrap()).unwrap();
    result["native_session_id"] = "resumable-session".into();
    std::fs::write(result_path, serde_json::to_vec(&result).unwrap()).unwrap();
    let out = env
        .rhand_bare()
        .args(["send", &run.id, "late"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(error.contains("mailbox_closed"), "{error}");
    assert!(
        error.contains("--resume <native_session_id> --mailbox"),
        "{error}"
    );
    assert!(!error.contains("Start a new run"), "{error}");

    env.rhand_bare()
        .env("RHAND_RUN_ID", &run.id)
        .args(["send", "caller", "late reply"])
        .assert()
        .code(2)
        .stderr(predicates::str::contains("caller inbox for run"))
        .stderr(predicates::str::contains("The message was not stored."))
        .stderr(predicates::str::contains("--resume").not());
}

// A preset with `timeout_secs = 0` means "no wall-clock limit": the run LAUNCHES
// (before this, the supervisor refused Some(0) as invalid_request). Real rhand binary,
// real `sh` as a declared harness; no mock and no model call.
#[test]
fn preset_timeout_zero_launches_with_no_limit() {
    let mut env = TestEnv::new();
    env.with_config(
        r#"[harnesses.plain]
bin = "sh"
args = ["-c", "printf 'NOLIMIT_OK\\n'"]
output = "text"
success = "exit_code"

[presets.nolimit]
harness = "plain"
timeout_secs = 0
"#,
    );
    let out = env
        .rhand_bare()
        .args(["run", "-c", "nolimit", "--json", "hi"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout: {stdout}\nstderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout.contains("NOLIMIT_OK"), "{stdout}");

    let described = env
        .rhand_bare()
        .args(["describe", "-c", "nolimit", "--json", "hi"])
        .output()
        .unwrap();
    let d: Value = serde_json::from_slice(&described.stdout).unwrap();
    assert_eq!(d["provenance"]["timeout_secs"], "preset:nolimit", "{d}");
    assert!(
        d["request"].get("timeout_secs").is_none_or(Value::is_null),
        "{d}"
    );
}
