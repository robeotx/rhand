//! MCP admission with real local processes; no provider or mock harness is needed.
mod common;

use common::TestEnv;
use serde_json::Value;
use std::os::unix::fs::PermissionsExt;

#[test]
fn unverified_read_only_refuses_before_native_version_or_harness_spawn() {
    let env = TestEnv::new();
    let marker = env.path("spawned");
    let script = env.write(
        "native",
        &format!("#!/bin/sh\nprintf started > '{}'\n", marker.display()),
    );
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    for harness in ["codex", "muse", "agy", "cursor"] {
        let out = env
            .rhand_bare()
            .env(format!("RHAND_{}_BIN", harness.to_uppercase()), &script)
            .args(["run", "-H", harness, "--perms", "read-only", "--json", "hi"])
            .output()
            .unwrap();
        let result = common::parse_json(&out.stdout);
        assert_eq!(
            result["failure"]["native_code"], "mcp_isolation_unverified",
            "{harness}: {result}"
        );
        assert!(!marker.exists(), "{harness} started a native process");
        assert!(result["failure"]["message"]
            .as_str()
            .unwrap()
            .contains("--allow-mcp"));
    }
}

#[test]
fn generic_id_shadow_is_not_a_capability_and_opt_in_is_persisted() {
    let mut env = TestEnv::new();
    env.with_config("[harnesses.claude]\nbin='sh'\nargs=['-c', 'printf hello']\noutput='text'\nsuccess='exit_code'\n[ harnesses.claude.perms ]\nread-only=[]\n");
    let out = env
        .rhand_bare()
        .args([
            "run",
            "-H",
            "claude",
            "--perms",
            "read-only",
            "--json",
            "hi",
        ])
        .output()
        .unwrap();
    let result = common::parse_json(&out.stdout);
    assert_eq!(result["failure"]["native_code"], "mcp_isolation_unverified");
    let out = env
        .rhand_bare()
        .args([
            "run",
            "-H",
            "claude",
            "--perms",
            "read-only",
            "--allow-mcp",
            "--json",
            "hi",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let result = common::parse_json(&out.stdout);
    assert_eq!(result["tags"]["rhand_mcp_isolation"], "none");
    assert!(result["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|w| w.as_str().unwrap().contains("MCP isolation: none")));
    let request: Value = serde_json::from_slice(
        &std::fs::read(
            std::path::Path::new(result["run_dir"].as_str().unwrap()).join("request.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(request["allow_mcp"], true);
    assert_eq!(request["tags"]["rhand_mcp_isolation"], "none");
}

#[test]
fn real_mcp_server_applies_refusal_opt_in_and_permission_ceiling() {
    let mut env = TestEnv::new();
    env.with_config("[harnesses.shell]\nbin='sh'\nargs=['-c', 'printf hello']\noutput='text'\nsuccess='exit_code'\n[harnesses.shell.perms]\nread-only=[]\n");
    for (ceiling, allow_mcp) in [("workspace-write", true), ("yolo", false), ("yolo", true)] {
        let input = format!(
            "{}\n{}\n",
            serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"s13","version":"1"}}}),
            serde_json::json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"rhand_run","arguments":{"prompt":"hi","harness":"shell","perms":"read-only","allow_mcp":allow_mcp}}})
        );
        let out = env
            .rhand_bare()
            .args(["mcp", "--max-perms", ceiling])
            .write_stdin(input)
            .output()
            .unwrap();
        let messages: Vec<Value> = String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let reply = messages.iter().find(|v| v["id"] == 2).unwrap();
        let text = reply.to_string();
        if ceiling != "yolo" {
            assert_eq!(reply["result"]["isError"], true, "{reply}");
            assert!(text.contains("allow_mcp"), "{reply}");
        } else if !allow_mcp {
            assert!(text.contains("mcp_isolation_unverified"), "{reply}");
        } else {
            assert!(text.contains("rhand_mcp_isolation"), "{reply}");
            assert!(text.contains("succeeded"), "{reply}");
        }
    }
}

#[test]
#[ignore = "real Muse echo CLI; RHAND_LIVE=1 required, no model calls"]
fn free_muse_read_only_refuses_configured_mcp_and_opt_in_is_explicit() {
    common::require_live("free_muse_read_only_refuses_configured_mcp_and_opt_in_is_explicit");
    let mut env = TestEnv::new();
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.tmp/s13-mcp-live");
    std::fs::create_dir_all(&root).unwrap();
    let root = tempfile::Builder::new()
        .prefix("muse-")
        .tempdir_in(root)
        .unwrap()
        .keep();
    env.home = root.join("rhand");
    env.work = root.join("work");
    std::fs::create_dir_all(&env.work).unwrap();
    let started = root.join("mcp-started");
    let called = root.join("mcp-called");
    let canary = root.join("canary");
    std::fs::write(&canary, "S13_SYNTHETIC_MUSE_CANARY").unwrap();
    let config = root.join("xdg/muse");
    std::fs::create_dir_all(&config).unwrap();
    let server = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/mcp/canary.py")
        .canonicalize()
        .unwrap();
    std::fs::write(config.join("settings.json"), serde_json::json!({"schema_version":1,"mcpServers":{"s13_canary":{"command":"/usr/bin/python3","args":[server,canary,started,called]}}}).to_string()).unwrap();
    for opt_in in [false, true] {
        let mut cmd = env.rhand_bare();
        cmd.env("HOME", root.join("home"))
            .env("XDG_CONFIG_HOME", root.join("xdg"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_STATE_HOME", root.join("state"))
            .env("MUSE_NO_AUTO_UPDATE", "1")
            // MCP reachability proof deliberately opts out; sandbox readiness is separate.
            .args([
                "run",
                "-H",
                "muse",
                "--disable-sandbox",
                "--perms",
                "read-only",
                "--json",
            ]);
        if opt_in {
            cmd.arg("--allow-mcp");
        }
        // Muse 1.4.20 starts configured MCP servers only in a natively trusted workspace;
        // --allow-mcp permits exposure but does not grant that trust (GOTCHAS 2.5 #17).
        let out = cmd
            .args(["hi", "--", "--provider", "echo", "--trust-workspace"])
            .output()
            .unwrap();
        let result = common::parse_json(&out.stdout);
        eprintln!("Muse opt_in={opt_in} run_id={}", result["run_id"]);
        if opt_in {
            assert!(out.status.success(), "{result}");
            assert!(started.exists());
            assert_eq!(result["tags"]["rhand_mcp_isolation"], "none");
        } else {
            assert_eq!(result["failure"]["native_code"], "mcp_isolation_unverified");
            assert!(!started.exists());
            assert!(!called.exists());
        }
    }
}
