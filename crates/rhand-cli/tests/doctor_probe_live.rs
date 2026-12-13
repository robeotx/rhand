//! Real CLI/process proofs. The paid smoke makes exactly two named model calls.
mod common;

use common::{live_report, require_live, TestEnv};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

#[test]
fn doctor_probes_record_mcp_opt_in_even_for_unlaunched_rows() {
    let mut env = TestEnv::new();
    env.with_config(
        "[defaults]\nperms='read-only'\n[models.local]\nharness='shell'\nid='local'\n[harnesses.shell]\nbin='/bin/sh'\nargs=['-c', 'printf OK']\nmodel_args=['{model}']\nperms={read-only=['readonly']}\nsuccess='exit_code'\n",
    );
    let out = env
        .rhand_bare()
        .args(["doctor", "--probe", "missing,local", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let rows: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["failure"]["class"], "invalid_request");
    assert_eq!(rows[1]["status"], "succeeded", "{}", rows[1]);
    for row in rows {
        assert_eq!(row["perms"], "read-only");
        assert_eq!(row["tags"]["rhand_mcp_isolation"], "none");
        let dir = std::path::Path::new(row["run_dir"].as_str().unwrap());
        let request: Value =
            serde_json::from_slice(&std::fs::read(dir.join("request.json")).unwrap()).unwrap();
        assert_eq!(request["allow_mcp"], true);
        assert_eq!(request["tags"]["rhand_mcp_isolation"], "none");
        let stored: Value =
            serde_json::from_slice(&std::fs::read(dir.join("result.json")).unwrap()).unwrap();
        assert_eq!(stored["tags"]["rhand_mcp_isolation"], "none");
    }
}

#[test]
#[ignore = "live: RHAND_LIVE=1; real shell probes, no model spend"]
fn free_doctor_probe_exit_reflects_rows() {
    require_live("free_doctor_probe_exit_reflects_rows");
    let mut env = TestEnv::new();
    env.with_config(
        r#"
[models.good]
harness = "shell"
id = "good"
[models.bad]
harness = "shell"
id = "bad"
[harnesses.shell]
bin = "/bin/sh"
args = ["-c", "echo OK; test \"$0\" != bad"]
model_args = ["{model}"]
success = "exit_code"
"#,
    );
    for (aliases, expected) in [("good", 0), ("bad", 1), ("bogus", 1), ("good,bad", 1)] {
        let out = env
            .rhand_bare()
            .args(["doctor", "--probe", aliases, "--json"])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(expected), "{aliases}: {out:?}");
        let rows: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(rows.len(), aliases.split(',').count());
        assert_eq!(
            rows.iter().all(|row| row["status"] == "succeeded"),
            expected == 0
        );
    }
    for args in [vec!["doctor", "--help"], vec!["--help"]] {
        let out = env.rhand_bare().args(args).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let help = String::from_utf8(out.stdout)
            .unwrap()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            help.contains("probe") && help.contains("1 if any probe did not succeed"),
            "{help}"
        );
    }
}

#[test]
#[ignore = "live: RHAND_LIVE=1; real shell, git and files, no model spend"]
fn free_doctor_probes_use_disposable_git_directory() {
    require_live("free_doctor_probes_use_disposable_git_directory");
    let mut env = TestEnv::new();
    env.with_config(r#"
[models.good]
harness = "shell"
id = "good"
[models.bad]
harness = "shell"
id = "bad"
[harnesses.shell]
bin = "/bin/sh"
args = ["-c", "pwd; git rev-parse --show-toplevel; test -d .git || exit 9; echo isolated > probe-marker; test \"$0\" != bad"]
model_args = ["{model}"]
success = "exit_code"
"#);
    let mut paths = Vec::new();
    for (alias, expected) in [("good", 0), ("bad", 1)] {
        let out = env
            .rhand_bare()
            .args(["doctor", "--probe", alias, "--json"])
            .output()
            .unwrap();
        let rows: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap();
        let text = rows[0]["final_text"].as_str().unwrap();
        let lines: Vec<_> = text.lines().collect();
        let cwd = std::path::PathBuf::from(lines[0]);
        assert_ne!(cwd, env.work, "probe must not run in caller cwd: {out:?}");
        assert_eq!(lines.len(), 2, "{text}");
        assert_eq!(lines[0], lines[1], "probe must be its own real git root");
        assert_eq!(out.status.code(), Some(expected), "{out:?}");
        assert!(
            !cwd.exists(),
            "probe directory not cleaned: {}",
            cwd.display()
        );
        assert!(!env.work.join("probe-marker").exists());
        assert!(!env.work.join(".git").exists());
        let request: Value = serde_json::from_slice(
            &std::fs::read(
                std::path::Path::new(rows[0]["run_dir"].as_str().unwrap()).join("request.json"),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(request["cwd"].as_str().unwrap(), lines[0]);
        paths.push(cwd);
    }
    assert_ne!(paths[0], paths[1], "each probe gets a fresh directory");
    let out = env
        .rhand_bare()
        .args(["doctor", "--help"])
        .output()
        .unwrap();
    let help = String::from_utf8(out.stdout)
        .unwrap()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        help.contains("fresh temporary git repository") && help.contains("removed afterwards"),
        "{help}"
    );
}

#[test]
#[ignore = "live: RHAND_LIVE=1; real CLI, no model spend"]
fn free_doctor_probe_requires_alias_list() {
    require_live("free_doctor_probe_requires_alias_list");
    let env = TestEnv::new();
    for args in [
        vec!["doctor", "--probe"],
        vec!["doctor", "--probe", ""],
        vec!["doctor", "--probe", "haiku,"],
        vec!["doctor", "--probe", ",haiku"],
        vec!["doctor", "--probe", "   "],
        vec!["doctor", "-e", "low"],
        vec!["doctor", "--probe", "haiku", "-H", "claude"],
    ] {
        let out = env.rhand_bare().args(&args).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}: {out:?}");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("--probe") || err.contains("-H"), "{err}");
        if args.contains(&"--probe") && !args.contains(&"-H") {
            for teaching in [
                "requires a non-empty alias list",
                "--probe haiku,gpt-mini",
                "rhand list models",
            ] {
                assert!(err.contains(teaching), "{args:?}: {err}");
            }
        }
        assert!(!env.home.join("runs").exists(), "usage errors must not run");
    }
    live_report(
        "free_doctor_probe_requires_alias_list",
        json!({"status":"passed", "calls":0, "exercised":true}),
    );
}

#[test]
#[ignore = "live: RHAND_LIVE=1; real CLI and files, no model spend"]
fn free_doctor_probe_bogus_alias_row_no_spawn() {
    require_live("free_doctor_probe_bogus_alias_row_no_spawn");
    let mut env = TestEnv::new();
    // Observe any attempted execution with a real executable, without fabricating harness output.
    let (tap, log) = common::argv_tap(&env, std::path::Path::new("/bin/false"));
    let out = env
        .rhand_bare()
        .env("RHAND_CLAUDE_BIN", &tap)
        .env("RHAND_CODEX_BIN", &tap)
        .env("RHAND_ARGV_TAP", &log)
        .args([
            "doctor",
            "--probe",
            "not-an-alias,also-not-an-alias",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(
        !log.exists(),
        "unknown aliases must not even probe a version"
    );
    let rows: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(rows.len(), 2);
    for (row, alias) in rows.iter().zip(["not-an-alias", "also-not-an-alias"]) {
        assert_eq!(row["schema"], "rhand.run_result/v1");
        assert_eq!(row["status"], "failed");
        assert_eq!(row["failure"]["class"], "invalid_request");
        assert!(row["failure"]["message"]
            .as_str()
            .unwrap()
            .contains("rhand list models"));
        assert_eq!(row["tags"]["rhand_doctor_alias"], alias);
        assert!(row["harness"]["binary"].is_null());
        assert!(row["model"]["served"].is_null());
        let result = env
            .rhand_bare()
            .args(["result", row["run_id"].as_str().unwrap()])
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(1), "{result:?}");
        let stored: Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(stored["failure"], row["failure"]);
        let state: Value = serde_json::from_slice(
            &std::fs::read(
                std::path::Path::new(row["run_dir"].as_str().unwrap()).join("state.json"),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(state["state"], "settled");
        assert!(state["child_pid"].is_null());
        assert!(
            state["last_event_at"].is_null(),
            "unlaunched row has no native activity: {state}"
        );
    }
    let out = env
        .rhand_bare()
        .env("RHAND_CODEX_BIN", &tap)
        .env("RHAND_ARGV_TAP", &log)
        .args(["doctor", "--probe", "gpt-mini", "-e", "not-an-effort"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("n/a (not launched)"), "{text}");
    assert!(text.contains("unsupported"), "{text}");
    assert!(!log.exists(), "invalid effort must not spawn codex");
    let out = env
        .rhand_bare()
        .args(["doctor", "--probe", "not-an-alias"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("n/a (not launched)"), "{text}");
    assert!(!text.contains("unverifiable"), "{text}");
    env.with_config("[models.broken]\nharness='claude'\nid='haiku'\nroute='missing-route'\n");
    let out = env
        .rhand_bare()
        .env("RHAND_CLAUDE_BIN", &tap)
        .env("RHAND_ARGV_TAP", &log)
        .args(["doctor", "--probe", "broken", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let rows: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(rows[0]["failure"]["class"], "invalid_request");
    assert_eq!(rows[0]["model"]["requested"], "haiku");
    assert!(!log.exists(), "resolution failures must not spawn");
    // Positive control: the same observer records a real executable invocation.
    let out = std::process::Command::new(&tap)
        .env("RHAND_ARGV_TAP", &log)
        .arg("--version")
        .output()
        .unwrap();
    assert!(!out.status.success(), "/bin/false must fail");
    assert_eq!(common::read_argv_tap(&log), vec![vec!["--version"]]);
    live_report(
        "free_doctor_probe_bogus_alias_row_no_spawn",
        json!({"status":"passed", "calls":0, "exercised":true}),
    );
}

#[test]
#[ignore = "live: RHAND_LIVE=1; real shell via declarative harness, no model spend"]
fn free_doctor_probe_preserves_resolution() {
    require_live("free_doctor_probe_preserves_resolution");
    let mut env = TestEnv::new();
    // A declared shell CLI exercises real argv, stdin and env; it does not imitate a provider.
    env.with_config(
        r#"
[defaults]
perms = "read-only"
[models.named]
harness = "shell"
id = "requested-expensive-model"
route = "local"
[routes.local]
harness = "shell"
billing = "payg"
env = { DOCTOR_ROUTE_MARKER = "route-was-applied" }
[harnesses.shell]
bin = "/bin/sh"
args = ["-c", "printf '%s\\n' \"$DOCTOR_ROUTE_MARKER\" \"$@\"; cat", "doctor-check"]
model_args = ["{model}"]
efforts = ["high"]
effort_args = ["{effort}"]
perms = { read-only = ["readonly"] }
success = "exit_code"
"#,
    );
    let out = env
        .rhand_bare()
        .args(["doctor", "--probe", "bogus,named", "-e", "high", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let rows: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["failure"]["class"], "invalid_request");
    let row = &rows[1];
    assert_eq!(row["status"], "succeeded", "{row}");
    assert_eq!(row["model"]["requested"], "requested-expensive-model");
    assert_eq!(row["effort"], "high");
    assert_eq!(row["perms"], "read-only");
    assert_eq!(row["route"]["name"], "local");
    assert_eq!(row["route"]["effective_billing"], "payg");
    assert_eq!(row["route"]["billing_basis"], "declared");
    let text = row["final_text"].as_str().unwrap();
    for expected in [
        "route-was-applied",
        "requested-expensive-model",
        "high",
        "readonly",
        "Reply with exactly OK",
    ] {
        assert!(text.contains(expected), "{text}");
    }
    live_report(
        "free_doctor_probe_preserves_resolution",
        json!({"status":"passed", "calls":0, "exercised":true}),
    );
}

#[test]
#[ignore = "live: RHAND_LIVE=1 + authenticated claude/codex; two paid calls"]
fn paid_doctor_probe_smoke_claude_and_codex() {
    require_live("paid_doctor_probe_smoke_claude_and_codex");
    let started = Instant::now();
    let mut env = TestEnv::new();
    let config = |perms: &str| {
        format!(
            r#"
[defaults]
timeout_secs = 120
perms = "{perms}"
[presets.smoke-claude]
harness = "claude"
model = "haiku"
[presets.smoke-codex]
harness = "codex"
model = "gpt-mini"
effort = "low"
"#
        )
    };
    env.with_config(&config("native"));
    assert!(std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&env.work)
        .status()
        .unwrap()
        .success());
    let mut rows = Vec::<Value>::new();
    // Doctor owns its Git roots; only Codex needs read-only to avoid trust writes.
    // Keep Claude native: its read-only/plan mode can change the served model.
    for (alias, perms) in [("haiku", "native"), ("gpt-mini", "read-only")] {
        env.with_config(&config(perms));
        let out = env
            .rhand_live()
            .timeout(Duration::from_secs(300))
            .env("RHAND_CODEX_BIN", common::codex_without_memories())
            .args(["doctor", "--probe", alias, "-e", "low", "--json"])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        let result: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(result.len(), 1);
        rows.extend(result);
    }
    assert_eq!(rows.len(), 2);
    for (row, preset) in rows.iter().zip(["smoke-claude", "smoke-codex"]) {
        live_report(
            "paid_doctor_probe_smoke_claude_and_codex",
            json!({
                "test":preset, "secs":started.elapsed().as_secs_f64(), "status":row["status"],
                "failure_class":row["failure"]["class"], "served":row["model"]["served"],
                "billing":row["route"], "calls":1, "exercised":row["harness"]["binary"].is_string(),
                "mcp_isolation":row["tags"]["rhand_mcp_isolation"],
                "final_text":row["final_text"], "run_id":row["run_id"]
            }),
        );
    }
    for ((row, preset), perms) in rows
        .iter()
        .zip(["smoke-claude", "smoke-codex"])
        .zip(["native", "read-only"])
    {
        env.with_config(&config(perms));
        assert_eq!(row["status"], "succeeded", "{row}");
        assert_eq!(row["tags"]["rhand_mcp_isolation"], "none");
        assert!(row["evidence"].is_string(), "{row}");
        assert_eq!(
            row["final_text"].as_str().unwrap().trim(),
            "OK",
            "model non-compliance: {row}"
        );
        assert_eq!(row["route"]["effective_billing"], "subscription", "{row}");
        assert_eq!(row["route"]["billing_basis"], "evidence", "{row}");
        assert!(row["route"]["evidence"].is_string(), "{row}");
        let described = env
            .rhand_live()
            .args([
                "describe",
                "--allow-mcp",
                "-c",
                preset,
                "-e",
                "low",
                "Reply with exactly OK",
            ])
            .output()
            .unwrap();
        assert!(described.status.success(), "{described:?}");
        let described: Value = serde_json::from_slice(&described.stdout).unwrap();
        let request: Value = serde_json::from_slice(
            &std::fs::read(
                std::path::Path::new(row["run_dir"].as_str().unwrap()).join("request.json"),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(request["allow_mcp"], true);
        for field in ["model", "harness", "effort", "perms", "route", "prompt"] {
            assert_eq!(
                request[field], described["request"][field],
                "{preset}: {field}"
            );
        }
    }
    assert!(rows[0]["model"]["served"]
        .as_str()
        .unwrap()
        .starts_with("claude-haiku-"));
    assert!(
        rows[1]["model"]["served"].is_null(),
        "Codex does not report served model"
    );
    assert!(rows[1]["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|w| w == "unverifiable: codex reports no served model"));
}

#[test]
#[ignore = "live: RHAND_LIVE=1; real processes and cancellation, no model spend"]
fn free_doctor_probe_cancel_prevents_later_launches() {
    require_live("free_doctor_probe_cancel_prevents_later_launches");
    let mut env = TestEnv::new();
    env.with_config(
        r#"
[defaults]
timeout_secs = 20
[models.first]
harness = "shell"
id = "first"
[models.second]
harness = "shell"
id = "second"
[harnesses.shell]
bin = "/bin/sh"
args = ["-c", "echo \"$0\"; cat; exec tail -f /dev/null"]
model_args = ["{model}"]
success = "exit_code"
"#,
    );
    std::thread::scope(|scope| {
        let run = scope.spawn(|| {
            env.rhand_bare()
                .timeout(Duration::from_secs(30))
                .args(["doctor", "--probe", "first,second", "--json"])
                .output()
                .unwrap()
        });
        let store = rhand_runtime::RunStore::at(env.home.join("runs"));
        let deadline = Instant::now() + Duration::from_secs(10);
        let state = loop {
            if store.root().exists() {
                if let Some(state) = store.list(10).unwrap().into_iter().find(|s| {
                    s.child_pid.is_some()
                        && std::fs::metadata(store.root().join(&s.run_id).join("stdout.native"))
                            .is_ok_and(|m| m.len() > 0)
                }) {
                    break state;
                }
            }
            assert!(Instant::now() < deadline, "first probe never launched");
            std::thread::sleep(Duration::from_millis(20));
        };
        let mut reaper = common::Reaper::new(&state.run_id);
        let pid = state.child_pid.unwrap();
        reaper.register_pid(pid);
        assert!(common::pid_alive(pid), "cancel path needs a live child");
        let cancel = env
            .rhand_bare()
            .args(["cancel", &state.run_id])
            .output()
            .unwrap();
        assert!(cancel.status.success(), "{cancel:?}");
        let out = run.join().unwrap();
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        let rows: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["status"], "cancelled");
        assert_eq!(rows[1]["status"], "cancelled");
        assert_eq!(rows[1]["failure"]["class"], "cancelled");
        assert!(rows[1]["harness"]["binary"].is_null());
        let native =
            std::fs::read_to_string(store.root().join(&state.run_id).join("stdout.native"))
                .unwrap();
        assert_eq!(native.lines().next(), Some("first"));
        let request: Value = serde_json::from_slice(
            &std::fs::read(store.root().join(&state.run_id).join("request.json")).unwrap(),
        )
        .unwrap();
        assert!(
            !std::path::Path::new(request["cwd"].as_str().unwrap()).exists(),
            "cancelled probe workspace not cleaned"
        );
        assert!(
            !common::wait_dead(pid, Duration::from_secs(5)),
            "cancelled child survived"
        );
    });
    live_report(
        "free_doctor_probe_cancel_prevents_later_launches",
        json!({"status":"passed", "calls":0, "exercised":true}),
    );
}
