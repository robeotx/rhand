//! Live E2E: the built `rhand` binary against real installed harnesses.
//!
//! Live rows are ignored by default and fail loudly if forced without `RHAND_LIVE=1`.
//! `free_` rows need real CLIs/native stores but spend no model calls; `paid_` rows
//! spend real calls (cheapest models, tiny prompts). The default scanner self-test
//! uses real local processes only and needs no CLI or provider.
//!
//! Gate: `RHAND_LIVE=1 cargo test --workspace -- --ignored free_ paid_`
//! One row: `RHAND_LIVE=1 cargo test -p rhand-cli --test e2e_live -- --ignored paid_claude_persona`
//! Rows append JSON to `$RHAND_LIVE_REPORT` (default `<repo>/.tmp/live-report.ndjson`).
//! Run stores are isolated in temporary directories. Native harnesses still load
//! the user's configuration/hooks and write sessions into ~/.claude and ~/.codex.
//! Codex calls use a test-only launcher that excludes their threads from memory generation.

mod common;

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::{Duration, Instant};

fn require_cli(harness: &str) {
    let binary = std::env::var(common::bin_env(harness)).unwrap_or_else(|_| harness.into());
    let out = std::process::Command::new(&binary)
        .arg("--version")
        .output()
        .unwrap_or_else(|e| {
            panic!(
                "install {harness} and authenticate it (or set {}): {binary}: {e}",
                common::bin_env(harness)
            )
        });
    assert!(
        out.status.success(),
        "{binary} --version failed; install a working {harness} CLI: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Run selector flags per harness (cheapest preset/model).
fn sel(h: &str) -> Vec<&'static str> {
    match h {
        "claude" => vec!["-H", "claude", "-m", "haiku"],
        "codex" => vec!["-c", "codex-mini"],
        "gemini" => vec!["-H", "gemini"],
        _ => unreachable!(),
    }
}

/// Codex keeps its native Git check and gets a fresh cwd under one stable Git root.
fn env_for(h: &str) -> common::TestEnv {
    require_cli(h);
    let mut env = live_env();
    if h == "codex" {
        env.use_codex_live_cwd();
    }
    env
}

fn nonce() -> u32 {
    (std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos()
        % 9000)
        + 1000
}

fn rhand(env: &common::TestEnv, args: &[&str], timeout_s: u64) -> (Output, Duration) {
    let t = Instant::now();
    let mut cmd = env.rhand_live();
    cmd.timeout(Duration::from_secs(timeout_s)).args(args);
    let out = cmd.output().expect("spawn rhand");
    (out, t.elapsed())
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

/// `rhand run <sel> --json <extra> <prompt>` -> RunResult JSON.
fn run(env: &common::TestEnv, h: &str, extra: &[&str], prompt: &str) -> (Value, Duration) {
    let mut args: Vec<&str> = vec!["run", "--json", "--timeout", "180"];
    args.extend(sel(h));
    args.extend(extra);
    args.push(prompt);
    let (out, d) = rhand(env, &args, 240);
    (json_of(&out, "run --json"), d)
}

struct LiveReport(Value);

impl LiveReport {
    fn exercised(&mut self) {
        self.0["exercised"] = json!(true);
    }
}

impl Drop for LiveReport {
    fn drop(&mut self) {
        common::live_report(self.0["test"].as_str().unwrap(), self.0.clone());
        eprintln!("LIVE-RESULT {}", self.0);
    }
}

fn report(case: &str, d: Duration, r: &Value) -> LiveReport {
    let test = std::thread::current()
        .name()
        .unwrap_or("unknown")
        .to_string();
    let line = json!({
        "test": test, "case": case, "secs": d.as_secs_f64(),
        "status": r["status"], "failure_class": r["failure"]["class"],
        "served": r["model"]["served"], "run_dir": r["run_dir"],
        "calls": if test.starts_with("paid_") && r["failure"]["class"] != "model_unavailable" { 1 } else { 0 },
        "exercised": false,
        "notes": "status is the observed result; test assertions determine pass/fail"
    });
    LiveReport(line)
}

/// Keep native streams and results after TempDir drops, including failed assertions.
fn live_env() -> common::TestEnv {
    let mut env = common::TestEnv::new();
    let captures = std::env::var_os("RHAND_LIVE_CAPTURE")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.tmp/live-captures/streams")
        });
    std::fs::create_dir_all(&captures).expect("create capture root");
    let root = tempfile::Builder::new()
        .prefix("live-")
        .tempdir_in(captures)
        .expect("live capture directory")
        .keep();
    env.home = root.join("home");
    std::fs::create_dir_all(&env.home).unwrap();
    // TestEnv owns cwd; the not-git row separately ensures no source-tree ancestry.
    // Only the run evidence needs to persist.
    env
}

fn run_dir(r: &Value) -> &Path {
    Path::new(r["run_dir"].as_str().expect("run_dir"))
}

fn spawned(r: &Value) -> bool {
    ["stdout.native", "stderr.log"]
        .iter()
        .any(|file| std::fs::metadata(run_dir(r).join(file)).is_ok_and(|m| m.len() > 0))
}

fn stored(r: &Value, file: &str) -> Value {
    serde_json::from_slice(&std::fs::read(run_dir(r).join(file)).expect("read stored JSON"))
        .expect("stored JSON")
}

fn terminal(r: &Value, n: usize) -> Value {
    serde_json::from_str(&common::native_line(run_dir(r), n)).expect("terminal native JSON")
}

fn assert_terminal(h: &str, v: &Value) {
    match h {
        "claude" => {
            assert_eq!(v["type"], "result", "{v}");
            assert_eq!(v["is_error"], false, "{v}");
        }
        "codex" => assert_eq!(v["type"], "turn.completed", "{v}"),
        "muse" => assert_eq!(v["payload_type"], "run.terminal.completed", "{v}"),
        _ => panic!("terminal type unspecified for {h}"),
    }
}

fn assert_succeeded(r: &Value, ctx: &str) {
    assert_eq!(r["status"], "succeeded", "{ctx}: {r}");
    assert!(r.get("failure").is_none(), "{r}");
    let n = r["evidence"]
        .as_str()
        .expect("success evidence")
        .strip_prefix("turn_completed@stdout.native:")
        .expect("native terminal pointer")
        .parse()
        .expect("one-based evidence line");
    assert_terminal(r["harness"]["id"].as_str().unwrap(), &terminal(r, n));
}

fn assert_failed(r: &Value, class: &str) {
    assert_eq!(r["status"], "failed", "{r}");
    assert_eq!(r["failure"]["class"], class, "{r}");
    assert!(
        r.get("evidence").is_none(),
        "failure must not carry success evidence: {r}"
    );
}

fn native_json(r: &Value) -> Vec<Value> {
    common::read_native(run_dir(r))
        .iter()
        .map(|l| serde_json::from_str(l).expect("native JSON"))
        .collect()
}

fn history(env: &common::TestEnv, h: &str, sid: &str) -> Value {
    let (out, d) = rhand(env, &["sessions", "show", sid, "-H", h, "--json"], 120);
    assert!(
        out.status.success(),
        "sessions show: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let t = json_of(&out, "history");
    eprintln!("sessions show {h}: {:.3}s", d.as_secs_f64());
    assert_eq!(t["stats"]["malformed"], 0, "{t}");
    let stats = &t["stats"];
    assert_eq!(
        stats["parsed"].as_u64().unwrap()
            + stats["unknown"].as_u64().unwrap()
            + stats["malformed"].as_u64().unwrap(),
        stats["lines"].as_u64().unwrap()
    );
    let count = std::fs::read_to_string(t["session"]["path"].as_str().expect("session path"))
        .expect("native session file")
        .lines()
        .count() as u64;
    for e in t["events"].as_array().unwrap() {
        if let Some(n) = e["src"].as_u64() {
            assert!((1..=count).contains(&n), "history src: {e}");
        }
    }
    t
}

fn content_events(events: &[Value]) -> Vec<Value> {
    events
        .iter()
        .filter(|e| matches!(e["type"].as_str(), Some("assistant_text" | "tool_call")))
        .map(|e| {
            let mut e = e.clone();
            for k in ["seq", "ts", "src"] {
                e.as_object_mut().unwrap().remove(k);
            }
            e
        })
        .collect()
}

const PROMPT: &str = "Reply with exactly: RHAND_OK";

fn cli_path(h: &str) -> PathBuf {
    let name = std::env::var(common::bin_env(h)).unwrap_or_else(|_| h.into());
    if Path::new(&name).is_absolute() {
        return PathBuf::from(name);
    }
    std::env::split_paths(&std::env::var_os("PATH").expect("PATH"))
        .map(|p| p.join(&name))
        .find(|p| p.is_file())
        .unwrap_or_else(|| panic!("install {h}"))
}

fn tapped_run(
    env: &common::TestEnv,
    h: &str,
    extra: &[&str],
    prompt: &str,
) -> (Value, Duration, Vec<String>) {
    let binary = if h == "codex" {
        common::codex_without_memories()
    } else {
        cli_path(h)
    };
    let (tap, log) = common::argv_tap(env, &binary);
    let mut cmd = env.rhand_live();
    if h == "codex" {
        cmd.env("RHAND_TEST_CODEX_BIN", cli_path(h));
    }
    let mut args = vec!["run", "--json", "--timeout", "180"];
    args.extend(sel(h));
    args.extend(extra);
    args.push(prompt);
    let start = Instant::now();
    let out = cmd
        .env(common::bin_env(h), tap)
        .env("RHAND_ARGV_TAP", &log)
        .args(args)
        .timeout(Duration::from_secs(240))
        .output()
        .expect("tapped rhand");
    std::fs::copy(&log, env.home.join("argv-tap.nul")).expect("preserve native argv evidence");
    let calls = common::read_argv_tap(&log);
    let argv = calls
        .into_iter()
        .find(|a| a.iter().any(|s| s == "--output-format" || s == "exec"))
        .expect("real harness invocation captured");
    (json_of(&out, "tapped run"), start.elapsed(), argv)
}

fn case_smoke(h: &str) {
    let env = env_for(h);
    let extra: &[&str] = if h == "claude" {
        &["--strict-model", "--require-billing", "subscription"]
    } else {
        &[]
    };
    let (r, d, argv) = tapped_run(&env, h, extra, PROMPT);
    let mut evidence = report(&format!("{h}/smoke"), d, &r);
    assert_succeeded(&r, "smoke");
    assert_eq!(text(&r), "RHAND_OK");
    assert_eq!(r["perms"], "native");
    let forbidden: &[&str] = if h == "claude" {
        &["--permission-mode", "--dangerously-skip-permissions"]
    } else {
        &[
            "--sandbox",
            "sandbox_mode=",
            "--dangerously-bypass-approvals-and-sandbox",
            "approval_policy",
        ]
    };
    for flag in forbidden {
        assert!(
            !argv.iter().any(|a| a.contains(flag)),
            "native permission flag {flag}: {argv:?}"
        );
    }
    assert_eq!(stored(&r, "result.json"), r);
    let request = stored(&r, "request.json");
    assert_eq!(r["model"]["requested"], request["model"]);
    let events = common::read_events(run_dir(&r));
    assert_eq!(events.last().unwrap()["type"], "run_finished");
    assert!(
        !events.iter().any(|e| e["type"] == "unknown"),
        "unknown native lines: {events:?}"
    );
    for e in &events {
        if let Some(n) = e["src"].as_u64() {
            let _: Value = serde_json::from_str(&common::native_line(run_dir(&r), n as usize))
                .expect("live src resolves to native JSON");
        }
    }
    assert_eq!(r["route"]["effective_billing"], "subscription");
    assert_eq!(r["route"]["billing_basis"], "evidence");
    let native = native_json(&r);
    if h == "claude" {
        assert_eq!(r["model"]["requested"], "haiku");
        assert!(r["model"]["served"]
            .as_str()
            .unwrap()
            .starts_with("claude-haiku-"));
        let init = native
            .iter()
            .find(|n| n["type"] == "system" && n["subtype"] == "init")
            .expect("native init");
        assert_eq!(r["model"]["served"], init["model"]);
        assert!(r["route"]["evidence"]
            .as_str()
            .unwrap()
            .contains("apiKeySource"));
        assert_eq!(r["usage"]["cost_source"], "native_estimate_not_billed");
    } else {
        let rollout = std::fs::read_to_string(
            r["native_session_path"]
                .as_str()
                .expect("Codex rollout path"),
        )
        .unwrap();
        let meta: Value = serde_json::from_str(rollout.lines().next().expect("session metadata"))
            .expect("Codex rollout JSON");
        assert_eq!(meta["type"], "session_meta");
        assert_eq!(meta["payload"]["memory_mode"], "disabled");
        evidence.0["memory_mode"] = json!("disabled");
        assert!(r["model"]["served"].is_null());
        assert!(r["route"]["evidence"]
            .as_str()
            .unwrap()
            .contains("auth_mode"));
        let usage = &r["usage"];
        assert!(usage["input_tokens"].as_u64().unwrap() > 0);
        assert!(usage["output_tokens"].as_u64().unwrap() > 0);
        let total = native
            .iter()
            .find(|n| n["type"] == "turn.completed")
            .expect("turn completed")["usage"]["input_tokens"]
            .as_u64()
            .unwrap();
        assert!(
            usage["input_tokens"].as_u64().unwrap()
                + usage["cache_read_tokens"].as_u64().unwrap_or(0)
                <= total
        );
    }
    assert!(Path::new(
        r["native_session_path"]
            .as_str()
            .expect("native session path")
    )
    .is_file());
    let sid = r["native_session_id"].as_str().unwrap();
    let t = history(&env, h, sid);
    let he = t["events"].as_array().unwrap();
    assert!(he
        .iter()
        .any(|e| e["type"] == "user_message" && e["text"] == PROMPT));
    assert_eq!(
        content_events(he),
        content_events(&events),
        "history/live content parity"
    );
    let (out, _) = rhand(&env, &["sessions", "list", "-H", h, "--cwd", "."], 120);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // sessions list emits one JSON object per line, even when there is only one match.
    let list: Vec<Value> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|line| serde_json::from_str(line).expect("session list JSONL"))
        .collect();
    let entry = list
        .iter()
        .find(|s| s["native_session_id"] == sid)
        .expect("native id in relative-cwd list");
    assert_eq!(entry["run_id"], r["run_id"]);
    let (out, _) = rhand(
        &env,
        &["sessions", "show", sid, "-H", h, "--format", "md"],
        120,
    );
    assert!(out.status.success());
    let md = String::from_utf8_lossy(&out.stdout);
    assert!(
        md.find(PROMPT).expect("markdown prompt") < md.rfind("RHAND_OK").expect("markdown reply")
    );
    let (out, _) = rhand(
        &env,
        &["sessions", "show", sid, "-H", h, "--format", "uas"],
        120,
    );
    assert!(out.status.success());
    let uas: Vec<Value> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| serde_json::from_str(l).expect("UAS JSONL"))
        .collect();
    assert!(!uas.is_empty());
    for e in &uas {
        assert!(
            e["type"].is_string() && e["data"].is_object(),
            "UAS envelope: {e}"
        );
    }
    assert_eq!(
        out.stdout.last(),
        Some(&b'\n'),
        "UAS JSONL trailing newline"
    );
    assert!(uas.iter().any(|e| e["type"] == "session.init"
        && e["data"]["sourceEngine"] == h
        && e["data"]["sessionId"] == sid));
    assert!(uas
        .iter()
        .any(|e| e["type"] == "user.message" && e["data"]["content"] == PROMPT));
    assert!(uas
        .iter()
        .any(|e| e["type"] == "assistant.message" && e["data"]["content"] == "RHAND_OK"));
    assert!(
        uas.iter().any(|e| e["type"] == "assistant.message"),
        "UAS assistant event: {uas:?}"
    );
    evidence.exercised();
}

fn text(r: &Value) -> String {
    r["final_text"].as_str().unwrap_or_default().to_string()
}

// ---------------------------------------------------------------- shared case bodies

/// `--resume` of a well-formed id that names no session: typed failure, never a fresh
/// session that succeeds (VISION promise 1, G12). No model call happens on either harness.
fn case_resume_missing(h: &str) {
    let env = env_for(h);
    let mut args: Vec<&str> = vec!["run", "--json", "--timeout", "60"];
    args.extend(sel(h));
    args.extend([
        "--resume",
        "00000000-0000-4000-8000-000000000000",
        "Say hi.",
    ]);
    let (out, d) = rhand(&env, &args, 90);
    let r = json_of(&out, "resume-missing run");
    let mut evidence = report(&format!("{h}/resume-missing"), d, &r);
    assert_failed(&r, "invalid_request");
    assert!(
        r.get("native_session_id").is_none(),
        "missing native id must be dropped: {r}"
    );
    assert_eq!(r["failure"]["native_code"], "session_not_found", "{r}");
    evidence.exercised();
}

/// codex outside a git repo: the native refusal surfaces typed, with the opt-in hint.
fn case_codex_not_git_repo() {
    require_cli("codex");
    let mut env = live_env();
    // TMPDIR can be inside the source checkout; this row needs genuinely non-Git ancestry.
    let nonrepo = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    env.work = nonrepo.path().to_path_buf();
    let git = std::process::Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(&env.work)
        .output()
        .expect("verify non-repository cwd");
    assert!(
        !git.status.success(),
        "not-git row inherited a repository: {}",
        String::from_utf8_lossy(&git.stdout)
    );
    let mut args: Vec<&str> = vec!["run", "--json", "--timeout", "60"];
    args.extend(sel("codex"));
    args.push("Say hi.");
    let (out, d) = rhand(&env, &args, 90);
    let r = json_of(&out, "codex not-git run");
    let mut evidence = report("codex/not-git-repo", d, &r);
    assert_failed(&r, "invalid_request");
    assert!(
        r["failure"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("--skip-git-repo-check"),
        "{r}"
    );
    evidence.exercised();
}

/// run --json success + resume continuity + historical round trips (4 rhand calls, 2 harness calls).
fn case_resume_and_history(h: &str) {
    let mut env = env_for(h);
    let model = if h == "claude" { "haiku" } else { "gpt-6-luna" };
    let native_args = if h == "codex" {
        "extra_args=['-c','model_context_window=320000','-c','model_auto_compact_token_limit=300000']\n"
    } else {
        "extra_args=['--max-turns','2']\n"
    };
    env.with_config(&format!("[presets.r04]\nharness='{h}'\nmodel='{model}'\neffort='low'\nperms='workspace-write'\ntimeout_secs=0\n{native_args}"));
    let word = format!("ZEBRA-{}", nonce());
    let p1 = format!("Remember this code word: {word}. Reply with exactly: STORED {word}");
    let (first, d1) = rhand(&env, &["run", "-c", "r04", "--json", &p1], 240);
    let r1 = json_of(&first, "R04 initial policy");
    let mut first_evidence = report(&format!("{h}/run-json-success"), d1, &r1);
    assert_succeeded(&r1, "first call");
    assert!(text(&r1).contains(&word), "final_text lacks {word}: {r1}");
    let sid = r1["native_session_id"]
        .as_str()
        .unwrap_or_else(|| panic!("native_session_id missing: {r1}"))
        .to_string();
    let u = &r1["usage"];
    assert!(
        u.is_object()
            && u.as_object()
                .unwrap()
                .values()
                .any(|v| v.as_u64().unwrap_or(0) > 0),
        "usage missing/zero: {u}"
    );
    if h == "claude" {
        assert!(
            r1["model"]["served"].is_string(),
            "claude model.served missing: {r1}"
        );
        let ev = r1["route"]["evidence"].as_str().unwrap_or_default();
        assert!(
            ev.contains("apiKeySource"),
            "claude route.evidence must mention apiKeySource: {ev:?}"
        );
    }

    let t = history(&env, h, &sid);
    assert!(
        serde_json::to_string(&t["events"]).unwrap().contains(&word),
        "transcript lacks {word}"
    );

    first_evidence.exercised();

    // Ported s14 A3: resolve the native identity by prior run, with R04 policy continuity.
    env.with_config(&format!("[presets.r04]\nharness='{h}'\nmodel='{model}'\neffort='high'\nperms='yolo'\ntimeout_secs=1\n"));
    let prior_id = r1["run_id"].as_str().unwrap();
    let preview = env
        .rhand_live()
        .args(["describe", "--resume-run", prior_id, "continue"])
        .output()
        .unwrap();
    assert!(preview.status.success(), "{preview:?}");
    let plan = json_of(&preview, "resume-run preview");
    let original = stored(&r1, "request.json");
    for field in [
        "model",
        "effort",
        "perms",
        "timeout_secs",
        "extra_args",
        "mailbox",
    ] {
        assert_eq!(plan["request"][field], original[field], "R04 {h} {field}");
    }
    assert_eq!(
        plan["request"]["cwd"],
        stored(&r1, "state.json")["cwd"],
        "resolved cwd is retained when the original request omitted it"
    );
    let (out, d2) = rhand(
        &env,
        &[
            "run",
            "--json",
            "--resume-run",
            prior_id,
            "What was the code word I asked you to remember? Reply with only the code word.",
        ],
        240,
    );
    let r2 = json_of(&out, "resume-run");
    let resumed = stored(&r2, "request.json");
    assert_eq!(
        resumed["timeout_secs"],
        Value::Null,
        "no-timeout must survive resume"
    );
    assert_eq!(resumed["extra_args"], original["extra_args"]);
    assert_eq!(resumed["perms"], original["perms"]);
    assert_eq!(resumed["effort"], original["effort"]);
    assert_eq!(r2["resume_policy"]["source_run_id"], prior_id);
    let mut resume_evidence = report(&format!("{h}/resume"), d2, &r2);
    assert_succeeded(&r2, "resume call");
    assert!(
        text(&r2).contains(&word),
        "resumed run forgot {word}: {}",
        text(&r2)
    );
    assert_eq!(
        r2["native_session_id"].as_str(),
        Some(sid.as_str()),
        "resume should keep the native session id"
    );
    if h == "claude" {
        for run in [&r1, &r2] {
            let init = native_json(run)
                .into_iter()
                .find(|v| v["subtype"] == "init")
                .expect("Claude init");
            assert_eq!(
                init["permissionMode"], "acceptEdits",
                "native resume sandbox posture: {init}"
            );
        }
    } else {
        let path = r2["native_session_path"]
            .as_str()
            .expect("native Codex rollout path");
        let events: Vec<Value> = std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let windows: Vec<_> = events
            .iter()
            .filter(|v| v["payload"]["type"] == "task_started")
            .filter_map(|v| v["payload"]["model_context_window"].as_u64())
            .collect();
        assert_eq!(
            windows.len(),
            2,
            "native context window evidence: {windows:?}"
        );
        assert!(windows[0] > 0);
        assert_eq!(windows[0], windows[1], "native context changed on resume");
        for context in events.iter().filter(|v| v["type"] == "turn_context") {
            assert_eq!(
                context["payload"]["sandbox_policy"]["type"], "workspace-write",
                "{context}"
            );
        }
        resume_evidence.0["requested_native_context"] = json!(320000);
        resume_evidence.0["observed_native_context_windows"] = json!(windows);
    }
    let t = history(&env, h, &sid);
    let turns: Vec<_> = t["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| matches!(e["type"].as_str(), Some("user_message" | "assistant_text")))
        .collect();
    let p2 = "What was the code word I asked you to remember? Reply with only the code word.";
    let reply1 = text(&r1);
    let reply2 = text(&r2);
    let wanted = [
        ("user_message", p1.as_str()),
        ("assistant_text", reply1.as_str()),
        ("user_message", p2),
        ("assistant_text", reply2.as_str()),
    ];
    let mut cursor = 0;
    for (kind, value) in wanted {
        let offset = turns[cursor..]
            .iter()
            .position(|e| e["type"] == kind && e["text"] == value)
            .unwrap_or_else(|| panic!("post-resume history missing ordered {kind}: {value:?}"));
        cursor += offset + 1;
    }
    resume_evidence.exercised();
}

fn case_schema(h: &str) {
    let env = env_for(h);
    let schema = env.write(
        "schema.json",
        r#"{"type":"object","properties":{"answer":{"type":"integer"}},"required":["answer"],"additionalProperties":false}"#,
    );
    let (r, d) = run(
        &env,
        h,
        &["--schema", schema.to_str().unwrap()],
        "What is 2+3? Put the number in `answer`.",
    );
    let mut evidence = report(&format!("{h}/schema"), d, &r);
    assert_succeeded(&r, "schema run");
    assert_eq!(
        r["structured_output"]["answer"], 5,
        "structured_output: {}",
        r["structured_output"]
    );
    evidence.exercised();
}

fn codex_developer_texts(records: &[Value]) -> Vec<&str> {
    records
        .iter()
        .filter(|e| {
            e["type"] == "response_item"
                && e["payload"]["type"] == "message"
                && e["payload"]["role"] == "developer"
        })
        .flat_map(|e| {
            e["payload"]["content"]
                .as_array()
                .expect("developer content")
        })
        .filter_map(|c| c["text"].as_str())
        .collect()
}

#[test]
fn codex_persona_rollout_accepts_developer_tool_definitions() {
    // Reduced from a real 0.165.0 rollout: tools have a developer role but no content.
    let records = [
        json!({"type":"response_item","payload":{
            "type":"additional_tools","role":"developer","tools":[]
        }}),
        json!({"type":"response_item","payload":{
            "type":"message","role":"developer","content":[
                {"type":"input_text","text":"Base developer instructions."}
            ]
        }}),
        json!({"type":"response_item","payload":{
            "type":"message","role":"developer","content":[
                {"type":"input_text","text":"End every reply with the token PERSONA_OK."}
            ]
        }}),
        json!({"type":"response_item","payload":{
            "type":"message","role":"assistant","content":[
                {"type":"output_text","text":"RHAND_OK PERSONA_OK"}
            ]
        }}),
    ];
    assert_eq!(
        codex_developer_texts(&records),
        [
            "Base developer instructions.",
            "End every reply with the token PERSONA_OK."
        ]
    );
}

fn case_persona(h: &str) {
    let mut env = env_for(h);
    let pdir = env.path("personas");
    env.write(
        "personas/shouter.md",
        "End every reply with the token PERSONA_OK.\n",
    );
    env.with_config(&format!(
        "persona_dirs = [{:?}]\n",
        pdir.display().to_string()
    ));
    let (r, d, argv) = tapped_run(&env, h, &["-a", "shouter"], PROMPT);
    let mut evidence = report(&format!("{h}/persona"), d, &r);
    assert_succeeded(&r, "persona run");
    let t = text(&r);
    assert!(
        t.trim().ends_with("PERSONA_OK"),
        "persona suffix missing: {t:?}"
    );
    let request = stored(&r, "request.json");
    let persona = request["persona"]["system_prompt"]
        .as_str()
        .expect("resolved persona");
    assert_eq!(persona, "End every reply with the token PERSONA_OK.");
    if h == "claude" {
        assert!(!argv.iter().any(|a| a == "--system-prompt"));
        let path =
            common::arg_after(&argv, "--append-system-prompt-file").expect("additive persona flag");
        assert_eq!(
            std::fs::read_to_string(path).expect("persona prompt file"),
            persona
        );
    } else {
        let rollout =
            std::fs::read_to_string(r["native_session_path"].as_str().expect("rollout")).unwrap();
        let records: Vec<Value> = rollout
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        // Codex places the persona in its own content block alongside injected context.
        let developers = codex_developer_texts(&records);
        assert_eq!(
            developers.iter().filter(|s| **s == persona).count(),
            1,
            "exact persona block missing from developer message"
        );
        assert!(
            developers.iter().any(|s| *s != persona),
            "base developer instructions missing"
        );
        assert!(
            records.iter().any(|e| e["type"] == "session_meta"
                && e["payload"]["base_instructions"]["text"]
                    .as_str()
                    .is_some_and(|s| s.starts_with("You are Codex") && s != persona)),
            "base instructions missing from rollout metadata"
        );
    }
    evidence.exercised();
}

fn case_tool_yolo(h: &str) {
    let env = env_for(h);
    let (r, d) = run(
        &env,
        h,
        &["--perms", "yolo"],
        "Create a file named rhand_live.txt in the current directory containing the text OK. Then reply DONE.",
    );
    let mut evidence = report(&format!("{h}/tool-yolo"), d, &r);
    assert_succeeded(&r, "tool run");
    let f = env.work.join("rhand_live.txt");
    assert!(f.is_file(), "file was not created at {}", f.display());
    assert!(std::fs::read_to_string(&f).unwrap().contains("OK"));
    evidence.exercised();
}

fn case_bogus_model(h: &str) {
    let env = env_for(h);
    let mut args: Vec<&str> = vec![
        "run",
        "--json",
        "--timeout",
        "120",
        "-H",
        h,
        "-m",
        "agx-no-such-model-xyz",
        "Say hi.",
    ];
    if h == "codex" {
        args.extend(["-e", "low"]);
    }
    let (out, d) = rhand(&env, &args, 180);
    let r = json_of(&out, "bogus model run");
    let mut evidence = report(&format!("{h}/bogus-model"), d, &r);
    assert_eq!(r["status"], "failed", "bogus model must fail: {r}");
    assert_failed(&r, "model_unavailable");
    args.retain(|a| *a != "--json");
    let (out, _) = rhand(&env, &args, 180);
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("rhand list models"),
        "text hint: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.code(), Some(1));
    evidence.exercised();
}

// ---------------------------------------------------------------- claude

#[test]
#[ignore = "live: RHAND_LIVE=1 + real CLIs; see crates/rhand-cli/tests/e2e_live.rs header"]
fn paid_claude_resume_and_history() {
    common::require_live("paid_claude_resume_and_history");
    case_resume_and_history("claude");
}
#[test]
#[ignore = "live: RHAND_LIVE=1 + real CLIs; see crates/rhand-cli/tests/e2e_live.rs header"]
fn paid_claude_schema() {
    common::require_live("paid_claude_schema");
    case_schema("claude");
}
#[test]
#[ignore = "live: RHAND_LIVE=1 + real CLIs; see crates/rhand-cli/tests/e2e_live.rs header"]
fn paid_claude_persona() {
    common::require_live("paid_claude_persona");
    case_persona("claude");
}
#[test]
#[ignore = "live: RHAND_LIVE=1 + real CLIs; see crates/rhand-cli/tests/e2e_live.rs header"]
fn paid_claude_tool_yolo() {
    common::require_live("paid_claude_tool_yolo");
    case_tool_yolo("claude");
}
#[test]
#[ignore = "live: RHAND_LIVE=1 + real CLIs; see crates/rhand-cli/tests/e2e_live.rs header"]
fn free_claude_bogus_model() {
    common::require_live("free_claude_bogus_model");
    case_bogus_model("claude");
}

#[test]
#[ignore = "live: RHAND_LIVE=1 + real CLIs; see crates/rhand-cli/tests/e2e_live.rs header"]
fn free_claude_resume_missing() {
    common::require_live("free_claude_resume_missing");
    case_resume_missing("claude");
}

/// Provenance stamp (s12): a fresh run and its resume each leave a `stop_hook_summary` in the
/// REAL transcript whose command is the rhand stamp naming that file's own session id, and the
/// stamped id equals rhand's `native_session_id`. Two haiku calls.
#[test]
#[ignore = "live: RHAND_LIVE=1 + real CLIs; see crates/rhand-cli/tests/e2e_live.rs header"]
fn paid_claude_provenance_stamp() {
    common::require_live("paid_claude_provenance_stamp");
    let env = env_for("claude");

    // Lines of the transcript at `path` that carry the stamp for `sid`, checked field by field.
    let stamped = |r: &Value, sid: &str| -> usize {
        let path = PathBuf::from(
            r["native_session_path"]
                .as_str()
                .unwrap_or_else(|| panic!("native_session_path missing: {r}")),
        );
        assert_eq!(
            path.file_stem().and_then(|s| s.to_str()),
            Some(sid),
            "transcript file is not named by its own session id: {path:?}"
        );
        let want = format!("true # rhand-provenance v1 origin=rhand session={sid}");
        let body = std::fs::read_to_string(&path).unwrap();
        let mut n = 0;
        for line in body.lines() {
            let Ok(v) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            if v["type"] != "system" || v["subtype"] != "stop_hook_summary" {
                continue;
            }
            assert_eq!(v["sessionId"], sid, "summary from another session: {line}");
            let cmds: Vec<&str> = v["hookInfos"]
                .as_array()
                .map(|a| a.iter().filter_map(|h| h["command"].as_str()).collect())
                .unwrap_or_default();
            let ours = cmds
                .iter()
                .filter(|c| c.contains("rhand-provenance"))
                .count();
            assert_eq!(ours, 1, "exactly one rhand stamp per summary: {cmds:?}");
            assert!(cmds.contains(&want.as_str()), "{cmds:?} lacks {want:?}");
            eprintln!("STAMP {sid}: {want}");
            n += 1;
        }
        n
    };

    let (r1, d1) = run(&env, "claude", &[], "Reply with exactly: OK");
    let mut e1 = report("claude/provenance-fresh", d1, &r1);
    assert_succeeded(&r1, "fresh");
    let sid = r1["native_session_id"]
        .as_str()
        .expect("native_session_id")
        .to_string();
    let fresh = stamped(&r1, &sid);
    assert!(
        fresh >= 1,
        "no stamped stop_hook_summary after the fresh run"
    );
    e1.exercised();

    let (r2, d2) = run(
        &env,
        "claude",
        &["--resume", &sid],
        "Reply with exactly: OK2",
    );
    let mut e2 = report("claude/provenance-resume", d2, &r2);
    assert_succeeded(&r2, "resume");
    assert_eq!(r2["native_session_id"].as_str(), Some(sid.as_str()));
    let total = stamped(&r2, &sid);
    assert!(
        total > fresh,
        "the resumed turn added no stamp ({fresh} -> {total})"
    );
    e2.exercised();
}

// ---------------------------------------------------------------- codex

#[test]
#[ignore = "live: RHAND_LIVE=1 + real CLIs; see crates/rhand-cli/tests/e2e_live.rs header"]
fn free_codex_resume_missing() {
    common::require_live("free_codex_resume_missing");
    case_resume_missing("codex");
}
#[test]
#[ignore = "live: RHAND_LIVE=1 + real CLIs; see crates/rhand-cli/tests/e2e_live.rs header"]
fn free_codex_not_git_repo() {
    common::require_live("free_codex_not_git_repo");
    case_codex_not_git_repo();
}

#[test]
#[ignore = "live: RHAND_LIVE=1 + real CLIs; see crates/rhand-cli/tests/e2e_live.rs header"]
fn paid_codex_resume_and_history() {
    common::require_live("paid_codex_resume_and_history");
    case_resume_and_history("codex");
}
#[test]
#[ignore = "live: RHAND_LIVE=1 + real CLIs; see crates/rhand-cli/tests/e2e_live.rs header"]
fn paid_codex_schema() {
    common::require_live("paid_codex_schema");
    case_schema("codex");
}
#[test]
#[ignore = "live: RHAND_LIVE=1 + real CLIs; see crates/rhand-cli/tests/e2e_live.rs header"]
fn paid_codex_persona() {
    common::require_live("paid_codex_persona");
    case_persona("codex");
}
#[test]
#[ignore = "live: RHAND_LIVE=1 + real CLIs; see crates/rhand-cli/tests/e2e_live.rs header"]
fn paid_codex_tool_yolo() {
    common::require_live("paid_codex_tool_yolo");
    case_tool_yolo("codex");
}
#[test]
#[ignore = "live: RHAND_LIVE=1 + real CLIs; see crates/rhand-cli/tests/e2e_live.rs header"]
fn free_codex_bogus_model() {
    common::require_live("free_codex_bogus_model");
    case_bogus_model("codex");
}

// ---------------------------------------------------------------- muse

/// Muse end to end through the real rhand binary on muse's OFFLINE echo provider: no account,
/// no model call, no tokens. Extra args after `--` reach `muse exec`.
/// Proves the whole path (spawn, prompt file, envelope parse, evidence, session id).
#[test]
#[ignore = "live: RHAND_LIVE=1 + real CLIs; see crates/rhand-cli/tests/e2e_live.rs header"]
fn free_muse_echo() {
    common::require_live("free_muse_echo");
    require_cli("muse");
    let env = live_env();
    let (out, d) = rhand(
        &env,
        &[
            "run",
            "--json",
            "--timeout",
            "60",
            "-H",
            "muse",
            // This row proves echo/normalization; sandbox admission is tested separately.
            "--disable-sandbox",
            "say hi",
            "--",
            "--provider",
            "echo",
        ],
        90,
    );
    let r = json_of(&out, "muse echo run");
    let mut evidence = report("muse/echo", d, &r);
    assert_succeeded(&r, "muse echo run");
    assert_eq!(r["final_text"], "echo: say hi", "{r}");
    assert_eq!(r["harness"]["id"], "muse", "{r}");
    assert!(
        r["model"]["served"].is_null(),
        "echo must not manufacture a served model: {r}"
    );
    let ev = r["evidence"].as_str().unwrap_or_default();
    assert!(ev.starts_with("turn_completed@"), "evidence: {r}");
    // Muse reports its session as the `stream.id` of the session stream.
    let sid = r["native_session_id"].as_str().unwrap_or_default();
    assert_eq!(sid.len(), 36, "native_session_id not a UUID: {r}");
    assert_eq!(r["exit"]["code"], 0, "{r}");
    evidence.exercised();
}

// ---------------------------------------------------------------- gemini

/// Legacy Gemini CLI execution is policy-refused without invoking its binary.
#[test]
#[ignore = "live gate: local policy check, no model call"]
fn free_gemini_legacy_is_policy_refused() {
    common::require_live("free_gemini_legacy_is_policy_refused");
    let env = live_env();
    let (out, _) = rhand(&env, &["run", "--json", "-H", "gemini", "Say hi."], 120);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("agy ACP"));
}

/// Real OS positive/negative controls; no native CLI or provider needed.
#[test]
fn helper_scanner_matches_exact_run_id() {
    let id = format!("rhand-scanner-{}-{}", std::process::id(), nonce());
    let mut reaper = common::Reaper::new(&id);
    let mut matching = std::process::Command::new("sh")
        .args(["-c", "exec tail -f /dev/null"])
        .env("RHAND_RUN_ID", &id)
        .spawn()
        .expect("spawn positive control");
    reaper.register_pid(matching.id());
    let mut parent_only = std::process::Command::new("sh")
        .args(["-c", "exec tail -f /dev/null"])
        .env_remove("RHAND_RUN_ID")
        .env("RHAND_PARENT_RUN_ID", &id)
        .spawn()
        .expect("spawn negative control");
    reaper.register_pid(parent_only.id());
    let found = common::procs_with_run_id(&id);
    assert_eq!(
        found.iter().map(|p| p.pid).collect::<Vec<_>>(),
        vec![matching.id()]
    );
    let positive = found[0];
    assert!(positive.alive());
    drop(reaper);
    matching.wait().expect("reap positive control");
    parent_only.wait().expect("reap negative control");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !common::procs_with_run_id(&id).is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!positive.alive());
    assert!(common::procs_with_run_id(&id).is_empty());
}

/// Real detached, unreadable descendant: it must be rejected through its readable run ancestor.
#[test]
fn helper_scanner_rejects_unreadable_detached_descendant() {
    let env = common::TestEnv::new();
    let id = format!("rhand-unreadable-{}-{}", std::process::id(), nonce());
    let mut reaper = common::Reaper::new(&id);
    let status = std::process::Command::new("python3")
        .args([
            "-c",
            r#"
import ctypes, os, pathlib, time
if os.fork():
    os._exit(0)
os.setsid()
pathlib.Path('ancestor.pid').write_text(str(os.getpid()))
if os.fork() == 0:
    assert ctypes.CDLL(None).prctl(4, 0, 0, 0, 0) == 0
    pathlib.Path('unreadable.pid').write_text(str(os.getpid()))
time.sleep(30)
"#,
        ])
        .current_dir(&env.work)
        .env("RHAND_RUN_ID", &id)
        .status()
        .expect("spawn detached scanner control");
    assert!(status.success());
    let ancestor = common::Marker::wait(&env.work, "ancestor.pid", Duration::from_secs(5));
    reaper.register(ancestor.process);
    let unreadable = common::Marker::wait(&env.work, "unreadable.pid", Duration::from_secs(5));
    reaper.register(unreadable.process);
    let mut parent = ancestor.process.pid;
    while parent > 1 {
        let stat = std::fs::read_to_string(format!("/proc/{parent}/stat")).unwrap();
        parent = stat
            .rsplit_once(')')
            .unwrap()
            .1
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        assert_ne!(
            parent,
            std::process::id(),
            "control must be outside the test's ancestry"
        );
    }
    let error = std::fs::read(format!("/proc/{}/environ", unreadable.process.pid))
        .expect_err("control environ must be unreadable");
    assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
    let panic = std::panic::catch_unwind(|| common::procs_with_run_id(&id))
        .expect_err("scanner accepted an unreadable detached run descendant");
    let message = panic
        .downcast_ref::<String>()
        .expect("scanner panic message");
    assert!(
        message.contains("cannot trust run-id scan")
            && message.contains(&format!("/proc/{}", unreadable.process.pid)),
        "{message}"
    );
}

/// Both native transports receive the memory control without changing their arguments.
#[test]
fn helper_codex_memory_control_preserves_native_arguments() {
    let env = common::TestEnv::new();
    let (tap, log) = common::argv_tap(&env, Path::new("/bin/true"));
    let cases = [
        vec!["exec", "--json", "space here", "", "a'quote", "line\nbreak"],
        vec!["app-server", "--listen", "stdio://"],
        vec!["exec", "resume", "thread-id", "next prompt"],
    ];
    for args in &cases {
        assert!(std::process::Command::new(common::codex_without_memories())
            .env("RHAND_TEST_CODEX_BIN", &tap)
            .env("RHAND_ARGV_TAP", &log)
            .args(args)
            .status()
            .unwrap()
            .success());
    }
    let expected: Vec<Vec<&str>> = cases
        .into_iter()
        .map(|args| {
            let mut expected = vec!["-c", "memories.generate_memories=false"];
            expected.extend(args);
            expected
        })
        .collect();
    assert_eq!(common::read_argv_tap(&log), expected);
}

/// Exercise the shared marker, native-line and argv helpers against real files/processes.
#[test]
fn helper_marker_and_argv_tap() {
    let env = common::TestEnv::new();
    let id = format!("rhand-marker-{}-{}", std::process::id(), nonce());
    let mut reaper = common::Reaper::new(&id);
    let mut child = std::process::Command::new("sh")
        .args(["-c", common::MARKER_CMD])
        .current_dir(&env.work)
        .env("RHAND_RUN_ID", &id)
        .spawn()
        .expect("spawn marker");
    reaper.register_pid(child.id());
    let marker = common::Marker::wait(&env.work, "rhand-marker.pid", Duration::from_secs(5));
    reaper.register(marker.process);
    assert!(marker.alive());
    // A mismatched starttime is dead even when the PID still exists.
    assert!(!common::ProcId {
        pid: marker.process.pid,
        starttime: marker.process.starttime + 1
    }
    .alive());
    drop(reaper);
    child.wait().expect("reap marker parent");
    let deadline = Instant::now() + Duration::from_secs(5);
    while marker.alive() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!marker.alive());
    let (tap, log) = common::argv_tap(&env, std::path::Path::new("/bin/true"));
    for args in [
        vec!["", "space here", "line\nbreak", "a'quote", "back\\slash"],
        vec![],
    ] {
        assert!(std::process::Command::new(&tap)
            .env("RHAND_ARGV_TAP", &log)
            .args(args)
            .status()
            .unwrap()
            .success());
    }
    assert_eq!(
        common::read_argv_tap(&log),
        vec![
            vec!["", "space here", "line\nbreak", "a'quote", "back\\slash"],
            vec![]
        ]
    );
    env.write(
        "native/stdout.native",
        "{\"type\":\"first\"}\n{\"type\":\"last\"}\n",
    );
    assert_eq!(
        common::native_line(&env.path("native"), 2),
        r#"{"type":"last"}"#
    );
}

#[test]
#[ignore = "live: RHAND_LIVE=1; spends one haiku call"]
fn paid_claude_smoke() {
    common::require_live("paid_claude_smoke");
    case_smoke("claude");
}

#[test]
#[ignore = "live: RHAND_LIVE=1; spends one Haiku run"]
fn paid_claude_r53_git_prompt_environment() {
    common::require_live("paid_claude_r53_git_prompt_environment");
    let env = env_for("claude");
    std::fs::write(
        env.work.join("git-env-probe.sh"),
        r#"printf '%s/%s/%s\n' "${SSH_ASKPASS-unset}" "${GIT_ASKPASS-unset}" "${GIT_TERMINAL_PROMPT-unset}" > git-env.receipt"#,
    )
    .unwrap();
    let start = Instant::now();
    let output = env
        .rhand_live()
        .env("SSH_ASKPASS", "/nonexistent/r53-askpass")
        .env("GIT_ASKPASS", "/nonexistent/r53-askpass")
        .env("GIT_TERMINAL_PROMPT", "1")
        .args([
            "run",
            "--json",
            "--timeout",
            "90",
            "--perms",
            "yolo",
            "--require-billing",
            "subscription",
        ])
        .args(sel("claude"))
        .arg("Run `sh git-env-probe.sh` once, then reply OK.")
        .timeout(Duration::from_secs(120))
        .output()
        .unwrap();
    let result = json_of(&output, "Claude Git environment");
    let mut evidence = report("claude/git-prompt-environment", start.elapsed(), &result);
    assert_succeeded(&result, "Claude Git environment run");
    assert_eq!(
        std::fs::read_to_string(env.work.join("git-env.receipt")).unwrap(),
        "unset/unset/0\n"
    );
    evidence.exercised();
}

#[test]
#[ignore = "live: RHAND_LIVE=1; spends one codex-mini call"]
fn paid_codex_smoke() {
    common::require_live("paid_codex_smoke");
    case_smoke("codex");
}

fn codex_web_search(flags: &[&str], expected: Option<bool>) {
    let env = env_for("codex");
    let mut args = vec![
        "run",
        "--json",
        "--timeout",
        "180",
        "-H",
        "codex",
        "-m",
        "luna",
        "-e",
        "low",
        "--perms",
        "workspace-write",
        "--route",
        "codex-chatgpt",
        "--require-billing",
        "subscription",
    ];
    args.extend_from_slice(flags);
    args.push("Use web search to find the title of the current front page headline at https://example.com and reply with only that title. If you cannot search the web, reply exactly NO_WEB.");
    let (out, duration) = rhand(&env, &args, 240);
    let result = json_of(&out, "Codex web search run");
    let mut record = report(
        flags.first().copied().unwrap_or("default"),
        duration,
        &result,
    );
    assert_succeeded(&result, "Codex web search run");
    let run_id = result["run_id"].as_str().expect("run id");
    let (out, _) = rhand(&env, &["status", run_id], 10);
    assert!(out.status.success(), "{out:?}");
    let status = json_of(&out, "status");
    let web = &status["invocation"]["allow_web"];
    assert_eq!(web["value"], json!(expected), "{web}");
    let (source, evidence) = if expected.is_some() {
        ("request", "requested")
    } else {
        ("harness_default", "unknown")
    };
    assert_eq!(web["source"], source, "{web}");
    assert_eq!(web["evidence"], evidence, "{web}");
    let stdout = std::fs::read_to_string(run_dir(&result).join("stdout.native")).unwrap();
    let searched = stdout.lines().any(|line| {
        let event: Value = serde_json::from_str(line).expect("native Codex JSONL");
        event["item"]["type"] == "web_search"
    });
    assert_eq!(
        searched,
        expected != Some(false),
        "native stream for {run_id}"
    );
    record.exercised();
}

#[test]
#[ignore = "live: RHAND_LIVE=1; spends one luna call"]
fn paid_codex_web_search_default() {
    common::require_live("paid_codex_web_search_default");
    codex_web_search(&[], None);
}

#[test]
#[ignore = "live: RHAND_LIVE=1; spends one luna call"]
fn paid_codex_web_search_enabled() {
    common::require_live("paid_codex_web_search_enabled");
    codex_web_search(&["--allow-web"], Some(true));
}

#[test]
#[ignore = "live: RHAND_LIVE=1; spends one luna call"]
fn paid_codex_web_search_disabled() {
    common::require_live("paid_codex_web_search_disabled");
    codex_web_search(&["--no-allow-web"], Some(false));
}

#[test]
#[ignore = "live: RHAND_LIVE=1; two gpt-mini calls; measures native personal config entry counts only"]
fn paid_codex_live_cwd_trust_is_bounded() {
    common::require_live("paid_codex_live_cwd_trust_is_bounded");
    let config = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join(".codex/config.toml");
    let count = || {
        let text = std::fs::read_to_string(&config).expect("read operator Codex config");
        text.lines()
            .filter(|line| line.trim_start().starts_with("[projects."))
            .count()
    };
    let mut counts = vec![count()];
    for _ in 0..2 {
        let env = env_for("codex");
        let start = Instant::now();
        let out = env
            .rhand_live()
            .env("CODEX_HOME", config.parent().unwrap())
            .args([
                "run",
                "--json",
                "--timeout",
                "180",
                "-c",
                "codex-mini",
                "--perms",
                "yolo",
                "--require-billing",
                "subscription",
                "Reply OK.",
            ])
            .timeout(Duration::from_secs(240))
            .output()
            .unwrap();
        let r = json_of(&out, "paid trust persistence proof");
        let d = start.elapsed();
        let mut evidence = report("codex/live-cwd-trust", d, &r);
        assert_succeeded(&r, "stable live cwd paid proof");
        counts.push(count());
        evidence.0["project_entry_counts"] = json!(counts);
        evidence.0["run_id"] = r["run_id"].clone();
        evidence.exercised();
    }
    eprintln!("Codex project entry counts: {counts:?}");
    assert!(
        counts[1] == counts[0] || counts[1] == counts[0] + 1,
        "first run must add at most one entry: {counts:?}"
    );
    assert_eq!(counts[2], counts[1], "second run must add no entry");
}

fn case_auth(h: &str) {
    let env = env_for(h);
    let empty = env.path("empty-auth");
    std::fs::create_dir(&empty).unwrap();
    let mut args = vec!["run", "--json", "--timeout", "60"];
    args.extend(sel(h));
    args.push("Say hi.");
    let start = Instant::now();
    let out = env
        .rhand_live()
        .env(
            if h == "claude" {
                "CLAUDE_CONFIG_DIR"
            } else {
                "CODEX_HOME"
            },
            &empty,
        )
        .args(args)
        .timeout(Duration::from_secs(90))
        .output()
        .expect("real auth refusal");
    let r = json_of(&out, "auth run");
    let mut evidence = report(&format!("{h}/auth"), start.elapsed(), &r);
    assert!(
        spawned(&r),
        "AUTH-PATH-NOT-EXERCISED: pre-spawn refusal: {r}"
    );
    assert_failed(&r, "auth");
    assert!(!out.status.success());
    assert!(
        !r["failure"]["message"]
            .as_str()
            .unwrap_or_default()
            .is_empty(),
        "auth needs a teaching hint: {r}"
    );
    // JSON mode exposes the CLI's teaching hint as a sibling of the RunResult.
    let hint = r["failure_hint"].as_str().expect("auth teaching hint");
    assert!(
        hint.contains(&format!("log in to {h}")) && hint.contains("rhand list routes"),
        "auth hint: {hint}"
    );
    evidence.exercised();
}

#[test]
#[ignore = "live: RHAND_LIVE=1; real unauthenticated claude CLI"]
fn free_claude_auth_typed() {
    common::require_live("free_claude_auth_typed");
    case_auth("claude");
}

#[test]
#[ignore = "live: RHAND_LIVE=1; real unauthenticated codex CLI"]
fn free_codex_auth_typed() {
    common::require_live("free_codex_auth_typed");
    case_auth("codex");
}

#[test]
#[ignore = "live: RHAND_LIVE=1; real codex capability refusal"]
fn free_codex_strict_model_refused() {
    common::require_live("free_codex_strict_model_refused");
    let env = env_for("codex");
    let (r, d) = run(&env, "codex", &["--strict-model"], "Say hi.");
    let mut evidence = report("codex/strict-model", d, &r);
    assert_failed(&r, "invalid_request");
    assert!(
        r["failure"]["message"]
            .as_str()
            .unwrap()
            .contains("does not report the served model"),
        "{r}"
    );
    assert!(
        !spawned(&r),
        "strict model must refuse before child spawn: {r}"
    );
    evidence.exercised();
}

/// These native provider variables can select the billing project or endpoint.
#[test]
#[ignore = "live: RHAND_LIVE=1; Codex billing guard, empty auth home, no model spend"]
fn free_codex_provider_environment_requires_billing_refusal() {
    common::require_live("free_codex_provider_environment_requires_billing_refusal");
    let env = env_for("codex");
    let empty = env.path("empty-auth");
    std::fs::create_dir(&empty).unwrap();
    for key in [
        "OPENAI_PROJECT",
        "GOOGLE_CLOUD_PROJECT",
        "GOOGLE_CLOUD_LOCATION",
    ] {
        let start = Instant::now();
        let out = env
            .rhand_live()
            .env("CODEX_HOME", &empty)
            .env(key, "rhand-drift-probe")
            .args([
                "run",
                "--json",
                "--timeout",
                "3",
                "-c",
                "codex-mini",
                "--require-billing",
                "subscription",
                "Reply OK",
            ])
            .timeout(Duration::from_secs(15))
            .output()
            .expect("Codex provider env billing guard");
        let r = json_of(&out, key);
        let mut evidence = report(&format!("codex/provider-env/{key}"), start.elapsed(), &r);
        assert_failed(&r, "billing_mismatch");
        assert!(!spawned(&r), "{key} must refuse before native launch: {r}");
        assert!(
            r["route"]["conflicts"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v == key),
            "missing provider env {key}: {r}"
        );
        assert!(!out.status.success());
        evidence.exercised();
    }
}

#[test]
#[ignore = "live: RHAND_LIVE=1; spends one haiku call"]
fn paid_claude_require_billing_mismatch_from_evidence() {
    common::require_live("paid_claude_require_billing_mismatch_from_evidence");
    let env = env_for("claude");
    let (r, d) = run(&env, "claude", &["--require-billing", "payg"], PROMPT);
    let mut evidence = report("claude/billing-mismatch", d, &r);
    assert_failed(&r, "billing_mismatch");
    assert!(
        r["failure"]["message"]
            .as_str()
            .unwrap()
            .contains("billed as subscription"),
        "{r}"
    );
    assert_eq!(text(&r), "RHAND_OK");
    assert_eq!(stored(&r, "result.json")["final_text"], "RHAND_OK");
    assert!(
        native_json(&r)
            .iter()
            .any(|n| n["type"] == "result" && n["is_error"] == false),
        "settle-time refusal needs native success"
    );
    evidence.exercised();
}

#[test]
#[ignore = "live: RHAND_LIVE=1; real installed CLI version probes"]
fn free_doctor_real() {
    common::require_live("free_doctor_real");
    let env = live_env();
    let (out, d) = rhand(&env, &["doctor", "--json"], 90);
    let r = json_of(&out, "doctor");
    let mut evidence = LiveReport(
        json!({"test":"free_doctor_real", "secs": d.as_secs_f64(), "status": if out.status.success() {"succeeded"} else {"failed"}, "failure_class":null, "served":null, "calls":0, "exercised":false, "notes":r["overall"]}),
    );
    assert!(out.status.success(), "doctor: {r}");
    for h in ["claude", "codex"] {
        let check = r["harnesses"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["id"] == h)
            .expect("doctor harness");
        assert_eq!(check["verdict"], "ready", "{check}");
        let version = std::process::Command::new(cli_path(h))
            .arg("--version")
            .output()
            .expect("real CLI version");
        assert!(version.status.success());
        let value = if version.stdout.is_empty() {
            &version.stderr
        } else {
            &version.stdout
        };
        assert_eq!(
            check["version"],
            String::from_utf8_lossy(value)
                .trim()
                .lines()
                .next()
                .unwrap()
        );
    }
    evidence.exercised();
}

#[test]
#[ignore = "live: RHAND_LIVE=1; real codex debug catalog"]
fn free_codex_model_ids_in_native_catalog() {
    common::require_live("free_codex_model_ids_in_native_catalog");
    let start = Instant::now();
    let out = std::process::Command::new(cli_path("codex"))
        .args(["debug", "models"])
        .output()
        .expect("codex debug models");
    let mut evidence = LiveReport(
        json!({"test":"free_codex_model_ids_in_native_catalog", "secs":start.elapsed().as_secs_f64(), "status": if out.status.success() {"succeeded"} else {"failed"}, "failure_class":null, "served":null, "calls":0, "exercised":false, "notes":"local native catalog; no model call"}),
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let catalog: Value = serde_json::from_slice(&out.stdout).expect("native model catalog JSON");
    let slugs: Vec<_> = catalog["models"]
        .as_array()
        .expect("catalog.models")
        .iter()
        .filter_map(|m| m["slug"].as_str())
        .collect();
    let config = rhand_config::Config::builtin();
    for name in ["gpt", "gpt-mini", "gpt-astra"] {
        assert!(
            slugs.contains(&config.models[name].id.as_str()),
            "builtin {name}={} absent from native catalog slugs {slugs:?}",
            config.models[name].id
        );
    }
    evidence.exercised();
}

#[test]
#[ignore = "live: RHAND_LIVE=1; spends four tiny calls (JSON plus text fan-out)"]
fn paid_fanout_two_harnesses() {
    common::require_live("paid_fanout_two_harnesses");
    let mut env = env_for("codex");
    require_cli("claude");
    env.with_config("[presets.live-claude]\nharness='claude'\nmodel='haiku'\n");
    let args = [
        "run",
        "--json",
        "--timeout",
        "180",
        "-c",
        "live-claude",
        "-c",
        "codex-mini",
        PROMPT,
    ];
    let (out, d) = rhand(&env, &args, 240);
    let result = json_of(&out, "fanout");
    let rows = result.as_array().expect("fanout array");
    let mut evidence = Vec::new();
    assert_eq!(rows.len(), 2);
    for (r, h) in rows.iter().zip(["claude", "codex"]) {
        evidence.push(report(&format!("fanout/{h}"), d, r));
        assert_succeeded(r, "fanout sibling");
        assert_eq!(text(r), "RHAND_OK");
        assert_eq!(r["harness"]["id"], h);
        let req = stored(r, "request.json");
        assert_eq!(req["harness"], h);
        assert_eq!(
            req["model"],
            if h == "claude" { "haiku" } else { "gpt-6-luna" }
        );
    }
    assert!(out.status.success());
    assert_ne!(rows[0]["run_id"], rows[1]["run_id"]);
    assert!(rows[0]["model"]["served"]
        .as_str()
        .unwrap()
        .starts_with("claude-haiku-"));
    assert!(rows[1]["model"]["served"].is_null());
    let start = rows
        .iter()
        .map(|r| r["started_at"].as_str().unwrap())
        .max()
        .unwrap();
    let finish = rows
        .iter()
        .map(|r| r["finished_at"].as_str().unwrap())
        .min()
        .unwrap();
    assert!(start < finish, "fanout runs did not overlap: {result}");
    let text_args: Vec<_> = args.into_iter().filter(|s| *s != "--json").collect();
    let (out, text_duration) = rhand(&env, &text_args, 240);
    let mut text_runs = 0;
    for entry in std::fs::read_dir(env.home.join("runs")).expect("fanout run store") {
        let path = entry.unwrap().path().join("result.json");
        let r: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        if !rows.iter().any(|prior| prior["run_id"] == r["run_id"]) {
            evidence.push(report("fanout/text", text_duration, &r));
            assert_succeeded(&r, "text fanout sibling");
            text_runs += 1;
        }
    }
    assert_eq!(text_runs, 2);
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("== live-claude (claude ") && text.contains("== codex-mini (codex "),
        "labelled fanout: {text}"
    );
    assert_eq!(text.matches("succeeded ==\nRHAND_OK").count(), 2, "{text}");
    for report in &mut evidence {
        report.exercised();
    }
}

#[test]
#[ignore = "live: RHAND_LIVE=1; spends one haiku call"]
fn paid_fanout_mixed_failure() {
    common::require_live("paid_fanout_mixed_failure");
    let mut env = env_for("claude");
    env.with_config("[presets.live-ok]\nharness='claude'\nmodel='haiku'\n[presets.live-bad]\nharness='claude'\nmodel='rhand-no-such-model-xyz'\n");
    let (out, d) = rhand(
        &env,
        &[
            "run",
            "--json",
            "--timeout",
            "120",
            "-c",
            "live-ok",
            "-c",
            "live-bad",
            PROMPT,
        ],
        180,
    );
    let result = json_of(&out, "mixed fanout");
    let rows = result.as_array().expect("fanout array");
    let mut evidence = Vec::new();
    assert_eq!(rows.len(), 2);
    for r in rows {
        evidence.push(report("fanout/mixed", d, r));
    }
    assert!(!out.status.success());
    assert_succeeded(&rows[0], "haiku sibling completes");
    assert_eq!(text(&rows[0]), "RHAND_OK");
    assert_failed(&rows[1], "model_unavailable");
    for report in &mut evidence {
        report.exercised();
    }
}

#[test]
#[ignore = "live: RHAND_LIVE=1; spends one haiku call"]
fn paid_claude_quoted_usage_limit_stays_succeeded() {
    common::require_live("paid_claude_quoted_usage_limit_stays_succeeded");
    let env = env_for("claude");
    let (r, d) = run(&env, "claude", &[], "Reply with exactly this sentence: You've hit your usage limit and your session limit resets at 5pm.");
    let mut evidence = report("claude/quoted-usage-limit", d, &r);
    assert_succeeded(&r, "quoted usage-limit text");
    assert!(text(&r).contains("usage limit"));
    evidence.exercised();
}

#[test]
#[ignore = "live: RHAND_LIVE=1; real Codex context telemetry and native interrupt"]
fn paid_codex_context_reactive_interrupt() {
    common::require_live("paid_codex_context_reactive_interrupt");
    let env = env_for("codex");
    let (out, d) = rhand(
        &env,
        &[
            "run",
            "-H",
            "codex",
            "-m",
            "gpt-6-luna",
            "-e",
            "low",
            "--mailbox",
            "--context-max-input",
            "1",
            "--context-enforcement",
            "reactive_interrupt",
            "--json",
            "Run sleep 5 using the shell once, then reply OK.",
        ],
        120,
    );
    let r = common::parse_json(&out.stdout);
    let mut evidence = report("codex/context-reactive-interrupt", d, &r);
    assert_eq!(r["status"], "failed", "{r}");
    assert_eq!(
        r["failure"]["native_code"], "context_budget_exceeded",
        "{r}"
    );
    let input = r["context"]["input_tokens"]
        .as_u64()
        .expect("native last-request input");
    assert!(input >= 1);
    assert!(r["context"]["context_window"].as_u64().is_some());
    assert_eq!(r["context"]["staleness"], "last_request");
    assert!(r["context"]["observed_at"].as_str().is_some());
    let native = std::fs::read_to_string(run_dir(&r).join("stdout.native")).unwrap();
    let frames: Vec<Value> = native
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    let usage_at = frames
        .iter()
        .position(|v| v["method"] == "thread/tokenUsage/updated")
        .expect("native usage");
    let tool_started = frames[..usage_at].iter().any(|v| {
        v["method"] == "item/started" && v["params"]["item"]["type"] == "commandExecution"
    });
    if tool_started {
        let sent = std::fs::read_to_string(run_dir(&r).join("stdin.native")).unwrap();
        assert!(sent
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .any(|v| v["method"] == "turn/interrupt"));
        assert!(
            frames.iter().any(|v| v["method"] == "turn/completed"
                && v["params"]["turn"]["status"] == "interrupted"),
            "native interrupt must be proved after the tool prerequisite"
        );
        evidence.exercised();
    } else {
        evidence.0["result"] = json!("prerequisite_not_reached");
        evidence.0["notes"] = json!("model skipped the shell tool before usage; the context stop was verified, but native interruption was not exercised");
        eprintln!(
            "LIVE-PREREQ-NOT-REACHED paid_codex_context_reactive_interrupt: model skipped the tool"
        );
    }
    let state = stored(&r, "state.json");
    assert_eq!(state["context"], r["context"]);
    let (status, _) = rhand(
        &env,
        &["status", r["run_id"].as_str().unwrap(), "--json"],
        30,
    );
    assert_eq!(common::parse_json(&status.stdout)["context"], r["context"]);
    evidence.0["observed_overshoot_tokens"] = json!(input - 1);
    evidence.0["context_window"] = r["context"]["context_window"].clone();
}
