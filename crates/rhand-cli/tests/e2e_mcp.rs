//! E2E: `rhand mcp` over piped stdio (newline-delimited JSON-RPC 2.0), backed by rhand-mock.
//! Contract: docs/ARCHITECTURE.md §5 (`rhand mcp`), rhand-mcp tools.rs/server.rs.

mod common;

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

const SID: &str = "22222222-3333-4444-8555-666666666666";

fn claude_success(text: &str) -> Vec<String> {
    vec![
        json!({"type":"system","subtype":"init","session_id":SID,"model":"claude-haiku-4-5-20251001","apiKeySource":"none"}).to_string(),
        json!({"type":"assistant","session_id":SID,"message":{"id":"m1","type":"message","role":"assistant",
               "model":"claude-haiku-4-5-20251001","content":[{"type":"text","text":text}]}}).to_string(),
        json!({"type":"result","subtype":"success","is_error":false,"result":text,"session_id":SID,
               "num_turns":1,"duration_ms":5,"usage":{"input_tokens":1,"output_tokens":1}}).to_string(),
    ]
}

struct Mcp {
    child: Child,
    stdin: ChildStdin,
    rx: mpsc::Receiver<String>,
    next_id: u64,
}

impl Mcp {
    fn spawn(env: &common::TestEnv) -> Mcp {
        Mcp::spawn_with(
            env,
            json!({"stdout_lines": claude_success("mcp says hi"), "exit_code": 0}),
        )
    }

    fn spawn_with(env: &common::TestEnv, scenario: Value) -> Mcp {
        let sc = env.scenario("mcp-ok", scenario);
        let mut cmd = Command::new(common::rhand_bin());
        for k in common::SCRUBBED_ENV {
            cmd.env_remove(k);
        }
        cmd.current_dir(&env.work)
            .env("RHAND_HOME", &env.home)
            .env("CLAUDE_CONFIG_DIR", env.path(".mock-native-homes/claude"))
            .env("RHAND_NO_USER_CONFIG", "1")
            .env(common::bin_env("claude"), common::mock_bin())
            .env("RHAND_MOCK_SCENARIO", &sc)
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        let mut child = cmd.spawn().expect("spawn rhand mcp");
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Mcp {
            child,
            stdin,
            rx,
            next_id: 1,
        }
    }

    fn send(&mut self, msg: &Value) {
        writeln!(self.stdin, "{msg}").expect("write to rhand mcp");
        self.stdin.flush().unwrap();
    }

    /// Send a request and return its response (skipping any server notifications).
    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}));
        loop {
            let line = self
                .rx
                .recv_timeout(Duration::from_secs(30))
                .unwrap_or_else(|e| panic!("no response to {method} within 30s ({e})"));
            let v: Value = serde_json::from_str(&line)
                .unwrap_or_else(|e| panic!("non-JSON on mcp stdout ({e}): {line}"));
            if v["id"] == json!(id) {
                assert_eq!(v["jsonrpc"], "2.0", "{v}");
                return v;
            }
            assert!(v.get("id").is_none(), "response for an unexpected id: {v}");
        }
    }

    fn initialize(&mut self) -> Value {
        let r = self.request(
            "initialize",
            json!({"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"rhand-e2e","version":"0"}}),
        );
        self.send(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
        r
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn mcp_initialize_list_and_run() {
    let env = common::TestEnv::new();
    let mut m = Mcp::spawn(&env);

    let init = m.initialize();
    assert!(init["result"]["protocolVersion"].is_string(), "{init}");
    assert!(
        init["result"]["capabilities"]["tools"].is_object(),
        "server must advertise tools: {init}"
    );
    assert!(init["result"]["serverInfo"]["name"].is_string(), "{init}");

    let tl = m.request("tools/list", json!({}));
    let names: Vec<&str> = tl["result"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    for want in [
        "rhand_run",
        "rhand_start",
        "rhand_status",
        "rhand_wait",
        "rhand_cancel",
        "rhand_result",
        "rhand_list",
    ] {
        assert!(
            names.contains(&want),
            "tools/list missing {want}: {names:?}"
        );
    }
    for t in tl["result"]["tools"].as_array().unwrap() {
        assert!(
            t["inputSchema"]["type"] == "object",
            "tool {} needs an object inputSchema",
            t["name"]
        );
    }

    let r = m.request(
        "tools/call",
        json!({"name":"rhand_run","arguments":{"prompt":"say hi","harness":"claude","wait_secs":30}}),
    );
    let res = &r["result"];
    assert_eq!(res["isError"], false, "{r}");
    assert_eq!(res["structuredContent"]["status"], "succeeded", "{r}");
    assert_eq!(
        res["structuredContent"]["schema"], "rhand.run_result/v1",
        "{r}"
    );
    // Text content mirrors the structured payload for clients without structuredContent.
    let text = res["content"][0]["text"].as_str().expect("content[0].text");
    let parsed: Value = serde_json::from_str(text).expect("content text is JSON");
    assert_eq!(parsed["status"], "succeeded");

    // The run is real and addressable: rhand_status by the returned id.
    let id = res["structuredContent"]["run_id"]
        .as_str()
        .unwrap()
        .to_string();
    let st = m.request(
        "tools/call",
        json!({"name":"rhand_status","arguments":{"run_id":id}}),
    );
    assert_eq!(st["result"]["isError"], false, "{st}");
    assert_eq!(
        st["result"]["structuredContent"]["state"], "settled",
        "{st}"
    );
}

#[test]
fn mcp_unknown_harness_is_tool_error() {
    let env = common::TestEnv::new();
    let mut m = Mcp::spawn(&env);
    m.initialize();
    let r = m.request(
        "tools/call",
        json!({"name":"rhand_run","arguments":{"prompt":"x","harness":"no-such-harness-zz"}}),
    );
    assert!(
        r.get("error").is_none(),
        "unknown harness is a tool error, not a JSON-RPC error: {r}"
    );
    assert_eq!(r["result"]["isError"], true, "{r}");
    let text = r["result"]["content"][0]["text"].as_str().unwrap_or("");
    assert!(
        text.contains("no-such-harness-zz"),
        "error should name the bad harness: {r}"
    );
}

#[test]
fn mcp_unknown_method_is_jsonrpc_error() {
    let env = common::TestEnv::new();
    let mut m = Mcp::spawn(&env);
    m.initialize();
    let r = m.request("bogus/method", json!({}));
    assert_eq!(r["error"]["code"], -32601, "{r}");
}

/// rhand_start -> rhand_wait (still running, never cancels) -> rhand_cancel -> rhand_wait (cancelled).
#[test]
fn mcp_start_wait_cancel_round_trip() {
    let env = common::TestEnv::new();
    // init only, then hang: no terminal evidence, so the run stays running until cancelled.
    let mut m = Mcp::spawn_with(
        &env,
        json!({"stdout_lines": [claude_success("x")[0].clone()], "hang_secs": 60}),
    );
    m.initialize();

    let st = m.request(
        "tools/call",
        json!({"name":"rhand_start","arguments":{"prompt":"hang","harness":"claude"}}),
    );
    assert_eq!(st["result"]["isError"], false, "{st}");
    let id = st["result"]["structuredContent"]["run_id"]
        .as_str()
        .unwrap_or_else(|| panic!("no run_id: {st}"))
        .to_string();

    let w = m.request(
        "tools/call",
        json!({"name":"rhand_wait","arguments":{"run_id":id,"wait_secs":1}}),
    );
    assert_eq!(w["result"]["isError"], false, "{w}");
    assert_eq!(
        w["result"]["structuredContent"]["outcome"], "still_running",
        "{w}"
    );

    // Cancel can race the supervisor spawning the child; retry briefly until it signals.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let c = m.request(
            "tools/call",
            json!({"name":"rhand_cancel","arguments":{"run_id":id}}),
        );
        assert_eq!(c["result"]["isError"], false, "{c}");
        if c["result"]["structuredContent"]["outcome"] == "cancel_requested" {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "cancel never signalled: {c}"
        );
        std::thread::sleep(Duration::from_millis(200));
    }

    let w = m.request(
        "tools/call",
        json!({"name":"rhand_wait","arguments":{"run_id":id,"wait_secs":20}}),
    );
    let r = &w["result"]["structuredContent"];
    assert_eq!(r["schema"], "rhand.run_result/v1", "{w}");
    assert_eq!(r["status"], "cancelled", "{w}");
    assert_eq!(r["run_id"], id.as_str(), "{w}");
}

#[test]
fn mcp_logs_and_sessions_parity_tools() {
    let env = common::TestEnv::new();
    let mut m = Mcp::spawn(&env);
    m.initialize();
    let r = m.request(
        "tools/call",
        json!({"name":"rhand_run","arguments":{"prompt":"say hi","harness":"claude","wait_secs":30}}),
    );
    let id = r["result"]["structuredContent"]["run_id"]
        .as_str()
        .unwrap()
        .to_string();

    let l = m.request(
        "tools/call",
        json!({"name":"rhand_logs","arguments":{"run_id":id}}),
    );
    let p = &l["result"]["structuredContent"];
    assert_eq!(l["result"]["isError"], false, "{l}");
    assert_eq!(p["settled"], true, "{l}");
    let evs = p["events"].as_array().expect("events");
    assert!(evs.iter().any(|e| e["type"] == "assistant_text"), "{l}");
    let last = p["last_seq"].as_u64().expect("last_seq");
    let l2 = m.request(
        "tools/call",
        json!({"name":"rhand_logs","arguments":{"run_id":id,"after_seq":last}}),
    );
    assert_eq!(
        l2["result"]["structuredContent"]["events"],
        json!([]),
        "{l2}"
    );

    // Bad action fails as a tool error that names the valid ones.
    let s = m.request(
        "tools/call",
        json!({"name":"rhand_sessions","arguments":{"action":"nope","harness":"claude"}}),
    );
    assert_eq!(s["result"]["isError"], true, "{s}");
    assert!(
        s["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("list or show"),
        "{s}"
    );
}

#[test]
fn mcp_run_accepts_watchdogs_billing_and_returns_config_warnings() {
    let env = common::TestEnv::new();
    let mut m = Mcp::spawn_with(&env, json!({"hang_secs": 20, "exit_code": 0}));
    m.initialize();

    // first_event_timeout_secs reaches the run: a silent harness is killed as failed/timeout first_event.
    let r = m.request(
        "tools/call",
        json!({"name":"rhand_run","arguments":{"prompt":"hi","harness":"claude","first_event_timeout_secs":1,
               "idle_timeout_secs":30,"wait_secs":20}}),
    );
    let res = &r["result"]["structuredContent"];
    assert_eq!(res["failure"]["class"], "timeout", "{res}");
    assert_eq!(res["failure"]["native_code"], "first_event", "{res}");

    // Config warnings come back in `warnings` (rhand_start has no RunResult of its own).
    let r = m.request(
        "tools/call",
        json!({"name":"rhand_start","arguments":{"prompt":"hi","harness":"claude","model":"haiku","effort":"low",
               "require_billing":"subscription","first_event_timeout_secs":1}}),
    );
    let res = &r["result"]["structuredContent"];
    assert!(res["run_id"].is_string(), "{res}");
    let warned = res["warnings"]
        .as_array()
        .is_some_and(|w| w.iter().any(|w| w.as_str().unwrap_or("").contains("haiku")));
    assert!(warned, "config warning missing from rhand_start: {res}");

    // Bad values fail loud as tool errors.
    let r = m.request(
        "tools/call",
        json!({"name":"rhand_start","arguments":{"prompt":"hi","require_billing":"free"}}),
    );
    assert_eq!(r["result"]["isError"], true, "{r}");
    let r = m.request(
        "tools/call",
        json!({"name":"rhand_start","arguments":{"prompt":"hi","idle_timeout_secs":0}}),
    );
    assert_eq!(r["result"]["isError"], true, "{r}");
}
