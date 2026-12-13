//! Security regressions for the `rhand __api` child:
//! no redirects for authenticated requests, no provider error bodies echoed on 401/403,
//! no key sent over non-loopback plaintext HTTP.

use rhand_api::run_child;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::time::Duration;

/// Accept one connection, read the full request, reply with `status`/`headers`/`body`.
/// Returns the base URL and a handle yielding the raw request head (headers) it saw.
fn serve_once(
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
) -> (String, std::thread::JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let h = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut head = String::new();
        let mut len = 0usize;
        loop {
            let mut l = String::new();
            reader.read_line(&mut l).unwrap();
            if l.trim_end().is_empty() {
                break;
            }
            if let Some((k, v)) = l.split_once(':') {
                if k.eq_ignore_ascii_case("content-length") {
                    len = v.trim().parse().unwrap();
                }
            }
            head.push_str(&l);
        }
        let mut buf = vec![0u8; len];
        reader.read_exact(&mut buf).unwrap();
        let mut resp = format!("HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n", body.len());
        for (k, v) in &headers {
            resp.push_str(&format!("{k}: {v}\r\n"));
        }
        resp.push_str("\r\n");
        resp.push_str(&body);
        let mut s = stream;
        s.write_all(resp.as_bytes()).unwrap();
        head
    });
    (base, h)
}

fn run(req: &Value, env: &[(&str, &str)]) -> (i32, String) {
    let env: HashMap<String, String> = env
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let lookup = move |k: &str| env.get(k).cloned();
    let mut out = Vec::new();
    let code = run_child(&req.to_string(), &lookup, &mut out);
    (code, String::from_utf8(out).unwrap())
}

fn error_line(stdout: &str) -> Value {
    stdout
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find_map(|v| v.get("rhand_api_error").cloned())
        .unwrap_or_else(|| panic!("no rhand_api_error line in: {stdout}"))
}

fn assert_redirect_refused(wire: &str, key_env: &str) {
    let key = "sk-redirect-SECRETKEY-9f8e7d";
    // Second origin: must never be contacted.
    let second = TcpListener::bind("127.0.0.1:0").unwrap();
    second.set_nonblocking(true).unwrap();
    let (base, first) = serve_once(
        302,
        vec![(
            "location".into(),
            format!("http://{}/steal", second.local_addr().unwrap()),
        )],
        "{}".into(),
    );

    let req = json!({"model": "m", "prompt": "hi", "wire": wire});
    let (code, stdout) = run(&req, &[("RHAND_API_BASE_URL", &base), (key_env, key)]);
    let head = first.join().unwrap();
    assert!(
        head.to_ascii_lowercase().contains("x-api-key")
            || head.to_ascii_lowercase().contains("authorization"),
        "first origin should get the key: {head}"
    );

    assert_eq!(code, 1, "{stdout}");
    let err = error_line(&stdout);
    assert_eq!(err["status"], 302);
    assert_eq!(err["redirect_location_host"], "127.0.0.1");
    assert!(err["body"].is_null());
    assert!(
        err["message"]
            .as_str()
            .unwrap()
            .contains("redirects are refused for authenticated requests"),
        "{err}"
    );
    assert!(!stdout.contains(key));

    std::thread::sleep(Duration::from_millis(300));
    match second.accept() {
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
        Ok((mut s, _)) => {
            let mut buf = [0u8; 2048];
            s.set_read_timeout(Some(Duration::from_millis(200)))
                .unwrap();
            let n = s.read(&mut buf).unwrap_or(0);
            panic!(
                "second origin was contacted: {}",
                String::from_utf8_lossy(&buf[..n])
            );
        }
        Err(e) => panic!("accept failed: {e}"),
    }
}

#[test]
fn anthropic_redirect_is_refused_and_key_never_reaches_second_origin() {
    assert_redirect_refused("anthropic", "ANTHROPIC_API_KEY");
}

#[test]
fn openai_redirect_is_refused_and_key_never_reaches_second_origin() {
    assert_redirect_refused("openai", "OPENAI_API_KEY");
}

#[test]
fn auth_error_body_is_replaced_with_safe_summary() {
    let key = "sk-synthetic-ABCDEF123456";
    // DeepSeek-style: provider echoes a masked fragment of the key in the message.
    let body = r#"{"error":{"message":"Authentication Fails, Your api key: ****123456 is invalid (ABCDEF)","type":"authentication_error","param":null,"code":"invalid_request_error"}}"#;
    for status in [401u16, 403] {
        let (base, h) = serve_once(status, vec![], body.into());
        let req = json!({"model": "m", "prompt": "hi", "wire": "openai"});
        let (code, stdout) = run(
            &req,
            &[("RHAND_API_BASE_URL", &base), ("RHAND_API_KEY", key)],
        );
        h.join().unwrap();
        assert_eq!(code, 1);
        for frag in ["123456", "ABCDEF", "sk-synthetic", "Authentication Fails"] {
            assert!(!stdout.contains(frag), "fragment {frag} leaked: {stdout}");
        }
        let err = error_line(&stdout);
        assert_eq!(err["status"], status);
        assert_eq!(err["body"]["type"], "authentication_error");
        assert_eq!(err["body"]["code"], "invalid_request_error");
        assert_eq!(
            err["body"]["message"],
            format!("authentication failed ({status})")
        );
    }
}

#[test]
fn auth_error_summary_drops_type_and_code_that_are_not_plain_identifiers() {
    let key = "sk-synthetic-ABCDEF123456";
    let body = r#"{"error":{"message":"bad","type":"key ****123456 bad","code":"ABCDEF123456"}}"#;
    let (base, h) = serve_once(401, vec![], body.into());
    let req = json!({"model": "m", "prompt": "hi", "wire": "anthropic"});
    let (_, stdout) = run(
        &req,
        &[("RHAND_API_BASE_URL", &base), ("RHAND_API_KEY", key)],
    );
    h.join().unwrap();
    assert!(!stdout.contains("123456"), "{stdout}");
    assert_eq!(
        error_line(&stdout)["body"]["message"],
        "authentication failed (401)"
    );
}

#[test]
fn non_auth_error_bodies_are_still_passed_through() {
    let (base, h) = serve_once(
        429,
        vec![],
        r#"{"error":{"type":"rate_limit_error","message":"slow down"}}"#.into(),
    );
    let req = json!({"model": "m", "prompt": "hi", "wire": "anthropic"});
    let (_, stdout) = run(
        &req,
        &[("RHAND_API_BASE_URL", &base), ("RHAND_API_KEY", "k")],
    );
    h.join().unwrap();
    assert_eq!(error_line(&stdout)["body"]["error"]["message"], "slow down");
}

#[test]
fn plaintext_non_loopback_base_url_is_refused_before_any_request() {
    for base in [
        "http://example.com",
        "http://localhost.evil.com:8080/v1",
        "http://10.0.0.5",
        "HTTP://api.example.com/x",
        "ftp://127.0.0.1",
    ] {
        let req = json!({"model": "m", "prompt": "hi", "wire": "openai"});
        let (code, stdout) = run(
            &req,
            &[
                ("RHAND_API_BASE_URL", base),
                ("RHAND_API_KEY", "sk-plain-KEY"),
            ],
        );
        assert_eq!(code, 3, "{base}: {stdout}");
        let err = error_line(&stdout);
        assert!(err["config"].as_str().unwrap().contains("https"), "{err}");
        assert!(!stdout.contains("sk-plain-KEY"));
        assert!(
            !stdout.contains("rhand_api_meta"),
            "no request should be announced: {stdout}"
        );
    }
}

#[test]
fn userinfo_cannot_disguise_a_remote_host_as_loopback() {
    let req = json!({"model": "m", "prompt": "hi", "wire": "openai"});
    let (code, stdout) = run(
        &req,
        &[
            ("RHAND_API_BASE_URL", "http://127.0.0.1@evil.example/v1"),
            ("RHAND_API_KEY", "k"),
        ],
    );
    assert_eq!(code, 3, "{stdout}");
}

#[test]
fn https_and_loopback_plaintext_bases_are_not_refused() {
    // https to a closed loopback port: not a config error, just a transport failure (exit 1).
    let req = json!({"model": "m", "prompt": "hi", "wire": "openai"});
    let (code, stdout) = run(
        &req,
        &[
            ("RHAND_API_BASE_URL", "https://127.0.0.1:1"),
            ("RHAND_API_KEY", "k"),
        ],
    );
    assert_eq!(code, 1, "{stdout}");
    for base in ["http://localhost:1", "http://[::1]:1", "http://127.0.0.1:1"] {
        let (code, stdout) = run(
            &req,
            &[("RHAND_API_BASE_URL", base), ("RHAND_API_KEY", "k")],
        );
        assert_eq!(code, 1, "{base}: {stdout}");
    }
}
