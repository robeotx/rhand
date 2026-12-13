//! Real process/descriptor regressions. A controlled native script is needed to preserve
//! inherited descriptors and launch escaped children deterministically; no provider is called.
mod common;

use common::{parse_json, TestEnv};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

fn native(env: &TestEnv) -> std::path::PathBuf {
    let script = env.write("native.py", r#"#!/usr/bin/python3
import json, os, subprocess, sys, time
if '--version' in sys.argv:
    print('descriptor-regression native')
    sys.exit(0)
prompt = sys.stdin.read().strip()
root = os.environ['LOCK_DESCENDANT_ROOT']
release = os.path.join(root, 'release')
if prompt == 'setsid-parent':
    pid = os.fork()
    if pid == 0:
        os.setsid()
        null = os.open('/dev/null', os.O_RDWR)
        for fd in range(3): os.dup2(null, fd)
        os.close(null)
        until = time.monotonic() + 30
        while not os.path.exists(release) and time.monotonic() < until: time.sleep(.02)
        os._exit(0)
    open(os.path.join(root, 'background.pid'), 'w').write(str(pid))
elif prompt == 'nested-parent':
    launched = subprocess.run([os.environ['LOCK_DESCENDANT_RHAND'], 'run', '-H', 'claude', '--detach', 'nested-worker'], capture_output=True, text=True, close_fds=False)
    if launched.returncode != 0: raise RuntimeError(launched.stderr)
    open(os.path.join(root, 'worker.run'), 'w').write(launched.stdout.strip())
    until = time.monotonic() + 10
    while not os.path.exists(os.path.join(root, 'background.pid')):
        if time.monotonic() > until: raise RuntimeError('nested native did not start')
        time.sleep(.02)
elif prompt == 'nested-worker':
    open(os.path.join(root, 'background.pid'), 'w').write(str(os.getpid()))
    until = time.monotonic() + 30
    while not os.path.exists(release) and time.monotonic() < until: time.sleep(.02)
sid = next(arg.split('=', 1)[1] for arg in sys.argv if arg.startswith(('--session-id=', '--resume=')))
print(json.dumps({'type':'system','subtype':'init','session_id':sid,'apiKeySource':'none'}))
print(json.dumps({'type':'result','subtype':'success','is_error':False,'result':'done','session_id':sid,'num_turns':1}))
"#);
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    script
}

fn wait_dead(pid: u32) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while rhand_runtime::store::pid_alive(pid) {
        assert!(
            Instant::now() < deadline,
            "background process {pid} did not exit"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn command(env: &TestEnv, script: &Path) -> assert_cmd::Command {
    let mut command = env.rhand_bare();
    command
        .env("RHAND_CLAUDE_BIN", script)
        .env("LOCK_DESCENDANT_ROOT", env.dir.path())
        .env("LOCK_DESCENDANT_RHAND", common::rhand_bin());
    command
}

fn resumes_after_settlement(kind: &str) {
    let env = TestEnv::new();
    let script = native(&env);
    let first = command(&env, &script)
        .args(["run", "-H", "claude", "--json", kind])
        .output()
        .unwrap();
    assert!(first.status.success(), "{first:?}");
    let first = parse_json(&first.stdout);
    let pid: u32 = std::fs::read_to_string(env.path("background.pid"))
        .unwrap()
        .parse()
        .unwrap();
    assert!(
        rhand_runtime::store::pid_alive(pid),
        "background exited before resume probe"
    );
    let resumed = command(&env, &script)
        .args([
            "run",
            "--resume-run",
            first["run_id"].as_str().unwrap(),
            "--json",
            "resume",
        ])
        .output()
        .unwrap();
    let still_live = rhand_runtime::store::pid_alive(pid);
    // Always release the intentionally escaped worker before asserting the regression result.
    std::fs::write(env.path("release"), "done").unwrap();
    wait_dead(pid);
    if kind == "nested-parent" {
        let worker = std::fs::read_to_string(env.path("worker.run")).unwrap();
        let settled = command(&env, &script)
            .args(["wait", worker.trim(), "--timeout", "10"])
            .output()
            .unwrap();
        assert!(settled.status.success(), "{settled:?}");
    }
    assert!(
        still_live,
        "resume waited for an unrelated background worker"
    );
    assert!(
        resumed.status.success(),
        "parent resume must be admitted after settlement: {resumed:?}"
    );
    assert_eq!(parse_json(&resumed.stdout)["status"], "succeeded");
}

#[test]
fn setsid_background_process_does_not_keep_settled_parent_session_locked() {
    resumes_after_settlement("setsid-parent");
}

#[test]
fn nested_detached_rhand_worker_does_not_keep_settled_parent_session_locked() {
    resumes_after_settlement("nested-parent");
}
