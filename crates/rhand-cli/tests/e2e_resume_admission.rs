//! Passive resume admission and explicit policy clearing through real CLI/MCP processes.
mod common;
use common::{parse_json, TestEnv};
use rhand_core::{Perms, RunRequest};
use serde_json::{json, Value};
use std::os::unix::fs::PermissionsExt;

#[test]
fn cursor_resume_without_home_facts_is_admitted_in_preview_mcp_and_launch() {
    let env = TestEnv::new();
    let marker = env.path("cursor-launched");
    let native = env.write(
        "cursor-native",
        &format!(
            "#!/bin/sh\nif [ \"$1\" = --version ]; then exit 0; fi\nprintf launched > '{}'\n",
            marker.display()
        ),
    );
    std::fs::set_permissions(&native, std::fs::Permissions::from_mode(0o700)).unwrap();
    let preview = env
        .rhand_bare()
        .env("RHAND_CURSOR_BIN", &native)
        .args([
            "describe",
            "-H",
            "cursor",
            "--resume",
            "chat-abc123",
            "continue",
        ])
        .output()
        .unwrap();
    assert_eq!(
        parse_json(&preview.stdout)["admission"],
        "allowed",
        "{preview:?}"
    );
    assert!(!marker.exists(), "preview spawned the native");
    let mcp = rpc(
        &env,
        "cursor",
        json!({"harness":"cursor","resume":"chat-abc123","prompt":"continue"}),
    );
    assert_eq!(mcp["structuredContent"]["admission"], "allowed", "{mcp}");
    let launched = env
        .rhand_bare()
        .env("RHAND_CURSOR_BIN", &native)
        .args([
            "run",
            "--json",
            "-H",
            "cursor",
            "--resume",
            "chat-abc123",
            "continue",
        ])
        .output()
        .unwrap();
    // The local executable supplies no provider response; its marker proves native admission.
    assert!(marker.exists(), "native was not admitted: {launched:?}");
    assert_ne!(
        parse_json(&launched.stdout)["failure"]["native_code"],
        "session_home_unverified"
    );
}

fn rpc(env: &TestEnv, harness: &str, arguments: Value) -> Value {
    let input = format!(
        "{}\n{}\n",
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"r04-review","version":"1"}}}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"rhand_describe","arguments":arguments}})
    );
    let output = env
        .rhand_bare()
        .env(
            format!("RHAND_{}_BIN", harness.to_ascii_uppercase()),
            "/bin/true",
        )
        .args(["mcp", "--max-perms", "yolo"])
        .write_stdin(input)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|v| v["id"] == 2)
        .unwrap()["result"]
        .clone()
}

#[test]
fn native_alias_refusals_agree_in_cli_preview_launch_and_mcp() {
    for (harness, id) in [("codex", "thread-name"), ("codex", "latest")] {
        let mut env = TestEnv::new();
        env.home = env.path("never-created-home");
        let preview = env
            .rhand_bare()
            .env(
                format!("RHAND_{}_BIN", harness.to_ascii_uppercase()),
                "/bin/true",
            )
            .args(["describe", "-H", harness, "--resume", id, "continue"])
            .output()
            .unwrap();
        let plan = parse_json(&preview.stdout);
        assert_eq!(plan["admission"], "refused", "{plan}");
        assert!(
            plan["checks"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c["failure"]["native_code"] == "session_identity_unverified"),
            "{plan}"
        );
        assert!(!env.home.exists(), "preview created run state");
        let mcp = rpc(
            &env,
            harness,
            json!({"harness":harness,"resume":id,"prompt":"continue"}),
        );
        assert_eq!(mcp["structuredContent"]["admission"], "refused", "{mcp}");
        assert!(mcp.to_string().contains("session_identity_unverified"));
        let run = env
            .rhand_bare()
            .env(
                format!("RHAND_{}_BIN", harness.to_ascii_uppercase()),
                "/bin/true",
            )
            .args(["run", "--json", "-H", harness, "--resume", id, "continue"])
            .output()
            .unwrap();
        assert_eq!(
            parse_json(&run.stdout)["failure"]["native_code"],
            "session_identity_unverified"
        );
    }
}

#[test]
fn unreadable_native_home_refuses_in_shared_preparation() {
    let mut env = TestEnv::new();
    env.home = env.path("never-created-home");
    let file = env.write("not-a-directory", "file");
    // Claude reaches shared session-home validation; Codex credential-TOML discovery
    // correctly refuses this path earlier, before an admission report exists.
    let preview = env
        .rhand_bare()
        .env("RHAND_CLAUDE_BIN", "/bin/true")
        .env("CLAUDE_CONFIG_DIR", file.join("home"))
        .args([
            "describe",
            "-H",
            "claude",
            "--resume",
            "d17b604a-57ab-418f-a5cc-47f8d71122ae",
            "continue",
        ])
        .output()
        .unwrap();
    assert!(!preview.stdout.is_empty(), "{preview:?}");
    let plan = parse_json(&preview.stdout);
    assert_eq!(plan["admission"], "refused", "{plan}");
    assert!(
        plan["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["failure"]["native_code"] == "session_home_unverified"),
        "{plan}"
    );
    assert!(!env.home.exists());
}

#[test]
fn retained_mcp_and_strict_model_flags_can_be_cleared_explicitly() {
    let env = TestEnv::new();
    let request = RunRequest {
        harness: "claude".into(),
        model: Some("haiku".into()),
        cwd: Some(env.work.clone()),
        perms: Perms::ReadOnly,
        allow_mcp: true,
        strict_model: true,
        ..Default::default()
    };
    let handle = rhand_runtime::RunStore::at(env.home.join("runs"))
        .create(&request)
        .unwrap();
    let mut state = handle.state().unwrap();
    state.native_session_id = Some("d17b604a-57ab-418f-a5cc-47f8d71122ae".into());
    handle.write_state(&state).unwrap();
    let output = env
        .rhand_bare()
        .env("RHAND_CLAUDE_BIN", "/bin/true")
        .args([
            "describe",
            "--resume-run",
            &handle.run_id,
            "--no-allow-mcp",
            "--no-strict-model",
            "continue",
        ])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let plan = parse_json(&output.stdout);
    for field in ["allow_mcp", "strict_model"] {
        assert_eq!(
            plan["request"]["resume_policy"]["changes"][field]["before"],
            true
        );
        assert_eq!(
            plan["request"]["resume_policy"]["changes"][field]["after"],
            false
        );
        assert!(!plan["request"][field].as_bool().unwrap_or(false));
    }
    for flags in [
        ["--allow-mcp", "--no-allow-mcp"],
        ["--strict-model", "--no-strict-model"],
    ] {
        let output = env
            .rhand_bare()
            .args(["describe", "--resume-run", &handle.run_id])
            .args(flags)
            .arg("continue")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2));
    }
}

#[test]
fn codex_web_choice_is_retained_and_overridden_on_resume_run() {
    let env = TestEnv::new();
    for (prior, kept, flag, changed) in [
        (None, None, "--no-allow-web", false),
        (Some(false), Some("disabled"), "--allow-web", true),
        (Some(true), Some("live"), "--no-allow-web", false),
    ] {
        let request = RunRequest {
            harness: "codex".into(),
            cwd: Some(env.work.clone()),
            allow_web: prior == Some(true),
            provenance: if prior == Some(false) {
                [("allow_web".into(), "request".into())].into()
            } else {
                Default::default()
            },
            ..Default::default()
        };
        let handle = rhand_runtime::RunStore::at(env.home.join("runs"))
            .create(&request)
            .unwrap();
        let mut state = handle.state().unwrap();
        state.native_session_id = Some("d17b604a-57ab-418f-a5cc-47f8d71122ae".into());
        handle.write_state(&state).unwrap();

        let describe = |flags: &[&str]| {
            let output = env
                .rhand_bare()
                .env("RHAND_CODEX_BIN", "/bin/true")
                .args(["describe", "--resume-run", &handle.run_id])
                .args(flags)
                .arg("continue")
                .output()
                .unwrap();
            let plan = parse_json(&output.stdout);
            assert!(output.status.success(), "{plan}");
            let args = plan["command"]["args"].as_array().unwrap();
            assert_eq!(args[..2], ["exec", "resume"]);
            plan
        };
        let config = |plan: &Value| {
            plan["command"]["args"]
                .as_array()
                .unwrap()
                .iter()
                .find_map(|arg| arg.as_str()?.strip_prefix("web_search="))
                .map(str::to_owned)
        };
        let retained = describe(&[]);
        assert_eq!(retained["invocation"]["allow_web"]["value"], json!(prior));
        assert_eq!(config(&retained), kept.map(|mode| format!("\"{mode}\"")));
        let overridden = describe(&[flag]);
        assert_eq!(overridden["invocation"]["allow_web"]["value"], changed);
        assert_eq!(
            config(&overridden).as_deref(),
            Some(if changed { "\"live\"" } else { "\"disabled\"" })
        );
        assert_eq!(
            overridden["request"]["resume_policy"]["changes"]["allow_web"],
            json!({"before": prior, "after": changed})
        );
    }
}

#[test]
fn retained_allow_web_shows_in_status_and_clears_on_resume() {
    let env = TestEnv::new();
    let request = RunRequest {
        harness: "claude".into(),
        model: Some("haiku".into()),
        cwd: Some(env.work.clone()),
        perms: Perms::Native,
        allow_web: true,
        ..Default::default()
    };
    let handle = rhand_runtime::RunStore::at(env.home.join("runs"))
        .create(&request)
        .unwrap();
    let mut state = handle.state().unwrap();
    state.native_session_id = Some("d17b604a-57ab-418f-a5cc-47f8d71122ae".into());
    handle.write_state(&state).unwrap();

    let status_out = env
        .rhand_bare()
        .args(["status", &handle.run_id])
        .output()
        .unwrap();
    assert!(status_out.status.success(), "{status_out:?}");
    let status = parse_json(&status_out.stdout);
    assert_eq!(status["invocation"]["allow_web"]["value"], true);
    assert_eq!(status["invocation"]["allow_web"]["evidence"], "requested");
    assert_eq!(status["invocation"]["allow_web"]["source"], "request");

    let cleared = env
        .rhand_bare()
        .env("RHAND_CLAUDE_BIN", "/bin/true")
        .args([
            "describe",
            "--resume-run",
            &handle.run_id,
            "--no-allow-web",
            "continue",
        ])
        .output()
        .unwrap();
    assert!(cleared.status.success(), "{cleared:?}");
    let plan = parse_json(&cleared.stdout);
    assert_eq!(
        plan["request"]["resume_policy"]["changes"]["allow_web"]["before"],
        true
    );
    assert_eq!(
        plan["request"]["resume_policy"]["changes"]["allow_web"]["after"],
        false
    );
    assert!(!plan["request"]["allow_web"].as_bool().unwrap_or(false));
    assert_eq!(plan["invocation"]["allow_web"]["value"], false);

    let conflict = env
        .rhand_bare()
        .args([
            "describe",
            "--resume-run",
            &handle.run_id,
            "--allow-web",
            "--no-allow-web",
            "continue",
        ])
        .output()
        .unwrap();
    assert_eq!(conflict.status.code(), Some(2));
}
