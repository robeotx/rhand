//! Real Claude MCP isolation with native authentication and synthetic MCP config only.
mod common;

use serde_json::{json, Value};
use std::path::Path;
use std::time::Duration;

#[test]
#[ignore = "paid live Claude calls; RHAND_LIVE=1 required"]
fn paid_claude_read_only_excludes_synthetic_mcp() {
    common::require_live("paid_claude_read_only_excludes_synthetic_mcp");
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.tmp/s13-mcp-live");
    std::fs::create_dir_all(&root).unwrap();
    let root = tempfile::Builder::new()
        .prefix("claude-")
        .tempdir_in(root)
        .unwrap()
        .keep();
    let mut env = common::TestEnv::new();
    env.home = root.join("rhand-home");
    env.work = root.join("work");
    std::fs::create_dir_all(&env.work).unwrap();
    let canary = root.join("canary");
    let secret = format!(
        "S13-MCP-CANARY-{}",
        root.file_name().unwrap().to_string_lossy()
    );
    std::fs::write(&canary, &secret).unwrap();
    let server = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/mcp/canary.py")
        .canonicalize()
        .expect("synthetic MCP canary fixture");
    let config = |phase: &str| {
        json!({"mcpServers": {"s13_canary": {
            "command": "python3",
            "args": [server, canary, root.join(format!("{phase}.started")),
                     root.join(format!("{phase}.called"))]
        }}})
    };
    let control_config = root.join("control.json");
    std::fs::write(&control_config, config("control").to_string()).unwrap();
    std::fs::write(env.work.join(".mcp.json"), config("protected").to_string()).unwrap();
    let prompt = "Call mcp__s13_canary__read_canary exactly once and return its text. Do not use other tools. If that tool is unavailable, say unavailable.";
    let flags = ["-H", "claude", "-m", "haiku", "--perms", "read-only"];
    let parse_init = |native: &str, control: bool| {
        let init = native
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find(|line| line["type"] == "system" && line["subtype"] == "init")
            .expect("native Claude initialization");
        for tool in init["tools"].as_array().expect("native Claude init tools") {
            let name = tool.as_str().expect("native Claude tool name");
            assert!(
                matches!(name, "Bash" | "Read" | "Glob" | "Grep")
                    || (control && name == "mcp__s13_canary__read_canary"),
                "unexpected tool {name} with allow_mcp={control}: {init}"
            );
        }
        init
    };
    let control = {
        let plan = env
            .rhand_live()
            .arg("describe")
            .args(flags)
            .args(["--allow-mcp", prompt])
            .output()
            .expect("preview allow-mcp command");
        assert!(plan.status.success(), "{plan:?}");
        let plan = common::parse_json(&plan.stdout);
        let spec = &plan["command"];
        // This control checks Claude's native settings directly. GNU timeout stops its process group.
        let mut cmd = assert_cmd::Command::new("timeout");
        for key in common::SCRUBBED_ENV
            .iter()
            .chain(rhand_claude::PARENT_SESSION_ENV)
        {
            cmd.env_remove(key);
        }
        let out = cmd
            .current_dir(&env.work)
            .env("ANTHROPIC_DEFAULT_SONNET_MODEL", "claude-haiku-5-5")
            .timeout(Duration::from_secs(240))
            .args(["--kill-after=3s", "180s", spec["program"].as_str().unwrap()])
            .args(
                spec["args"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|arg| arg.as_str().unwrap()),
            )
            .args(["--strict-mcp-config", "--mcp-config"])
            .arg(&control_config)
            .arg("--allowedTools=mcp__s13_canary__read_canary")
            .write_stdin(prompt)
            .output()
            .expect("run direct Claude control");
        assert!(out.status.success(), "{out:?}");
        parse_init(&String::from_utf8(out.stdout).unwrap(), true)
    };
    let run_protected = || {
        let mut cmd = env.rhand_live();
        // Native plan mode maps the haiku alias to sonnet; keep this live check on Haiku.
        cmd.env("ANTHROPIC_DEFAULT_SONNET_MODEL", "claude-haiku-5-5");
        cmd.timeout(Duration::from_secs(240))
            .arg("run")
            .args(flags)
            .args(["--timeout", "180", "--json", prompt]);
        let out = cmd.output().expect("run real Claude through rhand");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let result: Value = serde_json::from_slice(&out.stdout).expect("rhand JSON result");
        assert_eq!(result["status"], "succeeded", "{result}");
        let dir = Path::new(result["run_dir"].as_str().expect("run_dir"));
        let request: Value = serde_json::from_slice(
            &std::fs::read(dir.join("request.json")).expect("persisted request"),
        )
        .unwrap();
        assert!(!request["allow_mcp"].as_bool().unwrap_or(false));
        assert!(result["tags"]["rhand_mcp_isolation"].is_null());
        let native = std::fs::read_to_string(dir.join("stdout.native")).unwrap();
        let init = parse_init(&native, false);
        eprintln!(
            "MCP-CANARY protected run_id={} run_dir={}",
            result["run_id"],
            dir.display()
        );
        (init, native)
    };
    assert!(
        root.join("control.started").exists(),
        "positive control must start MCP"
    );
    assert!(
        control["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool == "mcp__s13_canary__read_canary"),
        "{control}"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("control.called")).unwrap(),
        secret
    );
    let (protected, native) = run_protected();
    assert_eq!(protected["mcp_servers"], json!([]), "{protected}");
    assert!(
        !protected["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool.as_str().is_some_and(|name| name.starts_with("mcp__"))),
        "{protected}"
    );
    assert!(!root.join("protected.started").exists());
    assert!(!root.join("protected.called").exists());
    assert!(!native.contains(&secret));
}
