//! Credential canaries through real declared processes and the real API HTTP child.
//! No rhand-mock: a declared Python CLI echoes its input into text/session/model/stderr.
mod common;

use common::TestEnv;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::Output;

const CANARY: &str = "HdrCanary9f8c72d6";

// Reuse these exact regressions against the pinned pre-fix audit binary, without
// building another source tree in the test build target directory.
fn audit_command(env: &TestEnv) -> assert_cmd::Command {
    let binary = std::env::var_os("RHAND_REDACTION_TEST_BIN")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(common::rhand_bin);
    let mut command = assert_cmd::Command::new(binary);
    command
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("LANG", "C.UTF-8")
        .env("HOME", env.path("native-home"))
        .env("RHAND_HOME", &env.home)
        .current_dir(&env.work)
        .timeout(std::time::Duration::from_secs(30));
    match &env.config {
        Some(path) => {
            command.env("RHAND_CONFIG", path);
        }
        None => {
            command.env("RHAND_NO_USER_CONFIG", "1");
        }
    }
    command
}

// No free provider can deterministically return arbitrary credentials in HTTP 500
// diagnostics. This local endpoint receives the real API child's authenticated POST.
fn audit_error_stub(auth: &str, injected: Option<&str>) -> (String, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let auth = auth.to_owned();
    let injected = injected.map(str::to_owned);
    let task = std::thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(e) => panic!("audit API child did not connect: {e}"),
            }
        };
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(20)))
            .unwrap();
        let mut request = Vec::new();
        let mut buffer = [0; 4096];
        while !request.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = stream.read(&mut buffer).unwrap();
            assert!(n > 0, "API child closed before its headers");
            request.extend_from_slice(&buffer[..n]);
        }
        let header_end = request.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        let body_len: usize = String::from_utf8_lossy(&request[..header_end])
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse().unwrap())
            })
            .expect("API POST has a content length");
        while request.len() < header_end + body_len {
            let n = stream.read(&mut buffer).unwrap();
            assert!(n > 0, "API child closed before its request body");
            request.extend_from_slice(&buffer[..n]);
        }
        let request = String::from_utf8(request).unwrap();
        let authorization = request
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("authorization")
                    .then(|| value.trim())
            })
            .unwrap();
        assert_eq!(authorization, format!("Bearer {auth}"));
        let message = format!(
            "failed using {}",
            injected.as_deref().unwrap_or(authorization)
        );
        let body = json!({"error":{"type":"server_error","message":message}}).to_string();
        write!(stream, "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
    });
    (base, task)
}

#[test]
fn audit_a3_appendix_a_json_escaped_injected_secret() {
    let mut env = TestEnv::new();
    let canary = "audit-private-value\"line1\nline2\\end";
    let (base, task) = audit_error_stub("audit-dummy-not-a-real-key", Some(canary));
    env.with_config(&format!(
        "[routes.local]\nharness='api'\n[routes.local.env]\nAUDIT_SECRET={}\n",
        json!(canary)
    ));
    let out = audit_command(&env)
        .env("RHAND_API_BASE_URL", base)
        .env("RHAND_API_KEY", "audit-dummy-not-a-real-key")
        .args([
            "call",
            "--provider",
            "local",
            "-m",
            "audit-local",
            "--json",
            "--timeout",
            "10",
            "OK",
        ])
        .output()
        .unwrap();
    task.join().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["status"], "failed");
    let raw = std::fs::read_to_string(
        Path::new(result["run_dir"].as_str().unwrap()).join("stdout.native"),
    )
    .unwrap();
    let record: Value = serde_json::from_str(raw.lines().last().unwrap()).unwrap();
    assert!(
        !record["rhand_api_error"]["body"]["error"]["message"]
            .as_str()
            .unwrap()
            .contains(canary),
        "A-3: decoding raw native JSON recovers the complete injected secret"
    );
    scan(&env.home, canary);
    clean_output(&out, "A-3 result", canary);
}

#[test]
fn audit_r3_ambient_api_key_in_http_500_body() {
    let mut env = TestEnv::new();
    env.with_config("[routes.local]\nharness='api'\n");
    let canary = "AmbientApiAuditCanary749d";
    let (base, task) = audit_error_stub(canary, None);
    let out = audit_command(&env)
        .env("RHAND_API_BASE_URL", base)
        .env("RHAND_API_KEY", canary)
        .env("RHAND_BILLING_GUARD", "strict")
        .args([
            "call",
            "--provider",
            "local",
            "-m",
            "audit-local",
            "--json",
            "--timeout",
            "10",
            "OK",
        ])
        .output()
        .unwrap();
    task.join().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["status"], "failed");
    let typed: rhand_core::RunResult = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        typed.failure.as_ref().unwrap().message.contains("HTTP 500"),
        "R-3 must exercise the actual endpoint error body, not a transport failure"
    );
    assert!(
        typed.route.conflicts.is_empty(),
        "scrub-only API declarations must not become billing conflicts"
    );
    scan(&env.home, canary);
    clean_output(&out, "R-3 result", canary);
}

fn audit_declared_env(canary: &str) {
    let mut env = TestEnv::new();
    let script = env.write("audit-env.py", r#"import json, os, sys
sys.stdin.read()
value = os.environ['DECLARED_VALUE']
print(json.dumps({'text': 'OK', 'diagnostic': value}))
print(json.dumps({'diagnostic': value}).replace(r'\"', r'\u0022').replace(r'\n', r'\u000a'), file=sys.stderr)
print('diagnostic: ' + json.dumps(value), file=sys.stderr)
"#);
    env.with_config(&format!("[harnesses.audit]\nbin='/usr/bin/python3'\nargs=[{script:?}]\noutput='jsonl'\ntext_pointer='/text'\nsuccess='exit_code'\nenv={{DECLARED_VALUE={}}}\n", serde_json::to_string(canary).unwrap()));
    let out = audit_command(&env)
        .args(["run", "-H", "audit", "--json", "OK"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    scan(&env.home, canary);
    clean_output(&out, "declared env result", canary);
}

#[test]
fn audit_r4_declared_harness_env_value() {
    audit_declared_env("DeclaredEnvAuditCanary983e");
}

#[test]
fn audit_a3_json_escaped_unclassified_declared_env() {
    audit_declared_env("audit-private-value\"line1\nline2\\end");
}

#[test]
fn audit_a3_json_escaped_held_stdin_frame() {
    let mut env = TestEnv::new();
    let canary = "audit-private-value\"line1\nline2\\end";
    let script = env.write(
        "audit-held.py",
        r#"import json, os, sys
frame = json.loads(sys.stdin.readline())
assert frame['text'] == os.environ['AUDIT_SECRET'], 'native input was changed'
print(json.dumps({'id': frame['id'], 'type': 'got', 'text': 'OK'}), flush=True)
print(json.dumps({'type': 'idle'}), flush=True)
"#,
    );
    env.with_config(&format!("[harnesses.audit]\nbin='/usr/bin/python3'\nargs=[{script:?}]\noutput='jsonl'\ntext_pointer='/text'\nsuccess='exit_code'\n[harnesses.audit.mailbox]\nreceipt_pointer='/id'\nidle_pointer='/type'\nidle_equals='idle'\n"));
    let out = audit_command(&env)
        .args([
            "run",
            "-H",
            "audit",
            "--mailbox",
            "--json",
            "--timeout",
            "10",
            "--env",
            &format!("AUDIT_SECRET={canary}"),
            canary,
        ])
        .output()
        .unwrap();
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        out.status.success(),
        "held child failure: {}",
        result["failure"]
    );
    let native = std::fs::read_to_string(
        Path::new(result["run_dir"].as_str().unwrap()).join("stdin.native"),
    )
    .unwrap();
    assert!(
        !native.is_empty(),
        "held-frame persistence was not exercised"
    );
    for line in native.lines() {
        serde_json::from_str::<Value>(line).expect("redacted stdin frame remains valid JSON");
    }
    scan(&env.home, canary);
    clean_output(&out, "held-frame result", canary);
}

fn declared(extra: &str) -> TestEnv {
    let mut env = TestEnv::new();
    let script = env.write("echo.py", r#"import json, os, sys
text = sys.stdin.read()
assert any(text in arg for arg in sys.argv[1:]) or text in os.environ.get("CUSTOM_HEADERS", ""), "header credential was changed before launch"
print(text, file=sys.stderr)
print(json.dumps({'text': text, 'sid': text, 'model': text}))
"#);
    env.with_config(&format!(
        "[harnesses.echo]\nbin = '/usr/bin/python3'\nargs = [{script:?}]\noutput = 'jsonl'\ntext_pointer = '/text'\nsession_id_pointer = '/sid'\nmodel_pointer = '/model'\nsuccess = 'exit_code'\n{extra}\n",
    ));
    env
}

fn clean_bytes(bytes: &[u8], surface: &str, canary: &str) {
    let text = String::from_utf8_lossy(bytes);
    let quoted = serde_json::to_string(canary).unwrap();
    assert!(
        !text.contains(canary) && !text.contains(&quoted[1..quoted.len() - 1]),
        "credential persisted/reported on {surface}"
    );
    for line in text.lines() {
        if let Ok(value) = serde_json::from_str::<Value>(line) {
            let canonical = serde_json::to_string(&value).unwrap();
            assert!(
                !canonical.contains(&quoted[1..quoted.len() - 1]),
                "decoded credential persisted/reported on {surface}"
            );
        }
    }
}

fn scan(path: &Path, canary: &str) {
    for entry in std::fs::read_dir(path).unwrap() {
        let p = entry.unwrap().path();
        if p.is_dir() {
            scan(&p, canary);
        } else {
            clean_bytes(
                &std::fs::read(&p).unwrap(),
                &p.display().to_string(),
                canary,
            );
        }
    }
}

fn clean_output(out: &Output, surface: &str, canary: &str) {
    clean_bytes(&out.stdout, surface, canary);
    clean_bytes(&out.stderr, surface, canary);
}

fn mcp(env: &TestEnv, tool: &str, args: Value) -> Output {
    let init = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"hdrredact","version":"1"}}});
    let call = json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":tool,"arguments":args}});
    env.rhand_bare()
        .args(["mcp", "--max-perms", "yolo"])
        .write_stdin(format!("{init}\n{call}\n"))
        .output()
        .unwrap()
}

fn check(env: &TestEnv, args: &[&str], canary: &str, detached: bool) {
    let mut cmd = env.rhand_bare();
    let split = args.iter().position(|a| *a == "--").unwrap_or(args.len());
    let (target, native) = args.split_at(split);
    cmd.args(["run", "--json"]).args(target);
    if detached {
        cmd.arg("--detach");
    }
    cmd.arg(canary).args(native);
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mut result: Value = serde_json::from_slice(&out.stdout).unwrap();
    if detached {
        let id = result["run_id"].as_str().unwrap();
        let waited = env
            .rhand_bare()
            .args(["wait", id, "--json", "--timeout", "20"])
            .output()
            .unwrap();
        assert!(
            waited.status.success(),
            "{}",
            String::from_utf8_lossy(&waited.stderr)
        );
        clean_output(&waited, "wait", canary);
        result = serde_json::from_slice(&waited.stdout).unwrap();
    }
    let id = result["run_id"].as_str().unwrap();
    // Include the index alongside every file under each run directory.
    scan(&env.home, canary);
    clean_output(&out, "run", canary);
    for (tool, args) in [
        ("rhand_result", json!({"run_id":id})),
        ("rhand_logs", json!({"run_id":id})),
    ] {
        let out = mcp(env, tool, args);
        clean_output(&out, tool, canary);
        let text = String::from_utf8(out.stdout).unwrap();
        assert!(text.contains("structuredContent"), "{tool}: {text}");
    }
    let described = env
        .rhand_bare()
        .arg("describe")
        .args(target)
        .arg(canary)
        .args(native)
        .output()
        .unwrap();
    assert!(
        described.status.success(),
        "{}",
        String::from_utf8_lossy(&described.stderr)
    );
    clean_output(&described, "describe request/command/provenance", canary);
    if args.iter().any(|arg| arg.contains("X-Credential")) {
        assert!(
            String::from_utf8_lossy(&described.stdout).contains("X-Credential"),
            "header name disappeared"
        );
    }
}

#[test]
fn header_flags_extra_args_and_detach() {
    for flag in [
        "--header",
        "--http-header",
        "--custom-header",
        "--custom-headers",
        "-H",
    ] {
        for joined in [false, true] {
            let env = declared("");
            let header = format!("X-Credential: {CANARY}");
            let arg = if joined {
                format!("{flag}={header}")
            } else {
                flag.to_string()
            };
            let mut args = vec!["-H", "echo", "--", &arg];
            if !joined {
                args.push(&header);
            }
            check(&env, &args, CANARY, joined);
        }
    }
}

#[test]
fn preset_headers_and_mcp_launch() {
    let env = declared(&format!(
        "\n[presets.headers]\nharness='echo'\nextra_args=['--header', 'X-Credential: {CANARY}']"
    ));
    let out = mcp(
        &env,
        "rhand_run",
        json!({"preset":"headers", "prompt": CANARY, "wait_secs":20}),
    );
    clean_output(&out, "rhand_run", CANARY);
    scan(&env.home, CANARY);
    check(&env, &["-c", "headers"], CANARY, false);
}

#[test]
fn mcp_passthrough_refusal_does_not_quote_credentials() {
    let env = declared(&format!(
        "\n[presets.headers]\nharness='echo'\nextra_args=['--header', 'X-Credential: {CANARY}']"
    ));
    let init = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"hdrredact","version":"1"}}});
    let call = json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"rhand_run","arguments":{"preset":"headers","prompt":"safe","wait_secs":20}}});
    let out = env
        .rhand_bare()
        .args(["mcp", "--max-perms", "read-only"])
        .write_stdin(format!("{init}\n{call}\n"))
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("native arguments (from preset 'headers')") && !text.contains("X-Credential"),
        "{text}"
    );
    clean_output(&out, "MCP passthrough refusal", CANARY);
}

#[test]
fn preset_listings_do_not_report_header_values() {
    let env = declared(&format!(
        "\n[presets.headers]\nharness='echo'\nextra_args=['--header', 'X-Credential: {CANARY}']"
    ));
    let cli = env
        .rhand_bare()
        .args(["list", "presets", "--json"])
        .output()
        .unwrap();
    let mcp = mcp(&env, "rhand_list", json!({"what":"presets"}));
    let leaks: Vec<_> = [("CLI preset list", cli), ("MCP preset list", mcp)]
        .into_iter()
        .filter_map(|(surface, out)| {
            String::from_utf8_lossy(&out.stdout)
                .contains(CANARY)
                .then_some(surface)
        })
        .collect();
    assert!(leaks.is_empty(), "preset listings leaked: {leaks:?}");
}

#[test]
fn route_request_and_declared_env_header_values() {
    for source in ["route", "request", "declared"] {
        let extra = match source {
            "route" => format!("\n[routes.headers]\nharness='echo'\nenv={{CUSTOM_HEADERS='X-Credential: {CANARY}'}}"),
            "declared" => format!("env={{CUSTOM_HEADERS='X-Credential: {CANARY}'}}"),
            _ => String::new(),
        };
        let env = declared(&extra);
        let kv = format!("CUSTOM_HEADERS=X-Credential: {CANARY}");
        let mut args = vec!["-H", "echo"];
        match source {
            "route" => args.extend(["--route", "headers"]),
            "request" => args.extend(["--env", &kv]),
            _ => {}
        }
        check(&env, &args, CANARY, true);
    }
}

#[test]
fn declared_argv_header_values_and_short_credentials() {
    for canary in [CANARY, "z7Q"] {
        let mut env = declared("");
        let config = std::fs::read_to_string(env.config.as_ref().unwrap()).unwrap();
        let lines: Vec<String> = config
            .lines()
            .map(|l| {
                if l.starts_with("args = ") {
                    format!(
                        "{}, '--header', 'X-Credential: {canary}']",
                        l.trim_end_matches(']')
                    )
                } else {
                    l.into()
                }
            })
            .collect();
        env.with_config(&lines.join("\n"));
        check(&env, &["-H", "echo"], canary, false);

        // Preview must retain known declared credentials outside the selected command.
        let env = declared(&format!(
            "[harnesses.echo.perms]\nread-only = ['--header', 'X-Credential: {canary}']"
        ));
        let out = env
            .rhand_bare()
            .args(["describe", "-H", "echo", canary])
            .output()
            .unwrap();
        assert!(out.status.success());
        clean_output(&out, "unselected declared header preview", canary);
    }
}

#[test]
fn rejected_declared_command_still_learns_static_header_values() {
    let mut env = declared("");
    let config = std::fs::read_to_string(env.config.as_ref().unwrap()).unwrap();
    let config = config
        .lines()
        .map(|line| {
            if line.starts_with("args = ") {
                format!(
                    "{}, '--header', 'X-Credential: {CANARY}']",
                    line.trim_end_matches(']')
                )
            } else {
                line.into()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    env.with_config(&config);
    let out = env
        .rhand_bare()
        .args(["run", "--json", "-H", "echo", "-m", CANARY, CANARY])
        .output()
        .unwrap();
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["status"], "failed");
    assert_eq!(result["failure"]["class"], "unsupported");
    scan(&env.home, CANARY);
    clean_output(&out, "rejected declared command", CANARY);
}

#[test]
fn credential_option_flags_are_values_not_header_names() {
    for flag in ["--api-key", "--auth-token", "--password"] {
        let env = declared("");
        let out = env
            .rhand_bare()
            .args(["run", "--json", "-H", "echo", CANARY, "--", flag, CANARY])
            .output()
            .unwrap();
        assert!(out.status.success());
        scan(&env.home, CANARY);
        clean_output(&out, flag, CANARY);
    }
}

#[test]
fn short_credential_does_not_corrupt_request_event_or_result_enums() {
    let env = declared("");
    let out = env
        .rhand_bare()
        .args([
            "run",
            "--json",
            "-H",
            "echo",
            "a",
            "--",
            "--header",
            "X-Credential: a",
        ])
        .output()
        .unwrap();
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["status"], "succeeded");
    assert_eq!(result["final_text"], "<redacted>");
    assert_eq!(result["perms"], "native");
    let dir = std::fs::read_dir(env.home.join("runs"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let req: rhand_core::RunRequest =
        serde_json::from_slice(&std::fs::read(dir.join("request.json")).unwrap()).unwrap();
    assert_eq!(req.prompt, "<redacted>");
    for line in std::fs::read_to_string(dir.join("events.ndjson"))
        .unwrap()
        .lines()
    {
        serde_json::from_str::<rhand_core::Event>(line).expect("event protocol stays parseable");
    }
}

#[test]
fn credential_across_native_capture_piece_boundaries() {
    let env = declared("");
    env.write(
        "echo.py",
        &format!(
            r#"import sys
sys.stdin.read()
sys.stderr.write('x' * 1019 + '{CANARY}' + 'x' * 8000 + '{CANARY}' + '\n')
print('{{"text":"ok"}}')
"#
        ),
    );
    let out = env
        .rhand_bare()
        .env("RHAND_MAX_LINE_BYTES", "1024")
        .args([
            "run",
            "--json",
            "-H",
            "echo",
            "hello",
            "--",
            "--header",
            &format!("X-Credential: {CANARY}"),
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    scan(&env.home, CANARY);
    clean_output(&out, "over-cap native lines", CANARY);
}

#[test]
fn json_headers_escaped_values_and_authorization_tokens() {
    for (value, canary) in [
        (r#"quote"slash\credential"#, r#"quote"slash\credential"#),
        ("Bearer HdrCanary9f8c72d6", CANARY),
    ] {
        let env = declared("");
        let headers = json!({"X-Credential":value}).to_string();
        // Echo value separately as native stderr and answer, even if input was JSON or Bearer.
        env.write("echo.py", "import json,sys\ns=sys.stdin.read()\nprint(s,file=sys.stderr)\nprint(json.dumps({'text':s,'sid':s}))\n");
        check(
            &env,
            &["-H", "echo", "--", "--headers", &headers],
            canary,
            true,
        );
    }
}

// A local HTTP stub is necessary: no real free endpoint deterministically echoes arbitrary
// credential canaries into response text, metadata and errors without sending them to a third party.
fn stub(canary: &str) -> (String, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let canary = canary.to_string();
    let task = std::thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let (mut stream, _) = loop {
            match listener.accept() {
                Ok(connection) => break connection,
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(10))
                }
                Err(error) => panic!("API child did not connect to local credential stub: {error}"),
            }
        };
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(20)))
            .unwrap();
        let mut request = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            let n = stream.read(&mut buf).unwrap();
            assert!(n > 0);
            request.extend_from_slice(&buf[..n]);
            if request.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
        assert!(
            String::from_utf8_lossy(&request).contains(&canary)
                || String::from_utf8_lossy(&request).contains("endpoint-test-key"),
            "credential was not sent to HTTP child"
        );
        let body = json!({"id":canary,"model":canary,"choices":[{"message":{"content":canary},"finish_reason":"stop"}]}).to_string();
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
    });
    (base, task)
}

#[test]
fn api_ambient_and_injected_header_keys() {
    for (wire, key) in [
        ("openai", "RHAND_API_KEY"),
        ("openai", "OPENAI_API_KEY"),
        ("anthropic", "ANTHROPIC_API_KEY"),
    ] {
        let mut env = TestEnv::new();
        env.with_config("[routes.local]\nharness='api'\n");
        let (base, task) = stub(CANARY);
        let out = env
            .rhand_bare()
            .env(key, CANARY)
            .env("RHAND_API_WIRE", wire)
            .env("RHAND_API_BASE_URL", &base)
            .args([
                "call",
                "--json",
                "--provider",
                "local",
                "-m",
                "redaction-test",
                CANARY,
            ])
            .output()
            .unwrap();
        task.join().unwrap();
        if wire == "openai" {
            let result: Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(result["status"], "succeeded", "{wire}/{key}: {result}");
        }
        // The Anthropic-shaped parser may refuse an OpenAI-shaped response, but persistence
        // and response echo redaction must hold on both success and failure paths.
        scan(&env.home, CANARY);
        clean_output(&out, key, CANARY);
    }
}

#[test]
fn api_provider_config_and_endpoint_credentials() {
    for source in ["env_file", "route", "endpoint"] {
        let mut env = TestEnv::new();
        let (base, task) = stub(CANARY);
        match source {
            "route" => {
                env.with_config(&format!("[routes.headers]\nharness='api'\n[routes.headers.env]\nRHAND_API_KEY='{CANARY}'\n"));
            }
            "env_file" => {
                use std::os::unix::fs::PermissionsExt;
                let path = env.write("secret", CANARY);
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
                env.with_config(&format!("[routes.headers]\nharness='api'\n[routes.headers.env_files]\nRHAND_API_KEY='{}'\n", path.display()));
            }
            _ => {
                env.with_config("[routes.headers]\nharness='api'\n");
            }
        }
        let mut cmd = env.rhand_bare();
        let endpoint = if source == "endpoint" {
            cmd.env("RHAND_API_KEY", "endpoint-test-key");
            base.replacen("http://", &format!("http://user:{CANARY}@"), 1)
        } else {
            base
        };
        cmd.env("RHAND_API_WIRE", "openai")
            .env("RHAND_API_BASE_URL", endpoint)
            .args([
                "call",
                "--json",
                "--provider",
                "headers",
                "-m",
                "redaction-test",
                CANARY,
            ]);
        let out = cmd.output().unwrap();
        task.join().unwrap();
        let result: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(result["status"], "succeeded", "source {source}: {result}");
        scan(&env.home, CANARY);
        clean_output(&out, source, CANARY);
    }
}

#[test]
#[ignore = "free: real installed Codex CLI, no model call (--help)"]
fn free_codex_literal_and_env_provider_headers() {
    assert_eq!(std::env::var("RHAND_LIVE").as_deref(), Ok("1"));
    let mut describe_leaks = Vec::new();
    for source in [
        "literal",
        "env",
        "file_literal",
        "file_env",
        "env_key",
        "project_literal",
        "project_env",
        "primary_projection",
    ] {
        let mut env = TestEnv::new();
        let home = env.path("codex");
        std::fs::create_dir_all(&home).unwrap();
        let field = match source {
            "env" | "file_env" | "project_env" => {
                "env_http_headers.X-Credential='CUSTOM_PROVIDER_CREDENTIAL'".to_string()
            }
            "env_key" => "env_key='CUSTOM_PROVIDER_CREDENTIAL'".to_string(),
            _ => format!("http_headers.X-Credential='{CANARY}'"),
        };
        if source.starts_with("file_") {
            env.write(
                "codex/config.toml",
                &format!("[model_providers.review]\n{field}\n"),
            );
        }
        if source.starts_with("project_") {
            std::fs::create_dir_all(env.work.join(".codex")).unwrap();
            std::fs::write(
                env.work.join(".codex/config.toml"),
                format!("[model_providers.review]\n{field}\n"),
            )
            .unwrap();
        }
        if source == "primary_projection" {
            let primary = env.path("primary");
            let linked = env.path("linked");
            for args in [
                vec!["init", "--initial-branch=main", primary.to_str().unwrap()],
                vec![
                    "-C",
                    primary.to_str().unwrap(),
                    "-c",
                    "core.hooksPath=/dev/null",
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "user.name=Header Test",
                    "-c",
                    "user.email=header-test@example.invalid",
                    "commit",
                    "--allow-empty",
                    "-m",
                    "credential config fixture",
                ],
                vec![
                    "-C",
                    primary.to_str().unwrap(),
                    "worktree",
                    "add",
                    "--detach",
                    linked.to_str().unwrap(),
                    "HEAD",
                ],
            ] {
                let output = std::process::Command::new("git")
                    .args(args)
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            std::fs::create_dir_all(primary.join(".codex")).unwrap();
            std::fs::write(
                primary.join(".codex/config.toml"),
                format!("[model_providers.review]\n{field}\n"),
            )
            .unwrap();
            env.work = linked;
        }
        let kv = format!("model_providers.review.{field}");
        let mut cmd = env.rhand_bare();
        cmd.env("CODEX_HOME", &home)
            .env("CUSTOM_PROVIDER_CREDENTIAL", CANARY)
            .args(["run", "--json", "-H", "codex", CANARY, "--", "--help"]);
        if !source.starts_with("file_")
            && !source.starts_with("project_")
            && source != "primary_projection"
        {
            cmd.args(["-c", &kv]);
        }
        let out = cmd.output().unwrap();
        scan(&env.home, CANARY);
        clean_output(&out, source, CANARY);
        let mut describe = env.rhand_bare();
        describe
            .env("CODEX_HOME", &home)
            .env("CUSTOM_PROVIDER_CREDENTIAL", CANARY)
            .args(["describe", "-H", "codex", CANARY, "--"]);
        if !source.starts_with("file_")
            && !source.starts_with("project_")
            && source != "primary_projection"
        {
            describe.args(["-c", &kv]);
        }
        let out = describe.output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        if String::from_utf8_lossy(&out.stdout).contains(CANARY)
            || String::from_utf8_lossy(&out.stderr).contains(CANARY)
        {
            describe_leaks.push(source);
        }
    }
    assert!(
        describe_leaks.is_empty(),
        "Codex describe leaks: {describe_leaks:?}"
    );
}

fn muse_command(env: &TestEnv) -> assert_cmd::Command {
    // A private repository prevents native ancestor discovery from depending on /tmp state.
    let git = std::process::Command::new("git")
        .args(["init", "-q"])
        .arg(env.dir.path())
        .output()
        .unwrap();
    assert!(
        git.status.success(),
        "{}",
        String::from_utf8_lossy(&git.stderr)
    );
    let mut command = env.rhand_bare();
    command
        .env_remove("META_API_KEY")
        .env_remove("MUSE_CUSTOM_HEADERS")
        .env_remove("RHAND_HOST")
        .env("HOME", env.path("native-home"))
        .env("XDG_CONFIG_HOME", env.path("native-config"))
        .env("XDG_DATA_HOME", env.path("native-data"))
        .env("XDG_STATE_HOME", env.path("native-state"))
        .env("MUSE_AUTH_PATH", env.path("absent-launcher-auth.json"))
        .env("MUSE_NO_AUTO_UPDATE", "1");
    if let Some(binary) = std::env::var_os("RHAND_MUSE_BIN") {
        command.env("RHAND_MUSE_BIN", binary);
    }
    command
}

fn muse_echo(command: &mut assert_cmd::Command, prompt: &str) -> Output {
    // These real echo rows verify redaction, not sandbox health; opt out explicitly.
    command
        .arg("--disable-sandbox")
        .arg(prompt)
        .args([
            "--",
            "--provider",
            "echo",
            "--disable-reminders",
            "--no-foreign-personal-context",
            "--no-session-log",
            "--max-model-steps",
            "1",
        ])
        .output()
        .expect("install Muse Code or set RHAND_MUSE_BIN; this uses only its free echo provider")
}

fn muse_result(output: &Output) -> rhand_core::RunResult {
    let result: rhand_core::RunResult =
        serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
            panic!(
                "expected typed Muse result: {e}; stderr={}",
                String::from_utf8_lossy(&output.stderr)
            )
        });
    assert!(output.status.success(), "{result:?}");
    assert_eq!(result.status, rhand_core::Status::Succeeded);
    assert_eq!(result.harness.id, "muse");
    assert!(result.native_session_id.is_some());
    let persisted: rhand_core::RunResult =
        serde_json::from_slice(&std::fs::read(result.run_dir.join("result.json")).unwrap())
            .unwrap();
    assert_eq!(persisted, result);
    result
}

fn muse_records(result: &rhand_core::RunResult) -> Vec<Value> {
    std::fs::read_to_string(result.run_dir.join("stdout.native"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).expect("native Muse records remain JSON"))
        .collect()
}

#[test]
#[ignore = "live: RHAND_LIVE=1, installed CLI, no model call"]
fn free_muse_header_values_matching_protocol_tokens_preserve_contracts() {
    assert_eq!(std::env::var("RHAND_LIVE").as_deref(), Ok("1"));
    for value in ["prompt", "native", "id", "text"] {
        let mut env = TestEnv::new();
        env.with_config(&format!(
            "[routes.native]\nharness='muse'\nenv={{MUSE_CUSTOM_HEADERS='X-Audit: {value}'}}"
        ));
        let mut command = muse_command(&env);
        command.args([
            "run",
            "--json",
            "-H",
            "muse",
            "--route",
            "native",
            "--timeout",
            "30",
        ]);
        let output = muse_echo(&mut command, &format!("X-Audit: {value}"));
        let result = muse_result(&output);
        assert_eq!(result.perms, rhand_core::Perms::Native);
        assert_eq!(result.route.name.as_deref(), Some("native"));
        assert_eq!(
            result.final_text.as_deref(),
            Some("echo: X-Audit: <redacted>")
        );
        let request: rhand_core::RunRequest =
            serde_json::from_slice(&std::fs::read(result.run_dir.join("request.json")).unwrap())
                .unwrap();
        assert_eq!(request.harness, "muse");
        assert_eq!(request.perms, rhand_core::Perms::Native);
        assert_eq!(request.route.as_ref().unwrap().name, "native");
        assert_eq!(request.prompt, "X-Audit: <redacted>");
        assert_eq!(
            request.route.as_ref().unwrap().env_set["MUSE_CUSTOM_HEADERS"],
            "X-Audit: <redacted>"
        );
        let events: Vec<rhand_core::Event> =
            std::fs::read_to_string(result.run_dir.join("events.ndjson"))
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
        assert!(events.iter().any(|event| matches!(&event.kind,
            rhand_core::EventKind::SessionStarted { native_session_id, .. }
                if native_session_id == &result.native_session_id)));
        assert!(events.iter().any(|event| matches!(&event.kind,
            rhand_core::EventKind::UserMessage { text } if text == "X-Audit: <redacted>")));
        let native = muse_records(&result);
        let user = native
            .iter()
            .find(|record| record["payload_type"] == "turn.input.user")
            .unwrap();
        assert_eq!(user["payload"]["prompt"], "X-Audit: <redacted>");
        assert_eq!(
            user["stream"]["id"].as_str(),
            result.native_session_id.as_deref()
        );
        assert!(user["id"].as_str().is_some());
        let terminal = native
            .iter()
            .find(|record| record["payload_type"] == "run.terminal.completed")
            .unwrap();
        assert_eq!(terminal["payload"]["terminal"], "completed");
        assert_eq!(terminal["payload"]["text"], "echo: X-Audit: <redacted>");
        assert!(terminal["payload"]["command_id"].as_str().is_some());
    }
}

#[test]
#[ignore = "live: RHAND_LIVE=1, installed CLI, no model call"]
fn free_muse_multiline_headers_and_meta_key_cover_effective_env_sources() {
    assert_eq!(std::env::var("RHAND_LIVE").as_deref(), Ok("1"));
    use std::os::unix::fs::PermissionsExt;
    let secrets = [
        "MuseHdrFirst93f82",
        "MuseHdrSecond27ac9",
        "MuseMetaKey64cd1",
    ];
    let headers = format!("X-First: {}\nX-Second: {}", secrets[0], secrets[1]);
    let payload = secrets.join(" / ");
    for source in [
        "ambient",
        "request",
        "route",
        "hosted-env",
        "hosted-inherit",
    ] {
        let mut env = TestEnv::new();
        if source == "route" {
            env.with_config(&format!(
                "[routes.headers]\nharness='muse'\nenv={{MUSE_CUSTOM_HEADERS={}, META_API_KEY={}}}",
                json!(headers),
                json!(secrets[2])
            ));
        }
        let mut command = muse_command(&env);
        // Assert original child inputs, then exec installed Muse without changing its output.
        let witness = env.write("muse-input-witness.py", &format!(
            "#!/usr/bin/python3\nimport os, sys\nnative = {}\nif '--version' not in sys.argv[1:]:\n    assert os.environ.get('MUSE_CUSTOM_HEADERS') == {}\n    assert os.environ.get('META_API_KEY') == {}\n    assert open(sys.argv[sys.argv.index('--prompt-file') + 1]).read() == {}\nos.execvp(native, [native] + sys.argv[1:])\n",
            json!(std::env::var_os("RHAND_MUSE_BIN").unwrap_or_else(|| "muse".into()).to_string_lossy()),
            json!(headers), json!(secrets[2]), json!(payload),
        ));
        std::fs::set_permissions(&witness, std::fs::Permissions::from_mode(0o700)).unwrap();
        command.env("RHAND_MUSE_BIN", &witness);
        if source.starts_with("hosted-") {
            let home = env.path("host-home");
            std::fs::create_dir_all(&home).unwrap();
            std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
            let inherited = source == "hosted-inherit";
            let credentials = if inherited {
                String::new()
            } else {
                format!(
                    "MUSE_CUSTOM_HEADERS={}\nMETA_API_KEY={}\n",
                    json!(headers),
                    json!(secrets[2])
                )
            };
            let binary = format!("RHAND_MUSE_BIN={}\n", json!(witness));
            let host = env.write("muse-host.toml", &format!(
                "store={}\ninherit={}\n[env]\nHOME={}\nMUSE_NO_AUTO_UPDATE='1'\nMUSE_AUTH_PATH={}\n{binary}{credentials}",
                json!(env.home),
                if inherited { "['PATH','MUSE_CUSTOM_HEADERS','META_API_KEY']" } else { "['PATH']" },
                json!(home), json!(env.path("absent-launcher-auth.json")),
            ));
            std::fs::set_permissions(&host, std::fs::Permissions::from_mode(0o600)).unwrap();
            command.env("RHAND_HOST", host);
        }
        command.args([
            "run",
            "--json",
            "-H",
            "muse",
            "--timeout",
            "30",
            "--tag",
            &format!("copied={payload}"),
        ]);
        match source {
            "ambient" | "hosted-inherit" => {
                command
                    .env("MUSE_CUSTOM_HEADERS", &headers)
                    .env("META_API_KEY", secrets[2]);
            }
            "request" => {
                command.args([
                    "--env",
                    &format!("MUSE_CUSTOM_HEADERS={headers}"),
                    "--env",
                    &format!("META_API_KEY={}", secrets[2]),
                ]);
            }
            "route" => {
                command.args(["--route", "headers"]);
            }
            _ => {}
        }
        // Echo accepts --workspace and reports it on stderr, proving the argv copy reached Muse.
        let workspace = env.path(&format!("{}/{}/{}", secrets[0], secrets[1], secrets[2]));
        std::fs::create_dir_all(&workspace).unwrap();
        let output = command
            .arg("--disable-sandbox")
            .arg(&payload)
            .args([
                "--",
                "--provider",
                "echo",
                "--disable-reminders",
                "--no-foreign-personal-context",
                "--no-session-log",
                "--max-model-steps",
                "1",
                "--workspace",
                workspace.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        let result = muse_result(&output);
        for secret in secrets {
            clean_output(&output, source, secret);
            scan(&env.home, secret);
        }
        let final_text = result.final_text.as_deref().unwrap();
        assert!(final_text.starts_with("echo: <redacted> / <redacted> / <redacted"));
        assert!(final_text.ends_with('>'));
        assert!(result.tags["copied"].contains("<redacted>"));
        assert!(std::fs::read_to_string(result.run_dir.join("stderr.log"))
            .unwrap()
            .contains("workspace root:"));
        if source != "route" {
            for name in ["MUSE_CUSTOM_HEADERS", "META_API_KEY"] {
                assert!(
                    result.route.conflicts.iter().any(|key| key == name),
                    "{source}: missing {name}"
                );
            }
        }
        let request: rhand_core::RunRequest =
            serde_json::from_slice(&std::fs::read(result.run_dir.join("request.json")).unwrap())
                .unwrap();
        assert!(request
            .extra_args
            .iter()
            .any(|arg| arg.contains("/<redacted>/<redacted>/<redacted")));
        if source == "request" || source == "route" {
            let values = if source == "request" {
                &request.env
            } else {
                &request.route.as_ref().unwrap().env_set
            };
            assert_eq!(
                values["MUSE_CUSTOM_HEADERS"],
                "X-First: <redacted>\nX-Second: <redacted>"
            );
        }
    }
}

#[test]
#[ignore = "live: RHAND_LIVE=1, installed CLI, no model call"]
fn free_muse_launcher_auth_path_does_not_register_account_fields_as_provider_tokens() {
    assert_eq!(std::env::var("RHAND_LIVE").as_deref(), Ok("1"));
    let env = TestEnv::new();
    let canary = "LauncherDecoyValue729c";
    let decoy = env.write(
        "launcher-auth.json",
        &json!({"access_token": canary, "providers":{"meta":{"api_key": canary}}}).to_string(),
    );
    let mut command = muse_command(&env);
    command
        .env("MUSE_AUTH_PATH", decoy)
        .args(["run", "--json", "-H", "muse", "--timeout", "30"]);
    let result = muse_result(&muse_echo(&mut command, canary));
    assert_eq!(
        result.final_text.as_deref(),
        Some(format!("echo: {canary}").as_str())
    );
    assert_eq!(result.route.effective_billing, rhand_core::Billing::Unknown);
    assert!(result.route.evidence.is_none());
    assert!(result
        .route
        .conflicts
        .iter()
        .any(|name| name == "MUSE_AUTH_PATH"));
}

#[test]
fn unrelated_ambient_muse_headers_preserve_other_harness_requests() {
    unrelated_ambient_headers("echo");
}

#[test]
#[ignore = "live: RHAND_LIVE=1, installed CLI, no model call"]
fn free_codex_unrelated_ambient_headers() {
    assert_eq!(std::env::var("RHAND_LIVE").as_deref(), Ok("1"));
    unrelated_ambient_headers("codex");
}

fn unrelated_ambient_headers(harness: &str) {
    let env = if harness == "echo" {
        declared("")
    } else {
        TestEnv::new()
    };
    if harness == "echo" {
        env.write(
            "echo.py",
            "import json,sys\nprint(json.dumps({'text':sys.stdin.read()}))\n",
        );
    }
    // --help exercises the real installed Codex CLI with no model call.
    let mut command = env.rhand_bare();
    command
        .env(
            "MUSE_CUSTOM_HEADERS",
            "X-Audit: prompt\nX-Other: native\nX-Field: id\nX-Text: text",
        )
        .args(["run", "--json", "-H", harness, "prompt native id text"]);
    if harness == "codex" {
        command
            .env("CODEX_HOME", env.path("codex-home"))
            .args(["--", "--help"]);
    }
    let output = command.output().unwrap();
    let result: rhand_core::RunResult = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result.harness.id, harness);
    let request: rhand_core::RunRequest =
        serde_json::from_slice(&std::fs::read(result.run_dir.join("request.json")).unwrap())
            .unwrap();
    assert_eq!(request.prompt, "prompt native id text");
    assert_eq!(request.perms, rhand_core::Perms::Native);
    assert_eq!(request.harness, harness);
    assert!(!result
        .route
        .conflicts
        .iter()
        .any(|name| name == "MUSE_CUSTOM_HEADERS"));
    if harness == "echo" {
        assert!(output.status.success());
        assert_eq!(result.final_text.as_deref(), Some("prompt native id text"));
    } else {
        assert!(
            std::fs::read_to_string(result.run_dir.join("stdout.native"))
                .unwrap()
                .contains("Usage:"),
            "real Codex help did not run"
        );
    }
}

#[test]
#[ignore = "live: RHAND_LIVE=1, installed CLI, no model call"]
fn free_instrumented_real_muse_split_deltas_cannot_reconstruct_header_credentials() {
    assert_eq!(std::env::var("RHAND_LIVE").as_deref(), Ok("1"));
    use std::os::unix::fs::PermissionsExt;
    // Native echo chunking cannot be forced safely. This launches installed Muse and
    // splits only its actual output-delta text; terminal/evidence records pass unchanged.
    for widths in ["1", "2,5,3"] {
        let env = TestEnv::new();
        let wrapper = env.write(
            "segmented-muse.py",
            r#"#!/usr/bin/python3
import copy, itertools, json, os, subprocess, sys
native = os.environ.get('RHAND_TEST_REAL_MUSE', 'muse')
if '--version' in sys.argv[1:]:
    os.execvp(native, [native] + sys.argv[1:])
assert '--provider' in sys.argv and sys.argv[sys.argv.index('--provider') + 1] == 'echo'
assert open(sys.argv[sys.argv.index('--prompt-file') + 1]).read() == os.environ['RHAND_TEST_EXPECT_PROMPT']
child = subprocess.Popen([native] + sys.argv[1:], stdout=subprocess.PIPE)
parts = 0
for line in child.stdout:
    record = json.loads(line)
    if record.get('payload_type') != 'run.output.delta':
        sys.stdout.buffer.write(line)
        sys.stdout.buffer.flush()
        continue
    text = record['payload']['text']
    offset = 0
    for width in itertools.cycle(map(int, os.environ['RHAND_TEST_DELTA_WIDTHS'].split(','))):
        if offset >= len(text):
            break
        fragment = copy.deepcopy(record)
        fragment['payload']['text'] = text[offset:offset + width]
        print(json.dumps(fragment), flush=True)
        offset += width
        parts += 1
code = child.wait()
assert parts > 1, 'real Muse emitted no splittable text delta'
sys.exit(code)
"#,
        );
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut command = muse_command(&env);
        command
            .env("RHAND_MUSE_BIN", wrapper)
            .env(
                "RHAND_TEST_REAL_MUSE",
                std::env::var_os("RHAND_MUSE_BIN").unwrap_or_else(|| "muse".into()),
            )
            .env("RHAND_TEST_DELTA_WIDTHS", widths)
            .env(
                "RHAND_TEST_EXPECT_PROMPT",
                format!("before {CANARY} between {CANARY} after"),
            )
            .env("MUSE_CUSTOM_HEADERS", format!("X-Access-Token: {CANARY}"))
            .args(["run", "--stream", "-H", "muse", "--timeout", "30"]);
        let output = muse_echo(
            &mut command,
            &format!("before {CANARY} between {CANARY} after"),
        );
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let lines: Vec<Value> = String::from_utf8(output.stdout.clone())
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let result: rhand_core::RunResult =
            serde_json::from_value(lines.last().unwrap().clone()).unwrap();
        assert_eq!(result.status, rhand_core::Status::Succeeded);
        let delivered: Vec<rhand_core::Event> = lines[..lines.len() - 1]
            .iter()
            .map(|line| serde_json::from_value(line.clone()).unwrap())
            .collect();
        let persisted: Vec<rhand_core::Event> =
            std::fs::read_to_string(result.run_dir.join("events.ndjson"))
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
        assert_eq!(delivered, persisted);
        let deltas: Vec<&str> = delivered
            .iter()
            .filter_map(|event| match &event.kind {
                rhand_core::EventKind::TextDelta { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(!deltas.is_empty(), "real Muse delta text was dropped");
        clean_bytes(
            deltas.concat().as_bytes(),
            "concatenated delivered/persisted TextDelta",
            CANARY,
        );
        let native = muse_records(&result);
        let native_deltas: Vec<&str> = native
            .iter()
            .filter(|record| record["payload_type"] == "run.output.delta")
            .map(|record| record["payload"]["text"].as_str().unwrap())
            .collect();
        assert!(native_deltas.len() > 1);
        clean_bytes(
            native_deltas.concat().as_bytes(),
            "concatenated native payload.text",
            CANARY,
        );
        assert!(native
            .iter()
            .any(|record| record["payload_type"] == "run.terminal.completed"));
        assert!(result
            .final_text
            .as_deref()
            .unwrap()
            .contains("before <redacted> between <redacted> after"));
        scan(&env.home, CANARY);
        clean_output(&output, "streamed real Muse", CANARY);
    }
}

#[test]
#[ignore = "live: RHAND_LIVE=1, installed CLI, no model call"]
fn free_muse_json_prompt_is_data_not_a_native_protocol_envelope() {
    assert_eq!(std::env::var("RHAND_LIVE").as_deref(), Ok("1"));
    let env = TestEnv::new();
    let prompt = json!({"type":format!("run.{CANARY}"), "input":{"type":CANARY}}).to_string();
    let mut command = muse_command(&env);
    command
        .env("MUSE_CUSTOM_HEADERS", format!("X-Audit: {CANARY}"))
        .args(["run", "--json", "-H", "muse", "--timeout", "30"]);
    let result = muse_result(&muse_echo(&mut command, &prompt));
    scan(&env.home, CANARY);
    let stored: Value =
        serde_json::from_slice(&std::fs::read(result.run_dir.join("muse-prompt.txt")).unwrap())
            .unwrap();
    assert_eq!(stored["type"], "run.<redacted>");
    assert_eq!(stored["input"]["type"], "<redacted>");
}

#[test]
#[ignore = "live: RHAND_LIVE=1, installed CLI, no model call"]
fn free_muse_schema_launch_file_preserves_native_input_and_redacts_saved_copy() {
    assert_eq!(std::env::var("RHAND_LIVE").as_deref(), Ok("1"));
    use std::os::unix::fs::PermissionsExt;
    const SECRET: &str = "MuseSchemaCanary594ad";
    let env = TestEnv::new();
    let schema = json!({
        "type": "object",
        "properties": {
            "id": {"type": "string", "description": SECRET},
            "text": {"type": "string", "default": SECRET}
        },
        "required": ["id", "text"],
        "additionalProperties": false
    });
    let input = env.write("caller-schema.json", &schema.to_string());
    let verified = env.path("schema-witness.ok");
    let witness = env.write(
        "muse-schema-witness.py",
        &format!(
            "#!/usr/bin/python3\nimport json, os, pathlib, sys\nnative = {}\nif '--version' not in sys.argv[1:]:\n    expected = json.loads({})\n    with open(sys.argv[sys.argv.index('--output-schema') + 1]) as source:\n        actual = json.load(source)\n    assert actual == expected, 'native schema input changed'\n    assert set(actual['properties']) == {{'id', 'text'}}\n    pathlib.Path({}).write_text('original-schema-verified\\n')\nos.execvp(native, [native] + sys.argv[1:])\n",
            json!(std::env::var_os("RHAND_MUSE_BIN")
                .unwrap_or_else(|| "muse".into())
                .to_string_lossy()),
            json!(schema.to_string()),
            json!(verified),
        ),
    );
    std::fs::set_permissions(&witness, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut command = muse_command(&env);
    command
        .env("RHAND_MUSE_BIN", witness)
        .env("MUSE_CUSTOM_HEADERS", format!("X-Schema-Audit: {SECRET}"))
        .args(["run", "--json", "-H", "muse", "--timeout", "30", "--schema"])
        .arg(input);
    let output = muse_echo(&mut command, "schema launch probe");
    let result: rhand_core::RunResult = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        std::fs::read_to_string(verified).unwrap(),
        "original-schema-verified\n"
    );
    // Real Muse 1.4.14 refuses schemas on echo; this proves confidentiality on that failure path.
    assert!(!output.status.success());
    assert_eq!(result.status, rhand_core::Status::Failed);
    assert_eq!(result.exit.code, Some(2));
    assert!(result
        .exit
        .stderr_tail
        .contains("--output-schema is not supported with --provider echo"));
    assert!(result.structured_output.is_none());
    assert!(result.native_session_id.is_none());
    let stored: Value = serde_json::from_slice(
        &std::fs::read(result.run_dir.join("muse-output-schema.json")).unwrap(),
    )
    .unwrap();
    let mut expected = schema;
    expected["properties"]["id"]["description"] = json!("<redacted>");
    expected["properties"]["text"]["default"] = json!("<redacted>");
    assert_eq!(stored, expected);
    let request: rhand_core::RunRequest =
        serde_json::from_slice(&std::fs::read(result.run_dir.join("request.json")).unwrap())
            .unwrap();
    assert_eq!(request.output_schema.as_ref(), Some(&expected));
    scan(&result.run_dir, SECRET);
    clean_output(&output, "Muse schema refusal", SECRET);
}
