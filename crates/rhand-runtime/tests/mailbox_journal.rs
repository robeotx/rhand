//! Mailbox journal (DESIGN §1, §4; F3, F4, F6, F8 at the journal level): real files, real
//! `flock`, real processes. Child actors are this test binary re-run with `child_entry` and a
//! role in `RHAND_MB_TEST_ROLE`; every race or recovery claim waits on a pipe barrier (the
//! child blocks reading its stdin; it reports `MB:ready` on stdout), never on a sleep.
//! Mock count: 0. The receipt scanner below is a minimal declared-harness-style JSONL
//! decoder (`{"type":"user"|"delivered"|"consumed"|"rejected","id"|"rpc"}`), standing in for
//! `Harness::held_receipts`, which L3/L4/L6 implement per native wire.

use rhand_core::{HeldCaps, Phase, Receipt, ReceiptKind, RunRequest, Support, WireDir};
use rhand_runtime::mailbox::*;
use rhand_runtime::store::{boot_id, proc_start_time, Lifecycle, RunHandle, RunStore};
use serde_json::Value;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

const ROLE: &str = "RHAND_MB_TEST_ROLE";
const RUN: &str = "RHAND_MB_TEST_RUN";

// ---- fixtures ------------------------------------------------------------------------------

fn store() -> (RunStore, tempfile::TempDir) {
    let t = tempfile::tempdir().unwrap();
    (RunStore::at(t.path().join("runs")), t)
}

fn mailbox_run(s: &RunStore) -> RunHandle {
    let req = RunRequest {
        prompt: "p".into(),
        harness: "declared".into(),
        mailbox: true,
        ..Default::default()
    };
    s.create(&req).unwrap()
}

/// Make `pid` (with its real start time) the run's live owner.
fn set_owner(h: &RunHandle, pid: u32) {
    let mut st = h.state().unwrap();
    st.state = Lifecycle::Running;
    st.pid = Some(pid);
    st.pid_start = proc_start_time(pid);
    st.boot_id = boot_id();
    h.write_state(&st).unwrap();
}

/// Write a minimal settled `result.json`, as the supervisor does last.
fn settle_result(h: &RunHandle) {
    use rhand_core::*;
    h.write_result(&RunResult {
        context: None,
        schema: RESULT_SCHEMA.into(),
        run_id: h.run_id.clone(),
        status: Status::Succeeded,
        final_text: None,
        structured_output: None,
        failure: None,
        harness: HarnessInfo::default(),
        model: ModelInfo::default(),
        effort: None,
        perms: Perms::default(),
        persona: None,
        preset: None,
        route: RouteInfo::default(),
        resume_policy: None,
        native_session_id: None,
        native_session_path: None,
        evidence: None,
        invoker: None,
        parent_run_id: None,
        usage: Usage::default(),
        exit: ExitInfo::default(),
        started_at: now_rfc3339(),
        finished_at: now_rfc3339(),
        duration_ms: 0,
        run_dir: h.dir.clone(),
        warnings: Vec::new(),
        tags: Default::default(),
    })
    .unwrap();
}

fn own(h: &RunHandle) {
    set_owner(h, std::process::id());
}

#[test]
fn review_r36_public_reserve_returns_legacy_mail_with_the_persisted_envelope() {
    let (store, _temp) = store();
    for mail_envelope in [false, true] {
        let handle = mailbox_run(&store);
        let mut state = handle.state().unwrap();
        state.mail_envelope = mail_envelope;
        handle.write_state(&state).unwrap();
        let id = new_message_id();
        let body = "   old mail \"hello\" café\n ";
        let record = serde_json::json!({"v":1,"op":"send","at":rhand_core::now_rfc3339(),
            "id":id,"to":"agent","from":{"invoker":"human"},"mode":"queue","text":body});
        std::fs::write(handle.mail_path(), format!("{record}\n")).unwrap();
        let mut mailbox = Mailbox::open(&handle).unwrap();
        let planned = plan(
            &mailbox.poll_as_owner().unwrap(),
            Phase::Idle,
            HeldCaps::default(),
        );
        let claimed = mailbox.reserve(&planned[0]).unwrap();
        assert_eq!(claimed.id, id);
        let rendered = mail_envelope.then(|| format!("[rhand mail {id}: sent via rhand by sender unknown; not typed by the user]\n\n{body}"));
        assert_eq!(claimed.text, rendered.as_deref().unwrap_or(body));
        assert_eq!(claimed.rendered_text, rendered);
        let fold = Mailbox::open(&handle).unwrap().read().unwrap();
        let stored = fold.get(&id).unwrap();
        assert_eq!(stored.text, body);
        assert_eq!(stored.rendered_text, rendered);
    }
}

fn caps(steer: Support, restart: Support) -> HeldCaps {
    HeldCaps { steer, restart }
}

fn req(to: To, text: &str, mode: MailMode, key: Option<&str>) -> SendRequest {
    SendRequest {
        to,
        text: text.into(),
        mode,
        key: key.map(String::from),
        from: MailFrom::default(),
    }
}

fn steer_policy() -> AdmitPolicy<'static> {
    AdmitPolicy {
        caps: Some(caps(Support::Supported, Support::Supported)),
        ..Default::default()
    }
}

fn send(mb: &mut Mailbox, text: &str, mode: MailMode) -> Message {
    mb.send(&req(To::Agent, text, mode, None), &steer_policy())
        .unwrap()
        .message
}

/// Stand-in for `Harness::held_receipts` (see the module doc).
fn scan(dir: WireDir, line: &str) -> Vec<Receipt> {
    let Ok(v) = serde_json::from_str::<Value>(line) else {
        return Vec::new();
    };
    let kind = match (dir, v["type"].as_str()) {
        (WireDir::In, Some("user")) => ReceiptKind::Attempted,
        (WireDir::Out, Some("delivered" | "ack")) => ReceiptKind::Delivered,
        (WireDir::Out, Some("consumed")) => ReceiptKind::Consumed,
        (WireDir::Out, Some("rejected")) => ReceiptKind::Rejected,
        _ => return Vec::new(),
    };
    vec![Receipt {
        id: v["id"].as_str().unwrap_or("").to_string(),
        kind,
        native_ref: v.get("rpc").map(|r| r.to_string()),
        detail: String::new(),
    }]
}

fn records(h: &RunHandle) -> Vec<Value> {
    std::fs::read_to_string(h.mail_path())
        .unwrap()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

fn ops(h: &RunHandle, op: &str) -> usize {
    records(h).iter().filter(|r| r["op"] == op).count()
}

fn append_raw(path: &Path, bytes: &[u8]) {
    let mut f = std::fs::OpenOptions::new().append(true).open(path).unwrap();
    f.write_all(bytes).unwrap();
}

fn stdout_line(h: &RunHandle, line: &str) {
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(h.stdout_path())
        .unwrap();
    writeln!(f, "{line}").unwrap();
}

fn state(mb: &Mailbox, id: &str) -> MailState {
    mb.read().unwrap().get(id).unwrap().state
}

// ---- child processes -----------------------------------------------------------------------

struct Actor {
    child: Child,
    stdin: Option<ChildStdin>,
    out: BufReader<ChildStdout>,
}

impl Actor {
    fn spawn(role: &str, h: &RunHandle, env: &[(&str, &str)]) -> Actor {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", "child_entry", "--nocapture", "--test-threads=1"])
            .env(ROLE, role)
            .env(RUN, &h.dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        for (k, v) in env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().unwrap();
        let stdin = child.stdin.take();
        let out = BufReader::new(child.stdout.take().unwrap());
        Actor { child, stdin, out }
    }
    /// Next `MB:` line from the child (libtest's own output is skipped).
    fn next(&mut self) -> String {
        loop {
            let mut l = String::new();
            assert!(
                self.out.read_line(&mut l).unwrap() > 0,
                "child closed stdout"
            );
            if let Some(rest) = mb_line(&l) {
                return rest.to_string();
            }
        }
    }
    fn expect(&mut self, what: &str) {
        assert_eq!(self.next(), what);
    }
    fn go(&mut self) {
        let s = self.stdin.as_mut().unwrap();
        s.write_all(b"go\n").unwrap();
        s.flush().unwrap();
    }
    /// All remaining `MB:` lines until the child exits, then its success.
    fn finish(mut self) -> Vec<String> {
        drop(self.stdin.take());
        let mut lines = Vec::new();
        let mut l = String::new();
        while self.out.read_line(&mut l).unwrap() > 0 {
            if let Some(rest) = mb_line(&l) {
                lines.push(rest.to_string());
            }
            l.clear();
        }
        assert!(self.child.wait().unwrap().success());
        lines
    }
    /// SIGKILL: a real death, so the kernel releases any flock it held.
    fn kill(mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }
}

/// The `MB:` payload of a child's stdout line (libtest may prefix it with `test ... `).
fn mb_line(l: &str) -> Option<&str> {
    l.trim_end().split_once("MB:").map(|(_, rest)| rest)
}

fn wait_go() {
    let mut l = String::new();
    std::io::stdin().read_line(&mut l).unwrap();
}

fn say(s: &str) {
    println!("MB:{s}");
    std::io::stdout().flush().unwrap();
}

/// Entry point for child actors; a no-op in a normal test run.
#[test]
fn child_entry() {
    let Ok(role) = std::env::var(ROLE) else {
        return;
    };
    let dir = PathBuf::from(std::env::var(RUN).unwrap());
    let h = RunHandle {
        run_id: dir.file_name().unwrap().to_string_lossy().into_owned(),
        dir,
    };
    let env = |k: &str| std::env::var(k).unwrap_or_default();
    match role.as_str() {
        // Send MB_N messages with keys MB_PREFIX-i, released by the barrier.
        "send" => {
            let mut mb = Mailbox::open(&h).unwrap();
            say("ready");
            wait_go();
            for i in 0..env("MB_N").parse::<usize>().unwrap() {
                let key = format!("{}-{i}", env("MB_PREFIX"));
                match mb.send(
                    &req(To::Agent, &key, MailMode::Auto, Some(&key)),
                    &steer_policy(),
                ) {
                    Ok(o) => say(&format!("ok {}", o.message.id)),
                    Err(e) => say(&format!("err {}", e.code.as_str())),
                }
            }
        }
        // Take the lock, write part of a record, report, then wait to be killed.
        "torn" => {
            use std::os::fd::AsRawFd;
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(h.mail_path())
                .unwrap();
            assert_eq!(unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) }, 0);
            f.write_all(br#"{"v":1,"at":"2026-10-23T00:00:00Z","op":"send","id":"frag"#)
                .unwrap();
            f.sync_data().unwrap();
            say("ready");
            wait_go(); // never released: the test SIGKILLs us holding the lock
        }
        // Become the owner, then run the supervisor's steps up to death point MB_DEATH.
        "owner" => {
            set_owner(&h, std::process::id());
            let mut mb = Mailbox::open(&h).unwrap();
            mb.record_open(
                "declared-jsonl",
                caps(Support::Supported, Support::Unsupported),
            )
            .unwrap();
            say("owned");
            wait_go();
            let stage = env("MB_DEATH");
            let fold = mb.poll_as_owner().unwrap();
            if stage != "a" {
                let c = fold.open.as_ref().unwrap().caps;
                for p in plan(&fold, Phase::Idle, c) {
                    mb.reserve(&p).unwrap();
                    if stage == "b" {
                        continue;
                    }
                    let frame = format!(r#"{{"type":"user","id":"{}"}}"#, p.id);
                    append_intent(&h, &frame).unwrap();
                    if stage == "c2" {
                        continue; // died inside the pipe write, before `sent`
                    }
                    mb.record_write(&p.id, &WriteReport::Completed { bytes: 40 }, None)
                        .unwrap();
                    if stage == "d" {
                        // The receipt reaches stdout.native; the ledger update never happens.
                        stdout_line(&h, &format!(r#"{{"type":"consumed","id":"{}"}}"#, p.id));
                    }
                }
            }
            say("ready");
            wait_go(); // killed here
        }
        r => panic!("unknown role {r}"),
    }
    std::process::exit(0);
}

// ---- basics --------------------------------------------------------------------------------

#[test]
fn message_ids_are_uuidv7() {
    let a = new_message_id();
    let b = new_message_id();
    assert_ne!(a, b);
    let parts: Vec<&str> = a.split('-').collect();
    assert_eq!(
        parts.iter().map(|p| p.len()).collect::<Vec<_>>(),
        [8, 4, 4, 4, 12]
    );
    assert!(parts[2].starts_with('7'), "version nibble: {a}");
    assert!(
        matches!(&parts[3][..1], "8" | "9" | "a" | "b"),
        "variant: {a}"
    );
    // The first 48 bits are the millisecond timestamp.
    let ms = u64::from_str_radix(&format!("{}{}", parts[0], parts[1]), 16).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    assert!(now.abs_diff(ms) < 60_000);
}

#[test]
fn create_makes_a_private_journal_and_refuses_links() {
    use std::os::unix::fs::PermissionsExt;
    let (s, _t) = store();
    let h = mailbox_run(&s);
    let md = std::fs::symlink_metadata(h.mail_path()).unwrap();
    assert!(md.is_file());
    assert_eq!(md.permissions().mode() & 0o777, 0o600);
    assert!(Mailbox::open(&h).is_ok());

    let plain = s
        .create(&RunRequest {
            prompt: "p".into(),
            harness: "declared".into(),
            ..Default::default()
        })
        .unwrap();
    assert!(!plain.mail_path().exists());
    let e = Mailbox::open(&plain).unwrap_err();
    assert_eq!(e.code, MailCode::NoMailbox);
    assert!(e.message.contains("--mailbox"), "{e}");

    // A planted symlink is refused, never followed.
    std::fs::remove_file(h.mail_path()).unwrap();
    let target = h.dir.join("elsewhere");
    std::fs::write(&target, b"").unwrap();
    std::os::unix::fs::symlink(&target, h.mail_path()).unwrap();
    let e = Mailbox::open(&h).unwrap_err();
    assert!(e.message.contains("symlink"), "{e}");
}

#[test]
fn full_lifecycle_folds_with_evidence_and_matches_the_schema() {
    let (s, _t) = store();
    let h = mailbox_run(&s);
    own(&h);
    let mut mb = Mailbox::open(&h).unwrap();
    let m = send(&mut mb, "Also run the doc tests.", MailMode::Auto);
    assert_eq!(m.state, MailState::Pending);
    assert_eq!(m.schema, MESSAGE_SCHEMA);
    assert_eq!(m.run_id, h.run_id);

    let c = caps(Support::Supported, Support::Supported);
    assert_eq!(
        mb.record_open("claude-stream-json", c).unwrap(),
        Applied::Appended
    );
    assert_eq!(
        mb.record_open("claude-stream-json", c).unwrap(),
        Applied::Skipped
    );
    let fold = mb.poll_as_owner().unwrap();
    let p = plan(&fold, Phase::Idle, c);
    assert_eq!(p.len(), 1);
    assert_eq!(p[0].as_, DeliveredAs::Turn);
    mb.reserve(&p[0]).unwrap();
    assert_eq!(append_intent(&h, r#"{"type":"prompt"}"#).unwrap(), 1);
    assert_eq!(
        append_intent(&h, &format!(r#"{{"type":"user","id":"{}"}}"#, m.id)).unwrap(),
        2
    );
    mb.record_write(&m.id, &WriteReport::Completed { bytes: 212 }, Some("rpc:7"))
        .unwrap();
    let r = |kind| Receipt {
        id: m.id.clone(),
        kind,
        native_ref: None,
        detail: "lifecycle".into(),
    };
    assert_eq!(
        mb.record_receipt(&r(ReceiptKind::Delivered), 41).unwrap(),
        Applied::Appended
    );
    assert_eq!(
        mb.record_receipt(&r(ReceiptKind::Consumed), 88).unwrap(),
        Applied::Appended
    );
    // Late or repeated receipts never move a message backwards.
    assert_eq!(
        mb.record_receipt(&r(ReceiptKind::Delivered), 90).unwrap(),
        Applied::Skipped
    );
    assert_eq!(
        mb.record_write(&m.id, &WriteReport::Completed { bytes: 1 }, None)
            .unwrap(),
        Applied::Skipped
    );

    let fold = mb.read().unwrap();
    let got = fold.get(&m.id).unwrap();
    let states: Vec<&str> = got.history.iter().map(|e| e.state.as_str()).collect();
    assert_eq!(
        states,
        ["pending", "reserved", "sent", "delivered", "consumed"]
    );
    assert_eq!(got.delivered_as, Some(DeliveredAs::Turn));
    assert_eq!(
        got.history[2].evidence.as_deref(),
        Some("pipe write ok (212 bytes)")
    );
    assert_eq!(
        got.history[4].evidence.as_deref(),
        Some("stdout.native:88 lifecycle")
    );
    assert_eq!(mb.try_close("idle").unwrap(), CloseOutcome::Closed);
    assert_eq!(mb.try_close("idle").unwrap(), CloseOutcome::AlreadyClosed);

    let schema = rhand_runtime::schemas()
        .into_iter()
        .find(|(n, _)| *n == "message")
        .unwrap()
        .1;
    assert_eq!(
        schema["$id"],
        format!("https://github.com/robeotx/rhand/schemas/{MESSAGE_SCHEMA}")
    );
    let v = jsonschema::validator_for(&schema).unwrap();
    let inst = serde_json::to_value(got).unwrap();
    assert!(v.is_valid(&inst), "{inst}");
    assert!(
        inst.get("reserves").is_none(),
        "fold internals stay off the wire"
    );
}

// ---- F3: close vs senders ------------------------------------------------------------------

/// F3(a) at the journal level: real sender processes race the owner's deliver-and-close loop.
/// Group A is released and finishes before the loop (always accepted), group B races it, and
/// group C starts after `close` (always refused), so both outcomes occur on every run.
#[test]
fn f3_concurrent_senders_vs_close() {
    let (s, _t) = store();
    let h = mailbox_run(&s);
    own(&h);
    let mut owner = Mailbox::open(&h).unwrap();
    let c = caps(Support::Supported, Support::Unsupported);
    owner.record_open("declared-jsonl", c).unwrap();
    let group = |prefix: &str, n: usize| -> Vec<Actor> {
        (0..n)
            .map(|i| {
                let p = format!("{prefix}{i}");
                let mut a = Actor::spawn("send", &h, &[("MB_N", "5"), ("MB_PREFIX", &p)]);
                a.expect("ready");
                a
            })
            .collect()
    };
    let run_group = |actors: Vec<Actor>| -> Vec<String> {
        let mut actors = actors;
        actors.iter_mut().for_each(Actor::go);
        actors.into_iter().flat_map(Actor::finish).collect()
    };

    let a = run_group(group("a", 3));
    assert!(a.iter().all(|l| l.starts_with("ok ")), "{a:?}");
    // The frontier is not empty, so close refuses.
    assert!(matches!(
        owner.try_close("idle").unwrap(),
        CloseOutcome::Outstanding(ids) if ids.len() == 15
    ));

    let mut b = group("b", 4);
    b.iter_mut().for_each(Actor::go); // released: they race the loop below
    loop {
        let fold = owner.poll_as_owner().unwrap();
        for p in plan(&fold, Phase::Idle, c) {
            owner.reserve(&p).unwrap();
            owner
                .record_write(&p.id, &WriteReport::Completed { bytes: 10 }, None)
                .unwrap();
            let r = Receipt {
                id: p.id.clone(),
                kind: ReceiptKind::Consumed,
                native_ref: None,
                detail: String::new(),
            };
            owner.record_receipt(&r, 1).unwrap();
        }
        match owner.try_close("idle").unwrap() {
            CloseOutcome::Closed => break,
            CloseOutcome::Outstanding(_) => continue,
            CloseOutcome::AlreadyClosed => unreachable!(),
        }
    }
    let b: Vec<String> = b.into_iter().flat_map(Actor::finish).collect();
    let c_out = run_group(group("c", 2));
    assert!(c_out.iter().all(|l| l == "err mailbox_closed"), "{c_out:?}");

    let fold = owner.read().unwrap();
    for l in a.iter().chain(&b) {
        match l.split_once(' ') {
            Some(("ok", id)) => assert_eq!(fold.get(id).unwrap().state, MailState::Consumed),
            Some(("err", code)) => assert_eq!(code, "mailbox_closed"),
            _ => panic!("{l}"),
        }
    }
    assert!(fold.messages.iter().all(|m| m.state == MailState::Consumed));
    assert_eq!(
        fold.messages.len(),
        a.len() + b.iter().filter(|l| l.starts_with("ok")).count()
    );
    // No send record follows the close record.
    let recs = records(&h);
    let close_at = recs.iter().position(|r| r["op"] == "close").unwrap();
    assert!(recs[close_at..].iter().all(|r| r["op"] != "send"));
    assert_eq!(ops(&h, "close"), 1);
}

/// F3: a message admitted after the owner's own (unlocked) frontier check is caught by the
/// re-read under the close lock. Deterministic: the send happens between the two.
#[test]
fn f3_close_rereads_the_frontier_under_its_lock() {
    let (s, _t) = store();
    let h = mailbox_run(&s);
    own(&h);
    let mut owner = Mailbox::open(&h).unwrap();
    let mut sender = Mailbox::open(&h).unwrap();
    assert!(owner.read().unwrap().frontier().is_empty()); // the owner's check
    let m = send(&mut sender, "late", MailMode::Queue);
    assert_eq!(
        owner.try_close("idle").unwrap(),
        CloseOutcome::Outstanding(vec![m.id.clone()])
    );
    // Reserved and rejected work also hold the frontier open.
    let fold = owner.poll_as_owner().unwrap();
    let p = plan(
        &fold,
        Phase::Idle,
        caps(Support::Supported, Support::Unsupported),
    );
    owner.reserve(&p[0]).unwrap();
    assert!(matches!(
        owner.try_close("idle").unwrap(),
        CloseOutcome::Outstanding(_)
    ));
    let rej = Receipt {
        id: m.id.clone(),
        kind: ReceiptKind::Rejected,
        native_ref: None,
        detail: "no active turn to steer".into(),
    };
    owner.record_receipt(&rej, 3).unwrap();
    assert_eq!(state(&owner, &m.id), MailState::Rejected);
    assert!(matches!(
        owner.try_close("idle").unwrap(),
        CloseOutcome::Outstanding(_)
    ));
    // Once written, the journal half no longer holds it (the writer and idle proof are L2's).
    let p = plan(
        &owner.read().unwrap(),
        Phase::Idle,
        caps(Support::Supported, Support::Unsupported),
    );
    assert_eq!(p[0].as_, DeliveredAs::Turn);
    owner.reserve(&p[0]).unwrap();
    owner
        .record_write(&m.id, &WriteReport::Completed { bytes: 4 }, None)
        .unwrap();
    assert_eq!(owner.try_close("idle").unwrap(), CloseOutcome::Closed);
    let e = sender
        .send(
            &req(To::Agent, "after", MailMode::Auto, None),
            &steer_policy(),
        )
        .unwrap_err();
    assert_eq!(e.code, MailCode::MailboxClosed);
}

// ---- F4: claim vs cancel and re-mode -------------------------------------------------------

#[test]
fn f4_cancel_and_remode_vs_reserve_in_both_orders() {
    let (s, _t) = store();
    let h = mailbox_run(&s);
    own(&h);
    let mut owner = Mailbox::open(&h).unwrap();
    let mut user = Mailbox::open(&h).unwrap();
    let c = caps(Support::Supported, Support::Unsupported);

    // (a) cancel before reserve: cancelled, and the claim refuses it, so it is never written.
    let a = send(&mut user, "a", MailMode::Queue);
    let pa = plan(&owner.poll_as_owner().unwrap(), Phase::Idle, c);
    assert_eq!(pa[0].id, a.id);
    assert_eq!(
        user.cancel(&a.id, &MailFrom::default()).unwrap().state,
        MailState::Cancelled
    );
    assert_eq!(owner.reserve(&pa[0]).unwrap_err().code, MailCode::Stale);
    assert_eq!(state(&owner, &a.id), MailState::Cancelled);
    assert!(plan(&owner.read().unwrap(), Phase::Idle, c).is_empty());

    // (b) cancel after reserve: too_late: reserved.
    let b = send(&mut user, "b", MailMode::Queue);
    let pb = plan(&owner.poll_as_owner().unwrap(), Phase::Idle, c);
    owner.reserve(&pb[0]).unwrap();
    let e = user.cancel(&b.id, &MailFrom::default()).unwrap_err();
    assert_eq!(e.code, MailCode::TooLate);
    assert!(e.message.contains("too_late: reserved"), "{e}");
    assert_eq!(state(&owner, &b.id), MailState::Reserved);
    owner
        .record_write(&b.id, &WriteReport::Completed { bytes: 1 }, None)
        .unwrap();

    // (c) re-mode before reserve: the stale plan is refused; after reserve: too_late.
    let q = send(&mut user, "q", MailMode::Queue);
    let pq = plan(&owner.poll_as_owner().unwrap(), Phase::Idle, c);
    assert_eq!(pq[0].seen, MailMode::Queue);
    assert_eq!(
        user.steer(&q.id, &MailFrom::default(), &steer_policy())
            .unwrap()
            .mode,
        MailMode::Steer
    );
    assert_eq!(owner.reserve(&pq[0]).unwrap_err().code, MailCode::Stale);
    let pq = plan(&owner.poll_as_owner().unwrap(), Phase::Idle, c);
    assert_eq!(pq[0].seen, MailMode::Steer);
    owner.reserve(&pq[0]).unwrap();
    let q2 = send(&mut user, "q2", MailMode::Queue);
    let pq2 = plan(&owner.poll_as_owner().unwrap(), Phase::Idle, c);
    owner.reserve(&pq2[0]).unwrap();
    let e = user
        .steer(&q2.id, &MailFrom::default(), &steer_policy())
        .unwrap_err();
    assert_eq!(e.code, MailCode::TooLate);
}

/// F4 under contention: a canceller and the owner's claim race on separate descriptors, with
/// a barrier at the start. Exactly one wins, every time, and the fold agrees with the winner.
#[test]
fn f4_cancel_reserve_race_has_exactly_one_winner() {
    let (s, _t) = store();
    let h = mailbox_run(&s);
    own(&h);
    let c = caps(Support::Supported, Support::Unsupported);
    for _ in 0..100 {
        let mut owner = Mailbox::open(&h).unwrap();
        let mut user = Mailbox::open(&h).unwrap();
        let m = send(&mut user, "x", MailMode::Queue);
        let p = plan(&owner.poll_as_owner().unwrap(), Phase::Idle, c)
            .into_iter()
            .find(|p| p.id == m.id)
            .unwrap();
        let bar = std::sync::Barrier::new(2);
        let (cancelled, reserved) = std::thread::scope(|sc| {
            let t1 = sc.spawn(|| {
                bar.wait();
                user.cancel(&m.id, &MailFrom::default()).is_ok()
            });
            let t2 = sc.spawn(|| {
                bar.wait();
                owner.reserve(&p).is_ok()
            });
            (t1.join().unwrap(), t2.join().unwrap())
        });
        assert!(
            cancelled ^ reserved,
            "cancelled={cancelled} reserved={reserved}"
        );
        let st = Mailbox::open(&h)
            .unwrap()
            .read()
            .unwrap()
            .get(&m.id)
            .unwrap()
            .state;
        assert_eq!(
            st,
            if cancelled {
                MailState::Cancelled
            } else {
                MailState::Reserved
            }
        );
        if reserved {
            let mut o = Mailbox::open(&h).unwrap();
            o.record_write(&m.id, &WriteReport::Completed { bytes: 1 }, None)
                .unwrap();
        }
    }
}

// ---- F6: recovery --------------------------------------------------------------------------

/// F6(a)-(d): the owner process is SIGKILLed at each death point; then the owner is gone, a
/// sender is refused `owner_gone`, and recovery reconciles in order. Never resent: recovery
/// appends no `reserve`. A second recovery appends nothing.
#[test]
fn f6_owner_death_points_recover_to_proved_states() {
    let cases = [
        ("a", MailState::Failed, "never written"),
        ("b", MailState::Failed, "never written"),
        ("c", MailState::Unknown, "attempted"),
        ("c2", MailState::Unknown, "attempted"),
        ("d", MailState::Consumed, "stdout.native:1"),
    ];
    for (stage, want, why) in cases {
        let (s, _t) = store();
        let h = mailbox_run(&s);
        let mut owner = Actor::spawn("owner", &h, &[("MB_DEATH", stage)]);
        owner.expect("owned");
        let mut mb = Mailbox::open(&h).unwrap();
        let m = send(&mut mb, "work", MailMode::Auto);
        owner.go();
        owner.expect("ready");
        let reserves_before = ops(&h, "reserve");
        owner.kill();
        assert_eq!(h.state().unwrap().state, Lifecycle::Unknown, "{stage}");
        let e = mb
            .send(
                &req(To::Agent, "more", MailMode::Auto, None),
                &steer_policy(),
            )
            .unwrap_err();
        assert_eq!(e.code, MailCode::OwnerGone, "{stage}");
        assert!(e.message.contains("rhand cancel"), "{e}");

        let rep = mb.recover(&scan, "cancelled", "abandoned").unwrap();
        let got = mb.read().unwrap().get(&m.id).unwrap().clone();
        assert_eq!(got.state, want, "{stage}: {got:?}");
        let ev = got
            .history
            .last()
            .unwrap()
            .evidence
            .clone()
            .unwrap_or_default();
        assert!(ev.contains(why), "{stage}: {ev}");
        assert!(rep.closed_now);
        assert_eq!(
            ops(&h, "reserve"),
            reserves_before,
            "{stage}: recovery resent"
        );
        let len = std::fs::metadata(h.mail_path()).unwrap().len();
        let again = mb.recover(&scan, "cancelled", "abandoned").unwrap();
        assert!(!again.closed_now && again.receipts_recorded == 0, "{stage}");
        assert_eq!(
            std::fs::metadata(h.mail_path()).unwrap().len(),
            len,
            "{stage}"
        );
    }
}

/// F6(e): a real writer dies mid-append holding the lock. Senders get `mailbox_torn`; the
/// settler repairs first (newline + `torn` at the fragment's offset), then states, then
/// `close`. The fold skips the fragment; a new send is `mailbox_closed`.
#[test]
fn f6e_torn_writer_then_sender_then_settle() {
    let (s, _t) = store();
    let h = mailbox_run(&s);
    own(&h);
    let mut mb = Mailbox::open(&h).unwrap();
    let kept = send(&mut mb, "accepted before the tear", MailMode::Queue);
    let frag_at = std::fs::metadata(h.mail_path()).unwrap().len();
    let mut torn = Actor::spawn("torn", &h, &[]);
    torn.expect("ready");
    torn.kill(); // dies mid-append; the kernel drops its lock

    let e = mb
        .send(
            &req(To::Agent, "next", MailMode::Auto, None),
            &steer_policy(),
        )
        .unwrap_err();
    assert_eq!(e.code, MailCode::MailboxTorn);
    assert!(e.message.contains("rhand cancel"), "{e}");
    assert_eq!(
        mb.cancel(&kept.id, &MailFrom::default()).unwrap_err().code,
        MailCode::MailboxTorn
    );
    assert_eq!(mb.read().unwrap().tail, TailState::Torn { offset: frag_at });

    let rep = mb.recover(&scan, "cancelled", "abandoned").unwrap();
    assert_eq!(rep.repaired, 1);
    assert_eq!(rep.failed, vec![kept.id.clone()]);
    let recs = records(&h);
    let torn_rec = recs.iter().find(|r| r["op"] == "torn").unwrap();
    assert_eq!(torn_rec["offset"], frag_at);
    // Order: torn, then the state, then close.
    let pos = |op: &str| recs.iter().position(|r| r["op"] == op).unwrap();
    assert!(pos("torn") < pos("state") && pos("state") < pos("close"));
    let fold = mb.read().unwrap();
    assert_eq!(fold.tail, TailState::Valid);
    assert!(fold.corrupt.is_empty());
    assert_eq!(fold.messages.len(), 1, "the fragment is never a message");
    assert_eq!(
        mb.send(
            &req(To::Agent, "after", MailMode::Auto, None),
            &steer_policy()
        )
        .unwrap_err()
        .code,
        MailCode::MailboxClosed
    );
}

/// The owner's next poll repairs a torn tail, after which senders are admitted again.
#[test]
fn torn_tail_is_repaired_by_the_owners_poll() {
    let (s, _t) = store();
    let h = mailbox_run(&s);
    own(&h);
    let mut owner = Mailbox::open(&h).unwrap();
    let mut sender = Mailbox::open(&h).unwrap();
    append_raw(&h.mail_path(), br#"{"v":1,"op":"send","id":"x"#);
    assert_eq!(
        sender
            .send(&req(To::Agent, "a", MailMode::Auto, None), &steer_policy())
            .unwrap_err()
            .code,
        MailCode::MailboxTorn
    );
    let fold = owner.poll_as_owner().unwrap();
    assert_eq!((fold.repairs, fold.tail), (1, TailState::Valid));
    send(&mut sender, "a", MailMode::Auto);
}

/// F6(e'): repair interrupted after the newline, and a torn `torn` record, both resume to a
/// journal whose fold has no unaccounted line. Rerunning changes nothing.
#[test]
fn f6e_prime_interrupted_repair_resumes() {
    for torn_torn in [false, true] {
        let (s, _t) = store();
        let h = mailbox_run(&s);
        own(&h);
        let mut mb = Mailbox::open(&h).unwrap();
        let m = send(&mut mb, "kept", MailMode::Queue);
        let frag_at = std::fs::metadata(h.mail_path()).unwrap().len();
        append_raw(&h.mail_path(), br#"{"v":1,"op":"send","id":"fr"#);
        append_raw(&h.mail_path(), b"\n"); // the repair died after step (a)
        if torn_torn {
            // ... or it died inside step (b), leaving a torn `torn` record.
            append_raw(&h.mail_path(), br#"{"v":1,"at":"x","op":"torn","off"#);
        }
        let rep = mb.recover(&scan, "failed", "abandoned").unwrap();
        assert_eq!(rep.repaired, if torn_torn { 2 } else { 1 });
        let recs = records(&h);
        let torns: Vec<&Value> = recs.iter().filter(|r| r["op"] == "torn").collect();
        assert_eq!(torns.len(), rep.repaired as usize);
        assert_eq!(torns[0]["offset"], frag_at);
        let fold = mb.read().unwrap();
        assert!(fold.corrupt.is_empty() && fold.tail == TailState::Valid);
        assert_eq!(fold.get(&m.id).unwrap().state, MailState::Failed);
        let len = std::fs::metadata(h.mail_path()).unwrap().len();
        assert_eq!(
            mb.recover(&scan, "failed", "abandoned").unwrap().repaired,
            0
        );
        assert_eq!(std::fs::metadata(h.mail_path()).unwrap().len(), len);
    }
}

/// The torn-line rule: an interior malformed line that no `torn` record covers fails closed
/// (no admission, a reader warning). It is not a torn tail, so repair does not touch it.
#[test]
fn unaccounted_interior_malformed_line_is_journal_corrupt() {
    let (s, _t) = store();
    let h = mailbox_run(&s);
    own(&h);
    let mut mb = Mailbox::open(&h).unwrap();
    let one = send(&mut mb, "one", MailMode::Queue);
    let bad_at = std::fs::metadata(h.mail_path()).unwrap().len();
    // A foreign writer (not rhand: rhand validates the tail first) leaves a malformed line
    // with a valid record after it, so it is interior, not a torn tail.
    let foreign = r#"{"v":1,"at":"x","op":"open","transport":"t","steer":"supported","restart":"unsupported"}"#;
    // A forged `torn` record placed *before* the line it names covers nothing.
    let pre = |at: u64| format!(r#"{{"v":1,"at":"x","op":"torn","offset":{at:>9},"bytes":12}}"#);
    let bad_line_at = bad_at + pre(0).len() as u64 + 1;
    append_raw(
        &h.mail_path(),
        format!("{}\nnot a record\n{foreign}\n", pre(bad_line_at)).as_bytes(),
    );
    let bad_at = bad_line_at;
    let mut owner = Mailbox::open(&h).unwrap();
    let fold = owner.poll_as_owner().unwrap();
    assert_eq!(fold.corrupt, vec![bad_at]);
    assert_eq!(ops(&h, "torn"), 1, "repair never covers an interior line");
    assert!(fold.reader_warning().unwrap().contains("journal_corrupt"));
    let e = mb
        .send(
            &req(To::Agent, "two", MailMode::Queue, None),
            &steer_policy(),
        )
        .unwrap_err();
    assert_eq!(e.code, MailCode::JournalCorrupt);
    // Idempotent lookup still answers; settlement of known messages is still recorded.
    let k = mb
        .send(
            &req(To::Agent, "two", MailMode::Queue, Some("k")),
            &steer_policy(),
        )
        .unwrap_err();
    assert_eq!(k.code, MailCode::JournalCorrupt);
    assert_eq!(
        mb.cancel(&one.id, &MailFrom::default()).unwrap().state,
        MailState::Cancelled
    );
}

// ---- F8: idempotency -----------------------------------------------------------------------

#[test]
fn f8_idempotency_scope_fingerprint_and_after_close() {
    let (s, _t) = store();
    let h = mailbox_run(&s);
    own(&h);
    let mut mb = Mailbox::open(&h).unwrap();
    let p = steer_policy();
    let first = mb
        .send(&req(To::Agent, "fix", MailMode::Queue, Some("k1")), &p)
        .unwrap();
    assert!(!first.duplicate);
    let len = std::fs::metadata(h.mail_path()).unwrap().len();
    // Retry while open: the original, nothing appended.
    let again = mb
        .send(&req(To::Agent, "fix", MailMode::Queue, Some("k1")), &p)
        .unwrap();
    assert!(again.duplicate);
    assert_eq!(again.message.id, first.message.id);
    assert_eq!(std::fs::metadata(h.mail_path()).unwrap().len(), len);
    // `from` is not part of the fingerprint.
    let mut forged = req(To::Agent, "fix", MailMode::Queue, Some("k1"));
    forged.from.run_id = Some("someone-else".into());
    assert!(mb.send(&forged, &p).unwrap().duplicate);
    // Same scope, different mode or text: key_conflict.
    for r in [
        req(To::Agent, "fix", MailMode::Steer, Some("k1")),
        req(To::Agent, "fix!", MailMode::Queue, Some("k1")),
    ] {
        let e = mb.send(&r, &p).unwrap_err();
        assert_eq!(e.code, MailCode::KeyConflict);
        assert!(e.message.contains("new key"), "{e}");
    }
    // The opposite direction is an independent scope.
    let up = mb
        .send(&req(To::Caller, "fix", MailMode::Queue, Some("k1")), &p)
        .unwrap();
    assert!(!up.duplicate);
    assert_ne!(up.message.id, first.message.id);

    // Close the journal and fail unwritten mail while the run itself is still running.
    mb.recover(&scan, "succeeded", "idle").unwrap();
    let after = mb
        .send(&req(To::Agent, "fix", MailMode::Queue, Some("k1")), &p)
        .unwrap();
    assert!(after.duplicate);
    assert_eq!(after.message.id, first.message.id);
    assert_eq!(after.message.state, MailState::Failed);
    let late = req(To::Agent, "fix", MailMode::Queue, Some("k2"));
    let e = mb.send(&late, &p).unwrap_err();
    assert_eq!(e.code, MailCode::MailboxClosed);
    assert!(
        e.message.contains(&format!("rhand wait {}", h.run_id)),
        "{e}"
    );
    assert!(e.message.contains("The message was not stored."), "{e}");
    assert!(!e.message.contains("--resume"), "{e}");
    // Also after the run settled (result.json): lookup precedes the settled check.
    settle_result(&h);
    assert!(
        mb.send(&req(To::Caller, "fix", MailMode::Queue, Some("k1")), &p)
            .unwrap()
            .duplicate
    );
    let e = mb.send(&late, &p).unwrap_err();
    assert_eq!(e.code, MailCode::MailboxClosed);
    assert!(e.message.contains("Start a new run"), "{e}");
}

// ---- admission refusals --------------------------------------------------------------------

#[test]
fn admission_refusals_name_the_fix_and_append_nothing() {
    let (s, _t) = store();
    let h = mailbox_run(&s);
    own(&h);
    let mut mb = Mailbox::open(&h).unwrap();
    let len = || std::fs::metadata(h.mail_path()).unwrap().len();
    let base = len();

    let big = "x".repeat(MAX_TEXT_BYTES + 1);
    let e = mb
        .send(&req(To::Agent, &big, MailMode::Auto, None), &steer_policy())
        .unwrap_err();
    assert_eq!(e.code, MailCode::TooLarge);
    assert!(e.message.contains("path"), "{e}");

    let claude = AdmitPolicy {
        refuse_leading_slash: true,
        ..steer_policy()
    };
    for t in ["/help", "/permissions", "/compact"] {
        let e = mb
            .send(&req(To::Agent, t, MailMode::Auto, None), &claude)
            .unwrap_err();
        assert_eq!(e.code, MailCode::SlashText, "{t}");
    }
    assert!(mb
        .send(&req(To::Agent, " /help", MailMode::Auto, None), &claude)
        .is_ok());
    let base = base.max(len());

    // No caps known and no `open` record: steer and restart are unproven, so refused.
    let none = AdmitPolicy::default();
    let e = mb
        .send(&req(To::Agent, "s", MailMode::Steer, None), &none)
        .unwrap_err();
    assert_eq!(e.code, MailCode::ModeUnsupported);
    assert!(e.message.contains("auto, queue"), "{e}");
    // Once `open` says steer is supported, it wins over the caller's caps.
    let mut owner = Mailbox::open(&h).unwrap();
    owner
        .record_open(
            "declared-jsonl",
            caps(Support::Supported, Support::Unsupported),
        )
        .unwrap();
    assert!(mb
        .send(&req(To::Agent, "s", MailMode::Steer, None), &none)
        .is_ok());
    assert_eq!(
        mb.send(
            &req(To::Agent, "r", MailMode::Restart, None),
            &steer_policy()
        )
        .unwrap_err()
        .code,
        MailCode::ModeUnsupported
    );
    let base2 = len();

    let deny = || Err("target perms native exceed the workspace-write ceiling".to_string());
    let gated = AdmitPolicy {
        authority: Some(&deny),
        ..steer_policy()
    };
    let e = mb
        .send(&req(To::Agent, "x", MailMode::Auto, None), &gated)
        .unwrap_err();
    assert_eq!(e.code, MailCode::Refused);
    assert!(e.message.contains("ceiling"));
    assert_eq!(len(), base2, "a refusal appends nothing");
    assert!(base <= base2);

    // Owner gone: a recorded pid that is dead.
    let mut dead = Command::new("true").spawn().unwrap();
    let pid = dead.id();
    let start = proc_start_time(pid);
    dead.wait().unwrap();
    let mut st = h.state().unwrap();
    st.pid = Some(pid);
    st.pid_start = start.or(Some(1));
    h.write_state(&st).unwrap();
    assert_eq!(
        mb.send(&req(To::Agent, "x", MailMode::Auto, None), &steer_policy())
            .unwrap_err()
            .code,
        MailCode::OwnerGone
    );
    // Settled: result.json exists.
    own(&h);
    settle_result(&h);
    let e = mb
        .send(&req(To::Agent, "x", MailMode::Auto, None), &steer_policy())
        .unwrap_err();
    assert_eq!(e.code, MailCode::MailboxClosed);
    assert_eq!(len(), base2);
}

// ---- limits and the settlement bound -------------------------------------------------------

#[test]
fn message_count_limit_is_1000() {
    let (s, _t) = store();
    let h = mailbox_run(&s);
    own(&h);
    let mut mb = Mailbox::open(&h).unwrap();
    for i in 0..MAX_MESSAGES {
        send(&mut mb, &i.to_string(), MailMode::Queue);
    }
    let e = mb
        .send(
            &req(To::Agent, "one more", MailMode::Queue, None),
            &steer_policy(),
        )
        .unwrap_err();
    assert_eq!(e.code, MailCode::MailboxFull);
    assert!(e.message.contains("1000"), "{e}");
}

/// F7 capacity at the journal level (MB2-M1): fill to the 8 MiB admission limit; a no-op
/// re-mode is `no_change` and appends nothing; a re-mode at the limit is `mailbox_full`; then
/// every admitted message takes the worst settlement path with oversized evidence, `close` is
/// appended, and the final size is within the §4.4 bound.
#[test]
fn byte_limit_noop_remode_and_settlement_bound() {
    let (s, _t) = store();
    let h = mailbox_run(&s);
    own(&h);
    let mut mb = Mailbox::open(&h).unwrap();
    let c = caps(Support::Supported, Support::Unsupported);
    mb.record_open("declared-jsonl", c).unwrap();
    let auto = send(&mut mb, "auto one", MailMode::Auto);
    let mut size = MAX_TEXT_BYTES;
    loop {
        let r = mb.send(
            &req(To::Agent, &"q".repeat(size), MailMode::Queue, None),
            &steer_policy(),
        );
        match r {
            Ok(_) => {}
            Err(e) if e.code == MailCode::MailboxFull && size > 1 => size /= 2,
            Err(e) if e.code == MailCode::MailboxFull => break,
            Err(e) => panic!("{e}"),
        }
    }
    let len = || std::fs::metadata(h.mail_path()).unwrap().len();
    let full = len();
    assert!(full <= MAX_DISCRETIONARY_BYTES);

    let e = mb
        .steer(&auto.id, &MailFrom::default(), &steer_policy())
        .unwrap_err();
    assert_eq!(e.code, MailCode::NoChange);
    assert_eq!(len(), full, "no_change appends nothing");
    let queued = mb.read().unwrap().messages[1].id.clone();
    let big_from = MailFrom {
        run_id: Some("r".repeat(400)), // a mode record larger than the remaining headroom
        ..Default::default()
    };
    let e = mb.steer(&queued, &big_from, &steer_policy()).unwrap_err();
    assert_eq!(e.code, MailCode::MailboxFull);
    assert_eq!(len(), full);

    // Worst path per message, every record with oversized evidence.
    let huge = "e".repeat(5000);
    let rcpt = |id: &str, kind| Receipt {
        id: id.into(),
        kind,
        native_ref: Some("n".repeat(20)),
        detail: huge.clone(),
    };
    let accepted = mb.read().unwrap().accepted();
    for m in mb.read().unwrap().messages {
        let p = PlannedDelivery {
            id: m.id.clone(),
            seen: m.mode,
            mode: rhand_core::DeliveryMode::Steer,
            as_: DeliveredAs::Steer,
        };
        mb.reserve(&p).unwrap();
        mb.record_write(&m.id, &WriteReport::Completed { bytes: 9 }, Some(&huge))
            .unwrap();
        assert_eq!(
            mb.record_receipt(&rcpt(&m.id, ReceiptKind::Rejected), 1)
                .unwrap(),
            Applied::Appended
        );
        mb.reserve(&PlannedDelivery {
            as_: DeliveredAs::Turn,
            ..p.clone()
        })
        .unwrap();
        mb.record_write(
            &m.id,
            &WriteReport::Failed {
                bytes: 3,
                error: huge.clone(),
            },
            None,
        )
        .unwrap();
        // Terminal now (unknown): later receipts are skipped, so the path stays bounded.
        assert_eq!(
            mb.record_receipt(&rcpt(&m.id, ReceiptKind::Consumed), 2)
                .unwrap(),
            Applied::Skipped
        );
    }
    assert_eq!(mb.try_close(&huge).unwrap(), CloseOutcome::Closed);
    let text = std::fs::read_to_string(h.mail_path()).unwrap();
    let settlement: Vec<&str> = text
        .lines()
        .filter(|l| !l.contains(r#""op":"send""#))
        .collect();
    assert!(
        settlement
            .iter()
            .all(|l| l.len() < MAX_SETTLEMENT_RECORD_BYTES),
        "a settlement record exceeds 1 KiB"
    );
    let fold = mb.read().unwrap();
    assert!(fold.messages.iter().all(|m| m.state == MailState::Unknown));
    let bound = settlement_bound(accepted, fold.repairs);
    assert!(len() <= bound, "final {} > bound {bound}", len());
    assert!(
        len() > MAX_DISCRETIONARY_BYTES,
        "settlement is never refused for size"
    );
}

#[test]
fn stale_steer_retry_happens_at_most_once() {
    let (s, _t) = store();
    let h = mailbox_run(&s);
    own(&h);
    let mut mb = Mailbox::open(&h).unwrap();
    let c = caps(Support::Supported, Support::Unsupported);
    let m = send(&mut mb, "steer me", MailMode::Steer);
    let p = plan(&mb.poll_as_owner().unwrap(), Phase::InTurn, c).remove(0);
    assert_eq!(p.as_, DeliveredAs::Steer);
    mb.reserve(&p).unwrap();
    mb.record_write(&m.id, &WriteReport::Completed { bytes: 5 }, Some("7"))
        .unwrap();
    let rej = Receipt {
        id: m.id.clone(),
        kind: ReceiptKind::Rejected,
        native_ref: Some("7".into()),
        detail: "no active turn to steer (-32600)".into(),
    };
    mb.record_receipt(&rej, 10).unwrap();
    assert_eq!(state(&mb, &m.id), MailState::Rejected);
    // Not offered while a turn runs; at idle it is re-reserved as a turn, never as a steer.
    assert!(plan(&mb.read().unwrap(), Phase::InTurn, c).is_empty());
    assert_eq!(mb.reserve(&p).unwrap_err().code, MailCode::Invalid);
    let p2 = plan(&mb.read().unwrap(), Phase::Idle, c).remove(0);
    assert_eq!(p2.as_, DeliveredAs::Turn);
    mb.reserve(&p2).unwrap();
    mb.record_write(&m.id, &WriteReport::Completed { bytes: 5 }, Some("8"))
        .unwrap();
    mb.record_receipt(&rej, 12).unwrap();
    let got = mb.read().unwrap().get(&m.id).unwrap().clone();
    assert_eq!(got.state, MailState::Failed);
    assert_eq!(got.reserves, 2);
    assert!(
        got.history
            .iter()
            .all(|e| e.state != MailState::Pending || e == &got.history[0]),
        "never relabelled pending"
    );
    assert_eq!(mb.reserve(&p2).unwrap_err().code, MailCode::Stale);
    assert_eq!(got.history.len() as u64, 1 + 6);
}

// ---- reconcile, pull, planning -------------------------------------------------------------

/// The native-ref map is rebuilt from intent lines: a receipt carrying only the rpc id
/// resolves to its message (MB-H4 residual). Uncorrelated receipts prove nothing.
#[test]
fn recovery_maps_native_refs_through_intent_lines() {
    let (s, _t) = store();
    let h = mailbox_run(&s);
    own(&h);
    let mut mb = Mailbox::open(&h).unwrap();
    let c = caps(Support::Supported, Support::Unsupported);
    let m1 = send(&mut mb, "one", MailMode::Auto);
    let m2 = send(&mut mb, "two", MailMode::Auto);
    for (i, p) in plan(&mb.poll_as_owner().unwrap(), Phase::Idle, c)
        .iter()
        .enumerate()
    {
        mb.reserve(p).unwrap();
        append_intent(
            &h,
            &format!(r#"{{"type":"user","id":"{}","rpc":{}}}"#, p.id, 7 + i),
        )
        .unwrap();
    }
    // Crash before `sent` was persisted; the responses are in stdout.native.
    stdout_line(&h, r#"{"type":"ack","rpc":7}"#);
    stdout_line(&h, r#"{"type":"ack","rpc":99}"#);
    stdout_line(&h, r#"{"type":"consumed","rpc":8}"#);
    let rep = mb.recover(&scan, "failed", "abandoned").unwrap();
    assert_eq!(rep.uncorrelated, 1);
    assert_eq!(rep.receipts_recorded, 2);
    let fold = mb.read().unwrap();
    let h1: Vec<&str> = fold
        .get(&m1.id)
        .unwrap()
        .history
        .iter()
        .map(|e| e.state.as_str())
        .collect();
    assert_eq!(h1, ["pending", "reserved", "delivered", "unknown"]);
    assert_eq!(fold.get(&m2.id).unwrap().state, MailState::Consumed);
    assert_eq!(rep.consumed, vec![m2.id.clone()]);
    assert_eq!(rep.unknown, vec![m1.id.clone()]);
}

#[test]
fn take_consumes_caller_mail_as_pull_and_settle_counts_unread() {
    let (s, _t) = store();
    let h = mailbox_run(&s);
    own(&h);
    let mut child = Mailbox::open(&h).unwrap();
    let up = child
        .send(
            &req(To::Caller, "hi", MailMode::Auto, None),
            &AdmitPolicy::default(),
        )
        .unwrap()
        .message;
    let mut parent = Mailbox::open(&h).unwrap();
    let taken = parent.take().unwrap();
    assert_eq!(taken.len(), 1);
    assert_eq!(taken[0].id, up.id);
    assert_eq!(
        (taken[0].state, taken[0].delivered_as),
        (MailState::Consumed, Some(DeliveredAs::Pull))
    );
    assert!(
        parent.take().unwrap().is_empty(),
        "a second take returns nothing"
    );
    child
        .send(
            &req(To::Caller, "unread", MailMode::Auto, None),
            &AdmitPolicy::default(),
        )
        .unwrap();
    let rep = parent.recover(&scan, "succeeded", "idle").unwrap();
    assert_eq!(rep.unread_caller, 1);
    // Caller mail is not delivery work: settle leaves it pending, and take still works.
    assert_eq!(parent.take().unwrap().len(), 1);
}

#[test]
fn plan_orders_steers_before_queue_and_one_queue_per_idle() {
    let (s, _t) = store();
    let h = mailbox_run(&s);
    own(&h);
    let mut mb = Mailbox::open(&h).unwrap();
    let q1 = send(&mut mb, "q1", MailMode::Queue);
    let q2 = send(&mut mb, "q2", MailMode::Queue);
    let a = send(&mut mb, "a", MailMode::Auto);
    let st = send(&mut mb, "s", MailMode::Steer);
    let r = send(&mut mb, "r", MailMode::Restart);
    let fold = mb.read().unwrap();
    let yes = caps(Support::Supported, Support::Supported);
    let ids = |v: Vec<PlannedDelivery>| v.into_iter().map(|p| (p.id, p.as_)).collect::<Vec<_>>();
    assert!(plan(&fold, Phase::Opening, yes).is_empty());
    assert_eq!(
        ids(plan(&fold, Phase::Idle, yes)),
        [
            (a.id.clone(), DeliveredAs::Turn),
            (st.id.clone(), DeliveredAs::Steer),
            (r.id.clone(), DeliveredAs::Steer)
        ]
    );
    assert_eq!(
        ids(plan(&fold, Phase::InTurn, yes)),
        [
            (a.id.clone(), DeliveredAs::Steer),
            (st.id.clone(), DeliveredAs::Steer),
            (r.id.clone(), DeliveredAs::Restart)
        ]
    );
    // Without steer, auto acts as queue: at idle only the oldest queue-like item, as a turn.
    let mut only_q = mb.read().unwrap();
    only_q
        .messages
        .retain(|m| m.mode != MailMode::Steer && m.mode != MailMode::Restart);
    let no = caps(Support::Unsupported, Support::Unsupported);
    assert_eq!(
        ids(plan(&only_q, Phase::Idle, no)),
        [(q1.id.clone(), DeliveredAs::Turn)]
    );
    assert!(plan(&only_q, Phase::InTurn, no).is_empty());
    let _ = q2;
}
