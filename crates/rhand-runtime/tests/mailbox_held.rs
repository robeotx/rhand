//! Mailbox L2 (supervisor held branch), DESIGN §3-§4, §10.1. Real, free: the vehicle is the
//! shipped declared transport (`rhand-generic` `[mailbox]`) over a real `sh` loop, real pipes,
//! real files and, for the death points, a real separate supervisor process that is
//! SIGKILLed. No mock. This proves rhand's own mechanics, never claude or codex semantics.
//!
//! Barriers are files the loop waits for (condition waits, never a timed sleep):
//! - `hold_got.<n>`: after reading frame n, wait for `go_got.<n>` before its receipt line;
//! - `hold_idle.<n>`: frame n's idle line waits (in a background job) for `go_idle.<n>`, and
//!   the loop keeps reading;
//! - `hold_read.<n>`: before reading frame n, wait for `go_read.<n>` (the child stops
//!   reading stdin, so the pipe fills).
//!
//! Every frame id the loop reads is appended to `seen` (observed input receipt).

use rhand_config::Config;
use rhand_core::*;
use rhand_runtime::app::MailWaitOutcome;
use rhand_runtime::mailbox::{MailCode, MailFrom, MailMode, MailState, SendRequest, To};
use rhand_runtime::{execute, App, DetachedPayload, ExecOptions, Message, RunHandle, RunStore};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const LOOP: &str = r#"D="$MB_DIR"; n=0
while IFS= read -r line; do
  n=$((n+1))
  id=$(printf '%s' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  printf '%s\n' "$id" >> "$D/seen"
  if [ -e "$D/hold_got.$n" ]; then while [ ! -e "$D/go_got.$n" ]; do sleep 0.01; done; fi
  printf '{"type":"got","id":"%s"}\n' "$id"
  printf '{"type":"text","t":"reply to %s"}\n' "$id"
  if [ -e "$D/hold_idle.$n" ]; then
    ( while [ ! -e "$D/go_idle.$n" ]; do sleep 0.01; done; printf '{"type":"idle"}\n' ) &
  else
    printf '{"type":"idle"}\n'
  fi
  m=$((n+1))
  if [ -e "$D/hold_read.$m" ]; then while [ ! -e "$D/go_read.$m" ]; do sleep 0.01; done; fi
done
wait"#;

const HARNESS: &str = "loop";

fn spec_json(dir: &Path, steer: bool) -> serde_json::Value {
    serde_json::json!({
        "bin": "sh",
        "args": ["-c", LOOP],
        "output": "jsonl",
        "prompt": "stdin",
        "text_pointer": "/t",
        "env": {"MB_DIR": dir.to_str().unwrap()},
        "mailbox": {
            "receipt_pointer": "/id",
            "idle_pointer": "/type",
            "idle_equals": "idle",
            "steer": steer,
        }
    })
}

fn app_for(store_root: &Path, spec: &serde_json::Value) -> App {
    let mut reg = Registry::new();
    reg.register(std::sync::Arc::new(
        rhand_generic::Generic::from_spec(HARNESS, spec).unwrap(),
    ));
    App::new(reg, Config::default(), RunStore::at(store_root))
}

struct Fx {
    _tmp: tempfile::TempDir,
    dir: PathBuf,
    store: PathBuf,
    spec: serde_json::Value,
    app: App,
}

fn fx(steer: bool) -> Fx {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("loop");
    std::fs::create_dir_all(&dir).unwrap();
    let store = tmp.path().join("runs");
    let spec = spec_json(&dir, steer);
    let app = app_for(&store, &spec);
    Fx {
        _tmp: tmp,
        dir,
        store,
        spec,
        app,
    }
}

impl Fx {
    fn touch(&self, name: &str) {
        std::fs::write(self.dir.join(name), b"").unwrap();
    }
    fn seen(&self) -> Vec<String> {
        std::fs::read_to_string(self.dir.join("seen"))
            .unwrap_or_default()
            .lines()
            .map(String::from)
            .collect()
    }
    fn create(&self, timeout: Option<u64>) -> RunHandle {
        let req = RunRequest {
            prompt: "hello".into(),
            harness: HARNESS.into(),
            mailbox: true,
            timeout_secs: timeout,
            ..Default::default()
        };
        self.app.prepare_detached(&req).unwrap()
    }
    /// The in-process supervisor (no signal handlers, no descendant sweep: tests share a
    /// process).
    fn supervise(&self, handle: &RunHandle) -> tokio::task::JoinHandle<RunResult> {
        let h = self.app.registry.get(HARNESS).unwrap();
        let handle = handle.clone();
        tokio::spawn(async move {
            let req = handle.request().unwrap();
            execute(h, &handle, &req, ExecOptions::default())
                .await
                .unwrap()
        })
    }
    fn send(&self, run: &str, text: &str, mode: MailMode) -> Message {
        self.app
            .send(run, &send_req(text, mode), None)
            .unwrap_or_else(|e| panic!("send {text:?}: {e}"))
            .message
    }
    fn msg(&self, run: &str, id: &str) -> Message {
        self.app
            .inbox(run)
            .unwrap()
            .messages
            .into_iter()
            .find(|m| m.id == id)
            .unwrap()
    }
    fn journal(&self, run: &RunHandle) -> Vec<serde_json::Value> {
        std::fs::read_to_string(run.mail_path())
            .unwrap()
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    }
}

fn send_req(text: &str, mode: MailMode) -> SendRequest {
    SendRequest {
        to: To::Agent,
        text: text.into(),
        mode,
        key: None,
        from: MailFrom::default(),
    }
}

/// Wait for a condition with a deadline (a guard against hangs, never the assertion).
async fn until(what: &str, secs: u64, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(secs);
    while !f() {
        assert!(Instant::now() < end, "timed out waiting for: {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn lines(p: &Path) -> Vec<String> {
    std::fs::read_to_string(p)
        .unwrap_or_default()
        .lines()
        .map(String::from)
        .collect()
}

fn history(m: &Message) -> Vec<MailState> {
    m.history.iter().map(|h| h.state).collect()
}

// ---------------------------------------------------------------------------------------
// F1: send before open -> pending -> reserved -> sent -> consumed (child's receipt line);
// the run settles only after the final idle marker, and `wait` returns after it.

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn f1_send_before_open_is_consumed_from_the_childs_receipt_and_settles_after_it() {
    let fx = fx(false);
    fx.touch("hold_idle.1");
    let run = fx.create(None);
    // Before the supervisor exists: the owner is `Accepted`, which admits.
    let m = fx.send(&run.run_id, "first", MailMode::Auto);
    assert_eq!(m.state, MailState::Pending);
    let sup = fx.supervise(&run);
    until("the prompt is read", 10, || fx.seen() == ["prompt"]).await;
    // Mid-turn on a steer=false harness: auto waits for the idle boundary.
    assert_eq!(fx.msg(&run.run_id, &m.id).state, MailState::Pending);
    assert!(run.result().unwrap().is_none());
    fx.touch("go_idle.1");
    let waited = fx
        .app
        .wait(&run.run_id, Some(Duration::from_secs(20)))
        .await
        .unwrap();
    let r = sup.await.unwrap();
    assert!(
        matches!(waited, rhand_runtime::WaitOutcome::Settled { .. }),
        "{waited:?}"
    );
    assert_eq!(r.status, Status::Succeeded, "{r:?}");
    assert_eq!(
        r.final_text.as_deref(),
        Some(format!("reply to {}", m.id).as_str())
    );
    assert_eq!(
        r.tags.get("rhand_mailbox").map(String::as_str),
        Some("declared")
    );
    let m = fx.msg(&run.run_id, &m.id);
    assert_eq!(
        history(&m),
        [
            MailState::Pending,
            MailState::Reserved,
            MailState::Sent,
            MailState::Consumed
        ]
    );
    // Consumed is cited from stdout.native (the child's receipt), never the intent log.
    let ev = m.history.last().unwrap().evidence.clone().unwrap();
    assert!(ev.contains("stdout.native:"), "{ev}");
    let stdout = lines(&run.stdout_path());
    let got = format!("{{\"type\":\"got\",\"id\":\"{}\"}}", m.id);
    let got_line = stdout.iter().position(|l| *l == got).unwrap() + 1;
    assert!(ev.contains(&format!("stdout.native:{got_line}")), "{ev}");
    // The intent log holds both frames, prompt first.
    let intents = lines(&run.stdin_native_path());
    assert_eq!(intents.len(), 2);
    assert!(intents[1].contains(&m.id));
    // `close` is the last journal record, after the message's terminal state.
    let j = fx.journal(&run);
    assert_eq!(j.last().unwrap()["op"], "close");
    assert_eq!(j.last().unwrap()["reason"], "idle");
    assert_eq!(fx.seen(), ["prompt", m.id.as_str()]);
    // After close: a new send is refused `mailbox_closed`.
    let e = fx
        .app
        .send(&run.run_id, &send_req("late", MailMode::Auto), None)
        .unwrap_err();
    assert_eq!(e.code, MailCode::MailboxClosed, "{e}");
}

// ---------------------------------------------------------------------------------------
// F2 (supervisor part): a queued item is received only after an idle line; a steer
// (steer = true) is received while the barrier holds the turn.

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn f2_queue_waits_for_the_idle_line_and_a_steer_enters_the_held_turn() {
    let fx = fx(true);
    fx.touch("hold_idle.1");
    fx.touch("hold_idle.2");
    let run = fx.create(None);
    let sup = fx.supervise(&run);
    until("the prompt is read", 10, || fx.seen() == ["prompt"]).await;
    let q = fx.send(&run.run_id, "queued", MailMode::Queue);
    let s = fx.send(&run.run_id, "steered", MailMode::Steer);
    until("the steer is received mid-turn", 10, || {
        fx.seen().len() == 2
    })
    .await;
    assert_eq!(
        fx.seen()[1],
        s.id,
        "the steer, not the queued item, entered the turn"
    );
    // No idle line yet: the queued item stays pending, never written.
    let idle = r#"{"type":"idle"}"#;
    assert!(!lines(&run.stdout_path()).iter().any(|l| l == idle));
    assert_eq!(fx.msg(&run.run_id, &q.id).state, MailState::Pending);
    fx.touch("go_idle.1");
    fx.touch("go_idle.2");
    let r = sup.await.unwrap();
    assert_eq!(r.status, Status::Succeeded, "{r:?}");
    assert_eq!(fx.seen(), ["prompt", s.id.as_str(), q.id.as_str()]);
    // The queued frame was written after the first idle line reached stdout.native.
    let out = lines(&run.stdout_path());
    let first_idle = out.iter().position(|l| l == idle).unwrap();
    let q_got = out.iter().position(|l| l.contains(&q.id)).unwrap();
    assert!(first_idle < q_got);
    for id in [&q.id, &s.id] {
        assert_eq!(fx.msg(&run.run_id, id).state, MailState::Consumed);
    }
    assert_eq!(
        fx.msg(&run.run_id, &q.id).delivered_as,
        Some(rhand_runtime::mailbox::DeliveredAs::Turn)
    );
}

// ---------------------------------------------------------------------------------------
// F3(b): the reserve-before-writer barrier (MB2-H1). With reads paused, A leaves at least
// one page free at 8 KiB. B writes partially even at 64 KiB. M stays reserved behind B.
// The previous turn's idle line must not close the run.

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn f3b_a_full_pipe_holds_the_close_until_m_is_received_and_a_new_idle_line_proves_it() {
    let fx = fx(true);
    fx.touch("hold_idle.1");
    fx.touch("hold_read.2");
    let run = fx.create(None);
    let sup = fx.supervise(&run);
    until("the prompt is read", 10, || fx.seen() == ["prompt"]).await;
    let big = "x".repeat(62 * 1024);
    let a = fx.send(&run.run_id, &big[..3 * 1024], MailMode::Steer);
    let b = fx.send(&run.run_id, &format!("{big}b"), MailMode::Steer);
    let m = fx.send(&run.run_id, "M", MailMode::Steer);
    // A written, B's write started and blocked, M claimed behind it.
    until("A sent, B in flight, M reserved", 10, || {
        fx.msg(&run.run_id, &a.id).state == MailState::Sent
            && lines(&run.stdin_native_path()).len() == 3
            && fx.msg(&run.run_id, &m.id).state == MailState::Reserved
    })
    .await;
    assert_eq!(fx.msg(&run.run_id, &b.id).state, MailState::Reserved);
    // The previous turn's idle line.
    fx.touch("go_idle.1");
    let idle = r#"{"type":"idle"}"#;
    until("the old idle line is persisted", 10, || {
        lines(&run.stdout_path()).iter().any(|l| l == idle)
    })
    .await;
    // Several mail polls pass (each 200 ms) with the frontier non-empty: still no close.
    let polls_before = std::time::Instant::now();
    until("three poll periods", 2, || {
        polls_before.elapsed() >= Duration::from_millis(650)
    })
    .await;
    assert!(!fx.journal(&run).iter().any(|r| r["op"] == "close"));
    assert_eq!(fx.msg(&run.run_id, &m.id).state, MailState::Reserved);
    assert!(
        run.result().unwrap().is_none(),
        "stdin is still open: the run did not settle"
    );
    // M has no intent line yet: the writer never started it.
    assert!(!std::fs::read_to_string(run.stdin_native_path())
        .unwrap()
        .contains(&format!("\"id\":\"{}\"", m.id)));
    fx.touch("go_read.2");
    let r = sup.await.unwrap();
    assert_eq!(r.status, Status::Succeeded, "{r:?}");
    assert_eq!(
        fx.seen(),
        ["prompt", a.id.as_str(), b.id.as_str(), m.id.as_str()]
    );
    let j = fx.journal(&run);
    let consumed_m = j
        .iter()
        .position(|r| r["op"] == "state" && r["id"] == m.id.as_str() && r["state"] == "consumed")
        .unwrap();
    let close = j.iter().position(|r| r["op"] == "close").unwrap();
    assert!(consumed_m < close);
    // The idle proof that closed is after M's receipt in stdout.native.
    let out = lines(&run.stdout_path());
    let m_got = out.iter().position(|l| l.contains(&m.id)).unwrap();
    assert!(out[m_got..].iter().any(|l| l == idle));
}

// ---------------------------------------------------------------------------------------
// F5: earlier success, then a failure. Turn 1 succeeds; turn 2 is cancelled (or times out)
// mid-turn. The run is not succeeded, final_text is not turn 1's, and accepted queued work
// still waiting settles failed (never written).

async fn f5_case(timeout: Option<u64>) -> (RunResult, Message, Message) {
    let fx = fx(false);
    fx.touch("hold_idle.1");
    fx.touch("hold_idle.2");
    let run = fx.create(timeout);
    let sup = fx.supervise(&run);
    until("the prompt is read", 10, || fx.seen() == ["prompt"]).await;
    let m1 = fx.send(&run.run_id, "one", MailMode::Queue);
    let m2 = fx.send(&run.run_id, "two", MailMode::Queue);
    fx.touch("go_idle.1");
    until("turn 2 (m1) is received", 10, || fx.seen().len() == 2).await;
    until("m1 consumed", 10, || {
        fx.msg(&run.run_id, &m1.id).state == MailState::Consumed
    })
    .await;
    if timeout.is_none() {
        assert!(fx.app.cancel(&run.run_id).unwrap().requested);
    }
    let r = sup.await.unwrap();
    (r, fx.msg(&run.run_id, &m1.id), fx.msg(&run.run_id, &m2.id))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn f5_cancel_after_an_earlier_success_is_not_success_and_waiting_mail_fails() {
    let (r, m1, m2) = f5_case(None).await;
    assert_eq!(r.status, Status::Cancelled, "{r:?}");
    assert_ne!(r.final_text.as_deref(), Some("reply to prompt"));
    assert_eq!(r.final_text, None, "turn 2 never proved idle");
    assert_eq!(m1.state, MailState::Consumed);
    assert_eq!(m2.state, MailState::Failed);
    assert!(
        m2.reason.as_deref().unwrap_or("").contains("never written")
            || m2
                .history
                .last()
                .unwrap()
                .evidence
                .as_deref()
                .unwrap_or("")
                .contains("never written")
    );
    assert!(r
        .warnings
        .iter()
        .any(|w| w.contains("failed (proved never delivered)")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn f5_timeout_after_an_earlier_success_is_not_success_and_waiting_mail_fails() {
    let (r, m1, m2) = f5_case(Some(3)).await;
    assert_eq!(r.status, Status::TimedOut, "{r:?}");
    assert_eq!(r.final_text, None);
    assert_eq!(m1.state, MailState::Consumed);
    assert_eq!(m2.state, MailState::Failed);
}

// ---------------------------------------------------------------------------------------
// F6: real SIGKILL of a separate supervisor process at each death point, then the abandoned
// settle, reached only once the existing group-death condition holds (App::wait).

/// The supervisor-process entry point: runs only when spawned by `spawn_supervisor`.
#[test]
fn zz_supervisor_process_entry() {
    let Ok(run_id) = std::env::var("MB_TEST_SUPERVISE") else {
        return;
    };
    let spec: serde_json::Value =
        serde_json::from_str(&std::env::var("MB_TEST_SPEC").unwrap()).unwrap();
    let app = app_for(Path::new(&std::env::var("MB_TEST_STORE").unwrap()), &spec);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let r = rt.block_on(app.supervise_with(&run_id, Some(DetachedPayload::default())));
    eprintln!("supervisor settled: {r:?}");
}

/// A detached supervisor: this test binary re-executed (own session), as `__supervise` is.
fn spawn_supervisor(fx: &Fx, run: &RunHandle) -> std::process::Child {
    use std::os::unix::process::CommandExt;
    let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
    cmd.args([
        "--exact",
        "zz_supervisor_process_entry",
        "--nocapture",
        "--test-threads=1",
    ])
    .env("MB_TEST_SUPERVISE", &run.run_id)
    .env("MB_TEST_SPEC", fx.spec.to_string())
    .env("MB_TEST_STORE", &fx.store)
    .stdin(std::process::Stdio::null())
    .stdout(std::process::Stdio::null())
    .stderr(std::process::Stdio::null());
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    cmd.spawn().unwrap()
}

fn sigkill(child: &mut std::process::Child) {
    unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGKILL) };
    child.wait().unwrap();
}

/// Settle through the existing path: `wait` settles an abandoned run only once its group is
/// dead (it reports StillRunning while the orphaned child lives).
async fn settle_dead(fx: &Fx, run: &RunHandle) -> RunResult {
    let end = Instant::now() + Duration::from_secs(20);
    loop {
        match fx
            .app
            .wait(&run.run_id, Some(Duration::ZERO))
            .await
            .unwrap()
        {
            rhand_runtime::WaitOutcome::Settled { result } => return result,
            rhand_runtime::WaitOutcome::StillRunning { .. } => {
                assert!(Instant::now() < end, "the run's group never died");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    }
}

fn evidence(m: &Message) -> String {
    m.history
        .last()
        .and_then(|h| h.evidence.clone())
        .unwrap_or_default()
}

/// F6(a) before dispatch -> failed never-written; (b) after `reserve`, before the intent
/// line -> failed; (c) after the write, before any receipt -> unknown. One run covers all
/// three: the child stops reading after the prompt, A fits the pipe, B's write blocks, M
/// sits reserved behind it, Q waits pending (queue).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn f6abc_supervisor_killed_with_claimed_and_unclaimed_mail() {
    let fx = fx(true);
    fx.touch("hold_idle.1");
    fx.touch("hold_read.2");
    let run = fx.create(None);
    let mut sup = spawn_supervisor(&fx, &run);
    until("the prompt is read", 15, || fx.seen() == ["prompt"]).await;
    let big = "y".repeat(62 * 1024);
    let a = fx.send(&run.run_id, &big[..3 * 1024], MailMode::Steer);
    let b = fx.send(&run.run_id, &format!("{big}b"), MailMode::Steer);
    let m = fx.send(&run.run_id, "M", MailMode::Steer);
    let q = fx.send(&run.run_id, "Q", MailMode::Queue);
    until("A sent, B in flight, M reserved", 15, || {
        fx.msg(&run.run_id, &a.id).state == MailState::Sent
            && lines(&run.stdin_native_path()).len() == 3
            && fx.msg(&run.run_id, &m.id).state == MailState::Reserved
    })
    .await;
    sigkill(&mut sup);
    // A sender now: the owner is gone.
    let e = fx
        .app
        .send(&run.run_id, &send_req("after death", MailMode::Auto), None)
        .unwrap_err();
    assert_eq!(e.code, MailCode::OwnerGone, "{e}");
    let r = settle_dead(&fx, &run).await;
    assert_eq!(r.status, Status::Failed);
    let (a, b, m, q) = (
        fx.msg(&run.run_id, &a.id),
        fx.msg(&run.run_id, &b.id),
        fx.msg(&run.run_id, &m.id),
        fx.msg(&run.run_id, &q.id),
    );
    // (c) written, no receipt.
    assert_eq!(a.state, MailState::Unknown, "{a:?}");
    // a write started (intent line), outcome lost with the supervisor.
    assert_eq!(b.state, MailState::Unknown, "{b:?}");
    // (b) reserved, never started: no intent line.
    assert_eq!(m.state, MailState::Failed, "{m:?}");
    assert!(evidence(&m).contains("never written"), "{}", evidence(&m));
    // (a) never claimed.
    assert_eq!(q.state, MailState::Failed);
    assert!(evidence(&q).contains("never written"));
    assert_eq!(fx.journal(&run).last().unwrap()["op"], "close");
    // Never resent: nothing but the prompt ever reached the child.
    assert_eq!(fx.seen(), ["prompt"]);
    assert!(
        r.warnings.iter().any(|w| w.contains("ended unknown")),
        "{:?}",
        r.warnings
    );
}

/// F6(c) on a frame the child has read but not acknowledged, and F6(d): the child's receipt
/// is in stdout.native but the ledger never recorded it -> consumed by reconciliation.
/// (d)'s receipt line is appended after the kill, byte for byte what the loop prints: the
/// window between persisting a stdout line and recording its receipt is inside one loop
/// iteration, so a real kill cannot be placed in it without a test hook.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn f6cd_written_then_killed_is_unknown_unless_stdout_native_holds_the_receipt() {
    for with_receipt in [false, true] {
        let fx = fx(false);
        fx.touch("hold_idle.1");
        fx.touch("hold_got.2");
        let run = fx.create(None);
        let mut sup = spawn_supervisor(&fx, &run);
        until("the prompt is read", 15, || fx.seen() == ["prompt"]).await;
        let m = fx.send(&run.run_id, "M", MailMode::Auto);
        fx.touch("go_idle.1");
        until("M written and read by the child", 15, || {
            fx.seen().len() == 2 && fx.msg(&run.run_id, &m.id).state == MailState::Sent
        })
        .await;
        sigkill(&mut sup);
        if with_receipt {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(run.stdout_path())
                .unwrap();
            writeln!(f, "{{\"type\":\"got\",\"id\":\"{}\"}}", m.id).unwrap();
        }
        let r = settle_dead(&fx, &run).await;
        assert_eq!(r.status, Status::Failed);
        let m = fx.msg(&run.run_id, &m.id);
        if with_receipt {
            assert_eq!(m.state, MailState::Consumed, "{m:?}");
            assert!(evidence(&m).contains("stdout.native:"));
        } else {
            assert_eq!(m.state, MailState::Unknown, "{m:?}");
        }
        assert_eq!(fx.seen().iter().filter(|s| **s == m.id).count(), 1);
    }
}

/// F6(e) a torn tail: a sender died mid-append (the fragment is written here, after the owner
/// is killed, so no live owner repairs it first). Senders get `mailbox_torn`; the abandoned
/// settle runs repair -> receipts -> states -> close. (e') the same with a repair interrupted
/// after its newline: one `torn` record, the same final states.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn f6e_torn_tail_recovery_in_order_and_interrupted_repair() {
    for interrupted in [false, true] {
        let fx = fx(false);
        fx.touch("hold_idle.1");
        fx.touch("hold_got.2");
        let run = fx.create(None);
        let mut sup = spawn_supervisor(&fx, &run);
        until("the prompt is read", 15, || fx.seen() == ["prompt"]).await;
        let m = fx.send(&run.run_id, "M", MailMode::Auto);
        let p = fx.send(&run.run_id, "P", MailMode::Queue);
        fx.touch("go_idle.1");
        until("M written", 15, || {
            fx.msg(&run.run_id, &m.id).state == MailState::Sent && fx.seen().len() == 2
        })
        .await;
        sigkill(&mut sup);
        let offset = std::fs::metadata(run.mail_path()).unwrap().len();
        let fragment = br#"{"v":1,"op":"send","at":"2026-10-23T00:00:00Z","id":"0192f3c4-dead"#;
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(run.mail_path())
                .unwrap();
            f.write_all(fragment).unwrap();
            if interrupted {
                f.write_all(b"\n").unwrap();
            }
        }
        if !interrupted {
            let e = fx
                .app
                .send(&run.run_id, &send_req("x", MailMode::Auto), None)
                .unwrap_err();
            assert_eq!(e.code, MailCode::MailboxTorn, "{e}");
        }
        let r = settle_dead(&fx, &run).await;
        assert_eq!(r.status, Status::Failed);
        let j = fx.journal(&run);
        let torn: Vec<_> = j.iter().filter(|r| r["op"] == "torn").collect();
        assert_eq!(torn.len(), 1, "{j:?}");
        assert_eq!(torn[0]["offset"], offset);
        // Order after the repair: receipt/remaining states, then close last.
        let t = j.iter().position(|r| r["op"] == "torn").unwrap();
        let states_after: Vec<_> = j[t..].iter().filter(|r| r["op"] == "state").collect();
        assert!(!states_after.is_empty());
        assert_eq!(j.last().unwrap()["op"], "close");
        let view = fx.app.inbox(&run.run_id).unwrap();
        assert_eq!(view.warning, None, "the fold skips the covered fragment");
        assert_eq!(view.messages.len(), 2);
        assert_eq!(fx.msg(&run.run_id, &m.id).state, MailState::Unknown);
        assert_eq!(fx.msg(&run.run_id, &p.id).state, MailState::Failed);
        let e = fx
            .app
            .send(&run.run_id, &send_req("y", MailMode::Auto), None)
            .unwrap_err();
        assert_eq!(e.code, MailCode::MailboxClosed, "{e}");
        assert_eq!(fx.seen(), ["prompt", m.id.as_str()]);
    }
}

// ---------------------------------------------------------------------------------------
// `wait --mail` and caller mail through the App surface (L5 builds F9 on it).

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wait_mail_reports_caller_mail_before_settle_and_take_consumes_it() {
    let fx = fx(false);
    fx.touch("hold_idle.1");
    let run = fx.create(None);
    let sup = fx.supervise(&run);
    until("the prompt is read", 10, || fx.seen() == ["prompt"]).await;
    let up = SendRequest {
        to: To::Caller,
        ..send_req("/not a slash refusal for caller mail", MailMode::Auto)
    };
    let sent = fx.app.send(&run.run_id, &up, None).unwrap().message;
    let ids = vec![run.run_id.clone()];
    match fx
        .app
        .wait_mail(&ids, Some(Duration::from_secs(5)))
        .await
        .unwrap()
    {
        MailWaitOutcome::Mail { run_id, messages } => {
            assert_eq!(run_id, run.run_id);
            assert_eq!(messages[0].id, sent.id);
        }
        o => panic!("{o:?}"),
    }
    let taken = fx.app.take_caller_mail(&run.run_id).unwrap();
    assert_eq!(taken.len(), 1);
    assert!(matches!(
        fx.app.wait_mail(&ids, Some(Duration::ZERO)).await.unwrap(),
        MailWaitOutcome::StillRunning { .. }
    ));
    fx.touch("go_idle.1");
    let r = sup.await.unwrap();
    assert_eq!(r.status, Status::Succeeded);
    assert!(matches!(
        fx.app.wait_mail(&ids, None).await.unwrap(),
        MailWaitOutcome::Settled { .. }
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unread_caller_mail_is_a_settle_warning() {
    let fx = fx(false);
    fx.touch("hold_idle.1");
    let run = fx.create(None);
    let sup = fx.supervise(&run);
    until("the prompt is read", 10, || fx.seen() == ["prompt"]).await;
    let up = SendRequest {
        to: To::Caller,
        ..send_req("question for the parent", MailMode::Auto)
    };
    fx.app.send(&run.run_id, &up, None).unwrap();
    fx.touch("go_idle.1");
    let r = sup.await.unwrap();
    assert_eq!(r.status, Status::Succeeded);
    assert!(
        r.warnings.iter().any(|w| w.contains("never read")),
        "{:?}",
        r.warnings
    );
}

// ---------------------------------------------------------------------------------------
// F3(c): the F3(b) state, then `rhand cancel`. The writer is stopped and joined after the
// kill ladder: a frame whose write had started ends `unknown`, one never started `failed`,
// and no frame reaches the child.

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn f3c_cancel_with_a_blocked_writer_joins_it_before_classifying() {
    let fx = fx(true);
    fx.touch("hold_idle.1");
    fx.touch("hold_read.2");
    let run = fx.create(None);
    let sup = fx.supervise(&run);
    until("the prompt is read", 10, || fx.seen() == ["prompt"]).await;
    let big = "z".repeat(62 * 1024);
    let a = fx.send(&run.run_id, &big[..3 * 1024], MailMode::Steer);
    let b = fx.send(&run.run_id, &format!("{big}b"), MailMode::Steer);
    let m = fx.send(&run.run_id, "M", MailMode::Steer);
    until("A sent, B in flight, M reserved", 10, || {
        fx.msg(&run.run_id, &a.id).state == MailState::Sent
            && lines(&run.stdin_native_path()).len() == 3
            && fx.msg(&run.run_id, &m.id).state == MailState::Reserved
    })
    .await;
    assert!(fx.app.cancel(&run.run_id).unwrap().requested);
    let r = sup.await.unwrap();
    assert_eq!(r.status, Status::Cancelled, "{r:?}");
    let (a, b, m) = (
        fx.msg(&run.run_id, &a.id),
        fx.msg(&run.run_id, &b.id),
        fx.msg(&run.run_id, &m.id),
    );
    assert_eq!(a.state, MailState::Unknown, "{a:?}");
    // B's write had started: the joined writer reports an error after N > 0 bytes.
    assert_eq!(b.state, MailState::Unknown, "{b:?}");
    assert!(evidence(&b).contains("partial write"), "{}", evidence(&b));
    // M was never started: no intent line, failed.
    assert_eq!(m.state, MailState::Failed, "{m:?}");
    assert_eq!(lines(&run.stdin_native_path()).len(), 3);
    assert_eq!(fx.journal(&run).last().unwrap()["op"], "close");
    assert_eq!(fx.seen(), ["prompt"]);
}
