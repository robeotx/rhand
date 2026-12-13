//! Shared preview/admission through real CLI and MCP processes and real files.
mod common;

use common::TestEnv;
use serde_json::{json, Value};
use std::os::unix::fs::PermissionsExt;

fn command(env: &TestEnv) -> assert_cmd::Command {
    let mut cmd = env.rhand_bare();
    let native = env.path("native");
    if native.exists() {
        for harness in ["CLAUDE", "CODEX", "AGY", "MUSE", "CURSOR"] {
            cmd.env(format!("RHAND_{harness}_BIN"), &native);
        }
    }
    cmd
}

fn rpc(env: &TestEnv, tool: &str, arguments: Value) -> Value {
    rpc_with_ceiling(env, tool, arguments, "yolo")
}

fn rpc_with_ceiling(env: &TestEnv, tool: &str, arguments: Value, ceiling: &str) -> Value {
    let input = format!(
        "{}\n{}\n",
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"admission-test","version":"1"}}}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":tool,"arguments":arguments}})
    );
    let out = command(env)
        .args(["mcp", "--max-perms", ceiling])
        .write_stdin(input)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|reply| reply["id"] == 2)
        .expect("RPC reply")["result"]
        .clone()
}

#[test]
fn api_server_tool_models_are_refused_before_launch() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut env = TestEnv::new();
    env.with_config(&format!(
        "[routes.openrouter]\nharness = 'api'\nbilling = 'payg'\n[routes.openrouter.env]\nRHAND_API_BASE_URL = 'http://{}/api/v1'\nRHAND_API_KEY = '${{OPENROUTER_API_KEY}}'\nRHAND_API_WIRE = 'openai'\n",
        listener.local_addr().unwrap()
    ));
    for model in [
        "openai/gpt-6.1-sol:online",
        "openai/x:online:nitro",
        "openai/x@preset/y",
        "openai/x:ONLINE",
        "openai/x:online ",
        " @preset/x",
        "@preset/x",
    ] {
        for (describe, exit) in [(true, 2), (false, 1)] {
            let out = command(&env)
                .env("OPENROUTER_API_KEY", "dummy-local-key")
                .arg("call")
                .args(describe.then_some("describe"))
                .args([
                    "--provider",
                    "openrouter",
                    "-m",
                    model,
                    "--timeout",
                    "2",
                    "--json",
                    "hi",
                ])
                .output()
                .unwrap();
            assert_eq!(
                listener.accept().unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock,
                "describe={describe} for {model} contacted the endpoint"
            );
            assert_eq!(out.status.code(), Some(exit), "{out:?}");
            let reply = common::parse_json(&out.stdout);
            let failure = if !describe {
                assert_eq!(reply["status"], "failed", "{reply}");
                assert!(reply["harness"]["version"].is_null(), "{reply}");
                let dir = std::path::Path::new(reply["run_dir"].as_str().unwrap());
                let native = dir.join("stdout.native");
                assert!(!native.exists() || std::fs::metadata(native).unwrap().len() == 0);
                let events = std::fs::read_to_string(dir.join("events.ndjson")).unwrap();
                let started = events
                    .lines()
                    .map(|line| serde_json::from_str::<Value>(line).unwrap())
                    .find(|event| event["type"] == "run_started")
                    .expect("unlaunched run records RunStarted");
                assert!(started["pid"].is_null(), "{started}");
                &reply["failure"]
            } else {
                assert_eq!(reply["admission"], "refused", "{reply}");
                &reply["checks"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|check| check["name"] == "adapter_preflight")
                    .unwrap()["failure"]
            };
            assert_eq!(failure["class"], "invalid_request", "{reply}");
            assert_eq!(failure["native_code"], "api_server_tools", "{reply}");
            assert!(failure["message"]
                .as_str()
                .unwrap()
                .contains("plain model id"));
        }
    }

    for suffix in ["nitro", "floor", "exacto", "free", "batch"] {
        let out = command(&env)
            .env("OPENROUTER_API_KEY", "dummy-local-key")
            .args([
                "call",
                "describe",
                "--provider",
                "openrouter",
                "-m",
                &format!("openai/x:{suffix}"),
                "hi",
            ])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let reply = common::parse_json(&out.stdout);
        assert_eq!(reply["admission"], "allowed", "{reply}");
    }
}

#[test]
fn claude_read_only_arguments_are_refused_before_launch() {
    let mut env = TestEnv::new();
    let marker = env.path("spawned");
    env.preview_binary();
    let assert_failure = |failure: &Value, flag: &str| {
        assert_eq!(failure["class"], "invalid_request", "{failure}");
        assert_eq!(failure["native_code"], "read_only_args", "{failure}");
        assert!(
            failure["message"].as_str().unwrap().contains(flag),
            "{failure}"
        );
        assert!(!marker.exists(), "the stand-in was started");
    };
    for (command_name, code) in [("run", 1), ("describe", 2)] {
        for native_args in [&["--not-a-real-option"][..], &["--permission-mode", "plan"]] {
            let output = command(&env)
                .args([
                    command_name,
                    "-H",
                    "claude",
                    "--perms",
                    "read-only",
                    "--json",
                    "hi",
                    "--",
                ])
                .args(native_args)
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(code), "{output:?}");
            let response = common::parse_json(&output.stdout);
            let failure = if command_name == "run" {
                &response["failure"]
            } else {
                assert!(response["command"].is_null(), "{response}");
                &response["checks"][0]["failure"]
            };
            assert_failure(failure, native_args[0]);
        }
    }
    let later_conflict = command(&env)
        .args([
            "run",
            "-H",
            "claude",
            "--perms",
            "read-only",
            "--mailbox",
            "--json",
            "/context",
            "--",
            "--not-a-real-option",
        ])
        .output()
        .unwrap();
    assert_failure(
        &common::parse_json(&later_conflict.stdout)["failure"],
        "--not-a-real-option",
    );

    env.with_config("[presets.limited]\nharness='claude'\nperms='read-only'\nextra_args=['--max-budget-usd','2']\n[presets.invalid]\nharness='claude'\nextra_args=['--not-a-real-option']\n");
    let merged = command(&env)
        .args([
            "run",
            "-c",
            "limited",
            "--json",
            "hi",
            "--",
            "--max-budget-usd",
            "3",
        ])
        .output()
        .unwrap();
    let result = common::parse_json(&merged.stdout);
    assert_failure(&result["failure"], "--max-budget-usd");
    assert!(
        result["failure"]["message"]
            .as_str()
            .unwrap()
            .contains("repeated"),
        "{result}"
    );

    for (ceiling, perms) in [
        ("yolo", Some("read-only")),
        ("read-only", Some("read-only")),
        ("read-only", None),
    ] {
        let mut args = json!({"preset":"invalid", "prompt":"hi"});
        if let Some(perms) = perms {
            args["perms"] = json!(perms);
        }
        for tool in ["rhand_run", "rhand_start", "rhand_describe"] {
            let reply = rpc_with_ceiling(&env, tool, args.clone(), ceiling);
            assert_eq!(reply["isError"], true, "{reply}");
            let content = &reply["structuredContent"];
            if ceiling == "yolo" {
                let failure = if tool == "rhand_describe" {
                    &content["checks"][0]["failure"]
                } else {
                    &content["failure"]
                };
                assert_failure(failure, "--not-a-real-option");
            } else {
                let message = content["error"].as_str().unwrap();
                assert!(
                    message.contains("native arguments (from preset 'invalid')"),
                    "{reply}"
                );
                assert!(
                    !reply.to_string().contains("--not-a-real-option"),
                    "{reply}"
                );
                assert!(!marker.exists(), "the stand-in was started");
            }
        }
    }
}

#[test]
fn cli_mcp_describe_agree_on_read_only_admission_without_spawning() {
    for harness in ["codex", "agy", "muse", "cursor", "claude"] {
        let mut env = TestEnv::new();
        env.home = env.path("never-created-state");
        let marker = env.path("spawned");
        let native = env.write(
            "native",
            &format!("#!/bin/sh\nprintf started > '{}'\n", marker.display()),
        );
        std::fs::set_permissions(&native, std::fs::Permissions::from_mode(0o700)).unwrap();
        if harness == "claude" {
            // A declaration using the built-in name must still be refused.
            env.with_config(&format!(
                "[harnesses.claude]\nbin={native:?}\noutput='text'\nsuccess='exit_code'\n[harnesses.claude.perms]\nread-only=[]\n"
            ));
        }
        // A real local executable would leave a marker even for a version probe.
        // No simulated provider output is needed: admission must stop before exec.
        let describe = command(&env)
            .args(["describe", "-H", harness, "--perms", "read-only", "hi"])
            .output()
            .unwrap();
        assert_eq!(
            describe.status.code(),
            Some(2),
            "{harness}: describe advertised a refused launch: {}",
            String::from_utf8_lossy(&describe.stdout)
        );
        let plan = common::parse_json(&describe.stdout);
        assert_eq!(plan["admission"], "refused", "{plan}");
        let refusal = &plan["checks"][1]["failure"];
        assert_eq!(refusal["class"], "invalid_request");
        assert_eq!(refusal["native_code"], "mcp_isolation_unverified");
        let message = refusal["message"].as_str().unwrap();
        let reason = match harness {
            "agy" => "MCP isolation for agy ACP",
            "muse" => "MCP isolation for Muse",
            _ => &format!("MCP isolation for {harness}"),
        };
        for phrase in [
            "could not verify",
            reason,
            "Read-only launch refused",
            "Do not bypass this refusal with broader permissions or a different tool",
            "built-in Claude or API adapter if available and suitable",
            "stop and ask whoever can grant access",
            "requires explicit authority and does not isolate MCP",
        ] {
            assert!(
                message.contains(phrase),
                "{harness}: missing {phrase:?}: {message}"
            );
        }
        for phrase in ["yolo", "Use --allow-mcp", "pass --allow-mcp"] {
            assert!(!message.contains(phrase), "{message}");
        }
        if harness == "agy" {
            assert!(message.contains("does not make agy read-only"), "{message}");
        }
        assert!(!env.home.exists(), "preview wrote the state store");
        let preview = rpc(
            &env,
            "rhand_describe",
            json!({"harness":harness,"perms":"read-only","prompt":"hi"}),
        );
        assert_eq!(
            preview["structuredContent"]["admission"], "refused",
            "{preview}"
        );
        assert!(!env.home.exists(), "MCP preview wrote the state store");
        let run = command(&env)
            .args(["run", "-H", harness, "--perms", "read-only", "--json", "hi"])
            .output()
            .unwrap();
        assert_eq!(run.status.code(), Some(1));
        let result = common::parse_json(&run.stdout);
        assert_eq!(result["failure"], *refusal);
        let run = rpc(
            &env,
            "rhand_run",
            json!({"harness":harness,"perms":"read-only","prompt":"hi"}),
        );
        assert!(
            run.to_string().contains("mcp_isolation_unverified"),
            "{run}"
        );
        assert!(
            !marker.exists(),
            "refused invocation spawned native process"
        );
    }
}

#[test]
fn recommended_builtin_adapters_pass_the_mcp_isolation_check() {
    let env = TestEnv::new();
    for harness in ["claude", "api"] {
        let mut command = command(&env);
        if harness == "claude" {
            command.args(["describe", "-H", harness, "--perms", "read-only", "hi"]);
            command.env("RHAND_CLAUDE_BIN", "/bin/false");
        } else {
            command.env("OPENAI_API_KEY", "test-placeholder").args([
                "call",
                "describe",
                "--provider",
                "openai",
                "-m",
                "gpt-4o-mini",
                "hi",
            ]);
        }
        let out = command.output().unwrap();
        let plan = common::parse_json(&out.stdout);
        assert!(out.status.success(), "{harness}: {plan}");
        let isolation = plan["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|check| check["name"] == "mcp_isolation")
            .unwrap();
        assert_eq!(isolation["status"], "allowed", "{plan}");
    }
}

#[test]
fn effective_summary_distinguishes_default_and_unbounded_and_survives_status() {
    let mut env = TestEnv::new();
    env.home = env.path("never-created-state");
    env.with_config("[harnesses.shell]\nbin='/bin/sh'\nargs=['-c', '{prompt}']\nprompt='arg'\noutput='text'\nsuccess='exit_code'\n");
    for (extra, seconds, source) in [
        (vec![], json!(3600), "defaults"),
        (vec!["--no-timeout"], json!("none"), "cli"),
    ] {
        let out = env
            .rhand_bare()
            .args(["describe", "-H", "shell"])
            .args(&extra)
            .arg("printf ok")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let plan = common::parse_json(&out.stdout);
        assert_eq!(plan["invocation"]["timeout_secs"]["value"], seconds);
        assert_eq!(plan["invocation"]["timeout_secs"]["source"], source);
        assert_eq!(plan["invocation"]["timeout_secs"]["evidence"], "runtime");
        assert_eq!(plan["invocation"]["billing_payer"]["evidence"], "unknown");
        assert!(!env.home.exists());
    }
    let out = env
        .rhand_bare()
        .args(["run", "-H", "shell", "--no-timeout", "--json", "printf ok"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let result = common::parse_json(&out.stdout);
    let status = env
        .rhand_bare()
        .args(["status", result["run_id"].as_str().unwrap()])
        .output()
        .unwrap();
    let state = common::parse_json(&status.stdout);
    assert_eq!(state["invocation"]["timeout_secs"]["value"], "none");
    assert_eq!(state["invocation"]["timeout_secs"]["source"], "cli");
    assert!(
        !state.to_string().contains("printf ok"),
        "status repeated prompt"
    );
    let mcp_status = rpc(&env, "rhand_status", json!({"run_id":result["run_id"]}));
    assert_eq!(
        mcp_status["structuredContent"]["invocation"],
        state["invocation"]
    );
    let path = std::path::Path::new(result["run_dir"].as_str().unwrap()).join("state.json");
    let mut legacy = state;
    legacy.as_object_mut().unwrap().remove("invocation");
    std::fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();
    let status = command(&env)
        .args(["status", result["run_id"].as_str().unwrap()])
        .output()
        .unwrap();
    assert!(status.status.success());
    assert!(
        common::parse_json(&status.stdout)
            .get("invocation")
            .is_none(),
        "legacy evidence must stay unknown"
    );
}

#[test]
fn unsupported_capabilities_and_billing_constraints_agree_before_spawn() {
    let mut env = TestEnv::new();
    env.home = env.path("never-created-state");
    let marker = env.path("spawned");
    let native = env.write(
        "native",
        &format!("#!/bin/sh\nprintf started > '{}'\n", marker.display()),
    );
    std::fs::set_permissions(&native, std::fs::Permissions::from_mode(0o700)).unwrap();
    for (harness, flags, arguments, class) in [
        (
            "cursor",
            vec!["--effort", "high"],
            json!({"effort":"high"}),
            "unsupported",
        ),
        (
            "codex",
            vec!["--strict-model"],
            json!({"strict_model":true}),
            "invalid_request",
        ),
        (
            "cursor",
            vec!["--require-billing", "subscription"],
            json!({"require_billing":"subscription"}),
            "billing_mismatch",
        ),
    ] {
        let out = command(&env)
            .args(["describe", "-H", harness])
            .args(&flags)
            .arg("hi")
            .output()
            .unwrap();
        let plan = common::parse_json(&out.stdout);
        assert_eq!(plan["admission"], "refused", "{harness}: {plan}");
        let refusal = plan["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["status"] == "refused")
            .unwrap();
        assert_eq!(refusal["failure"]["class"], class);
        let mut arguments = arguments;
        arguments["harness"] = json!(harness);
        arguments["prompt"] = json!("hi");
        let preview = rpc(&env, "rhand_describe", arguments.clone());
        assert_eq!(preview["isError"], true, "{preview}");
        let mcp_plan = &preview["structuredContent"];
        assert_eq!(mcp_plan["admission"], "refused", "{preview}");
        let refusal = mcp_plan["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["status"] == "refused")
            .unwrap();
        assert_eq!(refusal["failure"]["class"], class);
        assert!(!env.home.exists());
        let run = command(&env)
            .args(["run", "-H", harness, "--json"])
            .args(&flags)
            .arg("hi")
            .output()
            .unwrap();
        assert_eq!(common::parse_json(&run.stdout)["failure"]["class"], class);
        let run = rpc(&env, "rhand_run", arguments);
        assert!(run.to_string().contains(class), "{run}");
        assert!(!marker.exists());
        // Further rows use a fresh absent store without deleting any evidence.
        env.home = env.path(format!("never-created-{harness}-{class}").as_str());
    }
}

#[test]
fn preview_leaves_native_launch_files_unwritten_and_entitlement_unverified() {
    let mut env = TestEnv::new();
    env.home = env.path("never-created-state");
    let marker = env.path("spawned");
    let native = env.write(
        "native",
        &format!("#!/bin/sh\nprintf started > '{}'\n", marker.display()),
    );
    std::fs::set_permissions(&native, std::fs::Permissions::from_mode(0o700)).unwrap();
    for mailbox in [false, true] {
        let mut cmd = command(&env);
        cmd.args(["describe", "-H", "claude", "--perms", "read-only"]);
        if mailbox {
            cmd.arg("--mailbox");
        }
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let plan = common::parse_json(&out.stdout);
        assert_eq!(plan["admission"], "allowed");
        assert_eq!(plan["invocation"]["model"]["evidence"], "unknown");
        assert_eq!(plan["invocation"]["mailbox"]["value"], mailbox);
        assert!(plan["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["name"] == "account_entitlement" && c["status"] == "unverified"));
        let preview = rpc(
            &env,
            "rhand_describe",
            json!({"harness":"claude","perms":"read-only","mailbox":mailbox}),
        );
        assert_eq!(preview["isError"], false, "{preview}");
        assert!(!env.home.exists());
        assert!(!marker.exists());
        assert_eq!(
            std::fs::read_dir(&env.work).unwrap().count(),
            0,
            "preview wrote native launch files"
        );
    }
}

#[test]
fn launch_rechecks_billing_after_a_successful_preview_and_does_not_leak_values() {
    let mut env = TestEnv::new();
    env.home = env.path("never-created-state");
    let marker = env.path("spawned");
    let native = env.write(
        "native",
        &format!("#!/bin/sh\nprintf started > '{}'\n", marker.display()),
    );
    std::fs::set_permissions(&native, std::fs::Permissions::from_mode(0o700)).unwrap();
    let args = ["-H", "codex", "--require-billing", "subscription", "hi"];
    let preview = command(&env).arg("describe").args(args).output().unwrap();
    assert!(
        preview.status.success(),
        "{}",
        String::from_utf8_lossy(&preview.stderr)
    );
    assert!(!env.home.exists());
    let secret = "example-private-api-credential";
    let run = command(&env)
        .args(["run", "--json"])
        .args(args)
        .env("OPENAI_API_KEY", secret)
        .output()
        .unwrap();
    let result = common::parse_json(&run.stdout);
    assert_eq!(result["failure"]["class"], "billing_mismatch");
    assert!(!String::from_utf8_lossy(&run.stdout).contains(secret));
    assert!(!String::from_utf8_lossy(&run.stderr).contains(secret));
    assert!(!marker.exists());
}

#[test]
fn held_codex_preview_checks_git_and_retained_billing_before_spawn() {
    let mut env = TestEnv::new();
    env.home = env.path("never-created-state");
    let native = env.write("native", "#!/bin/sh\nexit 99\n");
    std::fs::set_permissions(&native, std::fs::Permissions::from_mode(0o700)).unwrap();
    let codex_home = env.path("codex-home");
    std::fs::create_dir(&codex_home).unwrap();
    env.write(
        "codex-home/auth.json",
        r#"{"auth_mode":"apikey","OPENAI_API_KEY":"example-private-api-credential"}"#,
    );
    let out = command(&env)
        .env("CODEX_HOME", &codex_home)
        .args([
            "describe",
            "-H",
            "codex",
            "--mailbox",
            "--perms",
            "yolo",
            "--require-billing",
            "subscription",
            "hi",
        ])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let plan = common::parse_json(&out.stdout);
    assert!(plan["checks"]
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c["status"] == "refused" && c["failure"]["class"] == "billing_mismatch"));
    assert!(!String::from_utf8_lossy(&out.stdout).contains("example-private-api-credential"));
    assert!(!env.home.exists());
}

#[test]
fn mcp_preview_reports_operator_ceiling_refusal_without_creating_a_run() {
    let mut env = TestEnv::new();
    env.home = env.path("never-created-state");
    let args = json!({"harness":"claude", "perms":"yolo"});
    let plan = rpc_with_ceiling(&env, "rhand_describe", args.clone(), "workspace-write");
    assert_eq!(plan["isError"], true);
    assert_eq!(plan["structuredContent"]["admission"], "refused", "{plan}");
    assert_eq!(plan["structuredContent"]["checks"][0]["status"], "refused");
    assert!(plan.to_string().contains("ceiling"));
    let run = rpc_with_ceiling(
        &env,
        "rhand_start",
        json!({"harness":"claude", "perms":"yolo", "prompt":"hi"}),
        "workspace-write",
    );
    assert_eq!(run["isError"], true);
    assert!(!env.home.exists());
}

#[test]
fn mcp_opt_in_ceiling_refusal_does_not_suggest_bypassing_the_ceiling() {
    let mut env = TestEnv::new();
    env.home = env.path("never-created-state");
    let native = env.write("native", "#!/bin/sh\nexit 1\n");
    std::fs::set_permissions(native, std::fs::Permissions::from_mode(0o700)).unwrap();
    for tool in ["rhand_describe", "rhand_start"] {
        let reply = rpc_with_ceiling(
            &env,
            tool,
            json!({"harness":"muse", "perms":"read-only", "prompt":"hi",
                "allow_mcp":true, "disable_sandbox":true}),
            "workspace-write",
        );
        assert_eq!(reply["isError"], true, "{reply}");
        let text = reply.to_string();
        for phrase in [
            "Remove allow_mcp",
            "requires explicit authority and does not isolate MCP",
            "Do not bypass this refusal with broader permissions or a different tool",
        ] {
            assert!(text.contains(phrase), "{reply}");
        }
        assert!(!text.contains("yolo"), "{reply}");
        assert!(!env.home.exists());
    }
}

#[test]
fn a_positional_preset_name_is_identified_as_prompt_text() {
    let env = TestEnv::new();
    let out = command(&env).args(["describe", "muse"]).output().unwrap();
    let plan = common::parse_json(&out.stdout);
    assert_eq!(plan["request"]["harness"], "claude");
    assert!(
        plan["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w.as_str().unwrap().contains("-c muse")),
        "{plan}"
    );
}

#[test]
fn review_injected_pairs_are_redacted_across_cli_and_mcp_plans() {
    let mut env = TestEnv::new();
    env.preview_binary();
    let secret = "ghp_AAAABBBBCCCCDDDDEEEEFFFF1234";
    let out = command(&env)
        .args([
            "describe",
            "-H",
            "claude",
            "--env",
            &format!("GITHUB_TOKEN={secret}"),
            &format!("please use {secret}"),
            "--",
            "--append-system-prompt",
            secret,
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let cli_leaked = String::from_utf8_lossy(&out.stdout).contains(secret);
    env.with_config(&format!("[routes.pair]\nharness='claude'\nenv={{GITHUB_TOKEN='{secret}'}}\n[presets.pair]\nroute='pair'\nextra_args=['--append-system-prompt','{secret}']\n"));
    let out = rpc(
        &env,
        "rhand_describe",
        json!({"preset":"pair","prompt":format!("please use {secret}")}),
    );
    assert_eq!(out["isError"], false, "{out}");
    let mcp_leaked = out.to_string().contains(secret);
    assert!(
        !cli_leaked && !mcp_leaked,
        "cli_leaked={cli_leaked}, mcp_leaked={mcp_leaked}"
    );
    assert!(!env.path("spawned").exists());
}

#[test]
fn review_exec_codex_auth_refuses_preview_and_launch_before_native_spawn() {
    let mut env = TestEnv::new();
    let marker = env.path("spawned");
    let native = env.write(
        "native",
        &format!("#!/bin/sh\nprintf started > '{}'\n", marker.display()),
    );
    std::fs::set_permissions(native, std::fs::Permissions::from_mode(0o700)).unwrap();
    env.write("auth/auth.json", r#"{"auth_mode":"apikey"}"#);
    env.with_config(&format!(
        "[routes.api-auth]\nharness='codex'\nbilling='subscription'\nenv={{CODEX_HOME={:?}}}\n",
        env.path("auth")
    ));
    let flags = [
        "-H",
        "codex",
        "--route",
        "api-auth",
        "--perms",
        "workspace-write",
        "--require-billing",
        "subscription",
        "hi",
    ];
    let out = command(&env).arg("describe").args(flags).output().unwrap();
    assert!(
        !out.stdout.is_empty(),
        "describe failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let plan = common::parse_json(&out.stdout);
    assert_eq!(plan["admission"], "refused", "{plan}");
    assert!(
        plan["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["name"] == "adapter_preflight" && c["failure"]["native_code"] == "apikey"),
        "wrong refusal: {plan}"
    );
    let out = command(&env)
        .args(["run", "--json"])
        .args(flags)
        .output()
        .unwrap();
    assert!(
        !out.stdout.is_empty(),
        "run failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        common::parse_json(&out.stdout)["failure"]["class"],
        "billing_mismatch"
    );
    let preview = rpc(
        &env,
        "rhand_describe",
        json!({"harness":"codex","route":"api-auth","perms":"workspace-write","require_billing":"subscription","prompt":"hi"}),
    );
    assert_eq!(preview["structuredContent"]["admission"], "refused");
    let launched = rpc(
        &env,
        "rhand_run",
        json!({"harness":"codex","route":"api-auth","perms":"workspace-write","require_billing":"subscription","prompt":"hi"}),
    );
    assert!(launched.to_string().contains("billing_mismatch"));
    assert!(!marker.exists(), "preflight refusal spawned native CLI");
}

#[test]
fn review_missing_binary_preserves_translation_and_later_checks() {
    let env = TestEnv::new();
    let out = command(&env)
        .env("RHAND_CLAUDE_BIN", env.path("missing"))
        .args(["describe", "-H", "claude", "hi"])
        .output()
        .unwrap();
    let plan = common::parse_json(&out.stdout);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(plan["binary_found"], false);
    assert_eq!(plan["command"]["program"], "claude");
    assert!(plan["command"]["args"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v == "--output-format"));
    assert!(plan["checks"]
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c["name"] == "strict_model" && c["status"] == "allowed"));
    let out = command(&env)
        .env("RHAND_CURSOR_BIN", env.path("missing"))
        .args([
            "describe",
            "-H",
            "cursor",
            "--require-billing",
            "subscription",
            "hi",
        ])
        .output()
        .unwrap();
    let plan = common::parse_json(&out.stdout);
    assert!(plan["checks"]
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c["name"] == "billing" && c["status"] == "refused"));
}

#[test]
fn review_strict_model_precedes_billing_guard() {
    let env = TestEnv::new();
    env.preview_binary();
    let out = command(&env)
        .env("RHAND_BILLING_GUARD", "strict")
        .env("OPENAI_API_KEY", "review-canary-private")
        .args([
            "describe",
            "-H",
            "codex",
            "--strict-model",
            "-m",
            "gpt-6",
            "hi",
        ])
        .output()
        .unwrap();
    let plan = common::parse_json(&out.stdout);
    let refused: Vec<_> = plan["checks"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["status"] == "refused")
        .collect();
    assert_eq!(refused[0]["name"], "strict_model", "{plan}");
    assert!(plan["warnings"].as_array().unwrap().is_empty());
    assert!(!env.path("spawned").exists());
}

#[test]
fn review_unset_watchdogs_have_unset_source() {
    let env = TestEnv::new();
    let out = command(&env)
        .args(["describe", "-H", "claude"])
        .output()
        .unwrap();
    let plan = common::parse_json(&out.stdout);
    for field in ["first_event_timeout_secs", "idle_timeout_secs"] {
        assert_eq!(plan["invocation"][field]["source"], "unset");
    }
}

#[test]
fn review_mcp_prompt_and_persona_are_digests_including_native_argv() {
    use sha2::{Digest, Sha256};
    let mut env = TestEnv::new();
    env.preview_binary();
    let prompt = "private prompt α\nwith quotes \"x\" sensitive-value-123";
    let persona = "private persona β\n\"x\" \u{7f} sensitive-value-123";
    let persona_dir = env.path("personas");
    env.write("personas/private.md", persona);
    env.with_config(&format!("persona_dirs=[{persona_dir:?}]\n[harnesses.echo]\nbin='/bin/sh'\nargs=['-c','{{prompt}}']\nprompt='arg'\npersona='prefix'\noutput='text'\nsuccess='exit_code'\n[routes.body]\nharness='echo'\nenv={{GITHUB_TOKEN='sensitive-value-123'}}\n"));
    for harness in ["claude", "codex", "echo"] {
        let mut args = json!({"harness":harness,"persona":"private","prompt":prompt});
        if harness == "echo" {
            args["route"] = json!("body");
        }
        let out = rpc(&env, "rhand_describe", args);
        let plan = &out["structuredContent"];
        assert_eq!(out["isError"], false, "{out}");
        for (value, body) in [
            (&plan["request"]["prompt"], prompt),
            (&plan["request"]["persona"]["system_prompt"], persona),
        ] {
            assert_eq!(
                value["sha256"],
                format!("{:x}", Sha256::digest(body.as_bytes()))
            );
            assert_eq!(value["bytes"], body.len());
        }
        assert!(
            !out.to_string().contains("private prompt"),
            "prompt body leaked"
        );
        assert!(
            !out.to_string().contains("private persona"),
            "persona body leaked through argv"
        );
    }
    assert!(!env.path("spawned").exists());
}

#[test]
fn recheck_short_mcp_bodies_mask_exact_values_without_corrupting_other_text() {
    let mut env = TestEnv::new();
    let native = env.write("native", "#!/bin/sh\nexit 99\n");
    std::fs::set_permissions(native, std::fs::Permissions::from_mode(0o700)).unwrap();
    let personas = env.path("personas");
    env.with_config(&format!("persona_dirs=[{personas:?}]\n[routes.claude-redact]\nharness='claude'\nenv={{TEST_SECRET='e'}}\n[routes.cursor-redact]\nharness='cursor'\nenv={{TEST_SECRET='e'}}\n"));
    // A fixed resume id removes Claude's intentionally random fresh-session stamp from comparisons.
    let resume = "11111111-1111-4111-8111-111111111111";
    for (prompt, redact) in [("e", false), ("stream", false), ("stream", true)] {
        env.write("personas/short.md", prompt);
        for harness in ["claude", "cursor"] {
            let mut cmd = command(&env);
            cmd.args(["describe", "-H", harness, "--resume", resume, prompt]);
            let mut args = json!({"harness":harness,"resume":resume,"prompt":prompt});
            if redact {
                let route = format!("{harness}-redact");
                cmd.args(["--route", &route]);
                args["route"] = json!(route);
            }
            let cli = cmd.output().unwrap();
            assert!(
                cli.status.success(),
                "{}",
                String::from_utf8_lossy(&cli.stderr)
            );
            let cli = common::parse_json(&cli.stdout);
            if !redact {
                assert_eq!(cli["request"]["prompt"], prompt, "CLI body display changed");
            }
            let mcp = rpc(&env, "rhand_describe", args);
            assert_eq!(mcp["isError"], false, "{mcp}");
            let mcp = &mcp["structuredContent"];
            let expected = cli["command"]["args"].as_array().unwrap();
            let actual = mcp["command"]["args"].as_array().unwrap();
            assert_eq!(expected.len(), actual.len());
            for (expected, actual) in expected.iter().zip(actual) {
                if expected == &cli["request"]["prompt"] {
                    assert!(actual.as_str().unwrap().starts_with("<body "));
                } else {
                    assert_eq!(actual, expected, "unrelated argv was changed");
                }
            }
            // Cursor refuses personas; its message contains the short body as a substring.
            let cli = command(&env)
                .args(["describe", "-H", "cursor", "--persona", "short", "probe"])
                .output()
                .unwrap();
            let cli = common::parse_json(&cli.stdout);
            let mcp = rpc(
                &env,
                "rhand_describe",
                json!({"harness":"cursor","persona":"short","prompt":"probe"}),
            );
            let refusal = |plan: &Value| {
                plan["checks"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|c| c["name"] == "command")
                    .unwrap()["failure"]["message"]
                    .clone()
            };
            assert_eq!(refusal(&mcp["structuredContent"]), refusal(&cli));
        }
    }
}

#[test]
fn recheck_missing_binary_takes_launch_precedence_over_later_refusals() {
    let mut env = TestEnv::new();
    env.with_config(&format!(
        "[harnesses.missing]\nbin={:?}\nargs=['--test']\noutput='text'\nsuccess='exit_code'\n",
        env.path("no-native-binary")
    ));
    let flags = ["-H", "missing", "--require-billing", "subscription", "hi"];
    let preview = command(&env).arg("describe").args(flags).output().unwrap();
    let plan = common::parse_json(&preview.stdout);
    assert_eq!(plan["binary_found"], false);
    assert!(plan["command"].is_object());
    for name in ["binary", "billing"] {
        assert!(plan["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["name"] == name && c["status"] == "refused"));
    }
    let run = command(&env)
        .args(["run", "--json"])
        .args(flags)
        .output()
        .unwrap();
    assert_eq!(
        common::parse_json(&run.stdout)["failure"]["class"],
        "harness_missing"
    );
    let run = rpc(
        &env,
        "rhand_run",
        json!({"harness":"missing","require_billing":"subscription","prompt":"hi"}),
    );
    assert!(run.to_string().contains("harness_missing"), "{run}");
}

#[test]
fn fix3_preflight_billing_facts_survive_refusal_in_cli_mcp_and_preview() {
    let mut env = TestEnv::new();
    let marker = env.path("spawned");
    let native = env.write(
        "native",
        &format!("#!/bin/sh\nprintf started > '{}'\n", marker.display()),
    );
    std::fs::set_permissions(native, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::create_dir_all(env.work.join("codex")).unwrap();
    std::fs::create_dir_all(env.work.join("child/codex")).unwrap();
    std::fs::write(
        env.work.join("codex/auth.json"),
        r#"{"auth_mode":"chatgpt"}"#,
    )
    .unwrap();
    let source = env.work.join("child/codex/auth.json");
    std::fs::write(
        &source,
        r#"{"auth_mode":"apikey","OPENAI_API_KEY":"fake-never-persist-this-key"}"#,
    )
    .unwrap();
    env.with_config("[routes.child]\nharness='codex'\nenv={CODEX_HOME='codex'}\n[presets.child]\nharness='codex'\nroute='child'\nperms='workspace-write'\nrequire_billing='subscription'\nextra_args=['--skip-git-repo-check']\n");
    let child = env.work.join("child");
    let cwd = child.to_str().unwrap();
    let facts = |value: &Value| {
        let route = &value["route"];
        assert_eq!(route["effective_billing"], "payg", "{value}");
        assert_eq!(route["billing_basis"], "evidence");
        let evidence = route["evidence"].as_str().unwrap();
        assert!(evidence.contains("auth_mode=apikey"), "{evidence}");
        assert!(
            evidence.contains(source.to_str().unwrap()),
            "wrong auth source: {evidence}"
        );
        assert!(!value.to_string().contains("fake-never-persist-this-key"));
    };
    for mailbox in [false, true] {
        let mut preview = command(&env);
        preview.args(["describe", "-c", "child", "--cwd", cwd, "hi"]);
        if mailbox {
            preview.arg("--mailbox");
        }
        let out = preview.output().unwrap();
        assert_eq!(out.status.code(), Some(2));
        facts(&common::parse_json(&out.stdout));
        let mut run = command(&env);
        run.args(["run", "--json", "-c", "child", "--cwd", cwd, "hi"]);
        if mailbox {
            run.arg("--mailbox");
        }
        let out = run.output().unwrap();
        let value = common::parse_json(&out.stdout);
        assert_eq!(value["failure"]["class"], "billing_mismatch");
        facts(&value);
        let args = json!({"preset":"child","cwd":cwd,"prompt":"hi","mailbox":mailbox});
        let preview = rpc(&env, "rhand_describe", args.clone());
        assert_eq!(preview["isError"], true);
        facts(&preview["structuredContent"]);
        let run = rpc(&env, "rhand_run", args);
        assert_eq!(
            run["structuredContent"]["failure"]["class"],
            "billing_mismatch"
        );
        facts(&run["structuredContent"]);
    }
    assert!(
        !marker.exists(),
        "refused preflight spawned native CLI or version probe"
    );
}

#[test]
fn context_control_requires_proven_mode_in_cli_and_mcp_before_spawn() {
    let env = TestEnv::new();
    let marker = env.path("spawned");
    let native = env.write(
        "native",
        &format!("#!/bin/sh\nprintf started > '{}'\n", marker.display()),
    );
    std::fs::set_permissions(native, std::fs::Permissions::from_mode(0o700)).unwrap();
    for mode in ["request_gate", "refuse_new_turn"] {
        let out = command(&env)
            .args([
                "run",
                "-H",
                "codex",
                "--mailbox",
                "--context-max-input",
                "100",
                "--context-enforcement",
                mode,
                "--json",
                "hello",
            ])
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(1),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let r = common::parse_json(&out.stdout);
        assert_eq!(r["failure"]["class"], "unsupported", "{r}");
        let reply = rpc(
            &env,
            "rhand_describe",
            json!({"harness":"codex","mailbox":true,"prompt":"hello","context_budget":{"max_input_tokens":100,"enforcement":mode}}),
        );
        assert!(reply.to_string().contains("unsupported"), "{reply}");
        assert!(!marker.exists(), "even a version probe must not start");
    }
    let out = command(&env)
        .args([
            "run",
            "-H",
            "codex",
            "--context-max-input",
            "100",
            "--context-enforcement",
            "reactive_interrupt",
            "--json",
            "hello",
        ])
        .output()
        .unwrap();
    let r = common::parse_json(&out.stdout);
    assert_eq!(r["failure"]["class"], "unsupported");
    assert!(!marker.exists());
}

#[test]
fn context_interrupt_refusal_preserves_current_partial_text_in_result_json() {
    let env = TestEnv::new();
    // A live provider cannot reliably be made to refuse an active native interrupt.
    // Replay native frame shapes through the real Codex adapter, pipes, supervisor and store.
    let script = r#"#!/usr/bin/python3
import json,sys
if '--version' in sys.argv:
    print('codex-cli 0.167.0')
    sys.exit(0)
def emit(v):
    print(json.dumps(v),flush=True)
for line in sys.stdin:
    v=json.loads(line)
    method=v.get('method')
    if method=='initialize':
        emit({'id':v['id'],'result':{}})
    elif method=='thread/start':
        emit({'id':v['id'],'result':{'thread':{'id':'parent'}}})
    elif method=='turn/start':
        emit({'id':v['id'],'result':{'turn':{'id':'turn'}}})
        emit({'method':'item/agentMessage/delta','params':{'threadId':'parent','turnId':'turn','delta':'current partial answer'}})
        emit({'method':'thread/tokenUsage/updated','params':{'threadId':'parent','turnId':'turn','tokenUsage':{'last':{'inputTokens':13940,'outputTokens':5,'cachedInputTokens':8064},'modelContextWindow':258400}}})
    elif method=='turn/interrupt':
        emit({'id':v['id'],'error':{'code':-32000,'message':'interrupt refused'}})
"#;
    let native = env.write("native-refuse-interrupt", script);
    std::fs::set_permissions(&native, std::fs::Permissions::from_mode(0o700)).unwrap();
    let home = env.path("codex-home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join("auth.json"), r#"{"auth_mode":"chatgpt"}"#).unwrap();
    let out = env
        .rhand_bare()
        .env("RHAND_CODEX_BIN", native)
        .env("CODEX_HOME", home)
        .args([
            "run",
            "-H",
            "codex",
            "--perms",
            "yolo",
            "--mailbox",
            "--context-max-input",
            "100",
            "--context-enforcement",
            "reactive_interrupt",
            "--json",
            "hello",
        ])
        .output()
        .unwrap();
    let result = common::parse_json(&out.stdout);
    assert_eq!(
        result["failure"]["native_code"], "context_budget_exceeded",
        "{result}"
    );
    let saved: Value = serde_json::from_slice(
        &std::fs::read(
            std::path::Path::new(result["run_dir"].as_str().unwrap()).join("result.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(saved["final_text"], "current partial answer");
    assert_eq!(saved["status"], "failed");
}

#[test]
fn codex_web_choice_describe() {
    let env = TestEnv::new();
    let git = std::process::Command::new("git")
        .args(["init", "--quiet", "--template="])
        .current_dir(&env.work)
        .output()
        .unwrap();
    assert!(git.status.success(), "{git:?}");
    for transport in [&[][..], &["--mailbox"][..]] {
        for (flag, config, value, source) in [
            (
                &["--no-allow-web"][..],
                Some("web_search=\"disabled\""),
                json!(false),
                "request",
            ),
            (
                &["--allow-web"][..],
                Some("web_search=\"live\""),
                json!(true),
                "request",
            ),
            (&[][..], None, Value::Null, "harness_default"),
        ] {
            let output = env
                .rhand_bare()
                // Preview resolves a binary path but never launches it.
                .env("RHAND_CODEX_BIN", "/bin/true")
                .args(["describe", "-H", "codex"])
                .args(transport)
                .args(flag)
                .arg("check docs")
                .output()
                .unwrap();
            let plan = common::parse_json(&output.stdout);
            assert!(output.status.success(), "{plan}");
            let args = plan["command"]["args"].as_array().unwrap();
            assert_eq!(
                args.windows(2)
                    .filter_map(|pair| pair[1]
                        .as_str()
                        .filter(|arg| pair[0] == "-c" && arg.starts_with("web_search=")))
                    .collect::<Vec<_>>(),
                config.into_iter().collect::<Vec<_>>(),
                "{transport:?} {flag:?} {args:?}"
            );
            let web = &plan["invocation"]["allow_web"];
            assert_eq!(web["value"], value, "{web}");
            assert_eq!(web["source"], source, "{web}");
            assert_eq!(
                web["evidence"],
                if config.is_some() {
                    "requested"
                } else {
                    "unknown"
                }
            );
        }
    }
}

#[test]
fn allow_web_describe_argv_invocation_and_refusals() {
    let mut env = TestEnv::new();
    env.home = env.path("never-created-state");
    env.with_config(
        "[harnesses.shell]\nbin='/bin/sh'\nargs=['-c', '{prompt}']\nprompt='arg'\noutput='text'\nsuccess='exit_code'\n",
    );
    let codex_home = env.path("codex-home");
    std::fs::create_dir_all(&codex_home).unwrap();

    // Claude with --allow-web: allowed, emits --allowedTools WebSearch WebFetch, recorded in invocation.
    let claude_on = env
        .rhand_bare()
        .env("RHAND_CLAUDE_BIN", "/bin/true")
        .args(["describe", "-H", "claude", "--allow-web", "check docs"])
        .output()
        .unwrap();
    assert!(claude_on.status.success(), "{claude_on:?}");
    let plan = common::parse_json(&claude_on.stdout);
    assert_eq!(plan["admission"], "allowed", "{plan}");
    assert_eq!(plan["request"]["allow_web"], true);
    assert_eq!(plan["invocation"]["allow_web"]["value"], true);
    assert_eq!(plan["invocation"]["allow_web"]["evidence"], "requested");
    assert_eq!(plan["invocation"]["allow_web"]["source"], "request");
    let args: Vec<&str> = plan["command"]["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(
        args.windows(3)
            .any(|w| w == ["--allowedTools", "WebSearch", "WebFetch"]),
        "{args:?}"
    );

    // Claude without --allow-web: invocation records false and omits --allowedTools.
    let claude_off = env
        .rhand_bare()
        .env("RHAND_CLAUDE_BIN", "/bin/true")
        .args(["describe", "-H", "claude", "check docs"])
        .output()
        .unwrap();
    assert!(claude_off.status.success(), "{claude_off:?}");
    let plan_off = common::parse_json(&claude_off.stdout);
    assert_eq!(plan_off["invocation"]["allow_web"]["value"], false);
    assert!(!plan_off["command"]["args"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v == "--allowedTools"));

    // Claude --allow-web + --perms read-only: refused loudly without widening read-only.
    let claude_ro = env
        .rhand_bare()
        .env("RHAND_CLAUDE_BIN", "/bin/true")
        .args([
            "describe",
            "-H",
            "claude",
            "--perms",
            "read-only",
            "--allow-web",
            "check docs",
        ])
        .output()
        .unwrap();
    assert_eq!(claude_ro.status.code(), Some(2));
    let ro_plan = common::parse_json(&claude_ro.stdout);
    assert_eq!(ro_plan["admission"], "refused", "{ro_plan}");
    assert!(ro_plan["command"].is_null());
    assert!(ro_plan["checks"]
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c["status"] == "refused" && c["failure"]["class"] == "unsupported"));

    // Codex with --allow-web: allowed, emits -c web_search="live", recorded in invocation.
    let codex_on = env
        .rhand_bare()
        .env("RHAND_CODEX_BIN", "/bin/true")
        .env("CODEX_HOME", &codex_home)
        .args(["describe", "-H", "codex", "--allow-web", "check docs"])
        .output()
        .unwrap();
    assert!(codex_on.status.success(), "{codex_on:?}");
    let codex_plan = common::parse_json(&codex_on.stdout);
    assert_eq!(codex_plan["admission"], "allowed", "{codex_plan}");
    assert_eq!(codex_plan["invocation"]["allow_web"]["value"], true);
    let codex_args: Vec<&str> = codex_plan["command"]["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(
        codex_args
            .windows(2)
            .any(|w| w == ["-c", "web_search=\"live\""]),
        "{codex_args:?}"
    );

    // Unsupported harnesses refuse before spawn with FailureClass::Unsupported naming the harness.
    for (harness, bin_env, extra, needle) in [
        (
            "agy",
            "RHAND_AGY_BIN",
            vec!["--perms", "yolo", "-m", "hydrogen", "-e", "low"],
            "agy",
        ),
        ("muse", "RHAND_MUSE_BIN", vec!["--disable-sandbox"], "muse"),
        ("cursor", "RHAND_CURSOR_BIN", vec![], "cursor"),
        ("shell", "", vec![], "shell"),
    ] {
        let mut cmd = env.rhand_bare();
        if !bin_env.is_empty() {
            cmd.env(bin_env, "/bin/true");
        }
        let out = cmd
            .args(["describe", "-H", harness, "--allow-web"])
            .args(&extra)
            .arg("check docs")
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{harness}: {out:?}");
        let refused = common::parse_json(&out.stdout);
        assert_eq!(refused["admission"], "refused", "{harness}: {refused}");
        assert!(refused["command"].is_null(), "{harness}: {refused}");
        let failure = refused["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["status"] == "refused")
            .unwrap();
        assert_eq!(
            failure["failure"]["class"], "unsupported",
            "{harness}: {refused}"
        );
        assert!(
            failure["failure"]["message"]
                .as_str()
                .unwrap()
                .contains(needle),
            "{harness}: {failure}"
        );
    }

    env.rhand_bare()
        .args(["describe", "-H", "api", "--allow-web", "check docs"])
        .assert()
        .code(2)
        .stderr(predicates::str::contains("rhand call --provider"));
    assert!(!env.home.exists(), "describe must not create state");
}

#[test]
fn workspace_write_mcp_note_stays_in_preview() {
    let mut env = TestEnv::new();
    env.with_config("[harnesses.echo]\nbin='/bin/cat'\nprompt='stdin'\noutput='text'\nsuccess='exit_code'\n[harnesses.echo.perms]\nworkspace-write=[]\n");
    let args = ["-H", "echo", "--perms", "workspace-write", "hello"];
    for (action, expected) in [("describe", 1), ("run", 0)] {
        let mut cmd = env.rhand_bare();
        cmd.arg(action);
        if action == "run" {
            cmd.arg("--json");
        }
        let out = cmd.args(args).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let receipt = common::parse_json(&out.stdout);
        if action == "run" {
            assert_eq!(receipt["status"], "succeeded");
        }
        assert_eq!(
            receipt["warnings"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|w| w
                    .as_str()
                    .unwrap()
                    .contains("Read-only MCP isolation was not requested"))
                .count(),
            expected,
            "{receipt}"
        );
    }
}

#[test]
fn previews_distinguish_mcp_policy_from_verified_isolation() {
    let env = TestEnv::new();
    env.preview_binary();
    for (perms, allow, expected) in [
        ("workspace-write", false, 1),
        ("read-only", false, 0),
        ("workspace-write", true, 0),
    ] {
        let mut cmd = command(&env);
        cmd.args(["describe", "-H", "claude", "--perms", perms]);
        if allow {
            cmd.arg("--allow-mcp");
        }
        let cli = common::parse_json(&cmd.output().unwrap().stdout);
        let mcp = rpc(
            &env,
            "rhand_describe",
            json!({"harness":"claude","perms":perms,"allow_mcp":allow}),
        );
        for plan in [&cli, &mcp["structuredContent"]] {
            assert_eq!(plan["admission"], "allowed", "{plan}");
            assert_eq!(plan["warnings"].as_array().unwrap().iter().filter(|w| **w=="Read-only MCP isolation was not requested. Native MCP availability is unverified by this check.").count(),expected, "{plan}");
        }
    }
    assert!(!env.path("spawned").exists());
}
