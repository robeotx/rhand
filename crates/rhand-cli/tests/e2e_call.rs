//! R51 through the real binary and HTTP child, with a deterministic loopback provider.
mod common;

use common::TestEnv;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::time::Duration;

fn fixture(served: &'static str) -> (String, std::thread::JoinHandle<Value>) {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    server.set_nonblocking(true).unwrap();
    let url = format!("http://{}", server.local_addr().unwrap());
    let worker = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut socket = loop {
            match server.accept() {
                Ok((socket, _)) => break socket,
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(std::time::Instant::now() < deadline, "no HTTP request");
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(err) => panic!("{err}"),
            }
        };
        socket
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut reader = BufReader::new(&mut socket);
        let mut length = None;
        loop {
            let mut line = String::new();
            assert_ne!(reader.read_line(&mut line).unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            if let Some((key, value)) = line.split_once(':') {
                if key.eq_ignore_ascii_case("content-length") {
                    length = Some(value.trim().parse().unwrap());
                }
            }
        }
        let mut bytes = vec![0; length.unwrap()];
        reader.read_exact(&mut bytes).unwrap();
        let response = json!({"id":"fixture","model":served,"choices":[{"message":{"content":"hello"},"finish_reason":"stop"}]}).to_string();
        write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}", response.len()).unwrap();
        serde_json::from_slice(&bytes).unwrap()
    });
    (url, worker)
}

fn config(url: &str) -> String {
    format!(
        r#"
[routes.fixture]
harness = "api"
model = "native-default"
default_effort = "medium"
served_match = ["native-default-*"]
[routes.fixture.env]
RHAND_API_BASE_URL = "{url}"
RHAND_API_KEY = "fixture-credential"
RHAND_API_WIRE = "openai"
RHAND_API_MAX_TOKENS = "55"
"#
    )
}

#[test]
fn provider_effort_default_and_explicit_override() {
    for (override_args, effort, provenance) in [
        (&[][..], "medium", "route:fixture"),
        (&["-e", "low"][..], "low", "cli"),
    ] {
        let mut env = TestEnv::new();
        env.with_config(&config("http://127.0.0.1:1"));
        let out = env
            .rhand_bare()
            .args(["call", "describe", "--provider", "fixture"])
            .args(override_args)
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        let plan: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(plan["request"]["effort"], effort, "{plan}");
        assert_eq!(plan["provenance"]["effort"], provenance, "{plan}");
    }
}

#[test]
fn provider_served_pattern_applies_only_to_default_model() {
    for (args, served, expected_warning) in [
        (&[][..], "unexpected", true),
        (&["-m", "openai"][..], "openai", false),
    ] {
        let (url, worker) = fixture(served);
        let mut env = TestEnv::new();
        env.with_config(&config(&url));
        let output = env
            .rhand_bare()
            .args(["call", "--provider", "fixture", "--json"])
            .args(args)
            .arg("hi")
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        assert_eq!(
            worker.join().unwrap()["model"],
            if args.is_empty() {
                "native-default"
            } else {
                "openai"
            }
        );
        let result = common::parse_result(&output);
        assert_eq!(
            result
                .warnings
                .iter()
                .any(|w| w.contains("native-default-*")),
            expected_warning
        );
    }
}

#[test]
fn call_controls_and_durable_result_share_the_api_engine() {
    let (url, worker) = fixture("native-default-2026");
    let mut env = TestEnv::new();
    env.with_config(&config(&url));
    let output = env
        .rhand_bare()
        .args([
            "call",
            "--provider",
            "fixture",
            "--json",
            "--detach",
            "--system",
            "test system",
            "--max-tokens",
            "23",
            "--body",
            r#"{"temperature":0.2}"#,
            "--tag",
            "test=wire",
            "--on-settle",
            "printf settled > call-hook",
            "-",
        ])
        .write_stdin("test prompt")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let accepted: Value = serde_json::from_slice(&output).unwrap();
    let id = accepted["run_id"].as_str().unwrap();
    let result = env
        .rhand_bare()
        .args(["wait", id, "--timeout", "10"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let result = common::parse_result(&result);
    assert_eq!(result.harness.id, "api");
    assert_eq!(result.tags["test"], "wire");
    let body = worker.join().unwrap();
    assert_eq!(body["max_tokens"], 23);
    assert_eq!(body["reasoning_effort"], "medium");
    assert_eq!(body["temperature"], 0.2);
    assert_eq!(
        body["messages"],
        json!([{"role":"system","content":"test system"}, {"role":"user","content":"test prompt"}])
    );
    env.rhand_bare().args(["status", id]).assert().success();
    env.rhand_bare().args(["result", id]).assert().success();
    env.rhand_bare()
        .args(["runs", "--harness", "api", "--json"])
        .assert()
        .success()
        .stdout(predicates::str::contains(id));
    let native = std::fs::read_to_string(result.run_dir.join("stdout.native")).unwrap();
    let meta: Value = serde_json::from_str(native.lines().next().unwrap()).unwrap();
    assert!(meta["rhand_api_meta"]["body_keys"]
        .as_array()
        .unwrap()
        .contains(&json!("temperature")));
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while !env.work.join("call-hook").is_file() {
        assert!(
            std::time::Instant::now() < deadline,
            "missing settle hook marker"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    env.rhand_bare()
        .args(["run", "--resume-run", id, "hi"])
        .assert()
        .code(2)
        .stderr(predicates::str::contains("rhand call --provider fixture"));

    // Exercise an older request with the retired route spelling in its stored metadata.
    let request_path = result.run_dir.join("request.json");
    let mut prior: Value = serde_json::from_slice(&std::fs::read(&request_path).unwrap()).unwrap();
    prior["route"]["name"] = json!("minimax-api");
    prior["model"] = json!("MiniMax-M4");
    std::fs::write(request_path, serde_json::to_vec(&prior).unwrap()).unwrap();
    for verb in ["run", "describe"] {
        env.rhand_bare()
            .args([verb, "--resume-run", id, "hi"])
            .assert()
            .code(2)
            .stderr(predicates::str::contains(
                "rhand call --provider minimax -m MiniMax-M4",
            ));
    }
}

#[test]
fn retires_old_selectors_and_refuses_agent_entry_points() {
    let mut env = TestEnv::new();
    env.with_config(
        "[presets.raw-api]\nroute = 'openrouter'\n[roles.raw-api]\npreset = 'raw-api'\ncontext_ceiling = 90000\n",
    );
    for (selector, name, provider) in [
        ("-m", "minimax-api", "minimax"),
        ("-m", "deepseek-chat", "deepseek"),
        ("-c", "deepseek", "deepseek"),
        ("--route", "minimax-api", "minimax"),
        ("--route", "openai-api", "openai"),
        ("--route", "anthropic-api", "anthropic"),
    ] {
        env.rhand_bare()
            .args(["run", selector, name, "hi"])
            .assert()
            .code(2)
            .stderr(predicates::str::contains(format!(
                "rhand call --provider {provider}"
            )));
    }
    for verb in ["run", "describe"] {
        env.rhand_bare()
            .args([verb, "--route", "openrouter", "-m", "vendor/model", "hi"])
            .assert()
            .code(2)
            .stderr(predicates::str::contains(
                "rhand call --provider openrouter -m vendor/model",
            ));
        for (flag, target) in [
            ("-H", "api"),
            ("--route", "openrouter"),
            ("-c", "raw-api"),
            ("--role", "raw-api"),
        ] {
            env.rhand_bare()
                .args([verb, flag, target, "hi"])
                .assert()
                .code(2)
                .stderr(predicates::str::contains("rhand call --provider"));
        }
    }
}

#[test]
fn call_refuses_bad_providers_missing_models_and_owned_body_keys() {
    let mut env = TestEnv::new();
    env.with_config(&config("http://127.0.0.1:1"));
    for (provider, hint) in [
        ("not-a-provider", "not-a-provider"),
        ("minimax-in-claude", "agent"),
        ("openrouter", "-m"),
    ] {
        env.rhand_bare()
            .args(["call", "--provider", provider, "hi"])
            .assert()
            .code(2)
            .stderr(predicates::str::contains(hint));
    }
    for key in [
        "model",
        "messages",
        "system",
        "max_tokens",
        "max_completion_tokens",
        "response_format",
        "output_config",
        "text",
        "stream",
        "reasoning_effort",
        "enable_thinking",
        "reasoning_split",
        "prompt",
        "include",
        "max_tool_calls",
        "tool_resources",
        "container",
        "tools",
        "tool_choice",
        "functions",
        "plugins",
        "web_search_options",
        "background",
    ] {
        env.rhand_bare()
            .args([
                "call",
                "--provider",
                "fixture",
                "--body",
                &json!({key: true}).to_string(),
                "hi",
            ])
            .assert()
            .code(2)
            .stderr(predicates::str::contains(key));
    }
    env.rhand_bare()
        .args(["call", "--provider", "fixture", "--body", "[]", "hi"])
        .assert()
        .code(2)
        .stderr(predicates::str::contains("object"));
    assert!(std::fs::read_dir(env.home.join("runs"))
        .map_or(true, |mut entries| entries.next().is_none()));
}

#[test]
fn call_without_terminal_prompt_names_call_in_hint() {
    use std::os::fd::FromRawFd;

    let env = TestEnv::new();
    let (mut master, mut slave) = (-1, -1);
    // SAFETY: openpty returns two owned descriptors on success.
    let rc = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
    // SAFETY: both descriptors came from the successful openpty call.
    let (_master, slave) = unsafe {
        (
            std::fs::File::from_raw_fd(master),
            std::fs::File::from_raw_fd(slave),
        )
    };
    let output = std::process::Command::new(common::rhand_bin())
        .args(["call", "--provider", "deepseek"])
        .env_clear()
        .env("RHAND_HOME", &env.home)
        .env("RHAND_NO_USER_CONFIG", "1")
        .current_dir(&env.work)
        .stdin(slave)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains("rhand call --provider deepseek -"),
        "{stderr}"
    );
}

fn mcp(env: &TestEnv, tool: &str, args: Value) -> Value {
    let init = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"r51","version":"1"}}});
    let call = json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":tool,"arguments":args}});
    let out = env
        .rhand_bare()
        .arg("mcp")
        .write_stdin(format!("{init}\n{call}\n"))
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    String::from_utf8(out)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|line| line["id"] == 2)
        .unwrap()
}

#[test]
fn mcp_call_responds_and_agent_tools_refuse_api() {
    let (url, worker) = fixture("native-default-2026");
    let mut env = TestEnv::new();
    env.with_config(&config(&url));
    for tool in ["rhand_run", "rhand_start", "rhand_describe"] {
        let row = mcp(&env, tool, json!({"route":"fixture","prompt":"hi"}));
        assert!(
            row.to_string().contains("rhand call --provider fixture"),
            "{row}"
        );
    }
    for key in ["on_settle", "detach"] {
        let row = mcp(
            &env,
            "rhand_call",
            json!({"provider":"fixture","prompt":"hi",key:true}),
        );
        assert!(row.to_string().contains(key), "{row}");
    }
    let row = mcp(
        &env,
        "rhand_call",
        json!({
            "provider":"fixture","prompt":"hi","system":"system text","max_tokens":10,"body":{"temperature":0.3}
        }),
    );
    assert!(row.to_string().contains("succeeded"), "{row}");
    let body = worker.join().unwrap();
    assert_eq!(body["max_tokens"], 10);
    assert_eq!(body["temperature"], 0.3);
    assert_eq!(body["messages"][0]["content"], "system text");
}

#[test]
fn detached_call_preview_preserves_refusal_and_creates_no_run() {
    let env = TestEnv::new();
    let out = env
        .rhand_bare()
        .env("OPENAI_API_KEY", "offline-placeholder")
        .args([
            "call",
            "describe",
            "--provider",
            "openai",
            "-m",
            "example",
            "--detach",
            "--require-billing",
            "subscription",
            "--on-settle",
            "touch unexpected",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let plan: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        plan["detach_preview"],
        json!({"custody":"inherited","readiness_verified":false})
    );
    assert_eq!(plan["admission"], "refused");
    assert!(!env.work.join("unexpected").exists() && !env.home.join("runs").exists());
}
