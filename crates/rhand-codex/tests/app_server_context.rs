//! Real tokenUsage shape recorded by the R05 native probe; ordering/threshold replay is
//! deterministic because an in-flight crossing cannot be scheduled reliably against a provider.
use rhand_codex::app_server::{AppServerSession, HeldConfig};
use rhand_core::*;
use serde_json::{json, Value};

fn running(mode: Option<&str>) -> AppServerSession {
    let mut req = json!({"prompt":"OK", "harness":"codex", "mailbox":true});
    if let Some(mode) = mode {
        req["context_budget"] = json!({"max_input_tokens":100,"enforcement":mode});
    }
    let req: RunRequest = serde_json::from_value(req).unwrap();
    let mut s = AppServerSession::new(HeldConfig::from_request(&req, "prompt:test".into()));
    s.open();
    for v in [
        json!({"id":1,"result":{}}),
        json!({"id":2,"result":{"thread":{"id":"parent"}}}),
        json!({"id":3,"result":{"turn":{"id":"turn"}}}),
    ] {
        s.on_stdout(&v.to_string());
    }
    s
}
fn usage(thread: &str, turn: &str) -> Value {
    let mut v: Value =
        serde_json::from_str(include_str!("../../../fixtures/codex/context/usage.jsonl")).unwrap();
    v["params"]["threadId"] = json!(thread);
    v["params"]["turnId"] = json!(turn);
    v["params"]["tokenUsage"]["total"] =
        json!({"inputTokens":3877755,"cachedInputTokens":3000000,"outputTokens":99});
    v
}
#[test]
fn last_request_is_separate_from_cumulative_and_cache_inclusive() {
    let mut s = running(None);
    let step = s.on_stdout(&usage("parent", "turn").to_string());
    let events: Vec<Value> = step
        .events
        .iter()
        .map(|e| serde_json::to_value(e).unwrap())
        .collect();
    let e = events
        .iter()
        .find(|e| e["type"] == "context_observed")
        .expect("last-request context event");
    assert_eq!(e["observation"]["input_tokens"], 13940);
    assert_eq!(e["observation"]["cached_input_tokens"], 8064);
    assert_eq!(e["observation"]["context_window"], 258400);
    assert_eq!(e["observation"]["staleness"], "last_request");
    assert_eq!(e["observation"]["estimated"], true);
    let out = s.finish(&ExitInfo::default());
    assert_eq!(out.usage.input_tokens, Some(877755));
}
#[test]
fn crossing_interrupts_once_and_prevents_new_work_preserving_partial_text() {
    let mut s = running(Some("reactive_interrupt"));
    s.on_stdout(&json!({"method":"item/agentMessage/delta","params":{"threadId":"parent","turnId":"turn","delta":"partial"}}).to_string());
    let step = s.on_stdout(&usage("parent", "turn").to_string());
    assert_eq!(step.writes.len(), 1);
    assert_eq!(
        serde_json::from_str::<Value>(&step.writes[0]).unwrap()["method"],
        "turn/interrupt"
    );
    assert!(s
        .on_stdout(&usage("parent", "turn").to_string())
        .writes
        .is_empty());
    let error = s
        .deliver(&Delivery {
            id: "later".into(),
            text: "more".into(),
            mode: DeliveryMode::Steer,
        })
        .unwrap_err();
    assert!(
        error.to_string().contains("context_budget_exceeded"),
        "{error}"
    );
    s.on_stdout(&json!({"method":"turn/completed","params":{"threadId":"parent","turn":{"id":"turn","status":"interrupted"}}}).to_string());
    let out = s.finish(&ExitInfo {
        code: Some(0),
        ..Default::default()
    });
    assert_eq!(out.status, Status::Failed);
    assert_eq!(
        out.failure.unwrap().native_code.as_deref(),
        Some("context_budget_exceeded")
    );
    assert_eq!(out.final_text.as_deref(), Some("partial"));
    assert!(s.terminal_evidence().is_none());
}
#[test]
fn foreign_or_stale_context_cannot_interrupt_parent() {
    let mut s = running(Some("reactive_interrupt"));
    for (t, u) in [("child", "turn"), ("parent", "old")] {
        let st = s.on_stdout(&usage(t, u).to_string());
        assert!(st.writes.is_empty());
        assert!(!st
            .events
            .iter()
            .any(|e| serde_json::to_value(e).unwrap()["type"] == "context_observed"));
    }
}

#[test]
fn absent_last_request_does_not_certify_control_from_cumulative_usage() {
    let mut s = running(Some("reactive_interrupt"));
    let mut v = usage("parent", "turn");
    v["params"]["tokenUsage"]
        .as_object_mut()
        .unwrap()
        .remove("last");
    s.on_stdout(&v.to_string());
    s.on_stdout(&json!({"method":"turn/completed","params":{"threadId":"parent","turn":{"id":"turn","status":"completed"}}}).to_string());
    let out = s.finish(&ExitInfo {
        code: Some(0),
        ..Default::default()
    });
    assert_eq!(out.status, Status::Failed);
    assert_eq!(
        out.failure.unwrap().native_code.as_deref(),
        Some("context_observation_missing")
    );
}

#[test]
fn queued_work_is_rejected_at_crossing_and_never_released() {
    let mut s = running(Some("reactive_interrupt"));
    s.deliver(&Delivery {
        id: "queued".into(),
        text: "more".into(),
        mode: DeliveryMode::Queue,
    })
    .unwrap();
    let st = s.on_stdout(&usage("parent", "turn").to_string());
    assert!(st
        .receipts
        .iter()
        .any(|r| r.id == "queued" && r.kind == ReceiptKind::Rejected));
    let st=s.on_stdout(&json!({"method":"turn/completed","params":{"threadId":"parent","turn":{"id":"turn","status":"completed"}}}).to_string());
    assert!(st.writes.is_empty());
    assert!(s.terminal_evidence().is_none());
}

#[test]
fn resumed_baseline_crossing_interrupts_first_turn_once_correlated() {
    let req:RunRequest=serde_json::from_value(json!({"harness":"codex","prompt":"OK","mailbox":true,"resume":"parent","context_budget":{"max_input_tokens":100,"enforcement":"reactive_interrupt"}})).unwrap();
    let mut s = AppServerSession::new(HeldConfig::from_request(&req, "prompt:test".into()));
    s.open();
    s.on_stdout(&json!({"id":1,"result":{}}).to_string());
    s.on_stdout(&json!({"id":2,"result":{"thread":{"id":"parent"}}}).to_string());
    let baseline = s.on_stdout(&usage("parent", "old").to_string());
    assert!(baseline.writes.is_empty());
    let obs = baseline
        .events
        .iter()
        .find_map(|e| match e {
            EventKind::ContextObserved { observation } => Some(observation),
            _ => None,
        })
        .unwrap();
    assert_eq!(obs.staleness, ContextStaleness::Historical);
    let st = s.on_stdout(&json!({"id":3,"result":{"turn":{"id":"turn"}}}).to_string());
    assert!(st
        .writes
        .iter()
        .any(|w| serde_json::from_str::<Value>(w).unwrap()["method"] == "turn/interrupt"));
    assert!(s
        .finish(&ExitInfo::default())
        .failure
        .unwrap()
        .message
        .contains("historical"));
}

#[test]
fn transport_qualification_is_explicit_and_exec_has_no_control() {
    let mut req = RunRequest::default();
    let adapter = rhand_codex::Codex;
    assert_eq!(adapter.context_enforcement(&req), None);
    req.mailbox = true;
    assert_eq!(
        adapter.context_enforcement(&req),
        Some(ContextEnforcement::ReactiveInterrupt)
    );
}

#[test]
fn historical_sample_alone_cannot_certify_reactive_control() {
    let req: RunRequest = serde_json::from_value(json!({"harness":"codex","prompt":"OK","mailbox":true,"resume":"parent","context_budget":{"max_input_tokens":999999,"enforcement":"reactive_interrupt"}})).unwrap();
    let mut s = AppServerSession::new(HeldConfig::from_request(&req, "prompt:test".into()));
    s.open();
    for v in [
        json!({"id":1,"result":{}}),
        json!({"id":2,"result":{"thread":{"id":"parent"}}}),
        usage("parent", "old"),
        json!({"id":3,"result":{"turn":{"id":"turn"}}}),
        json!({"method":"turn/completed","params":{"threadId":"parent","turn":{"id":"turn","status":"completed"}}}),
    ] {
        s.on_stdout(&v.to_string());
    }
    let out = s.finish(&ExitInfo {
        code: Some(0),
        ..Default::default()
    });
    assert_eq!(
        out.failure.unwrap().native_code.as_deref(),
        Some("context_observation_missing")
    );
}

#[test]
fn missing_context_never_masks_native_failures_or_pre_turn_crashes() {
    for (code, class, retryable) in [
        ("unauthorized", FailureClass::Auth, false),
        ("rateLimitExceeded", FailureClass::RateLimit, true),
        ("badRequest", FailureClass::InvalidRequest, false),
    ] {
        let mut s = running(Some("reactive_interrupt"));
        let native = json!({"message":"native request refused","codexErrorInfo":code});
        s.on_stdout(&json!({"method":"error","params":{"threadId":"parent","turnId":"turn","error":native,"willRetry":false}}).to_string());
        s.on_stdout(&json!({"method":"turn/completed","params":{"threadId":"parent","turn":{"id":"turn","status":"failed","error":native}}}).to_string());
        let out = s.finish(&ExitInfo {
            code: Some(0),
            ..Default::default()
        });
        let f = out.failure.unwrap();
        assert_eq!(f.class, class, "{f:?}");
        assert_eq!(f.retryable, retryable);
        assert_eq!(f.native_code.as_deref(), Some(code));
    }
    for refusal in [false, true] {
        let mut s = AppServerSession::new(HeldConfig {
            context_budget: Some(ContextBudget {
                max_input_tokens: 100,
                enforcement: ContextEnforcement::ReactiveInterrupt,
            }),
            ..Default::default()
        });
        s.open();
        if refusal {
            s.on_stdout(&json!({"id":1,"result":{}}).to_string());
            s.on_stdout(&json!({"id":2,"error":{"code":401,"message":"unauthorized: authentication required"}}).to_string());
        }
        let out = s.finish(&ExitInfo {
            code: Some(101),
            ..Default::default()
        });
        assert_eq!(
            out.failure.unwrap().class,
            if refusal {
                FailureClass::Auth
            } else {
                FailureClass::HarnessCrash
            }
        );
    }
}

#[test]
fn context_interrupt_is_owned_without_a_protocol_error() {
    let mut s = running(Some("reactive_interrupt"));
    s.on_stdout(&usage("parent", "turn").to_string());
    let st=s.on_stdout(&json!({"method":"turn/completed","params":{"threadId":"parent","turn":{"id":"turn","status":"interrupted"}}}).to_string());
    assert!(
        !st.events.iter().any(
            |e| matches!(e,EventKind::Error{failure} if failure.class==FailureClass::ProtocolError)
        ),
        "{:?}",
        st.events
    );
    assert!(st.events.iter().any(|e|matches!(e,EventKind::Notice{text} if text.contains("rhand") && text.contains("context_budget_exceeded"))));
}

#[test]
fn completion_after_crossing_stays_failed_for_both_interrupt_reply_shapes() {
    for refused in [false, true] {
        let mut s = running(Some("reactive_interrupt"));
        let crossing = s.on_stdout(&usage("parent", "turn").to_string());
        let interrupt: Value = serde_json::from_str(&crossing.writes[0]).unwrap();
        s.on_stdout(&json!({"method":"item/completed","params":{"threadId":"parent","turnId":"turn","item":{"type":"agentMessage","phase":"final_answer","text":"racing final answer"}}}).to_string());
        s.on_stdout(&json!({"method":"turn/completed","params":{"threadId":"parent","turn":{"id":"turn","status":"completed"}}}).to_string());
        let reply = if refused {
            json!({"id":interrupt["id"],"error":{"code":-32000,"message":"turn already completed"}})
        } else {
            json!({"id":interrupt["id"],"result":{}})
        };
        s.on_stdout(&reply.to_string());
        assert!(s.abort().is_none());
        let out = s.finish(&ExitInfo {
            code: Some(0),
            ..Default::default()
        });
        assert_eq!(out.status, Status::Failed);
        assert_eq!(
            out.failure.unwrap().native_code.as_deref(),
            Some("context_budget_exceeded")
        );
        assert_eq!(out.final_text.as_deref(), Some("racing final answer"));
        assert!(s.terminal_evidence().is_none());
    }
}

#[test]
fn refused_pending_start_after_crossing_does_not_wait_for_an_unknown_turn() {
    let mut s = running(Some("reactive_interrupt"));
    s.on_stdout(&json!({"method":"turn/completed","params":{"threadId":"parent","turn":{"id":"turn","status":"completed"}}}).to_string());
    let start = s
        .deliver(&Delivery {
            id: "next".into(),
            text: "more".into(),
            mode: DeliveryMode::Queue,
        })
        .unwrap();
    let start: Value = serde_json::from_str(&start.writes[0]).unwrap();
    s.on_stdout(&usage("parent", "turn").to_string());
    let st = s.on_stdout(
        &json!({"id":start["id"],"error":{"code":-32000,"message":"turn rejected"}}).to_string(),
    );
    assert!(st.writes.is_empty());
    assert_eq!(
        s.phase(),
        Phase::Idle,
        "a refused start cannot yield an interrupt target"
    );
    assert!(s.abort().is_none());
}

#[test]
fn context_abort_never_recovers_text_from_an_earlier_turn() {
    let mut s = running(Some("reactive_interrupt"));
    s.on_stdout(&json!({"method":"item/completed","params":{"threadId":"parent","turnId":"turn","item":{"type":"agentMessage","phase":"final_answer","text":"earlier answer"}}}).to_string());
    s.on_stdout(&json!({"method":"turn/completed","params":{"threadId":"parent","turn":{"id":"turn","status":"completed"}}}).to_string());
    let start = s
        .deliver(&Delivery {
            id: "next".into(),
            text: "more".into(),
            mode: DeliveryMode::Queue,
        })
        .unwrap();
    let start: Value = serde_json::from_str(&start.writes[0]).unwrap();
    s.on_stdout(&json!({"id":start["id"],"result":{"turn":{"id":"next-turn"}}}).to_string());
    let crossing = s.on_stdout(&usage("parent", "next-turn").to_string());
    let interrupt: Value = serde_json::from_str(&crossing.writes[0]).unwrap();
    s.on_stdout(
        &json!({"id":interrupt["id"],"error":{"code":-32000,"message":"interrupt refused"}})
            .to_string(),
    );
    assert!(s.abort().is_some());
    let out = s.finish(&ExitInfo {
        signal: Some(15),
        ..Default::default()
    });
    assert_eq!(out.final_text, None);
}
