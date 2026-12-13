//! E2E: run handles (detach/status/wait/cancel/logs/runs/prefix) and fan-out,
//! driving the real `rhand` binary against `rhand-mock`. Contract: docs/ARCHITECTURE.md §5-§7.
//!
//! Each harness binary is a tiny wrapper script that pins its own
//! `RHAND_MOCK_SCENARIO`, so one test can drive claude and codex mocks with
//! different native streams (fan-out) without relying on env inheritance order.

use serde_json::{json, Value};
use std::path::PathBuf;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

// ---------- local helpers ----------

const SESSION_ID: &str = "11111111-2222-4333-8444-555555555555";

/// Synthetic claude `-p --output-format stream-json` success stream (shape per claude 2.1.x).
fn claude_success_lines(text: &str) -> Vec<String> {
    vec![
        json!({"type":"system","subtype":"init","session_id":SESSION_ID,"model":"claude-haiku-4-5-20251001",
               "apiKeySource":"none","cwd":"/tmp","tools":[],"permissionMode":"default"}).to_string(),
        json!({"type":"assistant","session_id":SESSION_ID,"message":{"id":"msg_1","type":"message","role":"assistant",
               "model":"claude-haiku-4-5-20251001","content":[{"type":"text","text":text}],
               "usage":{"input_tokens":3,"output_tokens":2}}}).to_string(),
        json!({"type":"result","subtype":"success","is_error":false,"duration_ms":10,"num_turns":1,
               "result":text,"session_id":SESSION_ID,"total_cost_usd":0.0001,
               "usage":{"input_tokens":3,"output_tokens":2}}).to_string(),
    ]
}

/// Synthetic `codex exec --json` success stream (shape per codex 0.16x).
fn codex_success_lines(text: &str) -> Vec<String> {
    vec![
        json!({"type":"thread.started","thread_id":"0199aaaa-bbbb-7ccc-8ddd-eeeeffff0000"}).to_string(),
        json!({"type":"turn.started"}).to_string(),
        json!({"type":"item.completed","item":{"id":"item_0","type":"agent_message","text":text}}).to_string(),
        json!({"type":"turn.completed","usage":{"input_tokens":3,"cached_input_tokens":0,"output_tokens":2}}).to_string(),
    ]
}

struct Env {
    _tmp: tempfile::TempDir,
    root: PathBuf,
}

impl Env {
    fn new() -> Env {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().to_path_buf();
        std::fs::create_dir_all(root.join("home")).unwrap();
        std::fs::create_dir_all(root.join("bin")).unwrap();
        std::fs::create_dir_all(root.join(".mock-native-homes/codex")).unwrap();
        std::fs::write(
            root.join(".mock-native-homes/codex/auth.json"),
            r#"{"auth_mode":"chatgpt"}"#,
        )
        .unwrap();
        let e = Env { _tmp: tmp, root };
        // Default: every harness succeeds quickly unless a test overrides it.
        e.harness(
            "claude",
            json!({"stdout_lines": claude_success_lines("hello from mock"), "exit_code": 0}),
        );
        e.harness(
            "codex",
            json!({"stdout_lines": codex_success_lines("hello from codex mock"), "exit_code": 0}),
        );
        e
    }

    /// Point RHAND_<H>_BIN at a wrapper that runs rhand-mock with this scenario.
    fn harness(&self, id: &str, scenario: Value) -> PathBuf {
        let sc = self.root.join(format!("scenario-{id}.json"));
        std::fs::write(&sc, serde_json::to_string_pretty(&scenario).unwrap()).unwrap();
        let wrapper = self.root.join("bin").join(id);
        let script = format!(
            "#!/bin/sh\nRHAND_MOCK_SCENARIO='{}' exec '{}' \"$@\"\n",
            sc.display(),
            env!("CARGO_BIN_EXE_rhand-mock")
        );
        std::fs::write(&wrapper, script).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        wrapper
    }

    fn cmd(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_rhand"));
        c.env("RHAND_HOME", self.root.join("home"))
            .env(
                "CLAUDE_CONFIG_DIR",
                self.root.join(".mock-native-homes/claude"),
            )
            .env("CODEX_HOME", self.root.join(".mock-native-homes/codex"))
            .env("RHAND_NO_USER_CONFIG", "1")
            .env_remove("RHAND_CONFIG")
            .env_remove("ANTHROPIC_API_KEY")
            .env_remove("OPENAI_API_KEY")
            .env_remove("GEMINI_API_KEY")
            .env_remove("RHAND_MOCK_SCENARIO")
            .current_dir(&self.root);
        for id in ["claude", "codex", "gemini"] {
            c.env(
                format!("RHAND_{}_BIN", id.to_uppercase()),
                self.root.join("bin").join(id),
            );
        }
        c
    }

    fn rhand(&self, args: &[&str]) -> Output {
        let mut c = self.cmd();
        c.args(args).stdin(std::process::Stdio::null());
        run_bounded(c, Duration::from_secs(30))
    }

    /// `rhand run --detach --json -H <h> <prompt>` -> run id (asserts it returns fast).
    fn detach(&self, harness: &str) -> String {
        let t = Instant::now();
        let out = self.rhand(&["run", "--detach", "--json", "-H", harness, "say hi"]);
        assert_ok(&out, "run --detach");
        assert!(
            t.elapsed() < Duration::from_secs(5),
            "run --detach must return immediately, took {:?}",
            t.elapsed()
        );
        let v: Value = parse_json(&out.stdout, "run --detach --json");
        let id = v["run_id"]
            .as_str()
            .unwrap_or_else(|| panic!("no run_id in {v}"))
            .to_string();
        assert!(
            v["run_dir"].is_string(),
            "run --detach --json must include run_dir: {v}"
        );
        id
    }

    fn status(&self, id: &str) -> Value {
        let out = self.rhand(&["status", id]);
        assert_ok(&out, "status");
        parse_json(&out.stdout, "status")
    }

    /// Poll `rhand status` until `pred` holds or `within` elapses.
    fn poll_status(&self, id: &str, within: Duration, pred: impl Fn(&Value) -> bool) -> Value {
        let t = Instant::now();
        loop {
            let s = self.status(id);
            if pred(&s) {
                return s;
            }
            if t.elapsed() > within {
                panic!("status never satisfied predicate within {within:?}; last: {s}");
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// Run a command with a hard wall-clock cap so a broken binary cannot hang the suite.
fn run_bounded(mut c: Command, cap: Duration) -> Output {
    c.stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = c.spawn().expect("spawn rhand (is the binary built?)");
    let t = Instant::now();
    loop {
        if child.try_wait().expect("try_wait").is_some() {
            return child.wait_with_output().expect("wait_with_output");
        }
        if t.elapsed() > cap {
            let _ = child.kill();
            let out = child.wait_with_output().unwrap();
            panic!(
                "rhand did not exit within {cap:?}\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn parse_json(bytes: &[u8], what: &str) -> Value {
    serde_json::from_slice(bytes).unwrap_or_else(|e| {
        panic!(
            "{what}: stdout is not JSON ({e}): {}",
            String::from_utf8_lossy(bytes)
        )
    })
}

fn assert_ok(out: &Output, what: &str) {
    assert!(
        out.status.success(),
        "{what} failed ({:?})\nstdout: {}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// `rhand wait` prints the RunResult when settled. Tolerate a `{"outcome":"settled","result":..}`
/// wrapper (rhand_runtime::WaitOutcome serialization) but record which one we saw.
fn unwrap_result(v: Value) -> Value {
    if v.get("schema").is_some() {
        v
    } else if v["outcome"] == "settled" {
        v["result"].clone()
    } else {
        panic!("expected a RunResult, got {v}")
    }
}

fn pid_alive(pid: u64) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        // Field 3 is the state; a zombie (Z) is dead for our purposes.
        Ok(s) => s
            .rsplit(')')
            .next()
            .map(|r| !r.trim_start().starts_with('Z'))
            .unwrap_or(false),
        Err(_) => false,
    }
}

fn hang_scenario(secs: u64) -> Value {
    // init only, then hang: no terminal evidence yet, so the run stays running.
    json!({"stdout_lines": [claude_success_lines("x")[0].clone()], "hang_secs": secs, "exit_code": 0})
}

// ---------- tests ----------

#[test]
fn detach_status_wait_happy_path() {
    let env = Env::new();
    env.harness(
        "claude",
        json!({"stdout_lines": claude_success_lines("detached hello"), "line_delay_ms": 400, "exit_code": 0}),
    );
    let id = env.detach("claude");
    // While lines are trickling out the run is accepted/running, not settled.
    let s = env.status(&id);
    assert_eq!(s["run_id"], id.as_str(), "status run_id: {s}");
    assert!(
        matches!(s["state"].as_str(), Some("accepted" | "running")),
        "fresh detached run should be accepted/running: {s}"
    );

    let out = env.rhand(&["wait", &id, "--timeout", "20"]);
    let r = unwrap_result(parse_json(&out.stdout, "wait"));
    assert_eq!(r["schema"], "rhand.run_result/v1");
    assert_eq!(r["status"], "succeeded", "result: {r}");
    assert_eq!(r["final_text"], "detached hello");
    assert_eq!(out.status.code(), Some(0), "wait exit mirrors succeeded");

    let s = env.status(&id);
    assert_eq!(s["state"], "settled", "{s}");
    assert_eq!(s["status"], "succeeded", "{s}");

    // `rhand result` returns the same RunResult.
    let out = env.rhand(&["result", &id]);
    assert_ok(&out, "result");
    let r2 = parse_json(&out.stdout, "result");
    assert_eq!(r2["run_id"], id.as_str());
    assert_eq!(r2["status"], "succeeded");
}

#[test]
fn wait_exit_code_mirrors_failed_run() {
    let env = Env::new();
    // exit 0 without terminal success evidence => failed/protocol_error, exit 1.
    env.harness(
        "claude",
        json!({"stdout_lines": [claude_success_lines("x")[0].clone()], "exit_code": 0}),
    );
    let id = env.detach("claude");
    let out = env.rhand(&["wait", &id, "--timeout", "20"]);
    let r = unwrap_result(parse_json(&out.stdout, "wait"));
    assert_eq!(r["status"], "failed", "{r}");
    assert_eq!(r["failure"]["class"], "protocol_error", "{r}");
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn wait_timeout_returns_still_running_and_never_cancels() {
    let env = Env::new();
    env.harness("claude", hang_scenario(30));
    let id = env.detach("claude");
    env.poll_status(&id, Duration::from_secs(10), |s| s["state"] == "running");

    let t = Instant::now();
    let out = env.rhand(&["wait", &id, "--timeout", "1"]);
    assert!(
        t.elapsed() < Duration::from_secs(5),
        "wait --timeout 1 took {:?}",
        t.elapsed()
    );
    assert_eq!(
        out.status.code(),
        Some(75),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v = parse_json(&out.stdout, "wait --timeout");
    assert_eq!(v["outcome"], "still_running", "{v}");

    // The run must NOT have been cancelled by the wait timeout.
    std::thread::sleep(Duration::from_millis(500));
    let s = env.status(&id);
    assert_eq!(s["state"], "running", "wait timeout must never cancel: {s}");

    // cleanup
    let _ = env.rhand(&["cancel", &id]);
}

#[test]
fn cancel_hanging_run_kills_child_then_too_late() {
    let env = Env::new();
    env.harness("claude", hang_scenario(60));
    let id = env.detach("claude");
    let s = env.poll_status(&id, Duration::from_secs(10), |s| {
        s["state"] == "running" && s["child_pid"].is_u64()
    });
    let child = s["child_pid"].as_u64().unwrap();
    assert!(
        pid_alive(child),
        "mock child {child} should be alive before cancel"
    );

    let out = env.rhand(&["cancel", &id]);
    assert_ok(&out, "cancel");
    let c = parse_json(&out.stdout, "cancel");
    assert_eq!(c["run_id"], id.as_str(), "{c}");
    assert_eq!(c["outcome"], "cancel_requested", "{c}");
    assert_eq!(c["poll"], format!("rhand wait {id}"), "{c}");
    assert_eq!(c["requested"], true, "{c}");

    let out = env.rhand(&["wait", &id, "--timeout", "15"]);
    let r = unwrap_result(parse_json(&out.stdout, "wait after cancel"));
    assert_eq!(r["status"], "cancelled", "{r}");
    assert_eq!(out.status.code(), Some(130));

    let t = Instant::now();
    while pid_alive(child) && t.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        !pid_alive(child),
        "mock child {child} still alive after cancel settled"
    );

    let out = env.rhand(&["cancel", &id]);
    let c = parse_json(&out.stdout, "cancel after settle");
    assert_eq!(c["outcome"], "too_late", "{c}");
}

#[test]
fn logs_print_events_ndjson() {
    let env = Env::new();
    let id = env.detach("claude");
    let out = env.rhand(&["wait", &id, "--timeout", "20"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout: {}",
        String::from_utf8_lossy(&out.stdout)
    );

    let out = env.rhand(&["logs", &id]);
    assert_ok(&out, "logs");
    let text = String::from_utf8_lossy(&out.stdout);
    let events: Vec<Value> = text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            serde_json::from_str(l).unwrap_or_else(|e| panic!("logs line not JSON ({e}): {l}"))
        })
        .collect();
    assert!(events.len() >= 3, "expected several events, got: {text}");
    assert_eq!(events.first().unwrap()["type"], "run_started", "{text}");
    assert_eq!(events.last().unwrap()["type"], "run_finished", "{text}");
    let seqs: Vec<u64> = events
        .iter()
        .map(|e| e["seq"].as_u64().expect("seq"))
        .collect();
    assert!(
        seqs.windows(2).all(|w| w[1] > w[0]),
        "seq must be monotonic: {seqs:?}"
    );
    assert_eq!(seqs[0], 1, "seq is 1-based");
    assert!(
        events
            .iter()
            .any(|e| e["type"] == "assistant_text" && e["text"] == "hello from mock"),
        "assistant_text event missing: {text}"
    );
    // Native line provenance: some parsed event points at a stdout.native line.
    assert!(
        events.iter().any(|e| e["src"].as_u64().is_some()),
        "no event carries src: {text}"
    );
}

#[test]
fn runs_lists_newest_first_and_prefix_lookup_works() {
    let env = Env::new();
    let a = env.detach("claude");
    // Both mock runs report one fixed native session; the listing test needs no concurrency.
    assert_eq!(
        env.rhand(&["wait", &a, "--timeout", "20"]).status.code(),
        Some(0)
    );
    std::thread::sleep(Duration::from_millis(20)); // distinct ULID ms
    let b = env.detach("claude");
    for id in [&a, &b] {
        let out = env.rhand(&["wait", id, "--timeout", "20"]);
        assert_eq!(out.status.code(), Some(0));
    }

    let out = env.rhand(&["runs", "--limit", "10"]);
    assert_ok(&out, "runs");
    let ids: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            serde_json::from_str::<Value>(l).expect("runs line JSON")["run_id"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    assert_eq!(
        ids,
        vec![b.clone(), a.clone()],
        "runs must list newest first"
    );

    let out = env.rhand(&["runs", "--limit", "1"]);
    assert_eq!(
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|l| !l.trim().is_empty())
            .count(),
        1
    );

    // Unique prefix: shortest prefix of `b` that `a` does not share.
    let n = (1..=b.len()).find(|&n| !a.starts_with(&b[..n])).unwrap();
    let s = env.status(&b[..n]);
    assert_eq!(
        s["run_id"],
        b.as_str(),
        "prefix {} should resolve to {b}: {s}",
        &b[..n]
    );

    // Ambiguous/unknown prefix fails loud (non-zero), never picks one silently.
    let common: String = a
        .chars()
        .zip(b.chars())
        .take_while(|(x, y)| x == y)
        .map(|(x, _)| x)
        .collect();
    if !common.is_empty() {
        let out = env.rhand(&["status", &common]);
        assert!(!out.status.success(), "ambiguous prefix {common} must fail");
    }
    let out = env.rhand(&["status", "ZZZZZZZZ-no-such-run"]);
    assert!(!out.status.success(), "unknown run id must fail");
}

#[test]
fn fanout_two_presets_prints_array_of_results() {
    let env = Env::new();
    let cfg = env.root.join("config.toml");
    std::fs::write(
        &cfg,
        "[presets.a]\nharness = \"claude\"\n\n[presets.b]\nharness = \"codex\"\n",
    )
    .unwrap();
    let mut c = env.cmd();
    c.env_remove("RHAND_NO_USER_CONFIG")
        .env("RHAND_CONFIG", &cfg)
        .args(["run", "--json", "-c", "a", "-c", "b", "say hi"])
        .stdin(std::process::Stdio::null());
    let out = run_bounded(c, Duration::from_secs(30));
    let v = parse_json(&out.stdout, "fan-out");
    let arr = v
        .as_array()
        .unwrap_or_else(|| panic!("fan-out must print a JSON array: {v}"));
    assert_eq!(arr.len(), 2, "{v}");
    let mut by_preset: Vec<(String, String, String)> = arr
        .iter()
        .map(|r| {
            assert_eq!(r["schema"], "rhand.run_result/v1", "{r}");
            (
                r["preset"].as_str().unwrap_or("").to_string(),
                r["harness"]["id"].as_str().unwrap_or("").to_string(),
                r["status"].as_str().unwrap_or("").to_string(),
            )
        })
        .collect();
    by_preset.sort();
    assert_eq!(
        by_preset,
        vec![
            ("a".into(), "claude".into(), "succeeded".into()),
            ("b".into(), "codex".into(), "succeeded".into())
        ],
        "{v}"
    );
    assert_eq!(out.status.code(), Some(0), "all succeeded => exit 0");
}

#[test]
fn fanout_exit_nonzero_when_any_fails() {
    let env = Env::new();
    env.harness(
        "codex",
        json!({"stdout_lines": [], "stderr_lines": ["boom"], "exit_code": 3}),
    );
    let cfg = env.root.join("config.toml");
    std::fs::write(
        &cfg,
        "[presets.a]\nharness = \"claude\"\n\n[presets.b]\nharness = \"codex\"\n",
    )
    .unwrap();
    let mut c = env.cmd();
    c.env_remove("RHAND_NO_USER_CONFIG")
        .env("RHAND_CONFIG", &cfg)
        .args(["run", "--json", "-c", "a", "-c", "b", "say hi"])
        .stdin(std::process::Stdio::null());
    let out = run_bounded(c, Duration::from_secs(30));
    let v = parse_json(&out.stdout, "fan-out");
    assert_eq!(v.as_array().map(|a| a.len()), Some(2), "{v}");
    assert_ne!(out.status.code(), Some(0), "one failed => non-zero exit");
}

/// rhand's own stall notices must not make a silent run look active.
/// `last_event_at` tracks the harness's output (events parsed from a native line);
/// a synthesized "no output for N s (stall)" notice is logged but does not refresh it.
/// The mock is necessary: a real harness cannot be made to go silent on demand.
#[test]
fn stall_notices_do_not_refresh_last_event_at() {
    let env = Env::new();
    env.harness("claude", hang_scenario(20));
    let mut c = env.cmd();
    c.args(["run", "--detach", "--json", "-H", "claude", "say hi"])
        .env("RHAND_STALL_NOTICE_SECS", "1")
        .stdin(std::process::Stdio::null());
    let out = run_bounded(c, Duration::from_secs(30));
    assert_ok(&out, "run --detach");
    let id = parse_json(&out.stdout, "run --detach --json")["run_id"]
        .as_str()
        .expect("run_id")
        .to_string();
    let first = env.poll_status(&id, Duration::from_secs(10), |s| {
        s["state"] == "running" && s["last_event_at"].is_string()
    })["last_event_at"]
        .clone();

    // Wait until at least two stall notices are on disk, then a little longer so a
    // (throttled) state write has happened after them.
    let t = Instant::now();
    loop {
        let logs = env.rhand(&["logs", &id]);
        let stalls = String::from_utf8_lossy(&logs.stdout)
            .lines()
            .filter(|l| l.contains("(stall)"))
            .count();
        if stalls >= 2 {
            break;
        }
        assert!(
            t.elapsed() < Duration::from_secs(10),
            "no stall notices appeared"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
    std::thread::sleep(Duration::from_millis(1500));
    let s = env.status(&id);
    let _ = env.rhand(&["cancel", &id]);
    assert_eq!(s["state"], "running", "{s}");
    assert_eq!(
        s["last_event_at"], first,
        "stall notices refreshed last_event_at; a silent run looks active: {s}"
    );
}
