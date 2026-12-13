//! E2E: describe redacts --env values; foreground and detached runs reap
//! escaped (setsid) descendants. Real `rhand` binary + rhand-mock.

mod common;

use common::TestEnv;
use serde_json::json;
use std::time::Duration;

const SID: &str = "55555555-4444-4555-8666-777777777777";

fn claude_ok(text: &str) -> Vec<String> {
    vec![
        json!({"type":"system","subtype":"init","session_id":SID,"model":"claude-haiku-4-5-20251001","apiKeySource":"none"}).to_string(),
        json!({"type":"result","subtype":"success","is_error":false,"result":text,"session_id":SID,
               "num_turns":1,"duration_ms":5,"usage":{"input_tokens":1,"output_tokens":1}}).to_string(),
    ]
}

#[test]
fn describe_redacts_request_env_values() {
    let env = TestEnv::new();
    let secret = "env-s3cr3t-w5-9f1c";
    let sc = env.scenario(
        "d",
        json!({"stdout_lines": claude_ok("hi"), "exit_code": 0}),
    );
    let out = env
        .rhand("claude", &sc)
        .args([
            "describe",
            "-H",
            "claude",
            "--env",
            &format!("MY_TOKEN={secret}"),
            "hi",
        ])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let s = String::from_utf8_lossy(&out.stdout);
    assert!(!s.contains(secret), "describe leaked an --env value: {s}");
    assert!(
        s.contains("MY_TOKEN"),
        "--env keys should still be shown: {s}"
    );
}

#[test]
fn foreground_run_reaps_a_setsid_grandchild_after_a_kill() {
    let env = TestEnv::new();
    let rec = env.record_path("reap");
    let sc = env.scenario(
        "reap",
        json!({"spawn_setsid_grandchild_sleep_secs": 60, "hang_secs": 30, "exit_code": 0, "record_to": rec}),
    );
    let out = env
        .rhand("claude", &sc)
        .args(["run", "-H", "claude", "--json", "--timeout", "1", "hi"])
        .output()
        .unwrap();
    let r = common::parse_json(&out.stdout);
    assert_eq!(r["status"], "timed_out", "{r}");
    let pid = common::read_record(&rec)["setsid_grandchild_pid"]
        .as_u64()
        .expect("grandchild pid recorded") as u32;
    let alive = common::wait_dead(pid, Duration::from_secs(3));
    if alive {
        let _ = std::process::Command::new("kill")
            .args(["-9", &pid.to_string()])
            .status();
    }
    assert!(
        !alive,
        "setsid grandchild {pid} survived a foreground run's kill (reap_descendants not set?)"
    );
    let warned = r["warnings"].as_array().is_some_and(|w| {
        w.iter()
            .any(|w| w.as_str().unwrap_or("").contains("escaped descendant"))
    });
    assert!(
        warned,
        "the sweep should say what it killed: {}",
        r["warnings"]
    );
}

// The mock is necessary to produce a deterministic setsid escape on demand.
#[test]
fn detached_cancel_reaps_a_setsid_grandchild() {
    let env = TestEnv::new();
    let rec = env.record_path("detached-reap");
    let sc = env.scenario(
        "detached-reap",
        json!({"spawn_setsid_grandchild_sleep_secs": 60, "hang_secs": 60, "exit_code": 0, "record_to": rec}),
    );
    let out = env
        .rhand("claude", &sc)
        .args(["run", "-H", "claude", "--detach", "hi"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let id = String::from_utf8(out.stdout).unwrap().trim().to_string();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let pid = loop {
        if let Ok(bytes) = std::fs::read(&rec) {
            if let Ok(record) = serde_json::from_slice::<serde_json::Value>(&bytes) {
                if let Some(pid) = record["setsid_grandchild_pid"].as_u64() {
                    break pid as u32;
                }
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "grandchild pid never recorded"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    struct Reaper(u32);
    impl Drop for Reaper {
        fn drop(&mut self) {
            if common::pid_alive(self.0) {
                let _ = std::process::Command::new("kill")
                    .args(["-9", &self.0.to_string()])
                    .status();
            }
        }
    }
    let _reaper = Reaper(pid);
    fn session_id(pid: u32) -> u32 {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
        stat.rsplit_once(')')
            .unwrap()
            .1
            .split_whitespace()
            .nth(3)
            .expect("stat field 6 (session)")
            .parse()
            .unwrap()
    }
    let state: serde_json::Value = serde_json::from_slice(
        &std::fs::read(env.home.join("runs").join(&id).join("state.json")).unwrap(),
    )
    .unwrap();
    let child = state["child_pid"].as_u64().expect("harness child pid") as u32;
    // If an assertion fails before cancel, do not leave the hanging harness child behind.
    let _child_reaper = Reaper(child);
    let child_session = session_id(child);
    // The mock records the spawn before setsid has necessarily executed.
    while session_id(pid) == child_session {
        assert!(
            std::time::Instant::now() < deadline,
            "grandchild never escaped the harness session"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        common::pid_alive(pid),
        "escapee must be alive before cancel"
    );
    assert_ne!(
        session_id(pid),
        child_session,
        "grandchild must escape the harness session"
    );
    let out = env
        .rhand_bare()
        .args(["cancel", &id, "--wait", "15"])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(130),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let result = common::parse_json(&out.stdout);
    assert_eq!(result["status"], "cancelled", "{result}");
    assert!(
        !common::wait_dead(pid, Duration::from_secs(10)),
        "setsid grandchild {pid} survived detached cancellation"
    );
}
