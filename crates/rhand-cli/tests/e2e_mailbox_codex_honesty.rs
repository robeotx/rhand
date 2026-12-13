//! MBS-H1 regressions (mailbox security verify, 2026-10-23): a held codex run never settles
//! `succeeded` with an earlier turn's answer after later work was claimed. Plus the MBS-M2
//! `-c=key=value` collision spelling, through the CLI.
//!
//! Real `rhand` binary, real supervisor, real journal and real processes. The codex side is a
//! scripted wire peer (`fixtures/codex/mbs_codex_peer.sh`), which is a justified fake: a
//! malformed `turn/start` reply or a native `turn/start` rejection cannot be triggered from the
//! real codex on demand. The peer's lines follow the codex 0.163.0 shapes of the real captures.
//! Ordering uses a file barrier (`ready` / `release`), never a sleep.
//!
//! Test classes: all `real` binary + constructed native peer; 0 replay, 0 mock harness,
//! 0 paid.
//! Explicit MCP opt-in keeps these tests focused on held protocol and flag collisions.

mod common;

use common::TestEnv;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::{Duration, Instant};

fn peer() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/codex/mbs_codex_peer.sh")
}

fn until(what: &str, f: impl Fn() -> bool) {
    let stop = Instant::now() + Duration::from_secs(30);
    while !f() {
        assert!(Instant::now() < stop, "barrier timed out: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn text(o: &Output) -> String {
    format!(
        "exit {:?}\nstdout: {}\nstderr: {}",
        o.status.code(),
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

struct Case {
    env: TestEnv,
    dir: PathBuf,
    case: &'static str,
    mail_envelope: bool,
}

impl Case {
    fn new(case: &'static str) -> Case {
        let env = TestEnv::new();
        let dir = env.path("mbs");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(env.path("codex-home")).unwrap();
        Case {
            env,
            dir,
            case,
            mail_envelope: false,
        }
    }

    fn rhand(&self, args: &[&str]) -> Output {
        let mut c = self.env.rhand_bare();
        c.env("RHAND_CODEX_BIN", peer())
            .env("CODEX_HOME", self.env.path("codex-home"))
            .env("HOME", self.env.path("codex-home"))
            .env("MBS_DIR", &self.dir)
            .env("MBS_CASE", self.case)
            .args(args)
            .output()
            .unwrap()
    }

    fn file(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }
}

struct Settled {
    result: Value,
    wait_exit: Option<i32>,
    message: Value,
}

/// T1 is answered `OLD`; while T1 is held mid-turn by the barrier, message `second` is queued;
/// then T1 completes and the run settles. Returns the run result and the queued message.
fn two_turns(c: &Case) -> Settled {
    second_message(c, "queue")
}

/// As `two_turns`, with `second` sent in `mode`. For `steer`, T1 is released only once the
/// journal records the steer `sent`, so it really is a steer into T1 (not a turn at idle).
fn second_message(c: &Case, mode: &str) -> Settled {
    let mut args = vec!["run"];
    if c.mail_envelope {
        args.push("--mail-envelope");
    }
    args.extend([
        "-H",
        "codex",
        "--mailbox",
        "--detach",
        "--perms",
        "read-only",
        "--allow-mcp",
        "--timeout",
        "20",
        "first",
        "--",
        "--skip-git-repo-check",
    ]);
    let o = c.rhand(&args);
    assert!(o.status.success(), "{}", text(&o));
    let rid = String::from_utf8_lossy(&o.stdout).trim().to_string();
    let _cancel = CancelOnDrop(c, rid.clone());
    until("prompt turn started", || c.file("ready").exists());
    let o = c.rhand(&["send", &rid, "second", "--mode", mode, "--json"]);
    assert!(o.status.success(), "{}", text(&o));
    let mid = serde_json::from_slice::<Value>(&o.stdout).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    if mode == "steer" {
        let journal = c.env.home.join("runs").join(&rid).join("mail.ndjson");
        until("steer recorded sent", || {
            std::fs::read_to_string(&journal)
                .unwrap_or_default()
                .lines()
                .filter_map(|l| serde_json::from_str::<Value>(l).ok())
                .any(|r| r["id"] == mid.as_str() && r["state"] == "sent")
        });
    }
    std::fs::write(c.file("release"), b"").unwrap();
    let o = c.rhand(&["wait", &rid, "--json"]);
    let result: Value = serde_json::from_slice(&o.stdout)
        .unwrap_or_else(|e| panic!("wait --json: {e}: {}", text(&o)));
    let mail = c.rhand(&["inbox", &rid, "--json"]);
    let message = String::from_utf8_lossy(&mail.stdout)
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .find(|m| m["id"] == mid.as_str())
        .unwrap_or_else(|| panic!("message {mid} not in inbox: {}", text(&mail)));
    Settled {
        result,
        wait_exit: o.status.code(),
        message,
    }
}

struct CancelOnDrop<'a>(&'a Case, String);

impl Drop for CancelOnDrop<'_> {
    fn drop(&mut self) {
        let _ = self.0.rhand(&["cancel", &self.1, "--wait", "10"]);
    }
}

fn history(m: &Value) -> Vec<String> {
    m["history"]
        .as_array()
        .map(|h| {
            h.iter()
                .map(|e| e["state"].as_str().unwrap_or("").to_string())
                .collect()
        })
        .unwrap_or_default()
}

fn assert_not_old_success(s: &Settled, label: &str) {
    let r = &s.result;
    assert_ne!(r["status"], "succeeded", "{label}: {r}");
    assert_ne!(
        r["final_text"].as_str(),
        Some("OLD"),
        "{label}: T1's answer leaked into the run outcome: {r}"
    );
    assert_ne!(s.wait_exit, Some(0), "{label}: wait exited 0: {r}");
}

/// MBS-H1 (a): T2's `turn/start` is answered `{"id":N}`, no result and no error. That is not
/// delivery evidence; the run fails typed `protocol_error`; the message is `unknown` (it may or
/// may not have entered the conversation), never `delivered`.
#[test]
fn h1a_turn_start_answered_with_no_result_is_a_protocol_error_not_old_success() {
    for case in ["missing_result", "empty_result"] {
        let c = Case::new(case);
        let s = two_turns(&c);
        assert_not_old_success(&s, case);
        assert_eq!(s.result["status"], "failed", "{case}: {}", s.result);
        assert_eq!(
            s.result["failure"]["class"], "protocol_error",
            "{case}: {}",
            s.result
        );
        let h = history(&s.message);
        assert!(!h.iter().any(|x| x == "delivered"), "{case}: {h:?}");
        assert_eq!(s.message["state"], "unknown", "{case}: {h:?}");
    }
}

/// MBS-H1 (b): T2's `turn/start` is rejected natively, and so is the one retry. The message is
/// proved `failed`; the run must not revive T1's success.
#[test]
fn h1b_rejected_turn_start_and_rejected_retry_settle_unsuccessfully_without_old_text() {
    let c = Case::new("reject_twice");
    let s = two_turns(&c);
    assert_not_old_success(&s, "reject_twice");
    assert_eq!(s.result["status"], "failed", "{}", s.result);
    assert!(
        s.result["failure"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("cannot start turn"),
        "the failure names the native rejection: {}",
        s.result
    );
    assert_eq!(s.message["state"], "failed", "{:?}", history(&s.message));
    assert!(history(&s.message).iter().any(|x| x == "rejected"));
}

/// Positive controls: later work that does start is judged on its own turn.
#[test]
fn h1_controls_a_started_later_turn_succeeds_with_its_own_answer() {
    for case in ["accept", "reject_then_accept"] {
        let c = Case::new(case);
        let s = two_turns(&c);
        assert_eq!(s.result["status"], "succeeded", "{case}: {}", s.result);
        assert_eq!(
            s.result["final_text"].as_str(),
            Some("NEW"),
            "{case}: {}",
            s.result
        );
        assert_eq!(s.wait_exit, Some(0), "{case}");
        assert_eq!(
            s.message["state"],
            "consumed",
            "{case}: {:?}",
            history(&s.message)
        );
    }
}

/// MBD-H1 (delta verify): T2 is accepted, says `T2 PARTIAL` and fails; then T1's completion is
/// repeated. Only the current turn's end counts: the run fails on T2, without its partial text.
#[test]
fn mbd_h1_a_repeated_older_completion_never_replaces_the_current_turns_failure() {
    let c = Case::new("old_completion");
    let s = two_turns(&c);
    assert_not_old_success(&s, "old_completion");
    assert_eq!(s.result["status"], "failed", "{}", s.result);
    assert_eq!(s.result["final_text"], Value::Null, "{}", s.result);
    assert!(
        s.result["failure"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("T2 failed"),
        "judged on T2: {}",
        s.result
    );
}

/// MBD-M1 (delta verify): a steer into T1 answered naming turn t9. Live validation fails the
/// run; settlement (the recovery scan over the native logs) must not record `delivered` either,
/// so the message settles `sent -> unknown`.
#[test]
fn mbd_m1_a_steer_answered_for_another_turn_is_never_delivered_at_settlement() {
    let c = Case::new("wrong_steer_turn");
    let s = second_message(&c, "steer");
    assert_eq!(s.result["status"], "failed", "{}", s.result);
    assert_eq!(
        s.result["failure"]["class"], "protocol_error",
        "{}",
        s.result
    );
    let h = history(&s.message);
    assert!(!h.iter().any(|x| x == "delivered"), "{h:?}");
    assert_eq!(s.message["state"], "unknown", "{h:?}");
    assert!(h.iter().any(|x| x == "sent"), "{h:?}");
}

/// MBE-M1 (second delta verify): the later `turn/start` is answered naming T1, a turn that
/// already started and completed. Live validation refuses it as delivery evidence; settlement
/// (the recovery scan over the persisted native logs) must not record `delivered` either.
#[test]
fn mbe_m1_a_turn_start_reply_reusing_an_old_turn_is_never_delivered_at_settlement() {
    let c = Case::new("reused_start");
    let s = two_turns(&c);
    assert_not_old_success(&s, "reused_start");
    assert_eq!(s.result["status"], "failed", "{}", s.result);
    assert_eq!(
        s.result["failure"]["class"], "protocol_error",
        "{}",
        s.result
    );
    let h = history(&s.message);
    assert!(!h.iter().any(|x| x == "delivered"), "{h:?}");
    assert_eq!(s.message["state"], "unknown", "{h:?}");
}

/// MBS-M2 through the CLI: `-c=key=value` (optional `=` after the short option, accepted by the
/// real codex parser) is refused like `-c key=value`. Refused before spawn; the peer never runs.
#[test]
fn m2_short_option_with_equals_is_refused_as_a_collision() {
    let c = Case::new("accept");
    let root: &Path = &c.dir;
    for (perms, arg) in [
        ("read-only", "-c=approval_policy=\"on-request\""),
        ("workspace-write", "-c=sandbox_mode=\"danger-full-access\""),
    ] {
        let o = c.rhand(&[
            "run",
            "-H",
            "codex",
            "--mailbox",
            "--json",
            "--perms",
            perms,
            "--allow-mcp",
            "hi",
            "--",
            "--skip-git-repo-check",
            arg,
        ]);
        let r: Value = serde_json::from_slice(&o.stdout).unwrap_or(Value::Null);
        assert_eq!(r["status"], "failed", "{arg}: {}", text(&o));
        assert!(
            r["failure"]["message"]
                .as_str()
                .unwrap_or("")
                .contains("set it once"),
            "{arg}: {r}"
        );
        assert!(!root.join("ready").exists(), "{arg}: the peer was spawned");
    }
}

/// Real supervisor/files; a scripted peer is needed to force notifications before an RPC reply.
#[test]
fn r01_buffered_events_and_mail_receipts_cite_original_native_lines() {
    let c = Case::new("early_response");
    let s = two_turns(&c);
    assert_eq!(s.result["status"], "succeeded", "{}", s.result);
    assert_eq!(s.result["final_text"], "NEW");
    assert_eq!(s.message["state"], "consumed", "{}", s.message);
    let dir = c
        .env
        .home
        .join("runs")
        .join(s.result["run_id"].as_str().unwrap());
    let raw: Vec<Value> = std::fs::read_to_string(dir.join("stdout.native"))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let events = common::read_events(&dir);
    let answer = events
        .iter()
        .find(|e| e["type"] == "assistant_text" && e["text"] == "NEW")
        .unwrap();
    let line = answer["src"].as_u64().unwrap() as usize;
    assert_eq!(raw[line - 1]["params"]["item"]["text"], "NEW");
    let terminal = events
        .iter()
        .rev()
        .find(|e| e["type"] == "turn_completed")
        .unwrap();
    let line = terminal["src"].as_u64().unwrap() as usize;
    assert_eq!(raw[line - 1]["method"], "turn/completed");
    assert!(s.result["evidence"]
        .as_str()
        .unwrap()
        .contains(&format!("stdout.native:{line}")));
    let consumed = s.message["history"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["state"] == "consumed")
        .unwrap();
    let evidence = consumed["evidence"].as_str().unwrap();
    let line: usize = evidence
        .split("stdout.native:")
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(raw[line - 1]["params"]["item"]["clientId"], s.message["id"]);
}

// A native stale-steer rejection depends on a race we cannot force on demand in live Codex.
#[test]
fn mail_envelope_codex_stale_steer_retries_identical_bytes() {
    let mut c = Case::new("accept");
    c.mail_envelope = true;
    let settled = second_message(&c, "steer");
    assert_eq!(settled.result["status"], "succeeded", "{}", settled.result);
    let message = &settled.message;
    let id = message["id"].as_str().unwrap();
    let envelope = message["rendered_text"].as_str().unwrap();
    assert!(envelope.starts_with(&format!("[rhand mail {id}: sent via rhand by ")));
    assert!(envelope.ends_with("; not typed by the user]\n\nsecond"));
    assert_eq!(message["text"], "second");
    let dir = c
        .env
        .home
        .join("runs")
        .join(settled.result["run_id"].as_str().unwrap());
    let frames: Vec<Value> = std::fs::read_to_string(dir.join("stdin.native"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|frame| frame["params"]["clientUserMessageId"] == id)
        .collect();
    assert_eq!(frames.len(), 2, "{frames:?}");
    assert_eq!(frames[0]["method"], "turn/steer");
    assert_eq!(frames[1]["method"], "turn/start");
    for frame in frames {
        assert_eq!(frame["params"]["input"][0]["text"], envelope);
    }
    assert_eq!(message["delivered_as"], "turn");
    assert_eq!(
        history(message),
        [
            "pending",
            "reserved",
            "sent",
            "rejected",
            "reserved",
            "sent",
            "delivered",
            "consumed"
        ]
    );
}
