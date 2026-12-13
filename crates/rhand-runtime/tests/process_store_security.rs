//! Process, storage and redaction security, plus refusal on absent billing evidence.
//! Real supervisor, `sh` scripts as the harness. Tests that need a different process cwd or an RLIMIT re-run this
//! test binary as a child (`inner(..)`), so no global process state is mutated.

use rhand_config::Config;
use rhand_core::*;
use rhand_runtime::{App, ExecOptions, RunStore};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Script harness. Lines: "TURN" -> TurnCompleted, "OK x" -> AssistantText x +
/// final text x; anything else -> Notice (and is echoed into a warning).
#[derive(Clone, Default)]
struct H {
    script: String,
    bin: Option<String>,
    version_args: Vec<String>,
    env_unset: Vec<String>,
    billing_evidence: Support,
    context_secret: bool,
}

impl Harness for H {
    fn manifest(&self) -> HarnessManifest {
        HarnessManifest {
            id: "fake".into(),
            display_name: "Fake".into(),
            default_binary: self.bin.clone().unwrap_or_else(|| "sh".into()),
            binary_env: String::new(),
            efforts: vec![],
            billing_sensitive_env: vec![],
            capabilities: Capabilities {
                billing_evidence: self.billing_evidence,
                ..Default::default()
            },
            version_args: self.version_args.clone(),
        }
    }
    fn command(&self, _req: &RunRequest, ctx: &LaunchContext) -> Result<CommandSpec, RhandError> {
        let args = if self.script.is_empty() {
            vec![]
        } else {
            vec!["-c".into(), self.script.clone()]
        };
        let mut env_set = std::collections::BTreeMap::new();
        if self.context_secret {
            env_set.insert(
                "TEST_COMMAND_SECRET".into(),
                format!(
                    "command-secret-{}",
                    ctx.run_dir.file_name().unwrap().to_string_lossy()
                ),
            );
        }
        Ok(CommandSpec {
            program: ctx.binary.clone(),
            args,
            env_set,
            env_unset: self.env_unset.clone(),
            ..Default::default()
        })
    }
    fn parser(&self, _req: &RunRequest) -> Box<dyn StreamParser> {
        Box::new(P::default())
    }
}

#[derive(Default)]
struct P {
    ok: Option<String>,
    seen: Vec<String>,
}

impl StreamParser for P {
    fn on_stdout(&mut self, line: &str) -> Vec<EventKind> {
        match line {
            "TURN" => vec![EventKind::TurnCompleted {}],
            l => match l.strip_prefix("OK ") {
                Some(t) => {
                    self.ok = Some(t.to_string());
                    vec![EventKind::AssistantText {
                        text: t.to_string(),
                    }]
                }
                None => {
                    self.seen.push(l.to_string());
                    vec![EventKind::Notice {
                        text: l.to_string(),
                    }]
                }
            },
        }
    }
    fn finish(&mut self, _e: &ExitInfo) -> Outcome {
        let mut o = Outcome::failed(Failure::new(
            FailureClass::ProtocolError,
            format!("no OK; saw {:?}", self.seen),
            "stream",
        ));
        if let Some(t) = self.ok.take() {
            (o.status, o.final_text, o.failure) = (Status::Succeeded, Some(t), None);
        }
        o.warnings
            .extend(self.seen.iter().map(|s| format!("saw: {s}")));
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

fn mode(p: &Path) -> u32 {
    std::fs::metadata(p).unwrap().permissions().mode() & 0o777
}

/// Re-run this test binary for one `inner_*` test with extra env, cwd and an
/// optional pre-exec hook; assert it passed.
fn inner(name: &str, env: &[(&str, &str)], cwd: &Path, pre: Option<fn() -> std::io::Result<()>>) {
    use std::os::unix::process::CommandExt;
    let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", name, "--nocapture", "--test-threads=1"])
        .env("RHAND_TEST_INNER", name)
        .current_dir(cwd);
    for (k, v) in env {
        cmd.env(k, v);
    }
    if let Some(f) = pre {
        unsafe { cmd.pre_exec(f) };
    }
    let out = cmd.output().unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.status.success() && text.contains("1 passed"),
        "inner {name} failed:\n{text}"
    );
}

fn is_inner(name: &str) -> bool {
    std::env::var("RHAND_TEST_INNER").as_deref() == Ok(name)
}

fn write_exe(p: &Path, body: &str) {
    std::fs::write(p, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
}

// ---- relative executable resolves against rhand's cwd, not the request cwd ----

#[test]
fn relative_binary_resolves_against_rhand_cwd_not_request_cwd() {
    let rhand_cwd = tempfile::tempdir().unwrap();
    let req_cwd = tempfile::tempdir().unwrap();
    write_exe(&rhand_cwd.path().join("agent"), "echo 'OK good'; echo TURN");
    write_exe(
        &req_cwd.path().join("agent"),
        "echo 'OK planted'; echo TURN",
    );
    let want = std::fs::canonicalize(rhand_cwd.path().join("agent")).unwrap();
    inner(
        "inner_binary_cwd",
        &[
            ("TEST_REQ_CWD", req_cwd.path().to_str().unwrap()),
            ("TEST_WANT_BIN", want.to_str().unwrap()),
        ],
        rhand_cwd.path(),
        None,
    );
}

#[tokio::test]
async fn inner_binary_cwd() {
    if !is_inner("inner_binary_cwd") {
        return;
    }
    let (app, _t) = app(H {
        bin: Some("./agent".into()),
        ..Default::default()
    });
    let mut r = req();
    r.cwd = Some(PathBuf::from(std::env::var("TEST_REQ_CWD").unwrap()));
    let res = app.run(r, ExecOptions::default()).await.unwrap();
    assert_eq!(res.final_text.as_deref(), Some("good"), "{res:?}");
    let bin = res.harness.binary.clone().unwrap();
    assert!(bin.is_absolute(), "{bin:?}");
    assert_eq!(bin, PathBuf::from(std::env::var("TEST_WANT_BIN").unwrap()));
}

// ---- a raw-log write error fails the run --------------------------------

fn limit_fsize() -> std::io::Result<()> {
    unsafe {
        libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
        let lim = libc::rlimit {
            rlim_cur: 64 * 1024,
            rlim_max: 64 * 1024,
        };
        if libc::setrlimit(libc::RLIMIT_FSIZE, &lim) != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

#[test]
fn capture_write_error_fails_the_run() {
    let d = tempfile::tempdir().unwrap();
    inner("inner_capture_write", &[], d.path(), Some(limit_fsize));
}

#[tokio::test]
async fn inner_capture_write() {
    if !is_inner("inner_capture_write") {
        return;
    }
    // A 200 KB first line cannot be saved under a 64 KB file-size limit.
    let (app, _t) = app(h(
        "head -c 200000 /dev/zero | tr '\\0' a; echo; echo 'OK hi'; echo TURN",
    ));
    let res = app.run(req(), ExecOptions::default()).await.unwrap();
    let f = res.failure.as_ref().expect("capture failure");
    assert_eq!(
        (res.status, f.class),
        (Status::Failed, FailureClass::ProtocolError),
        "{res:?}"
    );
    assert!(
        f.message
            .starts_with("evidence capture failed: cannot write stdout.native"),
        "{}",
        f.message
    );
    assert_eq!(
        res.final_text, None,
        "lines after the failed write must not be parsed"
    );
}

// ---- exact-value scrubbing ----------------------------------------------

#[tokio::test]
async fn invoker_kind_survives_but_credential_evidence_is_filtered() {
    let (app, _t) = app(h("echo 'OK hi'; echo TURN"));
    let mut request = req();
    let value = "reqsecret-BBBB2222";
    request.env.insert("GITHUB_TOKEN".into(), value.into());
    request.env.insert("TEST_API_KEY".into(), "tiny".into());
    let opts = ExecOptions {
        invoker: Some(Invoker {
            kind: InvokerKind::Agent,
            evidence: vec![format!(
                "provided by caller {value} tiny Bearer ambient-test"
            )],
        }),
        ..Default::default()
    };
    let result = app.run(request, opts).await.unwrap();
    assert_eq!(result.status, Status::Succeeded);
    let stored: RunResult =
        serde_json::from_slice(&std::fs::read(result.run_dir.join("result.json")).unwrap())
            .unwrap();
    let state: rhand_runtime::RunState =
        serde_json::from_slice(&std::fs::read(result.run_dir.join("state.json")).unwrap()).unwrap();
    for invoker in [result.invoker, stored.invoker, state.invoker] {
        let invoker = invoker.unwrap();
        assert_eq!(invoker.kind, InvokerKind::Agent);
        assert!(invoker.evidence[0].contains("provided by caller"));
        assert!(!invoker.evidence[0].contains(value));
        assert!(!invoker.evidence[0].contains("tiny"));
        assert!(invoker.evidence[0].contains("Bearer <redacted>"));
    }
}

#[tokio::test]
async fn injected_secret_values_leave_no_copy_except_the_answer() {
    const ROUTE_SECRET: &str = "routesecret-AAAA1111";
    const REQ_SECRET: &str = "reqsecret-BBBB2222";
    let mut harness = h(
        "echo \"leak $TEST_ROUTE_TOKEN and $TEST_REQ_TOKEN\"; echo \"err $TEST_ROUTE_TOKEN $TEST_REQ_TOKEN\" >&2; \
         echo \"OK $TEST_ROUTE_TOKEN\"; echo TURN",
    );
    // A scripted adapter is necessary to emit a credential derived from the actual run context;
    // native CLIs do not expose that controllable CommandSpec seam.
    harness.context_secret = true;
    harness.script.push_str(
        "; echo \"dynamic $TEST_COMMAND_SECRET\"; echo \"dynamic $TEST_COMMAND_SECRET\" >&2",
    );
    let (app, _t) = app(harness);
    let mut r = req();
    let mut route = Route {
        name: "w5".into(),
        billing: Billing::Subscription,
        ..Default::default()
    };
    route
        .env_set
        .insert("TEST_ROUTE_TOKEN".into(), ROUTE_SECRET.into());
    r.route = Some(route);
    r.env.insert("TEST_REQ_TOKEN".into(), REQ_SECRET.into());
    r.env.insert("TEST_SHORT".into(), "short".into()); // < 8 bytes: not scrubbed
    let res = app.run(r, ExecOptions::default()).await.unwrap();
    assert_eq!(res.status, Status::Succeeded, "{res:?}");
    // Documented exception: the answer (final_text, AssistantText) is verbatim.
    assert_eq!(res.final_text.as_deref(), Some(ROUTE_SECRET));
    assert!(
        res.warnings
            .iter()
            .any(|w| w.contains("<redacted:TEST_ROUTE_TOKEN>")
                && w.contains("<redacted:TEST_REQ_TOKEN>")),
        "{:?}",
        res.warnings
    );
    assert!(
        res.exit.stderr_tail.contains("<redacted:TEST_REQ_TOKEN>"),
        "{}",
        res.exit.stderr_tail
    );
    for entry in std::fs::read_dir(&res.run_dir).unwrap() {
        let p = entry.unwrap().path();
        let mut text = std::fs::read_to_string(&p).unwrap();
        let name = p.file_name().unwrap().to_str().unwrap().to_string();
        if name == "result.json" {
            let mut v: serde_json::Value = serde_json::from_str(&text).unwrap();
            v.as_object_mut().unwrap().remove("final_text");
            text = v.to_string();
        }
        if name == "events.ndjson" {
            text = text
                .lines()
                .filter(|l| !l.contains("\"assistant_text\""))
                .collect::<Vec<_>>()
                .join("\n");
        }
        let command_secret = format!("command-secret-{}", res.run_id);
        for s in [ROUTE_SECRET, REQ_SECRET, command_secret.as_str()] {
            assert!(!text.contains(s), "{name} holds a copy of {s}:\n{text}");
        }
        if name == "stdout.native" {
            assert!(
                text.contains("leak <redacted:TEST_ROUTE_TOKEN> and <redacted:TEST_REQ_TOKEN>"),
                "{text}"
            );
        }
    }
}

// ---- version probe after billing validation, with the effective env -------

#[tokio::test]
async fn probe_runs_with_effective_env_and_not_before_billing_refusal() {
    std::env::set_var("TEST_AMBIENT_KEY", "present");
    let mut hh = h("echo 'OK hi'; echo TURN");
    hh.version_args = vec!["-c".into(), "echo ver:${TEST_AMBIENT_KEY-absent}".into()];
    let (app1, _t) = app(hh);
    let mut r = req();
    r.route = Some(Route {
        name: "strip".into(),
        env_unset: vec!["TEST_AMBIENT_KEY".into()],
        ..Default::default()
    });
    let res = app1.run(r, ExecOptions::default()).await.unwrap();
    assert_eq!(
        res.harness.version.as_deref(),
        Some("ver:absent"),
        "probe must see the route's unsets"
    );

    let probe_mark = tempfile::tempdir().unwrap();
    let mark = probe_mark.path().join("probed");
    let mut hh = h("echo 'OK hi'; echo TURN");
    hh.version_args = vec!["-c".into(), format!("touch {}", mark.display())];
    let (app2, _t2) = app(hh);
    let mut r = req();
    r.require_billing = Some(Billing::Subscription);
    r.route = Some(Route {
        name: "api".into(),
        billing: Billing::ApiCredits,
        ..Default::default()
    });
    let res = app2.run(r, ExecOptions::default()).await.unwrap();
    assert_eq!(res.failure.unwrap().class, FailureClass::BillingMismatch);
    assert!(
        !mark.exists(),
        "version probe ran before the billing refusal"
    );
}

// ---- the run's process group is reaped on normal exit ---------------------

fn running(pid: i32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|s| {
            s.rsplit_once(')')
                .map(|(_, r)| r.split_whitespace().next() != Some("Z"))
        })
        .unwrap_or(false)
}

#[tokio::test]
async fn leftover_group_member_is_reaped_after_normal_exit() {
    let d = tempfile::tempdir().unwrap();
    let pidf = d.path().join("bg");
    let (app, _t) = app(h(&format!(
        "sleep 60 >/dev/null 2>&1 & echo $! > {}; echo 'OK hi'; echo TURN",
        pidf.display()
    )));
    let t0 = std::time::Instant::now();
    let res = app.run(req(), ExecOptions::default()).await.unwrap();
    assert_eq!(res.status, Status::Succeeded, "{res:?}");
    assert!(t0.elapsed().as_secs() < 10);
    assert!(
        res.warnings
            .iter()
            .any(|w| w == "reaped 1 leftover processes from the run's process group"),
        "{:?}",
        res.warnings
    );
    let bg: i32 = std::fs::read_to_string(&pidf)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    for _ in 0..40 {
        if !running(bg) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    panic!("background sleep {bg} survived the run");
}

// ---- store privacy ---------------------------------------------------------

#[tokio::test]
async fn store_dirs_0700_files_0600_and_open_root_refused() {
    let (app1, t) = app(h("echo 'OK hi'; echo TURN"));
    let res = app1.run(req(), ExecOptions::default()).await.unwrap();
    assert_eq!(mode(&t.path().join("runs")), 0o700);
    assert_eq!(mode(&res.run_dir), 0o700);
    let mut n = 0;
    for e in std::fs::read_dir(&res.run_dir).unwrap() {
        let p = e.unwrap().path();
        assert_eq!(mode(&p), 0o600, "{}", p.display());
        n += 1;
    }
    assert!(
        n >= 5,
        "expected request/state/events/stdout/stderr/result files, got {n}"
    );

    let open = tempfile::tempdir().unwrap();
    std::fs::set_permissions(open.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
    let mut reg = Registry::new();
    reg.register(Arc::new(h("echo 'OK hi'; echo TURN")));
    let app2 = App::new(reg, Config::default(), RunStore::at(open.path()));
    let err = app2
        .run(req(), ExecOptions::default())
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("group/world-writable") && err.contains("chmod 700"),
        "{err}"
    );
}

// ---- process identity before any signal -------------------------------------

fn dead_pid() -> u32 {
    let mut c = std::process::Command::new("true").spawn().unwrap();
    let pid = c.id();
    c.wait().unwrap();
    pid
}

fn fake_running_run(
    app: &App,
    pid: u32,
    pid_start: Option<u64>,
    child: Option<(u32, Option<u64>)>,
) -> String {
    let h = app.store.create(&req()).unwrap();
    let mut st = h.state().unwrap();
    st.state = rhand_runtime::Lifecycle::Running;
    st.pid = Some(pid);
    st.pid_start = pid_start;
    st.child_pid = child.map(|c| c.0);
    st.child_start = child.and_then(|c| c.1);
    h.write_state(&st).unwrap();
    h.run_id
}

fn sleeper(own_group: bool) -> std::process::Child {
    use std::os::unix::process::CommandExt;
    let mut c = std::process::Command::new("sleep");
    c.arg("30");
    if own_group {
        c.process_group(0);
    }
    c.spawn().unwrap()
}

#[tokio::test]
async fn cancel_refuses_to_signal_a_reused_pid() {
    let (app, _t) = app(h(""));
    // Supervisor pid now names an unrelated process (wrong start time): never signalled.
    let mut other = sleeper(false);
    let id = fake_running_run(&app, other.id(), Some(1), None);
    let out = app.cancel(&id).unwrap();
    assert_ne!(out.outcome, "signalled", "{out:?}");
    assert!(
        other.try_wait().unwrap().is_none(),
        "unrelated process was signalled"
    );
    let _ = other.kill();

    // Orphan child pgid now names an unrelated group leader: identity_mismatch.
    let mut other = sleeper(true);
    let id = fake_running_run(&app, dead_pid(), None, Some((other.id(), Some(1))));
    let out = app.cancel(&id).unwrap();
    assert_eq!(
        (out.requested, out.outcome.as_str()),
        (false, "identity_mismatch")
    );
    assert!(
        other.try_wait().unwrap().is_none(),
        "unrelated group was signalled"
    );
    let _ = other.kill();
    let _ = other.wait();

    // Same group with the recorded start time: reaped as the run's orphan.
    let mut ours = sleeper(true);
    let start = rhand_runtime::store::proc_start_time(ours.id());
    assert!(start.is_some());
    let id = fake_running_run(&app, dead_pid(), None, Some((ours.id(), start)));
    let out = app.cancel(&id).unwrap();
    assert_eq!(out.outcome, "orphan_reaped", "{out:?}");
    assert!(ours.wait().unwrap().signal().is_some());
}

use std::os::unix::process::ExitStatusExt;

#[tokio::test]
async fn state_records_supervisor_and_child_start_times() {
    let (app, _t) = app(h("echo 'OK hi'; echo TURN"));
    let res = app.run(req(), ExecOptions::default()).await.unwrap();
    let st = app.store.open(&res.run_id).unwrap().state().unwrap();
    assert_eq!(
        st.pid_start,
        rhand_runtime::store::proc_start_time(std::process::id())
    );
    assert!(st.child_start.is_some(), "{st:?}");
}

// ---- require_billing: absent evidence is a refusal ------------------------------

#[tokio::test]
async fn require_billing_refuses_harness_without_evidence_and_without_declaring_route() {
    let d = tempfile::tempdir().unwrap();
    let (app, _t) = app(h(&format!(
        "touch {}/spawned; echo 'OK hi'; echo TURN",
        d.path().display()
    )));
    let mut r = req();
    r.require_billing = Some(Billing::Subscription);
    let res = app.run(r, ExecOptions::default()).await.unwrap();
    let f = res.failure.as_ref().unwrap();
    assert_eq!(
        (res.status, f.class),
        (Status::Failed, FailureClass::BillingMismatch),
        "{res:?}"
    );
    assert!(f.message.contains("no billing evidence"), "{}", f.message);
    assert!(
        !d.path().join("spawned").exists(),
        "must refuse before spawn"
    );
}

#[tokio::test]
async fn require_billing_with_unknown_effective_billing_fails() {
    let mut hh = h("echo 'OK hi'; echo TURN");
    hh.billing_evidence = Support::Supported; // capable, but this run yields none
    let (app, _t) = app(hh);
    let mut r = req();
    r.require_billing = Some(Billing::Subscription);
    let res = app.run(r, ExecOptions::default()).await.unwrap();
    let f = res.failure.as_ref().unwrap();
    assert_eq!(
        (res.status, f.class),
        (Status::Failed, FailureClass::BillingMismatch),
        "{res:?}"
    );
    assert!(
        f.message.contains("could not establish billing"),
        "{}",
        f.message
    );
    assert_eq!(res.final_text.as_deref(), Some("hi"), "output kept");
}

// ---- env_unset_applied visibility ---------------------------------------------------

#[tokio::test]
async fn env_unset_applied_lists_adapter_unsets_that_were_present() {
    std::env::set_var("TEST_ADAPTER_PRESENT", "1");
    let mut hh = h("echo \"OK ${TEST_ADAPTER_PRESENT-gone}\"; echo TURN");
    hh.env_unset = vec!["TEST_ADAPTER_PRESENT".into(), "TEST_ADAPTER_ABSENT".into()];
    let (app, _t) = app(hh);
    let res = app.run(req(), ExecOptions::default()).await.unwrap();
    assert_eq!(res.final_text.as_deref(), Some("gone"));
    assert_eq!(
        res.route.env_unset_applied,
        vec!["TEST_ADAPTER_PRESENT".to_string()]
    );
}
