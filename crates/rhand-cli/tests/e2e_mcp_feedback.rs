//! Real rhand MCP stdio, CLI and filesystem; no harness mocks or model calls.
mod common;

use common::{parse_json, TestEnv};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

struct Mcp {
    child: Child,
    stdin: ChildStdin,
    rx: mpsc::Receiver<String>,
    next_id: u64,
}

impl Mcp {
    fn spawn(env: &TestEnv, invoker: Option<&str>) -> Self {
        let mut cmd = Command::new(common::rhand_bin());
        for (key, _) in std::env::vars_os() {
            let name = key.to_string_lossy();
            if name.starts_with("RHAND_")
                || name.starts_with("CODEX_")
                || matches!(
                    name.as_ref(),
                    "CLAUDECODE" | "CLAUDE_CODE_ENTRYPOINT" | "GEMINI_CLI"
                )
            {
                cmd.env_remove(key);
            }
        }
        if let Some(invoker) = invoker {
            cmd.env("RHAND_INVOKER", invoker);
        }
        let mut child = cmd
            .current_dir(&env.work)
            .env("RHAND_HOME", &env.home)
            .env("RHAND_NO_USER_CONFIG", "1")
            .args(["mcp", "--local-feedback"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                if tx.send(line.unwrap()).is_err() {
                    break;
                }
            }
        });
        let mut mcp = Self {
            child,
            stdin,
            rx,
            next_id: 1,
        };
        mcp.request(
            "initialize",
            json!({
                "protocolVersion":"2025-06-18", "capabilities":{},
                "clientInfo":{"name":"feedback-e2e", "version":"1"}
            }),
        );
        mcp
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        writeln!(
            self.stdin,
            "{}",
            json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params})
        )
        .unwrap();
        self.stdin.flush().unwrap();
        let line = self
            .rx
            .recv_timeout(Duration::from_secs(30))
            .expect("MCP response within 30s");
        let response: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(response["id"], id, "{response}");
        response["result"].clone()
    }

    fn call(&mut self, name: &str, arguments: Value) -> Value {
        self.request("tools/call", json!({"name":name, "arguments":arguments}))
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn default_server_neither_lists_nor_calls_local_feedback() {
    let env = TestEnv::new();
    let input = [
        json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"rhand_feedback","arguments":{"text":"test"}}}),
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"rhand_feedback_list","arguments":{}}}),
    ].map(|msg| format!("{msg}\n")).concat();
    let out = env
        .rhand_bare()
        .arg("mcp")
        .write_stdin(input)
        .output()
        .unwrap();
    assert!(out.status.success());
    let mut replies: Vec<Value> = serde_json::Deserializer::from_slice(&out.stdout)
        .into_iter()
        .collect::<Result<_, _>>()
        .unwrap();
    replies.sort_by_key(|v| v["id"].as_u64());
    assert_eq!(replies.len(), 3);
    let tools = replies[0]["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 14);
    assert!(!tools
        .iter()
        .any(|t| t["name"].as_str().unwrap().starts_with("rhand_feedback")));
    for reply in &replies[1..] {
        assert!(reply["error"]["message"]
            .as_str()
            .unwrap()
            .contains("unknown tool"));
    }
    assert!(!env.home.join("feedback.jsonl").exists());
}

#[test]
fn mcp_feedback_round_trips_through_both_frontends() {
    let mut env = TestEnv::new();
    env.with_config("[harnesses.shell]\nbin='/bin/sh'\nargs=['-c', '{prompt}']\nprompt='arg'\noutput='text'\nsuccess='exit_code'\n");
    let run = env
        .rhand_bare()
        .args(["run", "-H", "shell", "--json", "printf ok"])
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    let run = parse_json(&run.stdout);
    let run_id = run["run_id"].as_str().unwrap();
    let mut mcp = Mcp::spawn(&env, Some("agent"));
    let tools = mcp.request("tools/list", json!({}));
    assert_eq!(tools["tools"].as_array().unwrap().len(), 16);
    for name in ["rhand_feedback", "rhand_feedback_list"] {
        assert!(tools["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == name));
    }
    let sent = mcp.call("rhand_feedback", json!({
        "kind":"friction", "text":"I needed a workaround\nwhen listing runs", "command":"rhand_list",
        "run_id": &run_id[..20]
    }));
    assert_eq!(sent["isError"], false, "{sent}");
    let record = &sent["structuredContent"];
    assert_eq!(record["schema"], "rhand.feedback/v1");
    assert_eq!(record["kind"], "friction");
    assert_eq!(record["text"], "I needed a workaround\nwhen listing runs");
    assert_eq!(record["command"], "rhand_list");
    assert_eq!(record["run_id"], run_id);
    assert_eq!(record["cwd"], env.work.to_str().unwrap());
    assert_eq!(record["invoker"]["kind"], "agent");
    let evidence = record["invoker"]["evidence"].as_array().unwrap();
    assert!(evidence
        .iter()
        .any(|e| e == "MCP server launcher at startup: RHAND_INVOKER=agent"));
    assert!(evidence.iter().any(|e| e == "submitted via MCP"));
    assert!(evidence.iter().any(|e| e
        .as_str()
        .is_some_and(|s| s.contains("clientInfo (self-reported)") && s.contains("feedback-e2e"))));
    let version = env.rhand_bare().arg("--version").output().unwrap();
    assert_eq!(
        record["rhand_version"],
        String::from_utf8_lossy(&version.stdout).trim()
    );
    let listed = mcp.call("rhand_feedback_list", json!({}));
    assert_eq!(listed["isError"], false, "{listed}");
    assert_eq!(listed["structuredContent"], json!([record]));
    let cli = env
        .rhand_bare()
        .args(["feedback", "list", "--json"])
        .output()
        .unwrap();
    assert!(cli.status.success());
    assert_eq!(parse_json(&cli.stdout), listed["structuredContent"]);

    // The same journal also admits CLI writes and lists them newest first via MCP.
    env.rhand_bare()
        .args(["feedback", "from CLI"])
        .assert()
        .success();
    let listed = mcp.call("rhand_feedback_list", json!({"limit":1}));
    assert_eq!(listed["structuredContent"].as_array().unwrap().len(), 1);
    assert_eq!(listed["structuredContent"][0]["text"], "from CLI");
}

#[test]
fn mcp_file_uses_server_cwd_and_does_not_infer_agent_from_client_name() {
    let env = TestEnv::new();
    env.write("work/report.md", "abc");
    let mut mcp = Mcp::spawn(&env, None);
    let sent = mcp.call("rhand_feedback", json!({"file":"report.md"}));
    assert_eq!(sent["isError"], false, "{sent}");
    let record = &sent["structuredContent"];
    assert_eq!(record["kind"], "other");
    assert_eq!(
        record["file"]["path"],
        env.work.join("report.md").to_str().unwrap()
    );
    assert_eq!(record["file"]["bytes"], 3);
    assert_eq!(
        record["file"]["sha256"],
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert!(record.get("text").is_none());
    assert_eq!(record["invoker"]["kind"], "unknown");
    // Explicit MCP text must neither autodetect a file nor consume protocol stdin.
    for text in ["report.md", "-"] {
        let sent = mcp.call("rhand_feedback", json!({"text":text}));
        assert_eq!(sent["isError"], false, "{sent}");
        assert_eq!(sent["structuredContent"]["text"], text);
        assert!(sent["structuredContent"].get("file").is_none());
    }
    let empty = mcp.call("rhand_feedback_list", json!({"limit":0}));
    assert_eq!(empty["structuredContent"], json!([]));
}

#[test]
fn mcp_feedback_scopes_human_launcher_separately_from_the_submitter() {
    let env = TestEnv::new();
    let mut mcp = Mcp::spawn(&env, Some("human"));
    let sent = mcp.call(
        "rhand_feedback",
        json!({"text":"submitted by an MCP client"}),
    );
    assert_eq!(sent["isError"], false, "{sent}");
    let invoker = &sent["structuredContent"]["invoker"];
    assert_eq!(invoker["kind"], "human");
    let evidence = invoker["evidence"].as_array().unwrap();
    assert!(evidence
        .iter()
        .any(|e| e == "MCP server launcher at startup: RHAND_INVOKER=human"));
    assert!(evidence.iter().any(|e| e
        == "invoker.kind describes the MCP server launcher; feedback submitter kind is unknown"));
    assert!(evidence.iter().any(|e| e == "submitted via MCP"));
    assert!(evidence.iter().any(|e| e
        .as_str()
        .is_some_and(|s| s.starts_with("MCP clientInfo (self-reported):"))));
}

#[test]
fn cli_feedback_matches_pre_refactor_journal_bytes_and_field_order() {
    // Captured from the real CLI at dbdb47cd58 before extraction; only per-run values normalized.
    const BEFORE_REFACTOR: &str = concat!(
        r#"{"schema":"rhand.feedback/v1","id":"<id>","at":"<at>","kind":"friction","text":"record compatibility","command":"rhand runs","run_id":"<run_id>","rhand_version":"<rhand_version>","cwd":"<cwd>","invoker":{"kind":"agent","evidence":["RHAND_INVOKER=agent"]},"rhand_run_id":"caller","rhand_parent_run_id":"grandparent"}"#,
        "\n"
    );
    let mut env = TestEnv::new();
    env.with_config("[harnesses.shell]\nbin='/bin/sh'\nargs=['-c', '{prompt}']\nprompt='arg'\noutput='text'\nsuccess='exit_code'\n");
    let run = env
        .rhand_bare()
        .args(["run", "-H", "shell", "--json", "printf ok"])
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    let run = parse_json(&run.stdout);
    let run_id = run["run_id"].as_str().unwrap();
    let saved = env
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
            "--run",
            run_id,
            "--json",
            "record compatibility",
        ])
        .output()
        .unwrap();
    assert!(
        saved.status.success(),
        "{}",
        String::from_utf8_lossy(&saved.stderr)
    );
    let record = parse_json(&saved.stdout);
    let mut line = std::fs::read_to_string(env.home.join("feedback.jsonl")).unwrap();
    // Replace scalar values in the raw bytes, never deserialize/re-serialize the journal's object.
    for key in ["id", "at", "run_id", "rhand_version", "cwd"] {
        line = line.replace(
            &format!("\"{key}\":{}", serde_json::to_string(&record[key]).unwrap()),
            &format!("\"{key}\":\"<{key}>\""),
        );
    }
    assert_eq!(line.as_bytes(), BEFORE_REFACTOR.as_bytes());
}

#[test]
fn mcp_refuses_missing_file_and_invalid_inputs_without_writing() {
    let env = TestEnv::new();
    let mut mcp = Mcp::spawn(&env, None);
    let empty = mcp.call("rhand_feedback_list", json!({}));
    assert_eq!(empty["structuredContent"], json!([]));
    for (arguments, message) in [
        (json!({"file":"absent.md"}), "not found:"),
        (json!({"file":"."}), "regular file"),
        (json!({"text":"  "}), "empty"),
        (json!({}), "exactly one"),
        (json!({"text":"report", "file":"absent.md"}), "exactly one"),
        (json!({"kind":"wrong", "text":"report"}), "kind"),
        (json!({"text":"report", "run_id":"MISSING"}), "rhand runs"),
        (json!({"text":"report", "run_id":" "}), "run_id"),
        (json!({"text":3}), "string"),
        (json!({"text":"report", "unknown":true}), "unknown argument"),
    ] {
        let response = mcp.call("rhand_feedback", arguments.clone());
        assert_eq!(response["isError"], true, "{arguments}: {response}");
        let error = response["structuredContent"]["error"].as_str().unwrap();
        assert!(error.contains(message), "{arguments}: {error}");
        if arguments.get("file") == Some(&json!("absent.md")) && arguments.get("text").is_none() {
            assert!(
                error.contains("server's cwd") && error.contains("text"),
                "{error}"
            );
        }
    }
    assert!(!env.home.join("feedback.jsonl").exists());
}
