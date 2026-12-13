//! Replays every fixture in fixtures/muse through the live parser.

use rhand_core::*;
use rhand_muse::parse::MuseParser;
use std::path::PathBuf;

fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/muse")
}

fn replay_with(name: &str, schema: bool, exit: ExitInfo) -> (Vec<EventKind>, Outcome) {
    let text = std::fs::read_to_string(fixtures().join(name)).unwrap();
    let mut p = MuseParser::new(schema, Some("test billing evidence".into()));
    let events: Vec<EventKind> = text.lines().flat_map(|l| p.on_stdout(l)).collect();
    let out = p.finish(&exit);
    (events, out)
}

fn exit(code: i32) -> ExitInfo {
    ExitInfo {
        code: Some(code),
        ..Default::default()
    }
}

fn replay(name: &str, code: i32) -> (Vec<EventKind>, Outcome) {
    replay_with(name, false, exit(code))
}

#[test]
fn echo_success_real_capture() {
    // Real `muse exec --json --provider echo "say hi"` (1.4.11). The echo provider's reminder
    // child tasks FAIL ("provider does not support base instructions") yet the run completed:
    // task.lifecycle.failed must not fail the run.
    let (events, out) = replay("echo-success.ndjson", 0);
    assert_eq!(out.status, Status::Succeeded);
    assert_eq!(out.final_text.as_deref(), Some("echo: say hi"));
    assert_eq!(
        out.native_session_id.as_deref(),
        Some("01a161fc-d78b-7f63-b146-72ed74db77f9")
    );
    assert!(out.failure.is_none());
    assert_eq!(
        out.served_model, None,
        "echo reports model:null; never copy the requested/configured model"
    );
    assert!(matches!(events[0], EventKind::SessionStarted { .. }));
    assert!(events
        .iter()
        .any(|e| matches!(e, EventKind::TurnCompleted {})));
    assert!(events
        .iter()
        .any(|e| matches!(e, EventKind::TextDelta { text } if text == "echo: say hi")));
    assert!(events
        .iter()
        .any(|e| matches!(e, EventKind::UserMessage { text } if text == "say hi")));
    // models[] had one entry with all-zero counters: passed through verbatim.
    assert_eq!(out.usage.input_tokens, Some(0));
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, EventKind::Unknown { .. })),
        "{events:?}"
    );
}

#[test]
fn model_unavailable_real_capture() {
    // Real run on the meta provider where the account had no access to the model. Exit 1.
    let (events, out) = replay("real-model-unavailable.ndjson", 1);
    assert_eq!(out.status, Status::Failed);
    let f = out.failure.expect("failure");
    assert_eq!(f.class, FailureClass::ModelUnavailable);
    assert_eq!(f.source, "stream");
    assert_eq!(f.native_code.as_deref(), Some("http_404"));
    assert!(!f.retryable);
    assert!(f.message.contains("muse-wonder-full-1.0"));
    assert_eq!(
        out.served_model, None,
        "configured model must not be reported as served"
    );
    assert_eq!(
        out.native_session_id.as_deref(),
        Some("01a161fd-4570-75e0-b64b-67eae356d515")
    );
    assert!(events.iter().any(|e| matches!(e, EventKind::Error { .. })));
    assert!(!events
        .iter()
        .any(|e| matches!(e, EventKind::TurnCompleted {})));
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, EventKind::Unknown { .. })),
        "{events:?}"
    );
}

#[test]
fn meta_success_current_capture() {
    let (events, out) = replay("meta-success-1.4.14.ndjson", 0);
    assert_eq!(out.status, Status::Succeeded);
    assert_eq!(out.final_text.as_deref(), Some("OK"));
    assert_eq!(out.served_model.as_deref(), Some("muse-spark-1.3"));
    assert_eq!(out.usage.input_tokens, Some(30707));
    assert_eq!(out.usage.output_tokens, Some(15));
    assert_eq!(out.usage.reasoning_tokens, Some(5));
    assert!(out.billing_evidence.unwrap().contains("used_percent"));
    assert!(events
        .iter()
        .any(|event| matches!(event, EventKind::TurnCompleted {})));
}

#[test]
fn meta_capture_scrubs_embedded_correlation_ids_consistently() {
    let text = std::fs::read_to_string(fixtures().join("meta-success-1.4.14.ndjson")).unwrap();
    for record in text
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
    {
        let payload = &record["payload"];
        if let Some(key) = payload
            .pointer("/event/idempotency_key")
            .and_then(|v| v.as_str())
        {
            assert_eq!(
                key,
                format!(
                    "model:{}:{}",
                    payload["command_id"].as_str().unwrap(),
                    payload["task_id"].as_str().unwrap()
                )
            );
        }
        if let Some(facets) = payload
            .pointer("/event/details/facets")
            .and_then(|v| v.as_array())
        {
            for facet in facets {
                if let Some(id) = facet
                    .pointer("/detail/response_id")
                    .and_then(|v| v.as_str())
                {
                    assert_eq!(id, "resp_scrubbed_0001");
                }
            }
        }
    }
}

#[test]
fn synthetic_success_reports_usage_and_served_model() {
    let (events, out) = replay("synthetic-success-meta.ndjson", 0);
    assert_eq!(out.status, Status::Succeeded);
    assert_eq!(out.final_text.as_deref(), Some("pong"));
    assert_eq!(out.served_model.as_deref(), Some("muse-spark-1.2"));
    assert_eq!(out.usage.input_tokens, Some(120));
    assert_eq!(out.usage.output_tokens, Some(7));
    assert_eq!(out.usage.cache_read_tokens, Some(4));
    assert_eq!(out.usage.reasoning_tokens, Some(3));
    assert_eq!(
        out.usage.cost_usd, None,
        "muse reports no cost; none is manufactured"
    );
    assert_eq!(
        out.billing_evidence.as_deref(),
        Some("test billing evidence")
    );
    let deltas: Vec<_> = events
        .iter()
        .filter_map(|e| {
            if let EventKind::TextDelta { text } = e {
                Some(text.as_str())
            } else {
                None
            }
        })
        .collect();
    assert_eq!(deltas, ["po", "ng"]);
}

#[test]
fn structured_output_from_final_text() {
    let (_, out) = replay_with("synthetic-success-schema.ndjson", true, exit(0));
    assert_eq!(out.status, Status::Succeeded);
    assert_eq!(
        out.structured_output,
        Some(serde_json::json!({"codeword": "AGX_OK"}))
    );
    // Same stream, but schema requested and text is not JSON -> warning, no invented value.
    let (_, out) = replay_with("synthetic-success-meta.ndjson", true, exit(0));
    assert_eq!(out.structured_output, None);
    assert_eq!(out.warnings.len(), 1);
}

#[test]
fn usage_limit_gets_reset_only_from_native_allowance() {
    // Quota exhaustion cannot be requested on demand; allowance keys come from the real
    // 1.4.14 Meta success capture, while exhaustion and failure wording remain synthetic.
    let (events, out) = replay("synthetic-usage-limit.ndjson", 1);
    let f = out.failure.unwrap();
    assert_eq!(f.class, FailureClass::UsageLimit);
    assert_eq!(f.reset_at.as_deref(), Some("2026-10-22T06:20:00.000Z"));
    assert!(out.billing_evidence.unwrap().contains("allowance"));
    assert!(
        events.iter().any(|e| matches!(e, EventKind::Retry { .. })),
        "429 attempt is retry evidence"
    );
}

#[test]
fn overloaded_and_auth_are_typed() {
    let (_, out) = replay("synthetic-overloaded.ndjson", 1);
    let f = out.failure.unwrap();
    assert_eq!(f.class, FailureClass::Overloaded);
    assert!(f.retryable);
    let (_, out) = replay("synthetic-auth.ndjson", 1);
    let f = out.failure.unwrap();
    assert_eq!(f.class, FailureClass::Auth);
    assert!(!f.retryable);
    assert_eq!(f.native_code.as_deref(), Some("http_401"));
}

#[test]
fn cancelled_terminal_is_cancelled_not_failed() {
    let (_, out) = replay("synthetic-cancelled.ndjson", 1);
    assert_eq!(out.status, Status::Cancelled);
    assert_eq!(out.failure.unwrap().class, FailureClass::Cancelled);
}

#[test]
fn truncated_stream_is_never_success_even_on_exit_0() {
    for code in [0, 1] {
        let (_, out) = replay("synthetic-truncated.ndjson", code);
        assert_eq!(out.status, Status::Failed, "exit {code}");
        assert_eq!(out.failure.unwrap().class, FailureClass::ProtocolError);
    }
}

#[test]
fn completed_with_nonzero_exit_is_conflicting_evidence() {
    let (_, out) = replay("echo-success.ndjson", 1);
    assert_eq!(out.status, Status::Failed);
    assert_eq!(out.failure.unwrap().class, FailureClass::ProtocolError);
}

#[test]
fn unknown_records_are_surfaced_not_dropped() {
    let (events, out) = replay("synthetic-unknown-record.ndjson", 0);
    assert_eq!(out.status, Status::Succeeded);
    assert!(events.iter().any(|e| matches!(e, EventKind::Unknown { native_type } if native_type == "tool.execution.started")));
}

#[test]
fn no_stream_uses_stderr_for_usage_errors() {
    // Real: `muse exec --reasoning-effort none` on the meta provider -> exit 2, empty stdout.
    let mut p = MuseParser::new(false, None);
    let out = p.finish(&ExitInfo {
        code: Some(2),
        stderr_tail: "--reasoning-effort none is not supported with --provider meta; choose minimal|low|medium|high|xhigh|max|ultra\nusage: muse exec [OPTIONS] [PROMPT] (run `muse exec --help` for options)\n".into(),
        ..Default::default()
    });
    assert_eq!(out.status, Status::Failed);
    let f = out.failure.unwrap();
    assert_eq!(f.class, FailureClass::InvalidRequest);
    assert_eq!(f.source, "stderr");
    assert!(f.message.contains("choose minimal"));
    // Exit 1 with only the final stderr line (Muse 1.4.0 behavior) is typed from that line.
    let mut p = MuseParser::new(false, None);
    let out = p.finish(&ExitInfo {
        code: Some(1),
        stderr_tail: "muse: noise\nrun ended with Failed: model `x` does not exist or you lack access [request_id=r]\n".into(),
        ..Default::default()
    });
    assert_eq!(out.failure.unwrap().class, FailureClass::ModelUnavailable);
}

#[test]
fn malformed_lines_are_notices() {
    let mut p = MuseParser::new(false, None);
    let ev = p.on_stdout("not json at all");
    assert!(matches!(ev[0], EventKind::Notice { .. }));
}

fn tool_fixture(name: &str) -> (Vec<EventKind>, Outcome) {
    let text = std::fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name),
    )
    .unwrap();
    let mut parser = MuseParser::new(false, None);
    let events = text
        .lines()
        .flat_map(|line| parser.on_stdout(line))
        .collect();
    (events, parser.finish(&exit(0)))
}

#[test]
fn recorded_sandbox_failure_is_visible_without_failing_the_native_turn() {
    let (events, outcome) = tool_fixture("shell-sandbox-failed.ndjson");
    assert_eq!(outcome.status, Status::Succeeded);
    let calls: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            EventKind::ToolCall {
                call_id,
                name,
                input,
            } => Some((call_id, name, input)),
            _ => None,
        })
        .collect();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].1, "bash");
    assert!(
        calls[0].2.is_null(),
        "native lifecycle does not report tool arguments"
    );
    let results: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            EventKind::ToolResult {
                call_id,
                output,
                is_error,
            } => Some((call_id, output, is_error)),
            _ => None,
        })
        .collect();
    assert_eq!(
        results.len(),
        1,
        "lifecycle output and tool.result are the same result"
    );
    assert_eq!(calls[0].0, results[0].0);
    assert!(*results[0].2);
    assert!(results[0].1.contains("RTM_NEWADDR"));
    assert!(events.iter().any(|e| matches!(e, EventKind::Notice { text } if text.contains("likely cause") && text.contains("investigation host only"))));
    assert!(events
        .iter()
        .any(|e| matches!(e, EventKind::Notice { text } if text.contains("tool started"))));
    assert!(events
        .iter()
        .any(|e| matches!(e, EventKind::Notice { text } if text.contains("AppArmor"))));
    assert!(outcome
        .warnings
        .iter()
        .any(|w| w.contains("all observed tools failed in the native sandbox")));
}

#[test]
fn recorded_yolo_shell_success_is_not_a_native_sandbox_claim() {
    let (events, outcome) = tool_fixture("shell-yolo-success.ndjson");
    assert_eq!(outcome.status, Status::Succeeded);
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(
                e,
                EventKind::ToolResult {
                    is_error: false,
                    ..
                }
            ))
            .count(),
        1
    );
    assert!(!outcome.warnings.iter().any(|w| w.contains("sandbox")));
}

#[test]
fn recorded_unadmitted_proposal_is_visible_immediately_and_at_eof() {
    let (events, outcome) = tool_fixture("shell-pending.ndjson");
    assert!(events.iter().any(|e| matches!(e, EventKind::Notice { text } if text.contains("tool proposed") && text.contains("approval"))));
    assert_eq!(outcome.status, Status::Failed);
    assert!(outcome.warnings.iter().any(|w| w.contains("pending=1")));
}

#[test]
fn rejected_tool_is_not_a_failure_or_a_background_rejection() {
    // Tool denial is not reproducible without a model turn; lifecycle shape is from
    // m2r2 native lines 46-47 (reminder rejection). The tool kind/reason are synthetic.
    let mut parser = MuseParser::new(false, None);
    for (id, kind) in [
        ("tool-1", "tool.bash"),
        ("reminder-1", "reminder.agent.skill-reminder"),
    ] {
        parser.on_stdout(&serde_json::json!({"payload_type":"task.lifecycle.proposed", "payload":{"task_id":id,"event":{"task_kind":kind}}}).to_string());
        let events = parser.on_stdout(&serde_json::json!({"payload_type":"task.lifecycle.rejected", "payload":{"task_id":id,"event":{"reason":"approval denied"}}}).to_string());
        assert_tool_pairing(&events);
        if id == "tool-1" {
            assert!(events.iter().any(
                |e| matches!(e, EventKind::Notice { text } if text.contains("tool rejected"))
            ));
        }
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, EventKind::ToolResult { is_error: true, .. }))
                .count(),
            usize::from(id == "tool-1")
        );
    }
    parser.on_stdout(r#"{"payload_type":"run.terminal.completed","payload":{"text":"OK"}}"#);
    let outcome = parser.finish(&exit(0));
    assert_eq!(outcome.status, Status::Succeeded);
    assert!(outcome.warnings.iter().any(|w| w.contains("rejected=1")));
    assert!(!outcome.warnings.iter().any(|w| w.contains("AppArmor")));
}

#[test]
fn non_json_final_output_waits_for_the_native_task_outcome() {
    // A plain-text tool error is not reliably triggerable on demand. Native output,
    // final_result and failed shapes are taken from the recorded lifecycle fixtures.
    let mut parser = MuseParser::new(false, None);
    let record = |ty: &str, event: serde_json::Value| {
        serde_json::json!({"payload_type":ty,"payload":{"task_id":"task-1","event":event}})
            .to_string()
    };
    parser.on_stdout(&record(
        "task.lifecycle.proposed",
        serde_json::json!({"task_kind":"tool.read_file"}),
    ));
    let output = "not readable 🐎".repeat(400);
    let events = parser.on_stdout(&record(
        "task.lifecycle.output",
        serde_json::json!({"final_result":true,"chunk":output}),
    ));
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, EventKind::ToolResult { .. })),
        "output alone does not evidence success"
    );
    let events = parser.on_stdout(&record(
        "task.lifecycle.failed",
        serde_json::json!({"reason":"read failed"}),
    ));
    assert!(events.iter().any(|e| matches!(e, EventKind::ToolResult { output, is_error: true, .. } if output.contains("not readable") && output.chars().count() < 2200)));
}

#[test]
fn quoted_sandbox_error_in_a_file_is_not_a_shell_diagnosis() {
    let mut parser = MuseParser::new(false, None);
    let events = parser.on_stdout(&serde_json::json!({"payload_type":"tool.result","payload":{"call_id":"read-1","correlation_facts":{"tool_name":"read_file","outcome":"success"},"text":"bwrap: loopback: Failed RTM_NEWADDR: Operation not permitted"}}).to_string());
    assert!(events.iter().any(|e| matches!(
        e,
        EventKind::ToolResult {
            is_error: false,
            ..
        }
    )));
    assert!(!events
        .iter()
        .any(|e| matches!(e, EventKind::Notice { text } if text.contains("AppArmor"))));
}

fn assert_tool_pairing(events: &[EventKind]) {
    let mut calls = std::collections::BTreeSet::new();
    for event in events {
        match event {
            EventKind::ToolCall { call_id, input, .. } => {
                assert!(input.is_null());
                assert!(
                    calls.insert(call_id.as_deref().expect("paired calls need an id")),
                    "duplicate ToolCall"
                );
            }
            EventKind::ToolResult { call_id, .. } => {
                assert!(
                    calls.contains(call_id.as_deref().expect("paired results need an id")),
                    "result lacks a preceding matching call"
                );
            }
            _ => {}
        }
    }
}

fn lifecycle(
    parser: &mut MuseParser,
    phase: &str,
    id: &str,
    event: serde_json::Value,
) -> Vec<EventKind> {
    parser.on_stdout(&serde_json::json!({"payload_type":format!("task.lifecycle.{phase}"),"payload":{"task_id":id,"event":event}}).to_string())
}

fn native_tool_result(parser: &mut MuseParser, call_id: &str, outcome: &str) -> Vec<EventKind> {
    parser.on_stdout(&serde_json::json!({"payload_type":"tool.result","payload":{"call_id":call_id,"correlation_facts":{"tool_name":"bash","outcome":outcome},"text":"fixture tool output"}}).to_string())
}

#[test]
fn failed_before_scheduling_has_a_stable_paired_task_id() {
    // Synthetic ordering: recorded captures do not contain failure before scheduling.
    let mut parser = MuseParser::new(false, None);
    let mut events = lifecycle(
        &mut parser,
        "proposed",
        "early",
        serde_json::json!({"task_kind":"tool.bash"}),
    );
    events.extend(lifecycle(
        &mut parser,
        "failed",
        "early",
        serde_json::json!({"reason":"could not schedule"}),
    ));
    events.extend(lifecycle(
        &mut parser,
        "scheduled",
        "early",
        serde_json::json!({"idempotency_key":"tool:native-early"}),
    ));
    events.extend(native_tool_result(&mut parser, "native-early", "failure"));
    assert_tool_pairing(&events);
    let ids: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            EventKind::ToolResult { call_id, .. } => call_id.as_deref(),
            _ => None,
        })
        .collect();
    assert_eq!(ids, ["task:early"]);
}

#[test]
fn reordered_results_merge_without_duplicate_events_or_phantom_pending_tasks() {
    // Ordering variants are synthetic; the envelopes/fields come from recorded fixtures.
    for order in ["proposed-first", "result-first", "ambiguous-unbound"] {
        let mut parser = MuseParser::new(false, None);
        let mut events = Vec::new();
        if order != "result-first" {
            events.extend(lifecycle(
                &mut parser,
                "proposed",
                "one",
                serde_json::json!({"task_kind":"tool.bash"}),
            ));
        }
        if order == "ambiguous-unbound" {
            events.extend(lifecycle(
                &mut parser,
                "proposed",
                "two",
                serde_json::json!({"task_kind":"tool.bash"}),
            ));
        }
        events.extend(native_tool_result(&mut parser, "native-one", "failure"));
        if order == "result-first" {
            events.extend(lifecycle(
                &mut parser,
                "proposed",
                "one",
                serde_json::json!({"task_kind":"tool.bash"}),
            ));
        }
        events.extend(lifecycle(
            &mut parser,
            "scheduled",
            "one",
            serde_json::json!({"idempotency_key":"tool:native-one"}),
        ));
        events.extend(lifecycle(
            &mut parser,
            "scheduled",
            "one",
            serde_json::json!({"idempotency_key":"tool:native-one"}),
        ));
        events.extend(lifecycle(
            &mut parser,
            "output",
            "one",
            serde_json::json!({"final_result":true,"chunk":"fixture tool output"}),
        ));
        events.extend(lifecycle(
            &mut parser,
            "failed",
            "one",
            serde_json::json!({"reason":"fixture failure"}),
        ));
        events.extend(native_tool_result(&mut parser, "native-one", "failure"));
        assert_tool_pairing(&events);
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, EventKind::ToolResult { .. }))
                .count(),
            1,
            "{order}"
        );
        let outcome = parser.finish(&exit(0));
        let pending = usize::from(order == "ambiguous-unbound");
        let warning = outcome.warnings.join(" ");
        assert!(
            warning.contains(&format!("tasks={} ", 1 + pending)),
            "{order}: {warning}"
        );
        assert!(
            warning.contains(&format!("pending={pending}")),
            "{order}: {warning}"
        );
    }
}

#[test]
fn lifecycle_failure_survives_a_conflicting_success_result() {
    let mut parser = MuseParser::new(false, None);
    let mut events = lifecycle(
        &mut parser,
        "proposed",
        "one",
        serde_json::json!({"task_kind":"tool.bash"}),
    );
    events.extend(lifecycle(
        &mut parser,
        "scheduled",
        "one",
        serde_json::json!({"idempotency_key":"tool:native-one"}),
    ));
    events.extend(lifecycle(
        &mut parser,
        "failed",
        "one",
        serde_json::json!({"reason":"fixture failure"}),
    ));
    events.extend(native_tool_result(&mut parser, "native-one", "success"));
    assert!(events.iter().any(
        |e| matches!(e, EventKind::Notice { text } if text.contains("conflicting tool outcomes"))
    ));
    let warning = parser.finish(&exit(0)).warnings.join(" ");
    assert!(warning.contains("failed=1"), "{warning}");
    assert!(warning.contains("succeeded=0"), "{warning}");
}

#[test]
fn cancelled_is_a_distinct_tool_outcome_including_structured_output() {
    for structured_output in [false, true] {
        let mut parser = MuseParser::new(false, None);
        let mut events = lifecycle(
            &mut parser,
            "proposed",
            "cancelled",
            serde_json::json!({"task_kind":"tool.bash"}),
        );
        if structured_output {
            events.extend(lifecycle(&mut parser, "output", "cancelled", serde_json::json!({"final_result":true,"chunk":r#"{"terminal_status":"cancelled","exit_code":1}"#})));
        }
        events.extend(lifecycle(
            &mut parser,
            "cancelled",
            "cancelled",
            serde_json::json!({"reason":"operator cancelled"}),
        ));
        assert_tool_pairing(&events);
        assert!(events
            .iter()
            .any(|e| matches!(e, EventKind::Notice { text } if text.contains("tool cancelled"))));
        let warning = parser.finish(&exit(0)).warnings.join(" ");
        assert!(warning.contains("cancelled=1"), "{warning}");
        assert!(warning.contains("failed=0"), "{warning}");
    }
}

#[test]
fn pending_means_no_terminal_outcome_record_even_after_start_or_unknown_result() {
    for result in [false, true] {
        let mut parser = MuseParser::new(false, None);
        lifecycle(
            &mut parser,
            "proposed",
            "running",
            serde_json::json!({"task_kind":"tool.bash"}),
        );
        lifecycle(
            &mut parser,
            "scheduled",
            "running",
            serde_json::json!({"idempotency_key":"tool:native-running"}),
        );
        lifecycle(&mut parser, "started", "running", serde_json::json!({}));
        if result {
            native_tool_result(&mut parser, "native-running", "unknown");
        }
        let warning = parser.finish(&exit(0)).warnings.join(" ");
        assert!(
            warning.contains("pending=1 (no terminal outcome record)"),
            "{warning}"
        );
    }
}
