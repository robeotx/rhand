//! Setup and sandbox admission use real processes; no provider/model calls.
use assert_cmd::Command;
use serde_json::Value;

fn rhand() -> Command {
    let mut command = Command::cargo_bin("rhand").unwrap();
    command.env("RHAND_NO_USER_CONFIG", "1");
    command
}

#[test]
#[cfg(target_os = "linux")]
fn setup_suppresses_repair_hint_after_a_passing_probe_but_keeps_the_plan() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let binary = root.path().join("muse-bin-ready");
    // A controlled probe is necessary: the real host's Muse grant may be absent.
    std::fs::write(&binary, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
    let output = |args: &[&str]| {
        let out = rhand()
            .env("RHAND_MUSE_BIN", &binary)
            .args(args)
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    let text = output(&["setup", "muse"]);
    assert!(!text.contains("refused"), "{text}");
    assert!(
        !text.contains(rhand_muse::sandbox::restriction_note(
            rhand_muse::sandbox::restriction().unwrap(),
        )),
        "{text}"
    );
    let dry_run = output(&["setup", "muse", "--dry-run"]);
    let verbose = output(&["setup", "muse", "--verbose"]);
    assert!(verbose.contains("Owner/mode:") && verbose.contains("Attachment:"));
    let plan: Value = serde_json::from_str(&output(&["setup", "muse", "--json"])).unwrap();
    let note = plan["note"].as_str().unwrap();
    assert_eq!(
        note,
        rhand_muse::sandbox::restriction_note(rhand_muse::sandbox::restriction().unwrap())
    );
    assert!(dry_run.contains(note));
}

#[test]
#[ignore = "live: RHAND_LIVE=1; installed Muse, no model call"]
fn free_muse_setup_dry_run_is_an_inspectable_path_scoped_plan() {
    assert_eq!(std::env::var("RHAND_LIVE").as_deref(), Ok("1"));
    let out = rhand()
        .args(["setup", "muse", "--dry-run", "--json"])
        .output()
        .unwrap();
    let plan: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        out.status.code(),
        Some(
            if plan["requires_admin"] == true
                || plan["failure"]["native_code"] == "unsafe_sandbox_path"
            {
                2
            } else {
                0
            }
        )
    );
    assert_eq!(plan["schema"], "rhand.muse_setup/v1");
    assert!(plan["binary"].as_str().unwrap().contains("muse-bin-"));
    if cfg!(target_os = "linux") && plan["restriction"] == true {
        assert!(plan["grant"]
            .as_str()
            .unwrap()
            .contains("path, not the binary contents"));
        let access = plan["path_permissions"].as_array().unwrap();
        assert_eq!(access[0]["path"], plan["binary"]);
        assert!(access
            .iter()
            .all(|entry| entry["owner_uid"].is_u64() && entry["mode"].is_string()));
        if std::path::Path::new("/usr/bin/sudo").is_file() && plan["privileged_argv"].is_array() {
            assert_eq!(plan["privileged_argv"][0], "/usr/bin/sudo");
        }
        let profile = plan["profile"].as_str().unwrap();
        assert!(profile.contains("flags=(unconfined)"));
        assert!(profile.contains("userns,"));
        assert!(!profile.contains("/usr/bin/bwrap"));
        assert!(plan["human_command"]
            .as_str()
            .unwrap()
            .contains("setup muse"));
    }
}

#[test]
#[ignore = "live: RHAND_LIVE=1; installed Muse, no model call"]
fn free_muse_explicit_opt_out_is_in_shared_describe() {
    assert_eq!(std::env::var("RHAND_LIVE").as_deref(), Ok("1"));
    let out = rhand()
        .args(["describe", "-H", "muse", "--disable-sandbox", "hello"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let plan: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(plan["request"]["disable_sandbox"], true);
    assert_eq!(plan["invocation"]["disable_sandbox"]["source"], "cli");
    assert!(plan["command"]["args"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v == "--disable-sandbox"));
    let directory = tempfile::tempdir().unwrap();
    let config = directory.path().join("config.toml");
    std::fs::write(&config, "[presets.explicit]\nharness='muse'\ndisable_sandbox=true\n[presets.legacy]\nharness='muse'\nperms='yolo'\n").unwrap();
    for (preset, source) in [
        ("explicit", "preset:explicit"),
        ("legacy", "perms:preset:legacy"),
    ] {
        let out = rhand()
            .env("RHAND_NO_USER_CONFIG", "0")
            .env("RHAND_CONFIG", &config)
            .args(["describe", "-c", preset, "hello"])
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        let plan: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(plan["invocation"]["disable_sandbox"]["value"], true);
        assert_eq!(plan["invocation"]["disable_sandbox"]["source"], source);
    }
}

#[test]
fn mcp_refuses_explicit_sandbox_opt_out_below_yolo_ceiling() {
    use std::io::Write;
    let home = tempfile::tempdir().unwrap();
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_rhand"))
        .env("RHAND_NO_USER_CONFIG", "1")
        .env("RHAND_HOME", home.path())
        .env_remove("RHAND_HOST")
        .args(["mcp", "--max-perms", "workspace-write"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"rhand_describe\",\"arguments\":{\"harness\":\"muse\",\"prompt\":\"hello\",\"disable_sandbox\":true}}}\n").unwrap();
    let output = child.wait_with_output().unwrap();
    let response: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(response["result"]["isError"], true, "{response}");
    assert!(response.to_string().contains("disable_sandbox"));
    assert!(response.to_string().contains("ceiling"));
}

#[test]
#[ignore = "live: RHAND_LIVE=1; installed Muse, no model call"]
fn free_muse_setup_json_never_prompts_for_sudo() {
    assert_eq!(std::env::var("RHAND_LIVE").as_deref(), Ok("1"));
    let mut closed = std::process::Command::new(env!("CARGO_BIN_EXE_rhand"));
    closed
        .env("RHAND_NO_USER_CONFIG", "1")
        .stdin(std::process::Stdio::null())
        .args(["setup", "muse", "--json"]);
    let out = Command::from_std(closed)
        .timeout(std::time::Duration::from_secs(10))
        .output()
        .unwrap();
    let plan: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(plan["schema"], "rhand.muse_setup/v1");
    assert_eq!(
        out.status.code(),
        Some(
            if plan["requires_admin"] == true
                || plan["failure"]["native_code"] == "unsafe_sandbox_path"
            {
                2
            } else if plan["preflight"]["status"] == "allowed" {
                0
            } else if plan["preflight"]["status"] == "refused" {
                1
            } else {
                2
            }
        )
    );
    if plan["restriction"] == true && plan["preflight"]["status"] == "refused" {
        assert!(!out.status.success());
        if plan["failure"]["native_code"] != "unsafe_sandbox_path" {
            assert_eq!(plan["failure"]["native_code"], "needs_admin");
        }
    }
}

#[test]
#[ignore = "live: RHAND_LIVE=1; real Muse sandbox admission, no model call"]
fn free_muse_default_sandbox_refuses_before_native_turn_when_probe_fails() {
    assert_eq!(std::env::var("RHAND_LIVE").as_deref(), Ok("1"));
    let setup = rhand().args(["setup", "muse", "--json"]).output().unwrap();
    let setup: Value = serde_json::from_slice(&setup.stdout).unwrap();
    let preview = rhand()
        .args(["describe", "-H", "muse", "hello"])
        .output()
        .unwrap();
    let plan: Value = serde_json::from_slice(&preview.stdout).unwrap();
    let home = tempfile::tempdir().unwrap();
    let out = rhand()
        .env("RHAND_HOME", home.path())
        .args([
            "run",
            "-H",
            "muse",
            "--json",
            "hello",
            "--",
            "--provider",
            "echo",
            "--no-session-log",
        ])
        .output()
        .unwrap();
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    if setup["preflight"]["status"] == "refused" {
        assert_eq!(preview.status.code(), Some(2));
        assert_eq!(plan["admission"], "refused");
        let sandbox = plan["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "sandbox")
            .unwrap();
        assert_eq!(sandbox["status"], "refused");
        assert_eq!(result["failure"]["native_code"], "sandbox_unavailable");
        assert_eq!(result["failure"]["class"], "invalid_request");
        assert!(result["failure"]["message"]
            .as_str()
            .unwrap()
            .contains("rhand setup muse"));
        assert!(result["exit"]["code"].is_null());
        assert!(result["harness"]["version"].is_null());
        assert!(result["native_session_id"].is_null());
        let run_dir = std::path::Path::new(result["run_dir"].as_str().unwrap());
        assert!(!run_dir.join("muse-prompt.txt").exists());
    } else if setup["preflight"]["status"] == "allowed" {
        assert!(out.status.success(), "{result}");
        assert_eq!(result["final_text"], "echo: hello");
    } else {
        assert_eq!(setup["preflight"]["status"], "unverified", "{setup}");
        let sandbox = plan["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "sandbox")
            .unwrap();
        assert_eq!(sandbox["status"], "unverified", "{plan}");
    }
}

#[test]
fn setup_refuses_an_unsafe_path_before_executing_it() {
    use std::os::unix::fs::PermissionsExt;
    let directory = tempfile::tempdir().unwrap();
    let binary = directory.path().join("muse-bin-tripwire");
    let marker = directory.path().join("executed");
    // A local tripwire is necessary: never make the user's real Muse binary unsafe.
    std::fs::write(
        &binary,
        "#!/bin/sh\n: > \"$RHAND_TEST_PROBE_MARKER\"\nexit 1\n",
    )
    .unwrap();
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o777)).unwrap();
    let out = rhand()
        .env("RHAND_MUSE_BIN", &binary)
        .env("RHAND_TEST_PROBE_MARKER", &marker)
        .args(["setup", "muse", "--dry-run", "--json"])
        .output()
        .unwrap();
    let plan: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(out.status.code(), Some(2), "{plan}");
    assert_eq!(plan["failure"]["native_code"], "unsafe_sandbox_path");
    assert!(plan["path_permissions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p["unsafe_write"] == true));
    assert!(
        !marker.exists(),
        "unsafe executable was probed before refusal"
    );
}

#[test]
fn removal_warns_for_an_unsafe_parent_and_the_real_script_removes_exact_bytes() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let native_directory = root.path().join("native");
    std::fs::create_dir(&native_directory).unwrap();
    let binary = native_directory.join("muse-bin-removal-tripwire");
    let executed = root.path().join("executed");
    std::fs::write(
        &binary,
        r#"#!/bin/sh
: > "$RHAND_TEST_PROBE_MARKER"
exit 1
"#,
    )
    .unwrap();
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
    let (_, profile) = rhand_muse::sandbox::profile(&binary).unwrap();
    let profile_directory = root.path().join("profiles");
    std::fs::create_dir(&profile_directory).unwrap();
    let profile_file = profile_directory.join("managed");
    std::fs::write(&profile_file, &profile).unwrap();
    // The managed bytes exist before another user gains write access to the parent.
    std::fs::set_permissions(&native_directory, std::fs::Permissions::from_mode(0o777)).unwrap();
    let output = rhand()
        .env("RHAND_MUSE_BIN", &binary)
        .env("RHAND_TEST_PROBE_MARKER", &executed)
        .args(["setup", "muse", "--remove", "--dry-run", "--json"])
        .timeout(std::time::Duration::from_secs(10))
        .output()
        .unwrap();
    let plan: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(output.status.code(), Some(0), "{plan}");
    assert!(plan["failure"].is_null(), "{plan}");
    let warning = plan["warnings"].as_array().unwrap()[0].as_str().unwrap();
    assert!(
        warning.contains("WARNING") && warning.contains("Removal remains available"),
        "{warning}"
    );
    assert!(
        warning.contains(native_directory.to_str().unwrap()),
        "{warning}"
    );
    assert!(plan["path_permissions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p["unsafe_write"] == true));
    assert_eq!(plan["profile"], profile);
    assert!(
        !executed.exists(),
        "removal must not probe the unsafe executable"
    );
    let text = rhand()
        .env("RHAND_MUSE_BIN", &binary)
        .env("RHAND_TEST_PROBE_MARKER", &executed)
        .args(["setup", "muse", "--remove", "--dry-run"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let text = String::from_utf8(text).unwrap();
    assert!(text.contains("WARNING") && text.contains("Owner/mode:"));
    // Kernel removal is forbidden here; execute the emitted real script with only
    // its privileged profile location and parser substituted by local test files.
    let parser = root.path().join("parser");
    let parsed = root.path().join("parsed");
    std::fs::write(
        &parser,
        r#"#!/bin/sh
[ "$1" = -R ] || exit 9
printf '%s' "$2" > "$RHAND_TEST_PARSER_MARKER"
"#,
    )
    .unwrap();
    std::fs::set_permissions(&parser, std::fs::Permissions::from_mode(0o700)).unwrap();
    let argv = plan["privileged_argv"].as_array().unwrap();
    let removed = std::process::Command::new("/bin/sh")
        .args(["-eu", "-c", argv[5].as_str().unwrap(), "rhand-test"])
        .arg(&profile_file)
        .arg(&profile)
        .arg("yes")
        .arg(&profile_directory)
        .arg(&parser)
        .env("RHAND_TEST_PARSER_MARKER", &parsed)
        .output()
        .unwrap();
    assert!(
        removed.status.success(),
        "{}",
        String::from_utf8_lossy(&removed.stderr)
    );
    assert!(!profile_file.exists());
    assert_eq!(
        std::fs::read_to_string(parsed).unwrap(),
        profile_file.to_str().unwrap()
    );
    assert!(!executed.exists());
}

#[test]
#[ignore = "live: RHAND_LIVE=1; real Muse echo with recorded opt-out, no model call"]
fn free_muse_opt_out_is_persisted_in_request_state_and_result_warning() {
    assert_eq!(std::env::var("RHAND_LIVE").as_deref(), Ok("1"));
    let home = tempfile::tempdir().unwrap();
    let out = rhand()
        .env("RHAND_HOME", home.path())
        .args([
            "run",
            "-H",
            "muse",
            "--disable-sandbox",
            "--json",
            "hello",
            "--",
            "--provider",
            "echo",
            "--no-session-log",
        ])
        .output()
        .unwrap();
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(out.status.success(), "{result}");
    let dir = std::path::Path::new(result["run_dir"].as_str().unwrap());
    let request: Value =
        serde_json::from_slice(&std::fs::read(dir.join("request.json")).unwrap()).unwrap();
    let state: Value =
        serde_json::from_slice(&std::fs::read(dir.join("state.json")).unwrap()).unwrap();
    assert_eq!(request["disable_sandbox"], true);
    assert_eq!(state["invocation"]["disable_sandbox"]["value"], true);
    assert_eq!(state["invocation"]["disable_sandbox"]["source"], "cli");
    assert!(result["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v.as_str().unwrap().contains("sandbox explicitly disabled")));
}

#[test]
fn pattern_plan_and_removal_survive_two_versions_and_a_missing_binary() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let mut plans = Vec::new();
    for version in ["one", "two", "already-removed"] {
        let binary = root.path().join(format!("muse-bin-{version}"));
        if version != "already-removed" {
            std::fs::write(&binary, "#!/bin/sh\nexit 99\n").unwrap();
            std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let out = rhand()
            .env("RHAND_MUSE_BIN", &binary)
            .args(["setup", "muse", "--remove", "--dry-run", "--json"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let plan: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(
            plan["attachment"],
            format!(
                "{}/muse-bin-*",
                root.path().canonicalize().unwrap().display()
            )
        );
        plans.push(plan);
    }
    for plan in &plans[1..] {
        assert_eq!(plan["profile_path"], plans[0]["profile_path"]);
        assert_eq!(plan["profile"], plans[0]["profile"]);
    }
}

#[test]
fn default_admission_refuses_world_writers_and_acl_writers_before_any_probe() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let directory = root.path().join("bin");
    std::fs::create_dir(&directory).unwrap();
    let binary = directory.join("muse-bin-tripwire");
    let marker = root.path().join("executed");
    std::fs::write(
        &binary,
        "#!/bin/sh\n: > \"$RHAND_TEST_PROBE_MARKER\"\nexit 0\n",
    )
    .unwrap();
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
    for acl in [false, true] {
        if acl {
            std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
            // A real named ACL; no account or privileged filesystem mutation.
            assert!(std::process::Command::new("/usr/bin/setfacl")
                .args(["-m", "u:65534:rwx"])
                .arg(&directory)
                .status()
                .unwrap()
                .success());
        } else {
            std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o777)).unwrap();
        }
        let out = rhand()
            .env("RHAND_MUSE_BIN", &binary)
            .env("RHAND_TEST_PROBE_MARKER", &marker)
            .args(["describe", "-H", "muse", "hello"])
            .output()
            .unwrap();
        let plan: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(plan["admission"], "refused", "{plan}");
        assert!(plan.to_string().contains("unsafe_sandbox_path"), "{plan}");
        assert!(
            !marker.exists(),
            "writer guard ran after executable probe (acl={acl})"
        );
    }
}

#[test]
fn setup_checks_other_matching_executables_before_probe() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let selected = root.path().join("muse-bin-selected");
    let sibling = root.path().join("muse-bin-other");
    let marker = root.path().join("executed");
    std::fs::write(
        &selected,
        "#!/bin/sh\n: > \"$RHAND_TEST_PROBE_MARKER\"\nexit 0\n",
    )
    .unwrap();
    std::fs::write(&sibling, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&selected, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::set_permissions(&sibling, std::fs::Permissions::from_mode(0o777)).unwrap();
    let out = rhand()
        .env("RHAND_MUSE_BIN", &selected)
        .env("RHAND_TEST_PROBE_MARKER", &marker)
        .args(["setup", "muse", "--json", "--dry-run"])
        .output()
        .unwrap();
    let plan: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        plan["failure"]["native_code"], "unsafe_sandbox_path",
        "{plan}"
    );
    assert!(!marker.exists());
}

#[test]
fn invalid_selected_suffix_is_rejected_before_probe_in_setup_and_describe() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let marker = root.path().join("executed");
    for suffix in [
        String::new(),
        "has space".into(),
        "é".into(),
        "x".repeat(129),
    ] {
        let binary = root.path().join(format!("muse-bin-{suffix}"));
        std::fs::write(
            &binary,
            "#!/bin/sh\n: > \"$RHAND_TEST_PROBE_MARKER\"\nexit 0\n",
        )
        .unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
        for arguments in [
            vec!["setup", "muse", "--json", "--dry-run"],
            vec!["describe", "-H", "muse", "hello"],
        ] {
            let out = rhand()
                .env("RHAND_MUSE_BIN", &binary)
                .env("RHAND_TEST_PROBE_MARKER", &marker)
                .args(arguments)
                .output()
                .unwrap();
            assert!(!out.status.success());
            assert!(!marker.exists(), "invalid suffix was probed: {suffix:?}");
        }
    }
}

#[test]
#[cfg(target_os = "linux")]
#[ignore = "live: RHAND_LIVE=1, installed CLI, no model call"]
fn free_real_muse_install_has_crisp_nonterminal_output_and_stale_override_guidance() {
    assert_eq!(std::env::var("RHAND_LIVE").as_deref(), Ok("1"));
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    let root = tempfile::tempdir().unwrap();
    let launcher = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join("muse"))
        .find(|path| path.is_file())
        .expect("install a recognized Muse launcher on PATH for this real local test");
    let native = rhand_muse::sandbox::resolve_binary(&launcher).unwrap();
    let release = "1.2.3-R4567.1";
    let selected = root.path().join(format!("muse-bin-{release}"));
    std::fs::copy(&launcher, root.path().join("muse")).unwrap();
    std::fs::copy(native, &selected).unwrap();
    std::fs::set_permissions(&selected, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(root.path().join(".muse-version"), format!("{release}\n")).unwrap();
    let missing = root.path().join("muse-bin-old");
    let expected = format!(
        "RHAND_MUSE_BIN points to {}, which no longer exists (Muse updates remove old versions). The current Muse is {}. Unset RHAND_MUSE_BIN (rhand finds the current Muse itself) or set it to the launcher {}.",
        missing.display(), selected.display(), root.path().join("muse").display()
    );
    for args in [
        vec!["setup", "muse"],
        vec!["describe", "-H", "muse", "hello"],
    ] {
        let out = rhand()
            .env("RHAND_MUSE_BIN", &missing)
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2));
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(text.contains(&expected), "{text}");
    }
    let path = std::env::join_paths(std::iter::once(root.path().to_path_buf()).chain(
        std::env::split_paths(&std::env::var_os("PATH").unwrap()).collect::<Vec<PathBuf>>(),
    ))
    .unwrap();
    let output = |args: &[&str], explicit: bool| {
        let mut cmd = rhand();
        cmd.env("PATH", &path)
            .env_remove("RHAND_MUSE_BIN")
            .args(args);
        if explicit {
            cmd.env("RHAND_MUSE_BIN", &selected);
        }
        cmd.output().unwrap()
    };
    // This host restricts userns and grants only the real install directory. A
    // copied native binary in a fresh directory exercises an actual refused probe.
    assert_eq!(rhand_muse::sandbox::restriction().unwrap(), Some(true));
    let out = output(&["setup", "muse"], false);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        "Muse sandbox: needs a one-time sudo grant. Run in a terminal: rhand setup muse\n"
    );
    assert!(out.stderr.is_empty());
    let json = output(&["setup", "muse", "--json"], false);
    assert_eq!(json.status.code(), Some(2));
    let plan: Value = serde_json::from_slice(&json.stdout).unwrap();
    let mut fields: Vec<_> = plan
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    fields.sort_unstable();
    assert_eq!(
        fields,
        vec![
            "attachment",
            "binary",
            "directory",
            "failure",
            "grant",
            "human_command",
            "invoking_uid",
            "legacy_profiles",
            "note",
            "path_permissions",
            "preflight",
            "privileged_argv",
            "profile",
            "profile_path",
            "remove",
            "requires_admin",
            "restriction",
            "schema",
            "warnings"
        ]
    );
    assert_eq!(plan["schema"], "rhand.muse_setup/v1");
    assert_eq!(plan["human_command"], "rhand setup muse");
    assert_eq!(plan["failure"]["native_code"], "needs_admin");
    assert_eq!(
        plan["preflight"]["failure"]["native_code"],
        "sandbox_unavailable"
    );
    assert_eq!(
        plan["preflight"]["failure"]["message"],
        format!("Muse is blocked by this host's AppArmor restriction ({}). Run once: rhand setup muse (or pass --disable-sandbox to run without Muse's sandbox; this choice is recorded).", selected.display())
    );
    let explicit = output(&["setup", "muse", "--json"], true);
    let explicit: Value = serde_json::from_slice(&explicit.stdout).unwrap();
    assert_eq!(
        explicit["human_command"],
        format!("RHAND_MUSE_BIN='{}' rhand setup muse", selected.display())
    );
    for args in [
        vec!["setup", "muse", "--dry-run"],
        vec!["setup", "muse", "--verbose"],
    ] {
        let out = output(&args, false);
        let text = String::from_utf8(out.stdout).unwrap();
        for detail in [
            "path, not the binary contents",
            "Directory:",
            "Attachment:",
            "Owner/mode:",
            plan["profile_path"].as_str().unwrap(),
            plan["profile"].as_str().unwrap(),
        ] {
            assert!(text.contains(detail), "missing {detail}: {text}");
        }
    }
    // Missing non-version names and existing non-executables keep the old error.
    for (name, contents) in [("other", None), ("muse-bin-present", Some(""))] {
        let binary = root.path().join(name);
        if let Some(contents) = contents {
            std::fs::write(&binary, contents).unwrap();
        }
        let out = rhand()
            .env("RHAND_MUSE_BIN", &binary)
            .args(["setup", "muse"])
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stderr);
        assert!(
            text.contains("which is not an executable file. Fix or unset RHAND_MUSE_BIN."),
            "{text}"
        );
    }
}

#[test]
#[cfg(target_os = "linux")]
#[ignore = "live: RHAND_LIVE=1; already granted real Muse install, no model call"]
fn free_muse_setup_ready_is_exactly_one_line() {
    assert_eq!(std::env::var("RHAND_LIVE").as_deref(), Ok("1"));
    let path = std::env::var_os("RHAND_MUSE_BIN")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::split_paths(&std::env::var_os("PATH")?)
                .map(|dir| dir.join("muse"))
                .find(|p| p.is_file())
        })
        .expect("set RHAND_MUSE_BIN or install Muse on PATH");
    let launcher = path.as_path();
    let native = rhand_muse::sandbox::resolve_binary(launcher).unwrap();
    let out = rhand()
        .env("RHAND_MUSE_BIN", launcher)
        .args(["setup", "muse"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        format!("Muse sandbox: ready ({})\n", native.display())
    );
    assert!(out.stderr.is_empty());
    let verbose = rhand()
        .env("RHAND_MUSE_BIN", launcher)
        .args(["setup", "muse", "--verbose"])
        .output()
        .unwrap();
    assert!(verbose.status.success());
    let verbose = String::from_utf8(verbose.stdout).unwrap();
    for detail in [
        "Owner/mode:",
        "Attachment:",
        "# Managed by rhand setup muse",
    ] {
        assert!(verbose.contains(detail), "{verbose}");
    }
}
