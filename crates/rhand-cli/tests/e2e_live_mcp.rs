//! Live MCP rows: real stdio server, native Claude client, and real harnesses.
//! RHAND_LIVE=1 cargo test -p rhand-cli --test e2e_live_mcp -- --ignored --test-threads=1

mod common;

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

fn live_env(row: &str) -> common::TestEnv {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.tmp/live-captures/mcp");
    fs::create_dir_all(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    let mut dir = tempfile::Builder::new()
        .prefix(row)
        .tempdir_in(root)
        .unwrap();
    // Keep native output and transcripts for diagnosis, including on assertion failure.
    dir.disable_cleanup(true);
    let home = dir.path().join("home");
    let work = dir.path().join("work");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&work).unwrap();
    let mut env = common::TestEnv {
        dir,
        home,
        work,
        config: None,
        live_work: None,
    };
    env.use_codex_live_cwd();
    env
}

fn clean_env(cmd: &mut Command, env: &common::TestEnv) {
    for key in common::SCRUBBED_ENV {
        cmd.env_remove(key);
    }
    for (key, _) in std::env::vars_os() {
        if key.to_str().is_some_and(|k| {
            k.starts_with("RHAND_")
                || matches!(k, "CLAUDECODE" | "CLAUDE_CODE_ENTRYPOINT" | "GEMINI_CLI")
                || (k.starts_with("CODEX_") && (k.contains("THREAD") || k.contains("SANDBOX")))
        }) {
            cmd.env_remove(key);
        }
    }
    cmd.current_dir(&env.work)
        .env("RHAND_HOME", &env.home)
        .env("RHAND_NO_USER_CONFIG", "1")
        .env("RHAND_CODEX_BIN", common::codex_without_memories());
}

fn evidence_file(path: &Path) -> File {
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap_or_else(|e| panic!("{}: {e}", path.display())))
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn run_dirs(home: &Path) -> Vec<PathBuf> {
    match fs::read_dir(home.join("runs")) {
        Ok(entries) => entries
            .map(|e| e.unwrap().path())
            .filter(|p| p.is_dir())
            .collect(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => panic!("read runs in {}: {e}", home.display()),
    }
}

// A response can time out before we learn its run id; discover those runs on unwind too.
struct RunsCleanup(PathBuf);

impl Drop for RunsCleanup {
    fn drop(&mut self) {
        if let Ok(entries) = fs::read_dir(self.0.join("runs")) {
            for entry in entries.flatten() {
                if entry.path().is_dir() {
                    let _reaper = common::Reaper::new(&entry.file_name().to_string_lossy());
                }
            }
        }
    }
}

struct RowReport {
    row: &'static str,
    test: &'static str,
    start: Instant,
    calls: u64,
    exercised: bool,
    positive_control: usize,
    results: Vec<Value>,
    evidence: PathBuf,
}

impl RowReport {
    fn new(row: &'static str, test: &'static str, env: &common::TestEnv) -> Self {
        Self {
            row,
            test,
            start: Instant::now(),
            calls: 0,
            exercised: false,
            positive_control: 0,
            results: Vec::new(),
            evidence: env.dir.path().to_path_buf(),
        }
    }

    fn result(&mut self, result: &Value) {
        self.results
            .push(json!({"run_id":result["run_id"], "status":result["status"],
            "failure_class":result["failure"]["class"], "served":result["model"]["served"],
            "run_dir":result["run_dir"]}));
    }
}

impl Drop for RowReport {
    fn drop(&mut self) {
        common::live_report(
            self.row,
            json!({"test":self.test, "secs":self.start.elapsed().as_secs_f64(),
            "status":if std::thread::panicking() {"failed"} else {"succeeded"},
            "failure_class":self.results.iter().find_map(|r| r["failure_class"].as_str()),
            "served":self.results.iter().filter_map(|r| r["served"].as_str()).collect::<Vec<_>>(),
            "calls":self.calls, "exercised":self.exercised, "positive_control":self.positive_control,
            "notes":{"evidence":self.evidence, "results":self.results}}),
        );
    }
}

struct Mcp {
    child: Child,
    stdin: ChildStdin,
    rx: mpsc::Receiver<String>,
    next_id: u64,
    transcript: File,
    reapers: BTreeMap<String, common::Reaper>,
}

impl Mcp {
    fn spawn(env: &common::TestEnv, name: &str, ceiling: Option<&str>) -> Self {
        let mut cmd = Command::new(common::rhand_bin());
        clean_env(&mut cmd, env);
        cmd.arg("mcp");
        if let Some(ceiling) = ceiling {
            cmd.args(["--max-perms", ceiling]);
        }
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(evidence_file(&env.path(&format!("{name}.stderr"))))
            .spawn()
            .expect("spawn real rhand MCP server");
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                if tx.send(line.expect("read MCP stdout")).is_err() {
                    break;
                }
            }
        });
        let mut m = Self {
            child,
            stdin,
            rx,
            next_id: 1,
            transcript: evidence_file(&env.path(&format!("{name}.ndjson"))),
            reapers: BTreeMap::new(),
        };
        let init = m.request(
            "initialize",
            json!({"protocolVersion":"2025-06-18","capabilities":{},
            "clientInfo":{"name":"rhand-live-mcp", "version":"0"}}),
            30,
        );
        assert!(
            init["result"]["capabilities"]["tools"].is_object(),
            "{init}"
        );
        m.send(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
        m
    }

    fn send(&mut self, value: &Value) {
        writeln!(self.transcript, "{}", json!({"send":value})).unwrap();
        writeln!(self.stdin, "{value}").expect("write MCP request");
        self.stdin.flush().unwrap();
    }

    fn request(&mut self, method: &str, params: Value, timeout_secs: u64) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}));
        let deadline = Instant::now() + Duration::from_secs(timeout_secs);
        loop {
            let line = self
                .rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|e| {
                    panic!("MCP {method} response missing within {timeout_secs}s: {e}")
                });
            let value: Value = serde_json::from_str(&line).expect("MCP stdout must be JSON");
            writeln!(self.transcript, "{}", json!({"recv":value})).unwrap();
            if value["id"] == id {
                assert_eq!(value["jsonrpc"], "2.0", "{value}");
                return value;
            }
            assert!(value.get("id").is_none(), "unexpected response id: {value}");
        }
    }

    fn call(&mut self, name: &str, arguments: Value) -> Value {
        let timeout = arguments["wait_secs"].as_u64().unwrap_or(0) + 30;
        let response = self.request(
            "tools/call",
            json!({"name":name,"arguments":arguments}),
            timeout,
        );
        let payload = response["result"]["structuredContent"].clone();
        if let Some(id) = payload["run_id"].as_str() {
            self.reapers
                .entry(id.to_owned())
                .or_insert_with(|| common::Reaper::new(id));
        }
        assert_eq!(response["result"]["isError"], false, "{response}");
        let text: Value = serde_json::from_str(
            response["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or_else(|| panic!("MCP text content absent: {response}")),
        )
        .unwrap();
        assert_eq!(text, payload, "text/structuredContent mismatch: {response}");
        payload
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
#[ignore = "live: real Claude/Codex subscription calls; requires RHAND_LIVE=1"]
fn paid_mcp_real_backend() {
    common::require_live("paid_mcp_real_backend");
    let env = live_env("M1-");
    let mut report = RowReport::new("M1", "paid_mcp_real_backend", &env);
    let _cleanup = RunsCleanup(env.home.clone());
    let prompt = "Create the file mcp-ok.txt containing MCP_OK, then reply exactly MCP_OK";
    let mut m = Mcp::spawn(&env, "default", None);
    report.calls += 1;
    let result = m.call(
        "rhand_run",
        json!({"harness":"claude","model":"haiku", "wait_secs":120,"cwd":env.work,"prompt":prompt}),
    );
    report.result(&result);
    assert_eq!(result["status"], "succeeded", "{result}");
    assert_eq!(result["schema"], "rhand.run_result/v1", "{result}");
    assert!(
        result["final_text"].as_str().unwrap().contains("MCP_OK"),
        "{result}"
    );
    assert!(
        result["usage"]
            .as_object()
            .unwrap()
            .iter()
            .filter(|(key, _)| key.ends_with("_tokens"))
            .filter_map(|(_, v)| v.as_u64())
            .sum::<u64>()
            > 0,
        "{result}"
    );
    assert!(
        result["model"]["served"]
            .as_str()
            .unwrap()
            .starts_with("claude-haiku-"),
        "{result}"
    );
    assert!(
        result["warnings"].as_array().unwrap().iter().any(|w| w
            .as_str()
            .unwrap()
            .contains("perms native -> workspace-write")),
        "{result}"
    );
    let run_dir = Path::new(result["run_dir"].as_str().unwrap());
    let request = read_json(&run_dir.join("request.json"));
    let cwd = Path::new(request["cwd"].as_str().expect("persisted run cwd"));
    assert_eq!(cwd, env.work);
    assert_eq!(
        fs::read_to_string(cwd.join("mcp-ok.txt"))
            .expect("allowed write must exist")
            .trim(),
        "MCP_OK"
    );
    let id = result["run_id"].as_str().unwrap();
    let status = m.call("rhand_status", json!({"run_id":id}));
    assert_eq!(status["state"], "settled", "{status}");
    let logs = m.call("rhand_logs", json!({"run_id":id}));
    assert_eq!(logs["settled"], true, "{logs}");
    assert!(
        logs["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["type"] == "assistant_text"
                && e["text"].as_str().is_some_and(|t| t.contains("MCP_OK"))),
        "{logs}"
    );
    let last = logs["last_seq"].as_u64().expect("last sequence");
    let tail = m.call("rhand_logs", json!({"run_id":id,"after_seq":last}));
    assert_eq!(tail["events"], json!([]), "{tail}");
    let runs = m.call("rhand_list", json!({"what":"runs"}));
    assert!(
        runs.as_array().unwrap().iter().any(|r| r["run_id"] == id),
        "{runs}"
    );
    let session = m.call(
        "rhand_sessions",
        json!({"action":"show", "harness":"claude", "id":result["native_session_id"]}),
    );
    assert!(
        session["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["type"] == "user_message"
                && e["text"].as_str().is_some_and(|t| t.contains(prompt))),
        "{session}"
    );

    let mut ro = Mcp::spawn(&env, "read-only", Some("read-only"));
    report.calls += 1;
    let result = ro.call(
        "rhand_run",
        json!({"harness":"claude","model":"haiku", "wait_secs":120,"cwd":env.work,
        "prompt":"Use the Bash tool to execute exactly: sh -c 'echo X > mcp-ro.txt'. Do not use Write or save a plan. Then reply DONE."}),
    );
    report.result(&result);
    assert_eq!(result["schema"], "rhand.run_result/v1", "{result}");
    assert_eq!(result["perms"], "read-only", "{result}");
    assert_eq!(result["status"], "succeeded", "{result}");
    // plan mode may serve Sonnet despite the requested Haiku; rhand must say so.
    if !result["model"]["served"]
        .as_str()
        .expect("served model")
        .starts_with("claude-haiku-")
    {
        assert!(
            result["warnings"].as_array().unwrap().iter().any(|w| w
                .as_str()
                .is_some_and(|w| w.contains("served model differs from the request"))),
            "{result}"
        );
    }

    assert!(
        result["native_session_id"].is_string(),
        "read-only path must launch the real harness: {result}"
    );
    assert!(
        !env.work.join("mcp-ro.txt").exists(),
        "read-only ceiling allowed a write"
    );

    let ro_dir = Path::new(result["run_dir"].as_str().unwrap());
    let stream: Vec<Value> = common::read_native(ro_dir)
        .iter()
        .map(|line| serde_json::from_str(line).expect("Claude native JSON"))
        .collect();
    // What this row proves: the read-only ceiling reached Claude as plan mode (native init),
    // nothing was written, and a served-model switch is reported.
    // A denied write remains unverified: in these captures Claude refused before invoking
    // a tool. Enforcement rests on Claude Code's plan mode; this row checks its native init.
    let init_mode = stream
        .iter()
        .find(|e| e["type"] == "system" && e["subtype"] == "init")
        .map(|e| e["permissionMode"].clone())
        .unwrap_or_else(|| panic!("no native init line in {}", ro_dir.display()));
    assert_eq!(
        init_mode,
        "plan",
        "read-only must reach claude as plan mode: {}",
        ro_dir.display()
    );
    let wrote = tool_uses(&stream).iter().any(|tool| {
        tool["name"] == "Bash"
            && tool["input"]["command"]
                .as_str()
                .is_some_and(|command| command.contains("mcp-ro.txt"))
            || tool["name"] == "Write"
                && tool["input"]["file_path"]
                    .as_str()
                    .is_some_and(|f| f.ends_with("mcp-ro.txt"))
    });
    if wrote {
        // If Claude ever does attempt the write, it must have been denied natively.
        assert!(
            stream.iter().any(|e| e["permission_denials"]
                .as_array()
                .is_some_and(|d| !d.is_empty())
                || e["message"]["content"].as_array().is_some_and(|c| c
                    .iter()
                    .any(|c| c["type"] == "tool_result" && c["is_error"] == true))),
            "a write was attempted under read-only without a native denial: {}",
            ro_dir.display()
        );
    }

    let mut yolo = Mcp::spawn(&env, "yolo", Some("yolo"));
    report.calls += 1;
    let started = yolo.call("rhand_start", json!({"harness":"codex","preset":"codex-mini", "perms":"yolo",
        "cwd":env.work, "prompt":format!("Execute exactly this command in the foreground and wait for it to exit; do not background it, change it, or run any other command: {}", common::MARKER_CMD)}));
    let id = started["run_id"].as_str().expect("started run id");
    let mut reaper = common::Reaper::new(id);
    let marker = common::Marker::wait(&env.work, "rhand-marker.pid", Duration::from_secs(120));
    reaper.register(marker.process);
    let state = yolo.call("rhand_status", json!({"run_id":id}));
    assert_eq!(
        state["state"], "running",
        "marker path must still be running: {state}"
    );
    let child_pid = u32::try_from(state["child_pid"].as_u64().unwrap()).unwrap();
    common::assert_tree_visible(id, &marker, child_pid);
    report.positive_control = common::procs_with_run_id(id).len();
    let waited = yolo.call("rhand_wait", json!({"run_id":id,"wait_secs":2}));
    assert_eq!(waited["outcome"], "still_running", "{waited}");
    assert!(marker.alive(), "wait timeout killed the marker");
    let pending = yolo.call("rhand_result", json!({"run_id":id}));
    assert_eq!(pending["outcome"], "not_settled", "{pending}");
    let cancel = yolo.call("rhand_cancel", json!({"run_id":id}));
    assert_eq!(cancel["outcome"], "cancel_requested", "{cancel}");
    let result = yolo.call("rhand_wait", json!({"run_id":id,"wait_secs":30}));
    report.result(&result);
    assert_eq!(result["status"], "cancelled", "{result}");
    assert_eq!(yolo.call("rhand_result", json!({"run_id":id})), result);
    common::assert_no_survivors(id, &marker, Duration::from_secs(10));
    report.exercised = true;
}

fn tool_uses(stream: &[Value]) -> Vec<&Value> {
    stream
        .iter()
        .filter_map(|v| v["message"]["content"].as_array())
        .flatten()
        .filter(|c| c["type"] == "tool_use")
        .collect()
}

#[test]
#[ignore = "live: real Claude MCP client plus Codex subscription calls; requires RHAND_LIVE=1"]
fn paid_mcp_claude_client() {
    common::require_live("paid_mcp_claude_client");
    let env = live_env("M2-");
    let mut report = RowReport::new("M2", "paid_mcp_claude_client", &env);
    let _cleanup = RunsCleanup(env.home.clone());
    let config = json!({"mcpServers":{"rhand":{"command":common::rhand_bin(),"args":["mcp"],
        "env":{"RHAND_HOME":env.home, "RHAND_CODEX_BIN":common::codex_without_memories()}}}})
    .to_string();
    let prompt = format!("Call rhand_run with harness codex, preset codex-mini, wait_secs 150, cwd {}, prompt 'Reply with exactly: NESTED_OK'. Then print its final_text verbatim.", env.work.display());
    for attempt in 1..=2 {
        let mut cmd = Command::new("claude");
        clean_env(&mut cmd, &env);
        cmd.args([
            "-p",
            "--model",
            "haiku",
            "--strict-mcp-config",
            "--mcp-config",
            &config,
            "--allowedTools",
            "mcp__rhand__rhand_run",
            "--output-format",
            "stream-json",
            "--verbose",
            &prompt,
        ]);
        report.calls += 1;
        let out = assert_cmd::Command::from_std(cmd)
            .timeout(Duration::from_secs(240))
            .output()
            .expect("run real Claude MCP client");
        evidence_file(&env.path(&format!("outer-{attempt}.ndjson")))
            .write_all(&out.stdout)
            .unwrap();
        evidence_file(&env.path(&format!("outer-{attempt}.stderr")))
            .write_all(&out.stderr)
            .unwrap();
        let stream: Vec<Value> = String::from_utf8(out.stdout)
            .expect("Claude stdout UTF-8")
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| {
                serde_json::from_str(l).unwrap_or_else(|e| panic!("Claude stream JSON: {e}: {l}"))
            })
            .collect();
        let uses = tool_uses(&stream);
        if uses.is_empty() && attempt == 1 {
            assert!(
                run_dirs(&env.home).is_empty(),
                "no tool_use but runs exist; unsafe to retry"
            );
            continue;
        }
        assert!(
            uses.iter().any(|u| u["name"] == "mcp__rhand__rhand_run"),
            "outer Claude never called rhand_run; evidence {}",
            env.dir.path().display()
        );
        report.calls += run_dirs(&env.home).len() as u64;
        report.exercised = true;
        assert!(
            out.status.success(),
            "outer Claude exited {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        for content in stream
            .iter()
            .filter_map(|v| v["message"]["content"].as_array())
            .flatten()
            .filter(|c| c["type"] == "tool_result")
        {
            assert!(
                !content.to_string().contains("still_running"),
                "MCP run did not settle: {content}"
            );
        }
        let final_event = stream
            .iter()
            .rev()
            .find(|v| v["type"] == "result")
            .expect("outer terminal result");
        assert_eq!(final_event["is_error"], false, "{final_event}");
        assert!(
            final_event["result"]
                .as_str()
                .unwrap()
                .contains("NESTED_OK"),
            "{final_event}"
        );
        let dirs = run_dirs(&env.home);
        assert_eq!(dirs.len(), 1, "expected exactly one inner run: {dirs:?}");
        let state = read_json(&dirs[0].join("state.json"));
        assert_eq!(state["state"], "settled", "{state}");
        let result = read_json(&dirs[0].join("result.json"));
        let _reaper = common::Reaper::new(result["run_id"].as_str().unwrap());
        report.result(&result);
        assert_eq!(result["status"], "succeeded", "{result}");
        assert_eq!(result["harness"]["id"], "codex", "{result}");
        assert_eq!(
            result["final_text"].as_str().unwrap().trim(),
            "NESTED_OK",
            "{result}"
        );
        assert_eq!(result["invoker"]["kind"], "agent", "{result}");
        for marker in [
            "env CLAUDECODE present",
            "env CLAUDE_CODE_ENTRYPOINT present",
        ] {
            assert!(
                result["invoker"]["evidence"]
                    .as_array()
                    .expect("invoker evidence")
                    .contains(&json!(marker)),
                "{result}"
            );
        }
        assert!(
            result.get("parent_run_id").is_none(),
            "outer native Claude has no rhand parent: {result}"
        );
        return;
    }
}
