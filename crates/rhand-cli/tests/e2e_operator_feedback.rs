//! Feedback regressions: real binaries/processes; no mock harness.
mod common;
use common::{parse_json, TestEnv};

#[test]
fn missing_binary_overrides_are_named_by_list_and_doctor() {
    let mut env = TestEnv::new();
    env.with_config("[harnesses.custom]\nbin='unused'\nargs=[]\nprompt='stdin'\noutput='text'\nsuccess='exit_code'\n");
    for (harness, key) in [("muse", "RHAND_MUSE_BIN"), ("custom", "RHAND_CUSTOM_BIN")] {
        let missing = env.path("missing-executable");
        let listed = env
            .rhand_bare()
            .env(key, &missing)
            .args(["list", "harnesses"])
            .output()
            .unwrap();
        assert!(listed.status.success(), "{listed:?}");
        let text = String::from_utf8(listed.stdout).unwrap();
        let row = text.lines().find(|line| line.starts_with(harness)).unwrap();
        assert!(
            row.contains(&format!("binary: ${key}={} (missing)", missing.display())),
            "{row}"
        );
        let doctor = env
            .rhand_bare()
            .env(key, &missing)
            .args(["doctor", "--json"])
            .output()
            .unwrap();
        let report = parse_json(&doctor.stdout);
        let row = report["harnesses"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == harness)
            .unwrap();
        let reason = row["reason"].as_str().unwrap();
        assert!(
            reason.contains(key)
                && reason.to_lowercase().contains("fix")
                && reason.to_lowercase().contains("unset"),
            "{row}"
        );
    }
}

#[test]
fn own_scope_missing_sizes_teaches_the_allocation() {
    let env = TestEnv::new();
    for sizes in [
        vec![],
        vec!["--scope-memory-mib", "128"],
        vec!["--scope-swap-mib", "0"],
    ] {
        let out = env
            .rhand_bare()
            .args(["run", "--detach", "--own-scope"])
            .args(sizes)
            .arg("hi")
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2));
        let text = String::from_utf8_lossy(&out.stderr);
        assert!(text.contains("--own-scope requires --scope-memory-mib and --scope-swap-mib (for example --scope-memory-mib 8192 --scope-swap-mib 1024)"), "{text}");
    }
}

#[test]
#[ignore = "live: RHAND_LIVE=1 and real systemd user scopes"]
fn free_own_scope_oom_is_failed_without_cancel() {
    common::require_live("free_own_scope_oom_is_failed_without_cancel");
    let mut env = TestEnv::new();
    // The real allocator is preferentially killed; OOMPolicy=stop then signals the supervisor.
    env.with_config(r#"[harnesses.allocator]
bin='/usr/bin/python3'
args=['-c', 'import time; open("/proc/self/oom_score_adj", "w").write("1000"); time.sleep(1); chunks=[bytearray(8*1024*1024) for _ in range(128)]']
prompt='stdin'
output='text'
success='exit_code'
"#);
    let out = env
        .rhand_bare()
        .args([
            "run",
            "-H",
            "allocator",
            "--detach",
            "--own-scope",
            "--scope-memory-mib",
            "128",
            "--scope-swap-mib",
            "0",
            "--json",
            "allocate",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let launch = parse_json(&out.stdout);
    let id = launch["run_id"].as_str().unwrap();
    let out = env
        .rhand_bare()
        .args(["wait", id, "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let result = parse_json(&out.stdout);
    assert_eq!(result["status"], "failed", "{result}");
    assert_eq!(result["failure"]["class"], "resource_exhausted", "{result}");
    assert_eq!(result["failure"]["native_code"], "oom_killed");
    assert_eq!(result["failure"]["retryable"], true);
    let message = result["failure"]["message"].as_str().unwrap();
    assert!(
        message.contains(&format!("rhand-{id}.scope"))
            && message.contains("--scope-memory-mib 128"),
        "{message}"
    );
    let state = env
        .rhand_bare()
        .args(["status", id, "--json"])
        .output()
        .unwrap();
    assert_eq!(parse_json(&state.stdout)["cancel_requested"], false);
}

#[test]
#[ignore = "live: RHAND_LIVE=1 and real Muse echo provider"]
fn free_muse_tmpdir_in_workspace_is_invalid_request() {
    common::require_live("free_muse_tmpdir_in_workspace_is_invalid_request");
    let env = TestEnv::new();
    let out = env
        .rhand_live()
        .env("TMPDIR", &env.work)
        .args([
            "run",
            "-H",
            "muse",
            "--disable-sandbox",
            "--json",
            "hi",
            "--",
            "--provider",
            "echo",
            // Native process-lifetime output uses TMPDIR only when session logging is off.
            "--no-session-log",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let result = parse_json(&out.stdout);
    assert_eq!(result["failure"]["class"], "invalid_request", "{result}");
    assert_eq!(result["failure"]["native_code"], "muse_tmpdir_in_workspace");
    let message = result["failure"]["message"].as_str().unwrap();
    assert!(
        message.contains("produced process-lifetime tool-output root")
            && message.contains("TMPDIR outside the workspace"),
        "{message}"
    );
}

#[test]
fn doctor_reuses_the_muse_updater_diagnostic() {
    use std::os::unix::fs::PermissionsExt;
    let env = TestEnv::new();
    let missing = env.path("muse-bin-old");
    env.write(
        "muse",
        "#!/bin/sh\nlauncher_version=\"3\"\nactive_binary() { :; }\n",
    );
    env.write(".muse-version", "new\n");
    let current = env.write("muse-bin-new", "#!/bin/sh\nexit 0\n");
    std::fs::set_permissions(&current, std::fs::Permissions::from_mode(0o700)).unwrap();
    let out = env
        .rhand_bare()
        .env("RHAND_MUSE_BIN", &missing)
        .args(["doctor", "--json"])
        .output()
        .unwrap();
    let report = parse_json(&out.stdout);
    let row = report["harnesses"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "muse")
        .unwrap();
    let expected = rhand_muse::sandbox::stale_override_message(&missing).unwrap();
    assert_eq!(row["reason"], expected);
    assert_eq!(row["version_error"], expected);
}

#[test]
fn doctor_and_list_refuse_unrecognized_muse_launcher_on_path() {
    use std::os::unix::fs::PermissionsExt;

    let env = TestEnv::new();
    // A launcher that can answer --version but whose selector cannot be pinned.
    let launcher = env.write(
        "muse",
        "#!/bin/sh\nlauncher_version=\"9\"\nactive_binary() { :; }\nprintf '9.0\\n'\n",
    );
    std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o700)).unwrap();
    let diagnostic = "unrecognized Muse launcher version \"9\"";
    let run = |args: &[&str]| {
        env.rhand_bare()
            .env("PATH", launcher.parent().unwrap())
            .args(args)
            .output()
            .unwrap()
    };
    let doctor = parse_json(&run(&["doctor", "--json"]).stdout);
    let row = doctor["harnesses"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "muse")
        .unwrap();
    assert_eq!(row["verdict"], "unavailable", "{row}");
    assert!(
        row["reason"].as_str().unwrap().contains(diagnostic),
        "{row}"
    );
    assert!(row["version"].is_null(), "{row}");

    let listed = parse_json(&run(&["list", "harnesses", "--json"]).stdout);
    let row = listed
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "muse")
        .unwrap();
    assert_eq!(row["installed"], false, "{row}");
    assert!(
        row["binary_error"].as_str().unwrap().contains(diagnostic),
        "{row}"
    );
    let listed = String::from_utf8(run(&["list", "harnesses"]).stdout).unwrap();
    let row = listed
        .lines()
        .find(|line| line.starts_with("muse"))
        .unwrap();
    assert!(
        row.contains("installed=false") && row.contains(diagnostic),
        "{row}"
    );
}

#[test]
fn exit_137_alone_does_not_claim_oom() {
    let mut env = TestEnv::new();
    env.with_config("[harnesses.shell]\nbin='/bin/sh'\nargs=['-c', 'exit 137']\nprompt='stdin'\noutput='text'\nsuccess='exit_code'\n");
    let out = env
        .rhand_bare()
        .args(["run", "-H", "shell", "--json", "hi"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let result = parse_json(&out.stdout);
    assert_eq!(result["status"], "failed");
    assert_eq!(result["failure"]["class"], "harness_crash");
    assert_ne!(result["failure"]["native_code"], "oom_killed");
}
