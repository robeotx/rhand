//! E2E: the real `rhand` binary driving `rhand-mock` (docs/ARCHITECTURE.md §5-§7).
//! Native line formats: fixtures/<harness>/ (real captures where
//! present, `synthetic-e2e-*` otherwise).

mod common;

use common::*;
use rhand_core::{Billing, FailureClass, Status};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const CLAUDE_REAL_SUCCESS: &str = "claude/success.ndjson"; // claude 2.1.308, final text AGX_OK
const CLAUDE_REAL_FINAL: &str = "AGX_OK";
const CLAUDE_REAL_SESSION: &str = "d7bbf76f-abb3-4b94-8464-2dbf8fef6083";
const CLAUDE_REAL_SERVED: &str = "claude-haiku-5-5";

fn claude_ok(env: &TestEnv, name: &str) -> (PathBuf, PathBuf) {
    let rec = env.record_path(name);
    let sc = env.scenario(
        name,
        json!({"stdout_file": fixture(CLAUDE_REAL_SUCCESS), "exit_code": 0, "record_to": rec}),
    );
    (sc, rec)
}

// (1) claude success, text mode: final text on stdout, exit 0.
#[test]
fn claude_success_text_mode_prints_final_text() {
    let env = TestEnv::new();
    let (sc, _) = claude_ok(&env, "ok-text");
    let out = env
        .rhand("claude", &sc)
        .args(["run", "-H", "claude", "-m", "haiku", "say AGX_OK"])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        CLAUDE_REAL_FINAL
    );
}

// (1) claude success, --json: honest RunResult + run dir evidence.
#[test]
fn claude_success_json_result_and_run_dir() {
    let env = TestEnv::new();
    let (sc, _) = claude_ok(&env, "ok-json");
    let out = env
        .rhand("claude", &sc)
        .args(["run", "-H", "claude", "-m", "haiku", "--json", "say AGX_OK"])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let raw = parse_json(&out.stdout);
    assert_eq!(raw["schema"], "rhand.run_result/v1");
    let res = parse_result(&out.stdout);

    assert_eq!(res.status, Status::Succeeded);
    assert!(res.failure.is_none());
    assert_eq!(res.final_text.as_deref(), Some(CLAUDE_REAL_FINAL));
    assert_eq!(res.harness.id, "claude");
    let requested = res.model.requested.as_deref().expect("model.requested");
    assert!(requested.contains("haiku"), "requested={requested}");
    assert_eq!(
        res.model.served.as_deref(),
        Some(CLAUDE_REAL_SERVED),
        "served comes from native init/result"
    );
    assert_eq!(res.native_session_id.as_deref(), Some(CLAUDE_REAL_SESSION));
    assert_eq!(
        res.usage.output_tokens,
        Some(47),
        "usage from native result line"
    );
    assert!(
        res.usage.cost_usd.is_some() && res.usage.cost_source.is_some(),
        "claude reports total_cost_usd"
    );
    assert_eq!(
        res.route.evidence.as_deref().map(|e| e.contains("none")),
        Some(true),
        "apiKeySource: none evidence"
    );

    // Run dir: under RHAND_HOME, with events + raw native stdout.
    assert!(
        res.run_dir.starts_with(&env.home),
        "run_dir {} not under RHAND_HOME",
        res.run_dir.display()
    );
    for f in ["events.ndjson", "stdout.native", "result.json"] {
        assert!(res.run_dir.join(f).is_file(), "missing {f} in run dir");
    }
    let events = read_events(&res.run_dir);
    assert_eq!(events.first().unwrap()["type"], "run_started");
    assert_eq!(events.last().unwrap()["type"], "run_finished");
    assert_eq!(events.last().unwrap()["status"], "succeeded");

    // seq 1-based monotonic; every src points at a real native line.
    let native = read_native(&res.run_dir);
    let fixture_lines = std::fs::read_to_string(fixture(CLAUDE_REAL_SUCCESS))
        .unwrap()
        .lines()
        .count();
    assert_eq!(
        native.len(),
        fixture_lines,
        "stdout.native keeps every native line"
    );
    let mut prev = 0;
    let mut with_src = 0;
    for e in &events {
        let seq = e["seq"].as_u64().expect("seq");
        assert!(seq > prev, "seq not monotonic: {seq} after {prev}");
        prev = seq;
        if let Some(src) = e.get("src").and_then(Value::as_u64) {
            with_src += 1;
            assert!(
                src >= 1 && (src as usize) <= native.len(),
                "src {src} out of range 1..={}",
                native.len()
            );
            serde_json::from_str::<Value>(&native[src as usize - 1])
                .expect("src line is native JSON");
        }
    }
    assert!(with_src > 0, "no event carries src");
    assert!(events.iter().any(|e| e["type"] == "assistant_text"));
    assert!(events.iter().any(|e| e["type"] == "session_started"));

    // result.json on disk agrees with stdout.
    let on_disk: Value =
        serde_json::from_str(&std::fs::read_to_string(res.run_dir.join("result.json")).unwrap())
            .unwrap();
    assert_eq!(on_disk["run_id"], raw["run_id"]);
    assert_eq!(on_disk["status"], "succeeded");
}

// (2) exact native command: argv + stdin prompt.
#[test]
fn claude_native_command_is_exact() {
    let env = TestEnv::new();
    let (sc, rec) = claude_ok(&env, "cmd");
    let prompt = "what is 2+2? answer briefly";
    let out = env
        .rhand("claude", &sc)
        .args(["run", "-H", "claude", "-m", "haiku", prompt])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let r = read_record(&rec);
    let args = record_args(&r);
    assert!(args.contains(&"-p".to_string()), "argv {args:?}");
    assert!(
        has_pair(&args, "--output-format", "stream-json"),
        "argv {args:?}"
    );
    assert!(
        args.contains(&"--verbose".to_string()),
        "stream-json requires --verbose; argv {args:?}"
    );
    // rhand-claude passes `--model=<m>`.
    let model = args
        .iter()
        .find_map(|a| a.strip_prefix("--model="))
        .unwrap_or_else(|| panic!("no --model= in {args:?}"));
    assert!(model.contains("haiku"), "--model {model}");
    assert_eq!(
        r["stdin"].as_str().map(str::trim),
        Some(prompt),
        "prompt goes via stdin"
    );
    assert!(
        !args.iter().any(|a| a.contains(prompt)),
        "prompt must not leak into argv"
    );
    // --perms native (default) passes nothing permission-related.
    assert!(
        !args
            .iter()
            .any(|a| a.contains("permission") || a.contains("dangerously")),
        "native perms add flags: {args:?}"
    );
}

// (2) prompt from stdin when the arg is `-`.
#[test]
fn claude_prompt_from_stdin_dash() {
    let env = TestEnv::new();
    let (sc, rec) = claude_ok(&env, "stdin");
    let out = env
        .rhand("claude", &sc)
        .args(["run", "-H", "claude", "-"])
        .write_stdin("prompt via pipe\n")
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        read_record(&rec)["stdin"].as_str().map(str::trim),
        Some("prompt via pipe")
    );
}

// (2) persona from RHAND_CONFIG persona_dirs -> --append-system-prompt-file <run_dir>/claude-persona.md
// (canonical: the file form avoids argv leaks and length limits).
#[test]
fn claude_persona_becomes_append_system_prompt() {
    let mut env = TestEnv::new();
    let marker = "You are the E2E reviewer persona. MARKER-7f3a.";
    let pdir = env.dir.path().join("personas");
    env.write("personas/e2e-reviewer.md", &format!("{marker}\n"));
    env.with_config(&format!(
        "persona_dirs = [{:?}]\n",
        pdir.display().to_string()
    ));
    let (sc, rec) = claude_ok(&env, "persona");
    let out = env
        .rhand("claude", &sc)
        .args(["run", "-H", "claude", "-a", "e2e-reviewer", "--json", "hi"])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let args = record_args(&read_record(&rec));
    let res = parse_result(&out.stdout);
    let sp = arg_after(&args, "--append-system-prompt-file")
        .unwrap_or_else(|| panic!("no --append-system-prompt-file in {args:?}"));
    assert_eq!(
        Path::new(sp),
        res.run_dir.join("claude-persona.md"),
        "persona file lives in the run dir"
    );
    let body = std::fs::read_to_string(sp).expect("persona file written");
    assert!(body.contains("MARKER-7f3a"), "persona file {body:?}");
    assert!(
        !args.iter().any(|a| a.contains("MARKER-7f3a")),
        "persona text must not be on argv: {args:?}"
    );
    assert_eq!(res.persona.as_deref(), Some("e2e-reviewer"));
}

// (3) exit 0 without a terminal result line is NOT success.
#[test]
fn exit_zero_without_result_is_protocol_error() {
    let env = TestEnv::new();
    let sc = env.scenario(
        "noresult",
        json!({"stdout_file": fixture("claude/synthetic-e2e-no-result.ndjson"), "exit_code": 0}),
    );
    let out = env
        .rhand("claude", &sc)
        .args(["run", "-H", "claude", "--json", "hi"])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(1),
        "stdout: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let res = parse_result(&out.stdout);
    assert_eq!(res.status, Status::Failed);
    assert_eq!(
        res.failure.as_ref().map(|f| f.class),
        Some(FailureClass::ProtocolError)
    );
    assert_eq!(res.exit.code, Some(0));
    let events = read_events(&res.run_dir);
    assert_eq!(events.last().unwrap()["status"], "failed");
}

// (3) text mode failure: one-line typed error on stderr, exit 1.
#[test]
fn text_mode_failure_prints_typed_error_on_stderr() {
    let env = TestEnv::new();
    let sc = env.scenario(
        "noresult-text",
        json!({"stdout_file": fixture("claude/synthetic-e2e-no-result.ndjson"), "exit_code": 0}),
    );
    let out = env
        .rhand("claude", &sc)
        .args(["run", "-H", "claude", "hi"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("protocol_error"),
        "stderr should name the failure class: {err}"
    );
}

// (4) usage limit is typed from native evidence.
#[test]
fn usage_limit_is_typed() {
    let env = TestEnv::new();
    let sc = env.scenario(
        "limit",
        json!({"stdout_file": fixture("claude/synthetic-e2e-usage-limit.ndjson"), "exit_code": 1}),
    );
    let out = env
        .rhand("claude", &sc)
        .args(["run", "-H", "claude", "--json", "hi"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let res = parse_result(&out.stdout);
    assert_eq!(res.status, Status::Failed);
    let f = res.failure.expect("failure");
    assert_eq!(f.class, FailureClass::UsageLimit, "failure: {f:?}");
    assert!(!f.retryable, "a rejected plan window is not retryable now");
    // reset_at, if set, must be the reported one (resetsAt 1792630800 = 2026-10-22T01:00:00Z).
    if let Some(r) = &f.reset_at {
        assert!(
            r.starts_with("2026-10-22T01:00:00"),
            "reset_at {r} not from native resetsAt"
        );
    }
}

// (5) timeout: whole process group dies, exit 124.
#[test]
fn timeout_kills_process_group() {
    let env = TestEnv::new();
    let rec = env.record_path("hang");
    let sc = env.scenario(
        "hang",
        json!({"stdout_lines": [std::fs::read_to_string(fixture("claude/synthetic-e2e-no-result.ndjson")).unwrap().lines().next().unwrap()],
               "hang_secs": 30, "spawn_grandchild_sleep_secs": 60, "record_to": rec}),
    );
    let t0 = Instant::now();
    let out = env
        .rhand("claude", &sc)
        .args(["run", "-H", "claude", "--timeout", "1", "--json", "hi"])
        .output()
        .unwrap();
    let elapsed = t0.elapsed();
    assert_eq!(
        out.status.code(),
        Some(124),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        elapsed < Duration::from_secs(15),
        "timeout took {elapsed:?} (1s + 3s grace expected)"
    );
    let res = parse_result(&out.stdout);
    assert_eq!(res.status, Status::TimedOut);
    assert_eq!(
        res.failure.as_ref().map(|f| f.class),
        Some(FailureClass::Timeout)
    );
    assert!(res.exit.timed_out);
    let gpid = read_record(&rec)["grandchild_pid"]
        .as_u64()
        .expect("grandchild_pid recorded") as u32;
    assert!(
        !wait_dead(gpid, Duration::from_secs(5)),
        "grandchild {gpid} survived the timeout (killpg missing?)"
    );
    assert_eq!(
        read_events(&res.run_dir).last().unwrap()["status"],
        "timed_out"
    );
}

// (6) route: env_unset removes ambient key, env_set expands ${VAR}, secret never lands in the run dir.
#[test]
fn route_overlay_applies_and_secret_stays_out_of_run_dir() {
    let mut env = TestEnv::new();
    let secret = "s3cr3t-e2e-value-91f2c";
    env.with_config(
        r#"
[routes.e2e-route]
harness = "claude"
billing = "coding_plan"
env = { FOO = "${RHAND_TEST_SECRET}" }
env_unset = ["ANTHROPIC_API_KEY"]
"#,
    );
    let rec = env.record_path("route");
    let sc = env.scenario(
        "route",
        json!({"stdout_file": fixture(CLAUDE_REAL_SUCCESS), "exit_code": 0, "record_to": rec,
               "record_env_values": ["FOO"]}),
    );
    let out = env
        .rhand("claude", &sc)
        .env("ANTHROPIC_API_KEY", "sk-ant-ambient-e2e-0000")
        .env("RHAND_TEST_SECRET", secret)
        .args([
            "run",
            "-H",
            "claude",
            "--route",
            "e2e-route",
            "--json",
            "hi",
        ])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let r = read_record(&rec);
    let child_env = r["env"].as_object().unwrap();
    assert!(
        !child_env.contains_key("ANTHROPIC_API_KEY"),
        "env_unset not applied"
    );
    assert_eq!(
        child_env.get("FOO").and_then(Value::as_str),
        Some(secret),
        "env_set ${{VAR}} not expanded"
    );

    let res = parse_result(&out.stdout);
    assert_eq!(res.route.name.as_deref(), Some("e2e-route"));
    assert_eq!(res.route.declared_billing, Billing::CodingPlan);
    assert!(res
        .route
        .env_unset_applied
        .contains(&"ANTHROPIC_API_KEY".to_string()));
    assert!(
        !res.route
            .conflicts
            .contains(&"ANTHROPIC_API_KEY".to_string()),
        "unset key is not a conflict"
    );

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(!stdout.contains(secret), "secret leaked into --json output");
    let hits = dir_contains(&env.home, secret);
    assert!(hits.is_empty(), "secret leaked into run dir: {hits:?}");
    assert!(
        dir_contains(&env.home, "sk-ant-ambient-e2e-0000").is_empty(),
        "ambient key value persisted"
    );
}

/// rhand-mock must record env VALUES only for names the scenario opts into.
/// An ambient secret with a non-key-shaped name must land on disk as "<set>", never verbatim.
#[test]
fn mock_record_never_writes_unlisted_env_values() {
    let env = TestEnv::new();
    let rec = env.record_path("df0028");
    let sc = env.scenario(
        "df0028",
        json!({"stdout_file": fixture(CLAUDE_REAL_SUCCESS), "exit_code": 0, "record_to": rec,
               "record_env_values": ["OPTED_IN_EXACT", "OPTED_PREFIX_*"]}),
    );
    let secret = "fake-value-123";
    let out = env
        .rhand("claude", &sc)
        .env("PLAIN_NAME_CREDENTIAL", secret)
        .env("OPTED_IN_EXACT", "visible-exact")
        .env("OPTED_PREFIX_ONE", "visible-prefix")
        .args(["run", "-H", "claude", "-m", "haiku", "hi"])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let raw = std::fs::read_to_string(&rec).unwrap();
    assert!(!raw.contains(secret), "ambient value written to the record");
    let r = read_record(&rec);
    let e = r["env"].as_object().unwrap();
    assert_eq!(
        e["PLAIN_NAME_CREDENTIAL"], "<set>",
        "key kept, value masked"
    );
    assert_eq!(e["OPTED_IN_EXACT"], "visible-exact");
    assert_eq!(e["OPTED_PREFIX_ONE"], "visible-prefix");
}

#[test]
fn ambient_billing_env_is_reported_as_conflict_without_route() {
    let env = TestEnv::new();
    let (sc, _) = claude_ok(&env, "conflict");
    let out = env
        .rhand("claude", &sc)
        .env("ANTHROPIC_API_KEY", "sk-ant-ambient-e2e-1111")
        .args(["run", "-H", "claude", "--json", "hi"])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let res = parse_result(&out.stdout);
    assert!(
        res.route
            .conflicts
            .contains(&"ANTHROPIC_API_KEY".to_string()),
        "route: {:?}",
        res.route
    );
    assert!(
        dir_contains(&env.home, "sk-ant-ambient-e2e-1111").is_empty(),
        "ambient key value persisted"
    );
}

// (7) missing binary -> typed failure, not a crash.
#[test]
fn missing_harness_binary_is_harness_missing() {
    let env = TestEnv::new();
    let out = env
        .rhand_bare()
        .env("RHAND_CLAUDE_BIN", "/nonexistent/rhand-e2e-claude")
        .args(["run", "-H", "claude", "--json", "hi"])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(1),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let res = parse_result(&out.stdout);
    assert_eq!(res.status, Status::Failed);
    let f = res.failure.expect("failure");
    assert_eq!(f.class, FailureClass::HarnessMissing);
    assert!(
        f.message.contains("RHAND_CLAUDE_BIN") || f.message.contains("PATH"),
        "error should teach the fix: {}",
        f.message
    );
}

// (8) describe: resolved request + provenance + command, runs nothing.
#[test]
fn describe_shows_provenance_and_command() {
    let env = TestEnv::new();
    let (sc, rec) = claude_ok(&env, "describe");
    let out = env
        .rhand("claude", &sc)
        .args(["describe", "-H", "claude", "-m", "haiku", "hi"])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let d = parse_json(&out.stdout);
    assert_eq!(d["request"]["harness"], "claude");
    assert!(
        d["request"]["model"]
            .as_str()
            .unwrap_or_default()
            .contains("haiku"),
        "{d}"
    );
    let prov = d["provenance"].as_object().expect("provenance object");
    assert_eq!(
        prov.get("harness").and_then(Value::as_str),
        Some("cli"),
        "provenance {prov:?}"
    );
    assert!(prov.contains_key("model"), "provenance {prov:?}");
    assert!(d["command"]["program"].is_string(), "{d}");
    let args: Vec<&str> = d["command"]["args"]
        .as_array()
        .expect("command.args")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        args.contains(&"-p") && args.contains(&"stream-json"),
        "args {args:?}"
    );
    assert!(!rec.exists(), "describe must not run the harness");
    assert!(
        dir_contains(&env.home, "run_started").is_empty(),
        "describe must not create a run"
    );
}

#[test]
fn describe_redacts_route_env_values() {
    let mut env = TestEnv::new();
    let secret = "s3cr3t-describe-55aa";
    env.with_config("[routes.r]\nharness = \"claude\"\nbilling = \"coding_plan\"\nenv = { FOO = \"${RHAND_TEST_SECRET}\" }\n");
    let (sc, _) = claude_ok(&env, "describe-route");
    let out = env
        .rhand("claude", &sc)
        .env("RHAND_TEST_SECRET", secret)
        .args(["describe", "-H", "claude", "--route", "r", "hi"])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let s = String::from_utf8_lossy(&out.stdout);
    assert!(!s.contains(secret), "describe leaked route secret: {s}");
    assert!(
        s.contains("FOO"),
        "route env keys should still be shown: {s}"
    );
}

// (9) codex success through the mock.
#[test]
fn codex_success_path() {
    let env = TestEnv::new();
    let rec = env.record_path("codex");
    let sc = env.scenario(
        "codex",
        json!({"stdout_file": fixture("codex/success.ndjson"), "record_to": rec}),
    );
    let out = env
        .rhand("codex", &sc)
        .args(["run", "-H", "codex", "--json", "say pong"])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let res = parse_result(&out.stdout);
    assert_eq!(res.status, Status::Succeeded);
    assert_eq!(res.harness.id, "codex");
    assert_eq!(res.final_text.as_deref(), Some("AGX_OK"));
    assert_eq!(
        res.native_session_id.as_deref(),
        Some("01a161f4-ad47-7ec1-ac75-96893fb04a82")
    );
    // Disjoint classes (rhand-codex rule): native input 29470 includes 7168 cached.
    assert_eq!(res.usage.input_tokens, Some(22302));
    assert_eq!(res.usage.cache_read_tokens, Some(7168));
    assert_eq!(res.usage.output_tokens, Some(7));
    let args = record_args(&read_record(&rec));
    assert!(
        args.contains(&"exec".to_string()) && args.contains(&"--json".to_string()),
        "argv {args:?}"
    );
    let events = read_events(&res.run_dir);
    assert_eq!(events.first().unwrap()["type"], "run_started");
    assert_eq!(events.last().unwrap()["type"], "run_finished");
}

// --stream: events as JSON lines, final line is the RunResult.
#[test]
fn stream_mode_emits_events_then_result() {
    let env = TestEnv::new();
    let (sc, _) = claude_ok(&env, "stream");
    let out = env
        .rhand("claude", &sc)
        .args(["run", "-H", "claude", "--stream", "hi"])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let s = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<Value> = s
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("JSON line"))
        .collect();
    assert!(lines.len() >= 3);
    assert_eq!(lines[0]["type"], "run_started");
    let last = lines.last().unwrap();
    assert_eq!(last["schema"], "rhand.run_result/v1");
    assert_eq!(last["status"], "succeeded");
    assert!(lines[..lines.len() - 1]
        .iter()
        .all(|e| e.get("type").is_some()));
}
