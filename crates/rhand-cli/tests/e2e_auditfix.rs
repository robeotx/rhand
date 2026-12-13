//! Billing regressions using real CLI children, loopback HTTP, files and processes.
mod common;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Output};
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc,
};

fn command(root: &Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_rhand"));
    c.env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", root.join("home"))
        .env("RHAND_HOME", root.join("store"))
        .env("RHAND_NO_USER_CONFIG", "1")
        .current_dir(root);
    c
}
fn result(out: Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {out:?}"))
}
struct Endpoint {
    base: String,
    count: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}
impl Endpoint {
    fn new() -> Self {
        Self::serve(false)
    }
    fn serve(responses: bool) -> Self {
        let body = json!({"model":"local", "choices":[{"message":{"role":"assistant","content":"OK"},"finish_reason":"stop"}]}).to_string();
        let (content_type, body) = if responses {
            let item = json!({"id":"msg_local","type":"message","status":"completed","role":"assistant","content":[{"type":"output_text","text":"OK","annotations":[]}]});
            let events = [
                json!({"type":"response.created","response":{"id":"resp_local","object":"response","status":"in_progress"}}),
                json!({"type":"response.output_item.added","output_index":0,"item":{"id":"msg_local","type":"message","role":"assistant","status":"in_progress","content":[]}}),
                json!({"type":"response.output_text.delta","item_id":"msg_local","output_index":0,"content_index":0,"delta":"OK"}),
                json!({"type":"response.output_item.done","output_index":0,"item":item}),
                json!({"type":"response.completed","response":{"id":"resp_local","object":"response","status":"completed","model":"gpt-6-luna","output":[item],"usage":{"input_tokens":1,"output_tokens":1,"total_tokens":2}}}),
            ];
            (
                "text/event-stream",
                events
                    .iter()
                    .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
                    .collect::<String>(),
            )
        } else {
            ("application/json", body)
        };
        Self::reply(content_type, body)
    }

    fn reply(content_type: &'static str, body: String) -> Self {
        let socket = TcpListener::bind("127.0.0.1:0").unwrap();
        socket.set_nonblocking(true).unwrap();
        let base = format!("http://{}/v1", socket.local_addr().unwrap());
        let count = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (n, done) = (count.clone(), stop.clone());
        let worker = std::thread::spawn(move || {
            while !done.load(Ordering::SeqCst) {
                let (mut s, _) = match socket.accept() {
                    Ok(s) => s,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                        continue;
                    }
                    Err(e) => panic!("{e}"),
                };
                s.set_read_timeout(Some(std::time::Duration::from_secs(10)))
                    .unwrap();
                let mut reader = BufReader::new(s.try_clone().unwrap());
                let mut len = 0;
                loop {
                    let mut l = String::new();
                    reader.read_line(&mut l).unwrap();
                    if l.trim().is_empty() {
                        break;
                    }
                    if let Some((k, v)) = l.split_once(':') {
                        if k.eq_ignore_ascii_case("content-length") {
                            len = v.trim().parse().unwrap();
                        }
                    }
                }
                reader.read_exact(&mut vec![0; len]).unwrap();
                n.fetch_add(1, Ordering::SeqCst);
                // Cancellation can close the socket after init but before the local response.
                let _ = write!(s, "HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}", body.len(), body);
            }
        });
        Self {
            base,
            count,
            stop,
            worker: Some(worker),
        }
    }
}
impl Drop for Endpoint {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.worker.take().unwrap().join().unwrap();
    }
}

#[test]
fn codex_live_cwds_bound_trust_persistence() {
    let version = match Command::new("codex").arg("--version").output() {
        Ok(out) => out,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("Codex persistence check skipped: install codex to exercise it");
            return;
        }
        Err(e) => panic!("codex --version: {e}"),
    };
    assert!(version.status.success(), "{version:?}");
    let scratch = common::TestEnv::new();
    let root = scratch.path("live-cwd");
    let native = scratch.path("codex-home");
    std::fs::create_dir(&native).unwrap();
    // A local Responses fixture exercises the real CLI without credentials or model calls.
    let endpoint = Endpoint::serve(true);
    let config = native.join("config.toml");
    let seed = format!(
        "# persistence sentinel\nmodel='gpt-mini'\nmodel_provider='local'\n\
         [model_providers.local]\nname='Local fixture'\nbase_url='{}'\n\
         wire_api='responses'\nrequires_openai_auth=false\nsupports_websockets=false\n\
         request_max_retries=0\nstream_max_retries=0\n[analytics]\nenabled=false\n",
        endpoint.base
    );
    std::fs::write(&config, &seed).unwrap();
    let mut snapshots = Vec::new();
    for _ in 0..2 {
        let mut env = common::TestEnv::new();
        env.use_codex_live_cwd_in(&root);
        let mut cmd = assert_cmd::Command::new("codex");
        let out = cmd
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", scratch.dir.path())
            .env("CODEX_HOME", &native)
            .current_dir(&env.work)
            .args([
                "exec",
                "--json",
                "--dangerously-bypass-approvals-and-sandbox",
                "-c",
                "memories.generate_memories=false",
                "Hi",
            ])
            .timeout(std::time::Duration::from_secs(60))
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        snapshots.push(std::fs::read(&config).unwrap());
    }
    let parsed: toml::Value = toml::from_str(std::str::from_utf8(&snapshots[0]).unwrap()).unwrap();
    // Codex <= 0.167 persists one trusted [projects] entry for the shared live cwd; 0.169.1
    // persists none. rhand's guarantee is the bound: at most one entry, never one per run.
    let projects = parsed
        .get("projects")
        .and_then(toml::Value::as_table)
        .cloned()
        .unwrap_or_default();
    assert!(projects.len() <= 1, "{projects:?}");
    if let Some(entry) = projects.values().next() {
        assert_eq!(
            projects
                .get(&root.canonicalize().unwrap().display().to_string())
                .and_then(|p| p["trust_level"].as_str()),
            Some("trusted"),
            "{entry:?}"
        );
    }
    assert!(snapshots[0].starts_with(b"# persistence sentinel\n"));
    assert_eq!(
        snapshots[0], snapshots[1],
        "second cwd must not rewrite config"
    );
    assert_eq!(endpoint.count.load(Ordering::SeqCst), 2);
    eprintln!(
        "{}: projects 0 -> {n} -> {n}; second config byte-identical",
        String::from_utf8_lossy(&version.stdout).trim(),
        n = projects.len()
    );
}
fn api(want: &str, declared: Option<&str>) -> (Value, usize) {
    api_with_route_base(want, declared, true)
}
fn api_with_route_base(
    want: &str,
    declared: Option<&str>,
    route_sets_base: bool,
) -> (Value, usize) {
    let t = tempfile::tempdir().unwrap();
    let endpoint = Endpoint::new();
    let config = t.path().join("config.toml");
    let billing = declared.unwrap_or("unknown");
    let mut env_lines = String::from("RHAND_API_KEY='dummy-local-key'\n");
    let mut c = command(t.path());
    if route_sets_base {
        env_lines.push_str(&format!("RHAND_API_BASE_URL='{}'\n", endpoint.base));
    } else {
        c.env("RHAND_API_BASE_URL", &endpoint.base);
    }
    std::fs::write(
        &config,
        format!(
            "[routes.local]\nharness='api'\nbilling='{billing}'\n[routes.local.env]\n{env_lines}"
        ),
    )
    .unwrap();
    c.env_remove("RHAND_NO_USER_CONFIG")
        .env("RHAND_CONFIG", config)
        .args([
            "call",
            "--provider",
            "local",
            "-m",
            "local",
            "--json",
            "--require-billing",
            want,
        ]);
    let r = result(c.arg("OK").output().unwrap());
    (r, endpoint.count.load(Ordering::SeqCst))
}
#[test]
fn api_nonmetered_requirement_requires_route_base_url_before_http() {
    for b in ["subscription", "coding_plan"] {
        let (r, n) = api_with_route_base(b, Some(b), false);
        assert_eq!(r["status"], "failed", "{r}");
        assert_eq!(r["failure"]["class"], "billing_mismatch", "{r}");
        assert!(
            r["failure"]["message"]
                .as_str()
                .unwrap_or("")
                .contains("RHAND_API_BASE_URL"),
            "{r}"
        );
        assert_eq!(n, 0, "must refuse before sending credentials");
    }
    let (r, n) = api_with_route_base("coding_plan", Some("coding_plan"), true);
    assert_eq!(r["status"], "succeeded", "{r}");
    assert_eq!(n, 1);
    assert_eq!(r["route"]["effective_billing"], "coding_plan", "{r}");
}
#[test]
fn api_nonmetered_default_or_blank_base_and_missing_key_refuse_before_http() {
    // A coding-plan provider declaring a default metered endpoint or a blank base must refuse before HTTP.
    for override_url in ["https://api.anthropic.com", ""] {
        let t = tempfile::tempdir().unwrap();
        let endpoint = Endpoint::new();
        let config = t.path().join("config.toml");
        std::fs::write(
            &config,
            format!(
                "[routes.local]\nharness='api'\nbilling='coding_plan'\n[routes.local.env]\nRHAND_API_KEY='dummy-local-key'\nRHAND_API_BASE_URL='{}'\n",
                override_url
            ),
        )
        .unwrap();
        let mut c = command(t.path());
        c.env_remove("RHAND_NO_USER_CONFIG")
            .env("RHAND_CONFIG", config)
            .env("HTTPS_PROXY", "http://127.0.0.1:1")
            .args([
                "call",
                "--provider",
                "local",
                "-m",
                "local",
                "--require-billing",
                "coding_plan",
                "--json",
                "OK",
            ]);
        let r = result(c.output().unwrap());
        assert_eq!(r["status"], "failed", "override={override_url:?}: {r}");
        assert_eq!(
            r["failure"]["class"], "billing_mismatch",
            "override={override_url:?}: {r}"
        );
        assert!(
            r["failure"]["message"]
                .as_str()
                .unwrap_or("")
                .contains("RHAND_API_BASE_URL"),
            "override={override_url:?}: {r}"
        );
        assert_eq!(
            endpoint.count.load(Ordering::SeqCst),
            0,
            "override={override_url:?} must refuse before HTTP"
        );
    }

    // A declared coding_plan route with a custom base URL but no RHAND_API_KEY must refuse
    // before HTTP so it cannot fall back to ambient ANTHROPIC_API_KEY/OPENAI_API_KEY.
    let t = tempfile::tempdir().unwrap();
    let endpoint = Endpoint::new();
    let config = t.path().join("config.toml");
    std::fs::write(
        &config,
        format!(
            "[routes.local]\nharness='api'\nbilling='coding_plan'\n[routes.local.env]\nRHAND_API_BASE_URL='{}'\n",
            endpoint.base
        ),
    )
    .unwrap();
    let mut c = command(t.path());
    c.env_remove("RHAND_NO_USER_CONFIG")
        .env("RHAND_CONFIG", config)
        .env("ANTHROPIC_API_KEY", "dummy-metered-key")
        .args([
            "call",
            "--provider",
            "local",
            "-m",
            "local",
            "--require-billing",
            "coding_plan",
            "--json",
            "OK",
        ]);
    let r = result(c.output().unwrap());
    assert_eq!(r["status"], "failed", "{r}");
    assert_eq!(r["failure"]["class"], "billing_mismatch", "{r}");
    assert!(
        r["failure"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("RHAND_API_KEY"),
        "{r}"
    );
    assert_eq!(endpoint.count.load(Ordering::SeqCst), 0);
}
#[test]
fn undeclared_api_provider_fails_closed_under_require_billing() {
    let (r, n) = api("api_credits", None);
    assert_eq!(r["status"], "failed", "{r}");
    assert_eq!(r["failure"]["class"], "billing_mismatch", "{r}");
    assert_eq!(n, 0, "unknown provider billing refuses before HTTP");
    assert_eq!(r["route"]["effective_billing"], "unknown", "{r}");
}
#[test]
fn metered_route_satisfies_payg() {
    let (r, n) = api("payg", Some("api_credits"));
    assert_eq!(r["status"], "succeeded", "{r}");
    assert_eq!(n, 1);
    assert_eq!(r["route"]["effective_billing"], "api_credits");
}
fn completed_api_reply(wire: &str, reason: &str, text: Option<&str>, tool: Option<Value>) -> Value {
    if wire == "anthropic" {
        let content: Vec<_> = text
            .map(|text| json!({"type":"text","text":text}))
            .into_iter()
            .chain(tool)
            .collect();
        json!({"type":"message","role":"assistant","model":"local-served","content":content,
               "stop_reason":reason,"usage":{"input_tokens":20,"output_tokens":4}})
    } else {
        let mut message = json!({"role":"assistant","content":text});
        if let Some(tool) = tool {
            message["tool_calls"] = json!([tool]);
        }
        json!({"object":"chat.completion","model":"local-served",
               "choices":[{"message":message,"finish_reason":reason}],
               "usage":{"prompt_tokens":20,"completion_tokens":4,"cost":0.0125}})
    }
}

fn api_reply(root: &Path, wire: &str, body: Value, schema: bool) -> (i32, Value) {
    let endpoint = Endpoint::reply("application/json", body.to_string());
    let config = root.join("api-config.toml");
    std::fs::write(&config, "[routes.local]\nharness='api'\n").unwrap();
    let mut cmd = command(root);
    cmd.env_remove("RHAND_NO_USER_CONFIG")
        .env("RHAND_CONFIG", config)
        .env("RHAND_API_BASE_URL", &endpoint.base)
        .env("RHAND_API_WIRE", wire)
        .env("RHAND_API_KEY", "dummy-local-key")
        .args([
            "call",
            "--provider",
            "local",
            "-m",
            "local-requested",
            "--json",
            "--timeout",
            "10",
        ]);
    if schema {
        let path = root.join("schema.json");
        std::fs::write(
            &path,
            r#"{"type":"object","properties":{"answer":{"type":"integer"}},"required":["answer"]}"#,
        )
        .unwrap();
        cmd.arg("--schema").arg(path);
    }
    let out = cmd.arg("Review this synthetic input").output().unwrap();
    let code = out.status.code().expect("normal rhand exit");
    let reply = result(out);
    assert_eq!(endpoint.count.load(Ordering::SeqCst), 1, "{wire}: {reply}");
    (code, reply)
}

fn assert_empty_api_reply(code: i32, reply: &Value, reason: &str) {
    assert_eq!(reply["status"], "failed", "{reply}");
    assert_eq!(code, 1, "{reply}");
    assert_eq!(reply["failure"]["class"], "protocol_error", "{reply}");
    assert_eq!(reply["failure"]["native_code"], "empty_reply", "{reply}");
    assert_eq!(reply["failure"]["retryable"], false, "{reply}");
    assert!(
        reply["failure"]["message"]
            .as_str()
            .unwrap()
            .contains(reason),
        "{reply}"
    );
    assert!(reply["final_text"].is_null(), "{reply}");
    assert_eq!(reply["model"]["served"], "local-served", "{reply}");
    assert_eq!(reply["usage"]["input_tokens"], 20, "{reply}");
    assert_eq!(reply["usage"]["output_tokens"], 4, "{reply}");
    assert_eq!(
        reply["route"]["evidence"], "api key from RHAND_API_KEY",
        "{reply}"
    );
    assert_eq!(reply["route"]["effective_billing"], "unknown", "{reply}");
}

fn assert_api_tool_only(wire: &str, reason: &str) {
    let temp = tempfile::tempdir().unwrap();
    let marker = temp.path().join("tool-was-executed");
    let args = json!({"command": format!("touch '{}'", marker.display())});
    let tool = if wire == "anthropic" {
        json!({"type":"tool_use","name":"Bash","id":"tool-local","input":args})
    } else {
        json!({"type":"function","id":"tool-local","function":{"name":"Bash","arguments":args.to_string()}})
    };
    let body = completed_api_reply(wire, reason, None, Some(tool.clone()));
    let (code, reply) = api_reply(temp.path(), wire, body, false);
    assert!(!marker.exists(), "API must never execute the tool");
    assert_empty_api_reply(code, &reply, reason);
    assert!(
        reply["failure"]["message"]
            .as_str()
            .unwrap()
            .contains("only a tool call"),
        "{reply}"
    );
    if wire == "openai" {
        assert_eq!(reply["usage"]["cost_usd"], 0.0125, "{reply}");
        assert_eq!(reply["usage"]["cost_source"], "native_reported", "{reply}");
    }
    let body = completed_api_reply(wire, reason, Some("usable review"), Some(tool));
    let (code, reply) = api_reply(temp.path(), wire, body, false);
    // R42 treats positive evidence of an unoffered tool as a failure even with usable text.
    assert_eq!(code, 1, "{reply}");
    assert_eq!(reply["status"], "failed", "{reply}");
    assert_eq!(
        reply["failure"]["native_code"], "unoffered_tool_use",
        "{reply}"
    );
    assert!(reply["failure"]["message"]
        .as_str()
        .unwrap()
        .contains("Bash"));
    assert!(!marker.exists(), "API must never execute the tool");
}

// Local HTTP controls the exact terminal shapes that providers cannot produce on demand.
#[test]
fn api_openai_tool_only_fails_without_running_the_tool() {
    assert_api_tool_only("openai", "tool_calls");
}

#[test]
fn api_anthropic_tool_only_fails_without_running_the_tool() {
    assert_api_tool_only("anthropic", "tool_use");
}

#[test]
fn api_blank_completions_fail_for_stop_and_length_limits() {
    let temp = tempfile::tempdir().unwrap();
    for (wire, stop, limit) in [
        ("openai", "stop", "length"),
        ("anthropic", "end_turn", "max_tokens"),
    ] {
        for (reason, text) in [
            (stop, None),
            (stop, Some("")),
            (stop, Some(" \n\t\u{2003}")),
            (limit, None),
        ] {
            let body = completed_api_reply(wire, reason, text, None);
            let (code, reply) = api_reply(temp.path(), wire, body, false);
            assert_empty_api_reply(code, &reply, reason);
        }
        let body = completed_api_reply(wire, stop, Some("plain review"), None);
        let (code, reply) = api_reply(temp.path(), wire, body, false);
        assert_eq!(code, 0, "{reply}");
        assert_eq!(reply["status"], "succeeded", "{reply}");
        assert_eq!(reply["final_text"], "plain review", "{reply}");
    }
}

#[test]
fn api_structured_answers_and_invalid_json_warning_are_preserved() {
    let temp = tempfile::tempdir().unwrap();
    let answer = json!({"answer":42});
    let tool = json!({"type":"tool_use","name":"rhand_output","id":"tool-local","input":answer});
    let body = completed_api_reply("anthropic", "tool_use", None, Some(tool));
    let (code, reply) = api_reply(temp.path(), "anthropic", body, true);
    assert_eq!(code, 0, "{reply}");
    assert_eq!(reply["status"], "succeeded", "{reply}");
    assert_eq!(reply["structured_output"], answer, "{reply}");
    assert_eq!(reply["final_text"], answer.to_string(), "{reply}");

    let body = completed_api_reply("openai", "stop", Some(" { \"answer\": 42 } "), None);
    let (code, reply) = api_reply(temp.path(), "openai", body, true);
    assert_eq!(code, 0, "{reply}");
    assert_eq!(reply["status"], "succeeded", "{reply}");
    assert_eq!(reply["structured_output"], answer, "{reply}");

    let body = completed_api_reply("openai", "stop", Some("malformed JSON"), None);
    let (code, reply) = api_reply(temp.path(), "openai", body, true);
    assert_eq!(code, 1, "{reply}");
    assert_eq!(reply["status"], "failed", "{reply}");
    assert_eq!(
        reply["failure"]["native_code"], "schema_mismatch",
        "{reply}"
    );
    assert_eq!(reply["final_text"], "malformed JSON", "{reply}");
    assert!(
        reply["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w == "output_schema was requested but the answer is not valid JSON"),
        "{reply}"
    );
}

#[test]
fn api_reply_keeps_more_specific_provider_errors() {
    let temp = tempfile::tempdir().unwrap();
    for (code, native, message, class) in [
        (401, "invalid_api_key", "bad key", "auth"),
        (400, "content_flagged", "content flagged", "invalid_request"),
        (
            413,
            "context_length_exceeded",
            "maximum context length exceeded",
            "context_overflow",
        ),
    ] {
        let body = json!({"error":{"code":code,"type":native,"message":message}});
        let (code, reply) = api_reply(temp.path(), "openai", body, false);
        assert_eq!(code, 1, "{reply}");
        assert_eq!(reply["status"], "failed", "{reply}");
        assert_eq!(reply["failure"]["class"], class, "{reply}");
        assert_eq!(reply["failure"]["native_code"], native, "{reply}");
    }
}

#[test]
fn readme_unknown_billing_matches_the_refusal_contract() {
    let readme = include_str!("../../../README.md");
    assert!(readme.contains("Effective billing `unknown` under a requirement fails the run"));
}
#[test]
#[ignore = "live: RHAND_LIVE=1; real Muse offline echo, no provider calls"]
fn free_muse_observation_overrides_a_matching_declaration_in_the_guard() {
    // Billing/echo proof explicitly opts out; default sandbox refusal has its own row.
    assert_eq!(std::env::var("RHAND_LIVE").as_deref(), Ok("1"));
    let t = tempfile::tempdir().unwrap();
    let config = t.path().join("config.toml");
    std::fs::write(&config, "[routes.local]\nharness='muse'\nbilling='subscription'\n[routes.local.env]\nMETA_API_KEY='dummy-local-key'\n").unwrap();
    let r = result(
        command(t.path())
            .env_remove("RHAND_NO_USER_CONFIG")
            .env("RHAND_CONFIG", config)
            .args([
                "run",
                "-H",
                "muse",
                "--disable-sandbox",
                "--route",
                "local",
                "--require-billing",
                "subscription",
                "--json",
                "OK",
                "--",
                "--provider",
                "echo",
                "--disable-reminders",
            ])
            .output()
            .unwrap(),
    );
    assert_eq!(r["failure"]["class"], "billing_mismatch", "{r}");
    assert_eq!(
        r["route"]["effective_billing"], "subscription",
        "reporting preserves the declaration"
    );
}

#[test]
#[ignore = "live: RHAND_LIVE=1; real strace and shell processes, no provider calls"]
fn free_cancel_uses_pidfd_and_handles_supervisor_exit_at_signal_boundary() {
    assert_eq!(std::env::var("RHAND_LIVE").as_deref(), Ok("1"));
    let t = tempfile::tempdir().unwrap();
    let config = t.path().join("config.toml");
    std::fs::write(&config, "[harnesses.local]\nbin='/bin/sh'\nargs=['-c','exec sleep 90']\nversion_args=['-c','echo local']\nprompt='stdin'\noutput='text'\nsuccess='exit_code'\n").unwrap();
    let mut launch = command(t.path());
    launch
        .env_remove("RHAND_NO_USER_CONFIG")
        .env("RHAND_CONFIG", &config);
    let h = result(
        launch
            .args(["run", "-H", "local", "--detach", "--json", "hold"])
            .output()
            .unwrap(),
    );
    let run_dir = Path::new(h["run_dir"].as_str().unwrap());
    let id = h["run_id"].as_str().unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let state: Value = loop {
        let s: Value =
            serde_json::from_slice(&std::fs::read(run_dir.join("state.json")).unwrap()).unwrap();
        if s["child_pid"].as_u64().is_some() {
            break s;
        }
        assert!(std::time::Instant::now() < deadline, "child not started");
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    let pid = state["pid"].as_u64().unwrap() as i32;
    // Delay the actual syscall, then let the real supervisor exit after its identity was checked.
    let trace = t.path().join("trace");
    let mut cancel = Command::new("strace");
    let base = command(t.path());
    cancel
        .env_clear()
        .envs(base.get_envs().filter_map(|(k, v)| v.map(|v| (k, v))))
        .current_dir(t.path())
        .args([
            "-e",
            "trace=pidfd_open,pidfd_send_signal,kill",
            "-e",
            "inject=pidfd_send_signal:delay_enter=2s:when=1",
            "-o",
        ])
        .arg(&trace)
        .arg(env!("CARGO_BIN_EXE_rhand"))
        .args(["cancel", id, "--json"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let child = cancel.spawn().unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let reached = loop {
        let text = std::fs::read_to_string(&trace).unwrap_or_default();
        if text.contains("pidfd_send_signal(") {
            break true;
        }
        if std::time::Instant::now() > deadline {
            break false;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    };
    unsafe {
        libc::kill(pid, libc::SIGKILL);
    }
    let out = child.wait_with_output().unwrap();
    if !reached {
        let _ = command(t.path()).args(["cancel", id]).output();
    }
    assert!(
        reached,
        "cancel never reached pidfd boundary: {}",
        std::fs::read_to_string(&trace).unwrap()
    );
    let r = result(out);
    assert!(
        matches!(
            r["outcome"].as_str(),
            Some("orphan_reaped" | "identity_mismatch")
        ),
        "must evaluate the orphan group after ESRCH: {r}"
    );
    let trace = std::fs::read_to_string(trace).unwrap();
    assert!(trace.contains("ESRCH"), "{trace}");
    assert!(
        !trace.lines().any(|line| line.starts_with("kill(")
            && (line.contains("SIGTERM") || line.contains("SIGKILL"))),
        "live-supervisor signal must use pidfd: {trace}"
    );
}

#[test]
#[ignore = "live: RHAND_LIVE=1; installed Codex against localhost Responses fixture, no provider calls"]
fn free_codex_relative_auth_uses_the_native_child_login() {
    assert_eq!(std::env::var("RHAND_LIVE").as_deref(), Ok("1"));
    let t = tempfile::tempdir().unwrap();
    let endpoint = Endpoint::serve(true);
    let launcher = t.path().join("codex");
    let native = t.path().join("child/codex");
    std::fs::create_dir_all(&launcher).unwrap();
    std::fs::create_dir_all(&native).unwrap();
    std::fs::write(launcher.join("auth.json"), r#"{"auth_mode":"chatgpt"}"#).unwrap();
    std::fs::write(
        native.join("auth.json"),
        r#"{"auth_mode":"apikey","OPENAI_API_KEY":"dummy-local-key"}"#,
    )
    .unwrap();
    std::fs::write(native.join("config.toml"), format!("cli_auth_credentials_store='file'\nmodel_provider='local'\n[model_providers.local]\nname='Local fixture'\nbase_url='{}'\nwire_api='responses'\nrequires_openai_auth=true\nsupports_websockets=false\n[analytics]\nenabled=false\n", endpoint.base)).unwrap();
    let mut login = Command::new("codex");
    let c = command(t.path());
    let login = login
        .env_clear()
        .envs(c.get_envs().filter_map(|(k, v)| v.map(|v| (k, v))))
        .env("CODEX_HOME", "codex")
        .current_dir(t.path().join("child"))
        .args(["login", "status"])
        .output()
        .unwrap();
    assert!(
        login.status.success() && String::from_utf8_lossy(&login.stderr).contains("API key"),
        "{login:?}"
    );
    let r = result(
        command(t.path())
            .env("CODEX_HOME", "codex")
            .args([
                "run",
                "-H",
                "codex",
                "-m",
                "gpt-6-luna",
                "--perms",
                "read-only",
                "--allow-mcp",
                "--require-billing",
                "subscription",
                "--cwd",
                "child",
                "--json",
                "Print OK",
                "--",
                "--skip-git-repo-check",
            ])
            .output()
            .unwrap(),
    );
    assert_eq!(r["status"], "failed", "{r}");
    assert_eq!(r["failure"]["class"], "billing_mismatch", "{r}");
    assert_eq!(r["route"]["effective_billing"], "payg", "{r}");
    assert!(r["route"]["evidence"]
        .as_str()
        .unwrap()
        .contains("auth_mode=apikey"));
}

#[test]
#[ignore = "live: RHAND_LIVE=1; real Muse offline echo with no billing observation"]
fn free_muse_unknown_billing_refuses_but_declaration_only_still_passes() {
    // Keep the billing proof independent of the host's namespace policy.
    assert_eq!(std::env::var("RHAND_LIVE").as_deref(), Ok("1"));
    let t = tempfile::tempdir().unwrap();
    let config = t.path().join("config.toml");
    std::fs::write(
        &config,
        "[routes.local]\nharness='muse'\nbilling='subscription'\n",
    )
    .unwrap();
    for declared in [false, true] {
        let mut c = command(t.path());
        c.args([
            "run",
            "-H",
            "muse",
            "--disable-sandbox",
            "--json",
            "--require-billing",
            "subscription",
        ]);
        if declared {
            c.env_remove("RHAND_NO_USER_CONFIG")
                .env("RHAND_CONFIG", &config)
                .args(["--route", "local"]);
        }
        let r = result(
            c.args(["OK", "--", "--provider", "echo", "--disable-reminders"])
                .output()
                .unwrap(),
        );
        assert_eq!(
            r["status"],
            if declared { "succeeded" } else { "failed" },
            "{r}"
        );
        assert!(r["route"]["evidence"].is_null(), "{r}");
        if !declared {
            assert_eq!(r["failure"]["class"], "billing_mismatch", "{r}");
        }
    }
}
