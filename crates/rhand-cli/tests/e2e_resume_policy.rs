//! Resume reconstruction with the real CLI, persisted resolved requests and local files.
mod common;
use common::{parse_json, TestEnv};
use rhand_core::{Perms, RunRequest};

fn prior(env: &TestEnv) -> String {
    let request = RunRequest {
        harness: "claude".into(),
        model: Some("haiku".into()),
        effort: Some("low".into()),
        perms: Perms::ReadOnly,
        cwd: Some(env.work.clone()),
        preset: Some("leg".into()),
        timeout_secs: None,
        first_event_timeout_secs: Some(79),
        extra_args: vec!["--max-budget-usd".into(), "2".into()],
        ..RunRequest::default()
    };
    prior_with_request(env, &request)
}

fn prior_with_request(env: &TestEnv, request: &RunRequest) -> String {
    let handle = rhand_runtime::RunStore::at(env.home.join("runs"))
        .create(request)
        .unwrap();
    let mut state = handle.state().unwrap();
    state.native_session_id = Some("d17b604a-57ab-418f-a5cc-47f8d71122ae".into());
    handle.write_state(&state).unwrap();
    handle.run_id
}

#[test]
fn resume_preserves_resolved_policy_after_preset_changes_and_removal() {
    let mut env = TestEnv::new();
    let id = prior(&env);
    for config in ["[presets.leg]\nharness='claude'\nmodel='sonnet'\neffort='high'\nperms='yolo'\ntimeout_secs=1\nextra_args=['--max-turns','9']\n", ""] {
        env.with_config(config);
        let out = env.rhand_bare().env("RHAND_CLAUDE_BIN", "/bin/true")
            .args(["describe", "--resume-run", &id, "--json", "new prompt"]).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let plan = parse_json(&out.stdout);
        let request = &plan["request"];
        assert_eq!(request["model"], "haiku");
        assert_eq!(request["effort"], "low");
        assert_eq!(request["perms"], "read-only");
        assert!(request["timeout_secs"].is_null(), "{request}");
        assert_eq!(request["first_event_timeout_secs"], 79);
        assert_eq!(request["extra_args"], serde_json::json!(["--max-budget-usd", "2"]));
        assert_eq!(request["prompt"], "new prompt");
        assert!(!env.home.join("runs").join(&id).join("result.json").exists());
    }
}

#[test]
fn read_only_resume_revalidates_retained_arguments() {
    let env = TestEnv::new();
    let id = prior_with_request(
        &env,
        &RunRequest {
            harness: "claude".into(),
            perms: Perms::ReadOnly,
            cwd: Some(env.work.clone()),
            extra_args: vec!["--not-a-real-option".into()],
            ..RunRequest::default()
        },
    );
    let out = env
        .rhand_bare()
        .env("RHAND_CLAUDE_BIN", "/bin/false")
        .args(["describe", "--resume-run", &id, "--json", "new prompt"])
        .output()
        .unwrap();
    let plan = parse_json(&out.stdout);
    assert_eq!(out.status.code(), Some(2), "{plan}");
    assert_eq!(
        plan["request"]["extra_args"],
        serde_json::json!(["--not-a-real-option"])
    );
    assert_eq!(
        plan["checks"][0]["failure"]["native_code"], "read_only_args",
        "{plan}"
    );
    assert!(plan["command"].is_null(), "{plan}");
}

#[test]
fn resume_retains_muse_sandbox_opt_out_and_accepts_an_explicit_preset_reset() {
    let mut env = TestEnv::new();
    let request = RunRequest {
        harness: "muse".into(),
        disable_sandbox: true,
        provenance: [("disable_sandbox".into(), "cli".into())].into(),
        cwd: Some(env.work.clone()),
        ..Default::default()
    };
    let handle = rhand_runtime::RunStore::at(env.home.join("runs"))
        .create(&request)
        .unwrap();
    let mut state = handle.state().unwrap();
    state.native_session_id = Some("d17b604a-57ab-418f-a5cc-47f8d71122ae".into());
    handle.write_state(&state).unwrap();
    // /bin/false is a tripwire: retained-session refusal must precede any probe.
    let out = env
        .rhand_bare()
        .env("RHAND_MUSE_BIN", "/bin/false")
        .args(["describe", "--resume-run", &handle.run_id, "new prompt"])
        .output()
        .unwrap();
    let plan = parse_json(&out.stdout);
    assert_eq!(plan["request"]["disable_sandbox"], true);
    assert_eq!(
        plan["invocation"]["disable_sandbox"]["source"],
        format!("run:{}:cli", handle.run_id)
    );
    env.with_config("[presets.sandboxed]\nharness='muse'\ndisable_sandbox=false\n");
    let out = env
        .rhand_bare()
        .env("RHAND_MUSE_BIN", "/bin/false")
        .args([
            "describe",
            "--resume-run",
            &handle.run_id,
            "-c",
            "sandboxed",
            "new prompt",
        ])
        .output()
        .unwrap();
    let plan = parse_json(&out.stdout);
    assert_eq!(plan["invocation"]["disable_sandbox"]["value"], false);
    assert_eq!(
        plan["invocation"]["disable_sandbox"]["source"],
        "resume_override"
    );
    assert_eq!(
        plan["request"]["resume_policy"]["changes"]["disable_sandbox"]["before"],
        true
    );
    assert_eq!(
        plan["request"]["resume_policy"]["changes"]["disable_sandbox"]["after"],
        false
    );
}

#[test]
fn explicit_resume_overrides_have_structured_field_diffs() {
    let env = TestEnv::new();
    let id = prior(&env);
    let out = env
        .rhand_bare()
        .env("RHAND_CLAUDE_BIN", "/bin/true")
        .args([
            "describe",
            "--resume-run",
            &id,
            "-m",
            "sonnet",
            "--timeout",
            "17",
            "--json",
            "new prompt",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let plan = parse_json(&out.stdout);
    let changes = &plan["request"]["resume_policy"]["changes"];
    assert_eq!(changes["model"]["before"], "haiku");
    assert_eq!(changes["model"]["after"], "sonnet");
    assert_eq!(changes["timeout_secs"]["before"], "none");
    assert_eq!(changes["timeout_secs"]["after"], 17);
    assert!(String::from_utf8_lossy(&out.stderr).contains("timeout_secs"));
}

#[test]
fn redacted_request_env_is_never_replayed_and_current_values_must_be_supplied() {
    let env = TestEnv::new();
    let store = rhand_runtime::RunStore::at(env.home.join("runs"));
    let request = RunRequest {
        harness: "claude".into(),
        model: Some("haiku".into()),
        cwd: Some(env.work.clone()),
        env: [("APP_TOKEN".into(), "old-secret-do-not-replay".into())].into(),
        ..RunRequest::default()
    };
    let h = store.create(&request).unwrap();
    let mut state = h.state().unwrap();
    state.native_session_id = Some("d17b604a-57ab-418f-a5cc-47f8d71122ae".into());
    h.write_state(&state).unwrap();
    let denied = env
        .rhand_bare()
        .env("RHAND_CLAUDE_BIN", "/bin/true")
        .args(["describe", "--resume-run", &h.run_id, "new prompt"])
        .output()
        .unwrap();
    assert_eq!(denied.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&denied.stderr).contains("APP_TOKEN"));
    let restored = env
        .rhand_bare()
        .env("RHAND_CLAUDE_BIN", "/bin/true")
        .args([
            "describe",
            "--resume-run",
            &h.run_id,
            "--env",
            "APP_TOKEN=current-secret-value",
            "new prompt with <redacted> source",
        ])
        .output()
        .unwrap();
    assert!(restored.status.success(), "{restored:?}");
    let all = format!(
        "{}{}",
        String::from_utf8_lossy(&restored.stdout),
        String::from_utf8_lossy(&restored.stderr)
    );
    assert!(!all.contains("current-secret-value"));
    assert!(!all.contains("old-secret-do-not-replay"));
}

fn recorded_with_route(env: &TestEnv, config_text: &str) -> String {
    let config = rhand_config::Config::from_toml_str(config_text).unwrap();
    let mut registry = rhand_core::Registry::new();
    registry.register(std::sync::Arc::new(rhand_claude::Claude));
    let app = rhand_runtime::App::new(
        registry,
        config,
        rhand_runtime::RunStore::at(env.home.join("runs")),
    );
    let resolved = app
        .config
        .resolve(
            &rhand_config::Overrides {
                harness: Some("claude".into()),
                model: Some("haiku".into()),
                route: Some("r".into()),
                prompt: "old prompt".into(),
                cwd: Some(env.work.clone()),
                ..Default::default()
            },
            &app.registry,
        )
        .unwrap();
    // Prepare a retained invocation through App without launching any native writer.
    let handle = app.prepare_detached(&resolved.request).unwrap();
    let mut state = handle.state().unwrap();
    state.native_session_id = Some("d17b604a-57ab-418f-a5cc-47f8d71122ae".into());
    handle.write_state(&state).unwrap();
    handle.run_id
}

#[test]
fn changed_routes_refuse_until_explicitly_selected_and_secrets_are_reacquired() {
    let mut env = TestEnv::new();
    let old = "[routes.r]\nharness='claude'\nbilling='coding_plan'\n[ routes.r.env ]\nANTHROPIC_BASE_URL='https://old.example.test'\nANTHROPIC_AUTH_TOKEN='named-secret-value'\n";
    let id = recorded_with_route(&env, old);
    env.with_config(old);
    let inherited = env
        .rhand_bare()
        .env("RHAND_CLAUDE_BIN", "/bin/true")
        .args(["describe", "--resume-run", &id, "new prompt"])
        .output()
        .unwrap();
    assert!(inherited.status.success(), "{inherited:?}");
    assert!(!String::from_utf8_lossy(&inherited.stdout).contains("named-secret-value"));
    env.with_config(&old.replace("old.example.test", "new.example.test"));
    let denied = env
        .rhand_bare()
        .env("RHAND_CLAUDE_BIN", "/bin/true")
        .args(["describe", "--resume-run", &id, "new prompt"])
        .output()
        .unwrap();
    assert_eq!(denied.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&denied.stderr).contains("route 'r' changed"));
    let accepted = env
        .rhand_bare()
        .env("RHAND_CLAUDE_BIN", "/bin/true")
        .args([
            "describe",
            "--resume-run",
            &id,
            "--route",
            "r",
            "new prompt",
        ])
        .output()
        .unwrap();
    assert!(accepted.status.success(), "{accepted:?}");
    assert!(
        parse_json(&accepted.stdout)["request"]["resume_policy"]["changes"]["route"].is_object()
    );
    let extra = "\n[models.remote]\nharness='claude'\nid='haiku'\nroute='s'\n[presets.remote-leg]\nmodel='remote'\n[routes.s]\nharness='claude'\nbilling='api_credits'\n";
    env.with_config(&format!("{old}{extra}"));
    let bound = env
        .rhand_bare()
        .env("RHAND_CLAUDE_BIN", "/bin/true")
        .args([
            "describe",
            "--resume-run",
            &id,
            "-c",
            "remote-leg",
            "continue",
        ])
        .output()
        .unwrap();
    assert!(bound.status.success(), "{bound:?}");
    assert_eq!(parse_json(&bound.stdout)["request"]["route"]["name"], "s");
}

#[test]
fn native_authority_changes_are_visible_without_creating_or_settling_runs() {
    let mut env = TestEnv::new();
    let native = env.path("native-home");
    std::fs::create_dir(&native).unwrap();
    let config = format!(
        "[routes.r]\nharness='claude'\n[ routes.r.env ]\nCLAUDE_CONFIG_DIR='{}'\n",
        native.display()
    );
    let id = recorded_with_route(&env, &config);
    env.with_config(&config);
    std::fs::write(
        native.join("settings.json"),
        "{\"permissions\":{\"defaultMode\":\"plan\"}}",
    )
    .unwrap();
    let out = env
        .rhand_bare()
        .env("RHAND_CLAUDE_BIN", "/bin/true")
        .args(["describe", "--resume-run", &id, "continue"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let plan = parse_json(&out.stdout);
    let authority = &plan["request"]["resume_policy"]["changes"]["native_authority"];
    let key = format!("config:{}", native.join("settings.json").display());
    assert_eq!(authority["before"][&key], "absent");
    assert_ne!(authority["after"][&key], "absent");
    assert_eq!(std::fs::read_dir(env.home.join("runs")).unwrap().count(), 1);
    assert!(!env.home.join("runs").join(&id).join("result.json").exists());
}

#[test]
fn unreadable_native_settings_do_not_block_fresh_attached_or_detached_runs() {
    for detached in [false, true] {
        let env = TestEnv::new();
        std::fs::write(env.work.join(".claude"), "a file, not a directory").unwrap();
        let mut command = env.rhand_bare();
        command
            .env("RHAND_CLAUDE_BIN", "/bin/true")
            .args(["run", "-H", "claude", "--json"]);
        if detached {
            command.arg("--detach");
        }
        let out = command.arg("fresh").output().unwrap();
        assert!(!out.stdout.is_empty(), "fresh run was blocked: {out:?}");
        let launched = parse_json(&out.stdout);
        let id = launched["run_id"].as_str().unwrap();
        let handle = rhand_runtime::RunStore::at(env.home.join("runs"))
            .open(id)
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let result = loop {
            if let Some(result) = handle.result().unwrap() {
                break result;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "run {id} never settled"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        assert!(
            handle.dir.join("stdout.native").exists(),
            "native was never launched"
        );
        assert_eq!(
            handle.state().unwrap().state,
            rhand_runtime::Lifecycle::Settled
        );
        assert!(
            result.warnings.iter().any(|w| w.contains("provenance gap")),
            "{result:?}"
        );
        let snapshot: serde_json::Value =
            serde_json::from_slice(&std::fs::read(handle.dir.join("resume-policy.json")).unwrap())
                .unwrap();
        let key = format!(
            "config:{}",
            env.work.join(".claude/settings.json").display()
        );
        assert_eq!(snapshot["authority"][key], "unreadable:NotADirectory");
    }
}

#[test]
fn source_preset_definition_drift_is_informational_and_keeps_retained_policy() {
    let mut env = TestEnv::new();
    let old = "[presets.leg]\nharness='claude'\nmodel='haiku'\nperms='read-only'\n";
    let config = rhand_config::Config::from_toml_str(old).unwrap();
    let mut registry = rhand_core::Registry::new();
    registry.register(std::sync::Arc::new(rhand_claude::Claude));
    let app = rhand_runtime::App::new(
        registry,
        config,
        rhand_runtime::RunStore::at(env.home.join("runs")),
    );
    let resolved = app
        .config
        .resolve(
            &rhand_config::Overrides {
                preset: Some("leg".into()),
                cwd: Some(env.work.clone()),
                prompt: "old".into(),
                ..Default::default()
            },
            &app.registry,
        )
        .unwrap();
    let handle = app.prepare_detached(&resolved.request).unwrap();
    let mut state = handle.state().unwrap();
    state.native_session_id = Some("d17b604a-57ab-418f-a5cc-47f8d71122ae".into());
    handle.write_state(&state).unwrap();
    for (config, changed) in [
        (old.to_string(), false),
        (old.replace("read-only", "yolo"), true),
        (String::new(), true),
    ] {
        env.with_config(&config);
        let out = env
            .rhand_bare()
            .env("RHAND_CLAUDE_BIN", "/bin/true")
            .args(["describe", "--resume-run", &handle.run_id, "continue"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let plan = parse_json(&out.stdout);
        assert_eq!(plan["request"]["model"], "haiku");
        assert_eq!(plan["request"]["perms"], "read-only");
        let drift = &plan["request"]["resume_policy"]["changes"]["source_preset_changed"];
        assert_eq!(drift.is_object(), changed, "{plan}");
        if changed {
            assert_ne!(drift["before"], drift["after"]);
        }
    }
}

#[test]
fn unreadable_retained_snapshot_reports_gap_and_keeps_nonsecret_policy() {
    let env = TestEnv::new();
    let id = prior(&env);
    std::fs::create_dir(env.home.join("runs").join(&id).join("resume-policy.json")).unwrap();
    let out = env
        .rhand_bare()
        .env("RHAND_CLAUDE_BIN", "/bin/true")
        .args(["describe", "--resume-run", &id, "continue"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let plan = parse_json(&out.stdout);
    assert_eq!(plan["request"]["model"], "haiku");
    assert_eq!(plan["request"]["perms"], "read-only");
    assert_eq!(
        plan["request"]["resume_policy"]["changes"]["native_authority"]["before"],
        "unverified_legacy"
    );
    assert!(
        plan["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w.as_str().unwrap().contains("provenance gap")),
        "{plan}"
    );
}

fn rpc(
    env: &TestEnv,
    ceiling: &str,
    tool: &str,
    arguments: serde_json::Value,
) -> serde_json::Value {
    let input = format!(
        "{}\n{}\n",
        serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"r04","version":"1"}}}),
        serde_json::json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":tool,"arguments":arguments}})
    );
    let out = env
        .rhand_bare()
        .env("RHAND_CLAUDE_BIN", "/bin/true")
        .env("RHAND_CODEX_BIN", "/bin/true")
        .args(["mcp", "--max-perms", ceiling])
        .write_stdin(input)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|s| serde_json::from_str::<serde_json::Value>(s).unwrap())
        .find(|v| v["id"] == 2)
        .unwrap()["result"]
        .clone()
}

#[test]
fn mcp_resume_uses_the_same_policy_and_current_ceiling() {
    let env = TestEnv::new();
    let id = prior(&env);
    let preview = rpc(
        &env,
        "yolo",
        "rhand_describe",
        serde_json::json!({"resume_run":id,"prompt":"continue"}),
    );
    assert_eq!(preview["structuredContent"]["request"]["model"], "haiku");
    assert!(preview["structuredContent"]["request"]["timeout_secs"].is_null());
    let denied = rpc(
        &env,
        "read-only",
        "rhand_start",
        serde_json::json!({"resume_run":id,"perms":"yolo","prompt":"continue"}),
    );
    assert_eq!(denied["isError"], true, "{denied}");
    assert_eq!(std::fs::read_dir(env.home.join("runs")).unwrap().count(), 1);
}

#[test]
fn mcp_resume_preview_explains_how_to_clear_retained_mcp_opt_in() {
    let env = TestEnv::new();
    let id = prior_with_request(
        &env,
        &RunRequest {
            harness: "claude".into(),
            perms: Perms::ReadOnly,
            allow_mcp: true,
            cwd: Some(env.work.clone()),
            ..Default::default()
        },
    );
    let mut args = serde_json::json!({"resume_run":id,"prompt":"continue"});
    let denied = rpc(&env, "workspace-write", "rhand_describe", args.clone());
    assert_eq!(denied["isError"], true, "{denied}");
    assert!(
        denied["structuredContent"]["error"]
            .as_str()
            .unwrap()
            .contains("Remove allow_mcp (when resuming a run that had it, set allow_mcp: false)"),
        "{denied}"
    );

    args["allow_mcp"] = serde_json::json!(false);
    let allowed = rpc(&env, "workspace-write", "rhand_describe", args);
    assert_eq!(allowed["isError"], false, "{allowed}");
    assert_eq!(
        allowed["structuredContent"]["admission"], "allowed",
        "{allowed}"
    );
    assert_eq!(
        allowed["structuredContent"]["request"]["resume_policy"]["changes"]["allow_mcp"]["after"],
        false
    );
    assert_eq!(std::fs::read_dir(env.home.join("runs")).unwrap().count(), 1);
}

#[test]
fn source_identity_is_passive_and_conflicting_or_empty_resumes_refuse() {
    let env = TestEnv::new();
    let id = prior(&env);
    let source = env.home.join("runs").join(&id);
    let request_file = source.join("request.json");
    let mut request: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&request_file).unwrap()).unwrap();
    request["cwd"] = serde_json::json!("old-relative-cwd");
    std::fs::write(&request_file, serde_json::to_vec(&request).unwrap()).unwrap();
    // A valid persisted identity should not need to inspect a malformed native event tail.
    std::fs::write(source.join("events.ndjson"), "{incomplete\n").unwrap();
    let state_before = std::fs::read(source.join("state.json")).unwrap();
    let preview = env
        .rhand_bare()
        .env("RHAND_CLAUDE_BIN", "/bin/true")
        .args(["describe", "--resume-run", &id, "continue"])
        .output()
        .unwrap();
    assert!(preview.status.success(), "{preview:?}");
    assert_eq!(
        parse_json(&preview.stdout)["request"]["cwd"],
        serde_json::json!(env.work)
    );
    assert_eq!(
        std::fs::read(source.join("state.json")).unwrap(),
        state_before
    );
    for args in [
        vec!["describe", "--resume-run", "  ", "continue"],
        vec![
            "describe",
            "--resume-run",
            &id,
            "--resume",
            "native",
            "continue",
        ],
        vec![
            "describe",
            "--resume-run",
            &id,
            "-c",
            "codex-mini",
            "continue",
        ],
        vec![
            "describe",
            "--resume-run",
            &id,
            "-c",
            "haiku-fast",
            "-c",
            "sonnet",
            "continue",
        ],
    ] {
        let denied = env.rhand_bare().args(args).output().unwrap();
        assert_eq!(denied.status.code(), Some(2), "{denied:?}");
    }
}

#[test]
fn changed_persona_requires_explicit_selection() {
    let mut env = TestEnv::new();
    let directory = env.path("personas");
    std::fs::create_dir(&directory).unwrap();
    let source = directory.join("reviewer.md");
    std::fs::write(&source, "Original reviewer instructions.").unwrap();
    let config = format!("persona_dirs=['{}']\n", directory.display());
    env.with_config(&config);
    let request = RunRequest {
        harness: "claude".into(),
        model: Some("haiku".into()),
        cwd: Some(env.work.clone()),
        persona: Some(
            rhand_config::Config::from_toml_str(&config)
                .unwrap()
                .persona("reviewer")
                .unwrap(),
        ),
        ..RunRequest::default()
    };
    let handle = rhand_runtime::RunStore::at(env.home.join("runs"))
        .create(&request)
        .unwrap();
    let mut state = handle.state().unwrap();
    state.native_session_id = Some("d17b604a-57ab-418f-a5cc-47f8d71122ae".into());
    handle.write_state(&state).unwrap();
    std::fs::write(&source, "Current reviewer instructions.").unwrap();
    let denied = env
        .rhand_bare()
        .env("RHAND_CLAUDE_BIN", "/bin/true")
        .args(["describe", "--resume-run", &handle.run_id, "continue"])
        .output()
        .unwrap();
    assert_eq!(denied.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&denied.stderr).contains("persona 'reviewer' changed"));
    let accepted = env
        .rhand_bare()
        .env("RHAND_CLAUDE_BIN", "/bin/true")
        .args([
            "describe",
            "--resume-run",
            &handle.run_id,
            "--persona",
            "reviewer",
            "continue",
        ])
        .output()
        .unwrap();
    assert!(accepted.status.success(), "{accepted:?}");
    assert!(
        parse_json(&accepted.stdout)["request"]["resume_policy"]["changes"]["persona"].is_object()
    );
    let mcp = rpc(
        &env,
        "yolo",
        "rhand_describe",
        serde_json::json!({
            "resume_run":handle.run_id,"persona":"reviewer","prompt":"continue"
        }),
    );
    let text = mcp.to_string();
    assert!(
        !text.contains("Original reviewer instructions."),
        "old persona body leaked: {text}"
    );
    assert!(
        !text.contains("Current reviewer instructions."),
        "current persona body leaked: {text}"
    );
    assert!(
        mcp["structuredContent"]["request"]["resume_policy"]["changes"]["persona"]["before"]
            ["system_prompt"]["sha256"]
            .is_string()
    );
}

#[test]
fn mailbox_can_be_explicitly_disabled_on_continuation() {
    let env = TestEnv::new();
    let request = RunRequest {
        harness: "claude".into(),
        model: Some("haiku".into()),
        cwd: Some(env.work.clone()),
        mailbox: true,
        ..Default::default()
    };
    let handle = rhand_runtime::RunStore::at(env.home.join("runs"))
        .create(&request)
        .unwrap();
    let mut state = handle.state().unwrap();
    state.native_session_id = Some("d17b604a-57ab-418f-a5cc-47f8d71122ae".into());
    handle.write_state(&state).unwrap();
    let out = env
        .rhand_bare()
        .env("RHAND_CLAUDE_BIN", "/bin/true")
        .args([
            "describe",
            "--resume-run",
            &handle.run_id,
            "--no-mailbox",
            "continue",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let plan = parse_json(&out.stdout);
    assert!(!plan["request"]["mailbox"].as_bool().unwrap_or(false));
    assert_eq!(
        plan["request"]["resume_policy"]["changes"]["mailbox"]["before"],
        true
    );
    assert_eq!(
        plan["request"]["resume_policy"]["changes"]["mailbox"]["after"],
        false
    );
    let rpc = rpc(
        &env,
        "yolo",
        "rhand_describe",
        serde_json::json!({"resume_run":handle.run_id,"mailbox":false}),
    );
    assert!(
        !rpc["structuredContent"]["request"]["mailbox"]
            .as_bool()
            .unwrap_or(false),
        "{rpc}"
    );
}

#[test]
fn resumed_plan_and_diffs_use_whole_plan_credential_redaction() {
    let mut env = TestEnv::new();
    let id = prior(&env);
    let secret = "ghp_TESTWHOLEPLAN1234567890ABCDEF";
    env.with_config(&format!("[routes.secret]\nharness='claude'\nenv={{GITHUB_TOKEN='{secret}'}}\n[presets.secret]\nmodel='{secret}'\nroute='secret'\nextra_args=['--system-prompt','{secret}']\n"));
    let cli = env
        .rhand_bare()
        .env("RHAND_CLAUDE_BIN", "/bin/true")
        .args(["describe", "--resume-run", &id, "-c", "secret", "continue"])
        .output()
        .unwrap();
    assert!(cli.status.success(), "{cli:?}");
    let plan = parse_json(&cli.stdout);
    assert_ne!(
        plan["request"]["resume_policy"]["changes"]["model"]["after"],
        secret
    );
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&cli.stdout),
        String::from_utf8_lossy(&cli.stderr)
    );
    assert!(
        !text.contains(secret),
        "credential leaked through CLI plan/diff"
    );
    let mcp = rpc(
        &env,
        "yolo",
        "rhand_describe",
        serde_json::json!({"resume_run":id,"preset":"secret","prompt":"continue"}),
    );
    assert_eq!(mcp["isError"], false, "{mcp}");
    assert!(
        !mcp.to_string().contains(secret),
        "credential leaked through MCP plan/diff"
    );
}

#[test]
fn resumed_codex_rechecks_exec_billing_and_missing_binary_precedence() {
    let env = TestEnv::new();
    env.write(
        ".mock-native-homes/codex/auth.json",
        r#"{"auth_mode":"apikey"}"#,
    );
    let req = RunRequest {
        harness: "codex".into(),
        model: Some("gpt-6-mini".into()),
        cwd: Some(env.work.clone()),
        perms: Perms::WorkspaceWrite,
        require_billing: Some(rhand_core::Billing::Subscription),
        ..Default::default()
    };
    let h = rhand_runtime::RunStore::at(env.home.join("runs"))
        .create(&req)
        .unwrap();
    let mut state = h.state().unwrap();
    state.native_session_id = Some("d17b604a-57ab-418f-a5cc-47f8d71122ae".into());
    h.write_state(&state).unwrap();
    for (binary, class) in [
        (std::path::PathBuf::from("/bin/true"), "billing_mismatch"),
        (env.path("missing-native"), "harness_missing"),
    ] {
        let preview = env
            .rhand_bare()
            .env("RHAND_CODEX_BIN", &binary)
            .args(["describe", "--resume-run", &h.run_id, "continue"])
            .output()
            .unwrap();
        let plan = parse_json(&preview.stdout);
        assert_eq!(plan["admission"], "refused", "{plan}");
        assert!(
            plan["checks"].as_array().unwrap().iter().any(
                |c| c["name"] == "adapter_preflight" && c["failure"]["native_code"] == "apikey"
            ),
            "{plan}"
        );
        let run = env
            .rhand_bare()
            .env("RHAND_CODEX_BIN", &binary)
            .args(["run", "--json", "--resume-run", &h.run_id, "continue"])
            .output()
            .unwrap();
        assert_eq!(
            parse_json(&run.stdout)["failure"]["class"],
            class,
            "{run:?}"
        );
    }
    let mcp = rpc(
        &env,
        "yolo",
        "rhand_describe",
        serde_json::json!({"resume_run":h.run_id,"prompt":"continue"}),
    );
    assert_eq!(mcp["structuredContent"]["admission"], "refused", "{mcp}");
    assert!(mcp.to_string().contains("apikey"), "{mcp}");
}

#[test]
fn resume_retains_and_overrides_context_budget_with_fresh_observations() {
    use std::os::unix::fs::PermissionsExt;
    let env = TestEnv::new();
    // A provider cannot deterministically cross a chosen threshold. Real processes replay
    // native frames through the actual adapter, supervisor, admission and retained request.
    let native = env.write("context-native", r#"#!/usr/bin/python3
import json,sys
if '--version' in sys.argv:
    print('codex-cli 0.167.0')
    sys.exit(0)
resumed=False
session='d17b604a-57ab-418f-a5cc-47f8d71122ae'
def emit(v):
    print(json.dumps(v),flush=True)
for line in sys.stdin:
    v=json.loads(line)
    method=v.get('method')
    if method=='initialize':
        emit({'id':v['id'],'result':{}})
    elif method in ['thread/start','thread/resume']:
        resumed=method=='thread/resume'
        emit({'id':v['id'],'result':{'thread':{'id':session}}})
    elif method=='turn/start':
        emit({'id':v['id'],'result':{'turn':{'id':'turn'}}})
        emit({'method':'item/agentMessage/delta','params':{'threadId':session,'turnId':'turn','delta':'current partial answer'}})
        emit({'method':'thread/tokenUsage/updated','params':{'threadId':session,'turnId':'turn','tokenUsage':{'last':{'inputTokens':15000 if resumed else 13940,'outputTokens':5,'cachedInputTokens':8064},'modelContextWindow':258400}}})
    elif method=='turn/interrupt':
        emit({'id':v['id'],'error':{'code':-32000,'message':'interrupt refused'}})
"#);
    std::fs::set_permissions(&native, std::fs::Permissions::from_mode(0o700)).unwrap();
    let home = env.path("context-home");
    std::fs::create_dir(&home).unwrap();
    std::fs::write(home.join("auth.json"), r#"{"auth_mode":"chatgpt"}"#).unwrap();
    let run = |extra: &[&str]| {
        let out = env
            .rhand_bare()
            .env("RHAND_CODEX_BIN", &native)
            .env("CODEX_HOME", &home)
            .args(["run", "--perms", "yolo", "--json", "--timeout", "15"])
            .args(extra)
            .arg("continue")
            .output()
            .unwrap();
        let result = parse_json(&out.stdout);
        assert_eq!(
            result["failure"]["native_code"], "context_budget_exceeded",
            "{out:?}"
        );
        assert_eq!(result["context"]["staleness"], "last_request");
        assert_eq!(result["final_text"], "current partial answer");
        result
    };
    let fresh = run(&[
        "-H",
        "codex",
        "--mailbox",
        "--context-max-input",
        "100",
        "--context-enforcement",
        "reactive_interrupt",
    ]);
    assert_eq!(fresh["context"]["input_tokens"], 13940);
    let id = fresh["run_id"].as_str().unwrap();
    let resumed = run(&["--resume-run", id]);
    assert_eq!(
        resumed["context"]["input_tokens"], 15000,
        "source observation was replayed"
    );
    let saved: serde_json::Value = serde_json::from_slice(
        &std::fs::read(
            std::path::Path::new(resumed["run_dir"].as_str().unwrap()).join("request.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        saved["context_budget"],
        serde_json::json!({"max_input_tokens":100,"enforcement":"reactive_interrupt"})
    );
    assert_eq!(saved["mailbox"], true);
    let no_mailbox = env
        .rhand_bare()
        .env("RHAND_CODEX_BIN", &native)
        .env("CODEX_HOME", &home)
        .args([
            "describe",
            "--resume-run",
            id,
            "--no-mailbox",
            "--json",
            "continue",
        ])
        .output()
        .unwrap();
    let disabled = parse_json(&no_mailbox.stdout);
    assert_eq!(disabled["admission"], "refused", "{disabled}");
    assert_eq!(
        disabled["request"]["context_budget"]["max_input_tokens"],
        100
    );
    let changed = run(&[
        "--resume-run",
        id,
        "--context-max-input",
        "50",
        "--context-enforcement",
        "reactive_interrupt",
    ]);
    let diff = &changed["resume_policy"]["changes"]["context_budget"];
    assert_eq!(diff["before"]["max_input_tokens"], 100);
    assert_eq!(diff["after"]["max_input_tokens"], 50);
    let refused = env
        .rhand_bare()
        .env("RHAND_CODEX_BIN", &native)
        .env("CODEX_HOME", &home)
        .args([
            "describe",
            "--resume-run",
            id,
            "--context-max-input",
            "50",
            "--context-enforcement",
            "request_gate",
            "--json",
            "continue",
        ])
        .output()
        .unwrap();
    let plan = parse_json(&refused.stdout);
    assert_eq!(plan["admission"], "refused", "{plan}");
    assert!(plan["checks"]
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c["name"] == "context_budget" && c["status"] == "refused"));
}
