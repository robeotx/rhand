//! Native replay of the held codex driver (`codex app-server`, mailbox DESIGN §10.2) over the
//! lossless wire captures in fixtures/codex/app-server-*.wire.jsonl (provenance in the README).
//! Every fixture record is real native output; records marked "constructed" in a test are
//! hand-built in the native shape (schema of codex 0.163.0) and say why.

use rhand_codex::app_server::*;
use rhand_codex::Codex;
use rhand_core::*;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::path::PathBuf;

struct Rec {
    d: String,
    r: Value,
}

fn load(name: &str) -> Vec<Rec> {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/codex")
        .join(name);
    std::fs::read_to_string(&p)
        .unwrap_or_else(|e| panic!("{}: {e}", p.display()))
        .lines()
        .map(|l| {
            let v: Value = serde_json::from_str(l).unwrap();
            Rec {
                d: v["d"].as_str().unwrap().to_string(),
                r: v["r"].clone(),
            }
        })
        .collect()
}

fn line(v: &Value) -> String {
    serde_json::to_string(v).unwrap()
}

/// The probe's frames vs rhand's: same method, id and params, except the fields the probe set
/// differently on purpose (`ephemeral: true` there, `false` in rhand) and the client identity.
fn assert_frame_matches(mine: &str, recorded: &Value, at: usize) {
    let mine: Value = serde_json::from_str(mine).unwrap();
    assert_eq!(mine["method"], recorded["method"], "record {at}: {mine}");
    assert_eq!(mine["id"], recorded["id"], "record {at}: {mine}");
    let (Some(rp), Some(mp)) = (recorded["params"].as_object(), mine["params"].as_object()) else {
        assert_eq!(mine.get("params"), recorded.get("params"), "record {at}");
        return;
    };
    const DIFFER: &[&str] = &["ephemeral", "clientInfo"];
    for (k, v) in rp {
        if !DIFFER.contains(&k.as_str()) {
            assert_eq!(mp.get(k), Some(v), "record {at} param {k}: {mine}");
        }
    }
    for k in mp.keys() {
        assert!(
            rp.contains_key(k) || DIFFER.contains(&k.as_str()),
            "record {at}: rhand sent extra param {k}: {mine}"
        );
    }
}

#[derive(Default)]
struct Run {
    events: Vec<(usize, EventKind)>,
    receipts: Vec<(usize, Receipt)>,
    writes: Vec<String>,
    phases: Vec<Phase>,
    close_input: bool,
}

/// Replay `recs[..upto]`. Before each recorded `in` frame that rhand would only send because of
/// a delivery, `deliver(i)` supplies it. Recorded `in` frames are compared with rhand's writes.
fn replay(
    s: &mut AppServerSession,
    recs: &[Rec],
    upto: usize,
    compare: bool,
    mut deliver: impl FnMut(usize) -> Option<Delivery>,
) -> Run {
    let mut run = Run::default();
    let mut queue: VecDeque<String> = VecDeque::new();
    let absorb = |run: &mut Run, q: &mut VecDeque<String>, i: usize, st: Step| {
        run.events.extend(st.events.into_iter().map(|e| (i, e)));
        run.receipts.extend(st.receipts.into_iter().map(|r| (i, r)));
        run.close_input |= st.close_input;
        for w in st.writes {
            run.writes.push(w.clone());
            q.push_back(w);
        }
    };
    let st = s.open();
    absorb(&mut run, &mut queue, 0, st);
    for (i, rec) in recs.iter().enumerate().take(upto) {
        match rec.d.as_str() {
            "in" => {
                if let Some(d) = deliver(i) {
                    let st = s.deliver(&d).expect("deliver");
                    absorb(&mut run, &mut queue, i, st);
                }
                if compare {
                    let w = queue.pop_front().unwrap_or_else(|| {
                        panic!("record {i}: rhand wrote nothing; recorded {}", rec.r)
                    });
                    assert_frame_matches(&w, &rec.r, i);
                }
            }
            "out" => {
                let st = s.on_stdout(&line(&rec.r));
                absorb(&mut run, &mut queue, i, st);
            }
            _ => {}
        }
        run.phases.push(s.phase());
    }
    if compare {
        assert!(queue.is_empty(), "unrecorded writes: {queue:?}");
    }
    run
}

const Q4B: &str = "app-server-q4b-steer-interrupt.wire.jsonl";

fn q4b_cfg() -> HeldConfig {
    HeldConfig {
        prompt: "Run the shell command `sleep 8; echo hi` and then reply with exactly: FIRST_DONE"
            .into(),
        prompt_id: "cid-A".into(),
        model: Some("gpt-6-luna".into()),
        sandbox: Some("read-only"),
        cwd: Some("/work/cx".into()),
        ..Default::default()
    }
}

/// q4b's deliveries: the steer cid-B at record 22, and cid-C as a **restart** at record 28
/// (rhand's restart = turn/interrupt now, turn/start once the interrupted turn completes).
fn q4b_deliveries(i: usize) -> Option<Delivery> {
    match i {
        22 => Some(Delivery {
            id: "cid-B".into(),
            text: "Additionally reply with SECOND_SEEN.".into(),
            mode: DeliveryMode::Steer,
        }),
        28 => Some(Delivery {
            id: "cid-C".into(),
            text: "Reply with exactly: AFTER".into(),
            mode: DeliveryMode::Restart,
        }),
        _ => None,
    }
}

fn exit0() -> ExitInfo {
    ExitInfo {
        code: Some(0),
        ..Default::default()
    }
}

#[test]
fn q4b_full_replay_writes_receipts_restart_and_usage() {
    let recs = load(Q4B);
    let mut s = AppServerSession::new(q4b_cfg());
    let run = replay(&mut s, &recs, recs.len(), true, q4b_deliveries);
    let r = |id: &str, kind| {
        run.receipts
            .iter()
            .filter(|(_, r)| r.id == id && r.kind == kind)
            .map(|(i, r)| (*i, r.native_ref.clone()))
            .collect::<Vec<_>>()
    };
    // Receipts land at the expected records (raw l.24/27 and l.36/39).
    assert_eq!(
        r("cid-B", ReceiptKind::Delivered),
        [(23, Some("rpc:4".into()))]
    );
    assert_eq!(r("cid-B", ReceiptKind::Consumed), [(26, None)]);
    assert_eq!(
        r("cid-C", ReceiptKind::Delivered),
        [(35, Some("rpc:6".into()))]
    );
    assert_eq!(r("cid-C", ReceiptKind::Consumed), [(38, None)]);
    // The prompt is not a mailbox message: no receipts for it.
    assert!(run.receipts.iter().all(|(_, r)| r.id != "cid-A"));
    assert!(run
        .receipts
        .iter()
        .all(|(_, r)| r.kind != ReceiptKind::Rejected));
    // The deferred turn/start is written at the interrupted turn/completed (record 33).
    assert!(run
        .writes
        .iter()
        .any(|w| w.contains("\"turn/start\"") && w.contains("cid-C")));
    // rhand's own interrupt is a Notice, never an Error.
    assert!(run.events.iter().any(|(i, e)| *i == 33
        && matches!(e, EventKind::Notice { text } if text.contains("interrupted by rhand"))));
    assert!(!run
        .events
        .iter()
        .any(|(_, e)| matches!(e, EventKind::Error { .. })));
    assert!(
        !run.events
            .iter()
            .any(|(_, e)| matches!(e, EventKind::Unknown { .. })),
        "{:?}",
        run.events
    );
    // Consumed messages appear as user_message events (DESIGN §5.5).
    let users: Vec<_> = run
        .events
        .iter()
        .filter_map(|(_, e)| match e {
            EventKind::UserMessage { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(users.len(), 3, "{users:?}");
    assert_eq!(s.phase(), Phase::Idle);
    let out = s.finish(&exit0());
    assert_eq!(out.status, Status::Succeeded, "{:?}", out.failure);
    assert_eq!(out.selected_model.as_deref(), Some("gpt-6-luna"));
    assert!(out.served_model.is_none());
    assert_eq!(out.final_text.as_deref(), Some("AFTER"));
    // Usage from the final `total` (59,463 = 29,680 + 29,783), never the repeated `last`.
    assert_eq!(out.usage.input_tokens, Some(59413 - 29568));
    assert_eq!(out.usage.cache_read_tokens, Some(29568));
    assert_eq!(out.usage.output_tokens, Some(50));
    assert_eq!(out.usage.reasoning_tokens, Some(0));
    assert_eq!(
        out.native_session_id.as_deref(),
        recs[7].r["result"]["thread"]["id"].as_str()
    );
    assert!(out.warnings.contains(&EXPERIMENTAL_WARNING.to_string()));
    assert!(out.warnings.contains(&APPROVAL_NEVER_WARNING.to_string()));
    assert!(s.terminal_evidence().unwrap().contains("status=completed"));
}

#[test]
fn q4b_every_prefix_phase_and_outcome() {
    let recs = load(Q4B);
    let final_done = 48; // the second turn/completed
    for upto in 0..=recs.len() {
        let mut s = AppServerSession::new(q4b_cfg());
        let run = replay(&mut s, &recs, upto, false, q4b_deliveries);
        for (i, ph) in run.phases.iter().enumerate() {
            let want_opening = i < 7; // thread/start response at record 7
            assert_eq!(*ph == Phase::Opening, want_opening, "record {i}: {ph:?}");
            // Idle is proved only at the final turn/completed: never at the interrupted one
            // (record 33), which immediately writes the deferred turn/start.
            assert_eq!(*ph == Phase::Idle, i >= final_done, "record {i}: {ph:?}");
        }
        let out = s.finish(&exit0());
        if upto > final_done {
            assert_eq!(out.status, Status::Succeeded, "prefix {upto}");
            assert_eq!(out.final_text.as_deref(), Some("AFTER"));
        } else {
            assert_eq!(out.status, Status::Failed, "prefix {upto}");
            let f = out.failure.unwrap();
            assert_eq!(f.class, FailureClass::ProtocolError, "prefix {upto}: {f:?}");
            // Exit after any turn started: in flight, never judged on an earlier turn.
            if upto > 15 {
                assert_eq!(
                    f.native_code.as_deref(),
                    Some("turn_in_flight"),
                    "prefix {upto}"
                );
            }
            assert_ne!(out.final_text.as_deref(), Some("AFTER"));
        }
    }
}

#[test]
fn q4b_recovery_scan_rebuilds_the_rpc_map_from_intent_lines() {
    let recs = load(Q4B);
    let h = Codex;
    let scan = |dir: WireDir, upto: usize| -> Vec<Receipt> {
        recs.iter()
            .take(upto)
            .filter(|r| r.d == if dir == WireDir::In { "in" } else { "out" })
            .flat_map(|r| h.held_receipts(dir, &line(&r.r)))
            .collect()
    };
    let attempted = scan(WireDir::In, recs.len());
    let pairs: Vec<_> = attempted
        .iter()
        .map(|r| (r.kind, r.id.as_str(), r.native_ref.as_deref().unwrap()))
        .collect();
    // cid-A is the probe's prompt id (not prompt:-prefixed), so it decodes too.
    assert_eq!(
        pairs,
        [
            (ReceiptKind::Attempted, "cid-A", "rpc:3"),
            (ReceiptKind::Attempted, "cid-B", "rpc:4"),
            (ReceiptKind::Attempted, "cid-C", "rpc:6"),
        ]
    );
    // Crash after the steer response reached stdout.native (record 23) but before any ledger
    // update: a success reply alone is no recovered delivery evidence (round 3, MBE-M1), so
    // cid-B is neither delivered nor consumed and the settler ends it `unknown`, never `failed`.
    let out = scan(WireDir::Out, 24);
    assert!(!out.iter().any(|r| r.kind == ReceiptKind::Delivered));
    assert!(!out
        .iter()
        .any(|r| r.kind == ReceiptKind::Consumed && r.id == "cid-B"));
    // A single clientId item does not establish thread/turn ownership in recovery.
    let out = scan(WireDir::Out, 27);
    assert!(!out
        .iter()
        .any(|r| r.kind == ReceiptKind::Consumed && r.id == "cid-B"));
    // Full scan: consumption requires the live scoped ledger, not stateless items.
    let out = scan(WireDir::Out, recs.len());
    assert!(!out.iter().any(|r| r.kind == ReceiptKind::Delivered));
    let consumed: Vec<_> = out
        .iter()
        .filter(|r| r.kind == ReceiptKind::Consumed)
        .map(|r| r.id.as_str())
        .collect();
    assert!(consumed.is_empty());
    // rhand's own prompt id never decodes as a message.
    let prompt = json!({"id":3,"method":"turn/start","params":{"threadId":"t","clientUserMessageId":"prompt:01RUN","input":[]}});
    assert!(h.held_receipts(WireDir::In, &line(&prompt)).is_empty());
}

/// q4b up to the prompt turn's commandExecution item (record 21), with a steer of `m` delivered
/// there: the steer is rpc id 4, exactly as in B P4's recorded rejection.
fn mid_turn_with_steer(m: &str) -> (AppServerSession, String) {
    let recs = load(Q4B);
    let mut s = AppServerSession::new(q4b_cfg());
    replay(&mut s, &recs, 22, false, |_| None);
    let st = s
        .deliver(&Delivery {
            id: m.into(),
            text: "late steer".into(),
            mode: DeliveryMode::Steer,
        })
        .unwrap();
    assert_eq!(st.writes.len(), 1);
    assert!(st.writes[0].contains("\"turn/steer\"") && st.writes[0].contains("\"id\":4"));
    let turn = recs[15].r["params"]["turn"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    (s, turn)
}

/// Constructed: a `turn/completed{completed}` for `turn`, in the shape of q4b record 48.
fn completed_on(thread: &str, turn: &str) -> String {
    line(
        &json!({"method":"turn/completed","params":{"threadId":thread,"turn":{"id":turn,"items":[],"status":"completed","error":null}}}),
    )
}

fn completed(turn: &str) -> String {
    completed_on("T1", turn)
}

#[test]
fn stale_steer_is_retried_once_as_a_turn_and_a_second_rejection_is_final() {
    let stale = &load("app-server-b-p4-stale-steer.wire.jsonl")[1].r; // B P4 l.16, id 4
    assert_eq!(stale["error"]["message"], STALE_STEER);
    let (mut s, turn) = mid_turn_with_steer("m1");
    // The steer loses the race: turn/completed first, then the native rejection.
    s.on_stdout(&completed_on("00000000-0000-7000-8000-000000000002", &turn));
    assert_eq!(s.phase(), Phase::InTurn, "the steer is still outstanding");
    let st = s.on_stdout(&line(stale));
    assert_eq!(st.receipts.len(), 1);
    let r = &st.receipts[0];
    assert_eq!((r.id.as_str(), r.kind), ("m1", ReceiptKind::Rejected));
    assert!(r.detail.starts_with(RETRY_AS_TURN), "{}", r.detail);
    assert_eq!(r.native_ref.as_deref(), Some("rpc:4"));
    assert_eq!(s.phase(), Phase::Idle);
    // The runtime re-reserves m1 and delivers it again (still mode steer): a turn/start.
    let st = s
        .deliver(&Delivery {
            id: "m1".into(),
            text: "late steer".into(),
            mode: DeliveryMode::Steer,
        })
        .unwrap();
    assert_eq!(st.writes.len(), 1);
    let w: Value = serde_json::from_str(&st.writes[0]).unwrap();
    assert_eq!(w["method"], "turn/start");
    assert_eq!(w["params"]["clientUserMessageId"], "m1");
    assert_eq!(s.phase(), Phase::InTurn);
    // Constructed second native rejection of the same message (a turn/start error): final.
    let st = s.on_stdout(&line(
        &json!({"error":{"code":-32600,"message":"thread busy"},"id":w["id"]}),
    ));
    let r = &st.receipts[0];
    assert_eq!((r.id.as_str(), r.kind), ("m1", ReceiptKind::Rejected));
    assert!(!r.detail.starts_with(RETRY_AS_TURN), "{}", r.detail);
    // A further delivery of m1 would again be a plain delivery, not a second retry: the retry
    // marker is spent. (The runtime journal decides the message state: it records a second
    // rejection of the same message as `failed`.)
}

#[test]
fn stale_steer_rejected_before_turn_completed_defers_the_retry_turn() {
    let stale = &load("app-server-b-p4-stale-steer.wire.jsonl")[1].r;
    let (mut s, turn) = mid_turn_with_steer("m1");
    let st = s.on_stdout(&line(stale));
    assert!(st.receipts[0].detail.starts_with(RETRY_AS_TURN));
    // The turn has not reported completion yet: the retry is held, never sent as a steer.
    let st = s
        .deliver(&Delivery {
            id: "m1".into(),
            text: "late steer".into(),
            mode: DeliveryMode::Steer,
        })
        .unwrap();
    assert!(st.writes.is_empty());
    assert_eq!(
        s.phase(),
        Phase::InTurn,
        "a held frame keeps the close frontier open"
    );
    let st = s.on_stdout(&completed_on("00000000-0000-7000-8000-000000000002", &turn));
    assert_eq!(st.writes.len(), 1);
    assert!(st.writes[0].contains("\"turn/start\"") && st.writes[0].contains("m1"));
    assert_eq!(s.phase(), Phase::InTurn);
}

#[test]
fn free_capture_unauthenticated_turn_is_typed_auth_with_retries() {
    let recs = load("app-server-free-unauth-typed-error.wire.jsonl");
    let mut s = AppServerSession::new(HeldConfig {
        prompt: "hello".into(),
        prompt_id: "cid-P1".into(),
        sandbox: Some("read-only"),
        developer_instructions: Some("probe persona".into()),
        cwd: Some("/work/cx".into()),
        ..Default::default()
    });
    let run = replay(&mut s, &recs, recs.len(), true, |_| None);
    let retries = run
        .events
        .iter()
        .filter(|(_, e)| matches!(e, EventKind::Retry { .. }))
        .count();
    assert_eq!(retries, 9, "willRetry:true errors are Retry, not Error");
    let errors: Vec<_> = run
        .events
        .iter()
        .filter_map(|(_, e)| match e {
            EventKind::Error { failure } => Some(failure.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        errors.len(),
        1,
        "the final error and turn/completed{{failed}} dedupe: {errors:?}"
    );
    assert_eq!(errors[0].class, FailureClass::Auth);
    assert_eq!(
        errors[0].native_code.as_deref(),
        Some("httpConnectionFailed:401")
    );
    // A failed turn is still a proved idle boundary: the run is judged on it.
    assert_eq!(s.phase(), Phase::Idle);
    let out = s.finish(&exit0());
    assert_eq!(out.status, Status::Failed);
    assert_eq!(out.failure.unwrap().class, FailureClass::Auth);
    assert_eq!(
        out.usage,
        Usage::default(),
        "no usage reported: unknown, not zero"
    );
    assert!(out
        .warnings
        .iter()
        .any(|w| w.contains("Falling back from WebSockets")));
}

#[test]
fn free_capture_resume_reports_a_baseline_and_usage_is_the_delta() {
    let recs = load("app-server-free-resume-baseline.wire.jsonl");
    let thread = recs[4].r["params"]["threadId"]
        .as_str()
        .unwrap()
        .to_string();
    let cfg = HeldConfig {
        prompt: "next".into(),
        prompt_id: "prompt:r".into(),
        sandbox: Some("read-only"),
        cwd: Some("/work/cx".into()),
        resume: Some(thread.clone()),
        ..Default::default()
    };
    // The probe sent no turn/start, so writes are not compared past the resume.
    let mut s = AppServerSession::new(cfg.clone());
    let run = replay(&mut s, &recs, recs.len(), false, |_| None);
    let resume: Value = serde_json::from_str(&run.writes[2]).unwrap();
    assert_eq!(resume["method"], "thread/resume");
    assert_eq!(resume["params"]["threadId"], thread);
    assert_eq!(resume["params"]["approvalPolicy"], "never");
    assert!(resume["params"].get("ephemeral").is_none());
    let prompt: Value = serde_json::from_str(&run.writes[3]).unwrap();
    assert_eq!(prompt["method"], "turn/start");
    // Constructed: this run's turn starts and reports a total of baseline + 100/7.
    let own_turn = |s: &mut AppServerSession, total_in: u64, total_out: u64| {
        s.on_stdout(&line(
            &json!({"id":3,"result":{"turn":{"id":"own-1","items":[],"status":"inProgress"}}}),
        ));
        s.on_stdout(&line(&json!({"method":"thread/tokenUsage/updated","params":{"threadId":thread,"turnId":"own-1","tokenUsage":{"total":{"totalTokens":0,"inputTokens":total_in,"cachedInputTokens":200,"cacheWriteInputTokens":0,"outputTokens":total_out,"reasoningOutputTokens":10},"last":{"totalTokens":0,"inputTokens":1,"cachedInputTokens":0,"cacheWriteInputTokens":0,"outputTokens":1,"reasoningOutputTokens":0}}}})));
        s.on_stdout(&completed_on(&thread, "own-1"));
    };
    own_turn(&mut s, 1100, 57);
    let out = s.finish(&exit0());
    assert_eq!(out.status, Status::Succeeded, "{:?}", out.failure);
    // The resumed thread's prior total (1000/200/50/10, free capture record 8) is subtracted.
    assert_eq!(out.usage.input_tokens, Some(100));
    assert_eq!(out.usage.cache_read_tokens, Some(0));
    assert_eq!(out.usage.output_tokens, Some(7));
    assert_eq!(out.usage.reasoning_tokens, Some(0));
    // Without the baseline record, the token fields stay unknown and the run says so.
    let no_baseline: Vec<Rec> = recs
        .into_iter()
        .filter(|r| r.r.get("method").and_then(Value::as_str) != Some("thread/tokenUsage/updated"))
        .collect();
    let mut s = AppServerSession::new(cfg);
    replay(&mut s, &no_baseline, no_baseline.len(), false, |_| None);
    own_turn(&mut s, 1100, 57);
    let out = s.finish(&exit0());
    assert_eq!(out.usage, Usage::default());
    assert!(out
        .warnings
        .iter()
        .any(|w| w.contains("usage after --resume is unknown")));
}

#[test]
fn free_capture_resume_of_a_missing_thread_is_session_not_found() {
    let recs = load("app-server-free-stale-steer.wire.jsonl");
    let mut s = AppServerSession::new(HeldConfig {
        prompt: "x".into(),
        prompt_id: "prompt:r".into(),
        resume: recs[4].r["params"]["threadId"].as_str().map(str::to_string),
        ..Default::default()
    });
    // Records 0..=5: initialize, its response, initialized, the resume, its -32600 refusal.
    let run = replay(&mut s, &recs, 6, true, |_| None);
    assert!(
        run.close_input,
        "a dead session asks the supervisor to end input"
    );
    assert_eq!(s.phase(), Phase::Closed);
    let out = s.finish(&exit0());
    let f = out.failure.unwrap();
    assert_eq!(f.class, FailureClass::InvalidRequest);
    assert_eq!(f.native_code.as_deref(), Some("session_not_found"));
    assert!(s
        .deliver(&Delivery {
            id: "m".into(),
            text: "t".into(),
            mode: DeliveryMode::Steer
        })
        .is_err());
}

#[test]
fn free_capture_stale_steer_and_interrupt_refusals_keep_the_session_alive() {
    let recs = load("app-server-free-stale-steer.wire.jsonl");
    // Records 7.. : a fresh thread, then a steer and an interrupt naming a turn that is not active.
    assert_eq!(recs[10].r["error"]["message"], STALE_STEER);
    assert_eq!(
        recs[12].r["error"]["message"],
        "no active turn to interrupt"
    );
    // The receipts scanner types both by native_ref; only the stale steer carries the retry marker.
    let h = Codex;
    let r = h.held_receipts(WireDir::Out, &line(&recs[10].r));
    assert!(r[0].detail.starts_with(RETRY_AS_TURN) && r[0].native_ref.as_deref() == Some("rpc:4"));
    let r = h.held_receipts(WireDir::Out, &line(&recs[12].r));
    assert_eq!(r[0].kind, ReceiptKind::Rejected);
    assert!(!r[0].detail.starts_with(RETRY_AS_TURN));
}

// ---- MBS-H1 (mailbox security verify, 2026-10-23): completion must belong to the latest claimed
// work. Every line below is constructed in the codex 0.163.0 shape (q4b records 3/15/48): a
// malformed or rejected later `turn/start` cannot be produced by the real codex on demand.

fn queue(id: &str) -> Delivery {
    Delivery {
        id: id.into(),
        text: "second".into(),
        mode: DeliveryMode::Queue,
    }
}

/// Prompt turn t1 answered OLD and completed: idle, success evidence for t1.
fn completed_first_turn() -> AppServerSession {
    let mut s = AppServerSession::new(HeldConfig {
        prompt: "first".into(),
        prompt_id: "prompt:test".into(),
        ..Default::default()
    });
    s.open();
    for l in [
        r#"{"id":1,"result":{"userAgent":"test"}}"#,
        r#"{"id":2,"result":{"thread":{"id":"T1"}}}"#,
        r#"{"id":3,"result":{"turn":{"id":"t1","items":[],"status":"inProgress","error":null}}}"#,
        r#"{"method":"item/completed","params":{"threadId":"T1","turnId":"t1","item":{"type":"agentMessage","id":"a1","text":"OLD","phase":"final_answer"}}}"#,
        r#"{"method":"turn/completed","params":{"threadId":"T1","turn":{"id":"t1","items":[],"status":"completed","error":null}}}"#,
    ] {
        s.on_stdout(l);
    }
    assert_eq!(s.phase(), Phase::Idle);
    s
}

/// A new turn `t` with answer `text`, completed (the accepted path).
fn new_turn_lines(id: u64, t: &str, text: &str) -> Vec<String> {
    vec![
        line(
            &json!({"id":id,"result":{"turn":{"id":t,"items":[],"status":"inProgress","error":null}}}),
        ),
        line(
            &json!({"method":"item/completed","params":{"threadId":"T1","turnId":t,"item":{"type":"agentMessage","id":"a2","text":text,"phase":"final_answer"}}}),
        ),
        completed(t),
    ]
}

fn assert_not_old(s: &mut AppServerSession, label: &str) -> Outcome {
    assert_eq!(s.terminal_evidence(), None, "{label}: evidence names t1");
    let out = s.finish(&exit0());
    assert_ne!(out.status, Status::Succeeded, "{label}: {out:?}");
    assert_eq!(out.final_text, None, "{label}: {out:?}");
    out
}

#[test]
fn h1_malformed_turn_start_reply_is_a_protocol_error_and_never_delivery() {
    for (label, reply) in [
        ("missing_result", r#"{"id":4}"#),
        ("empty_result", r#"{"id":4,"result":{}}"#),
        ("null_result", r#"{"id":4,"result":null}"#),
        (
            "turn_without_id",
            r#"{"id":4,"result":{"turn":{"status":"inProgress"}}}"#,
        ),
        ("non_string_id", r#"{"id":4,"result":{"turn":{"id":7}}}"#),
    ] {
        let mut s = completed_first_turn();
        let st = s.deliver(&queue("m2")).unwrap();
        assert!(st.writes[0].contains("\"turn/start\"") && st.writes[0].contains("\"id\":4"));
        let st = s.on_stdout(reply);
        assert!(
            !st.receipts.iter().any(|r| r.kind == ReceiptKind::Delivered),
            "{label}: {:?}",
            st.receipts
        );
        assert!(
            st.close_input,
            "{label}: a protocol violation ends the session"
        );
        assert_eq!(s.phase(), Phase::Closed, "{label}");
        let out = assert_not_old(&mut s, label);
        let f = out.failure.unwrap();
        assert_eq!(f.class, FailureClass::ProtocolError, "{label}: {f:?}");
        assert!(f.message.contains("turn/start"), "{label}: {}", f.message);
    }
}

#[test]
fn h1_rejected_later_turn_start_never_revives_the_earlier_success() {
    let mut s = completed_first_turn();
    s.deliver(&queue("m2")).unwrap();
    let st = s.on_stdout(r#"{"id":4,"error":{"code":-32600,"message":"cannot start turn"}}"#);
    assert_eq!(st.receipts[0].kind, ReceiptKind::Rejected);
    // Idle may be proved again (nothing is outstanding in the adapter, so the runtime can close
    // once its own frontier is empty), but never with t1's success.
    assert_eq!(s.phase(), Phase::Idle);
    // The runtime's one retry, rejected again.
    let st = s.deliver(&queue("m2")).unwrap();
    assert!(st.writes[0].contains("\"turn/start\"") && st.writes[0].contains("\"id\":5"));
    s.on_stdout(r#"{"id":5,"error":{"code":-32600,"message":"cannot start turn"}}"#);
    assert_eq!(s.phase(), Phase::Idle);
    let out = assert_not_old(&mut s, "reject_twice");
    let f = out.failure.unwrap();
    assert!(
        f.message.contains("m2") && f.message.contains("cannot start turn"),
        "{}",
        f.message
    );
}

#[test]
fn h1_a_later_accepted_claim_is_judged_on_its_own_turn() {
    // Rejected once, then the retry starts t2: success with t2's answer.
    let mut s = completed_first_turn();
    s.deliver(&queue("m2")).unwrap();
    s.on_stdout(r#"{"id":4,"error":{"code":-32600,"message":"cannot start turn"}}"#);
    s.deliver(&queue("m2")).unwrap();
    let mut receipts = Vec::new();
    for l in new_turn_lines(5, "t2", "NEW") {
        receipts.extend(s.on_stdout(&l).receipts);
    }
    assert!(receipts
        .iter()
        .any(|r| r.id == "m2" && r.kind == ReceiptKind::Delivered));
    assert_eq!(s.phase(), Phase::Idle);
    assert!(s
        .terminal_evidence()
        .unwrap()
        .contains("thread=T1 turn=t2 stdout.native:"));
    let out = s.finish(&exit0());
    assert_eq!(out.status, Status::Succeeded, "{out:?}");
    assert_eq!(out.final_text.as_deref(), Some("NEW"));
}

fn start_t2_and_steer(s: &mut AppServerSession, m: &str, rpc: u64) {
    let st = s
        .deliver(&Delivery {
            id: m.into(),
            text: "steer".into(),
            mode: DeliveryMode::Steer,
        })
        .unwrap();
    assert!(
        st.writes[0].contains("\"turn/steer\"") && st.writes[0].contains(&format!("\"id\":{rpc}")),
        "{:?}",
        st.writes
    );
}

fn t2_answers_and_completes(s: &mut AppServerSession) {
    s.on_stdout(&line(&json!({"method":"item/completed","params":{"threadId":"T1","turnId":"t2","item":{"type":"agentMessage","id":"a2","text":"T2","phase":"final_answer"}}})));
    s.on_stdout(&completed("t2"));
}

#[test]
fn h1_a_refused_steer_is_the_latest_work_and_the_running_turns_answer_does_not_cover_it() {
    let mut s = completed_first_turn();
    s.deliver(&queue("m2")).unwrap();
    s.on_stdout(
        r#"{"id":4,"result":{"turn":{"id":"t2","items":[],"status":"inProgress","error":null}}}"#,
    );
    start_t2_and_steer(&mut s, "m3", 5);
    // Not the stale-steer error, so final: m3 never entered the conversation.
    let st = s.on_stdout(r#"{"id":5,"error":{"code":-32600,"message":"activeTurnNotSteerable"}}"#);
    assert_eq!(st.receipts[0].kind, ReceiptKind::Rejected);
    t2_answers_and_completes(&mut s);
    assert_eq!(s.phase(), Phase::Idle);
    assert_not_old(&mut s, "refused steer is the latest claim");
}

#[test]
fn h1_an_older_claims_late_rejection_does_not_fail_a_newer_accepted_claim() {
    // m3 and m4 steer into t2; m4 (newer) is accepted first, then m3's (older) refusal arrives.
    // The latest claimed work was accepted and t2 completes after it: success with t2's answer.
    let mut s = completed_first_turn();
    s.deliver(&queue("m2")).unwrap();
    s.on_stdout(
        r#"{"id":4,"result":{"turn":{"id":"t2","items":[],"status":"inProgress","error":null}}}"#,
    );
    start_t2_and_steer(&mut s, "m3", 5);
    start_t2_and_steer(&mut s, "m4", 6);
    s.on_stdout(r#"{"id":6,"result":{"turnId":"t2"}}"#);
    s.on_stdout(r#"{"id":5,"error":{"code":-32600,"message":"activeTurnNotSteerable"}}"#);
    t2_answers_and_completes(&mut s);
    let out = s.finish(&exit0());
    assert_eq!(out.status, Status::Succeeded, "{out:?}");
    assert_eq!(out.final_text.as_deref(), Some("T2"));
}

#[test]
fn h1_steer_reply_must_name_the_steered_turn() {
    for (label, reply, ok) in [
        ("missing_result", r#"{"id":5}"#, false),
        ("empty_result", r#"{"id":5,"result":{}}"#, false),
        ("other_turn", r#"{"id":5,"result":{"turnId":"t9"}}"#, false),
        ("same_turn", r#"{"id":5,"result":{"turnId":"t2"}}"#, true),
    ] {
        let mut s = completed_first_turn();
        s.deliver(&queue("m2")).unwrap();
        s.on_stdout(
            r#"{"id":4,"result":{"turn":{"id":"t2","items":[],"status":"inProgress","error":null}}}"#,
        );
        s.deliver(&Delivery {
            id: "m3".into(),
            text: "steer".into(),
            mode: DeliveryMode::Steer,
        })
        .unwrap();
        let st = s.on_stdout(reply);
        let delivered = st
            .receipts
            .iter()
            .any(|r| r.id == "m3" && r.kind == ReceiptKind::Delivered);
        assert_eq!(delivered, ok, "{label}: {:?}", st.receipts);
        if ok {
            assert_eq!(s.phase(), Phase::InTurn, "{label}");
        } else {
            assert_eq!(s.phase(), Phase::Closed, "{label}");
            let out = assert_not_old(&mut s, label);
            assert_eq!(out.failure.unwrap().class, FailureClass::ProtocolError);
        }
    }
}

#[test]
fn h1_completion_of_a_turn_rhand_never_saw_start_is_not_success_evidence() {
    // A stray turn/completed for an unknown turn, after m2's turn/start was rejected: no revival.
    let mut s = completed_first_turn();
    s.deliver(&queue("m2")).unwrap();
    s.on_stdout(r#"{"id":4,"error":{"code":-32600,"message":"cannot start turn"}}"#);
    s.on_stdout(&completed("t-unknown"));
    assert_not_old(&mut s, "foreign completion");
}

#[test]
fn h1_stale_steer_whose_retry_is_rejected_settles_unsuccessfully() {
    let stale = &load("app-server-b-p4-stale-steer.wire.jsonl")[1].r;
    let (mut s, turn) = mid_turn_with_steer("m1");
    s.on_stdout(&completed_on("00000000-0000-7000-8000-000000000002", &turn));
    s.on_stdout(&line(stale));
    let st = s
        .deliver(&Delivery {
            id: "m1".into(),
            text: "late steer".into(),
            mode: DeliveryMode::Steer,
        })
        .unwrap();
    let w: Value = serde_json::from_str(&st.writes[0]).unwrap();
    assert_eq!(w["method"], "turn/start");
    s.on_stdout(&line(
        &json!({"error":{"code":-32600,"message":"thread busy"},"id":w["id"]}),
    ));
    assert_eq!(s.phase(), Phase::Idle);
    assert_eq!(s.terminal_evidence(), None);
    let out = s.finish(&exit0());
    assert_ne!(out.status, Status::Succeeded, "{out:?}");
    assert_eq!(out.final_text, None);
}

#[test]
fn h1_recovery_scan_never_reads_a_malformed_reply_as_delivery() {
    let h = Codex;
    for reply in [
        r#"{"id":4}"#,
        r#"{"id":4,"result":{}}"#,
        r#"{"id":4,"result":null}"#,
        r#"{"id":4,"result":{"turn":{"id":7}}}"#,
        r#"{"id":4,"result":{"turnId":""}}"#,
    ] {
        assert!(h.held_receipts(WireDir::Out, reply).is_empty(), "{reply}");
    }
    // Round 3: no success reply alone is recovered delivery evidence (see the mbe_ test).
}

// ---- Round 2 (delta verify, 2026-10-23): MBD-H1, one current turn; MBD-M1, recovery correlates
// each response with its intent. Constructed lines in the codex 0.163.0 shape, as above.

fn t2_started_with_partial(s: &mut AppServerSession) {
    s.deliver(&queue("m2")).unwrap();
    s.on_stdout(
        r#"{"id":4,"result":{"turn":{"id":"t2","items":[],"status":"inProgress","error":null}}}"#,
    );
    s.on_stdout(r#"{"method":"item/completed","params":{"threadId":"T1","turnId":"t2","item":{"type":"agentMessage","id":"a2","text":"T2 PARTIAL","phase":"final_answer"}}}"#);
}

const T2_FAILED: &str = r#"{"method":"turn/completed","params":{"threadId":"T1","turn":{"id":"t2","items":[],"status":"failed","error":{"message":"T2 failed"}}}}"#;

#[test]
fn mbd_h1_an_older_completion_after_the_current_turn_failed_is_ignored() {
    let mut s = completed_first_turn();
    t2_started_with_partial(&mut s);
    s.on_stdout(T2_FAILED);
    assert_eq!(s.phase(), Phase::Idle);
    let st = s.on_stdout(&completed("t1"));
    assert!(st.writes.is_empty() && st.receipts.is_empty());
    assert!(
        !st.events
            .iter()
            .any(|e| matches!(e, EventKind::TurnCompleted { .. })),
        "{:?}",
        st.events
    );
    assert_eq!(s.terminal_evidence(), None);
    let out = s.finish(&exit0());
    assert_eq!(out.status, Status::Failed, "{out:?}");
    assert_eq!(out.final_text, None);
    assert!(out.failure.unwrap().message.contains("T2 failed"));
}

#[test]
fn mbd_h1_control_an_older_completion_while_the_current_turn_runs_proves_nothing() {
    let mut s = completed_first_turn();
    t2_started_with_partial(&mut s);
    s.on_stdout(&completed("t1"));
    assert_eq!(s.phase(), Phase::InTurn);
    assert_eq!(s.terminal_evidence(), None);
    s.on_stdout(r#"{"method":"item/completed","params":{"threadId":"T1","turnId":"t2","item":{"type":"agentMessage","id":"a3","text":"T2 COMPLETE","phase":"final_answer"}}}"#);
    s.on_stdout(&completed("t2"));
    assert!(s
        .terminal_evidence()
        .unwrap()
        .contains("thread=T1 turn=t2 stdout.native:"));
    let out = s.finish(&exit0());
    assert_eq!(out.status, Status::Succeeded);
    assert_eq!(out.final_text.as_deref(), Some("T2 COMPLETE"));
}

#[test]
fn mbd_h1_duplicate_or_older_turn_signals_never_change_the_current_turn() {
    // A repeated completion of the current turn, an old turn/started, an old turn's message.
    let mut s = completed_first_turn();
    t2_started_with_partial(&mut s);
    s.on_stdout(T2_FAILED);
    s.on_stdout(&completed("t2"));
    s.on_stdout(r#"{"method":"turn/started","params":{"threadId":"T1","turn":{"id":"t1","items":[],"status":"inProgress","error":null}}}"#);
    assert_eq!(
        s.phase(),
        Phase::Idle,
        "an old turn/started is not a new turn"
    );
    s.on_stdout(r#"{"method":"item/completed","params":{"threadId":"T1","turnId":"t1","item":{"type":"agentMessage","id":"a9","text":"STALE","phase":"final_answer"}}}"#);
    s.on_stdout(&completed("t1"));
    let out = s.finish(&exit0());
    assert_eq!(out.status, Status::Failed, "{out:?}");
    assert_eq!(out.final_text, None);
}

#[test]
fn mbd_h1_a_turn_start_reply_naming_an_old_turn_is_a_protocol_error() {
    let mut s = completed_first_turn();
    s.deliver(&queue("m2")).unwrap();
    let st = s.on_stdout(
        r#"{"id":4,"result":{"turn":{"id":"t1","items":[],"status":"inProgress","error":null}}}"#,
    );
    assert!(!st.receipts.iter().any(|r| r.kind == ReceiptKind::Delivered));
    assert_eq!(s.phase(), Phase::Closed);
    let out = s.finish(&exit0());
    assert_eq!(out.failure.unwrap().class, FailureClass::ProtocolError);
    assert_eq!(out.final_text, None);
}

/// What the runtime's recovery does with one intent line and one response line: the response's
/// receipt counts for the message only if its native_ref equals the intent's (mailbox.rs
/// `recover`, step 2). Returns the kinds that would be recorded for the message.
fn recovered(intent: &Value, response: &str) -> Vec<ReceiptKind> {
    let h = Codex;
    let ins = h.held_receipts(WireDir::In, &line(intent));
    assert_eq!(ins.len(), 1, "{intent}");
    let r#ref = ins[0].native_ref.clone().unwrap();
    h.held_receipts(WireDir::Out, response)
        .into_iter()
        .filter(|r| r.native_ref.as_deref() == Some(r#ref.as_str()))
        .map(|r| r.kind)
        .collect()
}

fn steer_intent(expected: &str) -> Value {
    json!({"id":5,"method":"turn/steer","params":{"threadId":"T1","expectedTurnId":expected,"clientUserMessageId":"m3","input":[]}})
}

fn start_intent() -> Value {
    json!({"id":5,"method":"turn/start","params":{"threadId":"T1","clientUserMessageId":"m3","input":[]}})
}

#[test]
fn mbe_recovery_never_reads_delivery_from_a_reply_alone_and_joins_refusals_by_rpc_id() {
    use ReceiptKind::*;
    // Round 3 rule: recovery is stateless per line, so it cannot apply the live turn checks
    // (expected steer turn, a new turn for a start). A success reply alone is never delivery
    // evidence there: wrong turn (MBD-M1), reused turn (MBE-M1), cross-method, and even a
    // well-formed reply all yield nothing; the message settles `unknown` unless consumed.
    for (intent, reply) in [
        (steer_intent("t2"), r#"{"id":5,"result":{"turnId":"t9"}}"#),
        (steer_intent("t2"), r#"{"id":5,"result":{"turnId":"t2"}}"#),
        (
            steer_intent("t2"),
            r#"{"id":5,"result":{"turn":{"id":"t2"}}}"#,
        ),
        (start_intent(), r#"{"id":5,"result":{"turnId":"t2"}}"#),
        (start_intent(), r#"{"id":5,"result":{"turn":{"id":"t1"}}}"#),
        (start_intent(), r#"{"id":5,"result":{"turn":{"id":"t3"}}}"#),
    ] {
        assert_eq!(recovered(&intent, reply), [], "{intent} {reply}");
    }
    // A refusal is joined to its request by RPC id alone, steer or start (§3 of the second
    // delta verify): it proves the message never entered, so it settles `failed`.
    let refusal = r#"{"id":5,"error":{"code":-32600,"message":"busy"}}"#;
    assert_eq!(recovered(&start_intent(), refusal), [Rejected]);
    assert_eq!(recovered(&steer_intent("t2"), refusal), [Rejected]);
    let stale = r#"{"id":5,"error":{"code":-32600,"message":"no active turn to steer"}}"#;
    assert_eq!(recovered(&steer_intent("t2"), stale), [Rejected]);
    // An item alone cannot reconcile consumption without thread/turn correlation.
    let consumed = Codex.held_receipts(
        WireDir::Out,
        r#"{"method":"item/started","params":{"threadId":"T1","turnId":"t2","item":{"type":"userMessage","id":"u","clientId":"m3","content":[]}}}"#,
    );
    assert!(consumed.is_empty());
}

// ---- Round 3 (second delta verify, 2026-10-23): MBE-M3, an interrupt response touches only its
// own target turn's restart marker. Constructed lines in the codex 0.163.0 shape.

/// The prompt turn t1 running (no completion yet).
fn prompt_turn_running() -> AppServerSession {
    let mut s = AppServerSession::new(HeldConfig {
        prompt: "first".into(),
        prompt_id: "prompt:test".into(),
        ..Default::default()
    });
    s.open();
    for l in [
        r#"{"id":1,"result":{"userAgent":"test"}}"#,
        r#"{"id":2,"result":{"thread":{"id":"T1"}}}"#,
        r#"{"id":3,"result":{"turn":{"id":"t1","items":[],"status":"inProgress","error":null}}}"#,
    ] {
        s.on_stdout(l);
    }
    s
}

fn interrupted(turn: &str) -> String {
    line(
        &json!({"method":"turn/completed","params":{"threadId":"T1","turn":{"id":turn,"items":[],"status":"interrupted","error":null}}}),
    )
}

fn restart(id: &str) -> Delivery {
    Delivery {
        id: id.into(),
        text: "restart".into(),
        mode: DeliveryMode::Restart,
    }
}

/// Restart t1 (interrupt rpc 4); t1 ends and t2 starts (rpc 5) before t1's interrupt response;
/// restart t2 (interrupt rpc 6). With `late_refusal`, t1's interrupt is then refused. Either
/// way: a steer submitted now is held for the restart, and t2's interruption is rhand's own.
fn delayed_t1_interrupt_then_t2_restart(late_refusal: bool) {
    let mut s = prompt_turn_running();
    let st = s.deliver(&restart("m2")).unwrap();
    assert!(st.writes[0].contains("\"turn/interrupt\"") && st.writes[0].contains("\"id\":4"));
    let st = s.on_stdout(&interrupted("t1"));
    assert!(st.writes[0].contains("\"turn/start\"") && st.writes[0].contains("\"id\":5"));
    s.on_stdout(
        r#"{"id":5,"result":{"turn":{"id":"t2","items":[],"status":"inProgress","error":null}}}"#,
    );
    let st = s.deliver(&restart("m3")).unwrap();
    assert!(st.writes[0].contains("\"turn/interrupt\"") && st.writes[0].contains("\"id\":6"));
    if late_refusal {
        s.on_stdout(r#"{"id":4,"error":{"code":-32600,"message":"no active turn to interrupt"}}"#);
    }
    let st = s
        .deliver(&Delivery {
            id: "m4".into(),
            text: "steer".into(),
            mode: DeliveryMode::Steer,
        })
        .unwrap();
    assert!(
        st.writes.is_empty(),
        "late_refusal={late_refusal}: a steer went to t2 despite its pending restart: {:?}",
        st.writes
    );
    let st = s.on_stdout(&interrupted("t2"));
    assert!(
        !st.events
            .iter()
            .any(|e| matches!(e, EventKind::Error { .. })),
        "late_refusal={late_refusal}: t2's interruption was rhand's own restart: {:?}",
        st.events
    );
    // The restart turn starts next, with the held steer folded into it.
    assert!(st
        .writes
        .iter()
        .any(|w| w.contains("\"turn/start\"") && w.contains("m3")));
}

#[test]
fn mbe_m3_control_delayed_t1_interrupt_response_absent() {
    delayed_t1_interrupt_then_t2_restart(false);
}

#[test]
fn mbe_m3_a_late_refusal_of_t1s_interrupt_leaves_t2s_restart_marker() {
    delayed_t1_interrupt_then_t2_restart(true);
}
