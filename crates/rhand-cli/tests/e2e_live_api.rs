//! Live API rows: real DeepSeek and OpenRouter controls, ignored unless explicitly requested.
//! RHAND_LIVE=1 cargo test -p rhand-cli --test e2e_live_api -- --ignored <name> --nocapture
//! Rows append to RHAND_LIVE_REPORT; RHAND_LIVE_CAPTURE optionally preserves run evidence.

mod common;

use serde_json::{json, Value};
use std::path::Path;
use std::process::Output;
use std::time::Instant;

const PROMPT: &str = "Reply with exactly: RHAND_OK";
const BAD_KEY: &str = "sk-rhand-invalid-key";

/// DeepSeek's "Insufficient Balance" (HTTP 402) is the provider account, not rhand: the row
/// records `external_blocked` in the live report and returns, so these rows don't bury real
/// failures while the account is empty. Only this exact native code is excused.
fn external_blocked(row: &str, r: &Value) -> bool {
    if r["failure"]["native_code"] != "insufficient_balance_error" {
        return false;
    }
    common::live_report(
        row,
        json!({"external_blocked": "DeepSeek account balance (HTTP 402)", "run_id": r["run_id"], "notes": r["failure"]["message"]}),
    );
    eprintln!("{row}: EXTERNAL-BLOCKED (DeepSeek HTTP 402 Insufficient Balance); top up the account to exercise this row");
    true
}

fn run(
    env: &common::TestEnv,
    row: &str,
    test: &str,
    args: &[&str],
    bad_key: bool,
    calls: usize,
) -> (Output, Value) {
    if !bad_key {
        assert!(
            std::env::var("DEEPSEEK_API_KEY").is_ok_and(|key| !key.is_empty()),
            "set DEEPSEEK_API_KEY to run the real DeepSeek API rows"
        );
    }
    let start = Instant::now();
    let mut cmd = env.rhand_bare();
    cmd.args(["call", "--json"]).args(args);
    if bad_key {
        // The route overlays RHAND_API_KEY from this variable, not the caller's RHAND_API_KEY.
        cmd.env("DEEPSEEK_API_KEY", BAD_KEY);
    }
    let out = cmd.output().expect("run rhand against DeepSeek");
    let r = common::parse_json(&out.stdout);
    let dir = run_dir(&r);
    let native = std::fs::read_to_string(dir.join("stdout.native")).unwrap_or_default();
    let report = json!({
        "test": test, "run_id": r["run_id"], "secs": start.elapsed().as_secs_f64(),
        "status": r["status"], "failure_class": r["failure"]["class"],
        "served": r["model"]["served"], "calls": calls,
        "exercised": if row == "L25" { native.is_empty() } else { !native.is_empty() },
        "notes": r["failure"]["message"]
    });
    common::live_report(row, report.clone());
    println!("{row}: {report}");
    if let Some(capture) = std::env::var_os("RHAND_LIVE_CAPTURE") {
        let dst = Path::new(&capture).join(row);
        std::fs::create_dir_all(&dst).expect("create API evidence directory");
        for file in ["request.json", "result.json", "stdout.native", "stderr.log"] {
            let src = dir.join(file);
            if src.exists() {
                std::fs::copy(&src, dst.join(file)).expect("preserve API run evidence");
            }
        }
    }
    let stored: Value =
        serde_json::from_slice(&std::fs::read(dir.join("result.json")).unwrap()).unwrap();
    assert_eq!(
        serde_json::from_value::<rhand_core::RunResult>(stored).unwrap(),
        common::parse_result(&out.stdout),
        "persisted RunResult differs from --json stdout"
    );
    if r["status"] == "succeeded" {
        let evidence = r["evidence"].as_str().expect("success has evidence");
        let n = evidence
            .strip_prefix("turn_completed@stdout.native:")
            .expect("API success names a native terminal line")
            .parse::<usize>()
            .unwrap();
        let terminal: Value = serde_json::from_str(&common::native_line(dir, n)).unwrap();
        assert!(terminal["choices"][0]["finish_reason"].is_string());
    } else {
        assert!(
            r.get("evidence").is_none(),
            "failed run claims evidence: {r}"
        );
    }
    (out, r)
}

fn run_dir(r: &Value) -> &Path {
    Path::new(r["run_dir"].as_str().expect("run_dir"))
}

fn response(r: &Value) -> Value {
    common::read_native(run_dir(r))
        .iter()
        .map(|line| serde_json::from_str::<Value>(line).expect("native JSON line"))
        .find(|v| v.get("choices").is_some())
        .expect("API-PATH-NOT-EXERCISED: no provider response in stdout.native")
}

fn assert_no_secret(dir: &Path, secret: &str) {
    for entry in std::fs::read_dir(dir).expect("scan run directory") {
        let path = entry.expect("run directory entry").path();
        if path.is_dir() {
            assert_no_secret(&path, secret);
        } else {
            let bytes = std::fs::read(&path).expect("read run artifact for secret scan");
            assert!(
                !bytes
                    .windows(secret.len())
                    .any(|window| window == secret.as_bytes()),
                "API key leaked into {}",
                path.display()
            );
        }
    }
}

#[test]
#[ignore = "live: RHAND_LIVE=1 + DEEPSEEK_API_KEY; spends a real API call"]
fn paid_api_deepseek_route_default_model() {
    common::require_live("paid_api_deepseek_route_default_model");
    let env = common::TestEnv::new();
    let (out, r) = run(
        &env,
        "L33",
        "paid_api_deepseek_route_default_model",
        &["--provider", "deepseek", PROMPT],
        false,
        1,
    );
    if external_blocked("L33", &r) {
        return;
    }
    assert!(out.status.success(), "L33: {r}");
    assert_eq!(r["status"], "succeeded", "L33: {r}");
    assert_eq!(r["model"]["requested"], "deepseek-chat");
    let native = response(&r);
    assert!(native["model"].is_string(), "provider omitted served model");
    assert_eq!(r["model"]["served"], native["model"]);
    let described = env
        .rhand_bare()
        .args(["call", "describe", "--provider", "deepseek", PROMPT])
        .output()
        .expect("describe route model provenance");
    assert!(described.status.success(), "{described:?}");
    let described = common::parse_json(&described.stdout);
    assert_eq!(described["provenance"]["model"], "route:deepseek");
    assert_eq!(described["request"]["model"], r["model"]["requested"]);
}

#[test]
#[ignore = "live: RHAND_LIVE=1 + DEEPSEEK_API_KEY; spends a real API call"]
fn paid_api_deepseek() {
    common::require_live("paid_api_deepseek");
    let env = common::TestEnv::new();
    let (out, r) = run(
        &env,
        "L20",
        "paid_api_deepseek",
        &["--provider", "deepseek", "-m", "deepseek-chat", PROMPT],
        false,
        1,
    );
    if external_blocked("L20", &r) {
        return;
    }
    assert!(out.status.success(), "L20: {r}");
    assert_eq!(r["status"], "succeeded");
    assert_eq!(r["final_text"], "RHAND_OK");
    assert_eq!(r["model"]["requested"], "deepseek-chat");
    let native = response(&r);
    assert!(native["model"].is_string(), "provider omitted served model");
    assert_eq!(r["model"]["served"], native["model"]);
    if r["model"]["requested"] != r["model"]["served"] {
        println!(
            "L20 finding: requested {} but DeepSeek served {}",
            r["model"]["requested"], r["model"]["served"]
        );
    }
    assert_eq!(r["route"]["effective_billing"], "payg");
    assert_eq!(r["route"]["declared_billing"], "payg");
    // A generic key on a custom endpoint preserves the route declaration.
    assert_eq!(r["route"]["billing_basis"], "declared");
    assert_eq!(r["route"]["evidence"], "api key from RHAND_API_KEY");
    assert!(r["usage"]["input_tokens"].as_u64().unwrap_or(0) > 0);
    assert!(r["usage"]["output_tokens"].as_u64().unwrap_or(0) > 0);
    let key = std::env::var("DEEPSEEK_API_KEY").unwrap();
    assert_no_secret(run_dir(&r), &key);
    let req: Value =
        serde_json::from_slice(&std::fs::read(run_dir(&r).join("request.json")).unwrap()).unwrap();
    assert_eq!(req["route"]["env_set"]["RHAND_API_KEY"], "<redacted>");
}

#[test]
#[ignore = "live: RHAND_LIVE=1; real DeepSeek invalid-key request (no model spend)"]
fn free_api_deepseek_badkey() {
    common::require_live("free_api_deepseek_badkey");
    let env = common::TestEnv::new();
    let (out, r) = run(
        &env,
        "L21",
        "free_api_deepseek_badkey",
        &["--provider", "deepseek", PROMPT],
        true,
        0,
    );
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(r["status"], "failed");
    assert_eq!(r["failure"]["class"], "auth");
    let hint = r["failure_hint"].as_str().expect("API auth failure hint");
    assert!(
        hint.contains("DEEPSEEK_API_KEY") || hint.contains("RHAND_API_KEY"),
        "{hint}"
    );
    assert!(!hint.contains("log in to api"), "{hint}");
    assert!(r["failure"]["message"]
        .as_str()
        .unwrap()
        .contains("authentication failed (401)"));
    assert_eq!(
        r.get("final_text"),
        Some(&Value::Null),
        "failed --json must contain final_text: null"
    );
    assert!(!String::from_utf8_lossy(&out.stdout).contains(BAD_KEY));
    assert_no_secret(run_dir(&r), BAD_KEY);
    let meta: Value = serde_json::from_str(&common::native_line(run_dir(&r), 1)).unwrap();
    assert_eq!(meta["rhand_api_meta"]["key_env"], "RHAND_API_KEY");
    let error: Value = serde_json::from_str(&common::native_line(run_dir(&r), 2)).unwrap();
    assert_eq!(
        error["rhand_api_error"]["body"]["message"],
        "authentication failed (401)"
    );
}

#[test]
#[ignore = "live: RHAND_LIVE=1 + DEEPSEEK_API_KEY; real schema support probe"]
fn paid_api_deepseek_schema() {
    common::require_live("paid_api_deepseek_schema");
    let env = common::TestEnv::new();
    let schema = env.write("answer.json", r#"{"type":"object","properties":{"answer":{"type":"integer"}},"required":["answer"],"additionalProperties":false}"#);
    let (out, r) = run(
        &env,
        "L22",
        "paid_api_deepseek_schema",
        &[
            "--provider",
            "deepseek",
            "--schema",
            schema.to_str().unwrap(),
            "Return JSON with answer=42.",
        ],
        false,
        1,
    );
    if external_blocked("L22", &r) {
        return;
    }
    // 2026-12-02: DeepSeek accepted json_schema on an earlier build.
    assert_eq!(out.status.code(), Some(0), "{r}");
    assert_eq!(r["status"], "succeeded", "{r}");
    assert!(r["structured_output"].is_object(), "{r}");
}

#[test]
#[ignore = "live: RHAND_LIVE=1 + DEEPSEEK_API_KEY; spends a real API call"]
fn paid_api_deepseek_served_model_evidence() {
    common::require_live("paid_api_deepseek_served_model_evidence");
    let env = common::TestEnv::new();
    let (out, r) = run(
        &env,
        "L23",
        "paid_api_deepseek_served_model_evidence",
        &["--provider", "deepseek", PROMPT],
        false,
        1,
    );
    if external_blocked("L23", &r) {
        return;
    }
    let native = response(&r);
    assert!(out.status.success(), "{r}");
    assert_eq!(r["model"]["requested"], "deepseek-chat");
    let served = native["model"]
        .as_str()
        .expect("provider reported a served model");
    assert_eq!(r["model"]["served"], served);
    if served != "deepseek-chat" {
        assert!(
            r["warnings"].as_array().unwrap().iter().any(|warning| {
                warning
                    .as_str()
                    .is_some_and(|s| s.contains("deepseek-chat") && s.contains(served))
            }),
            "{r}"
        );
    }
}

#[test]
#[ignore = "live: RHAND_LIVE=1 + DEEPSEEK_API_KEY; no network call (billing refusal)"]
fn free_api_require_billing_refused_before_launch() {
    common::require_live("free_api_require_billing_refused_before_launch");
    let env = common::TestEnv::new();
    let (out, r) = run(
        &env,
        "L25",
        "free_api_require_billing_refused_before_launch",
        &[
            "--provider",
            "deepseek",
            "--require-billing",
            "subscription",
            PROMPT,
        ],
        false,
        0,
    );
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(r["status"], "failed");
    assert_eq!(r["failure"]["class"], "billing_mismatch");
    let message = r["failure"]["message"].as_str().unwrap();
    assert!(
        message.contains("deepseek") && message.contains("payg"),
        "{message}"
    );
    let native = run_dir(&r).join("stdout.native");
    assert!(
        !native.exists() || std::fs::read(native).unwrap().is_empty(),
        "billing refusal must happen before launching the API child"
    );
}

#[test]
#[ignore = "live: RHAND_LIVE=1 + OPENROUTER_API_KEY; spends a real API call"]
fn paid_api_openrouter_no_tools() {
    let row = "paid_api_openrouter_no_tools";
    common::require_live(row);
    let key =
        std::env::var("OPENROUTER_API_KEY").expect("set OPENROUTER_API_KEY for the live gate");
    assert!(!key.trim().is_empty());
    let env = common::TestEnv::new();
    let start = Instant::now();
    let out = env
        .rhand_bare()
        .env("OPENROUTER_API_KEY", &key)
        .args([
            "call",
            "--json",
            "--provider",
            "openrouter",
            "-m",
            "openai/gpt-5.4-nano",
            "--timeout",
            "30",
            PROMPT,
        ])
        .output()
        .expect("run rhand on the OpenRouter route");
    let result = common::parse_json(&out.stdout);
    common::live_report(
        row,
        json!({"test":row,"run_id":result["run_id"],"status":result["status"],
               "served":result["model"]["served"],"secs":start.elapsed().as_secs_f64(),"calls":1}),
    );
    assert_no_secret(run_dir(&result), &key);
    assert!(out.status.success(), "{result}");
    assert_eq!(result["status"], "succeeded", "{result}");
    let meta: Value = serde_json::from_str(&common::native_line(run_dir(&result), 1)).unwrap();
    assert_eq!(meta["rhand_api_meta"]["tools_offered"], json!([]));
    let native = response(&result);
    for choice in native["choices"].as_array().unwrap() {
        for field in ["annotations", "tool_calls"] {
            let value = &choice["message"][field];
            assert!(value.is_null() || value.as_array().is_some_and(Vec::is_empty));
        }
    }
}

#[test]
#[ignore = "live: RHAND_LIVE=1; one MiniMax coding-plan call"]
fn paid_api_minimax_provider() {
    let row = "paid_api_minimax_provider";
    common::require_live(row);
    let key = std::fs::read_to_string(
        Path::new(&std::env::var_os("HOME").expect("HOME"))
            .join(".secrets/minimax_subscription_key"),
    )
    .expect("read MiniMax subscription key");
    let env = common::TestEnv::new();
    let out = env
        .rhand_bare()
        .env("MINIMAX_API_KEY", key.trim())
        .args([
            "call",
            "--provider",
            "minimax",
            "--require-billing",
            "coding_plan",
            "--max-tokens",
            "64",
            "--timeout",
            "30",
            "--json",
            "Reply with OK",
        ])
        .output()
        .unwrap();
    let result = common::parse_json(&out.stdout);
    let id = &result["run_id"];
    let records = common::read_native(run_dir(&result));
    let provider_quota = records.iter().any(|line| {
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            return false;
        };
        let error = &record["rhand_api_error"];
        error["status"] == 429 && error["body"].to_string().contains("2067")
    });
    assert_no_secret(run_dir(&result), key.trim());
    if provider_quota {
        common::live_report(
            row,
            json!({"external_blocked":"MiniMax plan quota (HTTP 429, code 2067)","run_id":id}),
        );
        eprintln!("{row}: external quota block (HTTP 429, code 2067), run {id}");
        return;
    }
    assert!(
        out.status.success(),
        "MiniMax call {id} failed: {}",
        result["failure"]
    );
    assert_eq!(result["model"]["requested"], "MiniMax-M4");
    assert!(result["model"]["served"]
        .as_str()
        .unwrap_or("")
        .starts_with("MiniMax-M4"));
    assert_eq!(result["route"]["effective_billing"], "coding_plan");
    common::live_report(row, json!({"passed":true,"run_id":id}));
}
