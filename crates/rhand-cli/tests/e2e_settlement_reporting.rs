//! Settlement evidence from a declared Bash harness and real Linux processes.
mod common;

use common::{parse_json, TestEnv};
use serde_json::Value;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

const HARNESS: &str = r#"
set -eu
if [[ ${1:-} == version ]]; then
    printf '%s\n' 'test harness'
    exit
fi
read -r scenario || [[ -n $scenario ]]
case "$scenario" in
  pipe)
    sleep 20 &
    echo "$!" > group.pid
    ;;
  clean)
    setsid bash -c 'echo "$$" > escaped.pid; exec sleep 20' </dev/null >/dev/null 2>&1 &
    while [[ ! -s escaped.pid ]]; do sleep .02; done
    ;;
  cancel)
    trap 'exit 0' TERM
    setsid bash -c 'echo "$$" > escaped.pid; exec sleep 20' </dev/null >/dev/null 2>&1 &
    bash -c 'trap "" TERM; echo "$$" > group.pid; exec sleep 20' &
    wait "$!"
    ;;
  adoption)
    setsid bash -c 'echo "$$" > keeper.pid; sleep 20 & echo "$!" > survivor.pid; wait "$!"' </dev/null >/dev/null 2>&1 &
    bash -c 'echo "$$" > group.pid; exec sleep 20'
    ;;
  nested|nested-mixed)
    if [[ $scenario == nested-mixed ]]; then
      setsid bash -c 'echo "$$" > escaped.pid; exec sleep 20' </dev/null >/dev/null 2>&1 &
      while [[ ! -s escaped.pid ]]; do sleep .02; done
    fi
    echo "$RHAND_RUN_ID" > parent.id
    while [[ ! -e release ]]; do sleep .02; done
    ;;
  adopted-fanout)
    RHAND_INVOKER=human setsid "$1" run -c left -c right --timeout 15 fanout \
      </dev/null >fanout.out 2>fanout.err &
    while [[ $(compgen -G 'leg-*' | wc -l) != 2 ]]; do sleep .02; done
    ;;
  many-adopted)
    for ((worker=0; worker<20; worker++)); do
      "$1" run -H shell --detach --json --timeout 25 fanout >>workers.jsonl 2>>workers.err
    done
    ;;
  worker) exec sleep 20 ;;
  fanout)
    echo "$RHAND_RUN_ID" > "leg-$RHAND_RUN_ID"
    while [[ ! -e release-workers ]]; do sleep .02; done
    ;;
  *) exit 64 ;;
esac
printf '%s\n' '{"type":"done","text":"finished"}'
"#;

fn harness() -> TestEnv {
    let mut env = TestEnv::new();
    let script = env.write("harness.sh", HARNESS);
    let binary = common::rhand_bin();
    env.with_config(&format!(
        "[harnesses.shell]\nbin='/bin/bash'\nargs=[{script:?}, {binary:?}]\nprompt='stdin'\n\
         version_args=[{script:?}, 'version']\n\
         output='jsonl'\ntext_pointer='/text'\nsuccess='json_pointer'\n\
         success_pointer='/type'\nsuccess_equals='done'\n\
         [presets.left]\nharness='shell'\n[presets.right]\nharness='shell'\n"
    ));
    env
}

fn launch(env: &TestEnv, scenario: &str, parent: Option<&str>) -> String {
    let mut cmd = env.rhand_bare();
    if let Some(parent) = parent {
        cmd.env("RHAND_RUN_ID", parent);
    }
    let output = cmd
        .args([
            "run",
            "-H",
            "shell",
            "--detach",
            "--json",
            "--timeout",
            "15",
            scenario,
        ])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    parse_json(&output.stdout)["run_id"]
        .as_str()
        .unwrap()
        .into()
}

fn receipt(path: &Path) -> String {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if let Ok(value) = std::fs::read_to_string(path) {
            if value.ends_with('\n') {
                return value.trim().to_owned();
            }
        }
        assert!(Instant::now() < deadline, "missing receipt at {path:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

struct Process {
    pid: u32,
    start: u64,
    pgid: u32,
    sid: u32,
    cgroup: String,
}

impl Process {
    fn read(env: &TestEnv, file: &str) -> Self {
        let pid = receipt(&env.work.join(file)).parse().unwrap();
        let proc = format!("/proc/{pid}");
        let stat = std::fs::read_to_string(format!("{proc}/stat")).unwrap();
        let fields: Vec<_> = stat
            .rsplit_once(')')
            .unwrap()
            .1
            .split_whitespace()
            .collect();
        Self {
            pid,
            start: fields[19].parse().unwrap(),
            pgid: fields[2].parse().unwrap(),
            sid: fields[3].parse().unwrap(),
            cgroup: std::fs::read_to_string(format!("{proc}/cgroup"))
                .unwrap()
                .lines()
                .find_map(|line| line.strip_prefix("0::"))
                .unwrap_or("unavailable")
                .to_owned(),
        }
    }

    fn alive(&self) -> bool {
        rhand_runtime::store::same_process(self.pid, Some(self.start))
    }

    fn assert_reported(&self, result: &Value, stage: &str) {
        let identity = format!(
            "pid={} start_ticks={} pgid={} sid={} cgroup={:?}",
            self.pid, self.start, self.pgid, self.sid, self.cgroup
        );
        assert!(
            result["warnings"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .any(|warning| {
                    warning.contains(stage)
                        && warning.contains(&identity)
                        && warning.contains("observed_at=")
                }),
            "missing {stage} evidence for {identity}: {result}"
        );
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if self.alive() {
            unsafe { libc::kill(self.pid as i32, libc::SIGKILL) };
        }
    }
}

fn cancel(env: &TestEnv, id: &str) {
    let output = env.rhand_bare().args(["cancel", id]).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(parse_json(&output.stdout)["outcome"], "cancel_requested");
}

fn wait(env: &TestEnv, id: &str, code: i32, status: &str) -> Value {
    let output = env
        .rhand_bare()
        .args(["wait", id, "--timeout", "12"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(code), "{output:?}");
    let result = parse_json(&output.stdout);
    assert_eq!(result["status"], status, "{result}");
    result
}

fn settle_with_census_candidates(unsettled: usize) -> Vec<String> {
    let mut env = TestEnv::new();
    env.with_config("[harnesses.shell]\nbin='/bin/echo'\nargs=['done']\nsuccess='exit_code'\n");
    // Keep thousands of fixture directories out of the hosted gate's small Home allowance.
    let store = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    std::fs::set_permissions(store.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    for index in 0..4097 {
        let id = format!("{index:026}");
        let dir = store.path().join(&id);
        std::fs::create_dir(&dir).unwrap();
        if index < unsettled {
            std::fs::write(
                dir.join("state.json"),
                serde_json::json!({
                    "run_id": id, "state": "running", "harness": "shell",
                    "started_at": "2026-12-11T00:00:00Z",
                })
                .to_string(),
            )
            .unwrap();
        } else {
            std::fs::write(dir.join("result.json"), "{}").unwrap();
        }
    }
    let output = env
        .rhand_bare()
        .env("RHAND_RUNS_DIR", store.path())
        .args(["run", "-H", "shell", "--json", "settle"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    common::parse_result(&output.stdout).warnings
}

#[test]
fn r53_settled_runs_do_not_spend_the_reporting_census_budget() {
    for unsettled in [0, 4096] {
        let warnings = settle_with_census_candidates(unsettled);
        assert!(
            warnings.iter().all(|w| !w.contains("run census reached")),
            "{warnings:?}"
        );
    }
}

#[test]
fn r53_reporting_census_warns_when_the_candidate_budget_truncates() {
    let warnings = settle_with_census_candidates(4097);
    assert!(
        warnings.iter().any(|w| w.contains("run census reached")),
        "{warnings:?}"
    );
}

#[test]
fn pipe_drain_reports_signal_without_a_census() {
    let env = harness();
    let id = launch(&env, "pipe", None);
    let group = Process::read(&env, "group.pid");
    let result = wait(&env, &id, 0, "succeeded");
    let warnings = result["warnings"].to_string();
    assert!(
        result["warnings"]
            .as_array()
            .unwrap()
            .contains(&Value::from(format!(
                "pipe drain: sent SIGKILL to harness process group {}",
                group.pgid
            ))),
        "{result}"
    );
    assert!(!warnings.contains("leftover processes"), "{result}");
    assert!(!group.alive());
}

#[test]
fn clean_settlement_reports_live_adoptee() {
    let env = harness();
    let id = launch(&env, "clean", None);
    let survivor = Process::read(&env, "escaped.pid");
    let result = wait(&env, &id, 0, "succeeded");
    assert!(survivor.alive());
    survivor.assert_reported(&result, "adopted survivor at settlement");
}

#[test]
fn cancel_separates_census_observations_from_signal_success() {
    let env = harness();
    let id = launch(&env, "cancel", None);
    let group = Process::read(&env, "group.pid");
    let escaped = Process::read(&env, "escaped.pid");
    assert_ne!(group.pgid, escaped.pgid);
    cancel(&env, &id);
    let result = wait(&env, &id, 130, "cancelled");
    let warnings = result["warnings"].to_string();
    assert!(
        warnings.contains("observed 1 live outside the harness group"),
        "{result}"
    );
    // The subgroup zombie can already have been reaped. Exact exited accounting
    // is checked with a controlled census in the supervisor unit test.
    assert!(
        (1..=2).any(|count| warnings.contains(&format!("SIGKILL succeeded for {count} target(s)"))),
        "{result}"
    );
    assert!(!group.alive() && !escaped.alive());
}

#[test]
fn linked_foreground_fanout_has_no_run_specific_stop_hint() {
    use std::process::{Command, Stdio};

    let env = harness();
    let id = launch(&env, "nested", None);
    let parent = receipt(&env.work.join("parent.id"));
    let mut workers = Command::new(common::rhand_bin());
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("RHAND_") {
            workers.env_remove(name);
        }
    }
    let mut workers = workers
        .current_dir(&env.work)
        .env("RHAND_HOME", &env.home)
        .env("RHAND_CONFIG", env.config.as_ref().unwrap())
        .env("RHAND_RUN_ID", &parent)
        .args([
            "run",
            "-c",
            "left",
            "-c",
            "right",
            "--timeout",
            "15",
            "fanout",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let leg_ids = loop {
        let legs: Vec<_> = std::fs::read_dir(&env.work)
            .unwrap()
            .filter_map(|entry| {
                let name = entry.unwrap().file_name();
                Some(name.to_str()?.strip_prefix("leg-")?.to_owned())
            })
            .collect();
        if legs.len() == 2 {
            break legs;
        }
        assert!(
            workers.try_wait().unwrap().is_none(),
            "fan-out exited before both legs started"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    let states: Vec<Value> = leg_ids
        .iter()
        .map(|leg| {
            parse_json(&std::fs::read(env.home.join("runs").join(leg).join("state.json")).unwrap())
        })
        .collect();
    std::fs::write(env.work.join("release"), "go").unwrap();
    let result = wait(&env, &id, 0, "succeeded");
    std::fs::write(env.work.join("release-workers"), "go").unwrap();
    assert!(workers.wait().unwrap().success());
    assert!(states
        .iter()
        .all(|state| state["pid"] == workers.id() && state["custody"].is_null()));
    let warnings = result["warnings"].to_string();
    for leg in leg_ids {
        assert!(
            warnings.contains(&leg) && !warnings.contains(&format!("rhand cancel {leg}")),
            "{result}"
        );
    }
}

#[test]
fn adopted_foreground_fanout_invoker_override_has_no_stop_hint() {
    let env = harness();
    let id = launch(&env, "adopted-fanout", None);
    let result = wait(&env, &id, 0, "succeeded");
    let legs: Vec<_> = std::fs::read_dir(&env.work)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .filter_map(|name| name.to_str()?.strip_prefix("leg-").map(str::to_owned))
        .collect();
    assert_eq!(legs.len(), 2);
    let states: Vec<_> = legs
        .iter()
        .map(|leg| {
            parse_json(&std::fs::read(env.home.join("runs").join(leg).join("state.json")).unwrap())
        })
        .collect();
    std::fs::write(env.work.join("release-workers"), "go").unwrap();
    for leg in &legs {
        wait(&env, leg, 0, "succeeded");
    }
    assert_eq!(states[0]["pid"], states[1]["pid"]);
    assert!(states.iter().all(|state| state["custody"].is_null()
        && state["invoker"]["evidence"] == serde_json::json!(["RHAND_INVOKER=human"])));
    let warnings = result["warnings"].to_string();
    assert!(
        warnings.contains("spared live rhand supervisor(s)"),
        "{result}"
    );
    assert!(legs.iter().any(|leg| warnings.contains(leg)), "{result}");
    assert!(!warnings.contains("rhand cancel"), "{result}");
}

#[test]
fn adopted_supervisor_ids_share_survivor_detail_budget() {
    let env = harness();
    let id = launch(&env, "many-adopted", None);
    let result = wait(&env, &id, 0, "succeeded");
    let workers = std::fs::read_to_string(env.work.join("workers.jsonl")).unwrap();
    let legs: Vec<_> = workers
        .lines()
        .map(|line| {
            parse_json(line.as_bytes())["run_id"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    std::fs::write(env.work.join("release-workers"), "go").unwrap();
    for leg in &legs {
        wait(&env, leg, 0, "succeeded");
    }
    assert_eq!(legs.len(), 20);
    let warnings = result["warnings"].as_array().unwrap();
    assert_eq!(
        warnings
            .iter()
            .filter(|warning| warning
                .as_str()
                .unwrap()
                .starts_with("adopted survivor at settlement: pid="))
            .count(),
        16,
        "{result}"
    );
    let warnings = result["warnings"].to_string();
    assert!(warnings.contains("20 linked run ID(s)"), "{result}");
    assert!(legs.iter().all(|leg| !warnings.contains(leg)), "{result}");
}

#[test]
fn reporting_budget_is_shared_by_survivors_linked_ids_and_store_errors() {
    let env = harness();
    let id = launch(&env, "nested-mixed", None);
    let survivor = Process::read(&env, "escaped.pid");
    let child = launch(&env, "worker", Some(&id));
    for i in 0..24 {
        let dir = env.home.join("runs").join(format!("bad-{i}"));
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("state.json"), "invalid JSON").unwrap();
    }
    std::fs::write(env.work.join("release"), "go").unwrap();
    let result = wait(&env, &id, 0, "succeeded");
    // Clear the damaged neighbors before cancelling the real child.
    for i in 0..24 {
        std::fs::remove_file(env.home.join("runs").join(format!("bad-{i}/state.json"))).unwrap();
    }
    cancel(&env, &child);
    wait(&env, &child, 130, "cancelled");
    let warnings = result["warnings"].as_array().unwrap();
    let budgeted = warnings.iter().filter_map(Value::as_str).filter(|warning| {
        warning.starts_with("adopted survivor at settlement: pid=")
            || warning.starts_with("live rhand child at settlement")
            || warning.starts_with("settlement store inspection incomplete")
    });
    assert_eq!(budgeted.count(), 16, "{result}");
    assert!(
        warnings.iter().any(|warning| warning
            .as_str()
            .unwrap()
            .contains("omitted 10 inspection error(s)")),
        "{result}"
    );
    assert!(result["warnings"].to_string().contains(&child), "{result}");
    survivor.assert_reported(&result, "adopted survivor at settlement");
}

#[test]
fn reporting_store_scan_rejects_fifo_without_blocking_settlement() {
    use std::io::Write;
    use std::os::unix::{ffi::OsStrExt, fs::OpenOptionsExt};

    let env = harness();
    let id = launch(&env, "nested", None);
    let dir = env.home.join("runs").join("damaged-neighbor");
    std::fs::create_dir(&dir).unwrap();
    let fifo = dir.join("state.json");
    let path = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    let large = env.home.join("runs").join("oversize-neighbor");
    std::fs::create_dir(&large).unwrap();
    std::fs::File::create(large.join("state.json"))
        .unwrap()
        .set_len(2 * 1024 * 1024)
        .unwrap();
    std::fs::write(env.work.join("release"), "go").unwrap();
    let output = env
        .rhand_bare()
        .args(["wait", &id, "--timeout", "5"])
        .output()
        .unwrap();
    if output.status.code() == Some(75) {
        // Release this test's legacy reader so the RED run leaves no blocked supervisor.
        if let Ok(mut writer) = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&fifo)
        {
            writer.write_all(b"{}\n").unwrap();
            drop(writer);
            wait(&env, &id, 0, "succeeded");
        }
    }
    assert!(output.status.success(), "{output:?}");
    let result = parse_json(&output.stdout);
    let warnings = result["warnings"].to_string();
    assert!(
        warnings.contains("inspection incomplete")
            && warnings.contains("regular file")
            && warnings.contains("size limit"),
        "{result}"
    );
}

#[test]
fn escaped_sweep_reports_new_adoptee_and_leaves_it_live() {
    let env = harness();
    let id = launch(&env, "adoption", None);
    let group = Process::read(&env, "group.pid");
    let keeper = Process::read(&env, "keeper.pid");
    let survivor = Process::read(&env, "survivor.pid");
    assert_eq!(keeper.pgid, survivor.pgid);
    assert_ne!(group.pgid, survivor.pgid);
    cancel(&env, &id);
    let result = wait(&env, &id, 130, "cancelled");
    assert!(!group.alive() && !keeper.alive() && survivor.alive());
    let warnings = result["warnings"].to_string();
    let stage = if warnings.contains("adoptee census before sweep: inspection incomplete") {
        "survivor observed after sweep"
    } else {
        "newly adopted survivor after escaped sweep"
    };
    survivor.assert_reported(&result, stage);
}

#[test]
fn clean_settlement_names_linked_live_run_without_adoption() {
    let env = harness();
    let id = launch(&env, "nested", None);
    let parent = receipt(&env.work.join("parent.id"));
    assert_eq!(parent, id);
    // Launch on behalf of the parent from outside its process tree, with the
    // same invocation attribution passed to a nested CLI by its harness.
    let child = launch(&env, "worker", Some(&parent));
    std::fs::write(env.work.join("release"), "go").unwrap();
    let result = wait(&env, &id, 0, "succeeded");
    cancel(&env, &child);
    wait(&env, &child, 130, "cancelled");
    let warnings = result["warnings"].to_string();
    assert!(
        warnings.contains("same-store parent linkage")
            && warnings.contains(&format!("rhand cancel {child}")),
        "{result}"
    );
}
