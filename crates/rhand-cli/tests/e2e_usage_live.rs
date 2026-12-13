//! Phase B only. Real harnesses and files; no provider calls run in Phase A.
mod common;

use serde_json::{json, Value};
use std::time::{Duration, Instant};

#[test]
#[ignore = "RHAND_LIVE=1; real Claude Haiku call"]
fn paid_r27_claude_tokens_match_native_model_usage() {
    let row = "paid_r27_claude_tokens_match_native_model_usage";
    common::require_live(row);
    let env = common::TestEnv::new();
    let output = env
        .rhand_live()
        .args([
            "run",
            "-H",
            "claude",
            "-m",
            "haiku",
            "--route",
            "claude-subscription",
            "--perms",
            "yolo",
            "--json",
            "Use a tool to print OK, then reply OK.",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let result = common::parse_json(&output.stdout);
    let id = result["run_id"].as_str().unwrap();
    let native =
        std::fs::read_to_string(env.home.join("runs").join(id).join("stdout.native")).unwrap();
    let terminal = native
        .lines()
        .rev()
        .map(|line| serde_json::from_str::<Value>(line).expect("native JSON"))
        .find(|rec| rec["type"] == "result")
        .expect("native result record");
    let models = terminal["modelUsage"]
        .as_object()
        .expect("native modelUsage");
    assert!(!models.is_empty(), "native modelUsage is empty");
    for (normalized, native) in [
        ("input_tokens", "inputTokens"),
        ("output_tokens", "outputTokens"),
        ("cache_read_tokens", "cacheReadInputTokens"),
        ("cache_write_tokens", "cacheCreationInputTokens"),
        ("reasoning_tokens", "thinkingTokens"),
    ] {
        let expected = models.values().try_fold(0u64, |total, model| {
            total.checked_add(model[native].as_u64()?)
        });
        assert_eq!(result["usage"][normalized], json!(expected), "{normalized}");
    }
    assert_eq!(result["usage"]["cost_usd"], terminal["total_cost_usd"]);
    assert_ledger(&env, &result);
    common::live_report(
        row,
        json!({"passed":true,"run_id":id,"usage":result["usage"]}),
    );
}

fn assert_ledger(env: &common::TestEnv, result: &Value) -> Value {
    let output = env
        .rhand_bare()
        .args(["status", result["run_id"].as_str().unwrap(), "--json"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let state = common::parse_json(&output.stdout);
    assert_eq!(state["usage"], result["usage"]);
    let output = env
        .rhand_bare()
        .args([
            "runs",
            "--since",
            "1h",
            "--harness",
            result["harness"]["id"].as_str().unwrap(),
            "--limit",
            "0",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    let rows: Vec<Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["usage"], state["usage"]);
    let output = env
        .rhand_bare()
        .args([
            "usage", "--since", "1h", "--by", "harness", "--by", "model", "--json",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    let report = common::parse_json(&output.stdout);
    let group = &report["groups"][0];
    assert_eq!(group["runs"], 1);
    for key in [
        "input_tokens",
        "output_tokens",
        "cache_read_tokens",
        "cache_write_tokens",
        "reasoning_tokens",
    ] {
        assert_eq!(group["usage"][key], state["usage"][key], "{key}");
    }
    state
}

#[test]
#[ignore = "RHAND_LIVE=1; real Claude Haiku call"]
fn paid_usage_ledger_claude_native() {
    let row = "paid_usage_ledger_claude_native";
    common::require_live(row);
    let env = common::TestEnv::new();
    let output = env
        .rhand_live()
        .args([
            "run",
            "-H",
            "claude",
            "-m",
            "haiku",
            "--route",
            "claude-subscription",
            "--json",
            "Reply: ok",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let result = common::parse_json(&output.stdout);
    let state = assert_ledger(&env, &result);
    assert_eq!(state["cost"]["source"], "native");
    assert_eq!(state["cost"]["usd"], result["usage"]["cost_usd"]);
    assert!(state["cost"]["basis"]
        .as_str()
        .unwrap()
        .contains("not billed"));
    common::live_report(
        row,
        json!({"passed":true,"run_id":result["run_id"],"cost":state["cost"]}),
    );
}

#[test]
#[ignore = "RHAND_LIVE=1; real Codex Luna low call"]
fn paid_usage_ledger_codex_estimate() {
    let row = "paid_usage_ledger_codex_estimate";
    common::require_live(row);
    let mut env = common::TestEnv::new();
    env.use_codex_live_cwd();
    let output = env
        .rhand_live()
        .args([
            "run",
            "-H",
            "codex",
            "-m",
            "gpt-6-luna",
            "-e",
            "low",
            "--route",
            "codex-chatgpt",
            "--json",
            "Reply: ok",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let result = common::parse_json(&output.stdout);
    let state = assert_ledger(&env, &result);
    assert_eq!(state["cost"]["source"], "list_price_estimate");
    assert!(state["cost"]["usd"].as_f64().is_some_and(|usd| usd >= 0.0));
    assert!(result["usage"]["cost_usd"].is_null());
    common::live_report(
        row,
        json!({"passed":true,"run_id":result["run_id"],"cost":state["cost"]}),
    );
}

#[test]
#[ignore = "RHAND_LIVE=1; real Muse offline echo, subject to native sandbox grant"]
fn free_usage_ledger_muse_echo() {
    let row = "free_usage_ledger_muse_echo";
    common::require_live(row);
    let env = common::TestEnv::new();
    let output = env
        .rhand_live()
        .args([
            "run",
            "-H",
            "muse",
            "--json",
            "say hi",
            "--",
            "--provider",
            "echo",
        ])
        .output()
        .unwrap();
    let result = common::parse_json(&output.stdout);
    if !output.status.success() {
        common::live_report(
            row,
            json!({"passed":false,"run_id":result["run_id"],"failure":result["failure"]}),
        );
        panic!(
            "Muse ledger proof blocked or failed (no sandbox bypass): {}",
            result["failure"]
        );
    }
    let state = assert_ledger(&env, &result);
    // Echo may publish no tokens: verify honest absence, never invent zero.
    if result["usage"]["input_tokens"].is_null() {
        assert!(state["usage"].get("input_tokens").is_none());
    }
    common::live_report(
        row,
        json!({"passed":true,"run_id":result["run_id"],"usage_reported":result["usage"],"cost":state["cost"]}),
    );
}

#[test]
#[ignore = "RHAND_LIVE=1; real API call, requires DEEPSEEK_API_KEY"]
fn paid_usage_ledger_api() {
    let row = "paid_usage_ledger_api";
    common::require_live(row);
    assert!(
        std::env::var("DEEPSEEK_API_KEY").is_ok_and(|key| !key.is_empty()),
        "set DEEPSEEK_API_KEY for the live API ledger proof"
    );
    let env = common::TestEnv::new();
    let output = env
        .rhand_live()
        .args(["call", "--provider", "deepseek", "--json", "Reply: ok"])
        .output()
        .unwrap();
    let result = common::parse_json(&output.stdout);
    if result["failure"]["native_code"] == "insufficient_balance_error" {
        common::live_report(
            row,
            json!({"external_blocked":"DeepSeek account balance (HTTP 402)","run_id":result["run_id"]}),
        );
        return;
    }
    assert!(
        output.status.success(),
        "API ledger proof failed: {}",
        result["failure"]
    );
    let state = assert_ledger(&env, &result);
    assert!(state["usage"]["input_tokens"].as_u64().is_some());
    common::live_report(
        row,
        json!({"passed":true,"run_id":result["run_id"],"cost":state["cost"]}),
    );
}

#[test]
#[ignore = "RHAND_LIVE=1; real held Claude run, cancelled after observed usage"]
fn paid_usage_ledger_cancel_keeps_observed() {
    let row = "paid_usage_ledger_cancel_keeps_observed";
    common::require_live(row);
    let env = common::TestEnv::new();
    let output = env
        .rhand_live()
        .args([
            "run",
            "-H",
            "claude",
            "-m",
            "haiku",
            "--route",
            "claude-subscription",
            "--perms",
            "yolo",
            "--mailbox",
            "--detach",
            "--json",
            "Reply: ok",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let accepted = common::parse_json(&output.stdout);
    let id = accepted["run_id"].as_str().unwrap();
    let mut reaper = common::Reaper::new(id);
    // Queue before idle auto-close; the first turn proves usage and the second blocks.
    let prompt = format!(
        "Run exactly this shell command in the foreground and wait for it to finish: `{}`. Do not background it, do not set a tool timeout, do not use yield or stop it. Do not do any other work. After it finishes reply DONE.",
        common::MARKER_CMD
    );
    let sent = env
        .rhand_bare()
        .args(["send", id, &prompt, "--mode", "queue", "--json"])
        .output()
        .unwrap();
    assert!(sent.status.success(), "{sent:?}");
    let start = Instant::now();
    let observed = loop {
        let output = env
            .rhand_bare()
            .args(["status", id, "--json"])
            .output()
            .unwrap();
        assert!(output.status.success());
        let state = common::parse_json(&output.stdout);
        if state["usage"]["input_tokens"].as_u64().is_some() {
            break state;
        }
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "no observed usage: {state}"
        );
        std::thread::sleep(Duration::from_millis(150));
    };
    let marker = common::Marker::wait(&env.work, "rhand-marker.pid", Duration::from_secs(70));
    reaper.register(marker.process);
    let dir = env.home.join("runs").join(id);
    let before: Value =
        serde_json::from_slice(&std::fs::read(dir.join("state.json")).unwrap()).unwrap();
    assert_eq!(before["state"], "running", "{before}");
    assert!(before["finished_at"].is_null(), "{before}");
    assert_eq!(
        common::read_events(&dir)
            .iter()
            .filter(|event| event["type"] == "turn_completed")
            .count(),
        1,
        "second turn already completed"
    );
    common::assert_tree_visible(id, &marker, before["child_pid"].as_u64().unwrap() as u32);
    let cancelled = env
        .rhand_bare()
        .args(["cancel", id, "--wait", "30", "--json"])
        .output()
        .unwrap();
    assert_eq!(
        cancelled.status.code(),
        Some(130),
        "{}",
        String::from_utf8_lossy(&cancelled.stderr)
    );
    let result = common::parse_json(&cancelled.stdout);
    assert_eq!(result["status"], "cancelled");
    common::assert_no_survivors(id, &marker, Duration::from_secs(10));
    for key in [
        "input_tokens",
        "output_tokens",
        "cache_read_tokens",
        "cache_write_tokens",
        "reasoning_tokens",
    ] {
        if let Some(prior) = observed["usage"][key].as_u64() {
            assert!(
                result["usage"][key]
                    .as_u64()
                    .is_some_and(|total| total >= prior),
                "cancel lost observed {key}: {observed} -> {result}"
            );
        }
    }
    let state = assert_ledger(&env, &result);
    common::live_report(
        row,
        json!({"passed":true,"run_id":id,"usage":state["usage"]}),
    );
}
