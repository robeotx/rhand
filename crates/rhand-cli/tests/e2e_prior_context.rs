//! The real CLI reads settled receipts and the native-session index without calling a model.
mod common;

use common::{parse_json, TestEnv};
use rhand_core::{Billing, ContextObservation, RunRequest, RunResult, Status};
use rhand_runtime::{RunStore, SessionIndexEntry};
use serde_json::json;
use std::os::fd::FromRawFd;

const NATIVE: &str = "d17b604a-57ab-418f-a5cc-47f8d71122ae";

fn receipt(env: &TestEnv, input: u64, cost: f64, home: Option<&str>) -> String {
    let store = RunStore::at(env.home.join("runs"));
    let handle = store
        .create(&RunRequest {
            harness: "claude".into(),
            model: Some("haiku".into()),
            cwd: Some(env.work.clone()),
            ..Default::default()
        })
        .unwrap();
    let at = "2026-11-25T14:27:46.171Z";
    let result = RunResult {
        schema: "rhand.run_result/v1".into(),
        run_id: handle.run_id.clone(),
        status: Status::Succeeded,
        final_text: Some("OK".into()),
        structured_output: None,
        failure: None,
        harness: rhand_core::HarnessInfo {
            id: "claude".into(),
            ..Default::default()
        },
        model: Default::default(),
        effort: None,
        perms: Default::default(),
        persona: None,
        preset: None,
        route: rhand_core::RouteInfo {
            effective_billing: Billing::Subscription,
            ..Default::default()
        },
        resume_policy: None,
        native_session_id: Some(NATIVE.into()),
        native_session_path: None,
        evidence: None,
        invoker: None,
        parent_run_id: None,
        usage: rhand_core::Usage {
            cost_usd: Some(cost),
            cost_source: Some("native_estimate_not_billed".into()),
            ..Default::default()
        },
        context: Some(ContextObservation {
            thread_id: NATIVE.into(),
            turn_id: None,
            request_id: None,
            input_tokens: input,
            output_tokens: 0,
            cached_input_tokens: None,
            context_window: Some(1_000_000),
            source: "claude.assistant.message.usage+result.modelUsage.contextWindow".into(),
            observed_at: Some(at.into()),
            estimated: true,
            staleness: rhand_core::ContextStaleness::LastRequest,
        }),
        exit: Default::default(),
        started_at: at.into(),
        finished_at: at.into(),
        duration_ms: 1,
        run_dir: handle.dir.clone(),
        warnings: Vec::new(),
        tags: Default::default(),
    };
    handle.write_result(&result).unwrap();
    if let Some(home) = home {
        std::fs::write(
            handle.dir.join("resume-policy.json"),
            json!({"authority":{"native_home":env.path(home)}}).to_string(),
        )
        .unwrap();
    }
    store
        .index_session(&SessionIndexEntry {
            native_session_id: NATIVE.into(),
            harness: "claude".into(),
            run_id: handle.run_id.clone(),
        })
        .unwrap();
    handle.run_id
}

fn describe(env: &TestEnv, selector: &str, id: &str) -> String {
    let output = env
        .rhand_bare()
        .env("RHAND_CLAUDE_BIN", "/bin/true")
        .args(["describe", "-H", "claude", selector, id, "--timeout", "17"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let plan = parse_json(&output.stdout);
    assert_eq!(plan["request"]["timeout_secs"], 17);
    let stderr = String::from_utf8(output.stderr).unwrap();
    let lines: Vec<_> = stderr
        .lines()
        .filter(|line| line.starts_with("rhand: prior context"))
        .collect();
    assert_eq!(lines.len(), 1, "{stderr}");
    lines[0].to_owned()
}

#[test]
fn both_selectors_show_the_latest_verified_observation_even_with_an_explicit_timeout() {
    let env = TestEnv::new();
    let home = ".mock-native-homes/claude";
    // Minimal display fields from RCA §1's two receipts, with a synthetic session ID.
    let first = receipt(&env, 864_409, 23.094940300000005, Some(home));
    let out = env
        .rhand_bare()
        .args(["status", &first, "--brief"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(String::from_utf8(out.stdout)
        .unwrap()
        .contains("last input=864409/1000000 | reported session list-price estimate=$23.09"));
    let line = describe(&env, "--resume", NATIVE);
    assert!(line.contains("last input=864409/1000000 | age="), "{line}");
    assert!(
        line.ends_with("prior session list-price estimate=$23.09"),
        "{line}"
    );

    receipt(&env, 975_941, 28.620107300000008, Some(home));
    for (selector, id) in [("--resume", NATIVE), ("--resume-run", first.as_str())] {
        let line = describe(&env, selector, id);
        assert!(line.contains("last input=975941/1000000 | age="), "{line}");
        assert!(
            line.ends_with("prior session list-price estimate=$28.62"),
            "{line}"
        );
    }
}

#[test]
fn missing_foreign_and_ambiguous_receipts_do_not_supply_prior_context() {
    let env = TestEnv::new();
    let unavailable = "rhand: prior context unavailable | ";
    assert_eq!(
        describe(&env, "--resume", NATIVE),
        format!("{unavailable}no indexed run in this store for the native session (claude)")
    );
    let foreign = receipt(&env, 10, 5.0, Some("foreign-home"));
    let mismatch = format!("{unavailable}native home or session namespace differs (claude)");
    assert_eq!(describe(&env, "--resume", NATIVE), mismatch);
    assert_eq!(describe(&env, "--resume-run", &foreign), mismatch);

    let local = receipt(&env, 12, 2.0, Some(".mock-native-homes/claude"));
    assert!(describe(&env, "--resume", NATIVE).contains("last input=12/1000000"));
    receipt(&env, 15, 6.0, Some("foreign-home"));
    assert!(describe(&env, "--resume", NATIVE).contains("last input=12/1000000"));
    receipt(&env, 21, 9.0, None);
    let unverified =
        format!("{unavailable}prior run's native home or session namespace is unverified (claude)");
    assert_eq!(describe(&env, "--resume", NATIVE), unverified);
    assert_eq!(describe(&env, "--resume-run", &local), unverified);
}

#[test]
fn r52_describe_names_why_prior_context_cannot_verify_the_ceiling() {
    for (historical, reason, message) in [
        (
            false,
            "no_recorded_context",
            "prior run recorded no context (claude)",
        ),
        (
            true,
            "historical_only",
            "only historical context is available (claude)",
        ),
    ] {
        let mut env = TestEnv::new();
        env.with_config("[resume]\nmax_prior_input_tokens = 1\n");
        let older = receipt(&env, 200, 9.0, Some(".mock-native-homes/claude"));
        let id = receipt(&env, 10, 1.0, Some(".mock-native-homes/claude"));
        let handle = RunStore::at(env.home.join("runs")).open(&id).unwrap();
        let mut result = handle.result().unwrap().unwrap();
        if historical {
            result.context.as_mut().unwrap().staleness = rhand_core::ContextStaleness::Historical;
        } else {
            result.context = None;
        }
        handle.write_result(&result).unwrap();

        for (selector, source) in [
            ("--resume", NATIVE),
            ("--resume-run", &older),
            ("--resume-run", &id),
        ] {
            let output = env
                .rhand_bare()
                .env("RHAND_CLAUDE_BIN", "/bin/true")
                .args(["describe", "-H", "claude", selector, source, "continue"])
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            let stderr = String::from_utf8(output.stderr).unwrap();
            assert!(
                stderr.contains(&format!("rhand: prior context unavailable | {message}")),
                "{stderr}"
            );
            assert!(stderr.contains(&format!("rhand: context ceiling not checked | prior context unavailable | ceiling not verified | {message}")), "{stderr}");
            let plan = parse_json(&output.stdout);
            assert_eq!(plan["resume_context"]["reason"], reason, "{plan}");
            assert_eq!(plan["resume_context"]["harness"], "claude", "{plan}");
            assert_eq!(plan["resume_context"]["ceiling_verified"], false, "{plan}");
            assert!(
                !stderr.contains("last input=") && !stderr.contains("list-price"),
                "{stderr}"
            );
        }
    }
}

#[test]
#[ignore = "requires real Codex subscription; RHAND_LIVE=1"]
fn paid_r52_codex_exec_context() {
    common::require_live("paid_r52_codex_exec_context");
    let mut env = TestEnv::new();
    env.use_codex_live_cwd_in(&env.path("r52-codex-cwd"));
    let result = live_r52(
        &env,
        &[
            "-H",
            "codex",
            "-m",
            "luna",
            "-e",
            "low",
            "--no-mailbox",
            "--perms",
            "workspace-write",
            "--require-billing",
            "subscription",
            "Reply OK. No tools.",
            // Exercise exec settlement without this workstation's agent-session hooks.
            "--",
            "-c",
            "features.hooks=false",
        ],
    );
    let context = result
        .context
        .as_ref()
        .expect("correlated Codex rollout context");
    assert_eq!(context.source, "codex.rollout.token_usage");
    assert_eq!(context.staleness, rhand_core::ContextStaleness::LastRequest);
    let (stderr, plan) = live_r52_describe(&env, &result);
    assert!(
        stderr.contains(&format!(
            "prior context | last input={}",
            context.input_tokens
        )),
        "{stderr}"
    );
    assert!(plan["resume_context"].is_null(), "{plan}");
}

#[test]
#[ignore = "requires real agy login; RHAND_LIVE=1"]
fn paid_r52_agy_acp_context() {
    common::require_live("paid_r52_agy_acp_context");
    let mut env = TestEnv::new();
    env.with_config("[resume]\nmax_prior_input_tokens = 1\n[roles.r52]\nharness='agy'\nmodel='hydrogen'\neffort='low'\nperms='yolo'\ncontext_ceiling=10\nreserve_tokens=1\n");
    let result = live_r52(
        &env,
        &[
            "-m",
            "hydrogen",
            "-e",
            "low",
            "--perms",
            "yolo",
            "Reply OK. No tools.",
        ],
    );
    let context = result.context.as_ref().expect("scoped ACP usage_update");
    let raw = std::fs::read_to_string(result.run_dir.join("stdout.native")).unwrap();
    let last = raw
        .lines()
        .rev()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|row| {
            row["params"]["sessionId"].as_str() == result.native_session_id.as_deref()
                && row["params"]["update"]["sessionUpdate"] == "usage_update"
        })
        .expect("native usage_update");
    let update = &last["params"]["update"];
    assert_eq!(context.source, "agy.acp.usage_update");
    assert_eq!(Some(context.input_tokens), update["used"].as_u64());
    assert_eq!(context.context_window, update["size"].as_u64());
    let events = std::fs::read_to_string(result.run_dir.join("events.ndjson")).unwrap();
    let observation = events
        .lines()
        .rev()
        .map(|line| serde_json::from_str::<rhand_core::Event>(line).unwrap())
        .find(|event| matches!(event.kind, rhand_core::EventKind::ContextObserved { .. }))
        .expect("recorded context event");
    let native = common::native_line(
        &result.run_dir,
        observation.src.expect("native update line") as usize,
    );
    assert_eq!(parse_json(native.as_bytes()), last);
    let (stderr, _) = live_r52_describe(&env, &result);
    assert!(
        stderr.contains(&format!(
            "prior context | last input={}",
            context.input_tokens
        )),
        "{stderr}"
    );
    let output = env
        .rhand_live()
        .args(["run", "--resume-run", &result.run_id, "continue"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("resume_over_ceiling"),
        "{output:?}"
    );

    let output = env
        .rhand_live()
        .args([
            "describe",
            "--resume-run",
            &result.run_id,
            "--role",
            "r52",
            "continue",
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stderr}");
    assert!(
        stderr.contains(
            "ceiling not verified | effective native home or session namespace is unverified (agy)"
        ),
        "{stderr}"
    );
    let plan = parse_json(&output.stdout);
    assert_eq!(
        plan["resume_context"]["reason"], "evidence_home_unverified",
        "{plan}"
    );
}

#[test]
#[ignore = "requires real Muse subscription; RHAND_LIVE=1"]
fn paid_r52_muse_ceiling_unverifiable() {
    common::require_live("paid_r52_muse_ceiling_unverifiable");
    let mut env = TestEnv::new();
    env.with_config("[resume]\nmax_prior_input_tokens = 1\n");
    let result = live_r52(
        &env,
        &[
            "-H",
            "muse",
            "-m",
            "muse-spark-1.3",
            "-e",
            "minimal",
            "--route",
            "muse-subscription",
            "--require-billing",
            "subscription",
            "--perms",
            "read-only",
            "--allow-mcp",
            "--disable-sandbox",
            "Reply OK. No tools.",
            "--",
            "--disable-reminders",
            "--no-foreign-personal-context",
            "--max-model-steps",
            "1",
        ],
    );
    assert!(result.context.is_none());
    assert!(result.usage.input_tokens.is_some());
    let (stderr, plan) = live_r52_describe(&env, &result);
    assert!(
        stderr.contains("ceiling not verified | prior run recorded no context (muse)"),
        "{stderr}"
    );
    assert_eq!(
        plan["resume_context"]["reason"], "no_recorded_context",
        "{plan}"
    );
    assert_eq!(plan["resume_context"]["harness"], "muse", "{plan}");
    assert_eq!(plan["resume_context"]["ceiling_verified"], false, "{plan}");
}

fn live_r52(env: &TestEnv, args: &[&str]) -> RunResult {
    let output = env
        .rhand_live()
        .env_remove("MUSE_AUTH_PATH")
        .env_remove("MUSE_CUSTOM_HEADERS")
        .args(["run", "--json", "--timeout", "45"])
        .args(args)
        .output()
        .unwrap();
    let result = common::parse_result(&output.stdout);
    println!(
        "{} run {} context {:?}",
        result.harness.id, result.run_id, result.context
    );
    assert!(
        output.status.success(),
        "{:?}\n{}",
        result.failure,
        String::from_utf8_lossy(&output.stderr)
    );
    result
}

fn live_r52_describe(env: &TestEnv, result: &RunResult) -> (String, serde_json::Value) {
    let output = env
        .rhand_live()
        .env_remove("MUSE_AUTH_PATH")
        .env_remove("MUSE_CUSTOM_HEADERS")
        .args(["describe", "--resume-run", &result.run_id, "continue"])
        .output()
        .unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        output.status.success(),
        "{stderr}\n{}",
        String::from_utf8_lossy(&output.stdout)
    );
    (stderr, parse_json(&output.stdout))
}

fn terminal_stderr(env: &TestEnv, args: &[&str]) -> (std::process::Output, String) {
    use std::io::Read;
    let mut master = -1;
    let mut slave = -1;
    // SAFETY: openpty returns two owned descriptors on success.
    let rc = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
    let (mut master, slave) = unsafe {
        (
            std::fs::File::from_raw_fd(master),
            std::fs::File::from_raw_fd(slave),
        )
    };
    let output = std::process::Command::new(common::rhand_bin())
        .args(args)
        .env_clear()
        .env("RHAND_HOME", &env.home)
        .env("RHAND_NO_USER_CONFIG", "1")
        .current_dir(&env.work)
        .stderr(slave)
        .output()
        .unwrap();
    let mut stderr = Vec::new();
    // A Linux PTY returns EIO after its last slave closes.
    if let Err(error) = master.read_to_end(&mut stderr) {
        assert_eq!(error.raw_os_error(), Some(libc::EIO), "{error}");
    }
    (output, String::from_utf8(stderr).unwrap())
}

#[test]
fn settled_wait_keeps_its_json_bytes_and_prints_a_footer_only_on_terminal_stderr() {
    let env = TestEnv::new();
    let id = receipt(&env, 864_409, 23.09, None);
    let result = env.rhand_bare().args(["result", &id]).output().unwrap();
    assert!(result.status.success(), "{result:?}");
    for args in [vec!["wait", &id], vec!["wait", &id, "--json", "--mail"]] {
        let wait = env.rhand_bare().args(args).output().unwrap();
        assert!(wait.status.success(), "{wait:?}");
        assert_eq!(wait.stdout, result.stdout);
        assert!(wait.stderr.is_empty(), "{wait:?}");
    }
    let (wait, stderr) = terminal_stderr(&env, &["wait", &id, "--json"]);
    assert!(wait.status.success(), "{wait:?} {stderr}");
    assert_eq!(wait.stdout, result.stdout);
    assert!(
        stderr.contains("last input=864409/1000000 | reported session list-price estimate=$23.09"),
        "{stderr}"
    );

    let (cancel, stderr) = terminal_stderr(&env, &["cancel", &id, "--wait", "1"]);
    assert!(cancel.status.success(), "{cancel:?} {stderr}");
    assert_eq!(cancel.stdout, result.stdout);
    assert!(!stderr.contains("last input="), "{stderr}");
}
