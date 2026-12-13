//! Recorded ordering cannot be triggered on demand; this sanitized replay isolates ownership.
use rhand_codex::app_server::{AppServerSession, HeldConfig};
use rhand_core::*;
use serde_json::{json, Value};

const INCIDENT: &str = include_str!("../../../fixtures/codex/scope/incident.jsonl");
const PARENT: &str = "01a1b6fc-c580-7d63-8b0f-dc8ff277bb3e";

#[test]
fn incident_child_terminal_cannot_settle_parent() {
    let mut s = AppServerSession::new(HeldConfig::default());
    s.open();
    for line in INCIDENT.lines() {
        s.on_stdout(line);
    }
    let out = s.finish(&ExitInfo {
        code: Some(0),
        ..Default::default()
    });
    assert_eq!(
        s.phase(),
        Phase::InTurn,
        "child must not prove idle; outcome: {out:?}"
    );
    assert_eq!(out.native_session_id.as_deref(), Some(PARENT));
    assert_eq!(out.status, Status::Failed);
    assert!(out.final_text.is_none());
    assert!(s.terminal_evidence().is_none());
}

const TURN: &str = "01a1b6fc-c86b-77b3-891e-60862d4c29bb";
const CHILD: &str = "01a1b6ff-067a-7b00-be55-94a24296690e";
fn feed(s: &mut AppServerSession, v: Value) -> Step {
    s.on_stdout(&v.to_string())
}
fn end(thread: &str, turn: &str) -> Value {
    json!({"method":"turn/completed","params":{"threadId":thread,"turn":{"id":turn,"status":"completed"}}})
}
fn answer(thread: &str, turn: &str, text: &str) -> Value {
    json!({"method":"item/completed","params":{"threadId":thread,"turnId":turn,"item":{"type":"agentMessage","text":text,"phase":"final_answer"}}})
}
fn running() -> AppServerSession {
    let mut s = AppServerSession::new(HeldConfig::default());
    s.open();
    for line in INCIDENT.lines().take(4) {
        s.on_stdout(line);
    }
    s
}
fn finish(s: &mut AppServerSession) -> Outcome {
    s.finish(&ExitInfo {
        code: Some(0),
        ..Default::default()
    })
}

#[test]
fn child_finishes_then_parent_text_terminal_and_usage_win() {
    let mut s = AppServerSession::new(HeldConfig::default());
    s.open();
    for line in INCIDENT.lines() {
        let st = s.on_stdout(line);
        assert!(!st.events.iter().any(|e| matches!(
            e,
            EventKind::AssistantText { .. } | EventKind::TurnCompleted {}
        )));
    }
    assert_eq!(s.phase(), Phase::InTurn);
    feed(&mut s, answer(PARENT, TURN, "synthetic parent answer"));
    let st = feed(&mut s, end(PARENT, TURN));
    assert_eq!(
        st.events
            .iter()
            .filter(|e| matches!(e, EventKind::TurnCompleted {}))
            .count(),
        1
    );
    assert_eq!(s.phase(), Phase::Idle);
    let evidence = s.terminal_evidence().unwrap();
    assert!(
        evidence.contains(PARENT)
            && evidence.contains(TURN)
            && evidence.contains("stdout.native:12"),
        "{evidence}"
    );
    let out = finish(&mut s);
    assert_eq!(out.status, Status::Succeeded);
    assert_eq!(out.final_text.as_deref(), Some("synthetic parent answer"));
    assert_eq!(out.usage.input_tokens, Some(9));
}

#[test]
fn child_errors_usage_and_receipts_cannot_contaminate_parent_even_with_matching_turn_id() {
    let mut s = running();
    let delivery = Delivery {
        id: "mail-1".into(),
        text: "synthetic mail".into(),
        mode: DeliveryMode::Steer,
    };
    s.deliver(&delivery).unwrap();
    feed(&mut s, json!({"id":4,"result":{"turnId":TURN}}));
    let user = json!({"method":"item/started","params":{"threadId":CHILD,"turnId":TURN,"item":{"type":"userMessage","clientId":"mail-1","content":[]}}});
    for v in [
        user.clone(),
        json!({"method":"error","params":{"threadId":CHILD,"turnId":TURN,"error":{"message":"synthetic error"},"willRetry":false}}),
        json!({"method":"thread/tokenUsage/updated","params":{"threadId":CHILD,"turnId":TURN,"tokenUsage":{"total":{"inputTokens":999,"outputTokens":999}}}}),
        answer(CHILD, TURN, "synthetic foreign answer"),
        end(CHILD, TURN),
    ] {
        let st = feed(&mut s, v);
        assert!(st.receipts.is_empty());
        assert!(
            st.events
                .iter()
                .all(|e| matches!(e, EventKind::Notice { .. })),
            "{:?}",
            st.events
        );
        assert_eq!(s.phase(), Phase::InTurn);
    }
    let mut user = user;
    user["params"]["threadId"] = json!(PARENT);
    let st = feed(&mut s, user);
    assert_eq!(st.receipts.len(), 1);
    assert_eq!(st.receipts[0].kind, ReceiptKind::Consumed);
    feed(&mut s, answer(PARENT, TURN, "synthetic parent answer"));
    feed(&mut s, end(PARENT, TURN));
    let out = finish(&mut s);
    assert_eq!(out.status, Status::Succeeded);
    assert_eq!(out.usage, Usage::default());
}

#[test]
fn missing_thread_or_turn_is_ambiguous_and_cannot_prove_terminal() {
    for field in ["threadId", "turn"] {
        let mut s = running();
        let mut v = end(PARENT, TURN);
        v["params"].as_object_mut().unwrap().remove(field);
        feed(&mut s, v);
        let mut v = answer(PARENT, TURN, "synthetic unowned answer");
        v["params"].as_object_mut().unwrap().remove("turnId");
        feed(&mut s, v);
        assert_eq!(s.phase(), Phase::InTurn);
        let out = finish(&mut s);
        assert_eq!(out.status, Status::Failed);
        assert!(out.final_text.is_none());
        let f = out.failure.unwrap();
        assert!(
            f.message.contains("ownership is ambiguous") && f.message.contains("stdout.native:5"),
            "{f:?}"
        );
    }
}

#[test]
fn early_notifications_wait_for_correlated_thread_response_not_first_thread_seen() {
    let mut s = AppServerSession::new(HeldConfig::default());
    s.open();
    let records: Vec<Value> = INCIDENT
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    feed(&mut s, records[0].clone());
    for v in [
        json!({"method":"thread/started","params":{"thread":{"id":CHILD}}}),
        records[6].clone(),
        records[8].clone(),
        records[9].clone(),
        records[3].clone(),
    ] {
        let st = feed(&mut s, v);
        assert!(st.events.is_empty());
        assert_eq!(s.phase(), Phase::Opening);
    }
    let st = feed(&mut s, records[1].clone());
    assert!(st.events.iter().any(
        |e| matches!(e,EventKind::SessionStarted{native_session_id:Some(id),..} if id==PARENT)
    ));
    assert!(!st.events.iter().any(|e| matches!(
        e,
        EventKind::AssistantText { .. } | EventKind::TurnCompleted {}
    )));
    feed(&mut s, records[2].clone());
    feed(&mut s, answer(PARENT, TURN, "synthetic parent answer"));
    feed(&mut s, end(PARENT, TURN));
    assert_eq!(finish(&mut s).status, Status::Succeeded);
}

#[test]
fn early_notification_buffer_is_bounded_and_failure_teaches_the_fix() {
    let mut s = AppServerSession::new(HeldConfig::default());
    s.open();
    for _ in 0..257 {
        feed(&mut s, end(CHILD, TURN));
    }
    assert_eq!(s.phase(), Phase::Closed);
    let out = finish(&mut s);
    assert!(out
        .failure
        .unwrap()
        .message
        .contains("256 notifications / 1 MiB"));
}

#[test]
fn reordered_and_duplicate_old_turns_cannot_replace_latest_idle_proof() {
    let mut s = running();
    feed(&mut s, answer(PARENT, TURN, "synthetic first answer"));
    feed(&mut s, end(PARENT, TURN));
    s.deliver(&Delivery {
        id: "mail-2".into(),
        text: "synthetic next".into(),
        mode: DeliveryMode::Queue,
    })
    .unwrap();
    feed(
        &mut s,
        json!({"id":4,"result":{"turn":{"id":"parent-next"}}}),
    );
    feed(
        &mut s,
        answer(PARENT, "parent-next", "synthetic latest answer"),
    );
    feed(&mut s, end(PARENT, "parent-next"));
    for v in [
        end(PARENT, TURN),
        json!({"method":"turn/started","params":{"threadId":PARENT,"turn":{"id":TURN}}}),
        answer(PARENT, TURN, "synthetic stale answer"),
        json!({"method":"error","params":{"threadId":PARENT,"turnId":TURN,"error":{"message":"synthetic stale error"}}}),
        json!({"method":"thread/tokenUsage/updated","params":{"threadId":PARENT,"turnId":TURN,"tokenUsage":{"total":{"inputTokens":999,"outputTokens":999}}}}),
    ] {
        feed(&mut s, v);
    }
    let out = finish(&mut s);
    assert_eq!(out.status, Status::Succeeded);
    assert_eq!(out.final_text.as_deref(), Some("synthetic latest answer"));
    assert_eq!(out.usage, Usage::default());
}

#[test]
fn stateless_recovery_cannot_promote_child_or_unattributed_user_items_to_consumed() {
    use rhand_codex::Codex;
    for thread in [CHILD, PARENT] {
        let v = json!({"method":"item/started","params":{"threadId":thread,"turnId":TURN,"item":{"type":"userMessage","clientId":"mail-1","content":[]}}});
        assert!(Codex.held_receipts(WireDir::Out, &v.to_string()).is_empty());
    }
}

#[test]
fn buffered_answer_terminal_and_receipt_keep_original_native_source_lines() {
    let mut s = running();
    feed(&mut s, end(PARENT, TURN));
    s.deliver(&Delivery {
        id: "mail-early".into(),
        text: "synthetic queue".into(),
        mode: DeliveryMode::Queue,
    })
    .unwrap();
    // Native ordering cannot be forced on demand: items/end precede the turn RPC reply.
    feed(
        &mut s,
        json!({"method":"item/started","params":{"threadId":PARENT,"turnId":"early-turn","item":{"type":"userMessage","clientId":"mail-early","content":[]}}}),
    );
    feed(
        &mut s,
        answer(PARENT, "early-turn", "synthetic early answer"),
    );
    feed(&mut s, end(PARENT, "early-turn"));
    let st = feed(
        &mut s,
        json!({"id":4,"result":{"turn":{"id":"early-turn"}}}),
    );
    let answer_index = st
        .events
        .iter()
        .position(|e| matches!(e, EventKind::AssistantText { .. }))
        .unwrap();
    let terminal_index = st
        .events
        .iter()
        .position(|e| matches!(e, EventKind::TurnCompleted {}))
        .unwrap();
    assert_eq!(st.event_sources.get(&answer_index), Some(&7));
    assert_eq!(st.event_sources.get(&terminal_index), Some(&8));
    let receipt_index = st
        .receipts
        .iter()
        .position(|r| r.kind == ReceiptKind::Consumed)
        .unwrap();
    assert_eq!(st.receipt_sources.get(&receipt_index), Some(&6));
    assert!(s.terminal_evidence().unwrap().contains("stdout.native:8"));
}

#[test]
fn thread_identity_failure_names_method_expected_and_actual() {
    for resume in [None, Some(PARENT.to_string())] {
        let method = if resume.is_some() {
            "thread/resume"
        } else {
            "thread/start"
        };
        let actual = if resume.is_some() { CHILD } else { "" };
        let mut s = AppServerSession::new(HeldConfig {
            resume: resume.clone(),
            ..Default::default()
        });
        s.open();
        feed(&mut s, json!({"id":1,"result":{}}));
        let st = feed(&mut s, json!({"id":2,"result":{"thread":{"id":actual}}}));
        assert!(st.close_input);
        let out = finish(&mut s);
        assert_eq!(out.status, Status::Failed);
        assert!(out.native_session_id.is_none());
        let failure = out.failure.unwrap();
        assert_eq!(failure.class, FailureClass::ProtocolError);
        assert!(
            failure
                .message
                .contains(&format!("codex {method} answered thread {actual:?}")),
            "{}",
            failure.message
        );
        assert!(
            failure.message.contains(&format!("expected {resume:?}")),
            "{}",
            failure.message
        );
        assert!(
            failure
                .message
                .contains("will not attribute another thread's events"),
            "{}",
            failure.message
        );
    }
}

#[test]
fn prior_ambiguous_terminal_does_not_mask_later_owned_turn_crash() {
    for resolve_before_next_turn in [false, true] {
        let mut s = running();
        let mut ambiguous = end(PARENT, TURN);
        ambiguous["params"]
            .as_object_mut()
            .unwrap()
            .remove("threadId");
        feed(&mut s, ambiguous);
        if resolve_before_next_turn {
            feed(&mut s, end(PARENT, TURN));
            assert_eq!(s.phase(), Phase::Idle);
        }
        feed(
            &mut s,
            json!({"method":"turn/started","params":{"threadId":PARENT,"turn":{"id":"next-owned-turn"}}}),
        );
        let out = s.finish(&ExitInfo {
            code: Some(1),
            ..Default::default()
        });
        let f = out.failure.unwrap();
        assert_eq!(f.native_code.as_deref(), Some("turn_in_flight"), "{f:?}");
        assert!(!f.message.contains("ownership is ambiguous"), "{f:?}");
    }
}
