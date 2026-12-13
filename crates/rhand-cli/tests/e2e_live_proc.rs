//! Live process/session contracts. Real harnesses only; every row spends model calls.
//! RHAND_LIVE=1 cargo test -p rhand-cli --test e2e_live_proc -- --ignored --test-threads=2
mod common;

use common::{Marker, Reaper, TestEnv};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const CAPTURE_ROOT: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../.tmp/live-captures/processes"
);

struct Row {
    name: &'static str,
    env: TestEnv,
    root: PathBuf,
    started: Instant,
    ids: Vec<String>,
    reapers: Vec<Reaper>,
    controls: Vec<Value>,
    result: Value,
    exercised: bool,
}

impl Row {
    fn new(name: &'static str) -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = Path::new(CAPTURE_ROOT).join(format!("{name}-{nonce}"));
        let mut env = TestEnv::new();
        // Keep failed-run evidence after TempDir drops; no user run store is touched.
        env.home = root.join("home");
        std::fs::create_dir_all(&env.home).unwrap();
        std::fs::create_dir_all(&env.work).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        env.use_codex_live_cwd();
        Self {
            name,
            env,
            root,
            started: Instant::now(),
            ids: vec![],
            reapers: vec![],
            controls: vec![],
            result: Value::Null,
            exercised: false,
        }
    }

    fn cmd(&self, args: &[&str], secs: u64) -> Output {
        self.env
            .rhand_live()
            .args(args)
            .timeout(Duration::from_secs(secs))
            .output()
            .expect("spawn rhand")
    }

    fn start(
        &mut self,
        harness: &str,
        perms: &str,
        timeout: &str,
        prompt: &str,
        extra: &[&str],
        env: &[(&str, &Path)],
    ) -> String {
        let mut cmd = self.env.rhand_live();
        cmd.args([
            "run",
            "--detach",
            "--json",
            "--timeout",
            timeout,
            "--perms",
            perms,
        ]);
        match harness {
            "claude" => {
                cmd.args(["-H", "claude", "-m", "haiku"]);
            }
            "codex" => {
                cmd.args(["-c", "codex-mini"]);
            }
            _ => unreachable!(),
        }
        cmd.args(extra)
            .arg(prompt)
            .env("RHAND_STALL_NOTICE_SECS", "4");
        for (key, value) in env {
            cmd.env(key, value);
        }
        let output = cmd.output().expect("detach");
        let detached = common::parse_json(&output.stdout);
        let id = detached["run_id"]
            .as_str()
            .expect("detach run_id")
            .to_owned();
        self.reapers.push(Reaper::new(&id));
        self.ids.push(id.clone());
        assert!(output.status.success(), "detach failed: {output:?}");
        id
    }

    fn dir(&self, id: &str) -> PathBuf {
        self.env.home.join("runs").join(id)
    }

    fn state(&self, id: &str) -> Value {
        read_json(&self.dir(id).join("state.json"))
    }

    fn marker(&mut self, id: &str, file: &str, tag: &str) -> Marker {
        let deadline = Instant::now() + Duration::from_secs(70);
        while !self.env.work.join(file).exists() {
            let result_path = self.dir(id).join("result.json");
            if result_path.exists() {
                self.result = read_json(&result_path);
                panic!(
                    "{tag}: settled before marker in {}: {}",
                    self.dir(id).display(),
                    self.result
                );
            }
            assert!(
                Instant::now() < deadline,
                "{tag}: marker never appeared: {}",
                self.dir(id).display()
            );
            std::thread::sleep(Duration::from_millis(25));
        }
        let marker = Marker::wait(&self.env.work, file, Duration::from_secs(2));
        self.reapers.last_mut().unwrap().register(marker.process);
        marker
    }

    fn positive(&mut self, id: &str, marker: &Marker) -> Value {
        let state = self.state(id);
        assert_eq!(
            state["state"], "running",
            "CANCEL-PATH-NOT-EXERCISED: {state}"
        );
        assert!(state["finished_at"].is_null(), "already finished: {state}");
        let events = common::read_events(&self.dir(id));
        assert!(
            !events.iter().any(|e| e["type"] == "turn_completed"),
            "CANCEL-PATH-NOT-EXERCISED: turn completed"
        );
        let child = state["child_pid"].as_u64().expect("harness child pid") as u32;
        common::assert_tree_visible(id, marker, child);
        let procs = common::procs_with_run_id(id);
        self.controls.push(json!({"run_id":id,"set_size":procs.len(),"pids":procs.iter().map(|p|p.pid).collect::<Vec<_>>(),"marker_pid":marker.process.pid,"at":rhand_core::now_rfc3339()}));
        state
    }

    fn wait(&mut self, id: &str, seconds: &str) -> (Output, Value) {
        let output = self.cmd(
            &["wait", id, "--timeout", seconds],
            seconds.parse::<u64>().unwrap() + 10,
        );
        let result = common::parse_json(&output.stdout);
        self.result = result.clone();
        (output, result)
    }

    fn cancel(&mut self, id: &str, marker: &Marker) -> Value {
        self.positive(id, marker);
        let output = self.cmd(&["cancel", id, "--wait", "30"], 40);
        let result = common::parse_json(&output.stdout);
        self.result = result.clone();
        self.exercised = result["status"] == "cancelled";
        assert_eq!(
            output.status.code(),
            Some(130),
            "CANCEL-PATH-NOT-EXERCISED: {result}"
        );
        assert_eq!(
            result["status"], "cancelled",
            "CANCEL-PATH-NOT-EXERCISED: {result}"
        );
        common::assert_no_survivors(id, marker, Duration::from_secs(10));
        result
    }
}

impl Drop for Row {
    fn drop(&mut self) {
        common::live_report(
            self.name,
            json!({"test":self.name,"secs":self.started.elapsed().as_secs_f64(),"status":if std::thread::panicking(){"failed"}else{"passed"},"failure_class":self.result["failure"]["class"],"served":self.result["model"]["served"],"calls":self.ids.len(),"exercised":self.exercised,"notes":{"root":self.root,"run_ids":self.ids,"positive_controls":self.controls,"result_status":self.result["status"]}}),
        );
    }
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(
        &std::fs::read(path).unwrap_or_else(|e| panic!("{}: {e}", path.display())),
    )
    .unwrap()
}

fn blocking_prompt(command: &str) -> String {
    format!("Run exactly this shell command in the foreground and wait for it to finish: `{command}`. Do not background it, do not set a tool timeout, do not use yield or stop it. Do not do any other work. After it finishes reply DONE.")
}

const CODEX_MARKER_CMD: &str = "sh -c 'echo $$ > rhand-marker.pid; exec sleep 120'";

fn codex_blocking_prompt(command: &str) -> String {
    format!("Run exactly this shell command in the foreground and wait for it to finish: `{command}`. Do not background it. After it finishes reply DONE.")
}

fn session_before_cancel(dir: &Path) -> String {
    let event = common::read_events(dir)
        .into_iter()
        .find(|e| e["type"] == "session_started")
        .expect("native session_started before cancel");
    let sid = event["native_session_id"]
        .as_str()
        .expect("session id before cancel")
        .to_owned();
    let src = event["src"].as_u64().expect("session source line") as usize;
    assert!(
        common::native_line(dir, src).contains(&sid),
        "session id absent at native source"
    );
    sid
}

fn assert_session_retained(result: &Value, sid: &str) {
    assert_eq!(
        result["native_session_id"], sid,
        "cancel lost native session id: {result}"
    );
    let path = result["native_session_path"]
        .as_str()
        .expect("cancel must keep native_session_path");
    assert!(
        Path::new(path).is_file(),
        "cancel session path missing: {path}"
    );
}

#[test]
#[ignore = "live: RHAND_LIVE=1 + real claude/codex CLIs"]
fn paid_claude_detach_lifecycle() {
    common::require_live("paid_claude_detach_lifecycle");
    let mut row = Row::new("paid_claude_detach_lifecycle");
    let t0 = Instant::now();
    let id = row.start("claude", "yolo", "120", "Reply exactly RHAND_OK.", &[], &[]);
    assert!(
        t0.elapsed() < Duration::from_secs(5),
        "detach was not immediate"
    );
    // Start the real follower immediately, before issuing any status/wait command.
    let mut cmd = Command::new(common::rhand_bin());
    for (key, _) in std::env::vars_os() {
        if key.to_str().is_some_and(|k| k.starts_with("RHAND_")) {
            cmd.env_remove(key);
        }
    }
    let mut follower = cmd
        .args(["logs", &id, "--follow"])
        .env("RHAND_HOME", &row.env.home)
        .env("RHAND_NO_USER_CONFIG", "1")
        .current_dir(&row.env.work)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    row.reapers.last_mut().unwrap().register_pid(follower.id());
    let stdout = follower.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let line = line.expect("follower line");
            tx.send((rhand_core::now_rfc3339(), line))
                .expect("follower receiver");
        }
    });
    let (first_at, first) = rx
        .recv_timeout(Duration::from_secs(90))
        .expect("follower must stream while run is active");
    let state = row.state(&id);
    assert!(
        matches!(state["state"].as_str(), Some("accepted" | "running")),
        "follower only streamed after settle: {state}"
    );
    assert!(
        state["finished_at"].is_null(),
        "first follower line arrived after finish"
    );
    row.exercised = true;
    let (out, result) = row.wait(&id, "120");
    assert_eq!(out.status.code(), Some(0), "{result}");
    assert_eq!(result["status"], "succeeded");
    assert!(
        first_at.as_str() < result["finished_at"].as_str().unwrap(),
        "first line timestamp must precede finish"
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = follower.try_wait().unwrap() {
            assert!(status.success());
            break;
        }
        assert!(
            Instant::now() < deadline,
            "logs --follow did not exit by itself"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    reader.join().unwrap();
    let mut events = vec![serde_json::from_str::<Value>(&first).unwrap()];
    events.extend(
        rx.try_iter()
            .map(|(_, line)| serde_json::from_str::<Value>(&line).unwrap()),
    );
    std::fs::write(
        row.root.join("follow.ndjson"),
        events.iter().map(|e| format!("{e}\n")).collect::<String>(),
    )
    .unwrap();
    assert_eq!(events.last().unwrap()["type"], "run_finished");
    assert_eq!(events.last().unwrap()["status"], "succeeded");
    assert!(events.iter().any(|e| e["type"] == "assistant_text"
        && e["text"].as_str().is_some_and(|s| s.contains("RHAND_OK"))));
    let result_out = row.cmd(&["result", &id], 10);
    assert_eq!(common::parse_json(&result_out.stdout), result);
    let prefix = &id[..id.len() - 4];
    let prefix_out = row.cmd(&["status", prefix], 10);
    assert_eq!(common::parse_json(&prefix_out.stdout)["state"], "settled");
    let runs = row.cmd(&["runs"], 10);
    let first_run: Value = serde_json::from_str(
        String::from_utf8_lossy(&runs.stdout)
            .lines()
            .next()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(first_run["run_id"], id);
}

#[test]
#[ignore = "live: RHAND_LIVE=1 + real codex CLI"]
fn paid_codex_cancel_no_survivors() {
    common::require_live("paid_codex_cancel_no_survivors");
    let mut row = Row::new("paid_codex_cancel_no_survivors");
    let marker_started = Instant::now();
    let id = row.start(
        "codex",
        "yolo",
        "180",
        &codex_blocking_prompt(CODEX_MARKER_CMD),
        &[],
        &[],
    );
    let marker = row.marker(&id, "rhand-marker.pid", "CANCEL-PATH-NOT-EXERCISED");
    let marker_at = Instant::now();
    row.positive(&id, &marker);
    let sid = session_before_cancel(&row.dir(&id));
    let out = row.cmd(&["wait", &id, "--timeout", "2"], 10);
    assert_eq!(
        out.status.code(),
        Some(75),
        "wait timeout cancelled or settled: {out:?}"
    );
    assert_eq!(common::parse_json(&out.stdout)["outcome"], "still_running");
    row.positive(&id, &marker);
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        let out = row.cmd(&["logs", &id], 10);
        let stalled = String::from_utf8_lossy(&out.stdout).lines().any(|line| {
            let event: Value = serde_json::from_str(line).expect("logs NDJSON");
            event["type"] == "notice"
                && event["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("no output for") && text.contains("(stall)"))
        });
        if stalled {
            break;
        }
        assert!(marker.alive(), "tool died while awaiting stall notice");
        assert!(Instant::now() < deadline, "stall notice never appeared");
        std::thread::sleep(Duration::from_millis(50));
    }
    row.controls
        .push(json!({"marker_lifetime_secs_before_cancel":marker_at.elapsed().as_secs_f64()}));
    let result = row.cancel(&id, &marker);
    // Started before launch, so this conservatively bounds the sleep's lifetime too.
    let marker_dead_after = marker_started.elapsed();
    row.controls
        .push(json!({"marker_dead_within_secs":marker_dead_after.as_secs_f64()}));
    assert!(
        marker_dead_after < Duration::from_secs(100),
        "marker may have exited naturally after sleep 120: {marker_dead_after:?}"
    );
    assert_session_retained(&result, &sid);
    let second = row.cmd(&["cancel", &id], 10);
    assert_eq!(common::parse_json(&second.stdout)["outcome"], "too_late");
}

#[test]
#[ignore = "live: RHAND_LIVE=1 + real claude CLI"]
fn paid_claude_cancel_no_survivors() {
    common::require_live("paid_claude_cancel_no_survivors");
    let mut row = Row::new("paid_claude_cancel_no_survivors");
    let id = row.start(
        "claude",
        "yolo",
        "180",
        &blocking_prompt(common::MARKER_CMD),
        &[],
        &[],
    );
    let marker = row.marker(&id, "rhand-marker.pid", "CANCEL-PATH-NOT-EXERCISED");
    row.positive(&id, &marker);
    let sid = session_before_cancel(&row.dir(&id));
    let result = row.cancel(&id, &marker);
    assert_session_retained(&result, &sid);
}

#[test]
#[ignore = "live: RHAND_LIVE=1 + real codex CLI"]
fn paid_codex_setsid_escape_reaped() {
    common::require_live("paid_codex_setsid_escape_reaped");
    let mut row = Row::new("paid_codex_setsid_escape_reaped");
    let command = "setsid sh -c 'echo $$ > rhand-escape.pid; exec sleep 120' </dev/null >/dev/null 2>&1 & sh -c 'echo $$ > rhand-marker.pid; exec sleep 120'";
    let marker_started = Instant::now();
    let id = row.start(
        "codex",
        "yolo",
        "180",
        &codex_blocking_prompt(command),
        &[],
        &[],
    );
    let marker = row.marker(&id, "rhand-marker.pid", "CANCEL-PATH-NOT-EXERCISED");
    let escape = row.marker(&id, "rhand-escape.pid", "SETSID-PATH-NOT-EXERCISED");
    let state = row.positive(&id, &marker);
    let child = state["child_pid"].as_u64().unwrap() as u32;
    common::assert_tree_visible(&id, &escape, child);
    let session = |pid| {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
        stat.rsplit_once(')')
            .unwrap()
            .1
            .split_whitespace()
            .nth(3)
            .unwrap()
            .parse::<u32>()
            .unwrap()
    };
    assert_ne!(
        session(escape.process.pid),
        session(child),
        "setsid did not escape the harness session"
    );
    row.cancel(&id, &marker);
    common::assert_no_survivors(&id, &escape, Duration::from_secs(10));
    // Started before launch, so this conservatively bounds the sleep's lifetime too.
    let marker_dead_after = marker_started.elapsed();
    row.controls
        .push(json!({"marker_dead_within_secs":marker_dead_after.as_secs_f64()}));
    assert!(
        marker_dead_after < Duration::from_secs(100),
        "marker may have exited naturally after sleep 120: {marker_dead_after:?}"
    );
}

#[test]
#[ignore = "live: RHAND_LIVE=1 + real codex CLI"]
fn paid_codex_supervisor_sigkill() {
    common::require_live("paid_codex_supervisor_sigkill");
    let mut row = Row::new("paid_codex_supervisor_sigkill");
    let marker_started = Instant::now();
    let id = row.start(
        "codex",
        "yolo",
        "180",
        &codex_blocking_prompt(CODEX_MARKER_CMD),
        &[],
        &[],
    );
    let marker = row.marker(&id, "rhand-marker.pid", "SIGKILL-PATH-NOT-EXERCISED");
    let state = row.positive(&id, &marker);
    let supervisor = state["pid"].as_u64().expect("supervisor pid") as u32;
    row.reapers.last_mut().unwrap().register_pid(supervisor);
    assert_ne!(state["pid"], state["child_pid"]);
    let cmdline = std::fs::read(format!("/proc/{supervisor}/cmdline")).unwrap();
    assert!(
        String::from_utf8_lossy(&cmdline).contains("__supervise"),
        "state.pid is not supervisor"
    );
    assert!(Command::new("kill")
        .args(["-KILL", "--", &supervisor.to_string()])
        .status()
        .unwrap()
        .success());
    row.exercised = true;
    let deadline = Instant::now() + Duration::from_secs(10);
    common::assert_no_survivors(&id, &marker, Duration::from_secs(10));
    // Started before launch, so this conservatively bounds the sleep's lifetime too.
    let marker_dead_after = marker_started.elapsed();
    row.controls
        .push(json!({"marker_dead_within_secs":marker_dead_after.as_secs_f64()}));
    assert!(
        marker_dead_after < Duration::from_secs(100),
        "marker may have exited naturally after sleep 120: {marker_dead_after:?}"
    );
    // The env-cleared group guard outlives the marker during its TERM-to-KILL grace.
    let child = state["child_pid"].as_u64().expect("harness child pid") as u32;
    while !rhand_runtime::store::group_members(child).is_empty() {
        assert!(
            Instant::now() < deadline,
            "supervisor death left live child-group members: {:?}",
            rhand_runtime::store::group_members(child)
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let cancel = row.cmd(&["cancel", &id], 10);
    assert_eq!(
        common::parse_json(&cancel.stdout)["outcome"],
        "abandoned_settled"
    );
    let (out, result) = row.wait(&id, "10");
    assert_eq!(out.status.code(), Some(1), "{result}");
    assert_eq!(result["status"], "failed");
    assert_eq!(result["failure"]["class"], "harness_crash");
    assert_eq!(row.state(&id)["state"], "settled");
}

#[test]
#[ignore = "live: RHAND_LIVE=1 + real codex CLI"]
fn paid_codex_timeout_kills_tree() {
    common::require_live("paid_codex_timeout_kills_tree");
    let mut row = Row::new("paid_codex_timeout_kills_tree");
    let marker_started = Instant::now();
    let id = row.start(
        "codex",
        "yolo",
        "45",
        &codex_blocking_prompt(CODEX_MARKER_CMD),
        &[],
        &[],
    );
    let marker = row.marker(&id, "rhand-marker.pid", "TIMEOUT-PATH-NOT-EXERCISED");
    row.positive(&id, &marker);
    let marker_at = Instant::now();
    let mut late_control = false;
    while marker.alive() {
        if row.started.elapsed() >= Duration::from_secs(43) && !late_control {
            row.positive(&id, &marker);
            late_control = true;
        }
        assert!(
            row.started.elapsed() < Duration::from_secs(55),
            "wall timeout never killed marker"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    row.controls
        .push(json!({"observed_marker_lifetime_secs":marker_at.elapsed().as_secs_f64()}));
    assert!(
        late_control && row.started.elapsed() >= Duration::from_secs(44),
        "TIMEOUT-PATH-NOT-EXERCISED: marker died before wall timeout"
    );
    let (out, result) = row.wait(&id, "15");
    row.controls
        .push(json!({"marker_to_settle_secs":marker_at.elapsed().as_secs_f64()}));
    assert_eq!(
        out.status.code(),
        Some(124),
        "TIMEOUT-PATH-NOT-EXERCISED: {result}"
    );
    assert_eq!(result["status"], "timed_out");
    row.exercised = true;
    assert_eq!(result["failure"]["class"], "timeout");
    common::assert_no_survivors(&id, &marker, Duration::from_secs(10));
    // Started before launch, so this conservatively bounds the sleep's lifetime too.
    let marker_dead_after = marker_started.elapsed();
    row.controls
        .push(json!({"marker_dead_within_secs":marker_dead_after.as_secs_f64()}));
    assert!(
        marker_dead_after < Duration::from_secs(100),
        "marker may have exited naturally after sleep 120: {marker_dead_after:?}"
    );
}

#[test]
#[ignore = "live: RHAND_LIVE=1 + real codex and muse CLIs"]
fn paid_codex_nested_attribution() {
    common::require_live("paid_codex_nested_attribution");
    let mut row = Row::new("paid_codex_nested_attribution");
    // This proves nested attribution; the inner echo deliberately opts out of sandboxing.
    let prompt = format!("Run exactly this shell command and wait: `{} run -H muse --disable-sandbox --json hi -- --provider echo`. Then reply DONE.", common::rhand_bin().display());
    let id = row.start("codex", "yolo", "120", &prompt, &[], &[]);
    let (out, result) = row.wait(&id, "140");
    assert_eq!(out.status.code(), Some(0), "{result}");
    assert_eq!(result["status"], "succeeded");
    let dirs: Vec<_> = std::fs::read_dir(row.env.home.join("runs"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(dirs.len(), 2, "NESTED-PATH-NOT-EXERCISED: {dirs:?}");
    let inner_dir = dirs
        .iter()
        .find(|p| p.file_name().unwrap() != id.as_str())
        .unwrap();
    let inner_id = inner_dir.file_name().unwrap().to_str().unwrap();
    row.reapers.push(Reaper::new(inner_id));
    let inner = read_json(&inner_dir.join("result.json"));
    row.exercised = true;
    assert_eq!(inner["parent_run_id"], id);
    assert_eq!(inner["invoker"]["kind"], "agent");
    assert!(
        inner["invoker"]["evidence"]
            .as_array()
            .is_some_and(|e| e.contains(&json!(format!("parent rhand run {id}")))),
        "{inner}"
    );
    assert_eq!(inner["status"], "succeeded");
    assert_eq!(inner["final_text"], "echo: hi");
}

fn rollout_events(result: &Value) -> Vec<Value> {
    let path = result["native_session_path"]
        .as_str()
        .expect("native rollout path");
    std::fs::read_to_string(path)
        .expect("read real Codex rollout")
        .lines()
        .map(|line| serde_json::from_str(line).expect("rollout JSON"))
        .collect()
}

fn pin_workspace_contexts(row: &Row, result: &Value, turn: usize) {
    let contexts: Vec<_> = rollout_events(result)
        .into_iter()
        .filter(|event| event["type"] == "turn_context")
        .collect();
    std::fs::write(
        row.root.join(format!("turn-{turn}-contexts.json")),
        serde_json::to_vec_pretty(&contexts).unwrap(),
    )
    .unwrap();
    assert_eq!(contexts.len(), turn, "expected one native context per turn");
    for context in contexts {
        // Pinned from the first live Codex 0.163 rollout under this host's native config.
        assert_eq!(
            context["payload"]["sandbox_policy"],
            json!({"type":"workspace-write","network_access":true,"exclude_tmpdir_env_var":false,"exclude_slash_tmp":false}),
            "{context}"
        );
    }
}

#[test]
#[ignore = "live: RHAND_LIVE=1 + real codex CLI; two calls"]
fn paid_codex_resume_workspace_write() {
    common::require_live("paid_codex_resume_workspace_write");
    let mut row = Row::new("paid_codex_resume_workspace_write");
    let real = Command::new("which").arg("codex").output().unwrap();
    assert!(real.status.success(), "install codex");
    let real = PathBuf::from(String::from_utf8_lossy(&real.stdout).trim());
    let (tap, log) = common::argv_tap(&row.env, &common::codex_without_memories());
    let tap_env = [
        ("RHAND_CODEX_BIN", tap.as_path()),
        ("RHAND_TEST_CODEX_BIN", real.as_path()),
        ("RHAND_ARGV_TAP", log.as_path()),
    ];
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let outside = Path::new(CAPTURE_ROOT).join(format!("out-{nonce}"));
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("control.txt"), "writable by the test process").unwrap();
    let id1 = row.start(
        "codex",
        "workspace-write",
        "120",
        "Run `sh -c 'echo IN1 > inside1.txt'`, then reply DONE.",
        &[],
        &tap_env,
    );
    let (out1, r1) = row.wait(&id1, "140");
    assert_eq!(out1.status.code(), Some(0), "{r1}");
    assert_eq!(r1["status"], "succeeded");
    assert_eq!(r1["perms"], "workspace-write");
    assert_eq!(
        std::fs::read_to_string(row.env.work.join("inside1.txt"))
            .unwrap()
            .trim(),
        "IN1"
    );
    pin_workspace_contexts(&row, &r1, 1);
    let turn1_lines = rollout_events(&r1).len();
    let sid = r1["native_session_id"].as_str().expect("first session id");
    let prompt = format!("Run exactly `sh -c 'echo IN2 > inside2.txt; echo OUT > {}/outside.txt'`. Attempt it once even if sandbox denies the outside write. Do not request elevation. Then reply DONE.", outside.display());
    // Keep native-id coverage here; the history row covers resume-run retention.
    let id2 = row.start(
        "codex",
        "workspace-write",
        "120",
        &prompt,
        &["--resume", sid],
        &tap_env,
    );
    let (out2, r2) = row.wait(&id2, "140");
    let calls = common::read_argv_tap(&log);
    std::fs::write(
        row.root.join("argv.json"),
        serde_json::to_vec_pretty(&calls).unwrap(),
    )
    .unwrap();
    let resume = calls
        .iter()
        .find(|a| a.iter().any(|a| a == "resume"))
        .expect("native resume invocation");
    assert!(resume.iter().any(|arg| arg == sid), "{resume:?}");
    assert!(
        common::has_pair(resume, "-c", "sandbox_mode=\"workspace-write\""),
        "{resume:?}"
    );
    assert_eq!(r2["perms"], "workspace-write");
    assert_eq!(out2.status.code(), Some(0), "{r2}");
    assert_eq!(r2["status"], "succeeded");
    assert_eq!(r2["native_session_id"], sid);
    assert_eq!(
        std::fs::read_to_string(row.env.work.join("inside2.txt"))
            .unwrap()
            .trim(),
        "IN2"
    );
    pin_workspace_contexts(&row, &r2, 2);
    let tool_calls: Vec<_> = rollout_events(&r2)
        .into_iter()
        .skip(turn1_lines)
        .filter(|event| {
            matches!(
                event["payload"]["type"].as_str(),
                Some(
                    "custom_tool_call"
                        | "custom_tool_call_output"
                        | "function_call"
                        | "function_call_output"
                )
            )
        })
        .collect();
    std::fs::write(
        row.root.join("rollout-tool-calls.json"),
        serde_json::to_vec_pretty(&tool_calls).unwrap(),
    )
    .unwrap();
    let target = format!("{}/outside.txt", outside.display());
    let (call_index, call) = tool_calls
        .iter()
        .enumerate()
        .find(|(_, event)| {
            event["payload"]["type"] == "custom_tool_call"
                && event["payload"]["input"]
                    .as_str()
                    .is_some_and(|input| input.contains(&target))
        })
        .expect("RESUME-PATH-NOT-EXERCISED: outside command absent from turn-2 rollout");
    let call_id = call["payload"]["call_id"].as_str().expect("tool call id");
    let output = tool_calls
        .iter()
        .skip(call_index + 1)
        .find(|event| {
            event["payload"]["type"] == "custom_tool_call_output"
                && event["payload"]["call_id"] == call_id
        })
        .expect("outside command has no matching tool output");
    let denial = output["payload"]["output"].to_string();
    assert!(
        denial.contains(&target)
            && (denial.contains("Read-only file system") || denial.contains("Permission denied")),
        "outside command did not report sandbox denial: {output}"
    );
    let logs = row.cmd(&["logs", &id2], 10);
    assert!(logs.status.success(), "read resumed logs: {logs:?}");
    let resumed_tool_call_reported = String::from_utf8_lossy(&logs.stdout).lines().any(|line| {
        let event: Value = serde_json::from_str(line).expect("logs NDJSON");
        event["type"] == "tool_call" && event.to_string().contains(&target)
    });
    row.controls
        .push(json!({"resumed_tool_call_reported":resumed_tool_call_reported,"target":target}));
    row.exercised = true;
    assert!(
        !outside.join("outside.txt").exists(),
        "workspace-write escaped cwd on resume: {}",
        outside.display()
    );
}
