//! Integration E2E: logs --follow on a detached run, sessions across harnesses,
//! the api harness against a local mock HTTP server, muse through rhand-mock.
//! Contract: docs/ARCHITECTURE.md §5.

mod common;

use common::*;
use rhand_core::Status;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;

const SID: &str = "33333333-4444-4555-8666-777777777777";

fn claude_lines(text: &str) -> Vec<String> {
    vec![
        json!({"type":"system","subtype":"init","session_id":SID,"model":"claude-haiku-4-5-20251001","apiKeySource":"none"}).to_string(),
        json!({"type":"assistant","session_id":SID,"message":{"id":"m1","type":"message","role":"assistant",
               "model":"claude-haiku-4-5-20251001","content":[{"type":"text","text":text}]}}).to_string(),
        json!({"type":"result","subtype":"success","is_error":false,"result":text,"session_id":SID,
               "num_turns":1,"duration_ms":5,"usage":{"input_tokens":1,"output_tokens":1}}).to_string(),
    ]
}

fn json_lines(stdout: &[u8]) -> Vec<Value> {
    String::from_utf8_lossy(stdout)
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("not a JSON line ({e}): {l}")))
        .collect()
}

#[test]
fn logs_follow_streams_a_detached_run_until_it_settles() {
    let env = TestEnv::new();
    // Slow lines so `logs --follow` attaches while the run is still going.
    let sc = env.scenario(
        "slow",
        json!({"stdout_lines": claude_lines("followed"), "line_delay_ms": 400}),
    );
    let out = env
        .rhand("claude", &sc)
        .args(["run", "--detach", "--json", "-H", "claude", "hi"])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let id = parse_json(&out.stdout)["run_id"]
        .as_str()
        .expect("run_id")
        .to_string();

    let out = env
        .rhand("claude", &sc)
        .args(["logs", "--follow", &id])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let ev = json_lines(&out.stdout);
    assert_eq!(ev.first().unwrap()["type"], "run_started", "{ev:?}");
    assert_eq!(
        ev.last().unwrap()["type"],
        "run_finished",
        "follow must run to the end: {ev:?}"
    );
    assert!(ev.iter().any(|e| e["type"] == "assistant_text"), "{ev:?}");
    let seqs: Vec<u64> = ev.iter().map(|e| e["seq"].as_u64().expect("seq")).collect();
    assert!(
        seqs.windows(2).all(|w| w[1] == w[0] + 1),
        "seq must be gap-free and ordered: {seqs:?}"
    );
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap().flatten() {
        let (src, dst) = (e.path(), to.join(e.file_name()));
        if src.is_dir() {
            copy_tree(&src, &dst);
        } else {
            std::fs::copy(&src, &dst).unwrap();
        }
    }
}

#[test]
fn sessions_list_merges_claude_codex_and_gemini_stores() {
    let env = TestEnv::new();
    let home = env.path("fakehome");
    copy_tree(
        Path::new(&fixture("claude/sessions")),
        &home.join(".claude/projects/-tmp-rhand-fixture"),
    );
    let day = home.join(".codex/sessions/2026/10/22");
    std::fs::create_dir_all(&day).unwrap();
    std::fs::copy(
        fixture("codex/sessions/rollout-sanitized.jsonl"),
        day.join("rollout-2026-10-22T04-54-05-01a161f5-9010-7622-80f6-61191fad8ba2.jsonl"),
    )
    .unwrap();
    copy_tree(
        Path::new(&fixture("gemini/sessions/tmp")),
        &home.join(".gemini/tmp"),
    );

    let out = env
        .rhand_bare()
        .env("HOME", &home)
        .env_remove("CLAUDE_CONFIG_DIR")
        .env_remove("CODEX_HOME")
        .args(["sessions", "list", "--limit", "0"])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let refs = json_lines(&out.stdout);
    let harnesses: std::collections::BTreeSet<&str> =
        refs.iter().filter_map(|r| r["harness"].as_str()).collect();
    for h in ["claude", "codex", "gemini"] {
        assert!(
            harnesses.contains(h),
            "merged listing missing {h}: {refs:?}"
        );
    }
    // Newest first; untimed last.
    let keys: Vec<Option<&str>> = refs
        .iter()
        .map(|r| r["updated_at"].as_str().or(r["started_at"].as_str()))
        .collect();
    let timed: Vec<&str> = keys.iter().map_while(|k| *k).collect();
    assert!(
        timed.windows(2).all(|w| w[0] >= w[1]),
        "not newest-first: {keys:?}"
    );
    assert!(
        keys[timed.len()..].iter().all(Option::is_none),
        "untimed sessions must sort last: {keys:?}"
    );

    // -H narrows to one store.
    let out = env
        .rhand_bare()
        .env("HOME", &home)
        .env_remove("CODEX_HOME")
        .args(["sessions", "list", "-H", "codex"])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let refs = json_lines(&out.stdout);
    assert_eq!(refs.len(), 1, "{refs:?}");
    assert_eq!(
        refs[0]["native_session_id"],
        "01a161f5-9010-7622-80f6-61191fad8ba2"
    );
}

/// One-shot HTTP server: answers the first request with `body`, sends the raw request back.
fn serve_once(status: &str, body: Value) -> (String, mpsc::Receiver<String>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    let (tx, rx) = mpsc::channel();
    let status = status.to_string();
    std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        let mut r = BufReader::new(s.try_clone().unwrap());
        let mut head = String::new();
        let mut len = 0usize;
        loop {
            let mut line = String::new();
            if r.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                break;
            }
            if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                len = v.trim().parse().unwrap();
            }
            head.push_str(&line);
        }
        let mut b = vec![0; len];
        r.read_exact(&mut b).unwrap();
        let body = body.to_string();
        write!(s, "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        let _ = tx.send(format!("{head}\r\n{}", String::from_utf8_lossy(&b)));
    });
    (base, rx)
}

#[test]
fn api_harness_runs_through_self_child_against_mock_http() {
    let mut env = TestEnv::new();
    env.with_config("[routes.local]\nharness = 'api'\n");
    let (base, rx) = serve_once(
        "200 OK",
        json!({"id":"c1","object":"chat.completion","model":"mock-served-1",
               "choices":[{"index":0,"message":{"role":"assistant","content":"pong"},"finish_reason":"stop"}],
               "usage":{"prompt_tokens":12,"completion_tokens":1,"total_tokens":13}}),
    );
    let secret = "sk-rhand-e2e-SECRET-9f2c";
    let out = env
        .rhand_bare()
        .env("RHAND_API_BASE_URL", &base)
        .env("RHAND_API_KEY", secret)
        .env_remove("RHAND_API_BIN")
        .args([
            "call",
            "--provider",
            "local",
            "-m",
            "mock-model",
            "--json",
            "say pong",
        ])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}\nstdout: {}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );
    let res = parse_result(&out.stdout);
    assert_eq!(res.status, Status::Succeeded);
    assert_eq!(res.harness.id, "api");
    assert_eq!(res.final_text.as_deref(), Some("pong"));
    assert_eq!(res.model.requested.as_deref(), Some("mock-model"));
    assert_eq!(
        res.model.served.as_deref(),
        Some("mock-served-1"),
        "served comes from the response body"
    );
    assert_eq!(res.usage.output_tokens, Some(1));

    let req = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("mock server saw a request");
    assert!(req.starts_with("POST /chat/completions"), "{req}");
    assert!(
        req.to_ascii_lowercase().contains(&format!(
            "authorization: bearer {}",
            secret.to_ascii_lowercase()
        )),
        "{req}"
    );
    assert!(
        req.contains("\"mock-model\"") && req.contains("say pong"),
        "{req}"
    );
    assert!(
        dir_contains(&env.home, secret).is_empty(),
        "API key leaked into the run store"
    );
}

#[test]
fn api_http_401_is_typed_auth_failure() {
    let mut env = TestEnv::new();
    env.with_config("[routes.local]\nharness = 'api'\n");
    let (base, _rx) = serve_once(
        "401 Unauthorized",
        json!({"error":{"message":"Invalid API key","type":"invalid_request_error","code":"invalid_api_key"}}),
    );
    let out = env
        .rhand_bare()
        .env("RHAND_API_BASE_URL", &base)
        .env("RHAND_API_KEY", "sk-bad")
        .args([
            "call",
            "--provider",
            "local",
            "-m",
            "mock-model",
            "--json",
            "x",
        ])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(1),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v = parse_json(&out.stdout);
    assert_eq!(v["status"], "failed", "{v}");
    assert_eq!(v["failure"]["class"], "auth", "{v}");
}

#[test]
fn muse_echo_capture_through_mock_uses_prompt_file() {
    let env = TestEnv::new();
    let rec = env.record_path("muse");
    let sc = env.scenario(
        "muse",
        json!({"stdout_file": fixture("muse/echo-success.ndjson"), "record_to": rec}),
    );
    let out = env
        .rhand("muse", &sc)
        // Fixture replay checks prompt-file translation; real sandbox admission has separate coverage.
        .args(["run", "-H", "muse", "--disable-sandbox", "--json", "say hi"])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let res = parse_result(&out.stdout);
    assert_eq!(res.status, Status::Succeeded);
    assert_eq!(res.harness.id, "muse");
    assert_eq!(res.final_text.as_deref(), Some("echo: say hi"));
    let args = record_args(&read_record(&rec));
    let pf =
        arg_after(&args, "--prompt-file").unwrap_or_else(|| panic!("no --prompt-file in {args:?}"));
    assert_eq!(
        std::fs::read_to_string(pf)
            .expect("prompt file written by the supervisor")
            .trim(),
        "say hi"
    );
    assert!(
        !args.iter().any(|a| a == "say hi"),
        "prompt must not be on argv: {args:?}"
    );
}
