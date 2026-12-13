//! Live calls (metered!). Gated: RHAND_LIVE=1 plus the provider key. Tiny prompt, max_tokens 16.
//! RHAND_RECORD=1 writes the child's stdout to fixtures/api/<name>.ndjson.
//!   RHAND_LIVE=1 RHAND_LIVE_API=deepseek   cargo test -p rhand-api --test live -- --ignored record_api_fixture --nocapture
//!   RHAND_LIVE=1 RHAND_LIVE_API=openrouter ...
//!   RHAND_LIVE=1 RHAND_LIVE_API=deepseek-badkey ... (401; not metered)

use rhand_api::parse::ApiParser;
use rhand_api::run_child;
use rhand_core::*;
use serde_json::json;

fn require_live(row: &str) {
    assert!(
        std::env::var("RHAND_LIVE").as_deref() == Ok("1"),
        "{row} is a live test: run with RHAND_LIVE=1 cargo test --workspace -- --ignored {row}. paid_ spends real model calls; free_ needs real CLIs/native stores."
    );
}

#[test]
#[ignore = "recorder: writes fixtures/api/*; outside the gate"]
fn record_api_fixture() {
    require_live("record_api_fixture");
    let which = std::env::var("RHAND_LIVE_API").unwrap_or_else(|_| "deepseek".into());
    let (base, key, model, name) = match which.as_str() {
        "deepseek" => (
            "https://api.deepseek.com",
            std::env::var("DEEPSEEK_API_KEY").expect("set DEEPSEEK_API_KEY for the API recorder"),
            "deepseek-chat",
            "deepseek-success",
        ),
        "deepseek-badkey" => (
            "https://api.deepseek.com",
            "sk-rhand-invalid-key".to_string(),
            "deepseek-chat",
            "deepseek-auth-401",
        ),
        "openrouter" => (
            "https://openrouter.ai/api/v1",
            std::env::var("OPENROUTER_API_KEY")
                .expect("set OPENROUTER_API_KEY for the API recorder"),
            "openai/gpt-4o-mini",
            "openrouter-call",
        ),
        other => panic!("unknown RHAND_LIVE_API {other}"),
    };
    let env = move |k: &str| match k {
        "RHAND_API_WIRE" => Some("openai".to_string()),
        "RHAND_API_BASE_URL" => Some(base.to_string()),
        "RHAND_API_KEY" => Some(key.clone()),
        _ => None,
    };
    let req = json!({"model": model, "prompt": "Reply with exactly: AGX_OK", "max_tokens": 16});
    let mut out = Vec::new();
    let code = run_child(&req.to_string(), &env, &mut out);
    let stdout = String::from_utf8(out).unwrap();
    println!("exit={code}\n{stdout}");
    if std::env::var("RHAND_RECORD").as_deref() == Ok("1") {
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join(format!("../../fixtures/api/{name}.ndjson"));
        std::fs::write(path, &stdout).unwrap();
    }
    let mut p = ApiParser::new(false);
    for l in stdout.lines() {
        println!("{:?}", p.on_stdout(l));
    }
    println!(
        "{:#?}",
        p.finish(&ExitInfo {
            code: Some(code),
            ..Default::default()
        })
    );
}
