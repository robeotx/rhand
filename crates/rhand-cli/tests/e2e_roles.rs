//! Offline role coverage through the real rhand binary.
mod common;

use common::{parse_json, TestEnv};
use rhand_core::RunRequest;
use rhand_runtime::{RunStore, SessionIndexEntry};
use serde_json::json;
use std::process::Output;

const ROLE: &str = "[roles.lead]\npreset = 'luna'\n";
const PRESET: &str = "\n[presets.luna]\nharness = 'codex'\nmodel = 'gpt-6-luna'\neffort = 'low'\n";
const POLICY: &str = include_str!("fixtures/resume-policy.json");

fn cli(env: &TestEnv, args: &[&str]) -> Output {
    env.rhand_bare()
        .env("RHAND_CODEX_BIN", "/bin/true")
        .args(args)
        .output()
        .unwrap()
}

fn checked(output: Output) -> (serde_json::Value, String) {
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        output.status.success(),
        "{stderr}\n{}",
        String::from_utf8_lossy(&output.stdout)
    );
    (parse_json(&output.stdout), stderr)
}

fn config(env: &mut TestEnv, ceiling: u64) {
    env.with_config(&format!(
        "{ROLE}context_ceiling = {ceiling}\nreserve_tokens = 1\n{PRESET}"
    ));
}

#[test]
fn real_binary_lists_inline_and_owner_file_ceilings() {
    let mut env = TestEnv::new();
    let (list, _) = checked(cli(&env, &["list", "roles", "--json"]));
    assert_eq!(list, json!({"schema":"rhand.roles/v1","roles":{}}));
    config(&mut env, 60_000);
    let (list, _) = checked(cli(&env, &["list", "roles", "--json"]));
    assert_eq!(list["schema"], "rhand.roles/v1");
    let lead = &list["roles"]["lead"];
    assert_eq!(lead["preset"], "luna");
    assert_eq!(lead["context_ceiling"], 60_000);
    assert_eq!(lead["reserve_tokens"], 1);
    assert_eq!(lead["on_ceiling"], "advise");
    assert_eq!(lead["ceiling_source"], "user_config");
    let output = cli(&env, &["list", "roles"]);
    assert!(output.status.success(), "{output:?}");
    let line = String::from_utf8(output.stdout).unwrap();
    assert_eq!(line.lines().count(), 1, "{line}");
    assert!(
        line.contains("lead") && line.contains("60000") && line.contains("user_config"),
        "{line}"
    );

    // Copy the owner policy fixture to a temp path. Never resolve the live policy.
    let policy = env.write("policy.json", POLICY);
    env.with_config(&format!(
        "role_ceilings_file = '{path}'\n{ROLE}memory_floor_mib = 4096\n{PRESET}",
        path = policy.display()
    ));
    let (list, _) = checked(cli(&env, &["list", "roles", "--json"]));
    let lead = &list["roles"]["lead"];
    assert_eq!(lead["context_ceiling"], 450_000);
    assert_eq!(lead["reserve_tokens"], 50_000);
    assert_eq!(lead["memory_floor_mib"], 4096);
    assert_eq!(lead["ceiling_source"], policy.to_string_lossy().as_ref());
    let output = cli(&env, &["list", "roles"]);
    assert!(output.status.success(), "{output:?}");
    let line = String::from_utf8(output.stdout).unwrap();
    assert_eq!(line.lines().count(), 1, "{line}");
    assert!(
        line.contains("450000")
            && line.contains("50000")
            && line.contains("4096")
            && line.contains(policy.to_str().unwrap()),
        "{line}"
    );
}

#[test]
fn real_binary_role_resolution_and_teaching_errors() {
    let mut env = TestEnv::new();
    let role_dir = env.path("personas");
    for name in ["role-persona", "preset-persona", "flag-persona"] {
        env.write(
            &format!("personas/{name}.md"),
            &format!("Instructions for {name}.\n"),
        );
    }
    env.with_config(&format!(
        "persona_dirs = ['{}']\n{ROLE}context_ceiling = 100000\npersona = 'role-persona'\n{PRESET}persona = 'preset-persona'\n",
        role_dir.display(),
    ));
    let (plan, _) = checked(cli(&env, &["describe", "--role", "lead"]));
    let req = &plan["request"];
    assert_eq!(req["role"], "lead");
    assert_eq!(req["preset"], "luna");
    assert_eq!(req["effort"], "low");
    assert_eq!(req["persona"]["name"], "role-persona");
    assert_eq!(req["tags"]["role"], "lead");
    assert_eq!(req["provenance"]["role"], "cli");
    assert_eq!(req["provenance"]["persona"], "role:lead");
    let (plan, _) = checked(cli(
        &env,
        &[
            "describe",
            "--role",
            "lead",
            "--persona",
            "flag-persona",
            "-e",
            "medium",
            "--tag",
            "role=lead",
        ],
    ));
    assert_eq!(plan["request"]["persona"]["name"], "flag-persona");
    assert_eq!(plan["request"]["effort"], "medium");
    let (plan, _) = checked(cli(
        &env,
        &["describe", "-H", "codex", "--tag", "role=lead"],
    ));
    assert!(plan["request"].get("role").is_none());
    for (args, expected) in [
        (
            vec!["describe", "--role", "missing"],
            vec!["unknown role", "lead"],
        ),
        (
            vec!["describe", "--role", "lead", "-c", "luna"],
            vec!["role", "preset"],
        ),
        (
            vec!["describe", "--role", "lead", "--tag", "role=other"],
            vec!["role", "other", "lead"],
        ),
        (
            vec![
                "describe",
                "--role",
                "lead",
                "--tag",
                "role=other",
                "--tag",
                "role=lead",
            ],
            vec!["role", "other", "lead"],
        ),
    ] {
        let output = cli(&env, &args);
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        for needle in expected {
            assert!(stderr.contains(needle), "{stderr}");
        }
    }
}

fn codex_receipt(env: &TestEnv) -> (String, String, u64) {
    codex_receipt_in(
        env,
        "codex",
        Some("lead"),
        Some(".mock-native-homes/codex"),
        41,
    )
}

fn codex_receipt_in(
    env: &TestEnv,
    harness: &str,
    role: Option<&str>,
    home: Option<&str>,
    timeout: u64,
) -> (String, String, u64) {
    // Real settled Codex result from R05 full-first:paid_codex_context_reactive_interrupt.
    // Rebase store identity/paths and add R43 request metadata; keep native context unchanged.
    let mut result = parse_json(include_bytes!("fixtures/resume-codex-result.json"));
    let native = result["native_session_id"].as_str().unwrap().to_owned();
    let input = result["context"]["input_tokens"].as_u64().unwrap();
    let store = RunStore::at(env.home.join("runs"));
    let handle = store.create(&serde_json::from_value::<RunRequest>(json!({
        "prompt": "fixture", "harness": harness, "model": "gpt-6-luna", "effort": "low", "cwd": env.work,
        "preset": "luna", "role": role, "timeout_secs": timeout,
    })).unwrap()).unwrap();
    result["harness"]["id"] = json!(harness);
    result["run_id"] = json!(handle.run_id);
    result["run_dir"] = json!(handle.dir);
    handle
        .write_result(&serde_json::from_value(result).unwrap())
        .unwrap();
    if let Some(home) = home {
        std::fs::write(
            handle.dir.join("resume-policy.json"),
            json!({
                "authority": {"native_home": env.path(home)},
                "session_namespace": match harness {
                    "codex" => Some(env.path(home).join("sessions")),
                    "claude" => Some(env.path(home)),
                    _ => None,
                },
            })
            .to_string(),
        )
        .unwrap();
    }
    store
        .index_session(&SessionIndexEntry {
            native_session_id: native.clone(),
            harness: harness.into(),
            run_id: handle.run_id.clone(),
        })
        .unwrap();
    (handle.run_id, native, input)
}

#[test]
fn real_binary_describes_role_advice_from_a_real_codex_receipt() {
    let mut env = TestEnv::new();
    let (run, native, input) = codex_receipt(&env);
    config(&mut env, input + 1);
    let (plan, stderr) = checked(cli(&env, &["describe", "--resume-run", &run]));
    assert_eq!(plan["request"]["role"], "lead");
    assert_eq!(plan["invocation"]["role"]["value"], "lead");
    assert_eq!(plan["request"]["tags"]["role"], "lead");
    assert!(stderr.contains(&format!(
        "rhand: context ceiling | role=lead | last input={input} >= {input} (ceiling {}, reserve 1) | advice: roll this session instead of resuming it (see rhand guide: Context control)",
        input + 1
    )), "{stderr}");
    let (plan, stderr) = checked(cli(
        &env,
        &[
            "describe",
            "-H",
            "codex",
            "--resume",
            &native,
            "--timeout",
            "17",
        ],
    ));
    assert_eq!(plan["request"]["role"], "lead");
    assert_eq!(plan["request"]["timeout_secs"], 17);
    assert!(stderr.contains("context ceiling | role=lead"), "{stderr}");

    config(&mut env, input + 2);
    let (_, stderr) = checked(cli(&env, &["describe", "--resume-run", &run]));
    assert!(
        stderr.contains(&format!("prior context | last input={input}")),
        "{stderr}"
    );
    assert!(!stderr.contains("context ceiling"), "{stderr}");

    std::fs::write(env.home.join("index/sessions.ndjson"), "").unwrap();
    let (_, stderr) = checked(cli(&env, &["describe", "--resume-run", &run]));
    assert!(
        stderr
            .contains("rhand: context ceiling not checked | role=lead | prior context unavailable"),
        "{stderr}"
    );
    let (_, stderr) = checked(cli(
        &env,
        &[
            "describe",
            "-H",
            "codex",
            "--resume",
            "00000000-0000-4000-8000-000000000000",
        ],
    ));
    assert!(
        stderr.contains("rhand: role unknown: no rhand record for this session"),
        "{stderr}"
    );
    assert!(!stderr.contains("context ceiling"), "{stderr}");
}

#[test]
fn native_role_skips_confirmed_foreign_receipts_and_fails_loud_on_unverified_identity() {
    let mut env = TestEnv::new();
    let (local, native, input) = codex_receipt(&env);
    codex_receipt_in(&env, "codex", Some("builder"), Some("foreign-home"), 83);
    env.with_config(&format!(
        "{ROLE}context_ceiling = {}\nreserve_tokens = 1\n[roles.builder]\npreset = 'luna'\ncontext_ceiling = 90000\n{PRESET}", input + 1
    ));
    let args = ["describe", "-H", "codex", "--resume", &native];
    let (plan, stderr) = checked(cli(&env, &args));
    assert_eq!(
        plan["request"]["timeout_secs"], 83,
        "legacy timeout lookup still uses newest matching ID"
    );
    assert_eq!(plan["request"]["role"], "lead");
    assert_eq!(plan["request"]["resume_policy"]["source_run_id"], local);
    assert!(stderr.contains(&format!("last input={input}")), "{stderr}");
    assert!(stderr.contains("context ceiling | role=lead"), "{stderr}");

    codex_receipt_in(&env, "claude", Some("builder"), Some("claude-home"), 97);
    let (plan, stderr) = checked(cli(&env, &args));
    assert_eq!(plan["request"]["role"], "lead");
    assert_ne!(plan["request"]["timeout_secs"], 97);
    assert!(stderr.contains("context ceiling | role=lead"), "{stderr}");

    codex_receipt_in(&env, "codex", Some("builder"), None, 101);
    let (plan, stderr) = checked(cli(&env, &args));
    assert!(plan["request"].get("role").is_none(), "{plan}");
    assert!(stderr.contains("rhand: role unknown:"), "{stderr}");
    assert!(
        stderr.contains("rhand: prior context unavailable"),
        "{stderr}"
    );
}

#[test]
fn muse_role_and_ceiling_follow_the_session_namespace_within_one_home() {
    let mut env = TestEnv::new();
    let (local, native, input) =
        codex_receipt_in(&env, "muse", Some("lead"), Some("shared-home"), 41);
    let (foreign, _, _) = codex_receipt_in(&env, "muse", Some("builder"), Some("shared-home"), 42);
    env.write(
        &format!("local-data/muse/sessions/2026/12/03/{native}/session.jsonl"),
        &format!(
            "{}\n",
            json!({
                "stream":{"kind":"session","id":native}, "payload_type":"runtime.session",
                "payload":{"event":{"kind":"started","prompt":"fixture"}},
            })
        ),
    );
    let store = env.home.join("runs");
    let write_namespace = |id: &str, data: &str| {
        let snapshot = store.join(id).join("resume-policy.json");
        let mut value = parse_json(&std::fs::read(&snapshot).unwrap());
        value["session_namespace"] = json!(env.path(data).join("muse"));
        std::fs::write(snapshot, value.to_string()).unwrap();
    };
    write_namespace(&local, "local-data");
    write_namespace(&foreign, "foreign-data");
    // Distinguish the current store's last input from the other store's later receipt.
    let receipt = store.join(&foreign).join("result.json");
    let mut result = parse_json(&std::fs::read(&receipt).unwrap());
    result["context"]["input_tokens"] = json!(input + 1000);
    std::fs::write(receipt, result.to_string()).unwrap();
    env.with_config(&format!(
        "[roles.lead]\nmodel = 'muse-gpt'\nharness = 'muse'\ncontext_ceiling = {}\nreserve_tokens = 1\n[roles.builder]\nmodel = 'muse-gpt'\nharness = 'muse'\ncontext_ceiling = 90000",
        input + 1,
    ));
    let muse = |args: &[&str]| {
        env.rhand_bare()
            .env("HOME", env.path("shared-home"))
            .env("XDG_DATA_HOME", env.path("local-data"))
            .env("RHAND_MUSE_BIN", "/bin/true")
            .args(args)
            .output()
            .unwrap()
    };
    let args = [
        "describe", "-H", "muse", "--perms", "yolo", "--resume", &native,
    ];
    let (plan, stderr) = checked(muse(&args));
    assert_eq!(plan["request"]["role"], "lead", "{stderr}");
    assert_eq!(plan["request"]["resume_policy"]["source_run_id"], local);
    assert!(
        stderr.contains(&format!(
            "context ceiling | role=lead | last input={input} >="
        )),
        "{stderr}"
    );
    let (_, stderr) = checked(muse(&[
        "describe",
        "--resume-run",
        &local,
        "--perms",
        "yolo",
    ]));
    assert!(
        stderr.contains(&format!(
            "context ceiling | role=lead | last input={input} >="
        )),
        "{stderr}"
    );

    codex_receipt_in(&env, "muse", Some("builder"), Some("shared-home"), 43);
    let (plan, stderr) = checked(muse(&args));
    assert!(plan["request"].get("role").is_none(), "{plan}");
    assert!(stderr.contains("role unknown: cannot verify"), "{stderr}");
    let (_, stderr) = checked(muse(&[
        "describe",
        "--resume-run",
        &local,
        "--perms",
        "yolo",
    ]));
    assert!(
        stderr.contains("context ceiling not checked | role=lead | prior context unavailable"),
        "{stderr}"
    );

    let launched = muse(&[
        "run", "--role", "lead", "--perms", "yolo", "--json", "fixture",
    ]);
    let result = common::parse_result(&launched.stdout);
    let snapshot = parse_json(&std::fs::read(result.run_dir.join("resume-policy.json")).unwrap());
    assert_eq!(
        snapshot["session_namespace"],
        json!(env.path("local-data").join("muse"))
    );
}

#[test]
fn run_id_preset_backed_role_uses_the_retained_harness_and_checks_aliases() {
    let mut env = TestEnv::new();
    let (id, _, _) = codex_receipt(&env);
    env.with_config("[roles.lead]\npreset = 'raw'\ncontext_ceiling = 90000\n[presets.raw]\nmodel = 'unaliased-model'");
    let (plan, _) = checked(cli(
        &env,
        &["describe", "--resume-run", &id, "--role", "lead"],
    ));
    assert_eq!(plan["request"]["harness"], "codex");
    assert_eq!(plan["request"]["model"], "unaliased-model");

    let conflict = cli(
        &env,
        &[
            "describe",
            "--resume-run",
            &id,
            "--role",
            "lead",
            "-m",
            "argon",
        ],
    );
    assert_eq!(conflict.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&conflict.stderr).contains("model alias 'argon' is a 'agy' model"),
        "{conflict:?}"
    );
}

#[test]
fn run_id_direct_role_verifies_retained_persona_with_the_resolved_harness() {
    let mut env = TestEnv::new();
    let (id, _, _) = codex_receipt(&env);
    let persona = env.write("personas/keeper.md", "Retain these instructions.");
    env.with_config(&format!(
        "persona_dirs = ['{}']\n[roles.lead]\nharness = 'codex'\nmodel = 'unaliased-model'\ncontext_ceiling = 90000",
        persona.parent().unwrap().display(),
    ));
    let path = env.home.join("runs").join(&id).join("request.json");
    let mut retained = parse_json(&std::fs::read(&path).unwrap());
    retained["persona"] =
        json!({"name":"keeper","source":persona,"system_prompt":"Retain these instructions."});
    std::fs::write(path, retained.to_string()).unwrap();
    let output = cli(
        &env,
        &[
            "describe",
            "--resume-run",
            &id,
            "--role",
            "lead",
            "-m",
            "another-raw-model",
        ],
    );
    // Codex's existing native admission guard still refuses personas on a resume.
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let plan = parse_json(&output.stdout);
    assert!(
        plan["checks"]
            .to_string()
            .contains("codex persona on --resume is unverified"),
        "{plan}"
    );
    assert_eq!(plan["request"]["harness"], "codex");
    assert_eq!(plan["request"]["persona"]["name"], "keeper");
    assert_eq!(plan["request"]["model"], "another-raw-model");
}

#[test]
fn run_id_model_only_role_resolves_agy_model_with_retained_effort() {
    let mut env = TestEnv::new();
    let (id, _, _) = codex_receipt_in(&env, "agy", None, None, 41);
    for (model, expected, effort) in [
        ("argon", "gemini-4-carbon-low", Some("low")),
        ("gemini-4-argon-high", "gemini-4-argon-high", None),
    ] {
        env.with_config(&format!(
            "[roles.lead]\nmodel = '{model}'\ncontext_ceiling = 90000"
        ));
        let args = [
            "describe",
            "--resume-run",
            &id,
            "--role",
            "lead",
            "--perms",
            "yolo",
        ];
        let output = env
            .rhand_bare()
            .env("RHAND_AGY_BIN", "/bin/true")
            .args(args)
            .output()
            .unwrap();
        let (plan, _) = checked(output);
        assert_eq!(plan["request"]["model"], expected);
        let actual = plan["request"]["effort"].as_str();
        assert!(
            actual == effort || (effort.is_none() && actual == Some("high")),
            "{plan}"
        );
        if effort.is_none() {
            let conflict = env
                .rhand_bare()
                .env("RHAND_AGY_BIN", "/bin/true")
                .args(args)
                .args(["--effort", "low"])
                .output()
                .unwrap();
            assert_eq!(conflict.status.code(), Some(2), "{conflict:?}");
            assert!(
                String::from_utf8_lossy(&conflict.stderr).contains("agy effort is encoded"),
                "{conflict:?}"
            );
        }
    }
}

#[test]
fn mcp_refuses_role_route_redirect_before_reading_native_settings() {
    use std::{ffi::CString, os::unix::ffi::OsStrExt, time::Duration};

    let mut env = TestEnv::new();
    let (source, native, _) = codex_receipt(&env);
    let redirected = env.path("redirected-codex");
    std::fs::create_dir(&redirected).unwrap();
    // A read of this private fixture would block without a writer. A refusal needs no read.
    let fifo = CString::new(redirected.join("config.toml").as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    env.with_config(&format!(
        "[roles.lead]\nmodel = 'gpt-6-luna'\nroute = 'redirected'\ncontext_ceiling = 90000\n[routes.redirected]\nharness = 'codex'\n[routes.redirected.env]\nCODEX_HOME = '{}'", redirected.display(),
    ));
    for (selector, id) in [("resume", native.as_str()), ("resume_run", source.as_str())] {
        let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
            "name":"rhand_start","arguments":{"prompt":"continue","role":"lead",(selector):id}
        }});
        let output = env
            .rhand_bare()
            .env("RHAND_CODEX_BIN", "/bin/true")
            .args(["mcp", "--max-perms", "workspace-write"])
            .timeout(Duration::from_secs(3))
            .write_stdin(format!("{request}\n"))
            .output()
            .expect("MCP must refuse without opening the native settings FIFO");
        let (response, _) = checked(output);
        assert_eq!(response["result"]["isError"], true, "{response}");
        assert!(response.to_string().contains("CODEX_HOME"), "{response}");
    }
    let runs = std::fs::read_dir(env.home.join("runs"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(runs, [source]);
}

#[test]
fn mcp_rejects_impossible_arg_restore_without_opening_the_source_config() {
    use sha2::{Digest, Sha256};
    use std::{ffi::CString, fs, os::unix::ffi::OsStrExt, time::Duration};

    let mut env = TestEnv::new();
    config(&mut env, 90000);
    let (source, _, _) = codex_receipt(&env);
    let run = env.home.join("runs").join(&source);
    let settings = env.work.join(".codex/config.toml");
    fs::create_dir_all(settings.parent().unwrap()).unwrap();
    // Only the retained cwd has a blocking config. The resumed cwd is ordinary.
    let fifo = CString::new(settings.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    let next_cwd = env.path("next-cwd");
    fs::create_dir(&next_cwd).unwrap();
    let request = run.join("request.json");
    let mut stored = parse_json(&fs::read(&request).unwrap());
    stored["perms"] = json!("workspace-write");
    stored["extra_args"] = json!(["-c", "<redacted>"]);
    fs::write(request, stored.to_string()).unwrap();
    let snapshot = run.join("resume-policy.json");
    let mut retained = parse_json(&fs::read(&snapshot).unwrap());
    retained["preset_args"] = json!(format!("{:x}", Sha256::digest(b"[]")));
    fs::write(snapshot, retained.to_string()).unwrap();

    let call = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
        "name":"rhand_start","arguments":{"prompt":"continue","resume_run":source,"cwd":next_cwd}
    }});
    let output = env
        .rhand_bare()
        .env("RHAND_CODEX_BIN", "/bin/true")
        .args(["mcp", "--max-perms", "workspace-write"])
        .timeout(Duration::from_secs(3))
        .write_stdin(format!("{call}\n"))
        .output()
        .unwrap();
    let (response, _) = checked(output);
    assert_eq!(response["result"]["isError"], true, "{response}");
    assert!(
        response.to_string().contains(
            "prior native arguments contain redacted values whose source cannot be reconstructed"
        ),
        "{response}"
    );
    assert_eq!(fs::read_dir(env.home.join("runs")).unwrap().count(), 1);
}

#[test]
fn mcp_checks_ceiling_before_claude_can_quote_a_native_argument() {
    let mut env = TestEnv::new();
    let opaque = "fixture-opaque-stray-94Tqz";
    env.with_config(&format!(
        "[roles.lead]\npreset = 'native-stray'\ncontext_ceiling = 90000\n[presets.native-stray]\nharness = 'claude'\nextra_args = ['{opaque}']"
    ));
    let (_, native, _) = codex_receipt_in(&env, "claude", None, None, 41);
    for selector in [None, Some(native.as_str())] {
        let mut args = json!({"prompt":"continue","role":"lead","perms":"read-only"});
        if let Some(native) = selector {
            args["resume"] = json!(native);
        }
        let call = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
            "name":"rhand_start","arguments":args
        }});
        let output = env
            .rhand_bare()
            .env("RHAND_CLAUDE_BIN", "/bin/true")
            .args(["mcp", "--max-perms", "workspace-write"])
            .write_stdin(format!("{call}\n"))
            .output()
            .unwrap();
        let (response, _) = checked(output);
        let refusal = &response["result"];
        assert_eq!(refusal["isError"], true, "{response}");
        assert!(
            !refusal["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains(opaque),
            "{refusal}"
        );
        assert!(
            !refusal["structuredContent"].to_string().contains(opaque),
            "{refusal}"
        );
        assert!(
            refusal["structuredContent"]["error"]
                .as_str()
                .unwrap()
                .contains("native arguments (from preset 'native-stray')"),
            "{refusal}"
        );
    }
    assert_eq!(std::fs::read_dir(env.home.join("runs")).unwrap().count(), 1);
}

#[test]
fn mcp_ceiling_refusal_omits_inline_native_header_value() {
    let mut env = TestEnv::new();
    let opaque = "fixture-opaque-value-7xQRm";
    env.with_config(&format!(
        r#"[roles.lead]
preset = "native-headers"
context_ceiling = 90000
[presets.native-headers]
model = "gpt-6-luna"
extra_args = ["-c", 'model_providers.local.http_headers={{"X-Example"="{opaque}"}}']
"#
    ));
    let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
        "name":"rhand_start","arguments":{"prompt":"continue","role":"lead"}
    }});
    let output = env
        .rhand_bare()
        .env("RHAND_CODEX_BIN", "/bin/true")
        .args(["mcp", "--max-perms", "workspace-write"])
        .write_stdin(format!("{request}\n"))
        .output()
        .unwrap();
    let (response, _) = checked(output);
    let refusal = &response["result"];
    assert_eq!(refusal["isError"], true, "{response}");
    for message in [
        refusal["content"][0]["text"].as_str(),
        refusal["structuredContent"]["error"].as_str(),
    ] {
        let message = message.unwrap();
        assert!(
            message.contains("preset 'native-headers'")
                && message.contains("Remove them from that preset"),
            "{message}"
        );
        assert!(!message.contains(opaque), "{message}");
    }
    assert_eq!(
        std::fs::read_dir(env.home.join("runs"))
            .map(|runs| runs.count())
            .unwrap_or(0),
        0
    );
}

#[test]
fn mcp_applies_its_ceiling_to_direct_role_permissions() {
    let mut env = TestEnv::new();
    env.with_config("[roles.change]\nmodel = 'gpt-6-luna'\nperms = 'yolo'\ncontext_ceiling = 90000\n[roles.native]\nmodel = 'gpt-6-luna'\nperms = 'native'\ncontext_ceiling = 90000");
    let start = |arguments: serde_json::Value| {
        let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
            "name":"rhand_start","arguments": arguments
        }});
        let output = env
            .rhand_bare()
            .env("RHAND_CODEX_BIN", "/bin/true")
            .args(["mcp", "--max-perms", "workspace-write"])
            .write_stdin(format!("{request}\n"))
            .output()
            .unwrap();
        checked(output).0["result"].clone()
    };
    let refused = start(json!({"prompt":"continue","role":"change"}));
    assert_eq!(refused["isError"], true, "{refused}");
    assert!(refused.to_string().contains("workspace-write"), "{refused}");
    assert_eq!(
        std::fs::read_dir(env.home.join("runs"))
            .map(|dir| dir.count())
            .unwrap_or(0),
        0
    );
    for (arguments, substituted) in [
        (
            json!({"prompt":"continue","role":"change","perms":"workspace-write"}),
            false,
        ),
        (json!({"prompt":"continue","role":"native"}), true),
    ] {
        let response = start(arguments);
        assert_eq!(response["isError"], false, "{response}");
        let id = response["structuredContent"]["run_id"].as_str().unwrap();
        let output = cli(&env, &["wait", id]);
        let result = common::parse_result(&output.stdout);
        assert_eq!(result.perms, rhand_core::Perms::WorkspaceWrite);
        assert_eq!(
            result
                .tags
                .get("rhand_perms_substituted")
                .map(String::as_str),
            substituted.then_some("native->workspace-write")
        );
        if substituted {
            assert!(
                response
                    .to_string()
                    .contains("perms native -> workspace-write"),
                "{response}"
            );
        }
    }
}

#[test]
fn roleless_run_reports_prior_context_before_creation_and_acknowledgment() {
    use std::os::unix::fs::PermissionsExt;

    let env = TestEnv::new();
    let (_, native, input) =
        codex_receipt_in(&env, "codex", None, Some(".mock-native-homes/codex"), 41);
    let args = [
        "run", "-H", "codex", "--resume", &native, "--json", "continue",
    ];
    let output = cli(&env, &args);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let marker = format!("rhand: prior context | last input={input}");
    assert_eq!(stderr.matches(&marker).count(), 1, "{stderr}");
    assert!(
        stderr.find(&marker).unwrap() < stderr.find("rhand: run_id=").unwrap(),
        "{stderr}"
    );

    let runs = env.home.join("runs");
    let run_count = std::fs::read_dir(&runs).unwrap().count();
    std::fs::set_permissions(&runs, std::fs::Permissions::from_mode(0o500)).unwrap();
    let output = cli(&env, &args);
    std::fs::set_permissions(&runs, std::fs::Permissions::from_mode(0o700)).unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{output:?}");
    assert_eq!(std::fs::read_dir(&runs).unwrap().count(), run_count);
    assert!(stderr.contains("cannot create run dir"), "{stderr}");
    assert_eq!(stderr.matches(&marker).count(), 1, "{stderr}");
    assert!(
        stderr.find(&marker).unwrap() < stderr.find("cannot create run dir").unwrap(),
        "{stderr}"
    );
}

#[test]
fn native_resume_with_explicit_role_and_no_receipt_reports_ceiling_unavailable() {
    let mut env = TestEnv::new();
    config(&mut env, 100000);
    let (plan, stderr) = checked(cli(
        &env,
        &[
            "describe",
            "--role",
            "lead",
            "--resume",
            "00000000-0000-4000-8000-000000000000",
        ],
    ));
    assert_eq!(plan["request"]["role"], "lead");
    assert!(
        stderr
            .contains("rhand: context ceiling not checked | role=lead | prior context unavailable"),
        "{stderr}"
    );
}

#[test]
fn role_fields_allow_model_only_and_override_the_preset() {
    let mut env = TestEnv::new();
    env.with_config("[roles.lead]\nmodel = 'gpt-6-luna'\neffort = 'low'\ncontext_ceiling = 100000");
    let (plan, _) = checked(cli(&env, &["describe", "--role", "lead"]));
    assert_eq!(plan["request"]["harness"], "codex");
    assert_eq!(plan["request"]["model"], "gpt-6-luna");
    assert!(plan["request"].get("preset").is_none());
    let (list, _) = checked(cli(&env, &["list", "roles", "--json"]));
    assert_eq!(list["roles"]["lead"]["model"], "gpt-6-luna");
    assert_eq!(list["roles"]["lead"]["preset"], serde_json::Value::Null);
    let preset = PRESET.replace("gpt-6-luna", "gpt-other");
    env.with_config(&format!("{ROLE}model = 'gpt-6-luna'\nharness = 'codex'\neffort = 'medium'\nperms = 'workspace-write'\nroute = 'role-route'\ntimeout_secs = 9\nfirst_event_timeout_secs = 8\nidle_timeout_secs = 7\nrequire_billing = 'subscription'\ncontext_ceiling = 100000\n{preset}route = 'preset-route'\n[routes.role-route]\nharness = 'codex'\nbilling = 'subscription'\n[routes.preset-route]\nharness = 'codex'"));
    let (run, _, _) = codex_receipt(&env);
    for args in [
        vec!["describe", "--role", "lead", "-e", "low"],
        vec![
            "describe",
            "--role",
            "lead",
            "-e",
            "low",
            "--resume-run",
            &run,
        ],
    ] {
        let fresh = args.len() == 5;
        let (plan, _) = checked(cli(&env, &args));
        let req = &plan["request"];
        for (key, value) in [
            ("model", json!("gpt-6-luna")),
            ("effort", json!("low")),
            ("timeout_secs", json!(9)),
            ("first_event_timeout_secs", json!(8)),
            ("idle_timeout_secs", json!(7)),
            ("require_billing", json!("subscription")),
            ("perms", json!("workspace-write")),
        ] {
            assert_eq!(req[key], value, "{req}");
        }
        assert_eq!(req["route"]["name"], "role-route");
        if fresh {
            assert_eq!(req["provenance"]["timeout_secs"], "role:lead");
            assert_eq!(req["provenance"]["effort"], "cli");
        }
    }
}

#[test]
fn a_policy_replacement_cannot_change_the_ceiling_after_drift_comparison() {
    use std::{ffi::CString, fs, io::Write, os::unix::ffi::OsStrExt};

    let mut env = TestEnv::new();
    let (run, _, input) = codex_receipt(&env);
    let above = json!({"version":1,"roles":{"lead":input+2},"reserve_tokens":1}).to_string();
    let below = json!({"version":1,"roles":{"lead":input},"reserve_tokens":1}).to_string();
    let path = env.path("owner-policy.json");
    let config_path = env.with_config(&format!(
        "role_ceilings_file = '{}'\n{ROLE}{PRESET}",
        path.display()
    ));
    fs::write(&path, &above).unwrap();
    let config =
        rhand_config::Config::from_toml_str(&fs::read_to_string(config_path).unwrap()).unwrap();
    let old_role = config.role("lead").unwrap();
    use sha2::{Digest, Sha256};
    let fingerprint = format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&old_role).unwrap())
    );
    let snapshot = env.home.join("runs").join(&run).join("resume-policy.json");
    let mut retained = parse_json(&fs::read(&snapshot).unwrap());
    retained["role_definition"] = json!(fingerprint);
    fs::write(snapshot, retained.to_string()).unwrap();
    fs::remove_file(&path).unwrap();
    for (first_read, expected_fingerprint) in
        [(above.as_str(), Some(fingerprint.as_str())), ("{", None)]
    {
        let replacement = env.write("replacement.json", &below);
        let path_c = CString::new(path.as_os_str().as_bytes()).unwrap();
        // The opened FIFO returns the first definition (or error). Every later open sees the replacement.
        assert_eq!(unsafe { libc::mkfifo(path_c.as_ptr(), 0o600) }, 0);
        let policy = path.clone();
        let contents = first_read.to_owned();
        let writer = std::thread::spawn(move || {
            let mut file = fs::OpenOptions::new().write(true).open(&policy).unwrap();
            fs::rename(replacement, policy).unwrap();
            file.write_all(contents.as_bytes()).unwrap();
        });
        let output = cli(&env, &["run", "--resume-run", &run, "--json", "continue"]);
        writer.join().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!stderr.contains("context ceiling |"), "{stderr}");
        assert!(
            stderr.contains(&format!("prior context | last input={input}")),
            "{stderr}"
        );
        let result = common::parse_result(&output.stdout);
        let saved = parse_json(&fs::read(result.run_dir.join("resume-policy.json")).unwrap());
        assert_eq!(
            saved["role_definition"].as_str(),
            expected_fingerprint,
            "{saved}"
        );
        assert_eq!(
            result
                .resume_policy
                .unwrap()
                .changes
                .contains_key("source_role_changed"),
            expected_fingerprint.is_none()
        );
        assert_eq!(
            stderr.contains("context ceiling not checked"),
            expected_fingerprint.is_none(),
            "{stderr}"
        );
        fs::remove_file(&path).unwrap();
    }
}

#[test]
fn real_binary_reports_retained_role_drift_without_reapplying_its_preset() {
    use sha2::{Digest, Sha256};

    let mut env = TestEnv::new();
    let (run, native, input) = codex_receipt(&env);
    config(&mut env, input + 1);
    let config = rhand_config::Config::from_toml_str(
        &std::fs::read_to_string(env.config.as_ref().unwrap()).unwrap(),
    )
    .unwrap();
    let definition = config.role("lead").unwrap();
    let fingerprint = format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&definition).unwrap())
    );
    let snapshot = env.home.join("runs").join(&run).join("resume-policy.json");
    let mut retained = parse_json(&std::fs::read(&snapshot).unwrap());
    retained["role_definition"] = json!(fingerprint);
    std::fs::write(snapshot, retained.to_string()).unwrap();

    let preset = PRESET.replace("gpt-6-luna", "gpt-other");
    env.with_config(&format!(
        "{ROLE}context_ceiling = {}\nreserve_tokens = 1\n{preset}",
        input + 2,
    ));
    let (plan, stderr) = checked(cli(&env, &["describe", "--resume-run", &run]));
    assert_eq!(plan["request"]["model"], "gpt-6-luna");
    assert!(stderr.contains("resume source_role_changed"), "{stderr}");
    assert!(!stderr.contains("context ceiling |"), "{stderr}");
    let (_, stderr) = checked(cli(&env, &["describe", "-H", "codex", "--resume", &native]));
    assert!(stderr.contains("resume source_role_changed"), "{stderr}");

    let missing = env.path("missing-policy.json");
    env.with_config(&format!(
        "role_ceilings_file = '{}'\n{ROLE}{PRESET}",
        missing.display()
    ));
    let (_, stderr) = checked(cli(&env, &["describe", "--resume-run", &run]));
    assert!(
        stderr.contains("context ceiling not checked | role=lead"),
        "{stderr}"
    );
    assert!(stderr.contains("resume source_role_changed"), "{stderr}");
    assert!(stderr.contains(missing.to_str().unwrap()), "{stderr}");
    let output = cli(&env, &["describe", "--role", "lead"]);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("added by the file's owner"),
        "{output:?}"
    );
}

#[test]
fn real_binary_mcp_resume_persists_advice_and_launches() {
    for tool in ["rhand_run", "rhand_start"] {
        let mut env = TestEnv::new();
        let (run, _, input) = codex_receipt(&env);
        config(&mut env, input + 1);
        let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
            "name":tool,"arguments":{"prompt":"continue","resume_run":run}
        }});
        // A real local child proves admission and settlement without a model call.
        let output = env
            .rhand_bare()
            .env("RHAND_CODEX_BIN", "/bin/true")
            .args(["mcp", "--max-perms", "yolo"])
            .write_stdin(format!("{request}\n"))
            .output()
            .unwrap();
        let (response, stderr) = checked(output);
        let payload = &response["result"]["structuredContent"];
        let id = payload["run_id"]
            .as_str()
            .unwrap_or_else(|| panic!("{response}"));
        let advice = stderr
            .lines()
            .find(|line| line.starts_with("rhand: context ceiling |"))
            .unwrap_or_else(|| panic!("{stderr}"));
        assert!(
            advice.contains(&format!("last input={input} >= {input}")),
            "{advice}"
        );

        let output = cli(&env, &["wait", id]);
        let result = common::parse_result(&output.stdout);
        assert!(
            result.warnings.iter().any(|warning| warning == advice),
            "{result:?}"
        );
        if tool == "rhand_run" {
            assert!(
                payload["warnings"]
                    .as_array()
                    .unwrap()
                    .contains(&json!(advice)),
                "{payload}"
            );
        }
        let events = std::fs::read_to_string(result.run_dir.join("events.ndjson")).unwrap();
        let kinds: Vec<_> = events
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .collect();
        let ceiling = kinds
            .iter()
            .position(|event| event["type"] == "context_ceiling")
            .unwrap();
        let started = kinds
            .iter()
            .position(|event| event["type"] == "run_started")
            .unwrap();
        assert_eq!((started, &kinds[0]["seq"]), (0, &json!(1)), "{kinds:?}");
        assert!(started < ceiling, "{kinds:?}");
        assert_eq!(kinds[ceiling]["phase"], "admission");
        assert_eq!(kinds[ceiling]["last_input_tokens"], input);
    }
}

fn paid_resume_ceiling_advice(selector: &str) {
    let mut env = TestEnv::new();
    env.use_codex_live_cwd();
    config(&mut env, 2);
    let first = env
        .rhand_live()
        .args([
            "run",
            "--role",
            "lead",
            "--require-billing",
            "subscription",
            "--mailbox",
            "--json",
            "Reply only with OK.",
        ])
        .output()
        .unwrap();
    assert!(first.status.success(), "{first:?}");
    let first = common::parse_result(&first.stdout);
    let input = first
        .context
        .as_ref()
        .expect("real Codex mailbox context")
        .input_tokens;
    assert!(input >= 1);
    let id = if selector == "--resume" {
        first
            .native_session_id
            .as_deref()
            .expect("native Codex session")
    } else {
        &first.run_id
    };
    let output = env
        .rhand_live()
        .args([
            "run",
            selector,
            id,
            "-H",
            "codex",
            "-m",
            "gpt-6-luna",
            "-e",
            "low",
            "--require-billing",
            "subscription",
            "--mailbox",
            "--json",
            "Reply only with OK again.",
        ])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let stderr = String::from_utf8(output.stderr).unwrap();
    let expected = format!(
        "rhand: context ceiling | role=lead | last input={input} >= 1 (ceiling 2, reserve 1) | advice: roll this session instead of resuming it (see rhand guide: Context control)"
    );
    assert_eq!(
        stderr.lines().filter(|line| *line == expected).count(),
        1,
        "{stderr}"
    );
    let result = common::parse_result(&output.stdout);
    assert_eq!(result.status, rhand_core::Status::Succeeded);
    assert_eq!(result.native_session_id, first.native_session_id);
    assert!(result.warnings.contains(&expected), "{result:?}");
    let events = std::fs::read_to_string(result.run_dir.join("events.ndjson")).unwrap();
    let events: Vec<serde_json::Value> = events
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let advice: Vec<_> = events
        .iter()
        .filter(|event| event["type"] == "context_ceiling")
        .collect();
    assert_eq!(advice.len(), 1, "{events:?}");
    assert_eq!(advice[0]["phase"], "admission");
    assert_eq!(advice[0]["role"], "lead");
    assert_eq!(advice[0]["last_input_tokens"], input);
    assert_eq!(advice[0]["threshold_tokens"], 1);
    assert_eq!(advice[0]["context_ceiling"], 2);
    assert_eq!(advice[0]["reserve_tokens"], 1);
}

#[test]
#[ignore = "requires real Codex subscription"]
fn paid_r43_codex_resume_ceiling_advice() {
    common::require_live("paid_r43_codex_resume_ceiling_advice");
    paid_resume_ceiling_advice("--resume-run");
}

#[test]
#[ignore = "requires real Codex subscription"]
fn paid_r43_codex_native_resume_ceiling_advice() {
    common::require_live("paid_r43_codex_native_resume_ceiling_advice");
    paid_resume_ceiling_advice("--resume");
}

#[test]
fn r45_configured_resume_ceiling_applies_to_both_selectors() {
    let mut env = TestEnv::new();
    let (run, native, input) =
        codex_receipt_in(&env, "codex", None, Some(".mock-native-homes/codex"), 41);
    for (selector, id) in [
        ("--resume", native.as_str()),
        ("--resume-run", run.as_str()),
    ] {
        for limit in [input + 1, input, input - 1] {
            env.with_config(&format!(
                "[resume]\nmax_prior_input_tokens = {limit}\n{PRESET}"
            ));
            let runs = env.home.join("runs");
            let count = std::fs::read_dir(&runs).unwrap().count();
            let output = cli(
                &env,
                &["run", "-H", "codex", selector, id, "--json", "continue"],
            );
            let stderr = String::from_utf8_lossy(&output.stderr);
            if limit > input {
                let result = common::parse_result(&output.stdout);
                assert!(!result.tags.contains_key("rhand_resume_over_ceiling"));
                assert_eq!(std::fs::read_dir(runs).unwrap().count(), count + 1);
            } else {
                assert_eq!(output.status.code(), Some(2), "{output:?}");
                assert!(output.stdout.is_empty());
                assert_eq!(std::fs::read_dir(runs).unwrap().count(), count);
                for expected in [
                    "rhand: config: resume_over_ceiling:",
                    &format!("{input} >= {limit}"),
                    "[resume] max_prior_input_tokens",
                    "fresh run with a handoff",
                    "--resume-over-ceiling",
                ] {
                    assert!(stderr.contains(expected), "{stderr}");
                }
            }
        }
    }
}

#[test]
fn r45_role_line_wins_and_override_is_recorded_once() {
    let mut env = TestEnv::new();
    let (run, _, input) = codex_receipt(&env);
    env.with_config(&format!(
        "[resume]\nmax_prior_input_tokens = 1\n{ROLE}context_ceiling = {}\nreserve_tokens = 1\n{PRESET}",
        input + 2
    ));
    let args = [
        "run",
        "--resume-run",
        &run,
        "--role",
        "lead",
        "--json",
        "continue",
    ];
    common::parse_result(&cli(&env, &args).stdout);

    env.with_config(&format!(
        "[resume]\nmax_prior_input_tokens = {}\n{ROLE}context_ceiling = {}\nreserve_tokens = 1\n{PRESET}",
        input + 2, input + 1
    ));
    let refused = cli(&env, &args);
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert_eq!(refused.status.code(), Some(2), "{refused:?}");
    assert!(stderr.contains(&format!("{input} >= {input}")), "{stderr}");
    assert!(stderr.contains("role lead"), "{stderr}");

    let mut override_args = args.to_vec();
    override_args.push("--resume-over-ceiling");
    let output = cli(&env, &override_args);
    let result = common::parse_result(&output.stdout);
    assert_eq!(result.tags["rhand_resume_over_ceiling"], "true");
    let stored = parse_json(&std::fs::read(result.run_dir.join("request.json")).unwrap());
    assert_eq!(stored["tags"]["rhand_resume_over_ceiling"], "true");
    let events = std::fs::read_to_string(result.run_dir.join("events.ndjson")).unwrap();
    assert_eq!(
        events.matches("\"phase\":\"admission_override\"").count(),
        1
    );
}

#[test]
fn r45_unavailable_prior_context_leaves_admission_open() {
    let mut env = TestEnv::new();
    let (_, native, _) = codex_receipt_in(&env, "codex", None, None, 41);
    env.with_config("[resume]\nmax_prior_input_tokens = 1\n");
    let output = cli(
        &env,
        &[
            "run", "-H", "codex", "--resume", &native, "--json", "continue",
        ],
    );
    common::parse_result(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("context ceiling not checked")
            && stderr.contains("prior context unavailable"),
        "{stderr}"
    );
}

#[test]
fn r45_mcp_refuses_without_creating_a_run() {
    let mut env = TestEnv::new();
    let (run, _, _) = codex_receipt_in(&env, "codex", None, Some(".mock-native-homes/codex"), 41);
    env.with_config(&format!("[resume]\nmax_prior_input_tokens = 1\n{PRESET}"));
    let count = std::fs::read_dir(env.home.join("runs")).unwrap().count();
    for tool in ["rhand_run", "rhand_start"] {
        let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
            "name":tool,"arguments":{"prompt":"continue","resume_run":run}
        }});
        let (response, _) = checked(
            env.rhand_bare()
                .env("RHAND_CODEX_BIN", "/bin/true")
                .args(["mcp", "--max-perms", "yolo"])
                .write_stdin(format!("{request}\n"))
                .output()
                .unwrap(),
        );
        assert_eq!(response["result"]["isError"], true, "{response}");
        assert!(
            response.to_string().contains("--resume-over-ceiling"),
            "{response}"
        );
    }
    assert_eq!(
        std::fs::read_dir(env.home.join("runs")).unwrap().count(),
        count
    );
}

#[test]
#[ignore = "requires real Codex subscription"]
fn paid_r45_native_resume_ceiling_and_override() {
    common::require_live("paid_r45_native_resume_ceiling_and_override");
    let mut env = TestEnv::new();
    env.use_codex_live_cwd_in(&env.path("r45-live-cwd"));
    env.with_config("[resume]\nmax_prior_input_tokens = 1\n");
    let flags = [
        "run",
        "-H",
        "codex",
        "-m",
        "gpt-6-luna",
        "-e",
        "low",
        "--require-billing",
        "subscription",
        "--mailbox",
        "--json",
    ];
    let output = env
        .rhand_live()
        .args(flags)
        .arg("Reply only OK.")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let first = common::parse_result(&output.stdout);
    let native = first
        .native_session_id
        .as_deref()
        .expect("native Codex session");
    let prior = first
        .context
        .as_ref()
        .expect("real Codex request input")
        .input_tokens;
    assert!(prior >= 1);
    let runs = env.home.join("runs");
    let count = std::fs::read_dir(&runs).unwrap().count();

    let refused = env
        .rhand_live()
        .args(flags)
        .args(["--resume", native, "Reply only OK."])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert_eq!(refused.status.code(), Some(2), "{refused:?}");
    assert!(
        stderr.contains(&format!("prior session input {prior} >= 1")),
        "{stderr}"
    );
    assert!(refused.stdout.is_empty());
    assert_eq!(std::fs::read_dir(&runs).unwrap().count(), count);

    let output = env
        .rhand_live()
        .args(flags)
        .args([
            "--resume",
            native,
            "--resume-over-ceiling",
            "Reply only OK.",
        ])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let result = common::parse_result(&output.stdout);
    assert_eq!(result.native_session_id, first.native_session_id);
    assert_eq!(result.tags["rhand_resume_over_ceiling"], "true");
    let events = std::fs::read_to_string(result.run_dir.join("events.ndjson")).unwrap();
    assert_eq!(
        events.matches("resume ceiling override requested").count(),
        1
    );
    eprintln!(
        "R45 live: fresh={} continued={} prior_input={prior} limit=1 refused_exit=2",
        first.run_id, result.run_id
    );
}
