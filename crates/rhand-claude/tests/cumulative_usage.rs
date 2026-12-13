use rhand_claude::{Claude, ClaudeHeld, ClaudeParser};
use rhand_core::*;
use serde_json::{json, Value};

fn capture() -> Vec<Value> {
    // Multi-turn behavior cannot be forced by a prompt; replay real terminal usage records.
    include_str!("../../../fixtures/claude/cumulative-usage.ndjson")
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn assert_cumulative(usage: &Usage) {
    assert_eq!(usage.input_tokens, Some(140));
    assert_eq!(usage.output_tokens, Some(53110));
    assert_eq!(usage.cache_read_tokens, Some(10058860));
    assert_eq!(usage.cache_write_tokens, Some(204546));
    assert_eq!(usage.reasoning_tokens, Some(21720));
    assert!((usage.cost_usd.unwrap() - 4.7109).abs() < 1e-10);
    assert_eq!(usage.cost_source.as_deref(), Some("native_reported"));
}

#[test]
fn replay_real_terminal_usage_has_the_cumulative_cost_scope() {
    let mut parser = Claude.parser(&RunRequest::default());
    for record in capture() {
        let events = parser.on_stdout(&record.to_string());
        let reported = events
            .iter()
            .find_map(|event| match event {
                EventKind::Usage {
                    usage,
                    delta: false,
                } => Some(usage),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            reported.output_tokens,
            record["modelUsage"]["claude-opus-5-5"]["outputTokens"].as_u64()
        );
    }
    let out = parser.finish(&ExitInfo {
        code: Some(0),
        ..Default::default()
    });
    assert_eq!(out.status, Status::Succeeded);
    assert_cumulative(&out.usage);
}

#[test]
fn replay_real_held_terminals_do_not_sum_cumulative_snapshots_twice() {
    let id = "00000000-0000-4000-8000-000000000001";
    let mut held = ClaudeHeld::new(ClaudeParser::new(None), "prompt".into(), id.into());
    held.open();
    held.on_stdout(
        &json!({"type":"command_lifecycle","command_uuid":id,"state":"started"}).to_string(),
    );
    for (index, record) in capture().into_iter().enumerate() {
        let step = held.on_stdout(&record.to_string());
        let usage = step
            .events
            .iter()
            .find_map(|event| match event {
                EventKind::Usage { usage, delta } => {
                    assert!(*delta, "held events remain per-turn deltas");
                    Some(usage)
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(
            usage.output_tokens,
            record["usage"]["output_tokens"].as_u64()
        );
        assert_eq!(usage.input_tokens, record["usage"]["input_tokens"].as_u64());
        if index == 0 {
            let next = "00000000-0000-4000-8000-000000000002";
            held.deliver(&Delivery {
                id: next.into(),
                text: "continue".into(),
                mode: DeliveryMode::Queue,
            })
            .unwrap();
            held.on_stdout(
                &json!({"type":"command_lifecycle","command_uuid":next,"state":"started"})
                    .to_string(),
            );
        }
    }
    let out = held.finish(&ExitInfo {
        code: Some(0),
        ..Default::default()
    });
    assert_eq!(out.status, Status::Succeeded);
    assert_cumulative(&out.usage);
}

#[test]
fn held_cumulative_snapshot_adds_only_in_flight_partial_usage() {
    // Interrupted partial snapshots cannot be induced reliably; extend the real result shape.
    let mut held = ClaudeHeld::new(
        ClaudeParser::new(None),
        "prompt".into(),
        "00000000-0000-4000-8000-000000000001".into(),
    );
    held.on_stdout(&json!({"type":"system","subtype":"init","session_id":"parent"}).to_string());
    for record in capture() {
        held.on_stdout(&record.to_string());
    }
    held.on_stdout(
        &json!({"type":"assistant","session_id":"parent","parent_tool_use_id":null,
        "message":{"id":"partial","model":"claude-opus-5-5","content":[],"usage":{
            "input_tokens":3,"output_tokens":5,"cache_read_input_tokens":7,
            "cache_creation_input_tokens":11,"output_tokens_details":{"thinking_tokens":2}}}})
        .to_string(),
    );
    let out = held.finish(&ExitInfo {
        cancelled: true,
        ..Default::default()
    });
    assert_eq!(out.usage.input_tokens, Some(143));
    assert_eq!(out.usage.output_tokens, Some(53115));
    assert_eq!(out.usage.cache_read_tokens, Some(10058867));
    assert_eq!(out.usage.cache_write_tokens, Some(204557));
    assert_eq!(out.usage.reasoning_tokens, Some(21722));
    assert!(out.usage.cost_usd.is_none());
}

#[test]
fn model_totals_sum_all_models_and_never_borrow_turn_thinking() {
    // Synthetic missing-field/multiple-model seam; no deterministic native prompt produces it.
    let mut record = capture().pop().unwrap();
    let mut extra = record["modelUsage"]["claude-opus-5-5"].clone();
    extra.as_object_mut().unwrap().remove("thinkingTokens");
    record["modelUsage"]["other-model"] = extra;
    let mut parser = Claude.parser(&RunRequest::default());
    parser.on_stdout(&record.to_string());
    let out = parser.finish(&ExitInfo {
        code: Some(0),
        ..Default::default()
    });
    assert_eq!(out.usage.input_tokens, Some(280));
    assert_eq!(out.usage.output_tokens, Some(106220));
    assert_eq!(out.usage.cache_read_tokens, Some(20117720));
    assert_eq!(out.usage.cache_write_tokens, Some(409092));
    assert!(out.usage.reasoning_tokens.is_none());
}

#[test]
fn absent_model_usage_keeps_last_turn_behavior() {
    let mut record = capture().pop().unwrap();
    record.as_object_mut().unwrap().remove("modelUsage");
    let mut parser = Claude.parser(&RunRequest::default());
    parser.on_stdout(&record.to_string());
    let out = parser.finish(&ExitInfo {
        code: Some(0),
        ..Default::default()
    });
    assert_eq!(out.usage.output_tokens, Some(2073));
    assert_eq!(out.usage.reasoning_tokens, Some(296));
    assert!((out.usage.cost_usd.unwrap() - 4.7109).abs() < 1e-10);
}

#[test]
fn cumulative_held_usage_keeps_cost_decrease_guard() {
    // Synthetic decrease: native cost drops cannot be induced on demand.
    let mut held = ClaudeHeld::new(
        ClaudeParser::new(None),
        "prompt".into(),
        "00000000-0000-4000-8000-000000000001".into(),
    );
    let mut records = capture();
    records[1]["total_cost_usd"] = json!(1.0);
    for record in records {
        held.on_stdout(&record.to_string());
    }
    let out = held.finish(&ExitInfo {
        code: Some(0),
        ..Default::default()
    });
    assert_eq!(out.usage.output_tokens, Some(53110));
    assert!(out.usage.cost_usd.is_none());
    assert!(out.usage.cost_source.is_none());
    assert!(out
        .warnings
        .iter()
        .any(|warning| warning.contains("decreased")));
}
