//! Real CLI previews (no model calls) and real shell launches; no mock harness.
mod common;

use common::TestEnv;
use serde_json::{json, Value};
use std::os::unix::fs::PermissionsExt;

fn describe(env: &TestEnv, args: &[&str]) -> Value {
    let out = env
        .rhand_bare()
        .arg("describe")
        .args(args)
        .output()
        .unwrap();
    // Missing native binaries may refuse admission; resolution must still be inspectable.
    serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|_| panic!("{args:?}: {}", String::from_utf8_lossy(&out.stderr)))
}

#[test]
fn family_flags_and_full_ids_select_the_obvious_harness() {
    let env = TestEnv::new();
    for (alias, harness, model) in [
        ("sol", "codex", "gpt-6.2-sol"),
        ("terra", "codex", "gpt-6.1-terra"),
        ("luna", "codex", "gpt-6-luna"),
        ("astra", "codex", "gpt-6.2-astra"),
        ("opus", "claude", "opus"),
        ("sonnet", "claude", "sonnet"),
        ("haiku", "claude", "haiku"),
        ("fable", "claude", "claude-fable-5-2"),
        ("ember", "muse", "muse-ember-1.1"),
        ("gpt-new", "codex", "gpt-new"),
        ("claude-new", "claude", "claude-new"),
        ("muse-new", "muse", "muse-new"),
        ("gemini-4-argon-high", "agy", "gemini-4-argon-high"),
    ] {
        let plan = describe(&env, &["-m", alias]);
        assert_eq!(plan["request"]["harness"], harness, "{alias}: {plan}");
        assert_eq!(plan["request"]["model"], model, "{alias}: {plan}");
    }
    let default = describe(&env, &[]);
    assert_eq!(default["request"]["harness"], "claude");
    assert!(default["request"]["model"].is_null());
    for unknown in ["mystery", "orca", "codex-mini-latest", "sonnet-9"] {
        let out = env
            .rhand_bare()
            .args(["describe", "-m", unknown])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&out.stderr).contains("rhand list models"));
    }
    let explicit = describe(&env, &["-H", "claude", "-m", "mystery"]);
    assert_eq!(explicit["request"]["model"], "mystery");
}

#[test]
fn agy_families_fold_effort_and_validate_per_family() {
    let env = TestEnv::new();
    for (alias, base, efforts) in [
        ("carbon", "gemini-4-carbon", "low medium high"),
        ("argon", "gemini-4-carbon", "low medium high"),
        ("hydrogen", "gemini-4-hydrogen", "low medium high xhigh"),
        ("neon", "gemini-4-neon", "low medium high xhigh"),
        ("gemini-pro", "gemini-4-carbon", "low medium high"),
    ] {
        for effort in efforts.split_whitespace() {
            let plan = describe(&env, &["-m", alias, "-e", effort, "--perms", "yolo"]);
            assert_eq!(plan["request"]["harness"], "agy");
            assert_eq!(plan["request"]["model"], format!("{base}-{effort}"));
            assert_eq!(plan["request"]["effort"], effort);
            let argv = plan["command"]["args"].as_array().expect("agy command");
            assert_eq!(argv.first(), Some(&json!("acp")));
            assert!(!argv.contains(&json!("--model")));
            assert!(!argv
                .iter()
                .any(|v| v.as_str().is_some_and(|a| a.contains("--print"))));
            assert!(argv.contains(&json!("--dangerously-skip-permissions")));
            assert!(!argv.contains(&json!("--effort")));
        }
        let default = describe(&env, &["-m", alias]);
        assert_eq!(default["request"]["model"], format!("{base}-medium"));
        assert_eq!(default["request"]["effort"], "medium");
        assert!(default["provenance"]["effort"]
            .as_str()
            .unwrap()
            .starts_with("model-alias:"));
        let out = env
            .rhand_bare()
            .args(["describe", "-m", alias, "-e", "ultra"])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&out.stderr).contains(&efforts.replace(' ', ", ")));
    }
    let legacy = env
        .rhand_bare()
        .args(["describe", "-H", "gemini", "-m", "gemini-legacy"])
        .output()
        .unwrap();
    assert_eq!(legacy.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&legacy.stderr).contains("agy ACP"));
    let presets = env.rhand_bare().args(["list", "presets"]).output().unwrap();
    assert!(presets.status.success());
    let presets = String::from_utf8(presets.stdout).unwrap();
    assert!(!presets.lines().any(|line| line.starts_with("gemini-flash")));
    for (kind, name) in [
        ("presets", "gemini-flash-yolo"),
        ("routes", "openai-api"),
        ("models", "flash"),
    ] {
        let plain = env.rhand_bare().args(["list", kind]).output().unwrap();
        assert!(plain.status.success());
        assert!(!String::from_utf8_lossy(&plain.stdout)
            .lines()
            .any(|row| row.split_whitespace().next() == Some(name)));
        let json = env
            .rhand_bare()
            .args(["list", kind, "--json"])
            .output()
            .unwrap();
        assert!(common::parse_json(&json.stdout)[name]["retired"].is_string());
    }
    let retired_preset = env
        .rhand_bare()
        .args(["describe", "-c", "gemini-flash-yolo", "x"])
        .output()
        .unwrap();
    assert_eq!(retired_preset.status.code(), Some(2));
    let retired_err = String::from_utf8_lossy(&retired_preset.stderr);
    assert!(
        retired_err.contains("preset 'gemini-flash-yolo' is retired:")
            && retired_err.contains("carbon"),
        "{retired_err}"
    );
    let preset = describe(&env, &["-c", "codex-high"]);
    assert_eq!(preset["request"]["model"], "gpt-6.2-sol");
    let full = describe(&env, &["-m", "gemini-4-argon-high", "-e", "high"]);
    assert_eq!(full["request"]["model"], "gemini-4-argon-high");
    let conflict = env
        .rhand_bare()
        .args(["describe", "-m", "gemini-4-argon-high", "-e", "low"])
        .output()
        .unwrap();
    assert_eq!(conflict.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&conflict.stderr).contains("encoded in the model id"));
}

#[test]
fn exact_config_alias_wins_over_the_builtin_family() {
    let mut env = TestEnv::new();
    env.with_config("[models.sol]\nharness='claude'\nid='custom-sol'\n");
    let plan = describe(&env, &["-m", "sol"]);
    assert_eq!(plan["request"]["harness"], "claude");
    assert_eq!(plan["request"]["model"], "custom-sol");
}

#[test]
fn shell_launch_ack_is_one_line_and_keeps_json_stdout() {
    let mut env = TestEnv::new();
    env.with_config("[harnesses.shell]\nbin='/bin/sh'\nargs=['-c','{prompt}']\nprompt='arg'\noutput='text'\nsuccess='exit_code'\n");
    for args in [
        vec!["run", "-H", "shell", "--json", "printf ok"],
        vec![
            "run",
            "-H",
            "shell",
            "--perms",
            "native",
            "--no-timeout",
            "--json",
            "printf ok",
        ],
    ] {
        let out = env.rhand_bare().args(&args).output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let result: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(result["final_text"], "ok");
        let stderr = String::from_utf8(out.stderr).unwrap();
        let lines: Vec<_> = stderr
            .lines()
            .filter(|l| l.starts_with("rhand: run_id="))
            .collect();
        assert_eq!(lines.len(), 1, "{stderr}");
        let ack = lines[0];
        assert!(ack.contains(" shell/- e=- perms=native t="), "{ack}");
        assert!(
            ack.ends_with(&format!(
                "| stop: rhand cancel {}",
                result["run_id"].as_str().unwrap()
            )),
            "{ack}"
        );
        if args.contains(&"--no-timeout") {
            assert!(ack.contains("t=none"));
            assert!(ack.contains("model(native),effort(native)"));
            assert!(!ack.contains("perms("));
        } else {
            assert!(ack.contains("t=3600s"));
            assert!(ack.contains("perms(builtin),t(defaults)"));
        }
    }
}

#[test]
fn presets_recommend_flags_only_for_simple_bundles() {
    let mut env = TestEnv::new();
    env.with_config("[presets.with-context]\nharness='codex'\nmodel='sol'\neffort='high'\nextra_args=['--context']\n");
    let out = env.rhand_bare().args(["list", "presets"]).output().unwrap();
    assert!(out.status.success());
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text
        .lines()
        .find(|l| l.starts_with("codex-high "))
        .unwrap()
        .contains("prefer: -m gpt -e high --perms native"));
    assert!(!text
        .lines()
        .find(|l| l.starts_with("with-context "))
        .unwrap()
        .contains("prefer:"));
    let out = env
        .rhand_bare()
        .args(["list", "presets", "--json"])
        .output()
        .unwrap();
    let presets: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(presets["codex-high"].get("prefer").is_none());
}

#[test]
fn mcp_shell_launches_return_the_same_ack_text() {
    let mut env = TestEnv::new();
    env.with_config("[harnesses.shell]\nbin='/bin/sh'\nargs=['-c','{prompt}']\nprompt='arg'\noutput='text'\nsuccess='exit_code'\n");
    for tool in ["rhand_run", "rhand_start"] {
        let wire = format!(
            "{}\n{}\n",
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
                "protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"flags-e2e","version":"1"}}}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{
                "name":tool,"arguments":{"harness":"shell","perms":"native","prompt":"printf ok"}}})
        );
        let out = env
            .rhand_bare()
            .args(["mcp", "--max-perms", "yolo"])
            .write_stdin(wire)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let reply = String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .find(|v| v["id"] == 2)
            .unwrap();
        assert_eq!(reply["result"]["isError"], false, "{reply}");
        let payload = &reply["result"]["structuredContent"];
        let id = payload["run_id"].as_str().unwrap();
        assert_eq!(payload["ack"], format!("rhand: run_id={id} shell/- e=- perms=native t=3600s | dflt: model(native),effort(native),t(defaults) | stop: rhand cancel {id}"));
        if tool == "rhand_start" {
            let out = env
                .rhand_bare()
                .args(["wait", id, "--timeout", "10"])
                .output()
                .unwrap();
            assert!(out.status.success());
        }
    }
}

#[test]
fn detached_streamed_and_fanout_shell_launches_each_ack_once() {
    let mut env = TestEnv::new();
    env.with_config("[harnesses.shell]\nbin='/bin/sh'\nargs=['-c','{prompt}']\nprompt='arg'\noutput='text'\nsuccess='exit_code'\n[presets.first]\nharness='shell'\n[presets.second]\nharness='shell'\n");
    for (flags, count, detached) in [
        (vec!["-H", "shell", "--stream"], 1, false),
        (vec!["-H", "shell", "--detach"], 1, true),
        (vec!["-c", "first", "-c", "second"], 2, false),
        (vec!["-c", "first", "-c", "second", "--detach"], 2, true),
    ] {
        let out = env
            .rhand_bare()
            .arg("run")
            .args(flags)
            .arg("printf ok")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8(out.stderr).unwrap();
        let acks: Vec<_> = stderr
            .lines()
            .filter(|l| l.starts_with("rhand: run_id="))
            .collect();
        assert_eq!(acks.len(), count, "{stderr}");
        for ack in acks {
            assert!(
                ack.contains(" shell/- e=- perms=native t=3600s | dflt:"),
                "{ack}"
            );
            let id = ack.split("| stop: rhand cancel ").nth(1).unwrap();
            if detached {
                let out = env
                    .rhand_bare()
                    .args(["wait", id, "--timeout", "10"])
                    .output()
                    .unwrap();
                assert!(out.status.success());
            }
        }
    }
}

#[test]
fn retired_flash_aliases_and_preset_refuse_without_spawning_while_raw_id_works() {
    let env = TestEnv::new();
    let marker = env.path("spawned");
    let fake_agy = env.write(
        "fake-agy",
        &format!(
            "#!/bin/sh\nprintf spawned > '{}'\nexit 0\n",
            marker.display()
        ),
    );
    std::fs::set_permissions(&fake_agy, std::fs::Permissions::from_mode(0o700)).unwrap();

    for (args, expected_prefix) in [
        (
            vec!["describe", "-m", "flash", "x"],
            "model alias 'flash' is retired:",
        ),
        (
            vec!["describe", "-m", "gemini-flash", "x"],
            "model alias 'gemini-flash' is retired:",
        ),
        (
            vec!["describe", "-c", "gemini-flash-yolo", "x"],
            "preset 'gemini-flash-yolo' is retired:",
        ),
        (
            vec!["run", "-m", "flash", "--perms", "yolo", "x"],
            "model alias 'flash' is retired:",
        ),
        (
            vec!["run", "-c", "gemini-flash-yolo", "x"],
            "preset 'gemini-flash-yolo' is retired:",
        ),
    ] {
        let out = env
            .rhand_bare()
            .env("RHAND_AGY_BIN", &fake_agy)
            .args(&args)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}: {out:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(expected_prefix)
                && stderr.contains("carbon")
                && stderr.contains("hydrogen")
                && stderr.contains("neon"),
            "{args:?}: {stderr}"
        );
        assert!(!marker.exists(), "{args:?} must not spawn agy");
    }

    // `list models` and `list presets` retain retired entries only in JSON.
    let models_out = env.rhand_bare().args(["list", "models"]).output().unwrap();
    assert!(models_out.status.success());
    let models_text = String::from_utf8(models_out.stdout).unwrap();
    for name in ["flash", "gemini-flash"] {
        assert!(!models_text
            .lines()
            .any(|l| l.starts_with(&format!("{name} "))));
    }
    let models_json_out = env
        .rhand_bare()
        .args(["list", "models", "--json"])
        .output()
        .unwrap();
    assert!(models_json_out.status.success());
    let models_json: Value = serde_json::from_slice(&models_json_out.stdout).unwrap();
    assert!(models_json["flash"]["retired"].is_string());
    assert!(models_json["gemini-flash"]["retired"].is_string());
    assert!(models_json["carbon"].get("retired").is_none());

    let presets_json_out = env
        .rhand_bare()
        .args(["list", "presets", "--json"])
        .output()
        .unwrap();
    assert!(presets_json_out.status.success());
    let presets_json: Value = serde_json::from_slice(&presets_json_out.stdout).unwrap();
    assert!(presets_json["gemini-flash-yolo"]["retired"].is_string());
    assert!(presets_json["codex-high"].get("retired").is_none());

    // Raw -H agy -m gemini-3.8-flash-low is not an alias and stays accepted.
    let raw = describe(&env, &["-H", "agy", "-m", "gemini-3.8-flash-low", "x"]);
    assert_eq!(raw["request"]["harness"], "agy");
    assert_eq!(raw["request"]["model"], "gemini-3.8-flash-low");
}

#[test]
fn route_alone_implies_harness_and_minimax_api_allows_coding_plan_billing() {
    let env = TestEnv::new();

    let out = env
        .rhand_bare()
        .env("MINIMAX_API_KEY", "dummy")
        .args(["call", "describe", "--provider", "minimax", "x"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let plan: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(plan["admission"], "allowed", "{plan}");
    assert_eq!(plan["request"]["harness"], "api");
    assert_eq!(plan["provenance"]["harness"], "route:minimax");
    assert_eq!(plan["request"]["model"], "MiniMax-M4");
    assert_eq!(plan["provenance"]["model"], "route:minimax");
    assert_eq!(plan["request"]["effort"], "medium");
    assert_eq!(plan["provenance"]["effort"], "route:minimax");
    assert_eq!(plan["request"]["expected_served"], json!(["MiniMax-M4*"]));

    // Explicit -e low on --provider minimax is honored and keeps served_match.
    let out = env
        .rhand_bare()
        .env("MINIMAX_API_KEY", "dummy")
        .args([
            "call",
            "describe",
            "--provider",
            "minimax",
            "-e",
            "low",
            "x",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let low_plan: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(low_plan["request"]["effort"], "low");
    assert_eq!(low_plan["provenance"]["effort"], "cli");
    assert_eq!(
        low_plan["request"]["expected_served"],
        json!(["MiniMax-M4*"])
    );

    let out = env
        .rhand_bare()
        .env("MINIMAX_API_KEY", "dummy")
        .args([
            "call",
            "describe",
            "--provider",
            "minimax",
            "--require-billing",
            "coding_plan",
            "x",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let plan: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(plan["admission"], "allowed", "{plan}");
    assert_eq!(plan["request"]["harness"], "api");
    assert_eq!(plan["request"]["require_billing"], "coding_plan");
    assert_eq!(plan["route"]["effective_billing"], "coding_plan");
    let billing_check = plan["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "billing")
        .expect("billing check present");
    assert_eq!(billing_check["status"], "allowed", "{plan}");

    // A metered provider cannot satisfy a coding-plan requirement.
    let out = env
        .rhand_bare()
        .env("OPENAI_API_KEY", "dummy")
        .args([
            "call",
            "describe",
            "--provider",
            "openai",
            "-m",
            "MiniMax-M4",
            "--require-billing",
            "coding_plan",
            "x",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let refused: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(refused["admission"], "refused", "{refused}");
    let billing_check = refused["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "billing")
        .expect("billing check present");
    assert_eq!(billing_check["status"], "refused", "{refused}");
    assert_eq!(
        billing_check["failure"]["class"], "billing_mismatch",
        "{refused}"
    );
}

#[test]
fn agy_default_is_explicit_in_both_previews_and_billing_needs_a_declaration() {
    let env = TestEnv::new();
    let native = env.preview_binary();
    for (args, effort, source) in [
        (vec!["-H", "agy"], "high", "builtin"),
        (vec!["-H", "agy", "-e", "low"], "low", "cli"),
        (vec!["-H", "agy", "-e", "medium"], "medium", "cli"),
        (vec!["-H", "agy", "-e", "high"], "high", "cli"),
        (vec!["-H", "agy", "-e", "xhigh"], "xhigh", "cli"),
    ] {
        let plan = describe(&env, &args);
        assert_eq!(
            plan["request"]["model"],
            format!("gemini-4-hydrogen-{effort}")
        );
        assert_eq!(plan["request"]["effort"], effort);
        assert_eq!(plan["provenance"]["model"], "builtin");
        assert_eq!(plan["provenance"]["effort"], source);
    }
    let refused = env
        .rhand_bare()
        .args(["describe", "-H", "agy", "-e", "max"])
        .output()
        .unwrap();
    assert_eq!(refused.status.code(), Some(2));
    let diagnostic = String::from_utf8_lossy(&refused.stderr);
    assert!(
        diagnostic.contains("Hydrogen") && diagnostic.contains("low, medium, high, xhigh"),
        "{diagnostic}"
    );
    let plan = env
        .rhand_bare()
        .env("RHAND_AGY_BIN", &native)
        .args([
            "describe",
            "-H",
            "agy",
            "--perms",
            "yolo",
            "--require-billing",
            "subscription",
        ])
        .output()
        .unwrap();
    assert_eq!(plan.status.code(), Some(2));
    assert!(common::parse_json(&plan.stdout)["checks"]
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c["name"] == "billing" && c["status"] == "refused"));
    for (arguments, effort, source) in [
        (json!({"harness":"agy","perms":"yolo"}), "high", "builtin"),
        (
            json!({"harness":"agy","perms":"yolo","effort":"xhigh"}),
            "xhigh",
            "cli",
        ),
    ] {
        let args = json!({"jsonrpc":"2.0","method":"tools/call","id":1,"params":{"name":"rhand_describe","arguments":arguments}});
        let out = env
            .rhand_bare()
            .env("RHAND_AGY_BIN", &native)
            .args(["mcp", "--max-perms", "yolo"])
            .write_stdin(format!("{args}\n"))
            .output()
            .unwrap();
        let reply = common::parse_json(&out.stdout);
        let plan = &reply["result"]["structuredContent"];
        assert_eq!(
            plan["request"]["model"],
            format!("gemini-4-hydrogen-{effort}"),
            "{reply}"
        );
        assert_eq!(plan["request"]["effort"], effort);
        assert_eq!(plan["provenance"]["model"], "builtin");
        assert_eq!(plan["provenance"]["effort"], source);
    }
    assert!(!env.path("spawned").exists());
}

#[test]
fn agy_uses_hydrogen_whenever_no_model_is_selected() {
    let mut env = TestEnv::new();
    env.with_config(
        "[defaults]\nharness = 'agy'\n\
         [presets.custom]\nharness = 'agy'\n\
         [roles.custom]\npreset = 'custom'\ncontext_ceiling = 90000\n\
         [presets.named]\nmodel = 'carbon'\n\
         [routes.named]\nharness = 'agy'\nmodel = 'gemini-4-carbon-medium'\n",
    );
    for args in [vec![], vec!["-c", "custom"], vec!["--role", "custom"]] {
        let plan = describe(&env, &args);
        assert_eq!(plan["request"]["model"], "gemini-4-hydrogen-high");
        assert_eq!(plan["request"]["effort"], "high");
        assert_eq!(plan["provenance"]["model"], "builtin");
        assert_eq!(plan["provenance"]["effort"], "builtin");
    }
    let named_preset = describe(&env, &["-c", "named"]);
    assert_eq!(named_preset["request"]["model"], "gemini-4-carbon-medium");
    assert_eq!(named_preset["request"]["effort"], "medium");
    let named_route = describe(&env, &["--route", "named"]);
    assert_eq!(named_route["request"]["model"], "gemini-4-carbon-medium");
}
