//! Real binary, local declared shell harnesses and real native files; no replay or mock.

mod common;

use common::{parse_json, TestEnv};
use serde_json::{json, Value};
use std::path::Path;
use std::process::{Output, Stdio};
use std::time::{Duration, Instant};

fn vehicle() -> TestEnv {
    let mut env = TestEnv::new();
    let wire = env.write(
        "wire.sh",
        r#"IFS= read -r frame
printf '%s\n' '{"type":"got","id":"prompt"}'
printf '{"type":"text","t":"native reply %s"}\n' "$R22_TOKEN"
printf 'native diagnostic %s\n' "$R22_TOKEN" >&2
if [ -n "$R22_GATE" ]; then
  IFS= read -r release < "$R22_GATE"
  printf '%s\n' '{"type":"text","t":"after release"}'
fi
printf '%s\n' '{"type":"idle"}'
"#,
    );
    env.with_config(&format!(
        r#"
[harnesses.wire]
bin = "sh"
args = ["{}"]
prompt = "stdin"
output = "jsonl"
text_pointer = "/t"
[harnesses.wire.env]
R22_TOKEN = ""
R22_GATE = ""
[harnesses.wire.mailbox]
receipt_pointer = "/id"
idle_pointer = "/type"
idle_equals = "idle"
[harnesses.plain]
bin = "sh"
args = ["-c", "cat >/dev/null; printf 'plain output\\n'"]
success = "exit_code"
"#,
        wire.display()
    ));
    env
}

fn succeeded(out: &Output) {
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn run_wire(env: &TestEnv) -> Value {
    let out = env
        .rhand_bare()
        .args(["run", "-H", "wire", "--mailbox", "--json", "known input"])
        .output()
        .unwrap();
    succeeded(&out);
    parse_json(&out.stdout)
}

fn rows(bytes: &[u8]) -> Vec<Value> {
    String::from_utf8(bytes.to_vec())
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn status_exposes_existing_absolute_run_dir_with_or_without_json() {
    let env = vehicle();
    let result = run_wire(&env);
    let id = result["run_id"].as_str().unwrap();
    for args in [vec!["status", id], vec!["status", &id[..12], "--json"]] {
        let out = env.rhand_bare().args(args).output().unwrap();
        succeeded(&out);
        let status = parse_json(&out.stdout);
        assert_eq!(status["run_dir"], result["run_dir"]);
        let dir = Path::new(status["run_dir"].as_str().unwrap());
        assert!(dir.is_absolute() && dir.is_dir());
        assert_eq!(status["run_id"], id);
    }
}

#[test]
fn native_logs_show_stored_lines_directions_order_and_write_time_redaction() {
    let env = vehicle();
    let secret = ["sk-", "r22-test-credential-", "not-a-real-key"].concat();
    let out = env
        .rhand_bare()
        .args([
            "run",
            "-H",
            "wire",
            "--mailbox",
            "--json",
            "--env",
            &format!("R22_TOKEN={secret}"),
            &format!("known input {secret}"),
        ])
        .output()
        .unwrap();
    succeeded(&out);
    let result = parse_json(&out.stdout);
    let id = result["run_id"].as_str().unwrap();
    let dir = Path::new(result["run_dir"].as_str().unwrap());
    let text = env
        .rhand_bare()
        .args(["logs", id, "--native"])
        .output()
        .unwrap();
    succeeded(&text);
    let text = String::from_utf8(text.stdout).unwrap();
    let out = env
        .rhand_bare()
        .args(["logs", id, "--native", "--json"])
        .output()
        .unwrap();
    succeeded(&out);
    let native_rows = rows(&out.stdout);
    assert!(!text.contains(&secret));
    assert!(!String::from_utf8_lossy(&out.stdout).contains(&secret));
    for (dir_name, file, prefix) in [
        ("stdin", "stdin.native", ">"),
        ("stdout", "stdout.native", "<"),
        ("stderr", "stderr.log", "!"),
    ] {
        let stored = std::fs::read_to_string(dir.join(file)).unwrap();
        assert!(stored.contains("<redacted"), "{file}: {stored}");
        assert!(!stored.contains(&secret));
        assert!(text.contains(&format!("== {file}")));
        let actual: Vec<_> = native_rows
            .iter()
            .filter(|r| r["dir"] == dir_name)
            .cloned()
            .collect();
        let expected: Vec<_> = stored
            .lines()
            .enumerate()
            .map(|(n, line)| {
                assert!(text.contains(&format!("{prefix} {line}\n")));
                json!({"dir":dir_name, "seq":n + 1, "line":line})
            })
            .collect();
        assert_eq!(actual, expected);
    }
    assert!(native_rows
        .iter()
        .any(|r| r["dir"] == "stdin" && r["line"].as_str().unwrap().contains("known input")));
    assert!(native_rows
        .iter()
        .any(|r| r["dir"] == "stdout" && r["line"].as_str().unwrap().contains("native reply")));
    // Default event output retains its schema and notice-filtering option.
    let events = env
        .rhand_bare()
        .args(["logs", id, "--json", "--no-notices"])
        .output()
        .unwrap();
    succeeded(&events);
    let events = rows(&events.stdout);
    assert!(
        !events.is_empty()
            && events
                .iter()
                .all(|v| v["seq"].is_u64() && v["type"].is_string() && v.get("dir").is_none())
    );
}

#[test]
fn native_logs_do_not_invent_stdin_for_one_shot_runs() {
    let env = vehicle();
    let out = env
        .rhand_bare()
        .args(["run", "-H", "plain", "--json", "input"])
        .output()
        .unwrap();
    succeeded(&out);
    let result = parse_json(&out.stdout);
    let id = result["run_id"].as_str().unwrap();
    assert!(!Path::new(result["run_dir"].as_str().unwrap())
        .join("stdin.native")
        .exists());
    let out = env
        .rhand_bare()
        .args(["logs", id, "--native", "--json"])
        .output()
        .unwrap();
    succeeded(&out);
    assert_eq!(
        rows(&out.stdout),
        vec![json!({"dir":"stdout", "seq":1, "line":"plain output"})]
    );
}

#[test]
fn native_follow_observes_live_lines_and_drains_once_after_settlement() {
    let env = vehicle();
    let gate = env.path("release.fifo");
    let path = std::ffi::CString::new(gate.to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    let out = env
        .rhand_bare()
        .args([
            "run",
            "-H",
            "wire",
            "--mailbox",
            "--detach",
            "--env",
            &format!("R22_GATE={}", gate.display()),
            "known input",
        ])
        .output()
        .unwrap();
    succeeded(&out);
    let id = String::from_utf8(out.stdout).unwrap().trim().to_string();
    let _reaper = common::Reaper::new(&id);
    let output_path = env.path("follow.ndjson");
    let output_file = std::fs::File::create(&output_path).unwrap();
    let base = env.rhand_bare();
    let mut cmd = std::process::Command::new(common::rhand_bin());
    cmd.current_dir(&env.work);
    for (name, value) in base.get_envs() {
        match value {
            Some(value) => {
                cmd.env(name, value);
            }
            None => {
                cmd.env_remove(name);
            }
        }
    }
    cmd.env("RHAND_RUN_ID", &id);
    cmd.args(["logs", &id, "--native", "--json", "-f"]);
    let mut child = cmd
        .stdout(Stdio::from(output_file))
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let started = Instant::now();
    loop {
        let text = std::fs::read_to_string(&output_path).unwrap();
        if text.contains("native reply") {
            break;
        }
        assert!(
            child.try_wait().unwrap().is_none(),
            "follow exited early: {text}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "no live native output: {text}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let out = env
        .rhand_bare()
        .args(["status", &id, "--json"])
        .output()
        .unwrap();
    succeeded(&out);
    let status = parse_json(&out.stdout);
    assert_eq!(status["state"], "running");
    assert!(Path::new(status["run_dir"].as_str().unwrap()).is_dir());
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let started = Instant::now();
        loop {
            match std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&gate)
            {
                Ok(mut file) => {
                    file.write_all(b"go\n").unwrap();
                    break;
                }
                Err(e) if e.raw_os_error() == Some(libc::ENXIO) => {}
                Err(e) => panic!("cannot release native harness: {e}"),
            }
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "harness never read its barrier"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    let started = Instant::now();
    while child.try_wait().unwrap().is_none() {
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "native follow did not exit after settlement"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let out = child.wait_with_output().unwrap();
    succeeded(&out);
    let actual = rows(&std::fs::read(output_path).unwrap());
    assert!(actual
        .iter()
        .any(|v| v["line"].as_str().unwrap().contains("after release")));
    let snapshot = env
        .rhand_bare()
        .args(["logs", &id, "--native", "--json"])
        .output()
        .unwrap();
    succeeded(&snapshot);
    // Cross-stream order is unspecified; each stream's physical line numbers are stable.
    for dir in ["stdin", "stdout", "stderr"] {
        let select = |rows: Vec<Value>| {
            rows.into_iter()
                .filter(|v| v["dir"] == dir)
                .collect::<Vec<_>>()
        };
        assert_eq!(select(actual.clone()), select(rows(&snapshot.stdout)));
    }
}

#[test]
fn native_rejects_event_only_notice_filter() {
    let env = vehicle();
    let out = env
        .rhand_bare()
        .args(["logs", "unused", "--native", "--no-notices"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(error.contains("--native") && error.contains("--no-notices"));
}
