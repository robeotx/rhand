//! E2E for discoverability, failure hints,
//! text footer, fan-out blocks, cancel --wait, sessions filtering/format/run_id,
//! logs --no-notices, doctor verdicts, MCP parity tools. Real `rhand` + `rhand-mock`.

mod common;

use common::*;
use serde_json::{json, Value};
use std::process::Output;
use std::time::{Duration, Instant};

const TOOL_SESSION: &str = "claude/sessions/tool-use-session.jsonl";
const TOOL_SESSION_ID: &str = "23064a44-d027-416e-8e36-1439fc701840";

fn s(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn claude_lines(session: &str, text: &str) -> Vec<String> {
    vec![
        json!({"type":"system","subtype":"init","session_id":session,"model":"claude-haiku-5-5",
               "apiKeySource":"none","cwd":"/tmp","tools":[],"permissionMode":"default"})
        .to_string(),
        json!({"type":"result","subtype":"success","is_error":false,"duration_ms":10,"num_turns":1,
               "result":text,"session_id":session,"total_cost_usd":0.0001,
               "usage":{"input_tokens":3,"output_tokens":2}})
        .to_string(),
    ]
}

fn ok_scenario(env: &TestEnv, name: &str, text: &str) -> std::path::PathBuf {
    env.scenario(
        name,
        json!({"stdout_lines": claude_lines("s-1", text), "exit_code": 0}),
    )
}

fn assert_code(out: &Output, code: i32, what: &str) {
    assert_eq!(
        out.status.code(),
        Some(code),
        "{what}\nstdout: {}\nstderr: {}",
        s(&out.stdout),
        s(&out.stderr)
    );
}

// (1) declared-harness discoverability
#[test]
fn template_is_a_working_declared_harness_and_errors_point_at_it() {
    let mut env = TestEnv::new();
    let out = env
        .rhand_bare()
        .args(["list", "harnesses", "--template"])
        .output()
        .unwrap();
    assert_code(&out, 0, "template");
    let tpl = s(&out.stdout);
    assert!(!tpl.to_ascii_lowercase().contains("gemini"), "{tpl}");
    for k in [
        "bin =",
        "success = \"exit_code\"",
        "json_pointer",
        "success_pointer",
        "text_pointer",
        "model_args",
    ] {
        assert!(tpl.contains(k), "template lacks {k}:\n{tpl}");
    }
    // The printed template remains describable even before its native binary is installed.
    env.with_config(&tpl);
    let out = env
        .rhand_bare()
        .args(["describe", "-H", "mycli", "-m", "m1", "hi"])
        .output()
        .unwrap();
    assert_code(&out, 2, "describe templated harness without its binary");
    let d = parse_json(&out.stdout);
    assert_eq!(d["command"]["args"], json!(["run", "--model", "m1"]), "{d}");

    // Unknown harness: names the config path and the template command, never a repo path.
    let out = env
        .rhand_bare()
        .args(["run", "-H", "nope", "hi"])
        .output()
        .unwrap();
    assert_code(&out, 2, "unknown harness");
    let err = s(&out.stderr);
    assert!(
        err.contains("~/.config/rhand/config.toml")
            && err.contains("rhand list harnesses --template"),
        "{err}"
    );
    assert!(!err.contains("docs/"), "{err}");

    // A broken table: same teaching, no repo-relative docs path.
    env.with_config("[harnesses.bad]\nbinary = \"x\"\n");
    let out = env
        .rhand_bare()
        .args(["list", "harnesses"])
        .output()
        .unwrap();
    assert_code(&out, 2, "bad table");
    let err = s(&out.stderr);
    assert!(
        err.contains("--template") && !err.contains("docs/adapters"),
        "{err}"
    );
}

// (2) failure hints, text and JSON
#[test]
fn model_unavailable_failure_carries_a_hint() {
    let env = TestEnv::new();
    let sc = env.scenario(
        "bad-model",
        json!({"stdout_file": fixture("claude/error-invalid-model.ndjson"), "exit_code": 1}),
    );
    let out = env
        .rhand("claude", &sc)
        .args(["run", "-H", "claude", "-m", "nonexistent-xyz", "hi"])
        .output()
        .unwrap();
    assert_code(&out, 1, "bad model text");
    let err = s(&out.stderr);
    assert!(err.contains("model_unavailable"), "{err}");
    assert!(
        err.contains("rhand: hint: list known aliases: rhand list models"),
        "{err}"
    );

    let out = env
        .rhand("claude", &sc)
        .args([
            "run",
            "-H",
            "claude",
            "-m",
            "nonexistent-xyz",
            "--json",
            "hi",
        ])
        .output()
        .unwrap();
    let v = parse_json(&out.stdout);
    assert_eq!(v["failure"]["class"], "model_unavailable", "{v}");
    assert!(
        v["failure_hint"]
            .as_str()
            .unwrap()
            .contains("rhand list models"),
        "{v}"
    );
    // Key order is RunResult's (schema first), not alphabetical.
    assert!(
        s(&out.stdout).trim_start().starts_with("{\"schema\""),
        "{}",
        s(&out.stdout)
    );
}

#[test]
fn harness_missing_hint_names_the_bin_override() {
    let env = TestEnv::new();
    let out = env
        .rhand_bare()
        .env("RHAND_CLAUDE_BIN", env.path("no-such-claude"))
        .args(["run", "-H", "claude", "--json", "hi"])
        .output()
        .unwrap();
    let v = parse_json(&out.stdout);
    assert_eq!(v["failure"]["class"], "harness_missing", "{v}");
    assert!(
        v["failure_hint"]
            .as_str()
            .unwrap()
            .contains("RHAND_CLAUDE_BIN"),
        "{v}"
    );
}

// (3) text-mode footer: stdout is exactly the final text
#[test]
fn text_mode_stdout_is_final_text_and_stderr_has_one_footer() {
    let env = TestEnv::new();
    // Real capture: final text AGX_OK, served model claude-haiku-5-5.
    let sc = env.scenario(
        "ok",
        json!({"stdout_file": fixture("claude/success.ndjson"), "exit_code": 0}),
    );
    let out = env
        .rhand("claude", &sc)
        .args(["run", "-H", "claude", "-m", "haiku", "hi"])
        .output()
        .unwrap();
    assert_code(&out, 0, "ok");
    assert_eq!(s(&out.stdout), "AGX_OK\n");
    let footer: Vec<String> = s(&out.stderr)
        .lines()
        .filter(|l| l.starts_with("rhand: run "))
        .map(String::from)
        .collect();
    assert_eq!(footer.len(), 1, "{}", s(&out.stderr));
    let f = &footer[0];
    assert!(
        f.contains(" succeeded in ")
            && f.ends_with("-> claude-haiku-5-5) | last input=44022/1000000 | reported session list-price estimate=$0.008828"),
        "{f}"
    );
    assert!(f.contains("(claude "), "{f}");
}

// (4) fan-out text blocks; --json keeps the array
#[test]
fn fanout_text_prints_one_labelled_block_per_target() {
    let mut env = TestEnv::new();
    // Both peers emit the same fixed session ID; give their independent sessions distinct homes.
    env.with_config(&format!(
        "[presets.a]\nharness = 'claude'\nroute = 'a'\n[presets.b]\nharness = 'claude'\nroute = 'b'\n[routes.a]\nharness = 'claude'\nenv = {{ CLAUDE_CONFIG_DIR = {:?} }}\n[routes.b]\nharness = 'claude'\nenv = {{ CLAUDE_CONFIG_DIR = {:?} }}\n",
        env.path(".mock-native-homes/a"), env.path(".mock-native-homes/b")
    ));
    let sc = ok_scenario(&env, "fan", "HELLO");
    let out = env
        .rhand("claude", &sc)
        .args(["run", "-c", "a", "-c", "b", "hi"])
        .output()
        .unwrap();
    assert_code(&out, 0, "fan-out text");
    let o = s(&out.stdout);
    // No model requested and none reported served by these lines: the header says "default".
    assert!(
        o.contains("== a (claude default) succeeded ==\nHELLO\n"),
        "{o}"
    );
    assert!(
        o.contains("== b (claude default) succeeded ==\nHELLO\n"),
        "{o}"
    );
    assert!(
        o.find("== a").unwrap() < o.find("== b").unwrap(),
        "preset order: {o}"
    );

    let out = env
        .rhand("claude", &sc)
        .args(["run", "--json", "-c", "a", "-c", "b", "hi"])
        .output()
        .unwrap();
    let raw = s(&out.stdout);
    let v = parse_json(&out.stdout);
    assert_eq!(v.as_array().map(|a| a.len()), Some(2), "{v}");
    assert!(
        raw.trim_start().starts_with("[{\"schema\""),
        "same key order as single runs: {raw}"
    );
}

// (5) cancel: cancel_requested + poll; --wait prints the RunResult and mirrors status
#[test]
fn cancel_wait_settles_and_mirrors_cancelled() {
    let env = TestEnv::new();
    let sc = env.scenario(
        "hang",
        json!({"stdout_lines": [claude_lines("s-h", "x")[0].clone()], "hang_secs": 60, "exit_code": 0}),
    );
    let out = env
        .rhand("claude", &sc)
        .args(["run", "-H", "claude", "--detach", "hi"])
        .output()
        .unwrap();
    assert_code(&out, 0, "detach");
    let id = s(&out.stdout).trim().to_string();
    // Wait until the child is up so the cancel has something to signal.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let st = parse_json(
            &env.rhand("claude", &sc)
                .args(["status", &id])
                .output()
                .unwrap()
                .stdout,
        );
        if st["state"] == "running" && st["child_pid"].is_u64() {
            break;
        }
        assert!(Instant::now() < deadline, "run never started: {st}");
        std::thread::sleep(Duration::from_millis(100));
    }
    let out = env
        .rhand("claude", &sc)
        .args(["cancel", &id, "--wait", "15"])
        .output()
        .unwrap();
    assert_code(&out, 130, "cancel --wait");
    let r = parse_json(&out.stdout);
    assert_eq!(r["status"], "cancelled", "{r}");
    assert_eq!(r["run_id"], id.as_str());

    let out = env
        .rhand("claude", &sc)
        .args(["cancel", &id])
        .output()
        .unwrap();
    assert_code(&out, 0, "second cancel");
    assert_eq!(parse_json(&out.stdout)["outcome"], "too_late");

    let help = s(&env
        .rhand_bare()
        .args(["cancel", "--help"])
        .output()
        .unwrap()
        .stdout);
    assert!(
        help.contains("cancel_requested") && help.contains("130"),
        "{help}"
    );
}

// (6) sessions: unknown rows hidden by default, --all, --format, run_id on list rows
#[test]
fn sessions_show_hides_unknown_and_exports_formats() {
    let env = TestEnv::new();
    let path = fixture(TOOL_SESSION);
    let out = env
        .rhand_bare()
        .args(["sessions", "show", &path, "-H", "claude"])
        .output()
        .unwrap();
    assert_code(&out, 0, "show");
    let o = s(&out.stdout);
    assert!(!o.contains("[unknown]"), "{o}");
    let tail = o.lines().last().unwrap();
    assert!(
        tail.starts_with("# ") && tail.ends_with("unrecognized native records hidden (use --all)"),
        "{o}"
    );

    let all = s(&env
        .rhand_bare()
        .args(["sessions", "show", &path, "-H", "claude", "--all"])
        .output()
        .unwrap()
        .stdout);
    assert!(
        all.contains("[unknown]") && !all.contains("hidden (use --all)"),
        "{all}"
    );

    let out = env
        .rhand_bare()
        .args(["sessions", "show", &path, "-H", "claude", "--format", "md"])
        .output()
        .unwrap();
    assert_code(&out, 0, "md");
    assert!(
        s(&out.stdout).starts_with('#'),
        "markdown: {}",
        s(&out.stdout)
    );
    let out = env
        .rhand_bare()
        .args(["sessions", "show", &path, "-H", "claude", "--format", "uas"])
        .output()
        .unwrap();
    assert_code(&out, 0, "uas");
    for l in s(&out.stdout).lines().filter(|l| !l.trim().is_empty()) {
        serde_json::from_str::<Value>(l).unwrap_or_else(|e| panic!("uas line not JSON ({e}): {l}"));
    }
}

#[test]
fn sessions_list_marks_rhand_started_sessions_with_run_id() {
    let env = TestEnv::new();
    let cfg_dir = env.path("claude-cfg");
    let proj = cfg_dir.join("projects").join("-w");
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::copy(
        fixture(TOOL_SESSION),
        proj.join(format!("{TOOL_SESSION_ID}.jsonl")),
    )
    .unwrap();
    let sc = env.scenario(
        "sess",
        json!({"stdout_lines": claude_lines(TOOL_SESSION_ID, "x"), "exit_code": 0}),
    );
    let out = env
        .rhand("claude", &sc)
        .args(["run", "-H", "claude", "--json", "hi"])
        .output()
        .unwrap();
    assert_code(&out, 0, "run");
    let run_id = parse_json(&out.stdout)["run_id"]
        .as_str()
        .unwrap()
        .to_string();

    let out = env
        .rhand_bare()
        .env("CLAUDE_CONFIG_DIR", &cfg_dir)
        .args(["sessions", "list", "-H", "claude"])
        .output()
        .unwrap();
    assert_code(&out, 0, "sessions list");
    let rows: Vec<Value> = s(&out.stdout)
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let row = rows
        .iter()
        .find(|r| r["native_session_id"] == TOOL_SESSION_ID)
        .expect("session listed");
    assert_eq!(row["run_id"], run_id.as_str(), "{row}");
}

// (7) logs --no-notices
#[test]
fn logs_no_notices_drops_notice_events() {
    let env = TestEnv::new();
    let sc = env.scenario(
        "notices",
        json!({"stdout_file": fixture("claude/error-invalid-model.ndjson"), "exit_code": 1}),
    );
    let out = env
        .rhand("claude", &sc)
        .args(["run", "-H", "claude", "--json", "hi"])
        .output()
        .unwrap();
    let id = parse_json(&out.stdout)["run_id"]
        .as_str()
        .unwrap()
        .to_string();
    let count = |args: &[&str]| -> (usize, usize) {
        let o = env.rhand_bare().args(args).output().unwrap();
        let evs: Vec<Value> = s(&o.stdout)
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        (
            evs.len(),
            evs.iter().filter(|e| e["type"] == "notice").count(),
        )
    };
    let (all, notices) = count(&["logs", &id]);
    assert!(notices > 0, "fixture should yield notice events");
    let (filtered, n2) = count(&["logs", &id, "--no-notices"]);
    assert_eq!((filtered, n2), (all - notices, 0));
}

// (9) doctor verdicts + exit code; list harnesses shows installed
#[test]
fn doctor_verdicts_and_exit_code() {
    let env = TestEnv::new();
    let sc = ok_scenario(&env, "doc", "x");
    // No harness binaries reachable: PATH emptied, no overrides.
    let out = env
        .rhand_bare()
        .env("PATH", env.path("empty"))
        .args(["doctor", "--json"])
        .output()
        .unwrap();
    let v = parse_json(&out.stdout);
    let claude = v["harnesses"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["id"] == "claude")
        .unwrap()
        .clone();
    assert_eq!(claude["verdict"], "unavailable", "{claude}");
    let ready = v["harnesses"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|h| h["verdict"] == "ready")
        .count();
    // `api` resolves to rhand itself (@self), so it can still be ready; exit code follows `ready`.
    assert_code(&out, if ready > 0 { 0 } else { 1 }, "doctor no PATH");
    assert!(
        v["overall"].as_str().unwrap().contains("unavailable"),
        "{v}"
    );

    // claude via the mock binary (version probe ok) but a billing key set -> degraded.
    let out = env
        .rhand("claude", &sc)
        .env("ANTHROPIC_API_KEY", "sk-test")
        .args(["doctor", "--json"])
        .output()
        .unwrap();
    assert_code(&out, 0, "doctor");
    let v = parse_json(&out.stdout);
    let claude = v["harnesses"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["id"] == "claude")
        .unwrap()
        .clone();
    assert_eq!(claude["verdict"], "degraded", "{claude}");
    assert!(
        claude["reason"]
            .as_str()
            .unwrap()
            .contains("may bill metered API"),
        "{claude}"
    );

    let out = env
        .rhand_bare()
        .env("PATH", env.path("empty"))
        .args(["list", "harnesses", "--json"])
        .output()
        .unwrap();
    let hs = parse_json(&out.stdout);
    let ids: Vec<&str> = hs
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["id"].as_str().unwrap())
        .collect();
    for want in ["agy", "api", "claude", "codex", "cursor", "muse"] {
        assert!(ids.contains(&want), "{ids:?}");
    }
    assert!(
        hs.as_array()
            .unwrap()
            .iter()
            .all(|h| h["installed"].is_boolean()),
        "{hs}"
    );
}

#[test]
fn retired_gemini_is_hidden_from_discovery_but_refused_with_migration_help() {
    let env = TestEnv::new();
    for args in [
        &["list", "harnesses"][..],
        &["list", "harnesses", "--json"],
        &["doctor"],
        &["doctor", "--json"],
    ] {
        let out = env
            .rhand_bare()
            .env("PATH", env.path("empty"))
            .args(args)
            .output()
            .unwrap();
        assert_code(&out, 0, "discovery");
        let stdout = s(&out.stdout);
        if args.contains(&"--json") {
            let json = parse_json(&out.stdout);
            let rows = if args[0] == "doctor" {
                &json["harnesses"]
            } else {
                &json
            };
            let rows = rows.as_array().unwrap();
            assert!(rows.iter().any(|row| row["id"] == "agy"), "{args:?}");
            assert!(!rows.iter().any(|row| row["id"] == "gemini"), "{args:?}");
        } else {
            let ids = || {
                stdout
                    .lines()
                    .filter_map(|line| line.split_whitespace().next())
            };
            assert!(ids().any(|id| id == "agy"), "{args:?}: {stdout}");
            assert!(!ids().any(|id| id == "gemini"), "{args:?}: {stdout}");
        }
    }

    for args in [&["--help"][..], &["run", "--help"]] {
        let out = env.rhand_bare().args(args).output().unwrap();
        assert_code(&out, 0, "help");
        let stdout = s(&out.stdout);
        assert!(!stdout.contains("Gemini CLI"), "{stdout}");
        assert!(!stdout.contains("codex, gemini,"), "{stdout}");
    }

    let out = env
        .rhand_bare()
        .args(["describe", "-H", "nosuch", "hi"])
        .output()
        .unwrap();
    assert_code(&out, 2, "unknown harness");
    let stderr = s(&out.stderr);
    assert!(
        stderr.contains("unknown harness 'nosuch'. Available: agy"),
        "{stderr}"
    );
    assert!(!stderr.to_ascii_lowercase().contains("gemini"), "{stderr}");

    let out = env
        .rhand_bare()
        .args(["describe", "-H", "gemini", "hi"])
        .output()
        .unwrap();
    assert_code(&out, 2, "retired harness");
    let stderr = s(&out.stderr);
    assert!(
        stderr.contains(
            "use agy ACP. Migrate to -m carbon|hydrogen|neon or -H agy with --perms yolo"
        ),
        "{stderr}"
    );
}

// (8) mcp help and (10) small fixes
#[test]
fn help_texts_and_describe_json() {
    let env = TestEnv::new();
    let mcp = s(&env
        .rhand_bare()
        .args(["mcp", "--help"])
        .output()
        .unwrap()
        .stdout);
    for t in [
        "rhand_run",
        "rhand_start",
        "rhand_wait",
        "rhand_logs",
        "rhand_sessions",
        "\"mcpServers\"",
    ] {
        assert!(mcp.contains(t), "mcp --help lacks {t}:\n{mcp}");
    }
    let run = s(&env
        .rhand_bare()
        .args(["run", "--help"])
        .output()
        .unwrap()
        .stdout);
    assert!(
        run.contains("haiku-fast") && run.contains("codex-mini") && run.contains("unsupported"),
        "{run}"
    );
    let out = env
        .rhand_bare()
        .env("RHAND_CLAUDE_BIN", env.preview_binary())
        .args(["describe", "--json", "-H", "claude", "hi"])
        .output()
        .unwrap();
    assert_code(&out, 0, "describe --json");
    assert!(!env.path("spawned").exists());
}

#[test]
fn broken_pipe_exits_quietly() {
    use std::io::Read;
    use std::process::Stdio;
    let env = TestEnv::new();
    // Close stdout before rhand writes (best effort: a fast process may finish first, then this passes
    // trivially; the unit test broken_pipe_is_marked covers the mapping).
    let mut cmd = std::process::Command::new(rhand_bin());
    for k in SCRUBBED_ENV {
        cmd.env_remove(k);
    }
    let mut child = cmd
        .current_dir(&env.work)
        .env("RHAND_HOME", &env.home)
        .env("RHAND_NO_USER_CONFIG", "1")
        .args(["list", "harnesses", "--template"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    let mut err = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut err)
        .unwrap();
    child.wait().unwrap();
    assert!(
        !err.contains("Broken pipe") && !err.contains("panic"),
        "{err}"
    );
}

#[test]
fn detached_previews_describe_custody_without_launch() {
    let env = TestEnv::new();
    let native = env.preview_binary();
    assert!(std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&env.work)
        .status()
        .unwrap()
        .success());
    for (flags, custody) in [
        (
            vec!["--detach", "--mailbox", "--mail-envelope"],
            "inherited",
        ),
        (
            vec![
                "--detach",
                "--own-scope",
                "--scope-memory-mib",
                "256",
                "--scope-swap-mib",
                "0",
            ],
            "independent",
        ),
    ] {
        let out = env
            .rhand_bare()
            .env("RHAND_CODEX_BIN", &native)
            .args(["describe", "-H", "codex"])
            .args(flags)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let plan = common::parse_json(&out.stdout);
        assert_eq!(plan["detach_preview"]["custody"], custody);
        assert_eq!(plan["detach_preview"]["readiness_verified"], false);
        assert_eq!(s(&out.stderr).matches("Preview only.").count(), 1);
    }
    for flag in [
        "--own-scope",
        "--mail-envelope",
        "--stream",
        "--resume-over-ceiling",
    ] {
        let out = env.rhand_bare().args(["describe", flag]).output().unwrap();
        assert_eq!(out.status.code(), Some(2));
    }
    assert!(!env.path("spawned").exists() && !env.home.join("runs").exists());
}
