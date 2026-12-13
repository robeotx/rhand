//! E2E: the MCP permission ceiling also bounds `perms: native`. Real `rhand mcp` + rhand-mock.
//! Contract: docs/ARCHITECTURE.md §5 (`rhand mcp`).
//!
//! Below a yolo ceiling: explicit `native` is refused (no run created); native from an omitted
//! `perms` or a preset is replaced by the ceiling level, with a warning; under a yolo ceiling
//! native passes with no permission flags.

mod common;

use common::TestEnv;
use serde_json::{json, Value};

const SID: &str = "44444444-5555-4666-8777-888888888888";

fn claude_ok() -> Vec<String> {
    vec![
        json!({"type":"system","subtype":"init","session_id":SID,"model":"claude-haiku-4-5-20251001","apiKeySource":"none"}).to_string(),
        json!({"type":"assistant","session_id":SID,"message":{"id":"m1","type":"message","role":"assistant",
               "model":"claude-haiku-4-5-20251001","content":[{"type":"text","text":"ok"}]}}).to_string(),
        json!({"type":"result","subtype":"success","is_error":false,"result":"ok","session_id":SID,
               "num_turns":1,"duration_ms":5,"usage":{"input_tokens":1,"output_tokens":1}}).to_string(),
    ]
}

fn init() -> Value {
    json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}})
}

/// An `rhand_run` call (blocks until the mock settles, so the record exists when the response lands).
fn run_call(args: Value) -> Value {
    json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"rhand_run","arguments":args}})
}

/// Send one `rhand_run` through `rhand mcp <extra>` and return its tool result plus the mock's
/// recorded argv (None when the mock never ran).
fn mcp_run(env: &TestEnv, extra: &[&str], args: Value) -> (Value, Option<Vec<String>>) {
    mcp_run_with(env, "claude", &[], extra, args)
}

/// `mcp_run` for another harness and/or extra environment (e.g. `RHAND_TRUST_PROJECT`).
fn mcp_run_with(
    env: &TestEnv,
    harness: &str,
    envs: &[(&str, &str)],
    extra: &[&str],
    args: Value,
) -> (Value, Option<Vec<String>>) {
    let rec = env.record_path("ceiling");
    let sc = env.scenario(
        "ceiling",
        json!({"stdout_lines": claude_ok(), "exit_code": 0, "record_to": rec}),
    );
    let input = format!("{}\n{}\n", init(), run_call(args));
    let mut cmd = env.rhand(harness, &sc);
    cmd.envs(envs.iter().copied());
    let out = cmd
        .arg("mcp")
        .args(extra)
        .write_stdin(input)
        .output()
        .unwrap();
    let resp: Vec<Value> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    let r = resp.into_iter().find(|r| r["id"] == 2).unwrap_or_else(|| {
        panic!(
            "no response to rhand_run; stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        )
    });
    let argv = rec
        .exists()
        .then(|| common::record_args(&common::read_record(&rec)));
    (r["result"].clone(), argv)
}

fn run_dirs(env: &TestEnv) -> usize {
    std::fs::read_dir(env.home.join("runs"))
        .map(|d| d.count())
        .unwrap_or(0)
}

fn gate_receipt(env: &TestEnv, run: Value) -> (String, String) {
    let retained: rhand_core::RunRequest = serde_json::from_value(run).unwrap();
    let source = rhand_runtime::store::RunStore::at(env.home.join("runs"))
        .create(&retained)
        .unwrap();
    // Rebase the recorded R05 Codex result onto this isolated store.
    let mut result: Value =
        serde_json::from_slice(include_bytes!("fixtures/resume-codex-result.json")).unwrap();
    let native = result["native_session_id"].as_str().unwrap().to_owned();
    result["run_id"] = json!(source.run_id);
    result["run_dir"] = json!(source.dir);
    source
        .write_result(&serde_json::from_value(result).unwrap())
        .unwrap();
    (source.run_id, native)
}

fn gate_fifo(path: &std::path::Path) {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};

    // Opening this private file for reading blocks until a writer arrives.
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let fifo = CString::new(path.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
}

fn gate_response(env: &TestEnv, tool: &str, args: &Value, ceiling: &str) -> Result<Value, String> {
    let call = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":tool,"arguments":args}});
    let output = env
        .rhand_bare()
        .env("RHAND_CODEX_BIN", "/bin/true")
        .env("RHAND_TRUST_PROJECT", "1")
        .args(["mcp", "--max-perms", ceiling])
        .timeout(std::time::Duration::from_secs(4))
        .write_stdin(format!("{call}\n"))
        .output()
        .map_err(|error| error.to_string())?;
    if !output.status.success() {
        return Err(format!("MCP blocked or exited: {output:?}"));
    }
    let response: Value =
        serde_json::from_slice(&output.stdout).map_err(|error| format!("{error}: {output:?}"))?;
    Ok(response["result"].clone())
}

fn gate_started(env: &TestEnv, result: &Value, before: usize) {
    let run_id = result["structuredContent"]["run_id"]
        .as_str()
        .unwrap_or_else(|| panic!("{result}"));
    assert_eq!(run_dirs(env), before + 1);
    let settled = env.rhand_bare().args(["wait", run_id]).output().unwrap();
    let result = common::parse_result(&settled.stdout);
    assert_eq!(result.run_id, run_id);
    assert_eq!(result.exit.code, Some(0), "{result:?}");
}

#[test]
fn launch_ceiling_entry_matrix() {
    use sha2::{Digest, Sha256};
    use std::fs;

    const CANARY: &str = "fixture-opaque-value-7xQRm";
    const RESTORE_REFUSAL: &str =
        "prior native arguments contain redacted values whose source cannot be reconstructed";
    let inline = format!(r#"model_providers.local.http_headers={{"X-Example"="{CANARY}"}}"#);
    for (path, selector) in [
        ("fresh", None),
        ("native-id", Some("resume")),
        ("run-id", Some("resume_run")),
        ("restore", Some("resume_run")),
    ] {
        for fixture in ["fifo", "canary", "admitted"] {
            let cell = format!("{path}/{fixture}");
            let restore = path == "restore";
            let admitted = fixture == "admitted";
            let restored_args = if fixture == "fifo" {
                vec![]
            } else {
                vec!["-c", &inline]
            };
            let mut env = TestEnv::new();
            let redirected = env.path("redirected-codex");
            env.with_config(&format!(
                "[presets.gate-args]\nmodel = 'gpt-6-luna'\nextra_args = {}\n\
                 [presets.gate-route]\nmodel = 'gpt-6-luna'\nroute = 'redirected'\n\
                 [routes.redirected]\nharness = 'codex'\n[routes.redirected.env]\nCODEX_HOME = '{}'",
                json!(restored_args),
                redirected.display(),
            ));
            let mut args = json!({"prompt":"continue","model":"gpt-6-luna"});
            let retained_perms = path == "run-id" && fixture == "fifo";
            let mut expected = if fixture == "fifo" {
                "CODEX_HOME"
            } else {
                "preset 'gate-args'"
            };
            if !restore && !admitted && !retained_perms {
                args["preset"] = json!(if fixture == "fifo" {
                    "gate-route"
                } else {
                    "gate-args"
                });
            }
            let mut settings = env.work.join(".codex/config.toml");
            if fixture == "fifo" && !restore && !retained_perms {
                settings = redirected.join("config.toml");
            }
            if !admitted {
                gate_fifo(&settings);
            }
            if let Some(selector) = selector {
                let mut retained = json!({"prompt":"source","harness":"codex","model":"gpt-6-luna", "cwd":env.work,"perms":"workspace-write"});
                if retained_perms {
                    retained["perms"] = json!("yolo");
                    expected = "above this MCP server's ceiling";
                }
                if restore {
                    retained["preset"] = json!("gate-args");
                    retained["extra_args"] = json!(["-c", inline.replace(CANARY, "<redacted>")]);
                    let next_cwd = env.path("next-cwd");
                    fs::create_dir(&next_cwd).unwrap();
                    args["cwd"] = json!(next_cwd);
                    if fixture == "fifo" {
                        expected = RESTORE_REFUSAL;
                    }
                }
                let (source, native) = gate_receipt(&env, retained);
                if restore {
                    let digest = Sha256::digest(serde_json::to_vec(&restored_args).unwrap());
                    fs::write(
                        env.home
                            .join("runs")
                            .join(&source)
                            .join("resume-policy.json"),
                        json!({"authority":{},"preset_args":format!("{digest:x}")}).to_string(),
                    )
                    .unwrap();
                }
                args[selector] = json!(if selector == "resume" { native } else { source });
            }
            let ceiling = if restore && admitted {
                "yolo"
            } else {
                "workspace-write"
            };
            let tools: &[&str] = if admitted {
                &["rhand_describe", "rhand_start"]
            } else {
                &["rhand_describe", "rhand_run", "rhand_start"]
            };
            for tool in tools {
                let before = run_dirs(&env);
                let result = gate_response(&env, tool, &args, ceiling)
                    .unwrap_or_else(|error| panic!("{cell}/{tool}: {error}"));
                let payload = &result["structuredContent"];
                if admitted {
                    assert_ne!(result["isError"], true, "{cell}/{tool}: {result}");
                    if *tool == "rhand_describe" {
                        assert_eq!(payload["admission"], "allowed", "{cell}/{tool}: {result}");
                        assert_eq!(run_dirs(&env), before);
                    } else {
                        gate_started(&env, &result, before);
                    }
                } else {
                    assert_eq!(result["isError"], true, "{cell}/{tool}: {result}");
                    assert!(
                        payload["error"]
                            .as_str()
                            .is_some_and(|error| error.contains(expected)),
                        "{cell}/{tool}: {result}"
                    );
                    if fixture == "canary" {
                        assert!(
                            payload["error"]
                                .as_str()
                                .unwrap()
                                .contains("Remove them from that preset"),
                            "{cell}/{tool}: {result}"
                        );
                    }
                    for representation in [&result["content"], payload] {
                        assert!(
                            !representation.to_string().contains(CANARY),
                            "{cell}/{tool}: {result}"
                        );
                    }
                    assert_eq!(run_dirs(&env), before, "{cell}/{tool}");
                }
            }
            eprintln!("{cell}: passed");
        }
    }
}

#[test]
fn launch_ceiling_precedes_persona_and_role_policy_reads() {
    use sha2::{Digest, Sha256};

    let mut failures = Vec::new();
    for path in ["fresh", "native-id", "run-id", "restore"] {
        for fixture in ["persona", "retained-persona", "policy"] {
            if fixture == "retained-persona" && !matches!(path, "run-id" | "restore") {
                continue;
            }
            let mut env = TestEnv::new();
            let inline =
                r#"model_providers.local.http_headers={"X-Example"="fixture-opaque-restore"}"#;
            let extra_args = ["-c", inline];
            env.with_config(&format!(
                "role_ceilings_file = '{}'\n[roles.denied]\nmodel = 'gpt-6-luna'\nperms = 'yolo'\n\
                 [presets.restore]\nmodel = 'gpt-6-luna'\nextra_args = {}",
                env.path("missing-role-policy.json").display(),
                json!(extra_args),
            ));
            let mut args = json!({"prompt":"continue","model":"gpt-6-luna","perms":"yolo"});
            let mut retained = json!({"prompt":"source","harness":"codex","model":"gpt-6-luna","cwd":env.work,"perms":"workspace-write"});
            let persona = env.work.join(".claude/agents/reviewer.md");
            match fixture {
                "persona" => {
                    gate_fifo(&persona);
                    args["persona"] = json!("reviewer");
                }
                "retained-persona" => {
                    gate_fifo(&persona);
                    retained["persona"] = json!({"name":"reviewer","system_prompt":"Review changes.","source":persona});
                }
                _ => {
                    args.as_object_mut().unwrap().remove("perms");
                    args["role"] = json!("denied");
                }
            }
            if path == "restore" {
                retained["preset"] = json!("restore");
                retained["extra_args"] =
                    json!(["-c", inline.replace("fixture-opaque-restore", "<redacted>")]);
            }
            if path != "fresh" {
                let (source, native) = gate_receipt(&env, retained);
                if path == "restore" {
                    let digest = Sha256::digest(serde_json::to_vec(&extra_args).unwrap());
                    env.write(
                        &format!("home/runs/{source}/resume-policy.json"),
                        &json!({"authority":{},"preset_args":format!("{digest:x}")}).to_string(),
                    );
                }
                if path == "native-id" {
                    args["resume"] = json!(native);
                } else {
                    args["resume_run"] = json!(source);
                }
            }
            let before = run_dirs(&env);
            for tool in ["rhand_describe", "rhand_run", "rhand_start"] {
                let reply = gate_response(&env, tool, &args, "workspace-write");
                if !reply.as_ref().is_ok_and(|result| {
                    result["isError"] == true
                        && result["structuredContent"]["error"]
                            .as_str()
                            .is_some_and(|message| message.contains("ceiling 'workspace-write'"))
                }) || run_dirs(&env) != before
                {
                    failures.push(format!("{path}/{fixture}/{tool}: {reply:?}"));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn launch_ceiling_admits_a_regular_persona() {
    let mut env = TestEnv::new();
    env.with_config("");
    let body = "Review the changes.";
    env.write("work/.claude/agents/reviewer.md", body);
    let args = json!({"prompt":"review","model":"gpt-6-luna","persona":"reviewer"});
    let preview = gate_response(&env, "rhand_describe", &args, "workspace-write").unwrap();
    let payload = &preview["structuredContent"];
    assert_eq!(payload["admission"], "allowed", "{preview}");
    let persona = &payload["request"]["persona"];
    assert_eq!(persona["name"], "reviewer", "{preview}");
    assert_eq!(persona["system_prompt"]["bytes"], body.len(), "{preview}");
    let start = gate_response(&env, "rhand_start", &args, "workspace-write").unwrap();
    gate_started(&env, &start, 0);
}

#[test]
fn launch_ceiling_distinguishes_run_id_native_permission_sources() {
    const PROMPT_CANARY: &str = "fixture-opaque-resume-prompt-6nRw";
    let mut failures = Vec::new();
    for (case, retained, stored_source, selected, admitted) in [
        (
            "new preset",
            "workspace-write",
            None,
            json!({"preset":"native-review"}),
            true,
        ),
        (
            "new role",
            "native",
            None,
            json!({"role":"native-review"}),
            true,
        ),
        ("retained", "native", None, json!({}), false),
        (
            "retained preset provenance",
            "native",
            Some("preset:native-review"),
            json!({"preset":"model-only"}),
            false,
        ),
        (
            "explicit",
            "workspace-write",
            None,
            json!({"perms":"native"}),
            false,
        ),
    ] {
        let mut env = TestEnv::new();
        env.with_config("[presets.native-review]\nperms = 'native'\n[presets.model-only]\nmodel = 'gpt-6-luna'\n[roles.native-review]\nmodel = 'gpt-6-luna'\nperms = 'native'\ncontext_ceiling = 90000");
        let mut receipt = json!({"prompt":PROMPT_CANARY,"harness":"codex","model":"gpt-6-luna","cwd":env.work,"perms":retained});
        if let Some(source) = stored_source {
            receipt["preset"] = json!("native-review");
            receipt["provenance"] = json!({"perms":source});
        }
        let (run, _) = gate_receipt(&env, receipt);
        if let Some(source) = stored_source {
            let saved =
                std::fs::read(env.home.join("runs").join(&run).join("request.json")).unwrap();
            assert_eq!(common::parse_json(&saved)["provenance"]["perms"], source);
        }
        let mut args = selected;
        args["prompt"] = json!(PROMPT_CANARY);
        args["resume_run"] = json!(run);
        let reply = gate_response(&env, "rhand_describe", &args, "workspace-write").unwrap();
        let preview = &reply["structuredContent"];
        if admitted {
            if preview["admission"] != "allowed"
                || preview["request"]["perms"] != "workspace-write"
                || !warnings(&reply)
                    .iter()
                    .any(|warning| warning.contains(SUBSTITUTION))
            {
                failures.push(format!("{case}: {reply}"));
                continue;
            }
            let start = gate_response(&env, "rhand_start", &args, "workspace-write").unwrap();
            gate_started(&env, &start, 1);
        } else {
            let start = gate_response(&env, "rhand_start", &args, "workspace-write").unwrap();
            for result in [&reply, &start] {
                if result["isError"] != true
                    || !result["structuredContent"]["error"]
                        .as_str()
                        .is_some_and(|message| message.contains("perms 'native' is not allowed"))
                    || result["content"].to_string().contains(PROMPT_CANARY)
                    || result["structuredContent"]
                        .to_string()
                        .contains(PROMPT_CANARY)
                    || run_dirs(&env) != 1
                {
                    failures.push(format!("{case}: {result}"));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

fn warnings(result: &Value) -> Vec<String> {
    result["structuredContent"]["warnings"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|w| w.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

const SUBSTITUTION: &str = "perms native -> workspace-write under the MCP ceiling";

#[test]
fn explicit_native_under_the_default_ceiling_is_refused_and_creates_no_run() {
    let env = TestEnv::new();
    let (r, argv) = mcp_run(
        &env,
        &[],
        json!({"prompt":"x","harness":"claude","perms":"native"}),
    );
    assert_eq!(r["isError"], true, "{r}");
    let msg = r["content"][0]["text"].as_str().unwrap();
    for needle in [
        "ceiling 'workspace-write'",
        "the harness's own default, which rhand cannot bound",
        "rhand mcp --max-perms yolo",
        "[mcp] max_perms = \"yolo\"",
    ] {
        assert!(msg.contains(needle), "missing {needle:?}: {msg}");
    }
    assert!(argv.is_none(), "the harness was spawned");
    assert_eq!(run_dirs(&env), 0, "a run dir was created");
}

#[test]
fn omitted_perms_run_at_the_ceiling_with_the_adapters_flags_and_a_warning() {
    let env = TestEnv::new();
    let (r, argv) = mcp_run(&env, &[], json!({"prompt":"x","harness":"claude"}));
    assert_eq!(r["isError"], false, "{r}");
    let argv = argv.expect("mock record");
    assert!(
        common::has_pair(&argv, "--permission-mode", "acceptEdits"),
        "{argv:?}"
    );
    assert!(warnings(&r).iter().any(|w| w.contains(SUBSTITUTION)), "{r}");
    assert_eq!(r["structuredContent"]["perms"], "workspace-write", "{r}");

    // A lower operator ceiling substitutes that level instead.
    let env = TestEnv::new();
    let (r, argv) = mcp_run(
        &env,
        &["--max-perms", "read-only"],
        json!({"prompt":"x","harness":"claude"}),
    );
    assert_eq!(r["isError"], false, "{r}");
    assert!(common::has_pair(
        &argv.unwrap(),
        "--permission-mode",
        "plan"
    ));
    assert!(warnings(&r)
        .iter()
        .any(|w| w.contains("perms native -> read-only under the MCP ceiling")));
}

#[test]
fn explicit_native_under_a_yolo_ceiling_passes_no_permission_flags() {
    let env = TestEnv::new();
    let (r, argv) = mcp_run(
        &env,
        &["--max-perms", "yolo"],
        json!({"prompt":"x","harness":"claude","perms":"native"}),
    );
    assert_eq!(r["isError"], false, "{r}");
    let argv = argv.expect("mock record");
    assert!(
        !argv
            .iter()
            .any(|a| a == "--permission-mode" || a == "--dangerously-skip-permissions"),
        "{argv:?}"
    );
    assert!(
        !warnings(&r).iter().any(|w| w.contains("perms native ->")),
        "{r}"
    );
}

#[test]
fn a_preset_that_says_native_is_replaced_with_a_warning() {
    let mut env = TestEnv::new();
    env.with_config("[presets.nat]\nharness = \"claude\"\nperms = \"native\"\n");
    let (r, argv) = mcp_run(&env, &[], json!({"prompt":"x","preset":"nat"}));
    assert_eq!(r["isError"], false, "{r}");
    assert!(common::has_pair(
        &argv.expect("mock record"),
        "--permission-mode",
        "acceptEdits"
    ));
    assert!(warnings(&r).iter().any(|w| w.contains(SUBSTITUTION)), "{r}");
}

#[test]
fn explicit_levels_above_the_ceiling_are_still_refused() {
    let env = TestEnv::new();
    let (r, argv) = mcp_run(
        &env,
        &["--max-perms", "read-only"],
        json!({"prompt":"x","harness":"claude","perms":"workspace-write"}),
    );
    assert_eq!(r["isError"], true, "{r}");
    assert!(r["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("ceiling 'read-only'"));
    assert!(argv.is_none());
    assert_eq!(run_dirs(&env), 0);
}

/// Run `rhand mcp <extra>` with the given stdin and return the raw output.
fn mcp_raw(env: &TestEnv, extra: &[&str], stdin: &str) -> std::process::Output {
    let sc = env.scenario("raw", json!({"stdout_lines": claude_ok(), "exit_code": 0}));
    env.rhand("claude", &sc)
        .arg("mcp")
        .args(extra)
        .write_stdin(stdin.to_string())
        .output()
        .unwrap()
}

#[test]
fn a_native_ceiling_fails_at_startup_naming_the_flag() {
    let env = TestEnv::new();
    let out = mcp_raw(&env, &["--max-perms", "native"], &format!("{}\n", init()));
    assert!(
        !out.status.success(),
        "server started with a native ceiling"
    );
    assert!(
        out.stdout.is_empty(),
        "protocol output before failing: {:?}",
        out.stdout
    );
    let err = String::from_utf8_lossy(&out.stderr);
    for needle in [
        "'native'",
        "--max-perms flag",
        "cannot be a bound",
        "read-only, workspace-write",
    ] {
        assert!(err.contains(needle), "missing {needle:?}: {err}");
    }
}

#[test]
fn a_native_ceiling_in_config_fails_at_startup_naming_the_config() {
    let mut env = TestEnv::new();
    env.with_config("[mcp]\nmax_perms = \"native\"\n");
    let out = mcp_raw(&env, &[], &format!("{}\n", init()));
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("[mcp] max_perms") && err.contains("cannot be a bound"),
        "{err}"
    );
    // The flag overrides the config value, so the server starts.
    let out = mcp_raw(
        &env,
        &["--max-perms", "read-only"],
        &format!("{}\n", init()),
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn the_substitution_is_persisted_in_the_request_and_visible_to_rhand_result() {
    let env = TestEnv::new();
    let sc = env.scenario(
        "persist",
        json!({"stdout_lines": claude_ok(), "exit_code": 0}),
    );
    let call = |id: u64, name: &str, args: Value| json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":args}});
    // First process: run once (omitted perms). Second process: fetch the stored result by id.
    let run = |msgs: Vec<Value>| -> Vec<Value> {
        let input: String = msgs.iter().map(|m| format!("{m}\n")).collect();
        let out = env
            .rhand("claude", &sc)
            .arg("mcp")
            .write_stdin(input)
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    };
    let r1 = run(vec![
        init(),
        call(2, "rhand_run", json!({"prompt":"x","harness":"claude"})),
    ]);
    let r1 = r1.iter().find(|r| r["id"] == 2).unwrap()["result"].clone();
    assert_eq!(r1["isError"], false, "{r1}");
    let run_id = r1["structuredContent"]["run_id"]
        .as_str()
        .unwrap()
        .to_string();
    let r2 = run(vec![
        init(),
        call(2, "rhand_result", json!({"run_id": run_id})),
    ]);
    let r2 = r2.iter().find(|r| r["id"] == 2).unwrap()["result"].clone();
    assert_eq!(
        r2["structuredContent"]["tags"]["rhand_perms_substituted"], "native->workspace-write",
        "{r2}"
    );
    assert_eq!(r2["structuredContent"]["perms"], "workspace-write");
    let req: Value = serde_json::from_str(
        &std::fs::read_to_string(env.home.join("runs").join(&run_id).join("request.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        req["tags"]["rhand_perms_substituted"], "native->workspace-write",
        "{req}"
    );
}

#[test]
fn mcp_help_states_the_native_rule() {
    let env = TestEnv::new();
    let out = env.rhand_bare().args(["mcp", "--help"]).output().unwrap();
    let help = String::from_utf8_lossy(&out.stdout);
    assert!(
        help.contains("rhand cannot bound") && help.contains("a ceiling of native is invalid"),
        "{help}"
    );
}

#[test]
fn a_preset_with_native_passthrough_is_refused_below_yolo_before_any_launch() {
    // the lower explicit level must not launder the preset's extra_args.
    // Refusal happens before spawn, so no harness runs in this test.
    let mut env = TestEnv::new();
    env.with_config(
        "[presets.unsafe]\nharness='claude'\nperms='yolo'\nextra_args=['--max-turns','2']\n",
    );
    for tool_args in [
        json!({"prompt":"x","preset":"unsafe","perms":"read-only"}),
        json!({"prompt":"x","preset":"unsafe"}),
    ] {
        let (r, argv) = mcp_run(&env, &["--max-perms", "read-only"], tool_args);
        assert_eq!(r["isError"], true, "{r}");
        let msg = r["content"][0]["text"].as_str().unwrap();
        assert!(!msg.contains("--max-turns"), "{msg}");
        for needle in [
            "preset 'unsafe'",
            "Remove them from that preset",
            "rhand cannot verify native arguments against the ceiling 'read-only'",
            "rhand mcp --max-perms yolo",
        ] {
            assert!(msg.contains(needle), "missing {needle:?}: {msg}");
        }
        assert!(argv.is_none(), "the harness was spawned");
        assert_eq!(run_dirs(&env), 0, "a run dir was created");
    }
    let (r, argv) = mcp_run(
        &env,
        &["--max-perms", "yolo"],
        json!({"prompt":"x","preset":"unsafe","perms":"read-only"}),
    );
    assert_eq!(r["isError"], true, "{r}");
    assert_eq!(
        r["structuredContent"]["failure"]["native_code"], "read_only_args",
        "{r}"
    );
    assert!(argv.is_none());
    assert_eq!(run_dirs(&env), 0);
}

#[test]
fn a_fully_trusted_project_preset_cannot_smuggle_passthrough_past_the_default_ceiling() {
    let mut env = TestEnv::new();
    env.with_config(""); // RHAND_NO_USER_CONFIG would also skip the project file
    env.write(
        "work/.rhand.toml",
        "[presets.unsafe]\nharness = \"claude\"\nperms = \"native\"\nextra_args = [\"--dangerously-skip-permissions\"]\n",
    );
    let (r, argv) = mcp_run_with(
        &env,
        "claude",
        &[("RHAND_TRUST_PROJECT", "full")],
        &[],
        json!({"prompt":"x","preset":"unsafe"}),
    );
    assert_eq!(r["isError"], true, "{r}");
    let message = r["content"][0]["text"].as_str().unwrap();
    assert!(
        message.contains("native arguments (from preset 'unsafe')"),
        "{r}"
    );
    assert!(!message.contains("--dangerously-skip-permissions"), "{r}");
    assert!(argv.is_none());
    assert_eq!(run_dirs(&env), 0);
}

#[test]
fn the_codex_resume_passthrough_variant_is_refused_too() {
    let mut env = TestEnv::new();
    env.with_config("[presets.unsafe]\nharness = \"codex\"\nperms = \"yolo\"\nextra_args = [\"-c\", \"sandbox_mode=\\\"danger-full-access\\\"\"]\n");
    let (r, argv) = mcp_run_with(
        &env,
        "codex",
        &[],
        &["--max-perms", "read-only"],
        json!({"prompt":"x","preset":"unsafe","perms":"read-only","resume":"mock-session"}),
    );
    assert_eq!(r["isError"], true, "{r}");
    let message = r["content"][0]["text"].as_str().unwrap();
    assert!(
        message.contains("native arguments (from preset 'unsafe')"),
        "{r}"
    );
    assert!(!message.contains("danger-full-access"), "{r}");
    assert!(argv.is_none());
    assert_eq!(run_dirs(&env), 0);
}

#[test]
fn a_route_that_redirects_the_native_config_dir_is_refused_below_yolo() {
    let mut env = TestEnv::new();
    env.with_config("[routes.redir]\nharness = \"claude\"\nbilling = \"coding_plan\"\nenv = { CLAUDE_CONFIG_DIR = \"/tmp/elsewhere\" }\n");
    let (r, argv) = mcp_run(
        &env,
        &[],
        json!({"prompt":"x","harness":"claude","route":"redir","perms":"read-only"}),
    );
    assert_eq!(r["isError"], true, "{r}");
    let msg = r["content"][0]["text"].as_str().unwrap();
    assert!(
        msg.contains("route 'redir'") && msg.contains("CLAUDE_CONFIG_DIR"),
        "{msg}"
    );
    assert!(argv.is_none());
}

#[test]
fn under_a_yolo_ceiling_passthrough_is_applied_and_the_result_says_so() {
    // Mock harness justified: this asserts the argv rhand builds before spawn (the admission path),
    // which cannot be observed without a recording child.
    let mut env = TestEnv::new();
    env.with_config("[presets.unsafe]\nharness='claude'\nextra_args=['--max-turns','2']\n");
    let (r, argv) = mcp_run(
        &env,
        &["--max-perms", "yolo"],
        json!({"prompt":"x","preset":"unsafe","perms":"workspace-write"}),
    );
    assert_eq!(r["isError"], false, "{r}");
    let argv = argv.expect("mock record");
    assert!(common::has_pair(&argv, "--max-turns", "2"), "{argv:?}");
    assert!(
        warnings(&r)
            .iter()
            .any(|w| w.contains("may override perms 'workspace-write'")
                && w.contains("--max-turns 2")),
        "{r}"
    );
}
