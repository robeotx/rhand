//! Drives `run_child` end to end against a std TcpListener mock HTTP server, then feeds
//! the child's stdout through `ApiParser` (the same path the supervisor takes).

use rhand_api::parse::ApiParser;
use rhand_api::run_child;
use rhand_core::*;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::mpsc;

struct Captured {
    request_line: String,
    headers: HashMap<String, String>,
    body: Value,
}

/// Serve exactly one request with `status`, `extra_headers`, `body`; return base URL + capture.
fn serve_once(
    status: u16,
    extra_headers: &[(&str, &str)],
    body: &str,
) -> (String, mpsc::Receiver<Captured>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::channel();
    let extra: Vec<(String, String)> = extra_headers
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let body = body.to_string();
    std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut request_line = String::new();
        reader.read_line(&mut request_line).unwrap();
        let mut headers = HashMap::new();
        loop {
            let mut l = String::new();
            reader.read_line(&mut l).unwrap();
            let l = l.trim_end();
            if l.is_empty() {
                break;
            }
            let (k, v) = l.split_once(':').unwrap();
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
        let len: usize = headers
            .get("content-length")
            .map(|v| v.parse().unwrap())
            .unwrap_or(0);
        let mut buf = vec![0u8; len];
        reader.read_exact(&mut buf).unwrap();
        let mut resp = format!("HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n", body.len());
        for (k, v) in &extra {
            resp.push_str(&format!("{k}: {v}\r\n"));
        }
        resp.push_str("\r\n");
        resp.push_str(&body);
        let mut s = stream;
        s.write_all(resp.as_bytes()).unwrap();
        tx.send(Captured {
            request_line: request_line.trim().to_string(),
            headers,
            body: serde_json::from_slice(&buf).unwrap_or(Value::Null),
        })
        .unwrap();
    });
    (base, rx)
}

fn run(
    stdin: &Value,
    env: &[(&str, &str)],
    expects_schema: bool,
) -> (i32, String, Vec<EventKind>, Outcome) {
    let env: HashMap<String, String> = env
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let lookup = move |k: &str| env.get(k).cloned();
    let mut out = Vec::new();
    let code = run_child(&stdin.to_string(), &lookup, &mut out);
    let stdout = String::from_utf8(out).unwrap();
    let mut p = ApiParser::new(expects_schema);
    let events: Vec<EventKind> = stdout.lines().flat_map(|l| p.on_stdout(l)).collect();
    let outcome = p.finish(&ExitInfo {
        code: Some(code),
        ..Default::default()
    });
    (code, stdout, events, outcome)
}

fn tools_offered(stdout: &str) -> Value {
    let meta: Value = serde_json::from_str(stdout.lines().next().unwrap()).unwrap();
    meta["rhand_api_meta"]["tools_offered"].clone()
}

fn assert_unoffered(out: Outcome, evidence: &str) {
    assert_eq!(out.status, Status::Failed, "{out:?}");
    let failure = out.failure.unwrap();
    assert_eq!(failure.class, FailureClass::ProtocolError, "{failure:?}");
    assert_eq!(failure.native_code.as_deref(), Some("unoffered_tool_use"));
    assert!(failure.message.contains(evidence), "{failure:?}");
}

#[test]
fn openrouter_real_responses_through_child() {
    for (capture, status) in [
        (
            include_str!("../../../fixtures/api/openrouter-gpt-6.1-sol-plain.ndjson"),
            Status::Succeeded,
        ),
        // Admission now refuses :online, so serve the captured response to a plain request.
        (
            include_str!("../../../fixtures/api/openrouter-gpt-6.1-sol-online-web-search.ndjson"),
            Status::Failed,
        ),
    ] {
        let (base, rx) = serve_once(200, &[], capture.lines().nth(1).unwrap());
        let req = json!({"model":"openai/gpt-6.1-sol","prompt":"q"});
        let (code, stdout, _, out) = run(
            &req,
            &[
                ("RHAND_API_BASE_URL", &base),
                ("RHAND_API_KEY", "dummy-key"),
            ],
            false,
        );
        assert_eq!(code, 0, "HTTP 200 is handled by the child");
        assert!(rx.recv().unwrap().body.get("tools").is_none());
        assert_eq!(out.status, status, "{out:?}");
        if status == Status::Failed {
            assert_unoffered(out, "url_citation");
        }
        assert_eq!(tools_offered(&stdout), json!([]));
    }
}

const ANTHROPIC_OK: &str = r#"{"id":"msg_01","type":"message","role":"assistant","model":"claude-haiku-4-5-20251001","content":[{"type":"text","text":"AGX_OK"}],"stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":12,"cache_creation_input_tokens":0,"cache_read_input_tokens":3,"output_tokens":5,"server_tool_use":{"web_search_requests":0}}}"#;

#[test]
fn anthropic_success_end_to_end() {
    let (base, rx) = serve_once(200, &[], ANTHROPIC_OK);
    let req = json!({"model":"claude-haiku-4-5","prompt":"Reply with exactly: AGX_OK","system":"be terse"});
    let (code, stdout, events, out) = run(
        &req,
        &[
            ("RHAND_API_BASE_URL", &base),
            ("ANTHROPIC_API_KEY", "sk-secret-test"),
        ],
        false,
    );
    let cap = rx.recv().unwrap();
    assert_eq!(code, 0);
    assert_eq!(cap.request_line, "POST /v1/messages HTTP/1.1");
    assert_eq!(cap.headers["x-api-key"], "sk-secret-test");
    assert_eq!(cap.headers["anthropic-version"], "2023-06-01");
    assert_eq!(cap.body["max_tokens"], 4096);
    assert_eq!(cap.body["system"], "be terse");
    assert_eq!(
        cap.body["messages"][0]["content"],
        "Reply with exactly: AGX_OK"
    );
    assert!(!stdout.contains("sk-secret-test"), "key leaked: {stdout}");
    assert_eq!(out.status, Status::Succeeded);
    assert_eq!(out.final_text.as_deref(), Some("AGX_OK"));
    assert_eq!(
        out.served_model.as_deref(),
        Some("claude-haiku-4-5-20251001")
    );
    assert_eq!(out.usage.input_tokens, Some(12));
    assert_eq!(out.usage.cache_read_tokens, Some(3));
    assert_eq!(out.usage.output_tokens, Some(5));
    assert_eq!(
        out.billing_evidence.as_deref(),
        Some("metered api key from ANTHROPIC_API_KEY")
    );
    assert!(events
        .iter()
        .any(|e| matches!(e, EventKind::TurnCompleted {})));
}

#[test]
fn anthropic_schema_uses_forced_tool() {
    let body = r#"{"id":"msg_02","type":"message","role":"assistant","model":"claude-haiku-4-5-20251001","content":[{"type":"tool_use","id":"toolu_1","name":"rhand_output","input":{"answer":42}}],"stop_reason":"tool_use","usage":{"input_tokens":40,"output_tokens":9}}"#;
    let (base, rx) = serve_once(200, &[], body);
    let schema = json!({"type":"object","properties":{"answer":{"type":"integer"}}});
    let req =
        json!({"wire":"anthropic","model":"claude-haiku-4-5","prompt":"q","output_schema":schema});
    let (_, stdout, _, out) = run(
        &req,
        &[("RHAND_API_BASE_URL", &base), ("RHAND_API_KEY", "k")],
        true,
    );
    let cap = rx.recv().unwrap();
    assert_eq!(cap.body["tools"][0]["name"], "rhand_output");
    assert_eq!(
        tools_offered(&stdout),
        json!([cap.body["tools"][0]["name"]])
    );
    assert_eq!(cap.body["tools"][0]["input_schema"], schema);
    assert_eq!(
        cap.body["tool_choice"],
        json!({"type":"tool","name":"rhand_output"})
    );
    assert_eq!(out.status, Status::Succeeded);
    assert_eq!(out.structured_output, Some(json!({"answer":42})));
    assert_eq!(
        out.billing_evidence.as_deref(),
        Some("api key from RHAND_API_KEY")
    );
}

#[test]
fn anthropic_effort_sends_output_config_on_wire() {
    let (base, rx) = serve_once(200, &[], ANTHROPIC_OK);
    let req = json!({"wire":"anthropic","model":"MiniMax-M4","prompt":"hi","effort":"low","max_tokens":32000});
    let (code, _, _, out) = run(
        &req,
        &[("RHAND_API_BASE_URL", &base), ("RHAND_API_KEY", "k")],
        false,
    );
    let cap = rx.recv().unwrap();
    assert_eq!(code, 0);
    assert_eq!(cap.body["model"], "MiniMax-M4");
    assert_eq!(cap.body["max_tokens"], 32000);
    assert_eq!(cap.body["output_config"], json!({"effort": "low"}));
    assert_eq!(out.status, Status::Succeeded);
    assert_eq!(
        out.billing_evidence.as_deref(),
        Some("api key from RHAND_API_KEY")
    );
}

#[test]
fn openai_success_with_schema_and_effort() {
    let body = r#"{"id":"c1","object":"chat.completion","model":"gpt-5-mini-2025-08-07","choices":[{"index":0,"message":{"role":"assistant","content":"{\"answer\":42}","annotations":[],"tool_calls":[],"function_call":null},"finish_reason":"stop"}],"citations":[],"search_results":null,"usage":{"prompt_tokens":20,"completion_tokens":7,"prompt_tokens_details":{"cached_tokens":4},"completion_tokens_details":{"reasoning_tokens":2},"server_tool_use_details":{"web_search":{"requests":0}},"web_search_requests":0}}"#;
    let (base, rx) = serve_once(200, &[], body);
    let schema = json!({"type":"object"});
    let req = json!({"model":"gpt-5-mini","prompt":"q","system":"sys","effort":"low","output_schema":schema,"max_tokens":16});
    let (code, stdout, _, out) = run(
        &req,
        &[
            ("RHAND_API_BASE_URL", &format!("{base}/v1/")),
            ("OPENAI_API_KEY", "sk-o"),
        ],
        true,
    );
    let cap = rx.recv().unwrap();
    assert_eq!(code, 0);
    assert_eq!(cap.request_line, "POST /v1/chat/completions HTTP/1.1");
    assert_eq!(cap.headers["authorization"], "Bearer sk-o");
    assert_eq!(
        cap.body["messages"][0],
        json!({"role":"system","content":"sys"})
    );
    assert_eq!(cap.body["reasoning_effort"], "low");
    assert_eq!(cap.body["max_tokens"], 16);
    assert_eq!(cap.body["response_format"]["type"], "json_schema");
    assert_eq!(
        cap.body["response_format"]["json_schema"]["name"],
        "rhand_output"
    );
    assert_eq!(cap.body["response_format"]["json_schema"]["strict"], false);
    assert!(cap.body.get("tools").is_none());
    assert_eq!(tools_offered(&stdout), json!([]));
    assert_eq!(out.status, Status::Succeeded);
    assert_eq!(out.structured_output, Some(json!({"answer":42})));
    assert_eq!(out.usage.input_tokens, Some(16));
    assert_eq!(out.usage.cache_read_tokens, Some(4));
    assert_eq!(out.usage.reasoning_tokens, Some(2));
    assert_eq!(out.served_model.as_deref(), Some("gpt-5-mini-2025-08-07"));
}

#[test]
fn anthropic_unoffered_tools_fail_with_usable_text() {
    // Doc-shaped mock HTTP exercises Anthropic without an Anthropic API key.
    let req = json!({"model":"claude-haiku-4-5","prompt":"q"});
    for (block, usage, evidence) in [
        (
            json!({"type":"server_tool_use","name":"web_search"}),
            json!({}),
            "server_tool_use",
        ),
        (
            json!({"type":"web_fetch_tool_result"}),
            json!({}),
            "web_fetch_tool_result",
        ),
        (
            json!({"type":"mcp_tool_use","name":"lookup"}),
            json!({}),
            "mcp_tool_use",
        ),
        (
            json!({"type":"tool_use","name":"rhand_output","input":{"answer":42}}),
            json!({}),
            "rhand_output",
        ),
        (
            json!({"type":"tool_use","id":"unnamed","input":{}}),
            json!({}),
            "tool call <unnamed>",
        ),
        (
            json!({"type":"text","text":"answer"}),
            json!({"server_tool_use":{"web_search_requests":1}}),
            "server_tool_use",
        ),
    ] {
        let body = json!({
            "type": "message",
            "content": [{"type":"text","text":"answer"}, block],
            "usage": usage,
            "stop_reason": "end_turn"
        });
        let (base, _rx) = serve_once(200, &[], &body.to_string());
        let (_, _, _, out) = run(
            &req,
            &[
                ("RHAND_API_BASE_URL", &base),
                ("RHAND_API_KEY", "dummy-key"),
            ],
            false,
        );
        assert_unoffered(out, evidence);
    }
}

#[test]
fn openai_unoffered_tools_fail_even_in_later_choices_or_usage() {
    // Synthetic HTTP isolates each marker that cannot be requested on demand.
    let req = json!({"model":"model","prompt":"q","output_schema":{"type":"object"}});
    for (message, usage, evidence) in [
        (
            json!({"tool_calls":[{"type":"function","function":{"name":"rhand_output"}}]}),
            json!({}),
            "rhand_output",
        ),
        (
            json!({"function_call":{"name":"legacy_lookup"}}),
            json!({}),
            "legacy_lookup",
        ),
        (
            json!({"tool_calls":[{"type":"custom","custom":{}}]}),
            json!({}),
            "tool call <unnamed>",
        ),
        (
            json!({"function_call":{}}),
            json!({}),
            "tool call <unnamed>",
        ),
        (
            json!({"annotations":[{"type":"url_citation"}]}),
            json!({}),
            "url_citation",
        ),
        (json!({}), json!({"server_tool_use":1}), "server_tool_use"),
        (
            json!({}),
            json!({"server_tool_use_details":{"web_search":{"requests":1}}}),
            "server_tool_use_details",
        ),
        (
            json!({}),
            json!({"web_search_requests":1}),
            "web_search_requests",
        ),
    ] {
        let body = json!({
            "choices": [
                {"message":{"content":"{\"answer\":42}"},"finish_reason":"stop"},
                {"message":message,"finish_reason":"stop"}
            ],
            "usage": usage
        });
        let (base, _rx) = serve_once(200, &[], &body.to_string());
        let (_, _, _, out) = run(
            &req,
            &[
                ("RHAND_API_BASE_URL", &base),
                ("RHAND_API_KEY", "dummy-key"),
            ],
            true,
        );
        assert_unoffered(out, evidence);
    }
}

#[test]
fn openai_top_level_search_evidence_fails_with_usable_text() {
    // Doc-shaped Sonar replies isolate the top-level fields with no provider call.
    for (field, evidence) in [
        ("citations", json!(["https://example.com/"])),
        ("search_results", json!([{"url":"https://example.com/"}])),
    ] {
        let mut body = json!({
            "choices": [{"message":{"content":"answer"},"finish_reason":"stop"}]
        });
        body[field] = evidence;
        let (base, _rx) = serve_once(200, &[], &body.to_string());
        let (_, _, _, out) = run(
            &json!({"model":"model","prompt":"q"}),
            &[
                ("RHAND_API_BASE_URL", &base),
                ("RHAND_API_KEY", "dummy-key"),
            ],
            false,
        );
        assert_unoffered(out, field);
    }
}

#[test]
fn empty_reply_reports_tool_evidence() {
    // Synthetic HTTP isolates an annotation without any usable completion text.
    let body = json!({
        "choices": [{"message":{"content":null,"annotations":[{"type":"url_citation"}]},
                     "finish_reason":"stop"}]
    });
    let (base, _rx) = serve_once(200, &[], &body.to_string());
    let (_, _, _, out) = run(
        &json!({"model":"model","prompt":"q"}),
        &[
            ("RHAND_API_BASE_URL", &base),
            ("RHAND_API_KEY", "dummy-key"),
        ],
        false,
    );
    assert_eq!(out.status, Status::Failed);
    let failure = out.failure.unwrap();
    assert_eq!(failure.native_code.as_deref(), Some("empty_reply"));
    assert!(failure.message.contains("Also saw unoffered tool activity"));
    assert!(failure.message.contains("url_citation"));
}

fn error_case(status: u16, headers: &[(&str, &str)], body: &str) -> (i32, Outcome) {
    let (base, _rx) = serve_once(status, headers, body);
    let req = json!({"wire":"openai","model":"m","prompt":"q"});
    let (code, _, events, out) = run(
        &req,
        &[("RHAND_API_BASE_URL", &base), ("RHAND_API_KEY", "k")],
        false,
    );
    assert!(events.iter().any(|e| matches!(e, EventKind::Error { .. })));
    (code, out)
}

#[test]
fn http_errors_are_typed() {
    let cases: &[(u16, &str, FailureClass, bool)] = &[
        (
            401,
            r#"{"type":"error","error":{"type":"authentication_error","message":"invalid x-api-key"}}"#,
            FailureClass::Auth,
            false,
        ),
        (
            429,
            r#"{"error":{"message":"Rate limit reached","type":"requests"}}"#,
            FailureClass::RateLimit,
            true,
        ),
        (
            429,
            r#"{"error":{"message":"You exceeded your current quota","type":"insufficient_quota"}}"#,
            FailureClass::UsageLimit,
            false,
        ),
        (
            402,
            r#"{"error":{"message":"Insufficient Balance","type":"unknown_error"}}"#,
            FailureClass::UsageLimit,
            false,
        ),
        (
            529,
            r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#,
            FailureClass::Overloaded,
            true,
        ),
        (
            400,
            r#"{"error":{"message":"This model's maximum context length is 8192 tokens"}}"#,
            FailureClass::ContextOverflow,
            false,
        ),
        (
            400,
            r#"{"error":{"message":"bad field"}}"#,
            FailureClass::InvalidRequest,
            false,
        ),
        (
            404,
            r#"{"error":{"message":"model not found"}}"#,
            FailureClass::ModelUnavailable,
            false,
        ),
    ];
    for (status, body, class, retryable) in cases {
        let (code, out) = error_case(*status, &[("retry-after", "7")], body);
        assert_eq!(code, 1);
        assert_eq!(out.status, Status::Failed, "{status}");
        let f = out.failure.unwrap();
        assert_eq!(f.class, *class, "{status} {body}");
        assert_eq!(f.retryable, *retryable, "{status}");
        assert!(f.message.contains("retry-after: 7"), "{}", f.message);
    }
}

#[test]
fn missing_key_is_typed_config_error_exit_3() {
    let req = json!({"model":"claude-haiku-4-5","prompt":"q"});
    let (code, stdout, _, out) = run(&req, &[], false);
    assert_eq!(code, 3);
    assert!(stdout.contains("ANTHROPIC_API_KEY"), "{stdout}");
    let f = out.failure.unwrap();
    assert_eq!(f.class, FailureClass::Auth);
    assert!(f.message.contains("RHAND_API_KEY"));
}

#[test]
fn transport_error_is_retryable_failure() {
    // Bind then drop: nothing listens on that port.
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let req = json!({"wire":"openai","model":"m","prompt":"q"});
    let (code, _, _, out) = run(
        &req,
        &[
            ("RHAND_API_BASE_URL", &format!("http://127.0.0.1:{port}")),
            ("RHAND_API_KEY", "k"),
        ],
        false,
    );
    assert_eq!(code, 1);
    let f = out.failure.unwrap();
    assert!(f.message.contains("transport"), "{}", f.message);
    assert!(f.retryable);
}

#[test]
fn exit_zero_without_response_is_protocol_error() {
    let mut p = ApiParser::new(false);
    p.on_stdout(
        r#"{"rhand_api_meta":{"wire":"openai","url":"u","model":"m","key_env":"RHAND_API_KEY"}}"#,
    );
    let out = p.finish(&ExitInfo {
        code: Some(0),
        ..Default::default()
    });
    assert_eq!(out.status, Status::Failed);
    assert_eq!(out.failure.unwrap().class, FailureClass::ProtocolError);
}
