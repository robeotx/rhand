//! rhand-runtime integration tests: a fake Harness that runs `/bin/sh -c <script>`
//! and a trivial parser: a stdout line starting "OK" = success, justified via
//! `terminal_evidence()` (unless `claim_evidence` is off); a line "TURN" emits
//! `TurnCompleted`.

use rhand_config::Config;
use rhand_core::*;
use rhand_runtime::{App, ExecOptions, Lifecycle, RunStore, WaitOutcome};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

struct FakeHarness {
    id: String,
    script: String,
    default_binary: String,
    billing_sensitive_env: Vec<String>,
    stdin: bool,
    claim_evidence: bool,
}

impl FakeHarness {
    fn new(script: &str) -> FakeHarness {
        FakeHarness {
            id: "fake".into(),
            script: script.into(),
            default_binary: "sh".into(),
            billing_sensitive_env: vec![],
            stdin: false,
            claim_evidence: true,
        }
    }
}

impl Harness for FakeHarness {
    fn manifest(&self) -> HarnessManifest {
        HarnessManifest {
            id: self.id.clone(),
            display_name: "Fake".into(),
            default_binary: self.default_binary.clone(),
            binary_env: String::new(),
            efforts: vec![],
            billing_sensitive_env: self.billing_sensitive_env.clone(),
            capabilities: Capabilities::default(),
            version_args: vec!["-c".into(), "echo fake 9.9".into()],
        }
    }
    fn command(&self, req: &RunRequest, ctx: &LaunchContext) -> Result<CommandSpec, RhandError> {
        Ok(CommandSpec {
            program: ctx.binary.clone(),
            args: vec!["-c".into(), self.script.clone()],
            stdin: self.stdin.then(|| req.prompt.clone()),
            ..Default::default()
        })
    }
    fn parser(&self, _req: &RunRequest) -> Box<dyn StreamParser> {
        Box::new(OkParser {
            claim_evidence: self.claim_evidence,
            ..Default::default()
        })
    }
}

#[derive(Default)]
struct OkParser {
    ok: Option<String>,
    saw_ok: bool,
    claim_evidence: bool,
}

impl StreamParser for OkParser {
    fn on_stdout(&mut self, line: &str) -> Vec<EventKind> {
        if line == "TURN" {
            return vec![EventKind::TurnCompleted {}];
        }
        if let Some(rest) = line.strip_prefix("OK") {
            self.ok = Some(rest.trim().to_string());
            self.saw_ok = true;
            vec![EventKind::AssistantText {
                text: rest.trim().to_string(),
            }]
        } else {
            vec![EventKind::Notice {
                text: line.to_string(),
            }]
        }
    }
    fn finish(&mut self, _exit: &ExitInfo) -> Outcome {
        match self.ok.take() {
            Some(t) => {
                let mut o = Outcome::failed(Failure::new(FailureClass::Unknown, "", "x"));
                (o.status, o.final_text, o.failure) = (Status::Succeeded, Some(t), None);
                o
            }
            None => Outcome::failed(Failure::new(
                FailureClass::ProtocolError,
                "no OK line",
                "stream",
            )),
        }
    }
    fn terminal_evidence(&self) -> Option<String> {
        (self.claim_evidence && self.saw_ok).then(|| "ok_line".to_string())
    }
}

fn app(h: FakeHarness) -> (App, tempfile::TempDir) {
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

fn req(prompt: &str) -> RunRequest {
    RunRequest {
        prompt: prompt.into(),
        harness: "fake".into(),
        ..Default::default()
    }
}

fn read(p: std::path::PathBuf) -> String {
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

#[tokio::test]
async fn success_persists_events_with_src_before_delivery() {
    let (app, _t) = app(FakeHarness::new("echo first; echo 'OK done'"));
    let delivered: Arc<Mutex<Vec<Event>>> = Default::default();
    let d2 = delivered.clone();
    let opts = ExecOptions {
        on_created: None,
        on_event: Some(Arc::new(move |e: &Event| {
            d2.lock().unwrap().push(e.clone())
        })),
        handle_signals: false,
        invoker: None,
        reap_descendants: false,
    };
    let r = app.run(req("hi"), opts).await.unwrap();
    assert_eq!(r.status, Status::Succeeded, "{r:?}");
    assert_eq!(r.final_text.as_deref(), Some("done"));
    assert_eq!(r.schema, RESULT_SCHEMA);
    assert_eq!(r.harness.version.as_deref(), Some("fake 9.9"));
    assert!(r.harness.binary.as_ref().unwrap().ends_with("sh"));
    assert_eq!(r.exit.code, Some(0));

    let h = app.store.open(&r.run_id).unwrap();
    let evs = h.events(None).unwrap();
    let types: Vec<String> = evs
        .iter()
        .map(|e| {
            serde_json::to_value(e).unwrap()["type"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    assert_eq!(
        types,
        ["run_started", "notice", "assistant_text", "run_finished"]
    );
    assert_eq!(evs.iter().map(|e| e.seq).collect::<Vec<_>>(), [1, 2, 3, 4]);
    assert_eq!(evs[1].src, Some(1));
    assert_eq!(evs[2].src, Some(2));
    assert_eq!(read(h.stdout_path()), "first\nOK done\n");
    assert_eq!(
        *delivered.lock().unwrap(),
        evs,
        "callback got exactly the persisted events"
    );
    assert_eq!(h.result().unwrap().unwrap(), r);
    let st = h.state().unwrap();
    assert_eq!(st.state, Lifecycle::Settled);
    assert_eq!(st.status, Some(Status::Succeeded));
    assert!(st.child_pid.is_some());
    assert_eq!(h.events(Some(2)).unwrap().len(), 2);
}

#[tokio::test]
async fn delivery_happens_after_persistence() {
    let (app, _t) = app(FakeHarness::new("echo 'OK x'"));
    let root = app.store.root().to_path_buf();
    let violations = Arc::new(Mutex::new(0u32));
    let v2 = violations.clone();
    let opts = ExecOptions {
        on_created: None,
        on_event: Some(Arc::new(move |e: &Event| {
            let store = RunStore::at(&root);
            let st = store.list(1).unwrap();
            let h = store.open(&st[0].run_id).unwrap();
            if !h.events(None).unwrap().iter().any(|p| p.seq == e.seq) {
                *v2.lock().unwrap() += 1;
            }
        })),
        handle_signals: false,
        invoker: None,
        reap_descendants: false,
    };
    app.run(req("hi"), opts).await.unwrap();
    assert_eq!(*violations.lock().unwrap(), 0);
}

#[tokio::test]
async fn exit_zero_without_evidence_is_failed() {
    let (app, _t) = app(FakeHarness::new("echo nope; exit 0"));
    let r = app.run(req("hi"), ExecOptions::default()).await.unwrap();
    assert_eq!(r.status, Status::Failed);
    assert_eq!(r.failure.unwrap().class, FailureClass::ProtocolError);
    assert_eq!(r.exit.code, Some(0));
}

#[tokio::test]
async fn harness_missing_is_a_settled_result_not_err() {
    let mut h = FakeHarness::new("true");
    h.default_binary = "rhand-definitely-not-installed-xyz".into();
    let (app, _t) = app(h);
    let r = app.run(req("hi"), ExecOptions::default()).await.unwrap();
    assert_eq!(r.status, Status::Failed);
    let f = r.failure.unwrap();
    assert_eq!(f.class, FailureClass::HarnessMissing);
    assert!(
        f.message.contains("rhand-definitely-not-installed-xyz"),
        "{}",
        f.message
    );
    let h = app.store.open(&r.run_id).unwrap();
    assert_eq!(h.state().unwrap().state, Lifecycle::Settled);
    let evs = h.events(None).unwrap();
    assert!(matches!(
        evs.first().unwrap().kind,
        EventKind::RunStarted { pid: None, .. }
    ));
    assert!(matches!(
        evs.last().unwrap().kind,
        EventKind::RunFinished {
            status: Status::Failed
        }
    ));
}

#[tokio::test]
async fn timeout_kills_whole_process_group() {
    let tmp = tempfile::tempdir().unwrap();
    let pidfile = tmp.path().join("gc.pid");
    let script = format!(
        "sleep 300 & echo $! > {}; echo started; wait",
        pidfile.display()
    );
    let (app, _t) = app(FakeHarness::new(&script));
    let mut rq = req("hi");
    rq.timeout_secs = Some(1);
    let t0 = Instant::now();
    let r = app.run(rq, ExecOptions::default()).await.unwrap();
    assert!(
        t0.elapsed() < Duration::from_secs(6),
        "took {:?}",
        t0.elapsed()
    );
    assert_eq!(r.status, Status::TimedOut);
    assert!(r.exit.timed_out);
    assert_eq!(r.failure.as_ref().unwrap().class, FailureClass::Timeout);
    let gc: i32 = read(pidfile).trim().parse().unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let alive = unsafe { libc::kill(gc, 0) } == 0;
        if !alive {
            break;
        }
        // A zombie awaiting its reaper still answers kill(0); check /proc state.
        let stat = std::fs::read_to_string(format!("/proc/{gc}/stat")).unwrap_or_default();
        if stat.split_whitespace().nth(2) == Some("Z") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "grandchild {gc} survived the timeout kill"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let evs = app.store.open(&r.run_id).unwrap().events(None).unwrap();
    assert!(matches!(
        evs.last().unwrap().kind,
        EventKind::RunFinished {
            status: Status::TimedOut
        }
    ));
}

#[tokio::test]
async fn env_unset_set_conflicts_and_redaction() {
    let mut h = FakeHarness::new(
        r#"echo "OK home=${HOME-unset} rk=$([ "$ROUTE_KEY" = s3cr3t-value ] && echo match) ak=$AMBIENT_KEY sp=${SPEC_X-none}""#,
    );
    h.billing_sensitive_env = vec![
        "HOME".into(),
        "ROUTE_KEY".into(),
        "AMBIENT_KEY".into(),
        "RHAND_NEVER_SET_ZZZ".into(),
    ];
    let (app, _t) = app(h);
    let mut rq = req("hi");
    rq.route = Some(Route {
        name: "r1".into(),
        billing: Billing::CodingPlan,
        env_set: BTreeMap::from([("ROUTE_KEY".into(), "s3cr3t-value".into())]),
        env_unset: vec!["HOME".into()],
        note: None,
    });
    rq.env = BTreeMap::from([("AMBIENT_KEY".into(), "amb".into())]);
    let r = app.run(rq, ExecOptions::default()).await.unwrap();
    assert_eq!(r.status, Status::Succeeded, "{r:?}");
    assert_eq!(
        r.final_text.as_deref(),
        Some("home=unset rk=match ak=amb sp=none")
    );
    assert_eq!(r.route.conflicts, ["AMBIENT_KEY"]);
    assert_eq!(r.route.env_unset_applied, ["HOME"]);
    assert_eq!(r.route.name.as_deref(), Some("r1"));
    assert_eq!(r.route.declared_billing, Billing::CodingPlan);
    let h = app.store.open(&r.run_id).unwrap();
    for f in ["request.json", "result.json", "state.json"] {
        assert!(
            !read(h.dir.join(f)).contains("s3cr3t-value"),
            "{f} leaked a route secret"
        );
    }
    assert!(read(h.dir.join("request.json")).contains("<redacted>"));
    assert_eq!(
        h.request().unwrap().route.unwrap().env_set["ROUTE_KEY"],
        "<redacted>"
    );
}

#[tokio::test]
async fn stdin_is_delivered_then_closed() {
    let mut h = FakeHarness::new(r#"read l; rest=$(cat); echo "OK got:$l rest:$rest""#);
    h.stdin = true;
    let (app, _t) = app(h);
    let r = app
        .run(req("hello world\nline2"), ExecOptions::default())
        .await
        .unwrap();
    assert_eq!(r.final_text.as_deref(), Some("got:hello world rest:line2"));
}

#[tokio::test]
async fn stderr_is_captured_with_tail() {
    let (app, _t) = app(FakeHarness::new("echo boom >&2; exit 3"));
    let r = app.run(req("hi"), ExecOptions::default()).await.unwrap();
    assert_eq!(r.status, Status::Failed);
    assert_eq!(r.exit.code, Some(3));
    assert_eq!(r.exit.stderr_tail, "boom\n");
    assert_eq!(
        read(app.store.open(&r.run_id).unwrap().stderr_path()),
        "boom\n"
    );
}

#[tokio::test]
async fn wait_timeout_does_not_cancel_and_cancel_in_process() {
    let (app, _t) = app(FakeHarness::new("sleep 1; echo 'OK late'"));
    let handle = app.store.create(&req("hi")).unwrap();
    let harness = app.registry.get("fake").unwrap();
    let (h2, rq) = (handle.clone(), req("hi"));
    let task = tokio::spawn(async move {
        rhand_runtime::execute(harness, &h2, &rq, ExecOptions::default()).await
    });
    match app
        .wait(&handle.run_id, Some(Duration::from_millis(300)))
        .await
        .unwrap()
    {
        WaitOutcome::StillRunning { state } => assert_eq!(state.state, Lifecycle::Running),
        other => panic!("expected still running, got {other:?}"),
    }
    let r = task.await.unwrap().unwrap();
    assert_eq!(
        r.status,
        Status::Succeeded,
        "a wait timeout must not cancel"
    );
    match app
        .wait(&handle.run_id, Some(Duration::from_millis(10)))
        .await
        .unwrap()
    {
        WaitOutcome::Settled { result } => assert_eq!(result.status, Status::Succeeded),
        other => panic!("{other:?}"),
    }
    assert_eq!(app.cancel(&handle.run_id).unwrap().outcome, "too_late");

    // In-process cancel of a long run.
    let (app, _t) = self::app(FakeHarness::new("sleep 30"));
    let handle = app.store.create(&req("hi")).unwrap();
    let harness = app.registry.get("fake").unwrap();
    let h2 = handle.clone();
    let task = tokio::spawn(async move {
        rhand_runtime::execute(harness, &h2, &req("hi"), ExecOptions::default()).await
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let c = app.cancel(&handle.run_id).unwrap();
    assert_eq!((c.outcome.as_str(), c.requested), ("signalled", true));
    let r = tokio::time::timeout(Duration::from_secs(6), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(r.status, Status::Cancelled);
    assert!(r.exit.cancelled);
    assert_eq!(r.failure.unwrap().class, FailureClass::Cancelled);
}

#[tokio::test]
async fn supervise_gets_secrets_from_payload_never_disk() {
    let (app, _t) = app(FakeHarness::new(
        r#"echo "OK rk=$([ "$ROUTE_KEY" = topsecret ] && echo match) ck=$([ "$CALLER_KEY" = callersecret ] && echo match)""#,
    ));
    let mut rq = req("hi");
    rq.route = Some(Route {
        name: "r".into(),
        env_set: BTreeMap::from([("ROUTE_KEY".into(), "topsecret".into())]),
        ..Default::default()
    });
    rq.env = BTreeMap::from([("CALLER_KEY".into(), "callersecret".into())]);
    let handle = app.prepare_detached(&rq).unwrap();
    let on_disk = read(handle.dir.join("request.json"));
    assert!(
        !on_disk.contains("topsecret") && !on_disk.contains("callersecret"),
        "{on_disk}"
    );
    let payload = rhand_runtime::DetachedPayload::for_request(&rq);
    let r = app
        .supervise_with(&handle.run_id[..10], Some(payload))
        .await
        .unwrap();
    assert_eq!(r.final_text.as_deref(), Some("rk=match ck=match"));
    for e in std::fs::read_dir(&handle.dir).unwrap() {
        let p = e.unwrap().path();
        let body = String::from_utf8_lossy(&std::fs::read(&p).unwrap()).into_owned();
        assert!(
            !body.contains("topsecret") && !body.contains("callersecret"),
            "{} leaked a secret",
            p.display()
        );
    }

    // Re-supervising a settled run is refused; a run missing its secrets fails loud and never launches.
    assert!(app.supervise_with(&handle.run_id, None).await.is_err());
    let h2 = app.prepare_detached(&rq).unwrap();
    let r2 = app.supervise_with(&h2.run_id, None).await.unwrap();
    assert_eq!(r2.status, Status::Failed);
    let f = r2.failure.unwrap();
    assert_eq!(f.class, FailureClass::InvalidRequest);
    assert!(
        f.message.contains("CALLER_KEY") && f.message.contains("ROUTE_KEY"),
        "{}",
        f.message
    );
    assert!(r2.exit.code.is_none(), "must not have launched");
}

#[tokio::test]
async fn success_requires_terminal_evidence() {
    // Parser claims Succeeded but names no evidence and no TurnCompleted: downgraded.
    let mut h = FakeHarness::new("echo 'OK x'");
    h.claim_evidence = false;
    let (app, _t) = app(h);
    let r = app.run(req("hi"), ExecOptions::default()).await.unwrap();
    assert_eq!(r.status, Status::Failed, "{r:?}");
    let f = r.failure.unwrap();
    assert_eq!(f.class, FailureClass::ProtocolError);
    assert!(
        f.message.contains("without terminal evidence"),
        "{}",
        f.message
    );
    assert_eq!(r.evidence, None);

    // Same parser, but a TurnCompleted event on stdout line 2 justifies it.
    let mut h = FakeHarness::new("echo 'OK x'; echo TURN");
    h.claim_evidence = false;
    let (app, _t) = self::app(h);
    let r = app.run(req("hi"), ExecOptions::default()).await.unwrap();
    assert_eq!(r.status, Status::Succeeded, "{r:?}");
    assert_eq!(
        r.evidence.as_deref(),
        Some("turn_completed@stdout.native:2")
    );

    // Parser-declared evidence.
    let (app, _t) = self::app(FakeHarness::new("echo 'OK y'"));
    let r = app.run(req("hi"), ExecOptions::default()).await.unwrap();
    assert_eq!(
        (r.status, r.evidence.as_deref()),
        (Status::Succeeded, Some("ok_line"))
    );
}

#[tokio::test]
async fn child_gets_run_id_and_result_records_invoker() {
    let (app, _t) = app(FakeHarness::new(
        r#"echo "OK id=$RHAND_RUN_ID inv=${RHAND_INVOKER-unset}""#,
    ));
    let r = app.run(req("hi"), ExecOptions::default()).await.unwrap();
    assert_eq!(
        r.final_text.as_deref(),
        Some(format!("id={} inv=unset", r.run_id).as_str())
    );
    let inv = r.invoker.expect("invoker is always recorded");
    assert!(!inv.evidence.is_empty());
    // Explicit invoker (what a detached supervisor receives from its caller) wins.
    let given = Invoker {
        kind: InvokerKind::Human,
        evidence: vec!["test".into()],
    };
    let opts = ExecOptions {
        invoker: Some(given.clone()),
        ..Default::default()
    };
    let r = app.run(req("hi"), opts).await.unwrap();
    assert_eq!(r.invoker, Some(given));
}

#[test]
fn detect_invoker_precedence() {
    use rhand_runtime::detect_invoker;
    let env = |pairs: &[(&str, &str)]| {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect::<BTreeMap<_, _>>()
    };
    let k = |e: &BTreeMap<String, String>, i, o| detect_invoker(e, i, o).kind;
    assert_eq!(k(&env(&[]), true, true), InvokerKind::Human);
    assert_eq!(k(&env(&[]), false, true), InvokerKind::Unknown);
    assert_eq!(
        k(&env(&[("CODEX_HOME", "/x")]), true, true),
        InvokerKind::Human,
        "config vars are not markers"
    );
    for name in ["MUSE_HOME", "MUSE_RELEASE_INFO", "GEMINI_API_KEY"] {
        assert_eq!(
            k(&env(&[(name, "configured")]), true, true),
            InvokerKind::Human
        );
    }
    for m in [
        "CLAUDECODE",
        "CLAUDE_CODE_ENTRYPOINT",
        "GEMINI_CLI",
        "CODEX_SANDBOX",
        "CODEX_THREAD_ID",
        "MUSE_SESSION_ID",
        "MUSE_THREAD_ID",
    ] {
        let i = detect_invoker(&env(&[(m, "1")]), true, true);
        assert_eq!(i.kind, InvokerKind::Agent, "{m}");
        assert_eq!(i.evidence, [format!("env {m} present")]);
        assert_eq!(k(&env(&[(m, "")]), false, false), InvokerKind::Agent, "{m}");
    }
    let nested = detect_invoker(&env(&[("RHAND_RUN_ID", "01PARENT")]), true, true);
    assert_eq!(
        (nested.kind, nested.evidence[0].as_str()),
        (InvokerKind::Agent, "parent rhand run 01PARENT")
    );
    assert_eq!(
        k(
            &env(&[("RHAND_INVOKER", "human"), ("CLAUDECODE", "1")]),
            false,
            false
        ),
        InvokerKind::Human
    );
    assert_eq!(
        k(&env(&[("RHAND_INVOKER", "agent")]), true, true),
        InvokerKind::Agent
    );
}

#[tokio::test]
async fn billing_conflict_warns_and_session_index_records_native_id() {
    struct SessParser;
    impl StreamParser for SessParser {
        fn on_stdout(&mut self, _l: &str) -> Vec<EventKind> {
            vec![EventKind::TurnCompleted {}]
        }
        fn finish(&mut self, _e: &ExitInfo) -> Outcome {
            let mut o = Outcome::failed(Failure::new(FailureClass::Unknown, "", "x"));
            (o.status, o.failure, o.native_session_id) =
                (Status::Succeeded, None, Some("sess-123".into()));
            o
        }
    }
    struct SessHarness(FakeHarness);
    impl Harness for SessHarness {
        fn manifest(&self) -> HarnessManifest {
            self.0.manifest()
        }
        fn command(&self, r: &RunRequest, c: &LaunchContext) -> Result<CommandSpec, RhandError> {
            self.0.command(r, c)
        }
        fn parser(&self, _r: &RunRequest) -> Box<dyn StreamParser> {
            Box::new(SessParser)
        }
    }
    let mut fh = FakeHarness::new("echo done");
    fh.billing_sensitive_env = vec!["METERED_KEY".into()];
    let tmp = tempfile::tempdir().unwrap();
    let mut reg = Registry::new();
    reg.register(Arc::new(SessHarness(fh)));
    let app = App::new(
        reg,
        Config::default(),
        RunStore::at(tmp.path().join("runs")),
    );
    let mut rq = req("hi");
    rq.env = BTreeMap::from([("METERED_KEY".into(), "sk".into())]);
    let r = app.run(rq, ExecOptions::default()).await.unwrap();
    assert_eq!(r.status, Status::Succeeded, "{r:?}");
    assert_eq!(
        r.evidence.as_deref(),
        Some("turn_completed@stdout.native:1")
    );
    assert!(
        r.warnings
            .iter()
            .any(|w| w.contains("billing-sensitive env present: METERED_KEY")),
        "{:?}",
        r.warnings
    );
    assert_eq!(
        app.store.session_index_path(),
        tmp.path().join("index/sessions.ndjson")
    );
    assert_eq!(app.store.lookup_session("sess-123"), Some(r.run_id.clone()));
    assert_eq!(app.store.lookup_session("sess-999"), None);
}

#[test]
fn events_reader_skips_and_counts_undecodable_lines() {
    let tmp = tempfile::tempdir().unwrap();
    let store = RunStore::at(tmp.path().join("runs"));
    let h = store.create(&req("a")).unwrap();
    h.append_event(&Event {
        seq: 1,
        ts: None,
        src: None,
        kind: EventKind::TurnCompleted {},
    })
    .unwrap();
    std::fs::OpenOptions::new()
        .append(true)
        .open(h.events_path())
        .and_then(|mut f| {
            std::io::Write::write_all(
                &mut f,
                b"{\"seq\":2,\"type\":\"from_the_future\"}\nnot json\n",
            )
        })
        .unwrap();
    h.append_event(&Event {
        seq: 3,
        ts: None,
        src: None,
        kind: EventKind::Notice { text: "n".into() },
    })
    .unwrap();
    let (evs, skipped) = h.events_counted(None).unwrap();
    assert_eq!(
        (evs.iter().map(|e| e.seq).collect::<Vec<_>>(), skipped),
        (vec![1, 3], 2)
    );
    assert_eq!(h.events(Some(1)).unwrap().len(), 1);
}

#[test]
fn self_binary_resolves_to_current_exe() {
    let m = HarnessManifest {
        id: "api".into(),
        display_name: "API".into(),
        default_binary: rhand_runtime::SELF_BINARY.into(),
        binary_env: "RHAND_HARDEN_TEST_NEVER_SET_BIN".into(),
        efforts: vec![],
        billing_sensitive_env: vec![],
        capabilities: Capabilities::default(),
        version_args: vec![],
    };
    assert_eq!(
        rhand_runtime::resolve_binary(&m).unwrap(),
        std::env::current_exe().unwrap()
    );
}

#[tokio::test]
async fn cancel_reaps_orphaned_child_group() {
    let tmp = tempfile::tempdir().unwrap();
    let store = RunStore::at(tmp.path().join("runs"));
    let h = store.create(&req("a")).unwrap();
    // A fake orphan: its own process group, ignores nothing; the "supervisor" pid is dead.
    let mut orphan = std::process::Command::new("sleep");
    std::os::unix::process::CommandExt::process_group(&mut orphan, 0);
    let mut orphan = orphan.arg("30").spawn().unwrap();
    let mut dead = std::process::Command::new("true").spawn().unwrap();
    let dead_pid = dead.id();
    dead.wait().unwrap();
    let mut st = h.state().unwrap();
    (st.state, st.pid, st.child_pid) = (Lifecycle::Running, Some(dead_pid), Some(orphan.id()));
    st.child_start = rhand_runtime::store::proc_start_time(orphan.id()); // Recorded identity is required
    h.write_state(&st).unwrap();
    let app = App::new(Registry::new(), Config::default(), store);
    let c = app.cancel(&h.run_id).unwrap();
    assert_eq!((c.outcome.as_str(), c.requested), ("orphan_reaped", true));
    let status = orphan.wait().unwrap();
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(status.signal(), Some(libc::SIGTERM));
    // The run settles (cancelled) instead of staying `unknown`.
    let r = h
        .result()
        .unwrap()
        .expect("orphan_reaped writes a synthesized result");
    assert_eq!(r.status, Status::Cancelled);
    let f = r.failure.unwrap();
    assert_eq!(f.class, FailureClass::Cancelled);
    assert!(f.message.contains("supervisor was gone"), "{}", f.message);
    assert!(r.evidence.is_none());
    assert_eq!(h.state().unwrap().state, Lifecycle::Settled);
    assert_eq!(app.cancel(&h.run_id).unwrap().outcome, "too_late");
}

#[tokio::test]
async fn store_prefix_list_and_unknown() {
    let tmp = tempfile::tempdir().unwrap();
    let store = RunStore::at(tmp.path().join("runs"));
    let a = store.create(&req("a")).unwrap();
    std::thread::sleep(Duration::from_millis(2));
    let b = store.create(&req("b")).unwrap();
    let ids: Vec<String> = store
        .list(0)
        .unwrap()
        .into_iter()
        .map(|s| s.run_id)
        .collect();
    assert_eq!(ids, [b.run_id.clone(), a.run_id.clone()], "newest first");
    assert_eq!(store.list(1).unwrap().len(), 1);
    assert_eq!(
        store.open(&a.run_id.to_lowercase()).unwrap().run_id,
        a.run_id
    );
    assert_eq!(store.open(&b.run_id[..20]).unwrap().run_id, b.run_id);
    let common: String = a
        .run_id
        .chars()
        .zip(b.run_id.chars())
        .take_while(|(x, y)| x == y)
        .map(|(x, _)| x)
        .collect();
    let err = store.open(&common).unwrap_err().to_string();
    assert!(
        err.contains("ambiguous") && err.contains(&a.run_id) && err.contains(&b.run_id),
        "{err}"
    );
    assert!(store.open("ZZZZZZ").is_err());

    // Running with a dead supervisor pid and no result => Unknown.
    let mut dead = std::process::Command::new("true").spawn().unwrap();
    let dead_pid = dead.id();
    dead.wait().unwrap();
    let mut st = a.state().unwrap();
    st.state = Lifecycle::Running;
    st.pid = Some(dead_pid);
    a.write_state(&st).unwrap();
    assert_eq!(a.state().unwrap().state, Lifecycle::Unknown);
}

#[tokio::test]
async fn sigterm_ignored_escalates_to_sigkill() {
    // Ignored dispositions survive exec, so both sh and sleep ignore SIGTERM.
    let (app, _t) = app(FakeHarness::new("trap '' TERM; sleep 30"));
    let mut rq = req("hi");
    rq.timeout_secs = Some(1);
    let t0 = Instant::now();
    let r = app.run(rq, ExecOptions::default()).await.unwrap();
    let el = t0.elapsed();
    assert_eq!(r.status, Status::TimedOut);
    assert_eq!(r.exit.signal, Some(libc::SIGKILL));
    assert!(
        el >= Duration::from_secs(3) && el < Duration::from_secs(8),
        "{el:?}"
    );
}

#[tokio::test]
async fn descendant_holding_pipes_does_not_hang_the_run() {
    let (app, _t) = app(FakeHarness::new("sleep 30 & echo 'OK bye'"));
    let t0 = Instant::now();
    let r = app.run(req("hi"), ExecOptions::default()).await.unwrap();
    assert_eq!(r.status, Status::Succeeded);
    assert!(t0.elapsed() < Duration::from_secs(6), "{:?}", t0.elapsed());
}
