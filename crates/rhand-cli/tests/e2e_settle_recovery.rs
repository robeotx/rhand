//! Real CLI readers, kernel locks, orphan signals and the declared mailbox transport.
mod common;

use common::TestEnv;
use rhand_core::RunRequest;
use rhand_runtime::mailbox::Mailbox;
use rhand_runtime::{RunHandle, RunStore};
use serde_json::Value;
use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

fn until(mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !condition() {
        assert!(Instant::now() < deadline, "process condition timed out");
        std::thread::sleep(Duration::from_millis(10));
    }
}

struct Process(Option<Child>);
impl Process {
    fn pid(&self) -> u32 {
        self.0.as_ref().unwrap().id()
    }
    fn output(mut self) -> Output {
        self.0.take().unwrap().wait_with_output().unwrap()
    }
}
impl Drop for Process {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            unsafe {
                libc::kill(child.id() as i32, libc::SIGCONT);
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn spawn(env: &TestEnv, args: &[&str]) -> Process {
    let mut cmd = Command::new(common::rhand_bin());
    cmd.env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", &env.home)
        .env("RHAND_HOME", &env.home)
        .env("RHAND_NO_USER_CONFIG", "1")
        .current_dir(&env.work)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    Process(Some(cmd.spawn().unwrap()))
}

struct Group(Child);
impl Drop for Group {
    fn drop(&mut self) {
        unsafe {
            libc::kill(-(self.0.id() as i32), libc::SIGKILL);
        }
        let _ = self.0.wait();
    }
}

fn seed(env: &TestEnv, group: Option<u32>) -> RunHandle {
    let handle = RunStore::at(env.home.join("runs"))
        .create(&RunRequest::default())
        .unwrap();
    let mut owner = Command::new("true").spawn().unwrap();
    let pid = owner.id();
    owner.wait().unwrap();
    let mut state = handle.state().unwrap();
    state.state = rhand_runtime::Lifecycle::Running;
    state.pid = Some(pid);
    state.pid_start = None;
    state.child_pid = group;
    state.child_start = group.and_then(rhand_runtime::store::proc_start_time);
    handle.write_state(&state).unwrap();
    handle
}

fn lock(handle: &RunHandle) -> File {
    let file = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(handle.dir.join("settlement.lock"))
        .unwrap();
    assert_eq!(unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) }, 0);
    file
}

fn blocked_on_lock(pid: u32) {
    until(|| {
        std::fs::read_to_string(format!("/proc/{pid}/wchan"))
            .is_ok_and(|wchan| wchan.contains("locks_lock_inode_wait"))
    });
}

fn gated_group(env: &TestEnv) -> Group {
    let script = r#"trap 'echo ready > "$D/term"; while [ ! -e "$D/exit" ]; do sleep .01; done; exit 0' TERM
echo ready > "$D/ready"
while :; do sleep .01; done"#;
    let group = Group(
        Command::new("/bin/sh")
            .args(["-c", script])
            .env("D", env.path(""))
            .process_group(0)
            .spawn()
            .unwrap(),
    );
    until(|| env.path("ready").exists());
    group
}

#[test]
fn inconclusive_recheck_keeps_each_reader_unknown() {
    for reader in ["status", "result", "runs", "wait"] {
        let env = TestEnv::new();
        let handle = seed(&env, None);
        let held_lock = lock(&handle);
        let args = if reader == "runs" {
            vec![reader, "--json"]
        } else if reader == "wait" {
            vec![reader, &handle.run_id, "--timeout", "0", "--json"]
        } else {
            vec![reader, &handle.run_id, "--json"]
        };
        let process = spawn(&env, &args);
        blocked_on_lock(process.pid());
        let group = Group(
            Command::new("sleep")
                .arg("30")
                .process_group(0)
                .spawn()
                .unwrap(),
        );
        let mut state = handle.state().unwrap();
        state.state = rhand_runtime::Lifecycle::Running;
        state.child_pid = Some(group.0.id());
        state.child_start = rhand_runtime::store::proc_start_time(group.0.id());
        handle.write_state(&state).unwrap();
        drop(held_lock);
        let output = process.output();
        let expected = if matches!(reader, "result" | "wait") {
            75
        } else {
            0
        };
        assert_eq!(output.status.code(), Some(expected), "{reader}: {output:?}");
        if reader != "result" {
            let value: Value = serde_json::from_slice(&output.stdout).unwrap();
            let state = if reader == "wait" {
                &value["state"]
            } else {
                &value
            };
            assert_eq!(state["state"], "unknown", "{reader}: {value}");
        }
        assert!(handle.result().unwrap().is_none());
    }
}

#[test]
fn deferred_orphan_settlement_remembers_cancellation() {
    let env = TestEnv::new();
    let group = gated_group(&env);
    let handle = seed(&env, Some(group.0.id()));
    let held_lock = lock(&handle);
    let cancel = spawn(&env, &["cancel", &handle.run_id, "--json"]);
    until(|| env.path("term").exists());
    std::fs::write(env.path("exit"), b"").unwrap();
    blocked_on_lock(cancel.pid());
    let other = Group(
        Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap(),
    );
    let mut state = handle.state().unwrap();
    state.state = rhand_runtime::Lifecycle::Running;
    state.child_pid = Some(other.0.id());
    state.child_start = rhand_runtime::store::proc_start_time(other.0.id());
    handle.write_state(&state).unwrap();
    drop(held_lock);
    let output = cancel.output();
    assert!(output.status.success(), "{output:?}");
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["outcome"], "orphan_incomplete", "{value}");
    assert!(handle.result().unwrap().is_none());
    let marker = handle.dir.join("orphan-reaped");
    assert_eq!(std::fs::read(&marker).unwrap(), b"cancelled\n");
    assert_eq!(
        std::fs::metadata(marker).unwrap().permissions().mode() & 0o777,
        0o600
    );
    drop(other);
    let output = env
        .rhand_bare()
        .args(["status", &handle.run_id, "--json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let result = handle.result().unwrap().unwrap();
    assert_eq!(result.status, rhand_core::Status::Cancelled);
    assert_eq!(
        result.failure.unwrap().class,
        rhand_core::FailureClass::Cancelled
    );
    let output = env
        .rhand_bare()
        .args(["cancel", &handle.run_id, "--json"])
        .output()
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap()["outcome"],
        "too_late"
    );
    assert_eq!(
        handle.result().unwrap().unwrap().status,
        rhand_core::Status::Cancelled
    );
}

#[test]
fn cancel_reports_a_racing_readers_persisted_failure() {
    let env = TestEnv::new();
    let group = gated_group(&env);
    let handle = seed(&env, Some(group.0.id()));
    let cancel = spawn(&env, &["cancel", &handle.run_id, "--json"]);
    until(|| env.path("term").exists());
    assert_eq!(unsafe { libc::kill(cancel.pid() as i32, libc::SIGSTOP) }, 0);
    until(|| rhand_runtime::store::proc_stat(cancel.pid()).is_some_and(|s| s.state == 'T'));
    std::fs::write(env.path("exit"), b"").unwrap();
    until(|| rhand_runtime::store::group_members(group.0.id()).is_empty());
    let output = env
        .rhand_bare()
        .args(["result", &handle.run_id, "--json"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(
        handle.result().unwrap().unwrap().status,
        rhand_core::Status::Failed
    );
    assert_eq!(unsafe { libc::kill(cancel.pid() as i32, libc::SIGCONT) }, 0);
    let output = cancel.output();
    assert!(output.status.success(), "{output:?}");
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["outcome"], "not_running", "{value}");
    assert_eq!(value["requested"], true, "{value}");
    assert!(value["note"].is_null(), "{value}");
    assert!(
        value["message"].as_str().unwrap().contains("failed"),
        "{value}"
    );
    assert_eq!(
        handle.result().unwrap().unwrap().status,
        rhand_core::Status::Failed
    );
}

#[test]
fn settlement_lock_mode_and_plants_are_checked() {
    let env = TestEnv::new();
    let handle = seed(&env, None);
    let output = env
        .rhand_bare()
        .args(["status", &handle.run_id, "--json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        std::fs::metadata(handle.dir.join("settlement.lock"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    for symlink in [true, false] {
        let handle = seed(&env, None);
        let path = handle.dir.join("settlement.lock");
        let victim = env.write(
            if symlink {
                "symlink-victim"
            } else {
                "mode-victim"
            },
            "unchanged",
        );
        if symlink {
            std::os::unix::fs::symlink(&victim, &path).unwrap();
        } else {
            std::fs::write(&path, b"unchanged").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666)).unwrap();
        }
        let output = env
            .rhand_bare()
            .args(["status", &handle.run_id, "--json"])
            .output()
            .unwrap();
        assert!(!output.status.success(), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(if symlink {
                "symlink"
            } else {
                "writable"
            }),
            "{output:?}"
        );
        assert_eq!(std::fs::read(&victim).unwrap(), b"unchanged");
        assert_eq!(std::fs::read(&path).unwrap(), b"unchanged");
        assert!(handle.result().unwrap().is_none());
    }
}

#[test]
fn cold_mailbox_readers_preserve_interrupted_writes_with_missing_config() {
    for reader in ["status", "result", "runs"] {
        let mut env = TestEnv::new();
        let script = r#"IFS= read -r prompt
echo ready > "$D/ready"
while :; do sleep .01; done"#;
        env.with_config(&format!(
            r#"[harnesses.held]
bin = "sh"
args = ["-c", '''{script}''']
output = "jsonl"
text_pointer = "/t"
prompt = "stdin"
[harnesses.held.env]
D = "{}"
[harnesses.held.mailbox]
receipt_pointer = "/id"
idle_pointer = "/type"
idle_equals = "idle"
steer = true
"#,
            env.path("").display()
        ));
        let output = env
            .rhand_bare()
            .args(["run", "-H", "held", "--mailbox", "--detach", "hold"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let id = String::from_utf8(output.stdout).unwrap().trim().to_string();
        let handle = RunStore::at(env.home.join("runs")).open(&id).unwrap();
        until(|| env.path("ready").exists());
        let state = handle.state().unwrap();
        let owner = state.pid.unwrap();
        let pgid = state.child_pid.unwrap();
        struct Detached(u32, u32);
        impl Drop for Detached {
            fn drop(&mut self) {
                unsafe {
                    libc::kill(self.0 as i32, libc::SIGKILL);
                    libc::kill(-(self.1 as i32), libc::SIGKILL);
                }
            }
        }
        let _cleanup = Detached(owner, pgid);
        let mut ids = Vec::new();
        for text in ["x".repeat(60 * 1024), "y".repeat(60 * 1024), "M".into()] {
            let output = env
                .rhand_bare()
                .args(["send", &id, &text, "--mode", "steer", "--json"])
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            ids.push(
                serde_json::from_slice::<Value>(&output.stdout).unwrap()["id"]
                    .as_str()
                    .unwrap()
                    .to_string(),
            );
        }
        until(|| {
            let fold = Mailbox::open(&handle).unwrap().read().unwrap();
            fold.get(&ids[0]).unwrap().state.as_str() == "sent"
                && fold.get(&ids[2]).unwrap().state.as_str() == "reserved"
                && std::fs::read_to_string(handle.stdin_native_path())
                    .unwrap_or_default()
                    .lines()
                    .count()
                    == 3
        });
        unsafe {
            libc::kill(owner as i32, libc::SIGKILL);
            libc::kill(-(pgid as i32), libc::SIGKILL);
        }
        until(|| {
            !rhand_runtime::store::pid_alive(owner)
                && rhand_runtime::store::group_members(pgid).is_empty()
        });
        assert!(handle.result().unwrap().is_none());
        let journal = std::fs::read(handle.mail_path()).unwrap();
        let missing = env.write("missing-config.toml", "");
        for wrong_reader in ["status", "result", "runs", "wait", "cancel"] {
            let mut cmd = env.rhand_bare();
            cmd.env("RHAND_CONFIG", &missing).arg(wrong_reader);
            if wrong_reader != "runs" {
                cmd.arg(&id);
            }
            if wrong_reader == "wait" {
                cmd.args(["--timeout", "0"]);
            }
            let output = cmd.arg("--json").output().unwrap();
            assert_eq!(
                output.status.code(),
                Some(if matches!(wrong_reader, "result" | "wait") {
                    75
                } else {
                    0
                }),
                "{wrong_reader}: {output:?}"
            );
            assert!(
                handle.result().unwrap().is_none(),
                "wrong-config reader {wrong_reader} settled"
            );
            assert_eq!(std::fs::read(handle.mail_path()).unwrap(), journal);
        }
        let mut cmd = env.rhand_bare();
        cmd.arg(reader);
        if reader != "runs" {
            cmd.arg(&id);
        }
        let output = cmd.arg("--json").output().unwrap();
        assert_eq!(
            output.status.code(),
            Some(if reader == "result" { 1 } else { 0 }),
            "{output:?}"
        );
        assert!(handle.result().unwrap().is_some());
        let fold = Mailbox::open(&handle).unwrap().read().unwrap();
        assert_eq!(fold.get(&ids[0]).unwrap().state.as_str(), "unknown");
        assert_eq!(fold.get(&ids[1]).unwrap().state.as_str(), "unknown");
        assert_eq!(fold.get(&ids[2]).unwrap().state.as_str(), "failed");
    }
}
