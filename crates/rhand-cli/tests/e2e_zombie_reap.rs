//! Real shell descendants and /proc, without mock harnesses or provider calls.
#![cfg(target_os = "linux")]

mod common;

use common::TestEnv;
use serde_json::Value;
use std::path::Path;
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

fn eventually(what: &str, mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while !check() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn proc_state(pid: u32) -> Option<(String, u32)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace();
    Some((fields.next()?.into(), fields.next()?.parse().ok()?))
}

struct Run {
    supervisor: u32,
    launcher: Option<Child>,
}

impl Drop for Run {
    fn drop(&mut self) {
        // Also clean up on an assertion failure, while the shell is holding a batch open.
        if self.supervisor != 0 {
            unsafe { libc::kill(self.supervisor as i32, libc::SIGTERM) };
        }
        if let Some(child) = &mut self.launcher {
            let _ = child.wait();
        }
    }
}

fn exercise(detached: bool, exit_code: i32) {
    let mut env = TestEnv::new();
    let script = env.write(
        "orphans.sh",
        r#"if [ "$1" = version ]; then
    sleep 0.5
    echo shell-version
    exit
fi
for batch in 1 2 3; do
    i=0
    while [ "$i" -lt 8 ]; do
        (sh -c 'while [ ! -f "release-'"$batch"'" ]; do sleep 0.02; done' & echo $! >> "pids-$batch")
        i=$((i + 1))
    done
    while [ ! -f "next-$batch" ]; do sleep 0.02; done
done
echo finished
exit "$1"
"#,
    );
    env.with_config(&format!(
        "[harnesses.orphans]\nbin='/bin/sh'\nargs=[{:?}, '{}']\nversion_args=[{:?}, 'version']\nprompt='stdin'\noutput='text'\nsuccess='exit_code'\n",
        script.display().to_string(), exit_code, script.display().to_string(),
    ));
    let mut command = env.rhand_bare();
    command.args(["run", "-H", "orphans", "--json", "--timeout", "30", "hold"]);
    let mut process = std::process::Command::new(command.get_program());
    process
        .args(command.get_args())
        .current_dir(command.get_current_dir().unwrap());
    for (key, value) in command.get_envs() {
        match value {
            Some(value) => {
                process.env(key, value);
            }
            None => {
                process.env_remove(key);
            }
        }
    }
    let mut run = if detached {
        process.arg("--detach");
        let out = process.output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let value: Value = serde_json::from_slice(&out.stdout).unwrap();
        let state_path = Path::new(value["run_dir"].as_str().unwrap()).join("state.json");
        let state: Value = serde_json::from_slice(&std::fs::read(state_path).unwrap()).unwrap();
        Run {
            supervisor: state["pid"].as_u64().unwrap() as u32,
            launcher: None,
        }
    } else {
        let child = process
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        Run {
            supervisor: child.id(),
            launcher: Some(child),
        }
    };

    for batch in 1..=3 {
        let pids_path = env.work.join(format!("pids-{batch}"));
        let mut pids = Vec::new();
        eventually("eight live adopted grandchildren", || {
            pids = std::fs::read_to_string(&pids_path)
                .unwrap_or_default()
                .lines()
                .map(|line| line.parse::<u32>().unwrap())
                .collect();
            pids.len() == 8
                && pids.iter().all(|pid| {
                    proc_state(*pid)
                        .is_some_and(|(state, parent)| parent == run.supervisor && state != "Z")
                })
        });
        std::fs::write(env.work.join(format!("release-{batch}")), "").unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while pids.iter().any(|pid| proc_state(*pid).is_some()) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let zombies: Vec<_> = std::fs::read_dir("/proc")
            .unwrap()
            .flatten()
            .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok())
            .filter(|pid| {
                proc_state(*pid)
                    .is_some_and(|(state, parent)| state == "Z" && parent == run.supervisor)
            })
            .collect();
        assert!(
            proc_state(run.supervisor).is_some_and(|(state, _)| state != "Z"),
            "supervisor exited before mid-run check"
        );
        assert!(
            zombies.is_empty(),
            "live supervisor {} has zombie children: {zombies:?}",
            run.supervisor
        );
        assert!(
            pids.iter().all(|pid| proc_state(*pid).is_none()),
            "adopted children were not reaped"
        );
        std::fs::write(env.work.join(format!("next-{batch}")), "").unwrap();
    }

    let mut result = Value::Null;
    eventually("settled result", || {
        result = std::fs::read_dir(env.home.join("runs"))
            .unwrap()
            .flatten()
            .find_map(|entry| {
                serde_json::from_slice::<Value>(
                    &std::fs::read(entry.path().join("result.json")).ok()?,
                )
                .ok()
            })
            .unwrap_or(Value::Null);
        !result.is_null()
    });
    assert_eq!(result["exit"]["code"], exit_code, "{result}");
    assert_eq!(
        result["status"],
        if exit_code == 0 {
            "succeeded"
        } else {
            "failed"
        },
        "{result}"
    );
    assert_eq!(result["harness"]["version"], "shell-version", "{result}");
    if let Some(child) = &mut run.launcher {
        assert_eq!(child.wait().unwrap().success(), exit_code == 0);
    }
    // The run is settled; avoid signalling a PID after the supervisor exits.
    run.supervisor = 0;
}

#[test]
fn foreground_reaps_adopted_zombies_while_running() {
    exercise(false, 0);
}

#[test]
fn detached_reaps_adopted_zombies_while_running() {
    exercise(true, 0);
}

#[test]
fn foreground_preserves_direct_child_failure() {
    exercise(false, 7);
}

#[test]
fn detached_preserves_direct_child_failure() {
    exercise(true, 7);
}

// A separate tracer can hold a SIGKILLed probe at PTRACE_EVENT_EXIT before its
// actual parent (Tokio) can reap it, making the ownership boundary deterministic.
struct ExitStop(i32);

impl Drop for ExitStop {
    fn drop(&mut self) {
        unsafe {
            libc::kill(self.0, libc::SIGKILL);
            libc::ptrace(libc::PTRACE_CONT, self.0, 0, 0);
            let mut status = 0;
            loop {
                let waited = libc::waitpid(self.0, &mut status, 0);
                if waited == -1
                    && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR)
                {
                    continue;
                }
                if waited != self.0 || !libc::WIFSTOPPED(status) {
                    break;
                }
                libc::ptrace(libc::PTRACE_CONT, self.0, 0, 0);
            }
        }
    }
}

#[test]
fn timed_out_probe_is_reaped_before_adopted_child_scanning_starts() {
    let mut env = TestEnv::new();
    let script = env.write(
        "probe-timeout.sh",
        r#"if [ "$1" = version ]; then
    echo $$ > probe.pid
    exec sleep 60
fi
(sh -c 'while [ ! -f release ]; do sleep 0.05; done' & echo $! > adopted.pid)
while [ ! -f finish ]; do sleep 0.05; done
exit 7
"#,
    );
    env.with_config(&format!(
        "[harnesses.orphans]\nbin='/bin/sh'\nargs=[{0:?}]\nversion_args=[{0:?}, 'version']\nprompt='stdin'\noutput='text'\nsuccess='exit_code'\n",
        script.display().to_string(),
    ));
    let command = env.rhand_bare();
    let mut process = std::process::Command::new(command.get_program());
    process.current_dir(command.get_current_dir().unwrap());
    for (key, value) in command.get_envs() {
        match value {
            Some(value) => {
                process.env(key, value);
            }
            None => {
                process.env_remove(key);
            }
        }
    }
    let child = process
        .args(["run", "-H", "orphans", "--json", "--timeout", "30", "hold"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut run = Run {
        supervisor: child.id(),
        launcher: Some(child),
    };
    let mut probe = 0;
    let mut adopted = 0;
    eventually("probe and adopted PIDs", || {
        probe = std::fs::read_to_string(env.work.join("probe.pid"))
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0);
        adopted = std::fs::read_to_string(env.work.join("adopted.pid"))
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0);
        probe != 0
            && adopted != 0
            && proc_state(adopted).is_some_and(|(_, ppid)| ppid == run.supervisor)
    });
    assert_eq!(
        unsafe {
            libc::ptrace(
                libc::PTRACE_SEIZE,
                probe as i32,
                0,
                libc::PTRACE_O_TRACEEXIT,
            )
        },
        0,
        "this real ownership regression requires ptrace permission: {}",
        std::io::Error::last_os_error()
    );
    let exit_stop = ExitStop(probe as i32);
    std::fs::write(env.work.join("release"), "").unwrap();
    eventually("adopted zombie before probe timeout", || {
        proc_state(adopted).is_some_and(|(state, _)| state == "Z")
    });

    let mut status = 0;
    eventually("probe timeout exit-stop", || {
        let waited = unsafe { libc::waitpid(probe as i32, &mut status, libc::WNOHANG) };
        assert!(waited >= 0, "{}", std::io::Error::last_os_error());
        waited == probe as i32
    });
    assert!(libc::WIFSTOPPED(status));
    assert_eq!(status >> 16, libc::PTRACE_EVENT_EXIT);
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        proc_state(adopted).is_some_and(|(state, parent)| state == "Z" && parent == run.supervisor),
        "scanner started while the timed-out probe was still unreapable and owned by Tokio"
    );

    drop(exit_stop);
    eventually("probe settled and adopted zombie reaped", || {
        proc_state(probe).is_none() && proc_state(adopted).is_none()
    });
    std::fs::write(env.work.join("finish"), "").unwrap();
    assert!(!run.launcher.as_mut().unwrap().wait().unwrap().success());
    run.supervisor = 0;
    let result: Value = std::fs::read_dir(env.home.join("runs"))
        .unwrap()
        .flatten()
        .find_map(|entry| {
            serde_json::from_slice(&std::fs::read(entry.path().join("result.json")).ok()?).ok()
        })
        .unwrap();
    assert_eq!(result["exit"]["code"], 7, "{result}");
    assert_eq!(result["status"], "failed", "{result}");
    assert!(result["harness"]["version"].is_null(), "{result}");
}
