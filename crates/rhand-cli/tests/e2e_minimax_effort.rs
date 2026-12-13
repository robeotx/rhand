//! Real-binary, no-network, no-key wire-capture E2E tests for MiniMax-M4 effort policy
//! on both `minimax-in-claude` (real `claude` CLI) and `call --provider minimax` (real `rhand __api`).

use serde_json::Value;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::Command;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};

#[derive(Debug, Clone)]
struct CapturedRequest {
    request_line: String,
    headers: HashMap<String, String>,
    body: Value,
}

struct CaptureServer {
    base: String,
    captured: Arc<Mutex<Vec<CapturedRequest>>>,
    stop: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

fn read_chunked_body<R: BufRead>(reader: &mut R) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let mut size_line = String::new();
        if reader.read_line(&mut size_line).unwrap_or(0) == 0 {
            break;
        }
        let hex = size_line.trim().split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(hex, 16).unwrap_or(0);
        if size == 0 {
            // Drain trailer lines up to empty line.
            loop {
                let mut trailer = String::new();
                if reader.read_line(&mut trailer).unwrap_or(0) == 0 || trailer.trim().is_empty() {
                    break;
                }
            }
            break;
        }
        let mut chunk = vec![0u8; size];
        if reader.read_exact(&mut chunk).is_err() {
            break;
        }
        out.extend_from_slice(&chunk);
        let mut crlf = [0u8; 2];
        let _ = reader.read_exact(&mut crlf);
    }
    out
}

impl CaptureServer {
    fn start() -> Self {
        let socket = TcpListener::bind("127.0.0.1:0").unwrap();
        socket.set_nonblocking(true).unwrap();
        let base = format!("http://{}", socket.local_addr().unwrap());
        let captured = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (cap_ref, done) = (captured.clone(), stop.clone());
        let worker = std::thread::spawn(move || {
            let err_body = r#"{"type":"error","error":{"type":"invalid_request_error","message":"local wire capture stop"}}"#;
            while !done.load(Ordering::SeqCst) {
                let (mut stream, _) = match socket.accept() {
                    Ok(pair) => pair,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                        continue;
                    }
                    Err(e) => panic!("accept failed: {e}"),
                };
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(10)));
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request_line = String::new();
                if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut headers = HashMap::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let trimmed = line.trim_end();
                    if trimmed.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = trimmed.split_once(':') {
                        headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                    }
                }
                let is_chunked = headers
                    .get("transfer-encoding")
                    .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
                let raw_body = if is_chunked {
                    read_chunked_body(&mut reader)
                } else {
                    let len: usize = headers
                        .get("content-length")
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(0);
                    let mut buf = vec![0u8; len];
                    if len > 0 {
                        let _ = reader.read_exact(&mut buf);
                    }
                    buf
                };
                let body = serde_json::from_slice::<Value>(&raw_body).unwrap_or(Value::Null);
                cap_ref.lock().unwrap().push(CapturedRequest {
                    request_line: request_line.trim().to_string(),
                    headers,
                    body,
                });
                let resp = format!(
                    "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    err_body.len(),
                    err_body
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });
        Self {
            base,
            captured,
            stop,
            worker: Some(worker),
        }
    }

    fn take(&self) -> Vec<CapturedRequest> {
        std::mem::take(&mut *self.captured.lock().unwrap())
    }
}

impl Drop for CaptureServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn rhand_cmd(root: &Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_rhand"));
    c.env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", root.join("home"))
        .env("RHAND_HOME", root.join("store"))
        .env("RHAND_NO_USER_CONFIG", "1")
        .current_dir(root);
    c
}

fn messages_request(reqs: &[CapturedRequest]) -> &CapturedRequest {
    reqs.iter()
        .find(|r| {
            r.request_line.starts_with("POST /v1/messages")
                && !r.request_line.starts_with("POST /v1/messages/count_tokens")
                && r.body.get("model").is_some()
        })
        .unwrap_or_else(|| panic!("no POST /v1/messages request captured; saw: {reqs:#?}"))
}

#[test]
fn minimax_in_claude_wire_capture_sends_effort_and_unsets_ambient_level() {
    match Command::new("claude").arg("--version").output() {
        Ok(out) if out.status.success() => {}
        Ok(out) => {
            eprintln!(
                "minimax_in_claude wire capture skipped: claude --version exited {:?} ({})",
                out.status.code(),
                String::from_utf8_lossy(&out.stderr).trim()
            );
            return;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("minimax_in_claude wire capture skipped: claude CLI not found on PATH");
            return;
        }
        Err(e) => panic!("failed to probe claude --version: {e}"),
    }

    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join("home")).unwrap();
    let server = CaptureServer::start();

    // 1. With `-e low` and ambient `CLAUDE_CODE_EFFORT_LEVEL=max`:
    //    `minimax-in-claude` unsets CLAUDE_CODE_EFFORT_LEVEL and sets CLAUDE_CODE_ALWAYS_ENABLE_EFFORT=1.
    let out = rhand_cmd(tmp.path())
        .env("MINIMAX_API_KEY", "dummy")
        .env("CLAUDE_CODE_EFFORT_LEVEL", "max")
        .args([
            "run",
            "--route",
            "minimax-in-claude",
            "-m",
            "minimax",
            "-e",
            "low",
            "--env",
            &format!("ANTHROPIC_BASE_URL={}", server.base),
            "--json",
            "--timeout",
            "30",
            "Reply OK",
        ])
        .output()
        .unwrap();
    let res_low: Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("invalid json ({e}): {out:?}"));
    let captured_low = server.take();
    let req_low = messages_request(&captured_low);
    assert_eq!(req_low.body["model"], "MiniMax-M4", "{:?}", req_low.body);
    assert_eq!(
        req_low.body["output_config"]["effort"], "low",
        "expected output_config.effort=low (ambient max must be unset): {:?}",
        req_low.body
    );
    assert_eq!(res_low["route"]["declared_billing"], "coding_plan");
    assert_eq!(
        req_low.headers.get("authorization").map(String::as_str),
        Some("Bearer dummy")
    );
    assert_eq!(req_low.headers.get("x-api-key"), None);
    eprintln!(
        "CAPTURE claude -e low: line={:?} model={} max_tokens={} output_config={} thinking={} auth_header=authorization",
        req_low.request_line,
        req_low.body["model"],
        req_low.body["max_tokens"],
        req_low.body["output_config"],
        req_low.body["thinking"],
    );

    // 2. Without `-e` and with ambient `CLAUDE_CODE_EFFORT_LEVEL=max`:
    //    alias default_effort = "medium" applies and reaches the wire.
    let out = rhand_cmd(tmp.path())
        .env("MINIMAX_API_KEY", "dummy")
        .env("CLAUDE_CODE_EFFORT_LEVEL", "max")
        .args([
            "run",
            "--route",
            "minimax-in-claude",
            "-m",
            "minimax",
            "--env",
            &format!("ANTHROPIC_BASE_URL={}", server.base),
            "--json",
            "--timeout",
            "30",
            "Reply OK",
        ])
        .output()
        .unwrap();
    let _res_default: Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("invalid json ({e}): {out:?}"));
    let captured_default = server.take();
    let req_default = messages_request(&captured_default);
    assert_eq!(
        req_default.body["model"], "MiniMax-M4",
        "{:?}",
        req_default.body
    );
    assert_eq!(
        req_default.body["output_config"]["effort"], "medium",
        "expected alias default output_config.effort=medium: {:?}",
        req_default.body
    );
    eprintln!(
        "CAPTURE claude default: line={:?} model={} max_tokens={} output_config={} thinking={}",
        req_default.request_line,
        req_default.body["model"],
        req_default.body["max_tokens"],
        req_default.body["output_config"],
        req_default.body["thinking"],
    );

    // 3. Control without `CLAUDE_CODE_EFFORT_LEVEL` in `env_unset` (and without
    //    `CLAUDE_CODE_ALWAYS_ENABLE_EFFORT`): proves ambient `CLAUDE_CODE_EFFORT_LEVEL=max`
    //    overrides `--effort low` when not stripped by the route.
    let ctrl_cfg = tmp.path().join("no-effort-unset.toml");
    std::fs::write(
        &ctrl_cfg,
        format!(
            r#"[routes.mm-ctrl]
harness = "claude"
billing = "coding_plan"
env_unset = ["ANTHROPIC_API_KEY"]
[routes.mm-ctrl.env]
ANTHROPIC_BASE_URL = "{}"
ANTHROPIC_AUTH_TOKEN = "${{MINIMAX_API_KEY}}"
"#,
            server.base
        ),
    )
    .unwrap();
    let out = rhand_cmd(tmp.path())
        .env_remove("RHAND_NO_USER_CONFIG")
        .env("RHAND_CONFIG", &ctrl_cfg)
        .env("MINIMAX_API_KEY", "dummy")
        .env("CLAUDE_CODE_EFFORT_LEVEL", "max")
        .args([
            "run",
            "-H",
            "claude",
            "--route",
            "mm-ctrl",
            "-m",
            "MiniMax-M4[1m]",
            "-e",
            "low",
            "--json",
            "--timeout",
            "30",
            "Reply OK",
        ])
        .output()
        .unwrap();
    let _res_ctrl: Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("invalid json ({e}): {out:?}"));
    let captured_ctrl = server.take();
    let req_ctrl = messages_request(&captured_ctrl);
    assert_eq!(req_ctrl.body["model"], "MiniMax-M4");
    assert_eq!(
        req_ctrl.body["output_config"]["effort"], "max",
        "ambient CLAUDE_CODE_EFFORT_LEVEL=max overrides --effort low when not unset: {:?}",
        req_ctrl.body["output_config"]
    );
    eprintln!(
        "CAPTURE claude control (ambient max, not unset): model={} output_config={}",
        req_ctrl.body["model"], req_ctrl.body["output_config"]
    );
}

#[test]
fn minimax_api_wire_capture_sends_effort_max_tokens_and_x_api_key() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join("home")).unwrap();
    let server = CaptureServer::start();
    // Keep every field of the shipped provider except its destination.
    let config = tmp.path().join("config.toml");
    let mut builtin = rhand_config::Config::builtin();
    builtin
        .routes
        .get_mut("minimax")
        .unwrap()
        .env
        .insert("RHAND_API_BASE_URL".into(), server.base.clone());
    let overlay = rhand_config::Config {
        routes: [("minimax".into(), builtin.routes.remove("minimax").unwrap())].into(),
        ..rhand_config::Config::default()
    };
    std::fs::write(&config, toml::to_string(&overlay).unwrap()).unwrap();

    // 1. Default effort (no `-e`) -> medium, max_tokens=32000, x-api-key header, coding_plan declared
    let out = rhand_cmd(tmp.path())
        .env_remove("RHAND_NO_USER_CONFIG")
        .env("RHAND_CONFIG", &config)
        .env("MINIMAX_API_KEY", "dummy")
        .args([
            "call",
            "--provider",
            "minimax",
            "--json",
            "--timeout",
            "15",
            "Reply OK",
        ])
        .output()
        .unwrap();
    let res_default: Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("invalid json ({e}): {out:?}"));
    let captured_default = server.take();
    let req_default = messages_request(&captured_default);
    assert_eq!(req_default.request_line, "POST /v1/messages HTTP/1.1");
    assert_eq!(req_default.body["model"], "MiniMax-M4");
    assert_eq!(req_default.body["max_tokens"], 32000);
    assert_eq!(req_default.body["output_config"]["effort"], "medium");
    assert_eq!(
        req_default.headers.get("x-api-key").map(String::as_str),
        Some("dummy")
    );
    assert_eq!(
        req_default.headers.get("authorization"),
        None,
        "api harness anthropic wire sends x-api-key only"
    );
    assert_eq!(
        req_default
            .headers
            .get("anthropic-version")
            .map(String::as_str),
        Some("2023-06-01")
    );
    assert_eq!(res_default["route"]["declared_billing"], "coding_plan");
    assert_eq!(res_default["route"]["effective_billing"], "coding_plan");
    assert_eq!(res_default["route"]["billing_basis"], "declared");
    assert_eq!(
        res_default["route"]["evidence"],
        "api key from RHAND_API_KEY"
    );
    assert!(
        !res_default["warnings"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|w| w.as_str().unwrap_or("").contains("CONTRADICTION")),
        "unexpected billing contradiction: {res_default}"
    );
    eprintln!(
        "CAPTURE minimax provider default: body={} auth_header=x-api-key",
        req_default.body
    );

    // 2. Explicit `-e low` -> low
    let out = rhand_cmd(tmp.path())
        .env_remove("RHAND_NO_USER_CONFIG")
        .env("RHAND_CONFIG", &config)
        .env("MINIMAX_API_KEY", "dummy")
        .args([
            "call",
            "--provider",
            "minimax",
            "-e",
            "low",
            "--json",
            "--timeout",
            "15",
            "Reply OK",
        ])
        .output()
        .unwrap();
    let _res_low: Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("invalid json ({e}): {out:?}"));
    let captured_low = server.take();
    let req_low = messages_request(&captured_low);
    assert_eq!(req_low.body["model"], "MiniMax-M4");
    assert_eq!(req_low.body["max_tokens"], 32000);
    assert_eq!(req_low.body["output_config"]["effort"], "low");
    assert_eq!(
        req_low.headers.get("x-api-key").map(String::as_str),
        Some("dummy")
    );
    eprintln!(
        "CAPTURE minimax provider -e low: body={} auth_header=x-api-key",
        req_low.body
    );
}
