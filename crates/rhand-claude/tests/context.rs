//! Replays metadata from a real Claude 2.1.319 response: no provider mock.
use rhand_claude::parse::ClaudeParser;
use rhand_core::{EventKind, StreamParser};
#[test]
fn last_request_input_includes_cache_write_and_read_but_child_does_not_count() {
    let native = include_str!("../../../fixtures/claude/context/assistant.jsonl").trim();
    let mut p = ClaudeParser::new(None);
    let events = p.on_stdout(native);
    let obs = events
        .iter()
        .find_map(|e| match e {
            EventKind::ContextObserved { observation } => Some(observation),
            _ => None,
        })
        .expect("context observation");
    assert_eq!(obs.input_tokens, 44882);
    assert_eq!(obs.output_tokens, 4);
    assert_eq!(obs.request_id.as_deref(), Some("request"));
    assert!(obs.context_window.is_none());
    let mut child: serde_json::Value = serde_json::from_str(native).unwrap();
    child["parent_tool_use_id"] = serde_json::json!("child");
    assert!(!p
        .on_stdout(&child.to_string())
        .iter()
        .any(|e| matches!(e, EventKind::ContextObserved { .. })));
}

#[test]
fn only_matching_parent_result_can_enrich_reported_window() {
    let native = include_str!("../../../fixtures/claude/context/assistant.jsonl").trim();
    let mut p = ClaudeParser::new(None);
    p.on_stdout(native);
    let model: serde_json::Value = serde_json::from_str(native).unwrap();
    let mut result = serde_json::json!({"type":"result","session_id":"parent","parent_tool_use_id":"child","modelUsage":{}});
    result["modelUsage"][model["message"]["model"].as_str().unwrap()] =
        serde_json::json!({"contextWindow":1000000});
    assert!(!p
        .on_stdout(&result.to_string())
        .iter()
        .any(|e| matches!(e, EventKind::ContextObserved { .. })));
    result["parent_tool_use_id"] = serde_json::Value::Null;
    let events = p.on_stdout(&result.to_string());
    let obs = events
        .iter()
        .find_map(|e| match e {
            EventKind::ContextObserved { observation } => Some(observation),
            _ => None,
        })
        .unwrap();
    assert_eq!(obs.context_window, Some(1000000));
    assert_eq!(obs.input_tokens, 44882);
}

#[test]
fn repeated_request_snapshots_and_window_enrichment_do_not_repeat_observations() {
    let native = include_str!("../../../fixtures/claude/context/assistant.jsonl").trim();
    let mut p = ClaudeParser::new(None);
    let count = |events: Vec<EventKind>| {
        events
            .iter()
            .filter(|e| matches!(e, EventKind::ContextObserved { .. }))
            .count()
    };
    assert_eq!(count(p.on_stdout(native)), 1);
    assert_eq!(
        count(p.on_stdout(native)),
        0,
        "repeated content block for the same native request"
    );
    let mut next: serde_json::Value = serde_json::from_str(native).unwrap();
    next["message"]["usage"]["output_tokens"] = serde_json::json!(5);
    assert_eq!(
        count(p.on_stdout(&next.to_string())),
        1,
        "changed usage is new evidence"
    );
    let model = next["message"]["model"].as_str().unwrap();
    let result = serde_json::json!({"type":"result","session_id":"parent","modelUsage":{model:{"contextWindow":1000000}}});
    assert_eq!(count(p.on_stdout(&result.to_string())), 1);
    assert_eq!(
        count(p.on_stdout(&result.to_string())),
        0,
        "identical window enrichment"
    );
    assert_eq!(
        count(p.on_stdout(&next.to_string())),
        0,
        "a repeated message must not drop the enriched window"
    );
    next["message"]["id"] = serde_json::json!("next-request");
    assert_eq!(count(p.on_stdout(&next.to_string())), 1);
}

#[test]
fn real_prompt_too_long_result_has_context_exhausted_code() {
    use rhand_core::{ExitInfo, FailureClass, Status};
    let mut parser = ClaudeParser::new(None);
    for line in include_str!("../../../fixtures/claude/context-exhausted.ndjson").lines() {
        parser.on_stdout(line);
    }
    let outcome = parser.finish(&ExitInfo {
        code: Some(1),
        ..Default::default()
    });
    assert_eq!(outcome.status, Status::Failed);
    let failure = outcome.failure.unwrap();
    assert_eq!(failure.class, FailureClass::ContextOverflow);
    assert_eq!(failure.native_code.as_deref(), Some("context_exhausted"));
    assert!(failure.message.contains("Prompt is too long"));
}
