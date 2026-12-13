//! Native replay of the held claude session (mailbox DESIGN §10.2) over the lossless
//! captures normalized into fixtures/claude/held-*.wire.ndjson (see that README section).
//! Line numbers (`src`) are raw-capture lines, the same numbering DESIGN §2.3 cites.
//!
//! Replay class: offline adapter tests on recorded wire. No mocks; the only synthetic input
//! is marked `SYNTHETIC` where a test must add a record the capture could not contain.

use rhand_claude::{Claude, ClaudeHeld, ClaudeParser};
use rhand_core::held::*;
use rhand_core::*;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/claude")
}

struct Rec {
    src: u64,
    dir: String,
    rec: Value,
}

fn load(name: &str) -> Vec<Rec> {
    let text =
        std::fs::read_to_string(fixtures().join(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
    text.lines()
        .filter_map(|l| {
            let v: Value = serde_json::from_str(l).expect("fixture line parses");
            let rec = v.get("rec")?.clone();
            Some(Rec {
                src: v["src"].as_u64().unwrap(),
                dir: v["dir"].as_str().unwrap().to_string(),
                rec,
            })
        })
        .collect()
}

fn exit0() -> ExitInfo {
    ExitInfo {
        code: Some(0),
        ..Default::default()
    }
}

/// The captures predate the two SDK fields of DESIGN §3.4 (`session_id`, `parent_tool_use_id`),
/// so frames are compared on everything the capture did carry.
fn frame_core(frame: &str, drop: &[&str]) -> Value {
    let mut v: Value = serde_json::from_str(frame).expect("one JSON frame");
    for k in ["session_id", "parent_tool_use_id"]
        .iter()
        .chain(drop.iter())
    {
        v.as_object_mut().unwrap().remove(*k);
    }
    v
}

fn recorded_core(rec: &Value, drop: &[&str]) -> Value {
    let mut v = rec.clone();
    for k in drop {
        v.as_object_mut().unwrap().remove(*k);
    }
    v
}

#[derive(Default)]
struct Replay {
    receipts: Vec<(u64, Receipt)>,
    events: Vec<(u64, EventKind)>,
    writes: Vec<(u64, String)>,
    phase_at: BTreeMap<u64, Phase>,
    text_at: BTreeMap<u64, Option<String>>,
    evidence_at: BTreeMap<u64, Option<String>>,
}

fn absorb(r: &mut Replay, src: u64, step: Step) {
    r.receipts
        .extend(step.receipts.into_iter().map(|x| (src, x)));
    r.events.extend(step.events.into_iter().map(|x| (src, x)));
    r.writes.extend(step.writes.into_iter().map(|x| (src, x)));
}

fn snapshot(r: &mut Replay, src: u64, s: &ClaudeHeld) {
    r.phase_at.insert(src, s.phase());
    r.text_at.insert(src, s.last_turn_text().map(String::from));
    r.evidence_at.insert(src, s.terminal_evidence());
}

/// Q1/Q2 shape: uuid'd frames. Replays records with `src <= upto` into a fresh session,
/// delivering every non-first IN frame as a steer, and asserting each emitted write equals
/// the recorded IN frame.
fn replay_uuid_capture(name: &str, upto: u64) -> (ClaudeHeld, Replay) {
    let recs = load(name);
    let first = &recs[0];
    assert_eq!(first.dir, "in");
    let id = first.rec["uuid"].as_str().unwrap();
    let text = first.rec["message"]["content"].as_str().unwrap();
    let mut s = ClaudeHeld::new(ClaudeParser::new(None), text.into(), id.into());
    let mut out = Replay::default();
    let step = s.open();
    assert_eq!(step.writes.len(), 1);
    assert_eq!(
        frame_core(&step.writes[0], &[]),
        recorded_core(&first.rec, &[])
    );
    snapshot(&mut out, 0, &s);
    for r in recs.iter().skip(1).filter(|r| r.src <= upto) {
        let step = if r.dir == "in" {
            let d = Delivery {
                id: r.rec["uuid"].as_str().unwrap().into(),
                text: r.rec["message"]["content"].as_str().unwrap().into(),
                mode: DeliveryMode::Steer,
            };
            let step = s.deliver(&d).expect("deliver");
            assert_eq!(step.writes.len(), 1, "src {}", r.src);
            assert_eq!(
                frame_core(&step.writes[0], &[]),
                recorded_core(&r.rec, &[]),
                "write must equal the recorded IN at src {}",
                r.src
            );
            step
        } else {
            s.on_stdout(&r.rec.to_string())
        };
        absorb(&mut out, r.src, step);
        snapshot(&mut out, r.src, &s);
    }
    (s, out)
}

const Q1: &str = "held-q1-queue-two-turns.wire.ndjson";
const Q2: &str = "held-q2-steer-mid-tool.wire.ndjson";
const U1: &str = "11111111-1111-4111-8111-111111111111";
const U2: &str = "22222222-2222-4222-8222-222222222222";
const U4: &str = "44444444-4444-4444-8444-444444444444";

fn is_idle(r: &Replay, src: u64) -> bool {
    r.phase_at[&src] == Phase::Idle
}

fn fail_code(o: &Outcome) -> Option<&str> {
    o.failure.as_ref().and_then(|f| f.native_code.as_deref())
}

#[test]
fn q1_idle_is_proved_per_boundary_never_inherited() {
    let (_, r) = replay_uuid_capture(Q1, u64::MAX);
    // Opening until the child says anything; the prompt's `queued` (l.17) is not a turn.
    assert_eq!(r.phase_at[&0], Phase::Opening);
    assert_eq!(r.phase_at[&17], Phase::Opening);
    assert_eq!(r.phase_at[&18], Phase::InTurn);
    // l.25: first result, but U2 is only `queued` -> NOT idle.
    assert!(!is_idle(&r, 25));
    assert_eq!(r.phase_at[&25], Phase::InTurn);
    assert!(!is_idle(&r, 26), "U1 `completed` must not prove idle");
    // l.27: U2 started; the old result stays unusable. l.28 init, l.30 assistant.
    for src in [27, 28, 29, 30] {
        assert_eq!(r.phase_at[&src], Phase::InTurn, "src {src}");
    }
    // l.31: second result; every frame started before it -> idle.
    assert!(is_idle(&r, 31));
    assert!(is_idle(&r, 33), "a trailing `completed` keeps the proof");
    // last-turn answer: ALPHA at l.25, cleared by l.27, BRAVO at l.31.
    assert_eq!(r.text_at[&25].as_deref(), Some("ALPHA"));
    assert_eq!(r.text_at[&27], None);
    assert_eq!(r.text_at[&30], None);
    assert_eq!(r.text_at[&31].as_deref(), Some("BRAVO"));
    // success evidence exists only for the proving boundary.
    assert_eq!(r.evidence_at[&25], None);
    assert_eq!(r.evidence_at[&27], None);
    assert_eq!(r.evidence_at[&31].as_deref(), Some("idle_proof@result#2"));
}

#[test]
fn q1_receipts_come_only_from_lifecycle_and_echo_keyed_by_uuid() {
    let (_, r) = replay_uuid_capture(Q1, u64::MAX);
    let got: Vec<(u64, ReceiptKind, &str)> = r
        .receipts
        .iter()
        .map(|(s, x)| (*s, x.kind, x.id.as_str()))
        .collect();
    // U2 only (the prompt U1 is not a mailbox message): queued l.23, echo l.29.
    assert_eq!(
        got,
        vec![
            (23, ReceiptKind::Delivered, U2),
            (29, ReceiptKind::Consumed, U2)
        ]
    );
    // The pure recovery scanner agrees on the same lines, prompt included.
    let recs = load(Q1);
    let mut scan = Vec::new();
    for x in recs.iter().filter(|x| x.dir == "out") {
        for rc in Claude.held_receipts(WireDir::Out, &x.rec.to_string()) {
            scan.push((x.src, rc.kind, rc.id));
        }
    }
    assert_eq!(
        scan,
        vec![
            (17, ReceiptKind::Delivered, U1.to_string()),
            (20, ReceiptKind::Consumed, U1.to_string()),
            (23, ReceiptKind::Delivered, U2.to_string()),
            (29, ReceiptKind::Consumed, U2.to_string()),
        ]
    );
    let intents: Vec<String> = recs
        .iter()
        .filter(|x| x.dir == "in")
        .flat_map(|x| Claude.held_receipts(WireDir::In, &x.rec.to_string()))
        .map(|rc| {
            assert_eq!(rc.kind, ReceiptKind::Attempted);
            rc.id
        })
        .collect();
    assert_eq!(intents, vec![U1, U2]);
}

#[test]
fn q1_every_boundary_prefix_settles_honestly() {
    // (cut after raw line, expectation)
    for upto in [17, 19, 24] {
        let (mut s, _) = replay_uuid_capture(Q1, upto);
        let o = s.finish(&exit0());
        assert_eq!(o.status, Status::Failed, "upto {upto}");
        assert_eq!(
            o.failure.unwrap().class,
            FailureClass::ProtocolError,
            "no result at all: exit 0 is not evidence (upto {upto})"
        );
    }
    // l.25/l.26: turn 1 ended but U2 was written and never started.
    for upto in [25, 26] {
        let (mut s, _) = replay_uuid_capture(Q1, upto);
        let o = s.finish(&exit0());
        assert_eq!(o.status, Status::Failed, "upto {upto}");
        assert_eq!(fail_code(&o), Some("held_idle_unproven"), "upto {upto}");
        assert_eq!(
            o.final_text, None,
            "turn 1's answer must not leak (upto {upto})"
        );
    }
    // l.27..l.30: exit right after U2 started (and while it runs) = turn in flight.
    for upto in [27, 28, 29, 30] {
        let (mut s, _) = replay_uuid_capture(Q1, upto);
        let o = s.finish(&exit0());
        assert_eq!(o.status, Status::Failed, "upto {upto}");
        let f = o.failure.unwrap();
        assert_eq!(f.class, FailureClass::ProtocolError, "upto {upto}");
        assert!(
            f.message
                .starts_with("turn 2 was in flight when the harness exited"),
            "{}",
            f.message
        );
        assert_eq!(o.final_text, None);
    }
    // l.31 and l.33: idle proved, success judged on turn 2.
    for upto in [31, 33, u64::MAX] {
        let (mut s, _) = replay_uuid_capture(Q1, upto);
        let o = s.finish(&exit0());
        assert_eq!(o.status, Status::Succeeded, "upto {upto}: {o:?}");
        assert_eq!(o.final_text.as_deref(), Some("BRAVO"));
        assert!(o.failure.is_none());
    }
}

#[test]
fn q1_usage_is_summed_per_field_and_cost_is_the_running_total() {
    let (mut s, r) = replay_uuid_capture(Q1, u64::MAX);
    // Per-turn usage events are deltas. total_cost_usd is a running total (L2a, live), so the
    // second turn's cost delta is total2 - total1 and the run's cost is the last total.
    let usages: Vec<(&Usage, bool)> = r
        .events
        .iter()
        .filter_map(|(_, e)| match e {
            EventKind::Usage { usage, delta } => Some((usage, *delta)),
            _ => None,
        })
        .collect();
    assert_eq!(usages.len(), 2);
    assert!(usages.iter().all(|(_, d)| *d));
    assert!(usages[0].0.cost_usd.is_some());
    let d = usages[1].0.cost_usd.expect("turn 2 cost delta");
    assert!((d - (0.010252 - 0.006402)).abs() < 1e-6, "{d}");
    let o = s.finish(&exit0());
    assert_eq!(o.usage.input_tokens, Some(2 + 2));
    assert_eq!(o.usage.output_tokens, Some(7 + 7));
    assert_eq!(o.usage.cache_write_tokens, Some(31300 + 17867));
    assert_eq!(o.usage.cache_read_tokens, Some(13819 + 27332));
    let c = o.usage.cost_usd.expect("last running total");
    assert!((c - 0.010252).abs() < 1e-6, "{c}");
    assert!(o.usage.cost_source.is_some());
    assert!(
        !o.warnings
            .iter()
            .any(|w| w.contains("cost scope unverified")),
        "{:?}",
        o.warnings
    );
}

#[test]
fn q1_unreported_usage_field_stays_unknown() {
    // SYNTHETIC mutation: remove both native reports; a model total alone is authoritative.
    let recs = load(Q1);
    let first = &recs[0];
    let mut s = ClaudeHeld::new(
        ClaudeParser::new(None),
        "Reply with exactly: ALPHA".into(),
        first.rec["uuid"].as_str().unwrap().into(),
    );
    s.open();
    for r in recs.iter().skip(1) {
        if r.dir == "in" {
            let d = Delivery {
                id: U2.into(),
                text: "Reply with exactly: BRAVO".into(),
                mode: DeliveryMode::Steer,
            };
            s.deliver(&d).unwrap();
        } else {
            let mut rec = r.rec.clone();
            if r.src == 31 {
                rec["usage"]
                    .as_object_mut()
                    .unwrap()
                    .remove("cache_creation_input_tokens");
                for model in rec["modelUsage"].as_object_mut().unwrap().values_mut() {
                    model
                        .as_object_mut()
                        .unwrap()
                        .remove("cacheCreationInputTokens");
                }
            }
            s.on_stdout(&rec.to_string());
        }
    }
    let o = s.finish(&exit0());
    assert_eq!(o.status, Status::Succeeded);
    assert_eq!(o.usage.cache_write_tokens, None, "unknown stays unknown");
    assert_eq!(o.usage.input_tokens, Some(4));
}

#[test]
fn q1_earlier_success_then_failure_is_not_a_success_and_no_stale_text() {
    // SYNTHETIC mutation of the real capture: turn 2's result is an error.
    let recs = load(Q1);
    let mut s = ClaudeHeld::new(
        ClaudeParser::new(None),
        "Reply with exactly: ALPHA".into(),
        U1.into(),
    );
    s.open();
    for r in recs.iter().skip(1) {
        if r.dir == "in" {
            s.deliver(&Delivery {
                id: U2.into(),
                text: "Reply with exactly: BRAVO".into(),
                mode: DeliveryMode::Steer,
            })
            .unwrap();
        } else {
            let mut rec = r.rec.clone();
            if r.src == 31 {
                rec["is_error"] = json!(true);
                rec["subtype"] = json!("error_during_execution");
                rec["result"] = json!("boom");
            }
            s.on_stdout(&rec.to_string());
        }
    }
    let o = s.finish(&exit0());
    assert_eq!(o.status, Status::Failed);
    assert!(o.failure.is_some());
    assert_eq!(
        o.final_text, None,
        "turn 1's answer must not become the run's"
    );
}

#[test]
fn q2_mid_tool_steer_one_result_proves_idle_with_single_turn_cost() {
    let (_, r) = replay_uuid_capture(Q2, u64::MAX);
    // IN U4 at l.22 while the tool runs: written in a turn.
    assert_eq!(r.phase_at[&22], Phase::InTurn);
    let got: Vec<(u64, ReceiptKind, &str)> = r
        .receipts
        .iter()
        .map(|(s, x)| (*s, x.kind, x.id.as_str()))
        .collect();
    assert_eq!(
        got,
        vec![
            (23, ReceiptKind::Delivered, U4),
            (28, ReceiptKind::Consumed, U4)
        ]
    );
    // U3 started l.18, U4 started l.29, result l.35 -> idle; U3 `completed` at l.37 keeps it.
    for src in [28, 29, 30, 34] {
        assert!(!is_idle(&r, src), "src {src}");
    }
    assert!(is_idle(&r, 35));
    assert!(is_idle(&r, 37));
    let (mut s, _) = replay_uuid_capture(Q2, u64::MAX);
    let o = s.finish(&exit0());
    assert_eq!(o.status, Status::Succeeded);
    assert_eq!(o.final_text.as_deref(), Some("FIRST_DONE\nSECOND_SEEN"));
    // One result: usage and cost exactly as reported, as for a non-held run.
    assert_eq!(o.usage.input_tokens, Some(4));
    assert_eq!(o.usage.output_tokens, Some(227));
    assert_eq!(o.usage.cost_source.as_deref(), Some("native_reported"));
    assert!(o.usage.cost_usd.is_some());
    assert!(!o.warnings.iter().any(|w| w.contains("multi-turn")));
    // Exit before the one result: no terminal evidence at all.
    let (mut s, _) = replay_uuid_capture(Q2, 34);
    let o = s.finish(&exit0());
    assert_eq!(o.status, Status::Failed);
    assert_eq!(o.failure.unwrap().class, FailureClass::ProtocolError);
}

#[test]
fn p1_capture_without_frame_uuids_can_never_prove_idle() {
    // b-p1 wrote frames with no uuid: claude emitted no lifecycle (0 records), so no frame
    // ever `started`. The proof must fail closed rather than guess.
    let recs = load("held-p1-steer-no-uuid.wire.ndjson");
    let mut s = ClaudeHeld::new(ClaudeParser::new(None), "x".into(), U1.into());
    s.open();
    let mut idle_seen = false;
    for r in recs.iter().filter(|r| r.dir == "out") {
        s.on_stdout(&r.rec.to_string());
        idle_seen |= s.phase() == Phase::Idle;
    }
    assert!(!idle_seen);
    let o = s.finish(&exit0());
    assert_eq!(o.status, Status::Failed);
    assert_eq!(fail_code(&o), Some("held_idle_unproven"));
}

#[derive(Default)]
struct Feed {
    events: Vec<(u64, EventKind)>,
    writes: Vec<(u64, String)>,
    phases: BTreeMap<u64, Phase>,
}

impl Feed {
    fn feed(&mut self, s: &mut ClaudeHeld, src: u64, line: &str) {
        let st = s.on_stdout(line);
        self.events.extend(st.events.into_iter().map(|e| (src, e)));
        self.writes.extend(st.writes.into_iter().map(|w| (src, w)));
        self.phases.insert(src, s.phase());
    }
}

/// SYNTHETIC lifecycle record: b-p2's frames carried no uuid, so the capture has none.
fn lifecycle(id: &str, state: &str) -> String {
    json!({"type":"command_lifecycle","command_uuid":id,"state":state}).to_string()
}

#[test]
fn p2_interrupt_restart_defers_the_frame_and_judges_the_next_turn() {
    const P: &str = "55555555-5555-4555-8555-555555555555";
    const R: &str = "66666666-6666-4666-8666-666666666666";
    let recs = load("held-p2-interrupt.wire.ndjson");
    let mut s = ClaudeHeld::new(
        ClaudeParser::new(None),
        "Run the bash command `sleep 40` and then reply with exactly: NEVER".into(),
        P.into(),
    );
    let step = s.open();
    // Recorded prompt frame had no uuid; everything else must match.
    assert_eq!(
        frame_core(&step.writes[0], &["uuid"]),
        recorded_core(&recs[0].rec, &["uuid"])
    );
    let mut f = Feed::default();
    for r in recs.iter().skip(1).filter(|r| r.dir == "out") {
        if r.src > 45 {
            break;
        }
        // The recorded IN control_request sits between l.32 and l.34.
        if r.src == 34 {
            let ctl = recs.iter().find(|x| x.src == 33).unwrap();
            let restart_text = recs.iter().find(|x| x.src == 38).unwrap().rec["message"]["content"]
                .as_str()
                .unwrap()
                .to_string();
            let st = s
                .deliver(&Delivery {
                    id: R.into(),
                    text: restart_text,
                    mode: DeliveryMode::Restart,
                })
                .unwrap();
            // Exactly the recorded interrupt, and the user frame is held back.
            assert_eq!(st.writes.len(), 1);
            assert_eq!(
                frame_core(&st.writes[0], &["request_id"]),
                recorded_core(&ctl.rec, &["request_id"])
            );
            assert_ne!(s.phase(), Phase::Idle);
        }
        f.feed(&mut s, r.src, &r.rec.to_string());
        if r.src == 17 {
            // SYNTHETIC: the prompt's lifecycle (absent in the capture, see above).
            f.feed(&mut s, 17, &lifecycle(P, "queued"));
            f.feed(&mut s, 17, &lifecycle(P, "started"));
        }
        if r.src == 37 {
            // The interrupted result released exactly the held frame, equal to the IN l.38.
            assert_eq!(f.writes.len(), 1, "{:?}", f.writes);
            assert_eq!(f.writes[0].0, 37);
            let want = &recs.iter().find(|x| x.src == 38).unwrap().rec;
            assert_eq!(
                frame_core(&f.writes[0].1, &["uuid"]),
                recorded_core(want, &["uuid"])
            );
            let v: Value = serde_json::from_str(&f.writes[0].1).unwrap();
            assert_eq!(v["uuid"], R);
            // The write is a turn advance: not idle, answer cleared.
            assert_eq!(s.phase(), Phase::InTurn);
            // SYNTHETIC: lifecycle for the restart frame.
            f.feed(&mut s, 37, &lifecycle(R, "queued"));
            f.feed(&mut s, 37, &lifecycle(R, "started"));
        }
    }
    // Interrupted turn: a Notice naming the terminal reason, never an Error.
    assert!(f.events.iter().any(|(src, e)| *src == 37
        && matches!(e, EventKind::Notice { text } if text.contains("interrupted by rhand restart") && text.contains("aborted_tools"))));
    assert!(!f
        .events
        .iter()
        .any(|(_, e)| matches!(e, EventKind::Error { .. })));
    // l.37 never proved idle (a held frame existed); l.45 does.
    assert_ne!(f.phases[&37], Phase::Idle);
    assert_eq!(f.phases[&45], Phase::Idle);
    assert_eq!(s.last_turn_text(), Some("TURN2_OK"));
    let o = s.finish(&exit0());
    assert_eq!(o.status, Status::Succeeded, "judged on turn 2: {o:?}");
    assert_eq!(o.final_text.as_deref(), Some("TURN2_OK"));
    // Both turns' tokens count (the interrupted one consumed them).
    assert_eq!(o.usage.input_tokens, Some(4 + 2));
    assert_eq!(o.usage.output_tokens, Some(1067 + 83));
    let c = o.usage.cost_usd.expect("last running total");
    assert!((c - 0.008202).abs() < 1e-6, "{c}");
    // An earlier interrupted turn is not reported as a failure.
    assert!(!o.warnings.iter().any(|w| w.contains("ended in error")));
}

#[test]
fn p2_background_wake_after_idle_invalidates_and_a_new_result_re_proves() {
    const P: &str = "55555555-5555-4555-8555-555555555555";
    let recs = load("held-p2-interrupt.wire.ndjson");
    // Single-turn view of the capture: prompt, then everything after the interrupted turn is
    // replayed as-is. Use l.45 (result, idle) -> l.51 (init from a background task) -> l.57.
    let mut s = ClaudeHeld::new(ClaudeParser::new(None), "p".into(), P.into());
    s.open();
    let mut phases = BTreeMap::new();
    for r in recs.iter().skip(1).filter(|r| r.dir == "out") {
        // Only turn 2's records, with a SYNTHETIC lifecycle so the proof can be established.
        if r.src < 39 {
            continue;
        }
        if r.src == 39 {
            s.on_stdout(&lifecycle(P, "started"));
        }
        s.on_stdout(&r.rec.to_string());
        phases.insert(r.src, s.phase());
    }
    assert_eq!(phases[&45], Phase::Idle);
    assert_eq!(phases[&48], Phase::Idle, "task_updated alone is not a turn");
    assert_eq!(phases[&50], Phase::Idle);
    assert_eq!(
        phases[&51],
        Phase::InTurn,
        "init from a background wake invalidates"
    );
    assert_eq!(phases[&56], Phase::InTurn);
    assert_eq!(
        phases[&57],
        Phase::Idle,
        "only the NEW result re-proves idle"
    );
    assert_eq!(s.results_seen(), 2);
}

// ---------------------------------------------------------------------------------------
// Running-cost regression (2026-10-23): `total_cost_usd` is a running total (L2a), so a
// decrease contradicts the cumulative model. It must become unknown cost with a warning, never
// a manufactured zero delta or a known smaller run total.
//
// CONSTRUCTED result lines (SYNTHETIC): a native counter decrease cannot be produced on demand
// (L2a measured only nondecreasing totals), so these lines carry chosen `total_cost_usd`
// values. Everything else is the real session: real frames, lifecycle receipts, idle proofs.

/// Run one constructed multi-turn session; `costs[i]` is turn i's reported running total.
/// Returns (per-turn cost deltas from the Usage events, outcome).
/// One turn's cost delta and its source, from its Usage event.
type CostDelta = (Option<f64>, Option<String>);

fn cost_run(costs: &[Option<f64>]) -> (Vec<CostDelta>, Outcome) {
    let prompt_id = "00000000-0000-4000-8000-000000000001";
    let mut s = ClaudeHeld::new(ClaudeParser::new(None), "first".into(), prompt_id.into());
    s.open();
    let mut deltas = Vec::new();
    for (i, cost) in costs.iter().enumerate() {
        let id = format!("00000000-0000-4000-8000-{:012}", i + 1);
        if i > 0 {
            s.deliver(&Delivery {
                id: id.clone(),
                text: "next".into(),
                mode: DeliveryMode::Queue,
            })
            .unwrap();
        }
        s.on_stdout(&lifecycle(&id, "started"));
        let mut result = json!({
            "type": "result", "subtype": "success", "is_error": false, "result": "answer",
            "usage": {"input_tokens": 1, "output_tokens": 1,
                      "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0}
        });
        if let Some(c) = cost {
            result["total_cost_usd"] = json!(c);
        }
        for e in s.on_stdout(&result.to_string()).events {
            if let EventKind::Usage { usage, delta } = e {
                assert!(delta);
                deltas.push((usage.cost_usd, usage.cost_source));
            }
        }
        assert_eq!(s.phase(), Phase::Idle, "turn {} proved idle", i + 1);
    }
    let o = s.finish(&exit0());
    assert_eq!(o.status, Status::Succeeded, "{o:?}");
    (deltas, o)
}

fn decrease_warned(o: &Outcome) -> bool {
    o.warnings.iter().any(|w| w.contains("decreased"))
}

#[test]
fn mbd_m2_decreasing_running_total_is_unknown_cost_with_a_warning() {
    let (d, o) = cost_run(&[Some(0.10), Some(0.05)]);
    assert_eq!(d[0], (Some(0.10), Some("native_reported".into())));
    assert_eq!(d[1], (None, None), "a decrease is no zero delta");
    assert_eq!(
        o.usage.cost_usd, None,
        "the cumulative model is ambiguous: {o:?}"
    );
    assert_eq!(o.usage.cost_source, None);
    assert!(decrease_warned(&o), "{:?}", o.warnings);
}

#[test]
fn mbd_m2_decrease_across_a_missing_total_is_still_detected() {
    let (d, o) = cost_run(&[Some(0.10), None, Some(0.05)]);
    assert_eq!(d[1], (None, None));
    assert_eq!(d[2], (None, None));
    assert_eq!(o.usage.cost_usd, None, "{o:?}");
    assert_eq!(o.usage.cost_source, None);
    assert!(decrease_warned(&o), "{:?}", o.warnings);
}

#[test]
fn mbd_m2_controls_normal_and_missing_values_keep_their_meaning() {
    // Normal: delta = total2 - total1; the run's cost is the last total.
    let (d, o) = cost_run(&[Some(0.10), Some(0.15)]);
    assert!((d[1].0.unwrap() - 0.05).abs() < 1e-12);
    assert_eq!(o.usage.cost_usd, Some(0.15));
    assert_eq!(o.usage.cost_source.as_deref(), Some("native_reported"));
    assert!(!decrease_warned(&o));
    // Equal totals: a real zero-cost turn, not a decrease.
    let (d, o) = cost_run(&[Some(0.10), Some(0.10)]);
    assert_eq!(d[1].0, Some(0.0));
    assert_eq!(o.usage.cost_usd, Some(0.10));
    assert!(!decrease_warned(&o));
    // A missing final total: the run's cost is unknown.
    let (_, o) = cost_run(&[Some(0.10), None]);
    assert_eq!(o.usage.cost_usd, None);
    assert!(o
        .warnings
        .iter()
        .any(|w| w.contains("last result reported no cost")));
    // Only an intermediate total missing: the observed final total stays known.
    let (d, o) = cost_run(&[Some(0.10), None, Some(0.20)]);
    assert_eq!((d[1].0, d[2].0), (None, None), "no delta spans a gap");
    assert_eq!(o.usage.cost_usd, Some(0.20));
    assert!(!decrease_warned(&o));
    // A missing first total, then one: the final total stays known.
    let (_, o) = cost_run(&[None, Some(0.15)]);
    assert_eq!(o.usage.cost_usd, Some(0.15));
}

// Invalid-cost regression (2026-10-23): once a decrease has invalidated the running-total model,
// no LATER delta is known again either. CONSTRUCTED result lines, as above.
#[test]
fn mbe_m2_a_rise_after_a_decrease_stays_unknown() {
    let (d, o) = cost_run(&[Some(0.10), Some(0.05), Some(0.08)]);
    assert_eq!(d[1], (None, None));
    assert_eq!(d[2], (None, None), "no delta after the model broke");
    assert_eq!(o.usage.cost_usd, None);
    assert!(decrease_warned(&o), "{:?}", o.warnings);
}

#[test]
fn mbe_m2_an_equal_total_after_a_decrease_stays_unknown() {
    let (d, o) = cost_run(&[Some(0.10), Some(0.05), Some(0.05)]);
    assert_eq!(d[1], (None, None));
    assert_eq!(d[2], (None, None), "no zero delta after the model broke");
    assert_eq!(o.usage.cost_usd, None);
    assert!(decrease_warned(&o), "{:?}", o.warnings);
}
