//! Stale-answer regression (mailbox security review, 2026-10-23): after a claim invalidates
//! the idle proof, an earlier turn's answer must not reach the result at cancel or at a
//! nonzero exit, even when no further stdout arrives.
//!
//! Real and free: the real supervisor (`execute`), the shipped declared transport
//! (`rhand-generic` `[mailbox]`), a real `sh` child, real pipes and real files. No mock.
//!
//! The schedule needs an idle proof while a write is still outstanding (otherwise the idle
//! closes the mailbox and nothing more is claimed). The child reads the head of the prompt
//! frame (`dd`, 100 bytes) from the pipe, acknowledges the id it read there, answers `OLD`
//! and prints an idle line, and never drains the rest. The prompt is larger than the pipe, so
//! the writer stays blocked on it: the frontier is non-empty and the run does not close.
//! This is an early receipt, read from the frame's own bytes rather than presumed; a
//! conforming harness that streams its input can produce it.
//!
//! Barriers (condition waits, never a timed sleep as the assertion):
//! 1. `TurnCompleted` in events.ndjson: the supervisor emits it after `on_stdout` (and the
//!    pump it runs at the idle boundary) returned, so the proof was observed and nothing was
//!    claimed with it;
//! 2. only then is m2 sent; its `reserve` record in mail.ndjson proves a mail poll claimed it
//!    (no stdout in between: the child is parked on a file it waits for);
//! 3. then cancel, or the child is released to exit 3. No stdout follows either.

use rhand_config::Config;
use rhand_core::*;
use rhand_runtime::mailbox::{MailFrom, MailMode, SendRequest, To};
use rhand_runtime::{execute, App, ExecOptions, RunHandle, RunStore};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const CHILD: &str = r#"D="$MB_DIR"
head=$(dd bs=100 count=1 iflag=fullblock 2>/dev/null)
id=$(printf '%s' "$head" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
printf '%s\n' "$id" >> "$D/seen"
printf '{"type":"got","id":"%s"}\n' "$id"
printf '{"type":"text","t":"OLD"}\n'
printf '{"type":"idle"}\n'
while [ ! -e "$D/exit" ]; do sleep 0.01; done
exit "$(cat "$D/exit")""#;

const HARNESS: &str = "stale";

struct Fx {
    _tmp: tempfile::TempDir,
    dir: PathBuf,
    app: App,
}

fn fx() -> Fx {
    fx_with(false)
}

/// `stale`: register the declared harness wrapped in the constructed [`StaleHarness`].
fn fx_with(stale: bool) -> Fx {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("child");
    std::fs::create_dir_all(&dir).unwrap();
    let spec = serde_json::json!({
        "bin": "sh",
        "args": ["-c", CHILD],
        "output": "jsonl",
        "prompt": "stdin",
        "text_pointer": "/t",
        "env": {"MB_DIR": dir.to_str().unwrap()},
        "mailbox": {
            "receipt_pointer": "/id",
            "idle_pointer": "/type",
            "idle_equals": "idle",
            "steer": false,
        }
    });
    let generic = std::sync::Arc::new(rhand_generic::Generic::from_spec(HARNESS, &spec).unwrap());
    let mut reg = Registry::new();
    if stale {
        reg.register(std::sync::Arc::new(StaleHarness(generic)));
    } else {
        reg.register(generic);
    }
    let app = App::new(
        reg,
        Config::default(),
        RunStore::at(tmp.path().join("runs")),
    );
    Fx {
        _tmp: tmp,
        dir,
        app,
    }
}

/// Wait for a condition with a deadline (a guard against hangs, never the assertion).
async fn until(what: &str, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(20);
    while !f() {
        assert!(Instant::now() < end, "timed out waiting for: {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn journal(run: &RunHandle) -> Vec<serde_json::Value> {
    std::fs::read_to_string(run.mail_path())
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

fn stdout_lines(p: &Path) -> usize {
    std::fs::read_to_string(p)
        .unwrap_or_default()
        .lines()
        .count()
}

/// Drive the schedule up to "m2 claimed by a poll, no stdout since the proof". Returns the
/// run, the supervisor task and m2's id.
async fn old_answer_then_claim(fx: &Fx) -> (RunHandle, tokio::task::JoinHandle<RunResult>, String) {
    // Larger than a pipe (64 KiB): the writer stays blocked on the prompt frame.
    let req = RunRequest {
        prompt: "X".repeat(256 * 1024),
        harness: HARNESS.into(),
        mailbox: true,
        timeout_secs: Some(60),
        ..Default::default()
    };
    let run = fx.app.prepare_detached(&req).unwrap();
    let h = fx.app.registry.get(HARNESS).unwrap();
    let sup = {
        let run = run.clone();
        tokio::spawn(async move {
            let req = run.request().unwrap();
            execute(h, &run, &req, ExecOptions::default())
                .await
                .unwrap()
        })
    };
    // Barrier 1: the supervisor has processed the idle line (TurnCompleted is emitted after
    // on_stdout returned) while the prompt write is outstanding.
    until("the OLD turn proved idle in the supervisor", || {
        run.events(None)
            .unwrap_or_default()
            .iter()
            .any(|e| matches!(e.kind, EventKind::TurnCompleted {}))
    })
    .await;
    assert_eq!(
        std::fs::read_to_string(fx.dir.join("seen")).unwrap().trim(),
        "prompt",
        "the child acknowledged the id it read from the frame head"
    );
    assert!(
        !journal(&run).iter().any(|r| r["op"] == "close"),
        "the frontier (blocked prompt write) must keep the mailbox open"
    );
    let out_before = stdout_lines(&run.stdout_path());
    // Barrier 2: queue m2 only now, and wait for a poll to reserve it.
    let m2 = fx
        .app
        .send(
            &run.run_id,
            &SendRequest {
                to: To::Agent,
                text: "second".into(),
                mode: MailMode::Queue,
                key: None,
                from: MailFrom::default(),
            },
            None,
        )
        .unwrap()
        .message
        .id;
    until("a mail poll reserved m2", || {
        journal(&run)
            .iter()
            .any(|r| r["op"] == "reserve" && r["id"] == m2.as_str())
    })
    .await;
    assert_eq!(
        stdout_lines(&run.stdout_path()),
        out_before,
        "no stdout between the proof and the claim"
    );
    (run, sup, m2)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_after_a_poll_claim_does_not_expose_the_earlier_answer() {
    let fx = fx();
    let (run, sup, m2) = old_answer_then_claim(&fx).await;
    let out_before = stdout_lines(&run.stdout_path());
    assert!(fx.app.cancel(&run.run_id).unwrap().requested);
    let r = sup.await.unwrap();
    assert_eq!(
        stdout_lines(&run.stdout_path()),
        out_before,
        "no stdout after the claim"
    );
    assert_eq!(r.status, Status::Cancelled, "{r:?}");
    assert_eq!(
        r.final_text, None,
        "OLD belongs to the turn before the claim: {r:?}"
    );
    assert!(r.evidence.is_none(), "{r:?}");
    let j = journal(&run);
    assert!(j
        .iter()
        .any(|r| r["op"] == "state" && r["id"] == m2.as_str()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nonzero_exit_after_a_poll_claim_does_not_carry_the_earlier_answer() {
    let fx = fx();
    let (run, sup, _m2) = old_answer_then_claim(&fx).await;
    let out_before = stdout_lines(&run.stdout_path());
    // Barrier 3: release the child to exit 3 with no further stdout.
    std::fs::write(fx.dir.join("exit.tmp"), b"3").unwrap();
    std::fs::rename(fx.dir.join("exit.tmp"), fx.dir.join("exit")).unwrap();
    let r = sup.await.unwrap();
    assert_eq!(
        stdout_lines(&run.stdout_path()),
        out_before,
        "no stdout after the claim"
    );
    assert_eq!(r.status, Status::Failed, "{r:?}");
    assert_eq!(r.exit.code, Some(3), "{r:?}");
    assert_eq!(
        r.final_text, None,
        "OLD belongs to the turn before the claim: {r:?}"
    );
}

// ---------------------------------------------------------------------------------------
// Stale-answer guard regression (2026-10-23): the supervisor's guard on its own.
//
// CONSTRUCTED VEHICLE (justification): no real adapter keeps a stale answer any more (the
// declared adapter clears it on advance, codex was fixed for MBS-H1), so no real harness can
// show whether the SUPERVISOR still withholds an earlier turn's answer and success. That
// guard is a trust boundary and must hold on its own. `StaleHarness` is the real declared
// harness (real `sh` child, real pipes, real wire, real receipts and phase), with one
// deliberate defect in its held session: like the pre-fix adapters, it keeps the last
// proved turn's answer and terminal evidence after work advances, and `finish` reports that
// turn's success whatever happened since. Only the retention is constructed.

struct StaleHarness(std::sync::Arc<rhand_generic::Generic>);

impl Harness for StaleHarness {
    fn manifest(&self) -> HarnessManifest {
        self.0.manifest()
    }
    fn command(&self, r: &RunRequest, c: &LaunchContext) -> Result<CommandSpec, RhandError> {
        self.0.command(r, c)
    }
    fn parser(&self, r: &RunRequest) -> Box<dyn StreamParser> {
        self.0.parser(r)
    }
    fn billing_from_evidence(&self, e: &str, keys: &[String]) -> Option<Billing> {
        self.0.billing_from_evidence(e, keys)
    }
    fn sessions(&self) -> Option<Box<dyn SessionReader>> {
        self.0.sessions()
    }
    fn home(&self) -> Option<HarnessHome> {
        self.0.home()
    }
    fn ancestor_exclusion(&self, globs: &[String]) -> Option<AncestorExclusion> {
        self.0.ancestor_exclusion(globs)
    }
    fn held_caps(&self) -> Option<HeldCaps> {
        self.0.held_caps()
    }
    fn held_command(&self, r: &RunRequest, c: &LaunchContext) -> Result<CommandSpec, RhandError> {
        self.0.held_command(r, c)
    }
    fn held_session(
        &self,
        r: &RunRequest,
        c: &LaunchContext,
    ) -> Result<Box<dyn HeldSession>, RhandError> {
        Ok(Box::new(StaleSession {
            inner: self.0.held_session(r, c)?,
            text: None,
            kept_text: None,
            kept_evidence: None,
        }))
    }
    fn held_receipts(&self, d: WireDir, line: &str) -> Vec<Receipt> {
        self.0.held_receipts(d, line)
    }
}

/// The real declared session, plus the constructed defect: a sticky answer and evidence.
struct StaleSession {
    inner: Box<dyn HeldSession>,
    /// The latest assistant text seen.
    text: Option<String>,
    /// The answer and evidence of the last proved turn, never cleared (the defect).
    kept_text: Option<String>,
    kept_evidence: Option<String>,
}

impl HeldSession for StaleSession {
    fn open(&mut self) -> Step {
        self.inner.open()
    }
    fn on_stdout(&mut self, line: &str) -> Step {
        let step = self.inner.on_stdout(line);
        for e in &step.events {
            if let EventKind::AssistantText { text } = e {
                self.text = Some(text.clone());
            }
        }
        if self.inner.phase() == Phase::Idle {
            self.kept_text = self.text.clone();
            self.kept_evidence = self.inner.terminal_evidence();
        }
        step
    }
    fn deliver(&mut self, d: &Delivery) -> Result<Step, RhandError> {
        self.inner.deliver(d)
    }
    fn close(&mut self) -> Step {
        self.inner.close()
    }
    fn phase(&self) -> Phase {
        self.inner.phase()
    }
    fn finish(&mut self, exit: &ExitInfo) -> Outcome {
        let mut o = self.inner.finish(exit);
        if self.kept_evidence.is_some() {
            // The defect: an earlier turn's success stands for the whole run.
            o.status = Status::Succeeded;
            o.failure = None;
            o.final_text = self.kept_text.clone();
        }
        o
    }
    fn terminal_evidence(&self) -> Option<String> {
        self.kept_evidence.clone()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn constructed_stale_adapter_cancel_after_a_claim_is_cancelled_without_the_old_answer() {
    let fx = fx_with(true);
    let (run, sup, _m2) = old_answer_then_claim(&fx).await;
    let out_before = stdout_lines(&run.stdout_path());
    // Barrier 3: the runtime proof is invalidated (m2 reserved); the adapter still holds OLD
    // and its evidence. Kill now.
    assert!(fx.app.cancel(&run.run_id).unwrap().requested);
    let r = sup.await.unwrap();
    assert_eq!(stdout_lines(&run.stdout_path()), out_before);
    // The kill snapshot must see no current proof, so the adapter's sticky success cannot
    // turn a cancel into "the work was done before we were asked to stop".
    assert_eq!(r.status, Status::Cancelled, "{r:?}");
    assert_eq!(r.final_text, None, "{r:?}");
    assert!(r.evidence.is_none(), "{r:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn constructed_stale_adapter_clean_exit_after_a_claim_is_not_success() {
    let fx = fx_with(true);
    let (run, sup, _m2) = old_answer_then_claim(&fx).await;
    let out_before = stdout_lines(&run.stdout_path());
    // Barrier 3: the child exits 0 with no stdout after the claim; the adapter says success.
    std::fs::write(fx.dir.join("exit.tmp"), b"0").unwrap();
    std::fs::rename(fx.dir.join("exit.tmp"), fx.dir.join("exit")).unwrap();
    let r = sup.await.unwrap();
    assert_eq!(stdout_lines(&run.stdout_path()), out_before);
    assert_eq!(r.exit.code, Some(0), "{r:?}");
    // Settle must back success only with the current proof (none) and withhold the answer.
    assert_eq!(r.status, Status::Failed, "{r:?}");
    assert_eq!(
        r.failure.as_ref().map(|f| f.class),
        Some(FailureClass::ProtocolError),
        "{r:?}"
    );
    assert_eq!(r.final_text, None, "{r:?}");
    assert!(r.evidence.is_none(), "{r:?}");
}
