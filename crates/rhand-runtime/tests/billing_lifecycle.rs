//! Runtime honesty: billing settlement, cancel-after-success,
//! cancel_requested, orphan settlement, adapter panics, native_session_path,
//! timeout_secs=0. Real supervisor, `sh -c` / `cat <fixture>` as the harness.

use rhand_config::Config;
use rhand_core::*;
use rhand_runtime::{execute, App, ExecOptions, Lifecycle, RunStore};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Script harness: `sh -c <script>`. Lines: "TURN" -> TurnCompleted, "OK x" -> text,
/// "PANIC" -> parser panics. Optional billing evidence/cost/session id on finish.
#[derive(Clone, Default)]
struct H {
    script: String,
    evidence: Option<String>,
    maps_to: Option<Billing>,
    cost: Option<f64>,
    session: Option<String>,
    panic_in_command: bool,
    reader: bool,
}

impl Harness for H {
    fn manifest(&self) -> HarnessManifest {
        HarnessManifest {
            id: "fake".into(),
            display_name: "Fake".into(),
            default_binary: "sh".into(),
            binary_env: String::new(),
            efforts: vec![],
            billing_sensitive_env: vec![],
            capabilities: Capabilities::default(),
            version_args: vec![],
        }
    }
    fn command(&self, _req: &RunRequest, ctx: &LaunchContext) -> Result<CommandSpec, RhandError> {
        if self.panic_in_command {
            panic!("command exploded");
        }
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
        })
    }
    fn billing_from_evidence(&self, evidence: &str, _keys: &[String]) -> Option<Billing> {
        assert_eq!(Some(evidence), self.evidence.as_deref());
        self.maps_to
    }
    fn sessions(&self) -> Option<Box<dyn SessionReader>> {
        self.reader
            .then(|| Box::new(Reader) as Box<dyn SessionReader>)
    }
}

struct P {
    h: H,
    ok: Option<String>,
}

impl StreamParser for P {
    fn on_stdout(&mut self, line: &str) -> Vec<EventKind> {
        match line {
            "TURN" => vec![EventKind::TurnCompleted {}],
            "PANIC" => panic!("parser exploded on line"),
            l => {
                self.ok = l.strip_prefix("OK ").map(str::to_string);
                vec![EventKind::Notice { text: l.into() }]
            }
        }
    }
    fn finish(&mut self, _e: &ExitInfo) -> Outcome {
        let mut o = Outcome::failed(Failure::new(FailureClass::ProtocolError, "no OK", "stream"));
        if let Some(t) = self.ok.take() {
            (o.status, o.final_text, o.failure) = (Status::Succeeded, Some(t), None);
        }
        o.billing_evidence = self.h.evidence.clone();
        o.usage.cost_usd = self.h.cost;
        o.usage.cost_source = self.h.cost.map(|_| "native_reported".into());
        o.native_session_id = self.h.session.clone();
        o
    }
}

struct Reader;
impl SessionReader for Reader {
    fn list(&self, f: &SessionFilter) -> Result<Vec<SessionRef>, RhandError> {
        assert!(f.limit == 200 || f.limit == 0, "limit {}", f.limit);
        let s = |id: &str| SessionRef {
            harness: "fake".into(),
            native_session_id: id.into(),
            path: PathBuf::from(format!("/sessions/{id}.jsonl")),
            cwd: None,
            started_at: None,
            updated_at: None,
            title: None,
        };
        Ok(vec![s("other"), s("sess-7")])
    }
    fn read(&self, _s: &SessionRef) -> Result<Transcript, RhandError> {
        unreachable!()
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

fn route(billing: Billing) -> Route {
    Route {
        name: "r".into(),
        billing,
        ..Default::default()
    }
}

#[tokio::test]
async fn billing_evidence_only_subscription_marks_cost_not_billed() {
    let h = H {
        script: "echo 'OK hi'; echo TURN".into(),
        evidence: Some("apiKeySource: none".into()),
        maps_to: Some(Billing::Subscription),
        cost: Some(0.0088),
        ..Default::default()
    };
    let (app, _t) = app(h);
    let r = app.run(req(), ExecOptions::default()).await.unwrap();
    assert_eq!(r.status, Status::Succeeded, "{r:?}");
    assert_eq!(
        (r.route.effective_billing, r.route.billing_basis.as_str()),
        (Billing::Subscription, "evidence")
    );
    assert!(
        r.route.billing_note.contains("apiKeySource: none"),
        "{}",
        r.route.billing_note
    );
    assert_eq!(
        (r.usage.cost_usd, r.usage.cost_source.as_deref()),
        (Some(0.0088), Some("native_estimate_not_billed"))
    );
}

#[tokio::test]
async fn declared_billing_contradicted_by_evidence_is_kept_and_said_loudly() {
    let h = H {
        script: "echo 'OK hi'; echo TURN".into(),
        evidence: Some("apiKeySource: ANTHROPIC_API_KEY".into()),
        maps_to: Some(Billing::Payg),
        cost: Some(0.5),
        ..Default::default()
    };
    let (app, _t) = app(h);
    let mut rq = req();
    rq.route = Some(route(Billing::Subscription));
    let r = app.run(rq, ExecOptions::default()).await.unwrap();
    assert_eq!(
        (r.route.effective_billing, r.route.billing_basis.as_str()),
        (Billing::Subscription, "declared")
    );
    assert!(
        r.route.billing_note.contains("CONTRADICTION"),
        "{}",
        r.route.billing_note
    );
    assert!(
        r.warnings.iter().any(|w| w.contains("CONTRADICTION")),
        "{:?}",
        r.warnings
    );
}

#[tokio::test]
async fn no_declaration_no_evidence_is_unknown_with_a_teaching_note() {
    let h = H {
        script: "echo 'OK hi'; echo TURN".into(),
        cost: Some(0.1),
        ..Default::default()
    };
    let (app, _t) = app(h);
    let r = app.run(req(), ExecOptions::default()).await.unwrap();
    assert_eq!(
        (r.route.effective_billing, r.route.billing_basis.as_str()),
        (Billing::Unknown, "none")
    );
    assert!(
        r.route.billing_note.contains("--route"),
        "{}",
        r.route.billing_note
    );
    assert_eq!(
        r.usage.cost_source.as_deref(),
        Some("native_reported"),
        "unknown billing leaves the source alone"
    );
    // Declared payg + matching evidence.
    let h = H {
        script: "echo 'OK hi'; echo TURN".into(),
        evidence: Some("metered api key from X".into()),
        maps_to: Some(Billing::Payg),
        cost: Some(0.1),
        ..Default::default()
    };
    let (app, _t) = self::app(h);
    let mut rq = req();
    rq.route = Some(route(Billing::Payg));
    let r = app.run(rq, ExecOptions::default()).await.unwrap();
    assert_eq!(r.route.billing_basis, "declared+evidence");
    assert_eq!(r.usage.cost_source.as_deref(), Some("native_estimate"));
}

/// Real claude parser over the recorded success fixture, through the real supervisor.
#[tokio::test]
async fn claude_fixture_replay_settles_subscription_from_evidence() {
    struct Replay(PathBuf);
    impl Harness for Replay {
        fn manifest(&self) -> HarnessManifest {
            let mut m = rhand_claude::Claude.manifest();
            (m.default_binary, m.binary_env, m.version_args) =
                ("cat".into(), String::new(), vec![]);
            m
        }
        fn command(&self, _r: &RunRequest, ctx: &LaunchContext) -> Result<CommandSpec, RhandError> {
            Ok(CommandSpec {
                program: ctx.binary.clone(),
                args: vec![self.0.display().to_string()],
                ..Default::default()
            })
        }
        fn parser(&self, r: &RunRequest) -> Box<dyn StreamParser> {
            rhand_claude::Claude.parser(r)
        }
        fn billing_from_evidence(&self, e: &str, k: &[String]) -> Option<Billing> {
            rhand_claude::Claude.billing_from_evidence(e, k)
        }
    }
    let fx = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/claude/success.ndjson");
    let tmp = tempfile::tempdir().unwrap();
    let mut reg = Registry::new();
    reg.register(Arc::new(Replay(fx)));
    let app = App::new(
        reg,
        Config::default(),
        RunStore::at(tmp.path().join("runs")),
    );
    let mut rq = RunRequest {
        prompt: "hi".into(),
        harness: "claude".into(),
        ..Default::default()
    };
    // Undeclared route that strips the env which could redirect billing.
    rq.route = Some(Route {
        name: "strip".into(),
        env_unset: [
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "ANTHROPIC_BASE_URL",
            "CLAUDE_CODE_USE_BEDROCK",
            "CLAUDE_CODE_USE_VERTEX",
        ]
        .map(String::from)
        .to_vec(),
        ..Default::default()
    });
    let r = app.run(rq, ExecOptions::default()).await.unwrap();
    assert_eq!(r.status, Status::Succeeded, "{r:?}");
    assert_eq!(r.route.evidence.as_deref(), Some("apiKeySource: none"));
    assert_eq!(
        (r.route.effective_billing, r.route.billing_basis.as_str()),
        (Billing::Subscription, "evidence")
    );
    assert_eq!(
        r.usage.cost_source.as_deref(),
        Some("native_estimate_not_billed")
    );
}

async fn wait_for_event(store: &RunStore, run_id: &str, pred: impl Fn(&EventKind) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    let h = store.open(run_id).unwrap();
    while Instant::now() < deadline {
        if h.events(None)
            .unwrap_or_default()
            .iter()
            .any(|e| pred(&e.kind))
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    panic!("event never appeared");
}

#[tokio::test]
async fn cancel_after_turn_completed_settles_succeeded_with_warning() {
    let h = H {
        script: "echo 'OK done'; echo TURN; exec sleep 30".into(),
        ..Default::default()
    };
    let (app, _t) = app(h.clone());
    let handle = app.store.create(&req()).unwrap();
    let id = handle.run_id.clone();
    let task =
        tokio::spawn(
            async move { execute(Arc::new(h), &handle, &req(), ExecOptions::default()).await },
        );
    wait_for_event(&app.store, &id, |k| {
        matches!(k, EventKind::TurnCompleted {})
    })
    .await;
    assert_eq!(app.cancel(&id).unwrap().outcome, "signalled");
    let r = task.await.unwrap().unwrap();
    assert_eq!(r.status, Status::Succeeded, "{r:?}");
    assert!(r.failure.is_none());
    assert!(r.exit.cancelled);
    assert!(
        r.warnings
            .iter()
            .any(|w| w.contains("cancel requested after the turn completed")),
        "{:?}",
        r.warnings
    );
    assert!(app.status(&id).unwrap().cancel_requested);
}

#[tokio::test]
async fn cancel_before_turn_still_cancels() {
    let h = H {
        script: "echo started; exec sleep 30".into(),
        ..Default::default()
    };
    let (app, _t) = app(h.clone());
    let handle = app.store.create(&req()).unwrap();
    let id = handle.run_id.clone();
    let task =
        tokio::spawn(
            async move { execute(Arc::new(h), &handle, &req(), ExecOptions::default()).await },
        );
    wait_for_event(&app.store, &id, |k| matches!(k, EventKind::Notice { .. })).await;
    app.cancel(&id).unwrap();
    let r = task.await.unwrap().unwrap();
    assert_eq!(r.status, Status::Cancelled);
}

#[tokio::test]
async fn cancel_marks_state_cancel_requested_for_an_out_of_process_supervisor() {
    let tmp = tempfile::tempdir().unwrap();
    let store = RunStore::at(tmp.path().join("runs"));
    let h = store.create(&req()).unwrap();
    // A stand-in "supervisor" that survives SIGTERM, so the run stays unsettled.
    let mut sup = std::process::Command::new("sh")
        .args(["-c", "trap '' TERM; sleep 5"])
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(100));
    let mut st = h.state().unwrap();
    (st.state, st.pid) = (Lifecycle::Running, Some(sup.id()));
    // cancel signals only a pid whose start identity is recorded.
    st.pid_start = rhand_runtime::store::proc_start_time(sup.id());
    h.write_state(&st).unwrap();
    let app = App::new(Registry::new(), Config::default(), store);
    assert_eq!(app.cancel(&h.run_id).unwrap().outcome, "signalled");
    let s = app.status(&h.run_id).unwrap();
    assert_eq!((s.state, s.cancel_requested), (Lifecycle::Running, true));
    sup.kill().unwrap();
    sup.wait().unwrap();
}

#[tokio::test]
async fn parser_panic_settles_failed_protocol_error_and_kills_child() {
    let h = H {
        script: "echo PANIC; exec sleep 30".into(),
        ..Default::default()
    };
    let (app, _t) = app(h);
    let t0 = Instant::now();
    let r = app.run(req(), ExecOptions::default()).await.unwrap();
    assert!(
        t0.elapsed() < Duration::from_secs(10),
        "child was not killed"
    );
    assert_eq!(r.status, Status::Failed);
    let f = r.failure.unwrap();
    assert_eq!(f.class, FailureClass::ProtocolError);
    assert!(
        f.message.contains("adapter fake panicked: parser exploded"),
        "{}",
        f.message
    );
    assert_eq!(app.status(&r.run_id).unwrap().state, Lifecycle::Settled);
}

#[tokio::test]
async fn command_panic_settles_failed() {
    let h = H {
        panic_in_command: true,
        ..Default::default()
    };
    let (app, _t) = app(h);
    let r = app.run(req(), ExecOptions::default()).await.unwrap();
    let f = r.failure.unwrap();
    assert_eq!(
        (r.status, f.class),
        (Status::Failed, FailureClass::ProtocolError)
    );
    assert!(f.message.contains("command exploded"), "{}", f.message);
}

#[tokio::test]
async fn native_session_path_is_found_via_the_session_reader() {
    let h = H {
        script: "echo 'OK hi'; echo TURN".into(),
        session: Some("sess-7".into()),
        reader: true,
        ..Default::default()
    };
    let (app, _t) = app(h);
    let r = app.run(req(), ExecOptions::default()).await.unwrap();
    assert_eq!(
        r.native_session_path,
        Some(PathBuf::from("/sessions/sess-7.jsonl"))
    );
    let h = H {
        script: "echo 'OK hi'; echo TURN".into(),
        session: Some("nope".into()),
        reader: true,
        ..Default::default()
    };
    let (app, _t) = self::app(h);
    assert_eq!(
        app.run(req(), ExecOptions::default())
            .await
            .unwrap()
            .native_session_path,
        None
    );
}

#[tokio::test]
async fn timeout_zero_is_invalid_request() {
    let (app, _t) = app(H {
        script: "echo 'OK hi'; echo TURN".into(),
        ..Default::default()
    });
    let mut rq = req();
    rq.timeout_secs = Some(0);
    let r = app.run(rq, ExecOptions::default()).await.unwrap();
    let f = r.failure.unwrap();
    assert_eq!(
        (r.status, f.class),
        (Status::Failed, FailureClass::InvalidRequest)
    );
    assert!(f.message.contains("timeout_secs"), "{}", f.message);
}
