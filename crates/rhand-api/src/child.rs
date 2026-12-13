//! The `rhand __api` child: stdin JSON request + env config -> one HTTP call -> stdout lines.
//! Factored as [`run_child`] (stdin text, env lookup, writer) so tests drive it in-process.
//! The API key is read from env and sent only as a request header; it is never written.

use crate::{ApiRequest, Wire};
use serde_json::{json, Value};
use std::io::Write;

/// Exit code for configuration errors (missing key, bad request JSON, bad wire).
pub const EXIT_CONFIG: i32 = 3;
pub const DEFAULT_ANTHROPIC_MAX_TOKENS: u64 = 4096;
pub const ANTHROPIC_VERSION: &str = "2023-06-01";
/// Tool name used to force structured output on the anthropic wire / schema name on openai.
pub const OUTPUT_TOOL: &str = "rhand_output";

/// Entry point for the hidden `rhand __api` subcommand. Returns the process exit code.
pub fn child_main() -> i32 {
    if std::env::args().any(|a| a == "--version") {
        println!("rhand-api {}", env!("CARGO_PKG_VERSION"));
        return 0;
    }
    let mut stdin = String::new();
    if let Err(e) = std::io::Read::read_to_string(&mut std::io::stdin(), &mut stdin) {
        let mut out = std::io::stdout().lock();
        return config_error(
            &mut out,
            &format!("could not read the request from stdin: {e}"),
        );
    }
    let env = |k: &str| std::env::var(k).ok();
    let mut out = std::io::stdout().lock();
    run_child(&stdin, &env, &mut out)
}

fn line(out: &mut dyn Write, v: &Value) {
    // A failed stdout write has nowhere better to go; the parser reports the missing line.
    let _ = writeln!(out, "{}", serde_json::to_string(v).unwrap_or_default());
    let _ = out.flush();
}

fn config_error(out: &mut dyn Write, msg: &str) -> i32 {
    line(out, &json!({"rhand_api_error": {"config": msg}}));
    EXIT_CONFIG
}

/// Build the provider request body for `wire`.
pub fn build_body(wire: Wire, req: &ApiRequest) -> Value {
    let mut body = match wire {
        Wire::Anthropic => {
            let mut body = json!({
                "model": req.model,
                "max_tokens": req.max_tokens.unwrap_or(DEFAULT_ANTHROPIC_MAX_TOKENS),
                "messages": [{"role": "user", "content": req.prompt}],
            });
            if let Some(system) = &req.system {
                body["system"] = json!(system);
            }
            if let Some(effort) = &req.effort {
                body["output_config"] = json!({"effort": effort});
            }
            if let Some(schema) = &req.output_schema {
                body["tools"] = json!([{
                    "name": OUTPUT_TOOL,
                    "description": "Return the final answer as structured data matching this schema.",
                    "input_schema": schema,
                }]);
                body["tool_choice"] = json!({"type": "tool", "name": OUTPUT_TOOL});
            }
            body
        }
        Wire::OpenAi => {
            let mut messages = Vec::new();
            if let Some(system) = &req.system {
                messages.push(json!({"role": "system", "content": system}));
            }
            messages.push(json!({"role": "user", "content": req.prompt}));
            let mut body = json!({"model": req.model, "messages": messages});
            if let Some(n) = req.max_tokens {
                body["max_tokens"] = json!(n);
            }
            if let Some(effort) = &req.effort {
                body["reasoning_effort"] = json!(effort);
            }
            if let Some(schema) = &req.output_schema {
                body["response_format"] = json!({
                    "type": "json_schema",
                    "json_schema": {"name": OUTPUT_TOOL, "schema": schema, "strict": false},
                });
            }
            body
        }
    };
    body.as_object_mut()
        .expect("wire builds a JSON object")
        .extend(req.body.clone());
    body
}

fn offered_tool_names(body: &Value) -> Vec<&str> {
    body["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|tool| {
            tool["name"]
                .as_str()
                .or_else(|| tool["function"]["name"].as_str())
                .unwrap_or("<unnamed>")
        })
        .collect()
}

/// The testable child: never prints the key; prints meta + one response/error line.
pub fn run_child(stdin: &str, env: &dyn Fn(&str) -> Option<String>, out: &mut dyn Write) -> i32 {
    let env = |k: &str| env(k).filter(|v| !v.trim().is_empty());
    let req: ApiRequest = match serde_json::from_str(stdin) {
        Ok(r) => r,
        Err(e) => return config_error(out, &format!("stdin is not an rhand api request JSON ({e}); `rhand __api` is internal, run `rhand call --provider <route> -m <model> PROMPT`")),
    };
    if let Err(error) = super::validate_body(&req.body) {
        return config_error(out, &error);
    }
    let wire = match req.wire.clone().or_else(|| env("RHAND_API_WIRE")) {
        Some(w) => match Wire::parse(&w) {
            Ok(w) => w,
            Err(e) => return config_error(out, &e),
        },
        None => Wire::for_model(&req.model),
    };
    let (key_env, key) = match env("RHAND_API_KEY") {
        Some(k) => ("RHAND_API_KEY", k),
        None => match env(wire.standard_key_env()) {
            Some(k) => (wire.standard_key_env(), k),
            None => {
                return config_error(
                    out,
                    &format!(
                        "missing API key for the {} wire: set RHAND_API_KEY (or {}), usually via a provider route (--provider)",
                        wire.name(),
                        wire.standard_key_env()
                    ),
                )
            }
        },
    };
    let base = env("RHAND_API_BASE_URL").unwrap_or_else(|| wire.default_base_url().to_string());
    let base = base.trim_end_matches('/');
    if let Err(msg) = check_key_transport(base) {
        return config_error(out, &msg);
    }
    let url = match wire {
        Wire::Anthropic => format!("{base}/v1/messages"),
        Wire::OpenAi => format!("{base}/chat/completions"),
    };
    let body = build_body(wire, &req);
    let tools_offered = offered_tool_names(&body);
    let body_keys: Vec<_> = body
        .as_object()
        .expect("wire builds a JSON object")
        .keys()
        .collect();
    line(
        out,
        &json!({"rhand_api_meta": {"wire": wire.name(), "url": url, "model": req.model,
            "key_env": key_env, "tools_offered": tools_offered, "body_keys": body_keys}}),
    );

    // Every request carries a credential: never follow redirects (a custom header such as
    // x-api-key would be forwarded to the redirect target). A 3xx comes back as a response.
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .max_redirects_will_error(false)
        .build()
        .into();
    let mut request = agent.post(&url).header("content-type", "application/json");
    request = match wire {
        Wire::Anthropic => request
            .header("x-api-key", &key)
            .header("anthropic-version", ANTHROPIC_VERSION),
        Wire::OpenAi => request.header("authorization", &format!("Bearer {key}")),
    };
    let mut resp = match request.send(serde_json::to_vec(&body).unwrap_or_default()) {
        Ok(r) => r,
        Err(e) => {
            line(
                out,
                &json!({"rhand_api_error": {"transport": e.to_string()}}),
            );
            return 1;
        }
    };
    let status = resp.status().as_u16();
    let retry_after = resp
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let text = match resp.body_mut().read_to_string() {
        Ok(t) => t,
        Err(e) => {
            line(
                out,
                &json!({"rhand_api_error": {"status": status, "transport": format!("reading response body: {e}")}}),
            );
            return 1;
        }
    };
    if (300..400).contains(&status) {
        let host = resp
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .and_then(|loc| url_host(loc).map(str::to_string));
        line(
            out,
            &json!({"rhand_api_error": {
                "status": status,
                "redirect_location_host": host,
                "body": null,
                "message": format!("HTTP {status} redirect: redirects are refused for authenticated requests (the API key would be sent to another origin); point RHAND_API_BASE_URL at the final endpoint"),
            }}),
        );
        return 1;
    }
    let parsed: Option<Value> = serde_json::from_str(&text).ok();
    match (status, parsed) {
        (401 | 403, parsed) => {
            line(
                out,
                &json!({"rhand_api_error": {"status": status, "retry_after": retry_after, "body": auth_error_summary(status, parsed.as_ref(), &key)}}),
            );
            1
        }
        (200..=299, Some(v)) => {
            line(out, &v);
            0
        }
        (s, parsed) => {
            let body = parsed.unwrap_or(Value::String(text));
            line(
                out,
                &json!({"rhand_api_error": {"status": s, "retry_after": retry_after, "body": body}}),
            );
            1
        }
    }
}

/// Host part of `url` (no scheme, userinfo, port or path); brackets stripped from IPv6.
fn url_host(url: &str) -> Option<&str> {
    let rest = url.split_once("://").map(|(_, r)| r)?;
    let authority = rest.split(['/', '?', '#']).next()?;
    // Userinfo cannot contain '@' unescaped, so the host is after the last one.
    let hostport = authority.rsplit('@').next()?;
    let host = if let Some(v6) = hostport.strip_prefix('[') {
        v6.split(']').next()?
    } else {
        hostport.split(':').next()?
    };
    (!host.is_empty()).then_some(host)
}

fn is_loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// A key may only travel over https, or plaintext http to a loopback host (tests, local proxies).
fn check_key_transport(base: &str) -> Result<(), String> {
    let (scheme, _) = base.split_once("://").unwrap_or(("", base));
    let host = url_host(base);
    let ok = match scheme.to_ascii_lowercase().as_str() {
        "https" => host.is_some(),
        "http" => host.is_some_and(is_loopback_host),
        _ => false,
    };
    if ok {
        return Ok(());
    }
    Err(format!(
        "refusing to send the API key to RHAND_API_BASE_URL host {:?}: the URL must use https (plaintext http is allowed only for loopback hosts such as 127.0.0.1 or localhost); fix or unset RHAND_API_BASE_URL",
        host.unwrap_or("<unparseable>")
    ))
}

/// A short provider type/code token: plain identifier characters only, so it cannot carry
/// an echoed key fragment or free text.
fn safe_token(v: Option<&Value>, key: &str) -> Option<String> {
    let s = v?.as_str()?;
    let plain = !s.is_empty()
        && s.len() <= 48
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'));
    // Also drop a token sharing any 5-char run with the key (an echoed fragment).
    let (s_lc, key_lc) = (
        s.to_ascii_lowercase(),
        key.to_ascii_lowercase().into_bytes(),
    );
    let echoes_key = key_lc
        .windows(5)
        .any(|w| std::str::from_utf8(w).is_ok_and(|w| s_lc.contains(w)));
    (plain && !echoes_key).then(|| s.to_string())
}

/// Providers may echo (masked) key fragments in 401/403 bodies, so the body is never passed
/// through: only a provider error type/code (identifier-shaped) plus a fixed message.
fn auth_error_summary(status: u16, body: Option<&Value>, key: &str) -> Value {
    let err = body
        .and_then(|b| b.get("error"))
        .filter(|e| e.is_object())
        .or(body);
    let mut summary = serde_json::Map::new();
    if let Some(t) = safe_token(err.and_then(|e| e.get("type")), key) {
        summary.insert("type".into(), json!(t));
    }
    summary.insert(
        "message".into(),
        json!(format!("authentication failed ({status})")),
    );
    if let Some(c) = safe_token(err.and_then(|e| e.get("code")), key) {
        summary.insert("code".into(), json!(c));
    }
    Value::Object(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offered_tool_names_include_every_body_entry() {
        // The current builder emits only an Anthropic tool, so exercise the alternate shapes here.
        let body = json!({"tools": [
            {"name":"rhand_output"},
            {"type":"function","function":{"name":"lookup"}},
            {"type":"server_tool"}
        ]});
        assert_eq!(
            offered_tool_names(&body),
            ["rhand_output", "lookup", "<unnamed>"]
        );
    }

    #[test]
    fn anthropic_body_carries_output_config_only_when_effort_is_set() {
        let with_effort = ApiRequest {
            model: "MiniMax-M4".into(),
            prompt: "hi".into(),
            effort: Some("medium".into()),
            ..Default::default()
        };
        let body = build_body(Wire::Anthropic, &with_effort);
        assert_eq!(body["output_config"], json!({"effort": "medium"}));

        let without_effort = ApiRequest {
            model: "MiniMax-M4".into(),
            prompt: "hi".into(),
            ..Default::default()
        };
        let body = build_body(Wire::Anthropic, &without_effort);
        assert!(body.get("output_config").is_none());
    }
}
