//! Runtime: JSON Schemas, require_billing refusal, redaction, watchdogs,
//! depth guard, structured-output validation, bounded capture, descendant escape.
//! Real supervisor, `sh -c <script>` as the harness.

use rhand_config::Config;
use rhand_core::*;
use rhand_runtime::{App, ExecOptions, RunStore};
use std::sync::Arc;

/// Script harness. Lines: "TURN" -> TurnCompleted, "OK x" -> final text x,
/// "ABORT" -> parser asks the supervisor to abort. Anything else -> Notice.
#[derive(Clone, Default)]
struct H {
    script: String,
    sensitive: Vec<String>,
    evidence: Option<String>,
    maps_to: Option<Billing>,
}

impl Harness for H {
    fn manifest(&self) -> HarnessManifest {
        HarnessManifest {
            id: "fake".into(),
            display_name: "Fake".into(),
            default_binary: "sh".into(),
            binary_env: String::new(),
            efforts: vec![],
            billing_sensitive_env: self.sensitive.clone(),
            // w5: require_billing without a declaring route needs an evidence-capable harness.
            capabilities: Capabilities {
                billing_evidence: if self.maps_to.is_some() {
                    Support::Supported
                } else {
                    Support::Unverified
                },
                ..Default::default()
            },
            version_args: vec![],
        }
    }
    fn command(&self, _req: &RunRequest, ctx: &LaunchContext) -> Result<CommandSpec, RhandError> {
        Ok(CommandSpec {
            program: ctx.binary.clone(),
            args: vec!["-c".into(), self.script.clone()],
            ..Default::default()
        })
    }
    fn parser(&self, _req: &RunRequest) -> Box<dyn StreamParser> {
        Box::new(P {
            h: self.clone(),
            ok: None,
            abort: false,
            longest: 0,
        })
    }
    fn billing_from_evidence(&self, _evidence: &str, _keys: &[String]) -> Option<Billing> {
        self.maps_to
    }
}

struct P {
    h: H,
    ok: Option<String>,
    abort: bool,
    longest: usize,
}

impl StreamParser for P {
    fn on_stdout(&mut self, line: &str) -> Vec<EventKind> {
        self.longest = self.longest.max(line.len());
        match line {
            "TURN" => vec![EventKind::TurnCompleted {}],
            "ABORT" => {
                self.abort = true;
                vec![]
            }
            l => {
                if let Some(t) = l.strip_prefix("OK ") {
                    self.ok = Some(t.to_string());
                }
                vec![]
            }
        }
    }
    fn abort(&mut self) -> Option<Failure> {
        std::mem::take(&mut self.abort)
            .then(|| Failure::new(FailureClass::BillingMismatch, "parser abort", "adapter"))
    }
    fn finish(&mut self, _e: &ExitInfo) -> Outcome {
        let mut o = Outcome::failed(Failure::new(FailureClass::ProtocolError, "no OK", "stream"));
        if let Some(t) = self.ok.take() {
            (o.status, o.final_text, o.failure) = (Status::Succeeded, Some(t), None);
        }
        o.billing_evidence = self.h.evidence.clone();
        o.warnings.push(format!("longest_line={}", self.longest));
        o
    }
}

fn app(h: H) -> (App, tempfile::TempDir) {
    let tmp = tempfile::tempdir().unwrap();
    let mut reg = Registry::new();
    reg.register(Arc::new(h));
    (
        App::new(
            reg,
            Config::default(),
            RunStore::at(tmp.path().join("runs")),
        ),
        tmp,
    )
}

fn req() -> RunRequest {
    RunRequest {
        prompt: "hi".into(),
        harness: "fake".into(),
        ..Default::default()
    }
}

fn h(script: &str) -> H {
    H {
        script: script.into(),
        ..Default::default()
    }
}

// ---- (1) JSON Schemas -------------------------------------------------------

#[tokio::test]
async fn schemas_are_named_stamped_and_validate_a_real_result() {
    let all = rhand_runtime::schemas();
    let names: Vec<_> = all.iter().map(|(n, _)| *n).collect();
    assert_eq!(
        names,
        [
            "run-result",
            "event",
            "run-state",
            "transcript",
            "message",
            "wait-condition",
            "wait-event",
            "usage"
        ]
    );
    let ids: Vec<_> = all
        .iter()
        .map(|(_, s)| s["$id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        ids,
        [
            "https://github.com/robeotx/rhand/schemas/rhand.run_result/v1",
            "https://github.com/robeotx/rhand/schemas/rhand.event/v1",
            "https://github.com/robeotx/rhand/schemas/rhand.run_state/v1",
            "https://github.com/robeotx/rhand/schemas/rhand.transcript/v1",
            "https://github.com/robeotx/rhand/schemas/rhand.message/v1",
            "https://github.com/robeotx/rhand/schemas/rhand.wait_condition/v1",
            "https://github.com/robeotx/rhand/schemas/rhand.wait_event/v1",
            "https://github.com/robeotx/rhand/schemas/rhand.usage/v1"
        ]
    );

    let (app, _t) = app(h("echo 'OK hi'; echo TURN"));
    let r = app.run(req(), ExecOptions::default()).await.unwrap();
    let v = jsonschema::validator_for(&all[0].1).unwrap();
    let inst = serde_json::to_value(&r).unwrap();
    assert!(
        v.is_valid(&inst),
        "{:?}",
        v.iter_errors(&inst)
            .map(|e| e.to_string())
            .collect::<Vec<_>>()
    );
    let ev = jsonschema::validator_for(&all[1].1).unwrap();
    for e in app.store.open(&r.run_id).unwrap().events(None).unwrap() {
        let inst = serde_json::to_value(&e).unwrap();
        assert!(ev.is_valid(&inst), "{inst}");
    }
}

// ---- (2) require_billing ------------------------------------------------------

fn sub_route() -> Route {
    Route {
        name: "claude-subscription".into(),
        billing: Billing::Subscription,
        ..Default::default()
    }
}

#[tokio::test]
async fn require_billing_refuses_ambient_api_key_without_spawning() {
    let mut hh = h("touch spawned; echo 'OK hi'; echo TURN");
    hh.sensitive = vec!["RHAND_TEST_FAKE_API_KEY".into()];
    let (app, t) = app(hh);
    let mut r = req();
    r.cwd = Some(t.path().to_path_buf());
    r.require_billing = Some(Billing::Subscription);
    r.env
        .insert("RHAND_TEST_FAKE_API_KEY".into(), "sk-x".into());
    let res = app.run(r, ExecOptions::default()).await.unwrap();
    let f = res.failure.as_ref().unwrap();
    assert_eq!(
        (res.status, f.class),
        (Status::Failed, FailureClass::BillingMismatch),
        "{res:?}"
    );
    assert!(
        f.message.contains("RHAND_TEST_FAKE_API_KEY")
            && f.message.contains("--route claude-subscription"),
        "{}",
        f.message
    );
    assert!(
        !t.path().join("spawned").exists(),
        "harness must not be spawned"
    );
}

#[tokio::test]
async fn require_billing_refuses_route_declaring_other_billing() {
    let (app, _t) = app(h("echo 'OK hi'; echo TURN"));
    let mut r = req();
    r.require_billing = Some(Billing::Subscription);
    r.route = Some(Route {
        name: "anthropic-api".into(),
        billing: Billing::ApiCredits,
        ..Default::default()
    });
    let res = app.run(r, ExecOptions::default()).await.unwrap();
    let f = res.failure.unwrap();
    assert_eq!(f.class, FailureClass::BillingMismatch);
    assert!(
        f.message.contains("anthropic-api") && f.message.contains("api_credits"),
        "{}",
        f.message
    );
}

#[tokio::test]
async fn require_billing_matching_route_runs_and_evidence_contradiction_fails() {
    let (app, _t) = app(h("echo 'OK hi'; echo TURN"));
    let mut r = req();
    r.require_billing = Some(Billing::Subscription);
    r.route = Some(sub_route());
    let ok = app.run(r.clone(), ExecOptions::default()).await.unwrap();
    assert_eq!(ok.status, Status::Succeeded, "{ok:?}");

    // No route: evidence proves api_credits -> failed/billing_mismatch, output kept.
    let mut hh = h("echo 'OK hi'; echo TURN");
    hh.evidence = Some("apiKeySource: ANTHROPIC_API_KEY".into());
    hh.maps_to = Some(Billing::ApiCredits);
    let (app2, _t2) = self::app(hh);
    r.route = None;
    let bad = app2.run(r, ExecOptions::default()).await.unwrap();
    let f = bad.failure.as_ref().unwrap();
    assert_eq!(
        (bad.status, f.class),
        (Status::Failed, FailureClass::BillingMismatch),
        "{bad:?}"
    );
    assert!(f.message.contains("apiKeySource"), "{}", f.message);
    assert_eq!(bad.final_text.as_deref(), Some("hi"));
}

#[tokio::test]
async fn parser_abort_kills_child_and_settles_with_its_failure() {
    let (app, _t) = app(h("echo ABORT; sleep 30; echo 'OK late'; echo TURN"));
    let t0 = std::time::Instant::now();
    let res = app.run(req(), ExecOptions::default()).await.unwrap();
    assert!(t0.elapsed().as_secs() < 10, "abort must kill the child");
    let f = res.failure.unwrap();
    assert_eq!(
        (res.status, f.class, f.message.as_str()),
        (
            Status::Failed,
            FailureClass::BillingMismatch,
            "parser abort"
        )
    );
}

// ---- (3) redaction ----------------------------------------------------------------

#[tokio::test]
async fn failure_records_are_redacted_but_final_text_is_not() {
    // stderr carries a DeepSeek-style masked key echo and a bearer token; the
    // answer itself mentions a key-shaped string that must survive verbatim.
    let (app, _t) = app(h(
        "echo 'Authentication Fails, Your api key: sk-****abcd is invalid' >&2; \
         echo 'Authorization: Bearer tok_SECRET123' >&2; echo 'OK sk-ant-keepthis'; echo TURN",
    ));
    let res = app.run(req(), ExecOptions::default()).await.unwrap();
    assert_eq!(res.final_text.as_deref(), Some("sk-ant-keepthis"));
    let tail = &res.exit.stderr_tail;
    assert!(
        !tail.contains("abcd") && !tail.contains("tok_SECRET123"),
        "{tail}"
    );
    assert!(
        tail.contains("sk-<redacted>") && tail.contains("Bearer <redacted>"),
        "{tail}"
    );
    let raw = std::fs::read_to_string(res.run_dir.join("result.json")).unwrap();
    assert!(!raw.contains("tok_SECRET123"), "{raw}");
}

// ---- (4) watchdogs ------------------------------------------------------------

async fn run_with(script: &str, f: impl FnOnce(&mut RunRequest)) -> RunResult {
    let (app, _t) = app(h(script));
    let mut r = req();
    f(&mut r);
    app.run(r, ExecOptions::default()).await.unwrap()
}

#[tokio::test]
async fn first_event_watchdog_kills_a_silent_harness() {
    let t0 = std::time::Instant::now();
    let res = run_with("sleep 30", |r| r.first_event_timeout_secs = Some(1)).await;
    assert!(t0.elapsed().as_secs() < 8);
    let f = res.failure.unwrap();
    assert_eq!(
        (res.status, f.class, f.native_code.as_deref()),
        (Status::Failed, FailureClass::Timeout, Some("first_event"))
    );
    assert!(res.exit.timed_out);
}

#[tokio::test]
async fn first_event_watchdog_is_satisfied_by_any_stdout_line() {
    let res = run_with("echo hello; sleep 2; echo 'OK hi'; echo TURN", |r| {
        r.first_event_timeout_secs = Some(1)
    })
    .await;
    assert_eq!(res.status, Status::Succeeded, "{res:?}");
}

#[tokio::test]
async fn idle_watchdog_kills_after_output_stops() {
    let t0 = std::time::Instant::now();
    let res = run_with("echo hello; sleep 30", |r| r.idle_timeout_secs = Some(1)).await;
    assert!(t0.elapsed().as_secs() < 8);
    let f = res.failure.unwrap();
    assert_eq!(
        (res.status, f.class, f.native_code.as_deref()),
        (Status::Failed, FailureClass::Timeout, Some("idle"))
    );
}

#[tokio::test]
async fn zero_watchdog_is_invalid_request() {
    let res = run_with("echo 'OK hi'; echo TURN", |r| r.idle_timeout_secs = Some(0)).await;
    assert_eq!(res.failure.unwrap().class, FailureClass::InvalidRequest);
}

#[tokio::test]
async fn stall_notice_is_emitted_without_killing() {
    std::env::set_var("RHAND_STALL_NOTICE_SECS", "1");
    let (app, _t) = app(h("sleep 2.5; echo 'OK hi'; echo TURN"));
    let res = app.run(req(), ExecOptions::default()).await.unwrap();
    assert_eq!(res.status, Status::Succeeded, "{res:?}");
    let notices: Vec<String> = app
        .store
        .open(&res.run_id)
        .unwrap()
        .events(None)
        .unwrap()
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::Notice { text } => Some(text),
            _ => None,
        })
        .collect();
    assert!(
        notices.iter().any(|n| n == "no output for 1 s (stall)"),
        "{notices:?}"
    );
    assert!(
        notices.iter().any(|n| n == "no output for 2 s (stall)"),
        "{notices:?}"
    );
}

// ---- (5) depth guard ------------------------------------------------------------

#[test]
fn launch_depth_counts_and_refuses_past_the_cap() {
    let env = |pairs: &[(&str, &str)]| {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    };
    assert_eq!(rhand_runtime::launch_depth(&env(&[])), Ok(1));
    assert_eq!(
        rhand_runtime::launch_depth(&env(&[("RHAND_DEPTH", "7")])),
        Ok(8)
    );
    let err =
        rhand_runtime::launch_depth(&env(&[("RHAND_DEPTH", "8"), ("RHAND_RUN_ID", "01PARENT")]))
            .unwrap_err();
    assert!(
        err.contains("depth 9") && err.contains("RHAND_MAX_DEPTH=8") && err.contains("01PARENT"),
        "{err}"
    );
    assert!(
        rhand_runtime::launch_depth(&env(&[("RHAND_DEPTH", "8"), ("RHAND_MAX_DEPTH", "20")]))
            .is_ok()
    );
}

#[tokio::test]
async fn child_gets_depth_and_caller_cannot_fake_it() {
    let res = run_with("echo \"OK $RHAND_DEPTH\"; echo TURN", |r| {
        r.env.insert("RHAND_DEPTH".into(), "0".into());
    })
    .await;
    let expect = std::env::var("RHAND_DEPTH")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(0)
        + 1;
    assert_eq!(res.final_text, Some(expect.to_string()));
}

// ---- (6) structured output validation -------------------------------------------

fn schema() -> serde_json::Value {
    serde_json::json!({"type": "object", "required": ["a"], "properties": {"a": {"type": "string"}}})
}

#[tokio::test]
async fn output_schema_mismatch_fails_and_keeps_output() {
    let res = run_with(r#"echo 'OK {"a": 1}'; echo TURN"#, |r| {
        r.output_schema = Some(schema())
    })
    .await;
    let f = res.failure.as_ref().unwrap();
    assert_eq!(
        (res.status, f.class, f.native_code.as_deref()),
        (
            Status::Failed,
            FailureClass::ProtocolError,
            Some("schema_mismatch")
        ),
        "{res:?}"
    );
    assert_eq!(res.final_text.as_deref(), Some(r#"{"a": 1}"#));
}

#[tokio::test]
async fn output_schema_match_succeeds_and_non_json_fails() {
    let ok = run_with(r#"echo 'OK {"a": "x"}'; echo TURN"#, |r| {
        r.output_schema = Some(schema())
    })
    .await;
    assert_eq!(ok.status, Status::Succeeded, "{ok:?}");
    let bad = run_with("echo 'OK plain words'; echo TURN", |r| {
        r.output_schema = Some(schema())
    })
    .await;
    assert_eq!(
        bad.failure.unwrap().native_code.as_deref(),
        Some("schema_mismatch")
    );
}

// ---- (7) bounded capture -------------------------------------------------------

#[tokio::test]
async fn long_line_is_truncated_for_the_parser_but_kept_whole_on_disk() {
    // Other tests in this binary print lines far below this cap.
    std::env::set_var("RHAND_MAX_LINE_BYTES", "1000");
    let (app, _t) = app(h(
        "head -c 50000 /dev/zero | tr '\\0' x; echo; echo 'OK hi'; echo TURN",
    ));
    let res = app.run(req(), ExecOptions::default()).await.unwrap();
    assert_eq!(res.status, Status::Succeeded, "{res:?}");
    assert!(
        res.warnings.iter().any(|w| w == "longest_line=1000"),
        "{:?}",
        res.warnings
    );
    let native = std::fs::read_to_string(res.run_dir.join("stdout.native")).unwrap();
    let lines: Vec<&str> = native.lines().collect();
    assert_eq!(lines.len(), 3, "never drop lines");
    assert_eq!(lines[0].len(), 50000);
    let events = app.store.open(&res.run_id).unwrap().events(None).unwrap();
    assert!(events.iter().any(|e| matches!(&e.kind, EventKind::Notice { text } if text.contains("50000 bytes") && text.contains("stdout line 1"))));
}

// ---- (8) descendant escape ----------------------------------------------------------

fn alive(pid: i32) -> bool {
    // A zombie still answers kill(0); treat state Z as dead.
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .map(|s| {
            s.rsplit_once(')')
                .and_then(|(_, r)| r.split_whitespace().next())
                .is_some_and(|st| st != "Z")
        })
        .unwrap_or(false)
}

/// Runs a timed-out harness that spawns `setsid sleep 60`; returns the grandchild pid.
async fn escape_run(reap: bool, dir: &std::path::Path) -> (RunResult, i32) {
    let pidfile = dir.join("grandchild.pid");
    let script = format!(
        "setsid sleep 60 </dev/null >/dev/null 2>&1 & echo $! > {}; sleep 30",
        pidfile.display()
    );
    let (app, _t) = app(h(&script));
    let mut r = req();
    r.timeout_secs = Some(1);
    let res = app
        .run(
            r,
            ExecOptions {
                reap_descendants: reap,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let pid: i32 = std::fs::read_to_string(&pidfile)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    (res, pid)
}

#[tokio::test]
async fn setsid_grandchild_escapes_the_group_kill_without_reaping() {
    let t = tempfile::tempdir().unwrap();
    let (res, pid) = escape_run(false, t.path()).await;
    assert_eq!(res.status, Status::TimedOut);
    let survived = alive(pid);
    unsafe { libc::kill(pid, libc::SIGKILL) };
    assert!(
        survived,
        "documented limit: a setsid'd grandchild outlives killpg when reap_descendants is off"
    );
}

/// Helper: only does work when re-executed by the test below (own process =
/// single-run supervisor, so the subreaper sweep is safe).
#[tokio::test]
async fn reap_helper() {
    let Ok(dir) = std::env::var("RHAND_TEST_REAP_DIR") else {
        return;
    };
    let (res, pid) = escape_run(true, std::path::Path::new(&dir)).await;
    std::fs::write(
        std::path::Path::new(&dir).join("out"),
        format!("{pid} {}", res.warnings.join("|")),
    )
    .unwrap();
}

#[test]
fn subreaper_sweep_kills_the_escaped_grandchild() {
    let t = tempfile::tempdir().unwrap();
    let st = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "reap_helper", "--test-threads=1"])
        .env("RHAND_TEST_REAP_DIR", t.path())
        .stdout(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(st.success());
    let out = std::fs::read_to_string(t.path().join("out")).unwrap();
    let (pid, warnings) = out.split_once(' ').unwrap();
    let pid: i32 = pid.parse().unwrap();
    let survived = alive(pid);
    unsafe { libc::kill(pid, libc::SIGKILL) };
    assert!(
        !survived,
        "grandchild {pid} survived the sweep; warnings: {warnings}"
    );
    assert!(warnings.contains("escaped descendant"), "{warnings}");
}

// ---- (9) supervisor and child both dead ---------------------------------------------

fn dead_pid() -> u32 {
    let mut c = std::process::Command::new("true").spawn().unwrap();
    let pid = c.id();
    c.wait().unwrap();
    pid
}

fn abandoned_run() -> (App, RunHandleTmp) {
    let tmp = tempfile::tempdir().unwrap();
    let store = RunStore::at(tmp.path().join("runs"));
    let h = store.create(&req()).unwrap();
    let mut st = h.state().unwrap();
    (st.state, st.pid, st.child_pid) = (
        rhand_runtime::Lifecycle::Running,
        Some(dead_pid()),
        Some(dead_pid()),
    );
    h.write_state(&st).unwrap();
    assert_eq!(h.state().unwrap().state, rhand_runtime::Lifecycle::Unknown);
    (
        App::new(Registry::new(), Config::default(), store),
        RunHandleTmp(h, tmp),
    )
}
struct RunHandleTmp(
    rhand_runtime::RunHandle,
    #[allow(dead_code)] tempfile::TempDir,
);

fn assert_abandoned(r: &RunResult) {
    let f = r.failure.as_ref().unwrap();
    assert_eq!(
        (r.status, f.class),
        (Status::Failed, FailureClass::HarnessCrash),
        "{r:?}"
    );
    assert!(
        f.message.contains("supervisor and child both gone"),
        "{}",
        f.message
    );
}

#[tokio::test]
async fn cancel_settles_a_run_whose_supervisor_and_child_are_gone() {
    let (app, RunHandleTmp(h, _t)) = abandoned_run();
    let c = app.cancel(&h.run_id).unwrap();
    assert_eq!(c.outcome, "abandoned_settled");
    assert_abandoned(&h.result().unwrap().unwrap());
    assert_eq!(h.state().unwrap().state, rhand_runtime::Lifecycle::Settled);
}

#[tokio::test]
async fn wait_settles_a_run_whose_supervisor_and_child_are_gone() {
    let (app, RunHandleTmp(h, _t)) = abandoned_run();
    match app
        .wait(&h.run_id, Some(std::time::Duration::from_secs(5)))
        .await
        .unwrap()
    {
        rhand_runtime::WaitOutcome::Settled { result } => assert_abandoned(&result),
        other => panic!("{other:?}"),
    }
}
