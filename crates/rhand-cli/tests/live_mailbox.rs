//! Live mailbox rows: Codex memory smoke and L1-L6 + L2a (DESIGN §10.3), steering real
//! `claude` (stream-json input) and real `codex app-server` runs.
//!
//! Every row is `#[ignore]`, `paid_`-prefixed and fails loudly without `RHAND_LIVE=1`.
//! Cheapest models only (claude `haiku-fast`, codex `codex-mini` = gpt-6-luna), tiny prompts.
//! Rows assert MECHANICS (states, evidence lines, record counts, the settled status), never
//! that the model obeyed. A row that needs a model-produced prerequisite (a tool call) first
//! observes it; if the model did not produce it the row prints `LIVE-PREREQ-NOT-REACHED`,
//! reports `result: "prerequisite_not_reached"` and does NOT count as a pass.
//!
//! Run: `RHAND_LIVE=1 cargo test -p rhand-cli --test live_mailbox -- --ignored --test-threads=1`
//! (alphabetical order matters: L6 resumes the sessions L1 and L4 leave in `<repo>/.tmp/live-seeds/`;
//! it makes its own base run when a seed is missing).
//! Rows append JSON to `$RHAND_LIVE_REPORT` (default `<repo>/.tmp/live-report.ndjson`).

mod common;

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::{Duration, Instant};

// ---------------------------------------------------------------- plumbing

fn require_cli(harness: &str) {
    let binary = std::env::var(common::bin_env(harness)).unwrap_or_else(|_| harness.into());
    let out = std::process::Command::new(&binary)
        .arg("--version")
        .output()
        .unwrap_or_else(|e| panic!("install {harness} and authenticate it: {binary}: {e}"));
    assert!(out.status.success(), "{binary} --version failed");
}

/// A fresh isolated store whose run dirs survive the test (captures are evidence).
fn live_env(h: &str) -> common::TestEnv {
    let mut env = capture_live_env(h);
    if h == "codex" {
        env.use_codex_live_cwd();
    }
    env
}

fn capture_live_env(h: &str) -> common::TestEnv {
    require_cli(h);
    let mut env = common::TestEnv::new();
    let captures = std::env::var_os("RHAND_LIVE_CAPTURE")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.tmp/live-captures/mailbox")
        });
    std::fs::create_dir_all(&captures).expect("capture root");
    let root = tempfile::Builder::new()
        .prefix("mb-")
        .tempdir_in(captures)
        .expect("capture dir")
        .keep();
    env.home = root.join("home");
    std::fs::create_dir_all(&env.home).unwrap();
    env
}

fn seeds_dir() -> PathBuf {
    let d = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.tmp/live-seeds");
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn nonce() -> u32 {
    (std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos()
        % 9000)
        + 1000
}

fn rhand(env: &common::TestEnv, args: &[&str], timeout_s: u64) -> Output {
    let mut cmd = env.rhand_live();
    cmd.timeout(Duration::from_secs(timeout_s)).args(args);
    cmd.output().expect("spawn rhand")
}

fn json_of(out: &Output, what: &str) -> Value {
    let s = String::from_utf8_lossy(&out.stdout);
    serde_json::from_str(s.trim()).unwrap_or_else(|e| {
        panic!(
            "{what}: stdout is not JSON ({e}):\n{s}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stderr)
        )
    })
}

/// Poll a real, externally-progressing condition (never a stand-in for a race barrier).
fn poll<T>(what: &str, secs: u64, mut f: impl FnMut() -> Option<T>) -> Option<T> {
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        if let Some(v) = f() {
            return Some(v);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    eprintln!("poll timed out: {what}");
    None
}

struct Run {
    id: String,
    dir: PathBuf,
}

/// Preset selector + extras per harness.
fn sel(h: &str) -> Vec<&'static str> {
    match h {
        "claude" => vec![
            "-c",
            "haiku-fast",
            "--strict-model",
            "--require-billing",
            "subscription",
        ],
        "codex" => vec!["-c", "codex-mini"],
        "agy" => vec!["-m", "hydrogen", "-e", "low", "--perms", "yolo"],
        _ => unreachable!(),
    }
}

/// `rhand run --mailbox --detach --json <sel> <extra> <prompt>`.
fn start(env: &common::TestEnv, h: &str, extra: &[&str], prompt: &str) -> Run {
    let mut args = vec!["run", "--mailbox", "--detach", "--json", "--timeout", "240"];
    args.extend(sel(h));
    args.extend(extra);
    args.push(prompt);
    let out = rhand(env, &args, 60);
    let v = json_of(&out, "run --detach");
    Run {
        id: v["run_id"].as_str().expect("run_id").into(),
        dir: PathBuf::from(v["run_dir"].as_str().expect("run_dir")),
    }
}

fn native(run: &Run) -> Vec<Value> {
    std::fs::read_to_string(run.dir.join("stdout.native"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

fn stdin_native(run: &Run) -> Vec<Value> {
    std::fs::read_to_string(run.dir.join("stdin.native"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

/// One-based lines of stdout.native matching `pred`.
fn lines_where(run: &Run, pred: impl Fn(&Value) -> bool) -> Vec<usize> {
    native(run)
        .iter()
        .enumerate()
        .filter(|(_, v)| pred(v))
        .map(|(i, _)| i + 1)
        .collect()
}

fn is_claude_result(v: &Value) -> bool {
    v["type"] == "result"
}
fn is_claude_tool_use(v: &Value) -> bool {
    v["type"] == "assistant"
        && v["message"]["content"]
            .as_array()
            .is_some_and(|c| c.iter().any(|b| b["type"] == "tool_use"))
}
fn is_codex_command_started(v: &Value) -> bool {
    v["method"] == "item/started" && v["params"]["item"]["type"] == "commandExecution"
}
fn is_codex_turn_completed(v: &Value) -> bool {
    v["method"] == "turn/completed"
}

fn send(env: &common::TestEnv, id: &str, text: &str, mode: &str, wait: u64) -> (Value, i32) {
    let w = wait.to_string();
    let out = rhand(
        env,
        &["send", id, text, "--mode", mode, "--json", "--wait", &w],
        wait + 60,
    );
    let code = out.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let v = serde_json::from_str(stdout.trim()).unwrap_or_else(
        |_| json!({"unparsed_stdout": stdout, "stderr": String::from_utf8_lossy(&out.stderr)}),
    );
    (v, code)
}

fn inbox(env: &common::TestEnv, id: &str) -> Vec<Value> {
    let out = rhand(env, &["inbox", id, "--json"], 30);
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

fn settle(env: &common::TestEnv, run: &Run) -> Value {
    let out = rhand(env, &["wait", &run.id, "--timeout", "240"], 300);
    json_of(&out, "wait")
}

fn history_evidence(msg: &Value, state: &str) -> Option<String> {
    msg["history"].as_array()?.iter().find_map(|h| {
        (h["state"] == state).then(|| h["evidence"].as_str().unwrap_or("").to_string())
    })
}

/// `stdout.native:<n> ...` -> n.
fn evidence_line(ev: &str) -> Option<usize> {
    ev.split("stdout.native:")
        .nth(1)?
        .split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()
}

fn events(run: &Run) -> Vec<Value> {
    common::read_events(&run.dir)
}

fn journal_ops(run: &Run) -> Vec<String> {
    std::fs::read_to_string(run.dir.join("mail.ndjson"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .map(|v| v["op"].as_str().unwrap_or("?").to_string())
        .collect()
}

fn check_mail_envelope(harness: &str, launch_flags: &[&str], mode: &str) {
    common::require_live("mail envelope");
    let mut env = capture_live_env(harness);
    if harness == "codex" {
        let git_root = env.home.parent().unwrap().join("git");
        env.use_codex_live_cwd_in(&git_root);
    }
    let mut extra = vec!["--mail-envelope"];
    extra.extend_from_slice(launch_flags);
    let run = start(&env, harness, &extra, "Reply OK. No tools.");
    let _reaper = common::Reaper::new(&run.id);
    eprintln!("{harness} evidence: {}", run.dir.display());
    let text = "  Reply \"OK\". No tools.\n\n";
    let out = env
        .rhand_live()
        .env("RHAND_RUN_ID", &run.id)
        .env("RHAND_INVOKER", "agent")
        .args([
            "send", &run.id, "-", "--mode", mode, "--json", "--wait", "60",
        ])
        .write_stdin(text)
        .timeout(Duration::from_secs(90))
        .output()
        .unwrap();
    let msg = json_of(&out, "send --wait");
    assert!(
        out.status.success(),
        "{msg}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let id = msg["id"].as_str().unwrap();
    let expected = format!(
        "[rhand mail {id}: sent via rhand by run {} (agent); not typed by the user]\n\n{text}",
        run.id
    );
    assert_eq!(msg["text"], text);
    assert_eq!(msg["rendered_text"], expected);
    assert_eq!(msg["state"], "consumed");
    let result = settle(&env, &run);
    assert_eq!(result["status"], "succeeded", "{result}");
    let frames = stdin_native(&run);
    let acp_id = format!("rhand-mail:{id}");
    let delivered: Vec<_> = frames
        .iter()
        .filter_map(|frame| match harness {
            "claude" if frame["uuid"] == id => Some(&frame["message"]["content"]),
            "codex" if frame["params"]["clientUserMessageId"] == id => {
                Some(&frame["params"]["input"][0]["text"])
            }
            "agy" if frame["id"] == acp_id => Some(&frame["params"]["prompt"][0]["text"]),
            _ => None,
        })
        .collect();
    assert_eq!(delivered, [&json!(expected)]);
    if mode == "restart" {
        assert_eq!(msg["delivered_as"], "restart");
        assert_eq!(
            frames
                .iter()
                .filter(|frame| frame["request"]["subtype"] == "interrupt")
                .count(),
            1
        );
    }
    common::live_report(
        &format!("R36/{harness}"),
        json!({"status": result["status"], "run_id": run.id, "message_id": id, "delivered_as": msg["delivered_as"]}),
    );
}

#[test]
#[ignore = "paid live row: RHAND_LIVE=1, Claude Haiku low"]
fn paid_mail_envelope_claude_restart() {
    check_mail_envelope(
        "claude",
        &["-e", "low", "--perms", "workspace-write"],
        "restart",
    );
}

#[test]
#[ignore = "paid live row: RHAND_LIVE=1, Codex Luna low"]
fn paid_mail_envelope_codex_queue() {
    check_mail_envelope("codex", &["--perms", "workspace-write"], "queue");
}

#[test]
#[ignore = "paid live row: RHAND_LIVE=1, agy Flash low yolo"]
fn paid_mail_envelope_agy_queue() {
    check_mail_envelope("agy", &[], "queue");
}

/// Outcome of a row, written to the live report; printed loudly either way.
fn report(row: &str, result: &str, calls: u32, detail: Value) {
    let line = json!({"result": result, "calls": calls, "detail": detail});
    common::live_report(row, line.clone());
    eprintln!("LIVE-RESULT {row} {line}");
}

fn prereq_not_reached(row: &str, calls: u32, why: &str, run: Option<&Run>) {
    let detail = json!({"why": why, "run_dir": run.map(|r| r.dir.display().to_string())});
    eprintln!("LIVE-PREREQ-NOT-REACHED {row}: {why}");
    report(row, "prerequisite_not_reached", calls, detail);
}

#[test]
#[ignore = "paid live row: requires RHAND_LIVE=1 and authenticated Claude"]
fn paid_claude_mailbox_closed_while_background_bash_keeps_run_unsettled() {
    const ROW: &str = "paid_claude_mailbox_closed_while_background_bash_keeps_run_unsettled";
    common::require_live(ROW);
    let env = live_env("claude");
    let cwd = env.home.parent().unwrap();
    let out = rhand(
        &env,
        &[
            "run",
            "-H", "claude", "-m", "haiku", "-e", "low",
            "--perms", "native", "--require-billing", "subscription",
            "--mailbox", "--detach", "--json", "--timeout", "80",
            "--cwd", cwd.to_str().unwrap(),
            "Use Bash with command `touch bg.start; sleep 25; touch bg.done` and run_in_background=true. As soon as Bash returns the job ID, reply BG_LAUNCHED. Do not check or wait for the job.",
        ],
        60,
    );
    let launch = json_of(&out, "Claude detached launch");
    let run = Run {
        id: launch["run_id"].as_str().unwrap().into(),
        dir: launch["run_dir"].as_str().unwrap().into(),
    };
    eprintln!("{ROW}: run {} at {}", run.id, run.dir.display());
    let closed_while_busy = poll("initial mailbox close during background Bash", 50, || {
        let ops = journal_ops(&run);
        if ops.iter().any(|op| op == "close") && cwd.join("bg.start").is_file() {
            Some(!cwd.join("bg.done").exists())
        } else {
            None
        }
    });
    let refused = rhand(&env, &["send", &run.id, "R33 late mail"], 10);
    let refusal = String::from_utf8(refused.stderr).unwrap();
    let out = rhand(&env, &["status", &run.id, "--json"], 10);
    let status = json_of(&out, "Claude status after refusal");
    let result = settle(&env, &run);
    assert_eq!(closed_while_busy, Some(true), "{result}");
    assert!(native(&run).iter().any(|event| {
        event["message"]["content"]
            .as_array()
            .is_some_and(|blocks| {
                blocks.iter().any(|block| {
                    block["name"] == "Bash" && block["input"]["run_in_background"] == true
                })
            })
    }));
    assert_eq!(status["state"], "running", "{status}");
    assert_eq!(status["mailbox"]["state"], "closed", "{status}");
    assert_eq!(status["mailbox"]["reason"], "idle", "{status}");
    let at = status["mailbox"]["at"].as_str().expect("close time");
    assert_eq!(refused.status.code(), Some(2), "{refusal}");
    assert_eq!(refusal.trim_end(), format!(
        "rhand: mailbox_closed: run {id}'s mailbox closed at a turn boundary at {at} (reason: idle). The message was not stored. The run is still running. Wait for it with `rhand wait {id}`.",
        id = run.id,
    ));
    assert!(!refusal.contains("--resume"), "{refusal}");
    assert!(!journal_ops(&run).iter().any(|op| op == "send"));
    assert_eq!(result["status"], "succeeded", "{result}");
    report(
        ROW,
        "pass",
        1,
        json!({
            "run_id": run.id,
            "mailbox": status["mailbox"],
            "refusal": refusal.trim_end(),
        }),
    );
}

fn session_history(env: &common::TestEnv, h: &str, sid: &str) -> Value {
    let out = rhand(env, &["sessions", "show", sid, "-H", h, "--json"], 120);
    assert!(
        out.status.success(),
        "sessions show {sid}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    json_of(&out, "sessions show")
}

fn seed_write(h: &str, sid: &str, nonce: &str) {
    std::fs::write(
        seeds_dir().join(format!("{h}.json")),
        json!({"sid": sid, "nonce": nonce}).to_string(),
    )
    .unwrap();
}

fn seed_read(h: &str) -> Option<(String, String)> {
    let v: Value =
        serde_json::from_slice(&std::fs::read(seeds_dir().join(format!("{h}.json"))).ok()?).ok()?;
    Some((v["sid"].as_str()?.into(), v["nonce"].as_str()?.into()))
}

fn sum_u64(vs: &[Value], path: &[&str]) -> u64 {
    vs.iter()
        .map(|v| {
            path.iter()
                .try_fold(v, |a, k| a.get(*k))
                .and_then(|x| x.as_u64())
                .unwrap_or(0)
        })
        .sum()
}

// ------------------------------------------------------------------- prices
// USD per MTok. Historical estimate (2026-10-08, from the Claude Code bundled claude-api
// skill rates): [input, output, cache_read, cache_write_5m, cache_write_1h].
fn price(model: &str) -> Option<[f64; 5]> {
    match model {
        "claude-haiku-5-5" => Some([0.1, 0.5, 0.01, 0.125, 0.2]),
        "claude-haiku-4-5" => Some([1.0, 5.0, 0.1, 1.25, 2.0]),
        _ => None,
    }
}

fn price_usage(p: [f64; 5], usage: &Value) -> f64 {
    let n = |k: &str| usage[k].as_f64().unwrap_or(0.0);
    let w5 = usage["cache_creation"]["ephemeral_5m_input_tokens"]
        .as_f64()
        .unwrap_or(0.0);
    let w1 = usage["cache_creation"]["ephemeral_1h_input_tokens"]
        .as_f64()
        .unwrap_or(0.0);
    // When no 5m/1h split is reported, price all writes at the 5m rate (flagged by the caller).
    let (w5, w1) = if w5 + w1 == 0.0 {
        (n("cache_creation_input_tokens"), 0.0)
    } else {
        (w5, w1)
    };
    (n("input_tokens") * p[0]
        + n("output_tokens") * p[1]
        + n("cache_read_input_tokens") * p[2]
        + w5 * p[3]
        + w1 * p[4])
        / 1e6
}

// -------------------------------------------------------------------- claude

const TOOL_PROMPT: &str =
    "Use the Bash tool to run `sleep 8` (label LBL-NONCE), then reply with exactly: FIRST_DONE";

/// A claude tool run, steered or restarted after the Bash tool_use is observed.
/// Returns (env, run, send result) or None when the prerequisite was not reached.
fn claude_tool_row(
    row: &str,
    text: &str,
    mode: &str,
) -> Option<(common::TestEnv, Run, Value, i32, String)> {
    common::require_live(row);
    let env = live_env("claude");
    let n = nonce().to_string();
    let prompt = TOOL_PROMPT.replace("NONCE", &n);
    let run = start(&env, "claude", &["--perms", "yolo"], &prompt);
    let tool = poll("claude Bash tool_use", 90, || {
        let ls = lines_where(&run, is_claude_tool_use);
        ls.first().copied()
    });
    let Some(tool_line) = tool else {
        let _ = settle(&env, &run);
        prereq_not_reached(row, 1, "no tool_use within 90 s", Some(&run));
        return None;
    };
    if !lines_where(&run, is_claude_result).is_empty() {
        let _ = settle(&env, &run);
        prereq_not_reached(
            row,
            1,
            "turn already ended when the tool_use was seen",
            Some(&run),
        );
        return None;
    }
    eprintln!("{row}: tool_use at stdout.native:{tool_line}; sending {mode}");
    let (msg, code) = send(&env, &run.id, text, mode, 90);
    Some((env, run, msg, code, n))
}

#[test]
#[ignore = "live paid: RHAND_LIVE=1, claude haiku"]
fn paid_l1_claude_steer_mid_tool() {
    let row = "L1";
    let steer_text = format!("Also include the word STEERED_{} in your reply.", nonce());
    let Some((env, run, msg, code, n)) = claude_tool_row(row, &steer_text, "steer") else {
        return;
    };
    let r = settle(&env, &run);
    let m = inbox(&env, &run.id)
        .into_iter()
        .find(|m| m["id"] == msg["id"])
        .expect("message in inbox");
    let results = lines_where(&run, is_claude_result);
    let nat = native(&run);
    let result_recs: Vec<Value> = nat
        .iter()
        .filter(|v| is_claude_result(v))
        .cloned()
        .collect();
    let delivered = history_evidence(&m, "delivered").unwrap_or_default();
    let consumed = history_evidence(&m, "consumed").unwrap_or_default();
    let dl = evidence_line(&delivered);
    let cl = evidence_line(&consumed);
    let detail = json!({
        "send_exit": code, "state": m["state"], "delivered_as": m["delivered_as"],
        "delivered_evidence": delivered, "consumed_evidence": consumed,
        "result_lines": results, "status": r["status"], "usage": r["usage"],
        "native_result_usage": result_recs.iter().map(|v| v["usage"].clone()).collect::<Vec<_>>(),
        "final_text": r["final_text"], "journal": journal_ops(&run),
        "run_dir": run.dir.display().to_string(),
    });
    report(row, "observed", 1, detail.clone());
    if let Some(sid) = r["native_session_id"].as_str() {
        seed_write("claude", sid, &n);
    }
    // mechanics
    assert_eq!(code, 0, "send --wait must see consumed: {msg}");
    assert_eq!(m["state"], "consumed", "{m}");
    assert!(
        delivered.contains("queued"),
        "delivered = lifecycle queued: {delivered}"
    );
    let (dl, cl) = (dl.expect("delivered line"), cl.expect("consumed line"));
    let echo = &nat[cl - 1];
    assert_eq!(
        echo["uuid"], m["id"],
        "consumed cites the replay echo of our id: {echo}"
    );
    assert_eq!(echo["isReplay"], true, "{echo}");
    assert_eq!(nat[dl - 1]["type"], "command_lifecycle");
    assert_eq!(
        results.len(),
        1,
        "a successful mid-tool steer has ONE result: {results:?}"
    );
    assert!(cl < results[0], "consumed before that turn's result");
    assert_eq!(r["status"], "succeeded", "{r}");
    assert_eq!(r["tags"]["rhand_mailbox"], "claude-stream-json");
    let u = &result_recs[0]["usage"];
    assert_eq!(r["usage"]["input_tokens"], u["input_tokens"]);
    assert_eq!(r["usage"]["output_tokens"], u["output_tokens"]);
    assert_eq!(
        r["usage"]["cache_read_tokens"],
        u["cache_read_input_tokens"]
    );
    assert_eq!(
        r["usage"]["cache_write_tokens"],
        u["cache_creation_input_tokens"]
    );
    assert_eq!(journal_ops(&run).last().map(String::as_str), Some("close"));
}

#[test]
#[ignore = "live paid: RHAND_LIVE=1, claude haiku"]
fn paid_l2_claude_queue_and_l2a_cost_scope() {
    let row = "L2";
    common::require_live(row);
    let env = live_env("claude");
    let run = start(
        &env,
        "claude",
        &[],
        "Write the numbers 1 to 80, one per line, then the word TURN_ONE_END.",
    );
    // Prerequisite: send while turn 1 is in flight (init seen, no result yet).
    let init = poll("claude init", 90, || {
        lines_where(&run, |v| v["type"] == "system" && v["subtype"] == "init")
            .first()
            .copied()
    });
    if init.is_none() || !lines_where(&run, is_claude_result).is_empty() {
        let _ = settle(&env, &run);
        prereq_not_reached(row, 1, "no init, or turn 1 already ended", Some(&run));
        return;
    }
    let (msg, code) = send(&env, &run.id, "Reply with exactly: TURN_TWO", "queue", 120);
    let r = settle(&env, &run);
    let m = inbox(&env, &run.id)
        .into_iter()
        .find(|m| m["id"] == msg["id"])
        .expect("message");
    let nat = native(&run);
    let results = lines_where(&run, is_claude_result);
    let result_recs: Vec<Value> = nat
        .iter()
        .filter(|v| is_claude_result(v))
        .cloned()
        .collect();
    let delivered = history_evidence(&m, "delivered").unwrap_or_default();
    let consumed = history_evidence(&m, "consumed").unwrap_or_default();

    // ---- L2a: cost scope measurement (recorded BEFORE any assertion) ----
    let l2a = {
        let served = result_recs
            .first()
            .and_then(|v| v["modelUsage"].as_object())
            .and_then(|o| o.keys().next().cloned())
            .unwrap_or_default();
        let p = price(&served);
        let turns: Vec<Value> = result_recs
            .iter()
            .map(|v| {
                let own = p.map(|p| price_usage(p, &v["usage"]));
                json!({
                    "total_cost_usd": v["total_cost_usd"],
                    "modelUsage_costUSD": v["modelUsage"][&served]["costUSD"],
                    "usage": v["usage"],
                    "modelUsage_tokens": v["modelUsage"][&served],
                    "priced_own_tokens_usd": own,
                })
            })
            .collect();
        let tc: Vec<f64> = result_recs
            .iter()
            .filter_map(|v| v["total_cost_usd"].as_f64())
            .collect();
        let own: Vec<f64> = turns
            .iter()
            .filter_map(|t| t["priced_own_tokens_usd"].as_f64())
            .collect();
        let verdict = if tc.len() == 2 && own.len() == 2 {
            let rel = |a: f64, b: f64| ((a - b) / b.max(1e-12)).abs();
            let per_turn = rel(tc[1], own[1]);
            let running = rel(tc[1], own[0] + own[1]);
            json!({
                "turn1_reported_vs_priced_rel_err": rel(tc[0], own[0]),
                "turn2_reported_vs_own_tokens_rel_err (per-turn reading)": per_turn,
                "turn2_reported_vs_sum_of_priced_turns_rel_err (running-total reading)": running,
                "matches": if per_turn < 0.02 && running >= 0.02 { "per-turn" }
                           else if running < 0.02 && per_turn >= 0.02 { "running-total" }
                           else { "ambiguous" },
            })
        } else {
            json!({"matches": "not measurable: need two result records and a known price", "served": served})
        };
        json!({"served": served, "price_per_mtok": p, "turns": turns, "verdict": verdict})
    };
    report("L2a", "measurement", 0, l2a.clone());
    eprintln!(
        "L2a MEASUREMENT {}",
        serde_json::to_string_pretty(&l2a).unwrap()
    );

    let detail = json!({
        "send_exit": code, "state": m["state"], "delivered_as": m["delivered_as"],
        "delivered_evidence": delivered, "consumed_evidence": consumed,
        "result_lines": results, "status": r["status"], "usage": r["usage"],
        "warnings": r["warnings"], "evidence": r["evidence"], "final_text": r["final_text"],
        "journal": journal_ops(&run), "run_dir": run.dir.display().to_string(),
    });
    report(row, "observed", 1, detail);

    // ---- L2 mechanics ----
    assert_eq!(code, 0, "{msg}");
    assert_eq!(m["state"], "consumed", "{m}");
    assert_eq!(
        m["delivered_as"], "turn",
        "a queued message starts a turn: {m}"
    );
    assert!(results.len() >= 2, "second result expected: {results:?}");
    let (dl, cl) = (
        evidence_line(&delivered).expect("delivered line"),
        evidence_line(&consumed).expect("consumed line"),
    );
    // If rhand had written the frame mid-turn, claude would have said `queued` BEFORE result 1
    // (Q1 l.7 < l.8). `queued` after result 1 shows rhand held it until a proved idle.
    assert!(
        dl > results[0],
        "delivered (queued) must come after turn 1's result: {dl} vs {results:?}"
    );
    assert!(cl > results[0], "consumed in turn 2");
    assert_eq!(nat[cl - 1]["uuid"], m["id"]);
    assert_eq!(r["status"], "succeeded", "{r}");
    assert_eq!(
        r["evidence"].as_str().unwrap_or(""),
        format!("idle_proof@result#{}", results.len()),
        "success rests on the LAST result's idle proof"
    );
    // L2a settled the cost rule: total_cost_usd is a running total, so the run's cost is the last.
    let last_total = result_recs.last().unwrap()["total_cost_usd"]
        .as_f64()
        .unwrap();
    assert!(
        (r["usage"]["cost_usd"].as_f64().unwrap() - last_total).abs() < 1e-9,
        "multi-turn cost = last running total: {} vs {last_total}",
        r["usage"]["cost_usd"]
    );
    assert!(
        !r["warnings"].to_string().contains("cost scope unverified"),
        "{}",
        r["warnings"]
    );
    // Two-result token totals equal the sum of both results (§3.2).
    assert_eq!(
        r["usage"]["input_tokens"].as_u64().unwrap(),
        sum_u64(&result_recs, &["usage", "input_tokens"])
    );
    assert_eq!(
        r["usage"]["output_tokens"].as_u64().unwrap(),
        sum_u64(&result_recs, &["usage", "output_tokens"])
    );
    assert_eq!(
        r["usage"]["cache_read_tokens"].as_u64().unwrap(),
        sum_u64(&result_recs, &["usage", "cache_read_input_tokens"])
    );
    assert_eq!(
        r["usage"]["cache_write_tokens"].as_u64().unwrap(),
        sum_u64(&result_recs, &["usage", "cache_creation_input_tokens"])
    );
}

#[test]
#[ignore = "live paid: RHAND_LIVE=1, claude haiku"]
fn paid_l3_claude_restart() {
    let row = "L3";
    let Some((env, run, msg, code, _n)) =
        claude_tool_row(row, "Reply with exactly: AFTER_RESTART", "restart")
    else {
        return;
    };
    let r = settle(&env, &run);
    let m = inbox(&env, &run.id)
        .into_iter()
        .find(|m| m["id"] == msg["id"])
        .expect("message");
    let sent = stdin_native(&run);
    let interrupts: Vec<&Value> = sent
        .iter()
        .filter(|f| f["type"] == "control_request" && f["request"]["subtype"] == "interrupt")
        .collect();
    let nat = native(&run);
    let results = lines_where(&run, is_claude_result);
    let result_recs: Vec<Value> = nat
        .iter()
        .filter(|v| is_claude_result(v))
        .cloned()
        .collect();
    let evs = events(&run);
    let notices: Vec<&Value> = evs
        .iter()
        .filter(|e| e["type"] == "notice" || e["kind"] == "notice")
        .collect();
    let errors: Vec<&Value> = evs
        .iter()
        .filter(|e| e["type"] == "error" || e["kind"] == "error")
        .collect();
    let consumed = history_evidence(&m, "consumed").unwrap_or_default();
    let detail = json!({
        "send_exit": code, "state": m["state"], "delivered_as": m["delivered_as"],
        "history": m["history"], "interrupt_frames": interrupts.len(),
        "result_lines": results,
        "results": result_recs.iter().map(|v| json!({"is_error": v["is_error"], "subtype": v["subtype"], "terminal_reason": v["terminal_reason"], "result": v["result"]})).collect::<Vec<_>>(),
        "notices": notices, "errors": errors,
        "status": r["status"], "failure": r["failure"], "final_text": r["final_text"],
        "warnings": r["warnings"], "evidence": r["evidence"], "journal": journal_ops(&run),
        "run_dir": run.dir.display().to_string(),
    });
    report(row, "observed", 1, detail);
    assert_eq!(
        interrupts.len(),
        1,
        "one interrupt control_request in stdin.native"
    );
    assert_eq!(code, 0, "{msg}");
    assert_eq!(m["state"], "consumed", "{m}");
    assert_eq!(m["delivered_as"], "restart", "{m}");
    let cl = evidence_line(&consumed).expect("consumed line");
    assert_eq!(nat[cl - 1]["uuid"], m["id"]);
    assert!(
        results.len() >= 2,
        "interrupted turn + new turn: {results:?}"
    );
    assert!(
        cl > results[0],
        "consumed after the interrupted turn's result"
    );
    assert!(
        errors.is_empty(),
        "the interrupted result is a Notice, not an Error: {errors:?}"
    );
    assert!(!notices.is_empty(), "interrupt Notice expected");
    // The run is judged on turn 2.
    let last_ok = result_recs.last().unwrap()["is_error"] == false;
    assert_eq!(
        r["status"] == "succeeded",
        last_ok,
        "final status must follow the LAST turn: {r}"
    );
}

// --------------------------------------------------------------------- codex
// MCP opt-in preserves native Codex transport/shell tests under read-only.

#[test]
#[ignore = "live paid: RHAND_LIVE=1, one codex gpt-6-luna call"]
fn paid_codex_memory_smoke() {
    let row = "paid_codex_memory_smoke";
    common::require_live(row);
    let env = live_env("codex");
    let nonce = ulid::Ulid::new().to_string();
    let prompt = format!("Reply with the word OK. nonce={nonce}");
    let run = start(
        &env,
        "codex",
        &["--perms", "read-only", "--allow-mcp"],
        &prompt,
    );
    let result = settle(&env, &run);
    assert_eq!(result["status"], "succeeded");
    assert_eq!(result["tags"]["rhand_mailbox"], "codex-app-server");
    let path = result["native_session_path"]
        .as_str()
        .expect("persisted mailbox rollout path");
    let rollout = std::fs::read_to_string(path).expect("read mailbox rollout");
    let meta: Value = serde_json::from_str(rollout.lines().next().expect("session metadata"))
        .expect("mailbox rollout JSON");
    assert_eq!(meta["type"], "session_meta");
    let memory_mode = &meta["payload"]["memory_mode"];
    report(
        row,
        "observed",
        1,
        json!({"nonce": nonce, "memory_mode": memory_mode,
            "native_session_id": result["native_session_id"], "session_path": path,
            "run_dir": run.dir.display().to_string()}),
    );
    assert_eq!(memory_mode, "disabled");
}

const CODEX_PROMPT: &str =
    "Run the shell command `sleep 8; echo hi` and then reply with exactly: FIRST_DONE";

fn codex_tool_row(row: &str, text: &str, mode: &str) -> Option<(common::TestEnv, Run, Value, i32)> {
    common::require_live(row);
    let env = live_env("codex");
    let run = start(
        &env,
        "codex",
        &["--perms", "read-only", "--allow-mcp"],
        CODEX_PROMPT,
    );
    let cmd = poll("codex commandExecution", 120, || {
        lines_where(&run, is_codex_command_started).first().copied()
    });
    let Some(cmd_line) = cmd else {
        let _ = settle(&env, &run);
        prereq_not_reached(row, 1, "no commandExecution within 120 s", Some(&run));
        return None;
    };
    if !lines_where(&run, is_codex_turn_completed).is_empty() {
        let _ = settle(&env, &run);
        prereq_not_reached(row, 1, "turn already completed", Some(&run));
        return None;
    }
    eprintln!("{row}: commandExecution at stdout.native:{cmd_line}; sending {mode}");
    let (msg, code) = send(&env, &run.id, text, mode, 90);
    Some((env, run, msg, code))
}

fn user_message_with_client_id(v: &Value, id: &Value) -> bool {
    v["method"] == "item/started"
        && v["params"]["item"]["type"] == "userMessage"
        && v["params"]["item"]["clientId"] == *id
}

#[test]
#[ignore = "live paid: RHAND_LIVE=1, codex gpt-6-luna"]
fn paid_l4_codex_steer() {
    let row = "L4";
    let text = format!("Additionally reply with SECOND_SEEN_{}.", nonce());
    let Some((env, run, msg, code)) = codex_tool_row(row, &text, "steer") else {
        return;
    };
    let r = settle(&env, &run);
    let m = inbox(&env, &run.id)
        .into_iter()
        .find(|m| m["id"] == msg["id"])
        .expect("message");
    let nat = native(&run);
    let sent = stdin_native(&run);
    let thread_start = sent.iter().find(|f| f["method"] == "thread/start");
    let steer_frame = sent.iter().find(|f| f["method"] == "turn/steer");
    let echo_lines = lines_where(&run, |v| user_message_with_client_id(v, &m["id"]));
    let sid = r["native_session_id"].as_str().map(String::from);
    let hist = sid.as_deref().map(|s| session_history(&env, "codex", s));
    let hist_has_text = hist
        .as_ref()
        .is_some_and(|h| h["events"].to_string().contains(&text));
    let detail = json!({
        "send_exit": code, "state": m["state"], "delivered_as": m["delivered_as"],
        "history": m["history"], "echo_lines": echo_lines,
        "thread_start_ephemeral": thread_start.map(|f| f["params"]["ephemeral"].clone()),
        "steer_frame_client_id": steer_frame.map(|f| f["params"]["clientUserMessageId"].clone()),
        "native_session_id": sid, "session_history_has_steered_text": hist_has_text,
        "session_path": hist.as_ref().map(|h| h["session"]["path"].clone()),
        "status": r["status"], "final_text": r["final_text"], "warnings": r["warnings"],
        "journal": journal_ops(&run), "run_dir": run.dir.display().to_string(),
    });
    report(row, "observed", 1, detail);
    if let Some(sid) = &sid {
        seed_write("codex", sid, "codex-L4");
    }
    assert_eq!(code, 0, "{msg}");
    assert_eq!(m["state"], "consumed", "{m}");
    assert_eq!(m["delivered_as"], "steer", "{m}");
    let dl = evidence_line(&history_evidence(&m, "delivered").unwrap_or_default())
        .expect("delivered cites the steer response line");
    let cl = evidence_line(&history_evidence(&m, "consumed").unwrap_or_default())
        .expect("consumed cites the userMessage line");
    assert!(
        nat[dl - 1].get("result").is_some(),
        "steer response: {}",
        nat[dl - 1]
    );
    assert!(
        echo_lines.contains(&cl),
        "consumed line is the clientId echo: {cl} {echo_lines:?}"
    );
    assert_eq!(
        steer_frame.expect("turn/steer frame")["params"]["clientUserMessageId"],
        m["id"]
    );
    assert_eq!(
        thread_start.expect("thread/start frame")["params"]["ephemeral"],
        false,
        "held codex must persist its rollout"
    );
    assert!(sid.is_some(), "native_session_id");
    assert!(
        hist_has_text,
        "`rhand sessions show` must read the held session with the steered text present"
    );
    assert_eq!(r["tags"]["rhand_mailbox"], "codex-app-server");
}

#[test]
#[ignore = "live paid: RHAND_LIVE=1, codex gpt-6-luna"]
fn paid_l5_codex_restart() {
    let row = "L5";
    let Some((env, run, msg, code)) = codex_tool_row(row, "Reply with exactly: AFTER", "restart")
    else {
        return;
    };
    let r = settle(&env, &run);
    let m = inbox(&env, &run.id)
        .into_iter()
        .find(|m| m["id"] == msg["id"])
        .expect("message");
    let nat = native(&run);
    let completed: Vec<(usize, String)> = nat
        .iter()
        .enumerate()
        .filter(|(_, v)| is_codex_turn_completed(v))
        .map(|(i, v)| {
            (
                i + 1,
                v["params"]["turn"]["status"].as_str().unwrap_or("?").into(),
            )
        })
        .collect();
    let echo = lines_where(&run, |v| user_message_with_client_id(v, &m["id"]));
    let evs = events(&run);
    let errors: Vec<&Value> = evs
        .iter()
        .filter(|e| e["type"] == "error" || e["kind"] == "error")
        .collect();
    let sent = stdin_native(&run);
    let methods: Vec<&str> = sent.iter().filter_map(|f| f["method"].as_str()).collect();
    let detail = json!({
        "send_exit": code, "state": m["state"], "delivered_as": m["delivered_as"],
        "history": m["history"], "turn_completed": completed, "echo_lines": echo,
        "frame_methods": methods, "errors": errors,
        "status": r["status"], "failure": r["failure"], "final_text": r["final_text"],
        "warnings": r["warnings"], "journal": journal_ops(&run),
        "run_dir": run.dir.display().to_string(),
    });
    report(row, "observed", 1, detail);
    assert_eq!(code, 0, "{msg}");
    assert_eq!(m["state"], "consumed", "{m}");
    assert_eq!(m["delivered_as"], "restart", "{m}");
    assert!(
        methods.contains(&"turn/interrupt"),
        "interrupt frame: {methods:?}"
    );
    assert_eq!(
        completed.first().map(|c| c.1.as_str()),
        Some("interrupted"),
        "{completed:?}"
    );
    assert!(
        completed.len() >= 2,
        "a second turn completed: {completed:?}"
    );
    let cl = evidence_line(&history_evidence(&m, "consumed").unwrap_or_default()).expect("line");
    assert!(echo.contains(&cl));
    assert!(
        cl > completed[0].0,
        "consumed after the interrupted turn/completed"
    );
    assert!(
        errors.is_empty(),
        "interrupt is a Notice, not an Error: {errors:?}"
    );
    // Final status is judged on the last turn.
    let last_ok = completed.last().unwrap().1 == "completed";
    assert_eq!(
        r["status"] == "succeeded",
        last_ok,
        "final status follows the last turn: {r}"
    );
}

// ------------------------------------------------------------------------ L6

/// Native session id + base nonce for `h`, from a seed or a fresh base run (1 extra call).
fn base_session(env: &common::TestEnv, h: &str, calls: &mut u32) -> (String, String) {
    if let Some(s) = seed_read(h) {
        return s;
    }
    let n = nonce().to_string();
    let prompt = format!("Reply with exactly: BASE_{n}");
    let run = start(env, h, &[], &prompt);
    let r = settle(env, &run);
    *calls += 1;
    let sid = r["native_session_id"]
        .as_str()
        .expect("base native_session_id")
        .to_string();
    (sid, format!("BASE_{n}"))
}

/// Permission-bearing argv flags of the claude command from `describe`.
fn claude_perm_flags(env: &common::TestEnv, extra: &[&str]) -> Vec<String> {
    let mut args = vec![
        "describe",
        "--mailbox",
        "-c",
        "haiku-fast",
        "--perms",
        "workspace-write",
    ];
    args.extend(extra);
    args.push("hi");
    let d = json_of(&rhand(env, &args, 30), "describe");
    let a: Vec<String> = d["command"]["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x.as_str().unwrap().to_string())
        .collect();
    a.iter()
        .enumerate()
        .filter(|(_, s)| s.starts_with("--permission-mode") || s.starts_with("--dangerously"))
        .flat_map(|(i, s)| {
            if s == "--permission-mode" {
                vec![s.clone(), a[i + 1].clone()]
            } else {
                vec![s.clone()]
            }
        })
        .collect()
}

#[test]
#[ignore = "live paid: RHAND_LIVE=1, claude haiku + codex gpt-6-luna"]
fn paid_l6_resume_with_mailbox() {
    let row = "L6";
    common::require_live(row);
    let mut calls = 0u32;
    let mut detail = json!({});

    // ---- claude
    let env = live_env("claude");
    let (sid, base_nonce) = base_session(&env, "claude", &mut calls);
    let fresh_flags = claude_perm_flags(&env, &[]);
    let resume_flags = claude_perm_flags(&env, &["--resume", &sid]);
    let mut args = vec![
        "run",
        "--mailbox",
        "--json",
        "--timeout",
        "180",
        "--resume",
        &sid,
    ];
    args.extend(sel("claude"));
    args.push("Reply with exactly: RESUMED_OK");
    let out = rhand(&env, &args, 240);
    calls += 1;
    let r = json_of(&out, "claude resume");
    let new_sid = r["native_session_id"].as_str().unwrap_or("").to_string();
    let hist = (!new_sid.is_empty()).then(|| session_history(&env, "claude", &new_sid));
    let continued = hist
        .as_ref()
        .is_some_and(|h| h["events"].to_string().contains(&base_nonce));
    detail["claude"] = json!({
        "resumed_from": sid, "new_session_id": new_sid, "status": r["status"],
        "failure": r["failure"], "tags": r["tags"], "warnings": r["warnings"],
        "history_contains_base_nonce": continued,
        "fresh_perm_flags": fresh_flags, "resume_perm_flags": resume_flags,
        "final_text": r["final_text"],
    });
    // missing id (typed, expected free)
    let mut args = vec![
        "run",
        "--mailbox",
        "--json",
        "--timeout",
        "120",
        "--resume",
        "00000000-0000-4000-8000-000000000000",
    ];
    args.extend(sel("claude"));
    args.push("hi");
    let miss = json_of(&rhand(&env, &args, 180), "claude resume missing");
    detail["claude_missing"] = json!({"status": miss["status"], "failure": miss["failure"]});
    calls += 1; // conservative: counted although a missing session should spend nothing

    // ---- codex
    let cenv = live_env("codex");
    let (csid, cnonce) = base_session(&cenv, "codex", &mut calls);
    // Perms comparison: thread/start (a fresh run) vs thread/resume (this resumed run).
    let mut args = vec![
        "run",
        "--mailbox",
        "--json",
        "--timeout",
        "180",
        "--perms",
        "read-only",
        "--allow-mcp",
        "--resume",
        &csid,
    ];
    args.extend(sel("codex"));
    args.push("Reply with exactly: RESUMED_OK");
    let out = rhand(&cenv, &args, 240);
    calls += 1;
    let cr = json_of(&out, "codex resume");
    let crun_dir = PathBuf::from(cr["run_dir"].as_str().unwrap_or(""));
    let crun = Run {
        id: cr["run_id"].as_str().unwrap_or("").into(),
        dir: crun_dir,
    };
    let frames = stdin_native(&crun);
    let resume_frame = frames.iter().find(|f| f["method"] == "thread/resume");
    // The fresh comparison frame comes from L4's run (same --perms read-only) when its dir is known.
    let fresh_params = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.tmp/live-report.ndjson"),
    )
    .ok()
    .and_then(|s| {
        s.lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .rfind(|v| v["row"] == "L4")
    })
    .and_then(|v| v["detail"]["run_dir"].as_str().map(PathBuf::from))
    .and_then(|d| {
        let fr = Run {
            id: String::new(),
            dir: d,
        };
        stdin_native(&fr)
            .into_iter()
            .find(|f| f["method"] == "thread/start")
    });
    let pick = |f: Option<&Value>| {
        f.map(|f| {
            json!({"sandbox": f["params"]["sandbox"], "approvalPolicy": f["params"]["approvalPolicy"]})
        })
    };
    let chist = cr["native_session_id"]
        .as_str()
        .map(|s| session_history(&cenv, "codex", s));
    // The L4 seed's base prompt ran `sleep 8`; without that seed (L4 not yet run, e.g. a fresh
    // worktree under parallel test threads) base_session made a fresh base carrying the nonce.
    let cmarker = if cnonce == "codex-L4" {
        "sleep 8"
    } else {
        cnonce.as_str()
    };
    let ccont = chist
        .as_ref()
        .is_some_and(|h| h["events"].to_string().contains(cmarker));
    detail["codex"] = json!({
        "resumed_from": csid, "native_session_id": cr["native_session_id"], "status": cr["status"],
        "failure": cr["failure"], "tags": cr["tags"], "warnings": cr["warnings"],
        "history_contains_base_prompt": ccont, "base_seed": cnonce,
        "thread_resume_perms": pick(resume_frame), "thread_start_perms": pick(fresh_params.as_ref()),
        "thread_resume_has_ephemeral_false": resume_frame.map(|f| f["params"]["ephemeral"].clone()),
        "final_text": cr["final_text"],
    });
    let mut args = vec![
        "run",
        "--mailbox",
        "--json",
        "--timeout",
        "120",
        "--resume",
        "00000000-0000-4000-8000-000000000000",
    ];
    args.extend(sel("codex"));
    args.push("hi");
    let cmiss = json_of(&rhand(&cenv, &args, 180), "codex resume missing");
    detail["codex_missing"] = json!({"status": cmiss["status"], "failure": cmiss["failure"]});
    calls += 1;

    report(row, "observed", calls, detail.clone());
    eprintln!(
        "L6 detail {}",
        serde_json::to_string_pretty(&detail).unwrap()
    );

    // ---- mechanics
    assert_eq!(r["status"], "succeeded", "claude resume+mailbox: {r}");
    assert_eq!(r["tags"]["rhand_mailbox"], "claude-stream-json");
    assert!(
        continued,
        "claude: the resumed session must contain the base conversation"
    );
    assert_eq!(
        fresh_flags, resume_flags,
        "claude: resume must pass the same permission flags"
    );
    assert_eq!(miss["status"], "failed", "{miss}");
    assert_eq!(miss["failure"]["class"], "invalid_request", "{miss}");
    assert_eq!(
        miss["failure"]["native_code"], "session_not_found",
        "{miss}"
    );
    assert_eq!(cr["status"], "succeeded", "codex resume+mailbox: {cr}");
    assert_eq!(cr["tags"]["rhand_mailbox"], "codex-app-server");
    assert!(
        ccont,
        "codex: the resumed thread must contain the base conversation"
    );
    if let (Some(a), Some(b)) = (pick(resume_frame), pick(fresh_params.as_ref())) {
        assert_eq!(
            a, b,
            "codex: thread/resume carries the same sandbox/approval as thread/start"
        );
    }
    assert_eq!(cmiss["status"], "failed", "{cmiss}");
    assert_eq!(cmiss["failure"]["class"], "invalid_request", "{cmiss}");
    assert_eq!(
        cmiss["failure"]["native_code"], "session_not_found",
        "{cmiss}"
    );
}

// Kept separate so constructed native ordering can exercise the observation race without model calls.
fn r01_parent_running(run: &Run, parent: &str, state: &Value) -> bool {
    // Sample settlement before re-reading the trace: a result must already have its terminal captured.
    let settled = run.dir.join("result.json").exists();
    let parent_ended = native(run)
        .iter()
        .any(|v| is_codex_turn_completed(v) && v["params"]["threadId"] == parent);
    assert!(
        !settled || parent_ended,
        "child completion settled the parent: {}",
        run.dir.display()
    );
    !parent_ended && !settled && state["state"] == "running"
}

#[test]
fn r01_late_parent_terminal_makes_observation_a_prerequisite_miss() {
    // Real files, constructed order: a model cannot reliably be made to settle inside this race.
    for (result_exists, state) in [(true, "running"), (false, "settled"), (true, "settled")] {
        let env = common::TestEnv::new();
        let run = Run {
            id: "synthetic".into(),
            dir: env.path("r01-observation"),
        };
        std::fs::create_dir_all(&run.dir).unwrap();
        std::fs::write(
            run.dir.join("stdout.native"),
            json!({"method":"turn/completed","params":{"threadId":"parent"}}).to_string() + "\n",
        )
        .unwrap();
        if result_exists {
            std::fs::write(run.dir.join("result.json"), "{}").unwrap();
        }
        assert!(!r01_parent_running(&run, "parent", &json!({"state":state})));
    }
}

#[test]
#[should_panic(expected = "child completion settled the parent")]
fn r01_result_without_parent_terminal_is_a_hard_failure() {
    let env = common::TestEnv::new();
    let run = Run {
        id: "synthetic".into(),
        dir: env.path("r01-observation"),
    };
    std::fs::create_dir_all(&run.dir).unwrap();
    std::fs::write(run.dir.join("result.json"), "{}").unwrap();
    r01_parent_running(&run, "parent", &json!({"state":"settled"}));
}

#[test]
fn r01_only_a_running_unsettled_observation_proves_the_prerequisite() {
    let env = common::TestEnv::new();
    let run = Run {
        id: "synthetic".into(),
        dir: env.path("r01-observation"),
    };
    assert!(r01_parent_running(
        &run,
        "parent",
        &json!({"state":"running"})
    ));
    assert!(!r01_parent_running(
        &run,
        "parent",
        &json!({"state":"settled"})
    ));
}

/// Native child ordering needs a model-produced prerequisite; replay covers unavailable shapes.
#[test]
#[ignore = "live paid: RHAND_LIVE=1, codex gpt-6-luna parent and native child"]
fn paid_r01_codex_child_completion_is_scoped() {
    let row = "R01-native-child";
    common::require_live(row);
    let env = live_env("codex");
    let run = start(
        &env,
        "codex",
        &["--perms", "yolo"],
        "Use native collaboration.spawn_agent to create exactly one native child named r01_child, model gpt-6-luna, effort low, fork_turns none. Tell it only: Reply CHILD_OK. Use collaboration.wait_agent until that child finishes. Then run the shell command `sleep 4`. Finally reply PARENT_OK. This is a native child lifecycle test; use the collaboration tools, with no repository reading or edits.",
    );
    let mut observation_miss = "no native child turn/completed was observed before parent termination; retained raw trace shows whether collaboration was available/used";
    let child = poll("native child completes while parent continues", 180, || {
        let nat = native(&run);
        let parent = nat.iter().find_map(|v| {
            (v["id"] == 2)
                .then(|| v.pointer("/result/thread/id").and_then(Value::as_str))
                .flatten()
        })?;
        let child_line = nat.iter().position(|v| {
            is_codex_turn_completed(v)
                && v["params"]["threadId"]
                    .as_str()
                    .is_some_and(|t| t != parent)
                && v["params"]["turn"]["status"] == "completed"
        });
        if let Some(line) = child_line {
            let parent_ended = nat
                .iter()
                .any(|v| is_codex_turn_completed(v) && v["params"]["threadId"] == parent);
            if parent_ended {
                observation_miss = "parent ended before observation";
                return Some(None);
            }
            let status = json_of(&rhand(&env, &["status", &run.id, "--json"], 30), "status");
            if !r01_parent_running(&run, parent, &status) {
                observation_miss = "parent ended before observation or was no longer running";
                return Some(None);
            }
            return Some(Some((line + 1, parent.to_string())));
        }
        if run.dir.join("result.json").exists() {
            r01_parent_running(&run, parent, &json!({"state":"settled"}));
            return Some(None);
        }
        None
    });
    let result = settle(&env, &run);
    let Some(Some((child_line, parent))) = child else {
        prereq_not_reached(row, 1, observation_miss, Some(&run));
        return;
    };
    let nat = native(&run);
    let (parent_line, terminal) = nat
        .iter()
        .enumerate()
        .rev()
        .find(|(_, v)| is_codex_turn_completed(v) && v["params"]["threadId"] == parent)
        .expect("parent terminal retained");
    assert!(parent_line + 1 > child_line);
    let turn = terminal["params"]["turn"]["id"].as_str().unwrap();
    let parent_text = nat
        .iter()
        .rev()
        .find(|v| {
            v["method"] == "item/completed"
                && v["params"]["threadId"] == parent
                && v["params"]["turnId"] == turn
                && v["params"]["item"]["type"] == "agentMessage"
                && v["params"]["item"]["phase"] == "final_answer"
        })
        .expect("parent final answer retained");
    assert_eq!(result["status"], "succeeded", "{result}");
    assert_eq!(result["native_session_id"], parent);
    assert_eq!(result["final_text"], parent_text["params"]["item"]["text"]);
    let evidence = result["evidence"].as_str().expect("closure evidence");
    assert!(
        evidence.contains(&parent)
            && evidence.contains(turn)
            && evidence.contains(&format!("stdout.native:{}", parent_line + 1)),
        "{evidence}"
    );
    report(
        row,
        "observed",
        2,
        json!({"run_id":run.id, "run_dir":run.dir, "parent_thread":parent,
        "child_terminal_line":child_line, "parent_terminal_line":parent_line+1, "evidence":evidence}),
    );
}
