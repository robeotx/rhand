//! Real local files and processes through the built binary; no harness/model mocks.
mod common;

use common::TestEnv;
use serde_json::{json, Value};
use std::process::Output;

fn condition(env: &TestEnv, value: Value) -> std::path::PathBuf {
    env.write("condition.json", &value.to_string())
}

fn outcome(out: Output, code: i32) -> Value {
    assert_eq!(out.status.code(), Some(code), "{out:?}");
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["schema"], "rhand.wait_event/v1");
    v
}

#[test]
fn file_ready_without_run_store() {
    let env = TestEnv::new();
    let target = env.write("work/ready", "contents must not appear in output");
    let input = condition(
        &env,
        json!({"schema":"rhand.wait_condition/v1", "kind":"file", "path":"ready"}),
    );
    let out = env
        .rhand_bare()
        .env("RHAND_HOME", "/dev/null/unwritable")
        .args(["wait", "--event"])
        .arg(input)
        .arg("--json")
        .output()
        .unwrap();
    let v = outcome(out, 0);
    assert_eq!(v["outcome"], "ready");
    assert_eq!(v["evidence"], json!({"path":target,"file_type":"regular"}));
    assert!(v["elapsed_ms"].is_u64());
}

#[test]
fn invalid_conditions_are_typed_usage_errors() {
    let env = TestEnv::new();
    for text in [
        "{".to_owned(),
        " ".repeat(65537),
        json!({"schema":"rhand.wait_condition/v1","kind":"file","path":"x","unknown":true})
            .to_string(),
    ] {
        let p = env.write("condition.json", &text);
        let v = outcome(
            env.rhand_bare()
                .args(["wait", "--json", "--event"])
                .arg(p)
                .output()
                .unwrap(),
            2,
        );
        assert_eq!(v["error"]["code"], "invalid_request");
        assert!(v.get("condition").is_none());
    }
}

fn spawn_wait(
    env: &TestEnv,
    input: &std::path::Path,
    timeout: Option<&str>,
) -> std::process::Child {
    use std::process::{Command, Stdio};
    let mut c = Command::new(common::rhand_bin());
    c.current_dir(&env.work)
        .env("RHAND_NO_USER_CONFIG", "1")
        .env("RHAND_HOME", &env.home)
        .env_remove("RHAND_HOST")
        .env_remove("RHAND_RUNS_DIR")
        .args(["wait", "--json", "--event"])
        .arg(input)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(t) = timeout {
        c.args(["--timeout", t]);
    }
    c.spawn().unwrap()
}
/// Wait for content, not just the file: a shell redirect creates it before `echo` writes.
fn wait_path(path: &std::path::Path) {
    let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !std::fs::metadata(path).is_ok_and(|m| m.len() > 0) {
        assert!(
            std::time::Instant::now() < until,
            "{} never had content",
            path.display()
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}
fn assert_group_gone(pgid: u32) {
    let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !rhand_runtime::store::group_members(pgid).is_empty() {
        assert!(std::time::Instant::now() < until, "group {pgid} survived");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}
fn command_condition(env: &TestEnv, script: &str) -> std::path::PathBuf {
    condition(
        env,
        json!({"schema":"rhand.wait_condition/v1","kind":"command","argv":["/bin/sh","-c",script]}),
    )
}

#[test]
fn file_appears_and_missing_times_out_without_creating_store() {
    let env = TestEnv::new();
    let input = condition(
        &env,
        json!({"schema":"rhand.wait_condition/v1","kind":"file","path":"ready"}),
    );
    let child = spawn_wait(&env, &input, Some("5"));
    std::thread::sleep(std::time::Duration::from_millis(150));
    env.write("work/ready", "external durable marker");
    assert_eq!(
        outcome(child.wait_with_output().unwrap(), 0)["outcome"],
        "ready"
    );
    assert!(!env.home.join("runs").exists());
    let input = condition(
        &env,
        json!({"schema":"rhand.wait_condition/v1","kind":"file","path":"missing"}),
    );
    assert_eq!(
        outcome(
            spawn_wait(&env, &input, Some("1"))
                .wait_with_output()
                .unwrap(),
            75
        )["outcome"],
        "not_ready"
    );
}

#[test]
fn command_transitions_without_overlapping_and_discards_stdout() {
    let env = TestEnv::new();
    let script = "echo $$ >> attempts; echo noise; [ ! -f active ] || exit 2; touch active; sleep 0.05; rm active; test -f ready";
    let input = command_condition(&env, script);
    let child = spawn_wait(&env, &input, Some("5"));
    wait_path(&env.work.join("attempts"));
    std::thread::sleep(std::time::Duration::from_millis(100));
    env.write("work/ready", "done");
    let v = outcome(child.wait_with_output().unwrap(), 0);
    assert_eq!(v["evidence"], json!({"exit_code":0}));
    let attempts = std::fs::read_to_string(env.work.join("attempts")).unwrap();
    assert!(attempts.lines().count() >= 2);
    assert!(v["elapsed_ms"].as_u64().unwrap() >= 1000);
    for pgid in attempts.lines() {
        assert_group_gone(pgid.parse().unwrap());
    }
}

#[test]
fn command_errors_are_not_readiness_or_wait_timeouts() {
    let env = TestEnv::new();
    for script in ["exit 2", "exit 75", "exit 124", "kill -TERM $$"] {
        let p = command_condition(&env, script);
        let v = outcome(
            spawn_wait(&env, &p, Some("2")).wait_with_output().unwrap(),
            1,
        );
        assert_eq!(v["error"]["code"], "check_failed");
    }
    let p = condition(
        &env,
        json!({"schema":"rhand.wait_condition/v1","kind":"command","argv":["/missing/predicate"]}),
    );
    let v = outcome(spawn_wait(&env, &p, None).wait_with_output().unwrap(), 1);
    assert_eq!(v["error"]["code"], "check_spawn_failed");
}

#[test]
fn deadline_check_budget_and_signals_kill_whole_group() {
    let env = TestEnv::new();
    for (name, timeout, signal, code, error) in [
        ("deadline", Some("1"), None, 75, None),
        ("budget", None, None, 1, Some("check_timeout")),
        (
            "interrupt",
            None,
            Some(libc::SIGINT),
            130,
            Some("interrupted"),
        ),
        (
            "terminate",
            None,
            Some(libc::SIGTERM),
            130,
            Some("interrupted"),
        ),
    ] {
        let script = format!(
            "trap '' TERM; sleep 300 & echo $$ > {name}.group; echo $! > {name}.descendant; wait"
        );
        let p = command_condition(&env, &script);
        let child = spawn_wait(&env, &p, timeout);
        wait_path(&env.work.join(format!("{name}.group")));
        let pgid: u32 = std::fs::read_to_string(env.work.join(format!("{name}.group")))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        if let Some(sig) = signal {
            assert_eq!(unsafe { libc::kill(child.id() as i32, sig) }, 0);
        }
        let v = outcome(child.wait_with_output().unwrap(), code);
        if let Some(e) = error {
            assert_eq!(v["error"]["code"], e);
        } else {
            assert_eq!(v["outcome"], "not_ready");
        }
        assert_group_gone(pgid);
    }
}

#[test]
fn killed_waiter_guard_stops_descendants() {
    let env = TestEnv::new();
    let p = command_condition(
        &env,
        "trap '' TERM; sleep 300 & echo $$ > group; echo $! > descendant; wait",
    );
    let mut child = spawn_wait(&env, &p, None);
    wait_path(&env.work.join("group"));
    let pgid: u32 = std::fs::read_to_string(env.work.join("group"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    assert_group_gone(pgid);
}

#[test]
fn malformed_semantics_and_mixed_modes_are_rejected() {
    let env = TestEnv::new();
    for bad in [
        json!({"schema":"wrong","kind":"file","path":"x"}),
        json!({"schema":"rhand.wait_condition/v1","kind":"time","path":"x"}),
        json!({"schema":"rhand.wait_condition/v1","kind":"file","path":""}),
        json!({"schema":"rhand.wait_condition/v1","kind":"file","path":"a\u{0}b"}),
        json!({"schema":"rhand.wait_condition/v1","kind":"command","argv":[]}),
        json!({"schema":"rhand.wait_condition/v1","kind":"command","argv":[""]}),
        json!({"schema":"rhand.wait_condition/v1","kind":"command","argv":["/bin/true","\u{0}"]}),
    ] {
        let p = condition(&env, bad);
        assert_eq!(
            outcome(spawn_wait(&env, &p, None).wait_with_output().unwrap(), 2)["error"]["code"],
            "invalid_request"
        );
    }
    let p = command_condition(&env, "exit 0");
    for extra in [vec!["run-id"], vec!["--mail"], vec!["--idle-after", "1"]] {
        let out = env
            .rhand_bare()
            .args(["wait", "--event"])
            .arg(&p)
            .args(extra)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{out:?}");
    }
    assert_eq!(
        outcome(
            spawn_wait(&env, &p, Some("0")).wait_with_output().unwrap(),
            2
        )["error"]["code"],
        "invalid_request"
    );
}

#[test]
fn sqlite_row_predicate_waits_for_a_committed_row_and_reports_errors() {
    let env = TestEnv::new();
    let script = env.write("work/check.py", "import sqlite3,sys\nc=sqlite3.connect('queue.sqlite')\nsys.exit(0 if c.execute('select 1 from queue where ready = 1').fetchone() else 1)\n");
    let init = std::process::Command::new("python3").current_dir(&env.work)
        .args(["-c","import sqlite3; c=sqlite3.connect('queue.sqlite'); c.execute('create table queue(ready integer)'); c.commit()"])
        .output().expect("python3 stdlib SQLite is required");
    assert!(init.status.success(), "{init:?}");
    let p = condition(
        &env,
        json!({"schema":"rhand.wait_condition/v1","kind":"command","argv":["python3",script]}),
    );
    let mut child = spawn_wait(&env, &p, Some("5"));
    std::thread::sleep(std::time::Duration::from_millis(200));
    assert!(
        child.try_wait().unwrap().is_none(),
        "empty SELECT is not ready"
    );
    let out = std::process::Command::new("python3").current_dir(&env.work)
        .args(["-c","import sqlite3; c=sqlite3.connect('queue.sqlite'); c.execute('insert into queue values (1)'); c.commit()"])
        .output().unwrap();
    assert!(out.status.success());
    assert_eq!(
        outcome(child.wait_with_output().unwrap(), 0)["outcome"],
        "ready"
    );
    env.write("work/check.py","import sqlite3,sys\ntry:\n sqlite3.connect('queue.sqlite').execute('select * from missing_table')\nexcept sqlite3.Error:\n sys.exit(2)\n");
    let v = outcome(
        spawn_wait(&env, &p, Some("2")).wait_with_output().unwrap(),
        1,
    );
    assert_eq!(v["error"]["code"], "check_failed");
}

#[test]
fn symlinks_nonregular_and_unreadable_paths_have_honest_outcomes() {
    use std::os::unix::fs::symlink;
    let env = TestEnv::new();
    env.write("work/real", "never read me");
    symlink("real", env.work.join("link")).unwrap();
    symlink("absent", env.work.join("dangling")).unwrap();
    for (path, code, result) in [
        ("link", 0, "ready"),
        ("dangling", 75, "not_ready"),
        (".", 1, "error"),
        ("/proc/1/mem/child", 1, "error"),
    ] {
        let p = condition(
            &env,
            json!({"schema":"rhand.wait_condition/v1","kind":"file","path":path}),
        );
        assert_eq!(
            outcome(
                spawn_wait(&env, &p, Some("1")).wait_with_output().unwrap(),
                code
            )["outcome"],
            result
        );
    }
}

#[test]
fn captured_path_cwd_environment_and_verbatim_arguments() {
    use std::os::unix::fs::PermissionsExt;
    let env = TestEnv::new();
    let script = env.write("work/bin/check", "#!/bin/sh\n[ \"${RHAND_RUNS_DIR-unset}\" = unset ] || exit 2\n[ \"$1\" = '' ] || exit 2\n[ \"$2\" = '$HOME*' ] || exit 2\n[ \"$HOME\" = \"$PWD/host-home\" ] || exit 2\necho \"$HOME\" >> observed-home\n[ -f ready ]\n");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    for program in ["check", "./bin/check"] {
        let p = condition(
            &env,
            json!({"schema":"rhand.wait_condition/v1","kind":"command","argv":[program,"","$HOME*"]}),
        );
        let mut command = std::process::Command::new(common::rhand_bin());
        command
            .current_dir(&env.work)
            .env("PATH", "bin:/usr/bin:/bin")
            .env("HOME", env.work.join("host-home"))
            .env("RHAND_RUNS_DIR", "/invalid/internal/pin")
            .env_remove("RHAND_HOST")
            .args(["wait", "--event"])
            .arg(&p)
            .args(["--json", "--timeout", "5"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let child = command.spawn().unwrap();
        wait_path(&env.work.join("observed-home"));
        env.write("work/ready", "done");
        let v = outcome(child.wait_with_output().unwrap(), 0);
        assert!(std::path::Path::new(v["condition"]["argv"][0].as_str().unwrap()).is_absolute());
        assert_eq!(v["condition"]["argv"][1], "");
        assert_eq!(v["condition"]["argv"][2], "$HOME*");
    }
    let homes = std::fs::read_to_string(env.work.join("observed-home")).unwrap();
    assert!(homes
        .lines()
        .all(|line| line == env.work.join("host-home").to_str().unwrap()));
}

#[test]
fn leftovers_are_stopped_before_the_next_check_and_stderr_is_bounded_redacted() {
    let env = TestEnv::new();
    let script = "if [ -f previous ]; then state=$(ps -o stat= -p $(cat previous)); case \"$state\" in \"\"|Z*) exit 0;; *) exit 2;; esac; fi; sleep 300 & echo $! > previous; echo $$ > previous-group; exit 1";
    let p = command_condition(&env, script);
    assert_eq!(
        outcome(
            spawn_wait(&env, &p, Some("6")).wait_with_output().unwrap(),
            0
        )["outcome"],
        "ready"
    );
    let pgid = std::fs::read_to_string(env.work.join("previous-group"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_group_gone(pgid);
    let p = command_condition(&env,"python3 -c 'import sys; sys.stderr.write(\"a\"*100000+\" Authorization: Bearer unit-test-secret-token\"); sys.exit(2)'");
    let v = outcome(
        spawn_wait(&env, &p, Some("5")).wait_with_output().unwrap(),
        1,
    );
    let message = v["error"]["message"].as_str().unwrap();
    assert!(message.len() < 4500, "stderr capture must stay bounded");
    assert!(!message.contains("unit-test-secret-token"), "{message}");
}

#[test]
fn completed_ready_wins_even_when_group_cleanup_crosses_deadline() {
    let env = TestEnv::new();
    let p = command_condition(&env,"sh -c 'trap \"\" TERM; echo started > child-started; sleep 300' & while [ ! -f child-started ]; do sleep 0.01; done; echo $$ > group; exit 0");
    let v = outcome(
        spawn_wait(&env, &p, Some("1")).wait_with_output().unwrap(),
        0,
    );
    assert_eq!(v["outcome"], "ready");
    assert!(
        v["elapsed_ms"].as_u64().unwrap() >= 1000,
        "cleanup must cross the wait deadline"
    );
    let pgid = std::fs::read_to_string(env.work.join("group"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_group_gone(pgid);
    let p = command_condition(&env, "sleep 2; echo too-late > late; exit 0");
    assert_eq!(
        outcome(
            spawn_wait(&env, &p, Some("1")).wait_with_output().unwrap(),
            75
        )["outcome"],
        "not_ready"
    );
    assert!(!env.work.join("late").exists());
}

#[test]
fn event_timeout_does_not_touch_an_independent_producer() {
    let env = TestEnv::new();
    let mut producer = std::process::Command::new("/bin/sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let p = command_condition(&env, "sleep 30");
    let out = spawn_wait(&env, &p, Some("1")).wait_with_output().unwrap();
    let alive = producer.try_wait().unwrap().is_none();
    producer.kill().unwrap();
    producer.wait().unwrap();
    assert_eq!(outcome(out, 75)["outcome"], "not_ready");
    assert!(alive, "event timeout must leave its producer alive");
}

#[test]
fn path_lookup_skips_a_candidate_this_user_cannot_execute() {
    use std::os::unix::fs::PermissionsExt;
    let env = TestEnv::new();
    let denied = env.write("work/first/check", "#!/bin/sh\nexit 2\n");
    let allowed = env.write("work/second/check", "#!/bin/sh\nexit 0\n");
    std::fs::set_permissions(denied, std::fs::Permissions::from_mode(0o001)).unwrap();
    std::fs::set_permissions(allowed, std::fs::Permissions::from_mode(0o700)).unwrap();
    let p = condition(
        &env,
        json!({"schema":"rhand.wait_condition/v1","kind":"command","argv":["check"]}),
    );
    let v = outcome(
        env.rhand_bare()
            .env("PATH", "first:second:/usr/bin:/bin")
            .args(["wait", "--event"])
            .arg(p)
            .args(["--timeout", "2", "--json"])
            .output()
            .unwrap(),
        0,
    );
    assert_eq!(
        v["condition"]["argv"][0],
        env.work.join("second/check").to_str().unwrap()
    );
}

#[test]
fn still_running_predicate_at_deadline_is_stopped_without_ready_evidence() {
    let env = TestEnv::new();
    let p = command_condition(
        &env,
        "echo $$ > predicate.pid; sleep 30; date +%s.%N > exited; exit 0",
    );
    let child = spawn_wait(&env, &p, Some("1"));
    wait_path(&env.work.join("predicate.pid"));
    // The shell creates predicate.pid before `echo` writes it; under load the
    // file can be observed empty (gate 2026-11-22: ParseIntError Empty).
    let pgid: u32 = (0..200)
        .find_map(|_| {
            let pid = std::fs::read_to_string(env.work.join("predicate.pid"))
                .ok()
                .and_then(|s| s.trim().parse().ok());
            if pid.is_none() {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            pid
        })
        .expect("predicate.pid never held a pid");
    let output = child.wait_with_output().unwrap();
    assert_group_gone(pgid);
    assert!(
        !env.work.join("exited").exists(),
        "the still-running predicate must be stopped"
    );
    let v = outcome(output, 75);
    assert_eq!(v["outcome"], "not_ready");
    assert!(v.get("evidence").is_none());
}

#[test]
fn delayed_waiter_preserves_a_command_that_exited_before_deadline() {
    let env = TestEnv::new();
    let p = command_condition(
        &env,
        "echo $$ > predicate.pid; sleep 0.2; date +%s.%N > exited; exit 0",
    );
    let started = std::time::Instant::now();
    let child = spawn_wait(&env, &p, Some("1"));
    wait_path(&env.work.join("predicate.pid"));
    let pid: u32 = std::fs::read_to_string(env.work.join("predicate.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGSTOP) }, 0);
    let until = started + std::time::Duration::from_millis(800);
    let mut timely = false;
    while std::time::Instant::now() < until {
        if env.work.join("exited").exists()
            && rhand_runtime::store::proc_stat(pid).is_some_and(|p| p.state == 'Z')
        {
            timely = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    std::thread::sleep(std::time::Duration::from_millis(2500));
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGCONT) }, 0);
    let output = child.wait_with_output().unwrap();
    assert_group_gone(pid);
    assert!(
        timely,
        "real predicate exit must be observed before the one-second deadline"
    );
    assert_eq!(outcome(output, 0)["outcome"], "ready");
}

#[test]
fn suspended_waiter_evaluates_current_success_or_nonzero_exit_at_deadline() {
    for (predicate_exit, expected) in [(0, 0), (1, 75), (2, 75)] {
        let env = TestEnv::new();
        let p = command_condition(
            &env,
            &format!(
                "echo $$ > predicate.pid; sleep 2; echo exited > exited; exit {predicate_exit}"
            ),
        );
        let child = spawn_wait(&env, &p, Some("1"));
        wait_path(&env.work.join("predicate.pid"));
        let pid: u32 = std::fs::read_to_string(env.work.join("predicate.pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGSTOP) }, 0);
        std::thread::sleep(std::time::Duration::from_millis(2500));
        let exited = env.work.join("exited").exists()
            && rhand_runtime::store::proc_stat(pid).is_some_and(|p| p.state == 'Z');
        assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGCONT) }, 0);
        let out = child.wait_with_output().unwrap();
        assert_group_gone(pid);
        assert!(
            exited,
            "predicate must have exited while the waiter was suspended"
        );
        let v = outcome(out, expected);
        assert_eq!(
            v["outcome"],
            if predicate_exit == 0 {
                "ready"
            } else {
                "not_ready"
            }
        );
    }
}
