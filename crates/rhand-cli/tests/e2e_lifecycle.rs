//! Lifecycle features use real shell processes, files and systemd scopes, no mock harness.
mod common;
use common::{parse_json, TestEnv};
use std::process::Command;

fn shell_env() -> TestEnv {
    let mut env = TestEnv::new();
    env.with_config("[harnesses.shell]\nbin='/bin/sh'\nargs=['-c', 'sleep 1; printf LEG_OK']\nprompt='stdin'\noutput='text'\nsuccess='exit_code'\n");
    env
}

#[test]
fn detach_acknowledges_readiness_before_immediate_cancel() {
    immediate_cancel(false);
}

#[test]
#[ignore = "requires RHAND_LIVE=1 and systemd user scopes"]
fn free_independent_detach_acknowledges_readiness_before_immediate_cancel() {
    immediate_cancel(true);
}

fn immediate_cancel(independent: bool) {
    let mut env = shell_env();
    env.with_config("[harnesses.shell]\nbin='/bin/sh'\nargs=['-c', 'sleep 30']\nprompt='stdin'\noutput='text'\nsuccess='exit_code'\n");
    let out = env
        .rhand_bare()
        .args(["run", "-H", "shell", "--detach", "--json"])
        .args(if independent { OWN_SCOPE } else { &[] })
        .arg("hold")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let launch = parse_json(&out.stdout);
    let id = launch["run_id"].as_str().unwrap();
    let state =
        parse_json(&std::fs::read(env.home.join("runs").join(id).join("state.json")).unwrap());
    let cancel = env
        .rhand_bare()
        .args(["cancel", id, "--wait", "10", "--json"])
        .output()
        .unwrap();
    assert_eq!(cancel.status.code(), Some(130), "{cancel:?}");
    let result = env
        .rhand_bare()
        .args(["result", id, "--json"])
        .output()
        .unwrap();
    assert_eq!(parse_json(&result.stdout)["status"], "cancelled");
    assert_eq!(
        state["custody"]["mode"],
        if independent {
            "independent"
        } else {
            "inherited"
        }
    );
    assert_eq!(state["custody"]["ready"], true);
    assert!(state["pid_start"].as_u64().is_some());
    assert!(state["boot_id"].as_str().is_some());
    record("immediate_cancel", &env, id);
}

#[test]
fn own_scope_requires_explicit_allocation() {
    let env = shell_env();
    let out = env
        .rhand_bare()
        .args(["run", "-H", "shell", "--detach", "--own-scope", "hold"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("scope-memory-mib"),
        "{out:?}"
    );
}

#[test]
#[ignore = "requires RHAND_LIVE=1 and the systemd user manager"]
fn free_own_scope_outlives_launching_shell() {
    assert_eq!(std::env::var("RHAND_LIVE").as_deref(), Ok("1"));
    let env = shell_env();
    let mut shell = Command::new("/bin/sh");
    for (key, _) in std::env::vars_os() {
        if key.to_str().is_some_and(|k| k.starts_with("RHAND_")) {
            shell.env_remove(key);
        }
    }
    let out = shell
        .args([
            "-c",
            "\"$1\" run -H shell --detach --own-scope --scope-memory-mib 2048 --scope-swap-mib 0 --json hold",
            "launcher",
        ])
        .arg(common::rhand_bin())
        .current_dir(&env.work)
        .env("RHAND_HOME", &env.home)
        .env("RHAND_CONFIG", env.config.as_ref().unwrap())
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let launch = parse_json(&out.stdout);
    let id = launch["run_id"].as_str().unwrap();
    let receipt = std::fs::read(env.home.join("runs").join(id).join("state.json")).unwrap();
    let receipt = parse_json(&receipt);
    let receipt = &receipt["custody"];
    assert_eq!(receipt["memory_max_bytes"], 2_u64 * 1024 * 1024 * 1024);
    assert!(receipt["cgroup"]
        .as_str()
        .unwrap()
        .contains(&format!("rhand-{id}.scope")));
    let settled = env
        .rhand_bare()
        .args(["wait", id, "--json"])
        .output()
        .unwrap();
    assert!(settled.status.success(), "{settled:?}");
    let result = parse_json(&settled.stdout);
    assert_eq!(result["status"], "succeeded");
    assert_eq!(result["final_text"], "LEG_OK");
    record("natural_success", &env, id);
    let read = env
        .rhand_bare()
        .args(["result", id, "--json"])
        .output()
        .unwrap();
    assert_eq!(parse_json(&read.stdout)["run_id"], id);
    eprintln!("own-scope real run: {id}");
}

#[test]
fn own_scope_refuses_unavailable_manager() {
    let env = shell_env();
    let out = env
        .rhand_bare()
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            "unix:path=/nonexistent/rhand-s14-bus",
        )
        .args([
            "run",
            "-H",
            "shell",
            "--detach",
            "--own-scope",
            "--scope-memory-mib",
            "2048",
            "--scope-swap-mib",
            "0",
            "hold",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success(), "{out:?}");
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(
        error.contains("own-scope") && error.contains("systemd"),
        "{error}"
    );
    assert!(
        out.stdout.is_empty(),
        "failed launch must not return a handle"
    );
    let runs = std::fs::read_dir(env.home.join("runs"))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(runs.len(), 1);
    let result = parse_json(&std::fs::read(runs[0].path().join("result.json")).unwrap());
    assert_eq!(result["failure"]["native_code"], "detached_launch_failed");
    assert_eq!(result["status"], "failed");
}

const OWN_SCOPE: &[&str] = &[
    "--own-scope",
    "--scope-memory-mib",
    "256",
    "--scope-swap-mib",
    "0",
];

fn long_env() -> TestEnv {
    let mut env = shell_env();
    env.with_config("[harnesses.shell]\nbin='/bin/sh'\nargs=['-c', 'sleep 30']\nprompt='stdin'\noutput='text'\nsuccess='exit_code'\n");
    env
}

fn launch(env: &TestEnv, independent: bool) -> String {
    let out = env
        .rhand_bare()
        .args(["run", "-H", "shell", "--detach", "--json"])
        .args(if independent { OWN_SCOPE } else { &[] })
        .arg("hold")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    parse_json(&out.stdout)["run_id"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn state(env: &TestEnv, id: &str) -> serde_json::Value {
    parse_json(&std::fs::read(env.home.join("runs").join(id).join("state.json")).unwrap())
}

fn record(event: &str, env: &TestEnv, id: &str) {
    let st = state(env, id);
    common::live_report(
        &format!("r06_{}_{}", st["custody"]["mode"].as_str().unwrap(), event),
        serde_json::json!({"run_id": id, "custody": st["custody"], "status": st["status"], "source": "real_process"}),
    );
}

fn until(mut check: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !check() {
        assert!(
            std::time::Instant::now() < deadline,
            "process condition did not become true"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

fn alive(pid: u32) -> bool {
    rhand_runtime::store::proc_stat(pid).is_some_and(|stat| !matches!(stat.state, 'Z' | 'X'))
}

fn cancel(env: &TestEnv, id: &str) {
    let out = env
        .rhand_bare()
        .args(["cancel", id, "--wait", "10", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(130), "{out:?}");
    assert_eq!(parse_json(&out.stdout)["status"], "cancelled");
    assert_eq!(state(env, id)["custody"]["ready"], true);
}

// The launcher has its own session so killing its group cannot signal the test runner.
fn launcher(
    env: &TestEnv,
    independent: bool,
    scoped: bool,
    exit: bool,
) -> (std::process::Child, String) {
    use std::os::unix::process::CommandExt;
    let unit = format!(
        "rhand-r06-test-{}",
        env.work
            .parent()
            .unwrap()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .replace('.', "")
    );
    let mut cmd = if scoped {
        let mut cmd = Command::new("systemd-run");
        cmd.args([
            "--user",
            "--scope",
            "--quiet",
            "--collect",
            "--unit",
            &unit,
            "--",
            "/bin/sh",
        ]);
        cmd
    } else {
        Command::new("/bin/sh")
    };
    for (key, _) in std::env::vars_os() {
        if key.to_str().is_some_and(|k| k.starts_with("RHAND_")) {
            cmd.env_remove(key);
        }
    }
    cmd.args([
        "-c",
        if exit {
            "\"$1\" run -H shell --detach --json $2 hold > launch.json"
        } else {
            "\"$1\" run -H shell --detach --json $2 hold > launch.json && exec sleep 30"
        },
        "launcher",
    ])
    .arg(common::rhand_bin())
    .arg(if independent {
        OWN_SCOPE.join(" ")
    } else {
        String::new()
    })
    .current_dir(&env.work)
    .env("RHAND_HOME", &env.home)
    .env("RHAND_CONFIG", env.config.as_ref().unwrap())
    .stdout(std::process::Stdio::null())
    .stderr(std::process::Stdio::null());
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    (cmd.spawn().unwrap(), unit)
}

fn parent_lifetime(independent: bool, event: &str) {
    let env = long_env();
    let (mut parent, _) = launcher(&env, independent, false, event == "exit");
    let path = env.work.join("launch.json");
    until(|| {
        std::fs::read(&path)
            .is_ok_and(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).is_ok())
    });
    let launch = parse_json(&std::fs::read(path).unwrap());
    let id = launch["run_id"].as_str().unwrap();
    until(|| state(&env, id)["child_pid"].is_u64());
    let child = state(&env, id)["child_pid"].as_u64().unwrap() as u32;
    assert!(alive(child));
    if event != "exit" {
        unsafe {
            libc::kill(
                if event == "group" {
                    -(parent.id() as i32)
                } else {
                    parent.id() as i32
                },
                if event == "group" {
                    libc::SIGTERM
                } else {
                    libc::SIGKILL
                },
            );
        }
    }
    parent.wait().unwrap();
    assert!(alive(state(&env, id)["pid"].as_u64().unwrap() as u32));
    assert!(alive(child));
    cancel(&env, id);
    record(&format!("parent_{event}"), &env, id);
}

#[test]
fn inherited_parent_exit() {
    parent_lifetime(false, "exit");
}
#[test]
fn inherited_parent_sigkill() {
    parent_lifetime(false, "kill");
}
#[test]
fn inherited_parent_group_cancel() {
    parent_lifetime(false, "group");
}
#[test]
#[ignore = "requires RHAND_LIVE=1 and systemd user scopes"]
fn free_independent_parent_exit() {
    parent_lifetime(true, "exit");
}
#[test]
#[ignore = "requires RHAND_LIVE=1 and systemd user scopes"]
fn free_independent_parent_sigkill() {
    parent_lifetime(true, "kill");
}
#[test]
#[ignore = "requires RHAND_LIVE=1 and systemd user scopes"]
fn free_independent_parent_group_cancel() {
    parent_lifetime(true, "group");
}

fn scope_kill(independent: bool) {
    let env = long_env();
    let (mut parent, unit) = launcher(&env, independent, true, false);
    let path = env.work.join("launch.json");
    until(|| {
        std::fs::read(&path)
            .is_ok_and(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).is_ok())
    });
    let id = parse_json(&std::fs::read(path).unwrap())["run_id"]
        .as_str()
        .unwrap()
        .to_owned();
    until(|| state(&env, &id)["child_pid"].is_u64());
    let st = state(&env, &id);
    let supervisor = st["pid"].as_u64().unwrap() as u32;
    let child = st["child_pid"].as_u64().unwrap() as u32;
    assert!(alive(child));
    let out = Command::new("systemctl")
        .args([
            "--user",
            "kill",
            "--signal=SIGKILL",
            "--kill-whom=all",
            &format!("{unit}.scope"),
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    parent.wait().unwrap();
    if independent {
        assert!(alive(supervisor));
        assert!(alive(child));
        cancel(&env, &id);
    } else {
        until(|| !alive(supervisor) && !alive(child));
        let out = env
            .rhand_bare()
            .args(["status", &id, "--json"])
            .output()
            .unwrap();
        assert_eq!(parse_json(&out.stdout)["status"], "failed", "{out:?}");
        let result = env
            .rhand_bare()
            .args(["result", &id, "--json"])
            .output()
            .unwrap();
        assert_eq!(
            parse_json(&result.stdout)["failure"]["class"],
            "harness_crash"
        );
    }
    record("enclosing_scope_kill", &env, &id);
}

#[test]
#[ignore = "requires RHAND_LIVE=1 and real systemd user scopes"]
fn free_inherited_enclosing_scope_kill() {
    scope_kill(false);
}
#[test]
#[ignore = "requires RHAND_LIVE=1 and real systemd user scopes"]
fn free_independent_enclosing_scope_kill() {
    scope_kill(true);
}

fn boot_mismatch(independent: bool) {
    let env = long_env();
    let id = launch(&env, independent);
    until(|| state(&env, &id)["child_pid"].is_u64());
    let mut st = state(&env, &id);
    let original = st["boot_id"].clone();
    st["boot_id"] = "another-boot".into();
    let path = env.home.join("runs").join(&id).join("state.json");
    let replace = |st: &serde_json::Value| {
        let temp = path.with_extension("test-replace");
        std::fs::write(&temp, serde_json::to_vec(st).unwrap()).unwrap();
        std::fs::rename(temp, &path).unwrap();
    };
    replace(&st);
    let out = env
        .rhand_bare()
        .args(["cancel", &id, "--json"])
        .output()
        .unwrap();
    let refused = parse_json(&out.stdout)["outcome"].clone();
    st["boot_id"] = original;
    replace(&st);
    let stayed_alive = alive(st["pid"].as_u64().unwrap() as u32);
    cancel(&env, &id);
    assert_eq!(refused, "identity_mismatch");
    assert!(stayed_alive);
    record("boot_mismatch", &env, &id);
}
#[test]
fn inherited_boot_mismatch() {
    boot_mismatch(false);
}
#[test]
#[ignore = "requires RHAND_LIVE=1 and systemd user scopes"]
fn free_independent_boot_mismatch() {
    boot_mismatch(true);
}

fn descendants(independent: bool, kill_owner: bool) {
    let mut env = long_env();
    env.with_config("[harnesses.shell]\nbin='/bin/sh'\nargs=['-c', \"sleep 30 & echo $! > direct.pid; setsid /bin/sh -c 'echo $$ > escaped.pid; exec sleep 30' & wait\"]\nprompt='stdin'\noutput='text'\nsuccess='exit_code'\n");
    let id = launch(&env, independent);
    let pid = |name| {
        std::fs::read_to_string(env.work.join(name))
            .ok()
            .and_then(|value| value.trim().parse::<u32>().ok())
    };
    until(|| pid("direct.pid").is_some() && pid("escaped.pid").is_some());
    let direct = pid("direct.pid").unwrap();
    let escaped = pid("escaped.pid").unwrap();
    if kill_owner {
        let st = state(&env, &id);
        unsafe {
            libc::kill(st["pid"].as_u64().unwrap() as i32, libc::SIGKILL);
        }
        until(|| !alive(direct));
        let escaped_survived = alive(escaped);
        // Owner death prevents its subreaper sweep: clean up this test's escaped process.
        unsafe {
            libc::kill(escaped as i32, libc::SIGKILL);
        }
        until(|| !alive(escaped));
        assert!(
            escaped_survived,
            "setsid descendant is outside the group guard"
        );
        until(|| {
            let out = env
                .rhand_bare()
                .args(["status", &id, "--json"])
                .output()
                .unwrap();
            parse_json(&out.stdout)["state"] == "settled"
        });
    } else {
        cancel(&env, &id);
        until(|| !alive(direct) && !alive(escaped));
    }
    record(
        if kill_owner {
            "owner_sigkill_escaped_survives"
        } else {
            "cancel_cleans_group_and_escaped"
        },
        &env,
        &id,
    );
}
#[test]
fn inherited_cancel_cleans_group_and_escaped_descendant() {
    descendants(false, false);
}
#[test]
fn inherited_owner_death_leaves_escaped_descendant() {
    descendants(false, true);
}
#[test]
#[ignore = "requires RHAND_LIVE=1 and systemd user scopes"]
fn free_independent_cancel_cleans_group_and_escaped_descendant() {
    descendants(true, false);
}
#[test]
#[ignore = "requires RHAND_LIVE=1 and systemd user scopes"]
fn free_independent_owner_death_leaves_escaped_descendant() {
    descendants(true, true);
}

#[test]
fn unverified_scope_refuses_before_native_spawn() {
    let mut env = long_env();
    env.with_config("[harnesses.shell]\nbin='/bin/sh'\nargs=['-c', 'touch child-started']\nprompt='stdin'\noutput='text'\nsuccess='exit_code'\n");
    let req = rhand_core::RunRequest {
        harness: "shell".into(),
        prompt: "hold".into(),
        cwd: Some(env.work.clone()),
        ..Default::default()
    };
    let store = rhand_runtime::RunStore::at(env.home.join("runs"));
    let handle = store.create(&req).unwrap();
    let mut payload = rhand_runtime::DetachedPayload::for_request(&req);
    payload.scope_limits = Some(rhand_runtime::scope::ScopeLimits {
        memory_max_bytes: 256 * 1024 * 1024,
        memory_swap_max_bytes: 0,
    });
    let child = env
        .rhand_bare()
        .args(["__supervise", &handle.run_id])
        .env("RHAND_RUNS_DIR", store.root())
        .write_stdin(serde_json::to_vec(&payload).unwrap())
        .output()
        .unwrap();
    // The real supervisor remains in the inherited cgroup, so this allocation is unverified.
    assert!(!child.status.success(), "{child:?}");
    assert!(!env.work.join("child-started").exists());
    assert_eq!(
        handle
            .result()
            .unwrap()
            .unwrap()
            .failure
            .unwrap()
            .native_code
            .as_deref(),
        Some("detached_launch_failed")
    );
    assert!(handle.state().unwrap().custody.is_none());
}

#[test]
#[ignore = "requires RHAND_LIVE=1 and real systemd user scopes"]
fn free_independent_mismatched_limits_refuses_before_native_spawn() {
    use std::io::Write;
    let mut env = long_env();
    env.with_config("[harnesses.shell]\nbin='/bin/sh'\nargs=['-c', 'touch child-started']\nprompt='stdin'\noutput='text'\nsuccess='exit_code'\n");
    let req = rhand_core::RunRequest {
        harness: "shell".into(),
        prompt: "hold".into(),
        cwd: Some(env.work.clone()),
        ..Default::default()
    };
    let store = rhand_runtime::RunStore::at(env.home.join("runs"));
    let handle = store.create(&req).unwrap();
    let mut payload = rhand_runtime::DetachedPayload::for_request(&req);
    payload.scope_limits = Some(rhand_runtime::scope::ScopeLimits {
        memory_max_bytes: 512 * 1024 * 1024,
        memory_swap_max_bytes: 0,
    });
    let membership = std::fs::read_to_string("/proc/self/cgroup").unwrap();
    let group = membership
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .unwrap();
    payload.scope_parent_slice =
        Some(group[..group.rfind(".slice/").unwrap() + ".slice/".len()].to_owned());
    let mut cmd = Command::new("systemd-run");
    for (key, _) in std::env::vars_os() {
        if key.to_str().is_some_and(|k| k.starts_with("RHAND_")) {
            cmd.env_remove(key);
        }
    }
    let mut child = cmd
        .args([
            "--user",
            "--scope",
            "--slice-inherit",
            "--quiet",
            "--collect",
        ])
        .arg(format!("--unit=rhand-{}", handle.run_id))
        .args([
            "--property=MemoryMax=268435456",
            "--property=MemorySwapMax=0",
            "--",
        ])
        .arg(common::rhand_bin())
        .args(["__supervise", &handle.run_id])
        .current_dir(&env.work)
        .env("RHAND_HOME", &env.home)
        .env("RHAND_RUNS_DIR", store.root())
        .env("RHAND_CONFIG", env.config.as_ref().unwrap())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&serde_json::to_vec(&payload).unwrap())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(!out.status.success(), "{out:?}");
    assert!(!env.work.join("child-started").exists());
    let failure = handle.result().unwrap().unwrap().failure.unwrap();
    assert_eq!(
        failure.native_code.as_deref(),
        Some("detached_launch_failed")
    );
    assert!(
        failure
            .message
            .contains("memory.max or memory.swap.max differs"),
        "{failure:?}"
    );
    assert!(handle.state().unwrap().custody.is_none());
    common::live_report(
        "r06_mismatched_kernel_limits",
        serde_json::json!({"run_id": handle.run_id, "status": "failed", "source": "real_cgroup", "requested_memory_max_bytes": 536870912_u64, "actual_memory_max_bytes": 268435456_u64, "child_started": false}),
    );
}

fn nested_parent_cancel(independent: bool) {
    let mut env = long_env();
    let script = format!(
        "\"$1\" run -H worker --detach --json {} hold > nested.json; sleep 30",
        if independent {
            OWN_SCOPE.join(" ")
        } else {
            String::new()
        }
    );
    env.with_config(&format!("[harnesses.shell]\nbin='/bin/sh'\nargs=['-c', {script:?}, 'parent', {binary:?}]\nprompt='stdin'\noutput='text'\nsuccess='exit_code'\n[harnesses.worker]\nbin='/bin/sh'\nargs=['-c', 'sleep 30']\nprompt='stdin'\noutput='text'\nsuccess='exit_code'\n", binary=common::rhand_bin().to_str().unwrap()));
    let parent = launch(&env, false);
    let path = env.work.join("nested.json");
    until(|| {
        std::fs::read(&path)
            .is_ok_and(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).is_ok())
    });
    let nested = parse_json(&std::fs::read(path).unwrap())["run_id"]
        .as_str()
        .unwrap()
        .to_owned();
    until(|| state(&env, &nested)["child_pid"].is_u64());
    let nested_state = state(&env, &nested);
    assert!(alive(nested_state["pid"].as_u64().unwrap() as u32));
    assert!(alive(nested_state["child_pid"].as_u64().unwrap() as u32));
    cancel(&env, &parent);
    let out = env
        .rhand_bare()
        .args(["status", &nested, "--json"])
        .output()
        .unwrap();
    assert_eq!(parse_json(&out.stdout)["state"], "running");
    assert!(alive(nested_state["pid"].as_u64().unwrap() as u32));
    assert!(alive(nested_state["child_pid"].as_u64().unwrap() as u32));
    let out = env
        .rhand_bare()
        .args(["result", &parent, "--json"])
        .output()
        .unwrap();
    assert!(parse_json(&out.stdout)["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|warning| warning
            .as_str()
            .unwrap()
            .contains(&format!("rhand cancel {nested}"))));
    cancel(&env, &nested);
    record(
        "enclosing_rhand_cancel_spares_verified_supervisor",
        &env,
        &nested,
    );
}

#[test]
fn inherited_nested_run_survives_enclosing_rhand_cancel_sweep() {
    nested_parent_cancel(false);
}

#[test]
#[ignore = "requires RHAND_LIVE=1 and systemd user scopes"]
fn free_independent_nested_run_survives_enclosing_rhand_cancel_sweep() {
    nested_parent_cancel(true);
}
