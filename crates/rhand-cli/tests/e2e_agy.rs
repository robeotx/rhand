//! Real CLI/MCP processes and files. ACP failure sequences use reduced frames with controlled timing.
mod common;
use common::TestEnv;
use serde_json::{json, Value};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

fn executable(env: &TestEnv, name: &str) -> std::path::PathBuf {
    let marker = env.path("spawned");
    let path = env.write(
        name,
        &format!(
            "#!/bin/sh\nprintf spawned > '{}'\nexit 0\n",
            marker.display()
        ),
    );
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    path
}

#[test]
fn free_agy_policy_error_names_winning_project_source() {
    let mut env = TestEnv::new();
    env.with_config("[harnesses.custom]\nbin='/bin/sh'\n");
    let project = env.work.join(".rhand.toml");
    std::fs::write(&project, "[harnesses.custom]\nbin='/opt/bin/agy'\nargs=[]\nprompt='stdin'\noutput='text'\nsuccess='exit_code'\n").unwrap();
    let out = env
        .rhand_bare()
        .env("RHAND_TRUST_PROJECT", "full")
        .args(["list", "harnesses"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(error.contains(project.to_str().unwrap()), "{error}");
    assert!(error.to_ascii_lowercase().contains("delete"), "{error}");
}

#[test]
fn free_agy_policy_declarations_refuse_at_load_with_source_and_no_spawn() {
    for (id, basename) in [
        ("agy", "shell"),
        ("gemini", "shell"),
        ("custom", "agy"),
        ("custom", "gemini"),
    ] {
        let mut env = TestEnv::new();
        let bin = executable(&env, basename);
        let config = env.with_config(&format!("[harnesses.{id}]\nbin='{}'\nargs=[]\nprompt='stdin'\noutput='text'\nsuccess='exit_code'\n", bin.display()));
        for verb in ["describe", "run"] {
            let out = env
                .rhand_bare()
                .args([verb, "-H", "claude", "hi"])
                .output()
                .unwrap();
            assert_eq!(out.status.code(), Some(2));
            let error = String::from_utf8_lossy(&out.stderr);
            assert!(
                error.to_ascii_lowercase().contains("delete")
                    && error.contains(&format!("[harnesses.{id}]")),
                "{error}"
            );
            assert!(error.contains(config.to_str().unwrap()), "{error}");
        }
        assert!(!env.path("spawned").exists());
    }
}

#[test]
fn free_agy_other_ids_keep_general_shadowing() {
    let mut env = TestEnv::new();
    env.with_config("[harnesses.claude]\nbin='/bin/sh'\nargs=['-c','printf unchanged']\nprompt='stdin'\noutput='text'\nsuccess='exit_code'\n");
    let out = env
        .rhand_bare()
        .args(["run", "-H", "claude", "--json", "hi"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["final_text"], "unchanged");
}

#[test]
fn free_agy_legacy_and_misrouted_gemini_refuse_all_cli_launch_modes() {
    let mut env = TestEnv::new();
    let bin = executable(&env, "legacy");
    env.with_config("[presets.legacy]\nharness='gemini'\nmodel='gemini-legacy'\n");
    for flags in [
        vec![],
        vec!["--stream"],
        vec!["--detach"],
        vec!["-c", "legacy", "-c", "legacy"],
    ] {
        let out = env
            .rhand_bare()
            .env("RHAND_GEMINI_BIN", &bin)
            .args(["run", "-H", "gemini", "--perms", "yolo"])
            .args(flags)
            .arg("hi")
            .output()
            .unwrap();
        assert!(!out.status.success());
        let diagnostic = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(diagnostic.contains("agy"), "{diagnostic}");
    }
    let out = env
        .rhand_bare()
        .args(["describe", "-H", "claude", "-m", "gemini-3.8-flash-low"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(!env.path("spawned").exists());
}

#[test]
fn free_agy_restricted_permissions_refuse_before_spawn() {
    let env = TestEnv::new();
    let bin = executable(&env, "native");
    for perms in ["read-only", "workspace-write", "native"] {
        let out = env
            .rhand_bare()
            .env("RHAND_AGY_BIN", &bin)
            .args(["run", "-m", "hydrogen", "-e", "low", "--perms", perms, "hi"])
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(!env.path("spawned").exists());
    }
}

#[test]
fn free_agy_zero_exit_without_terminal_is_failed_without_mailbox_journal() {
    let env = TestEnv::new();
    let out = env
        .rhand_bare()
        .env("RHAND_AGY_BIN", "/bin/true")
        .args([
            "run", "-m", "hydrogen", "-e", "low", "--perms", "yolo", "--json", "hi",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["status"], "failed");
    assert_eq!(result["failure"]["class"], "protocol_error");
    let dir = run_dir(&env, result["run_id"].as_str().unwrap());
    assert!(!dir.join("mail.ndjson").exists());
    assert!(result["tags"].get("rhand_mailbox").is_none());
}

fn run_dir(env: &TestEnv, id: &str) -> std::path::PathBuf {
    // The run store partitions directories; locate only this isolated test's request.
    fn find(root: &Path, id: &str) -> Option<std::path::PathBuf> {
        for entry in std::fs::read_dir(root).ok()?.flatten() {
            let p = entry.path();
            if !p.is_dir() {
                continue;
            }
            if p.file_name().unwrap() == id {
                return Some(p);
            }
            if let Some(found) = find(&p, id) {
                return Some(found);
            }
        }
        None
    }
    find(&env.home, id).expect("retained run directory")
}

#[test]
fn free_agy_mcp_legacy_refuses_before_process_launch() {
    let env = TestEnv::new();
    let bin = executable(&env, "legacy");
    let mut cmd = env.rhand_bare();
    let input = format!(
        "{}\n{}\n",
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"acp-test","version":"1"}}}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"rhand_run","arguments":{"harness":"gemini","prompt":"hi","perms":"yolo"}}})
    );
    let out = cmd
        .env("RHAND_GEMINI_BIN", &bin)
        .args(["mcp", "--max-perms", "yolo"])
        .write_stdin(input)
        .output()
        .unwrap();
    let rows: Vec<Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    let reply = rows
        .iter()
        .find(|r| r["id"] == 2)
        .expect("MCP tool response");
    assert_eq!(reply["result"]["isError"], true);
    assert!(reply.to_string().contains("agy"));
    assert!(!env.path("spawned").exists());
}

fn live() -> TestEnv {
    common::require_live("agy ACP live tests");
    TestEnv::new()
}

fn missing_id() -> String {
    let suffix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos()
        & 0xffffffffffff;
    format!("19571957-0000-4000-8000-{suffix:012x}")
}

fn live_run(env: &TestEnv, args: &[&str], prompt: &str) -> Value {
    let out = env
        .rhand_live()
        .args([
            "run", "-m", "hydrogen", "-e", "low", "--perms", "yolo", "--json",
        ])
        .args(args)
        .arg(prompt)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{} {}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

fn assert_acp(env: &TestEnv, result: &Value) {
    assert_eq!(result["status"], "succeeded");
    assert!(result["model"]["served"].is_null());
    assert!(result["usage"]["input_tokens"].is_number());
    assert!(result["usage"]["cost_usd"].is_null());
    let dir = run_dir(env, result["run_id"].as_str().unwrap());
    let native = std::fs::read_to_string(dir.join("stdin.native")).unwrap();
    for method in ["initialize", "session/set_model", "session/prompt"] {
        assert!(native.contains(method));
    }
    assert!(!native.contains("session/load") && !native.contains("--print"));
    assert!(!dir.join("mail.ndjson").exists());
    let frames: Vec<Value> = native
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(
        frames
            .iter()
            .find(|v| v["method"] == "session/set_model")
            .unwrap()["params"]["modelId"],
        "gemini-4-hydrogen-low"
    );
    let prompt_id = &frames
        .iter()
        .find(|v| v["method"] == "session/prompt")
        .unwrap()["id"];
    let native_result = std::fs::read_to_string(dir.join("stdout.native"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|v| v["id"] == *prompt_id && v["result"]["stopReason"] == "end_turn")
        .expect("native session/prompt result");
    let native_usage = &native_result["result"]["usage"];
    assert_eq!(
        result["usage"]["cache_read_tokens"].as_u64(),
        native_usage["cachedReadTokens"].as_u64()
    );
    assert_eq!(
        result["usage"]["reasoning_tokens"].as_u64(),
        native_usage["thoughtTokens"].as_u64()
    );
    let events = std::fs::read_to_string(dir.join("events.ndjson")).unwrap();
    let mut deltas = String::new();
    for row in events
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
    {
        if row["type"] == "text_delta" {
            deltas.push_str(row["text"].as_str().unwrap());
        }
    }
    assert_eq!(result["final_text"], deltas);
}

#[test]
#[ignore = "real installed agy; RHAND_LIVE=1"]
fn paid_agy_resume_run_preserves_native_cache_reads() {
    let env = live();
    let first = live_run(&env, &[], "Reply OK. No tools.");
    assert_acp(&env, &first);
    let id = first["run_id"].as_str().unwrap();
    let resumed = live_run(&env, &["--resume-run", id], "Reply OK again. No tools.");
    assert_acp(&env, &resumed);
    assert_eq!(resumed["native_session_id"], first["native_session_id"]);
    common::live_report(
        "agy/resume-run-cache",
        json!({
            "status":"succeeded",
            "first_run_id":first["run_id"],
            "first_cache_read_tokens":first["usage"]["cache_read_tokens"],
            "resumed_run_id":resumed["run_id"],
            "resumed_cache_read_tokens":resumed["usage"]["cache_read_tokens"]
        }),
    );
}

fn mailbox_send(env: &TestEnv, run: &str, mode: &str, text: &str) -> String {
    let out = env
        .rhand_live()
        .args(["send", run, text, "--mode", mode, "--json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let message: Value = serde_json::from_slice(&out.stdout).unwrap();
    message["id"].as_str().unwrap().into()
}

fn mailbox_wait(env: &TestEnv, run: &str) -> Value {
    let out = env
        .rhand_live()
        .args(["wait", run, "--timeout", "50", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    serde_json::from_slice(&out.stdout).unwrap()
}

fn json_lines(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn wait_for_fixture(env: &TestEnv, marker: &str) {
    let until = Instant::now() + Duration::from_secs(6);
    while !env.work.join(marker).exists() {
        assert!(Instant::now() < until, "fixture did not reach {marker}");
        std::thread::sleep(Duration::from_millis(15));
    }
}

const MAIL_TEST_SECRET: &str = "rhand-harmless-mail-credential-5347";

fn free_mailbox_fixture(
    env: &TestEnv,
    scenario: &str,
) -> (Value, Vec<Value>, Vec<Value>, String, Option<String>) {
    let bin = env.write("agy-replay", include_str!("common/agy_mailbox.py"));
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(env.work.join("scenario"), scenario).unwrap();
    let mut command = env.rhand_bare();
    command.env("RHAND_AGY_BIN", &bin).arg("run");
    if matches!(scenario, "secret" | "malformed-code") {
        command.args(["--env", &format!("GOOGLE_API_KEY={MAIL_TEST_SECRET}")]);
    }
    let out = command
        .args([
            "-H",
            "agy",
            "-m",
            "gemini-3.8-flash-low",
            "--perms",
            "yolo",
            "--mailbox",
            "--detach",
            "--timeout",
            "7",
            "--json",
            "initial",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let accepted: Value = serde_json::from_slice(&out.stdout).unwrap();
    let id = accepted["run_id"].as_str().unwrap();
    let _reaper = common::Reaper::new(id);
    wait_for_fixture(env, "initial-started");
    let a = mailbox_send(env, id, "queue", "A");
    std::fs::write(env.work.join("release"), "").unwrap();
    let b = if scenario == "exit" {
        None
    } else {
        wait_for_fixture(env, "A-started");
        let mode = if scenario == "restart" {
            "restart"
        } else {
            "steer"
        };
        let out = env
            .rhand_bare()
            .args([
                "send",
                id,
                "B",
                "--mode",
                mode,
                "--key",
                "fixture-B",
                "--json",
            ])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let sent: Value = serde_json::from_slice(&out.stdout).unwrap();
        Some(sent["id"].as_str().unwrap().to_owned())
    };
    let out = env
        .rhand_bare()
        .args(["wait", id, "--timeout", "10", "--json"])
        .output()
        .unwrap();
    let result: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{out:?}"));
    let run = run_dir(env, id);
    (
        result,
        json_lines(&run.join("mail.ndjson")),
        json_lines(&run.join("stdin.native")),
        a,
        b,
    )
}

fn final_mail<'a>(journal: &'a [Value], id: &str) -> &'a Value {
    journal
        .iter()
        .rev()
        .find(|r| r["op"] == "state" && r["id"] == id)
        .unwrap_or_else(|| panic!("missing mail state for {id}: {journal:?}"))
}

#[test]
fn free_agy_mailbox_restart_reconciles_cancelled_delivery() {
    let (result, journal, _, a, b) = free_mailbox_fixture(&TestEnv::new(), "restart");
    assert_eq!(
        final_mail(&journal, &a)["state"],
        "cancelled",
        "{journal:?}"
    );
    assert!(final_mail(&journal, &a)["evidence"]
        .as_str()
        .unwrap()
        .contains("stdout.native:"));
    assert_eq!(final_mail(&journal, &b.unwrap())["state"], "consumed");
    assert_eq!(result["status"], "failed", "{result}");
}

#[test]
fn free_agy_mailbox_clean_exit_rejects_unsent_queue() {
    let (result, journal, stdin, a, _) = free_mailbox_fixture(&TestEnv::new(), "exit");
    assert!(!stdin
        .iter()
        .any(|r| r["params"]["prompt"][0]["text"] == "A"));
    assert_eq!(final_mail(&journal, &a)["state"], "failed");
    assert_eq!(result["status"], "failed", "{result}");
    assert_eq!(result["failure"]["class"], "protocol_error");
    assert!(journal.iter().any(|r| r["op"] == "close"));
}

#[test]
fn free_agy_mailbox_displaced_refusal_is_terminal_and_closes() {
    let (result, journal, stdin, a, b) = free_mailbox_fixture(&TestEnv::new(), "displaced");
    assert_eq!(result["status"], "failed", "{result}");
    let refused = final_mail(&journal, &a);
    assert_eq!(refused["state"], "failed");
    let evidence = refused["evidence"].as_str().unwrap();
    assert!(
        evidence.contains("-32602") && evidence.contains("invalid prompt params"),
        "{evidence}"
    );
    assert_eq!(final_mail(&journal, &b.unwrap())["state"], "consumed");
    assert!(!journal.iter().any(|r| r["state"] == "rejected"));
    assert_eq!(
        stdin
            .iter()
            .filter(|r| r["params"]["prompt"][0]["text"] == "A")
            .count(),
        1
    );
    assert_eq!(journal.last().unwrap()["op"], "close");
}

#[test]
fn free_agy_mailbox_internal_error_is_unknown_with_native_evidence() {
    let (result, journal, _, _, b) = free_mailbox_fixture(&TestEnv::new(), "ambiguous");
    assert_eq!(result["status"], "failed", "{result}");
    let error = final_mail(&journal, &b.unwrap());
    assert_eq!(error["state"], "unknown", "{error}");
    let evidence = error["evidence"].as_str().unwrap();
    assert!(
        evidence.contains("-32603") && evidence.contains("tool backend disconnected"),
        "{evidence}"
    );
    assert!(!journal.iter().any(|r| r["state"] == "rejected"));
}

#[test]
fn free_agy_mailbox_rpc_credential_is_scrubbed_from_all_views() {
    let env = TestEnv::new();
    let (result, _, _, _, message) = free_mailbox_fixture(&env, "secret");
    let id = result["run_id"].as_str().unwrap();
    let run = run_dir(&env, id);
    for file in ["stdout.native", "mail.ndjson"] {
        let text = std::fs::read_to_string(run.join(file)).unwrap();
        assert!(
            text.contains("tool backend disconnected"),
            "{file} lost the error"
        );
        assert!(
            !text.contains(MAIL_TEST_SECRET),
            "{file} retained the credential"
        );
    }
    let out = env
        .rhand_bare()
        .args(["inbox", id, "--json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let view = String::from_utf8(out.stdout).unwrap();
    assert!(view.contains("tool backend disconnected"));
    assert!(!view.contains(MAIL_TEST_SECRET));

    let input = format!(
        "{}\n{}\n{}\n",
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"agy-mail-test","version":"1"}}}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"rhand_inbox","arguments":{"run_id":id}}}),
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"rhand_send","arguments":{"run_id":id,"text":"B","mode":"steer","key":"fixture-B"}}}),
    );
    let out = env
        .rhand_bare()
        .args(["mcp", "--max-perms", "yolo"])
        .write_stdin(input)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(!stdout.contains(MAIL_TEST_SECRET));
    let replies: Vec<Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    for rpc_id in [2, 3] {
        let reply = replies.iter().find(|row| row["id"] == rpc_id).unwrap();
        assert_eq!(reply["result"]["isError"], false, "{reply}");
        let content = &reply["result"]["structuredContent"];
        assert!(
            content.to_string().contains("tool backend disconnected"),
            "{content}"
        );
        assert!(
            content.to_string().contains(message.as_deref().unwrap()),
            "{content}"
        );
        if rpc_id == 3 {
            assert_eq!(content["duplicate"], true);
        }
    }
}

#[test]
fn free_agy_mailbox_malformed_rpc_code_is_omitted() {
    let env = TestEnv::new();
    let (result, _, _, _, _) = free_mailbox_fixture(&env, "malformed-code");
    assert_eq!(result["status"], "failed");
    let dir = run_dir(&env, result["run_id"].as_str().unwrap());
    for file in ["events.ndjson", "result.json"] {
        let text = std::fs::read_to_string(dir.join(file)).unwrap();
        assert!(
            text.contains("tool backend disconnected"),
            "{file} lost the error"
        );
        assert!(
            !text.contains(MAIL_TEST_SECRET),
            "{file} retained the malformed code"
        );
    }
    assert!(result["failure"]["native_code"].is_null());
}

fn legacy_rejected_agy_mailbox(env: &TestEnv) -> rhand_runtime::RunHandle {
    let run = rhand_runtime::RunStore::at(env.home.join("runs"))
        .create(&rhand_core::RunRequest {
            harness: "agy".into(),
            mailbox: true,
            ..Default::default()
        })
        .unwrap();
    let mut owner = std::process::Command::new("true").spawn().unwrap();
    let mut state = run.state().unwrap();
    state.state = rhand_runtime::Lifecycle::Running;
    state.pid = Some(owner.id());
    owner.wait().unwrap();
    run.write_state(&state).unwrap();

    // 98dc589 journals an internal error as the first, transient rejection.
    let at = rhand_core::now_rfc3339();
    let rpc = "rhand-mail:A";
    let records = [
        json!({"v":1,"at":at,"op":"open","transport":"agy-acp","steer":"supported","restart":"supported"}),
        json!({"v":1,"at":at,"op":"send","id":"A","to":"agent","from":{"invoker":"human"},"mode":"steer","text":"A"}),
        json!({"v":1,"at":at,"op":"reserve","id":"A","as":"steer"}),
        json!({"v":1,"at":at,"op":"state","id":"A","state":"sent","native_ref":rpc}),
        json!({"v":1,"at":at,"op":"state","id":"A","state":"rejected","evidence":"stdout.native:1 session/prompt rejected","native_ref":format!("rpc:{rpc}")}),
        json!({"v":1,"at":at,"op":"send","id":"B","to":"agent","from":{"invoker":"human"},"mode":"queue","text":"B"}),
    ];
    let journal = records.map(|record| record.to_string()).join("\n");
    std::fs::write(run.mail_path(), format!("{journal}\n")).unwrap();
    std::fs::write(
        run.stdin_native_path(),
        format!(
            "{}\n",
            json!({"jsonrpc":"2.0","id":rpc,"method":"session/prompt"})
        ),
    )
    .unwrap();
    std::fs::write(run.stdout_path(), format!("{}\n", json!({"jsonrpc":"2.0","id":rpc,"error":{"code":-32603,"message":"tool backend disconnected"}}))).unwrap();
    run
}

#[test]
fn free_agy_mailbox_recovers_legacy_rejected_internal_error() {
    let env = TestEnv::new();
    let run = legacy_rejected_agy_mailbox(&env);
    let out = env
        .rhand_bare()
        .args(["status", &run.run_id, "--json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_legacy_agy_mailbox_recovered(&run);
}

#[test]
fn free_agy_public_mailbox_recovery_requires_harness() {
    use rhand_core::Harness;
    let env = TestEnv::new();
    let run = legacy_rejected_agy_mailbox(&env);
    let original = std::fs::read(run.mail_path()).unwrap();
    let mut mailbox = rhand_runtime::mailbox::Mailbox::open(&run).unwrap();
    let agy = rhand_agy::Agy;
    let error = mailbox
        .recover(
            &|dir, line| agy.held_receipts(dir, line),
            "failed",
            "settled",
        )
        .expect_err("legacy API has no agy terminal-receipt decoder");
    assert!(error.to_string().contains("recover_for_harness"), "{error}");
    assert_eq!(std::fs::read(run.mail_path()).unwrap(), original);

    let recovered = mailbox
        .recover_for_harness(&agy, "failed", "settled")
        .unwrap();
    assert_eq!(recovered.unknown, ["A"]);
    assert_eq!(recovered.failed, ["B"]);
    assert!(recovered.closed_now);
    assert_legacy_agy_mailbox_recovered(&run);
}

fn assert_legacy_agy_mailbox_recovered(run: &rhand_runtime::RunHandle) {
    let journal = json_lines(&run.mail_path());
    let a = final_mail(&journal, "A");
    assert_eq!(a["state"], "unknown", "{journal:?}");
    assert!(a["evidence"].as_str().unwrap().contains("-32603"));
    assert_eq!(final_mail(&journal, "B")["state"], "failed");
    assert_eq!(journal.last().unwrap()["op"], "close");
}

fn mailbox_receipt(journal: &[Value], id: &str, delivered_as: &str, terminal_line: u64) {
    assert!(journal
        .iter()
        .any(|row| row["id"] == id && row["op"] == "reserve" && row["as"] == delivered_as));
    for state in ["sent", "delivered", "consumed"] {
        let entry = journal
            .iter()
            .find(|row| row["id"] == id && row["op"] == "state" && row["state"] == state)
            .unwrap_or_else(|| panic!("message {id} lacks {state}: {journal:?}"));
        if state != "sent" {
            assert!(
                entry["evidence"]
                    .as_str()
                    .unwrap()
                    .contains(&format!("stdout.native:{terminal_line}")),
                "{entry}"
            );
        }
    }
}

fn mailbox_native_turns(dir: &Path) -> (Vec<Value>, Vec<(Value, u64)>) {
    let prompts = json_lines(&dir.join("stdin.native"))
        .into_iter()
        .filter(|row| row["method"] == "session/prompt")
        .collect();
    let terminals = json_lines(&dir.join("stdout.native"))
        .into_iter()
        .enumerate()
        .filter(|(_, row)| row["result"]["stopReason"] == "end_turn")
        .map(|(i, row)| (row["id"].clone(), (i + 1) as u64))
        .collect();
    (prompts, terminals)
}

#[test]
#[ignore = "real installed agy; RHAND_LIVE=1"]
fn paid_agy_mailbox_queue_at_idle_keeps_context() {
    let mut env = live();
    env.dir.disable_cleanup(true);
    eprintln!("agy mailbox scratch: {}", env.dir.path().display());
    let accepted = live_run(
        &env,
        &["--mailbox", "--detach", "--timeout", "45"],
        "Remember the exact marker R32_CONTEXT_65Z. Reply READY. No tools.",
    );
    let run = accepted["run_id"].as_str().unwrap();
    let _reaper = common::Reaper::new(run);
    eprintln!("agy mailbox run: {run}");
    // Queue before idle because an empty idle mailbox closes immediately.
    let msg = mailbox_send(
        &env,
        run,
        "queue",
        "Reply with the earlier exact marker only. No tools.",
    );
    let result = mailbox_wait(&env, run);
    let dir = run_dir(&env, run);
    let (prompts, terminals) = mailbox_native_turns(&dir);
    let journal = json_lines(&dir.join("mail.ndjson"));
    assert_eq!(prompts.len(), 2);
    assert_eq!(terminals.len(), 2);
    assert_eq!(
        prompts[0]["params"]["sessionId"],
        prompts[1]["params"]["sessionId"]
    );
    assert_eq!(prompts[0]["id"], terminals[0].0);
    assert_eq!(prompts[1]["id"], terminals[1].0);
    mailbox_receipt(&journal, &msg, "turn", terminals[1].1);
    assert_eq!(result["tags"]["rhand_mailbox"], "agy-acp");
    assert!(
        result["final_text"]
            .as_str()
            .unwrap()
            .contains("R32_CONTEXT_65Z"),
        "{result}"
    );
    common::live_report(
        "agy/mailbox-queue",
        json!({"run_id":run,"status":result["status"],"messages":[msg],"terminals":terminals}),
    );
    env.dir.disable_cleanup(false);
}

#[test]
#[ignore = "real installed agy; RHAND_LIVE=1"]
fn paid_agy_mailbox_steer_waits_for_newest_terminal() {
    let mut env = live();
    env.dir.disable_cleanup(true);
    eprintln!("agy mailbox scratch: {}", env.dir.path().display());
    let accepted = live_run(
        &env,
        &["--mailbox", "--detach", "--timeout", "45"],
        "Reply READY. No tools.",
    );
    let run = accepted["run_id"].as_str().unwrap();
    let _reaper = common::Reaper::new(run);
    eprintln!("agy mailbox run: {run}");
    let queued = mailbox_send(
        &env,
        run,
        "queue",
        "Use your shell tool to run exactly sleep 6 first. After it finishes, reply SLEPT.",
    );
    let dir = run_dir(&env, run);
    let until = Instant::now() + Duration::from_secs(25);
    loop {
        let frames = std::fs::read_to_string(dir.join("stdout.native")).unwrap_or_default();
        if frames
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .any(|row| {
                let update = &row["params"]["update"];
                update["sessionUpdate"] == "tool_call"
                    && update["name"] == "run_command"
                    && update["rawInput"]["CommandLine"]
                        .as_str()
                        .is_some_and(|s| s.contains("sleep 6"))
            })
        {
            break;
        }
        assert!(
            Instant::now() < until && !dir.join("result.json").exists(),
            "run {run}: sleep tool never observed"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    let steered = mailbox_send(
        &env,
        run,
        "steer",
        "When ready, reply STEERED. No more tools.",
    );
    let result = mailbox_wait(&env, run);
    let (prompts, terminals) = mailbox_native_turns(&dir);
    let journal = json_lines(&dir.join("mail.ndjson"));
    assert_eq!(prompts.len(), 3);
    assert_eq!(terminals.len(), 3);
    for (prompt, (id, _)) in prompts.iter().zip(&terminals) {
        assert_eq!(
            prompt["params"]["sessionId"],
            prompts[0]["params"]["sessionId"]
        );
        assert_eq!(prompt["id"], *id);
    }
    mailbox_receipt(&journal, &queued, "turn", terminals[1].1);
    mailbox_receipt(&journal, &steered, "steer", terminals[2].1);
    let completion: Vec<u64> = json_lines(&dir.join("events.ndjson"))
        .into_iter()
        .filter(|row| row["type"] == "turn_completed")
        .map(|row| row["src"].as_u64().unwrap())
        .collect();
    assert_eq!(completion, [terminals[0].1, terminals[2].1]);
    assert_eq!(journal.iter().filter(|row| row["op"] == "close").count(), 1);
    common::live_report(
        "agy/mailbox-steer",
        json!({"run_id":run,"status":result["status"],"messages":[queued,steered],"terminals":terminals,"completions":completion}),
    );
    env.dir.disable_cleanup(false);
}

#[test]
#[ignore = "real installed agy; RHAND_LIVE=1"]
fn paid_agy_completion_resume_missing_and_strict_model() {
    let env = live();
    let first = live_run(
        &env,
        &[],
        "Remember marker ACP_SEED. Reply briefly without tools.",
    );
    assert_acp(&env, &first);
    common::live_report(
        "agy/completion",
        json!({"status":"succeeded","run_id":first["run_id"]}),
    );
    let sid = first["native_session_id"].as_str().unwrap();
    let resumed = live_run(
        &env,
        &["--resume", sid],
        "What marker did I ask you to remember? No tools.",
    );
    assert_acp(&env, &resumed);
    assert_eq!(resumed["native_session_id"], sid);
    common::live_report(
        "agy/resume",
        json!({"status":"succeeded","run_id":resumed["run_id"]}),
    );
    eprintln!(
        "semantic recall (not an assertion): {}",
        resumed["final_text"]
    );
    let out = env
        .rhand_live()
        .args([
            "run",
            "-m",
            "hydrogen",
            "-e",
            "low",
            "--perms",
            "yolo",
            "--resume",
            &missing_id(),
            "--json",
            "hi",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let failed: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(failed["failure"]["native_code"], "session_not_found");
    let out = env
        .rhand_live()
        .args([
            "run",
            "-m",
            "hydrogen",
            "-e",
            "low",
            "--perms",
            "yolo",
            "--strict-model",
            "--json",
            "hi",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let strict: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(strict["failure"]["class"], "model_mismatch");
    assert!(strict["model"]["served"].is_null());
}

#[test]
#[ignore = "real installed agy; RHAND_LIVE=1"]
fn paid_agy_stream_detach_and_fanout_use_acp() {
    let mut env = live();
    let out = env
        .rhand_live()
        .args([
            "run",
            "-m",
            "hydrogen",
            "-e",
            "low",
            "--perms",
            "yolo",
            "--stream",
            "Reply briefly, no tools.",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let rows: Vec<Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    assert!(rows.iter().any(|r| r["type"] == "turn_completed"));
    let detached = live_run(&env, &["--detach"], "Reply briefly, no tools.");
    let id = detached["run_id"].as_str().unwrap();
    let _reaper = common::Reaper::new(id);
    let out = env
        .rhand_live()
        .args(["wait", id, "--json"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_acp(&env, &result);
    env.with_config("[presets.acp]\nharness='agy'\nmodel='hydrogen'\neffort='low'\nperms='yolo'\n");
    let out = env
        .rhand_live()
        .args([
            "run",
            "-c",
            "acp",
            "-c",
            "acp",
            "--json",
            "Reply briefly, no tools.",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let results: Value = serde_json::from_slice(&out.stdout).unwrap();
    for result in results.as_array().unwrap() {
        assert_acp(&env, result);
    }
}

#[test]
#[ignore = "real installed agy; RHAND_LIVE=1"]
fn paid_agy_cancel_during_streaming_reaps_group() {
    let env = live();
    let start = live_run(
        &env,
        &["--detach"],
        "Count from 1 to 10000, one per line, no tools.",
    );
    let id = start["run_id"].as_str().unwrap();
    let _reaper = common::Reaper::new(id);
    let dir = run_dir(&env, id);
    let until = Instant::now() + Duration::from_secs(45);
    loop {
        if std::fs::read_to_string(dir.join("events.ndjson"))
            .unwrap_or_default()
            .contains("text_delta")
        {
            break;
        }
        assert!(Instant::now() < until, "no streamed text observed");
        assert!(
            !dir.join("result.json").exists(),
            "turn finished before cancellation probe"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    env.rhand_live().args(["cancel", id]).assert().success();
    let out = env
        .rhand_live()
        .args(["wait", id, "--json"])
        .output()
        .unwrap();
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["status"], "cancelled");
    assert!(
        common::procs_with_run_id(id).is_empty(),
        "owned processes survived cancellation"
    );
    common::live_report(
        "agy/stream-cancel",
        json!({"status":"cancelled","run_id":id,"verification":"stream_observed_no_survivors"}),
    );
}

#[test]
#[ignore = "real installed agy; RHAND_LIVE=1"]
fn paid_agy_mcp_completion_uses_acp() {
    let env = live();
    let input = format!(
        "{}\n{}\n",
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"acp-test","version":"1"}}}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"rhand_run","arguments":{"model":"hydrogen","effort":"low","perms":"yolo","prompt":"Reply briefly, no tools."}}})
    );
    let out = env
        .rhand_live()
        .args(["mcp", "--max-perms", "yolo"])
        .write_stdin(input)
        .output()
        .unwrap();
    let rows: Vec<Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    let reply = rows
        .iter()
        .find(|r| r["id"] == 2)
        .expect("MCP tool response");
    assert_ne!(reply["result"]["isError"], true, "{reply}");
    assert_acp(&env, &reply["result"]["structuredContent"]);
}

#[test]
#[ignore = "real installed agy tool effects and cancellation; RHAND_LIVE=1"]
fn paid_agy_yolo_child_effect_and_cancel_reaps_descendants() {
    let env = live();
    let pid_file = env.work.join("child.pid");
    let script = env.work.join("child.sh");
    std::fs::write(&script, format!("#!/bin/sh\nprintf '%s' \"$$\" > '{}'\nprintf ACP_CHILD_STARTED > '{}/effect'\nsleep 300 &\nwait\n", pid_file.display(), env.work.display())).unwrap();
    let start = live_run(&env, &["--detach"], &format!("Use your terminal tool to run exactly /bin/sh '{}'. Wait for it to finish. Do not start another command.", script.display()));
    let id = start["run_id"].as_str().unwrap();
    let _reaper = common::Reaper::new(id);
    let dir = run_dir(&env, id);
    let until = Instant::now() + Duration::from_secs(45);
    while !pid_file.exists() || !env.work.join("effect").exists() {
        if dir.join("result.json").exists() || Instant::now() >= until {
            env.rhand_live().args(["cancel", id]).output().unwrap();
            env.rhand_live()
                .args(["wait", id, "--json"])
                .output()
                .unwrap();
            // Paid tests assert mechanics, not obedience. Preserve missing tool-path evidence.
            common::live_report(
                "agy/child-cancel",
                json!({"status":"unverified","verification":"tool_path_unobserved","run_id":id}),
            );
            eprintln!("UNVERIFIED agy child cancellation: model did not execute the canary before the observation ended");
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let marker = common::Marker::wait(&env.work, "child.pid", Duration::from_secs(5));
    assert_eq!(
        std::fs::read_to_string(env.work.join("effect")).unwrap(),
        "ACP_CHILD_STARTED"
    );
    env.rhand_live().args(["cancel", id]).assert().success();
    let out = env
        .rhand_live()
        .args(["wait", id, "--json"])
        .output()
        .unwrap();
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["status"], "cancelled");
    common::assert_no_survivors(id, &marker, Duration::from_secs(10));
    common::live_report(
        "agy/child-cancel",
        json!({"status":"cancelled","verification":"tool_effect_and_no_survivors","run_id":id}),
    );
}
