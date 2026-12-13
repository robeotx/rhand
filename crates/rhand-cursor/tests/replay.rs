//! Replays every fixture in fixtures/cursor/ (all synthetic, doc-derived) through the parser.

use rhand_core::*;
use rhand_cursor::Cursor;
use std::path::{Path, PathBuf};

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/cursor")
}

fn replay_with(name: &str, exit: ExitInfo, extra: &[&str]) -> (Vec<EventKind>, Outcome) {
    let text =
        std::fs::read_to_string(fixtures().join(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
    let req = RunRequest {
        prompt: "x".into(),
        harness: "cursor".into(),
        extra_args: extra.iter().map(|s| s.to_string()).collect(),
        ..Default::default()
    };
    let mut p = Cursor.parser(&req);
    let mut events = Vec::new();
    for line in text.lines() {
        events.extend(p.on_stdout(line));
    }
    (events, p.finish(&exit))
}

fn replay(name: &str, code: i32) -> (Vec<EventKind>, Outcome) {
    replay_with(
        name,
        ExitInfo {
            code: Some(code),
            ..Default::default()
        },
        &[],
    )
}

fn has(events: &[EventKind], pred: impl Fn(&EventKind) -> bool) -> bool {
    events.iter().any(pred)
}

#[test]
fn every_fixture_replays_and_success_implies_terminal_evidence() {
    for e in std::fs::read_dir(fixtures()).unwrap() {
        let p = e.unwrap().path();
        if p.extension().and_then(|x| x.to_str()) != Some("ndjson") {
            continue;
        }
        let name = p.file_name().unwrap().to_str().unwrap().to_string();
        let extra: &[&str] = if name.contains("partial") {
            &["--stream-partial-output"]
        } else {
            &[]
        };
        let (events, out) = replay_with(
            &name,
            ExitInfo {
                code: Some(0),
                ..Default::default()
            },
            extra,
        );
        let text = std::fs::read_to_string(&p).unwrap();
        let native_success = text.lines().any(|l| {
            let v: serde_json::Value = serde_json::from_str(l).unwrap_or_default();
            v["type"] == "result" && v["is_error"] == false && v["subtype"] == "success"
        });
        assert_eq!(
            out.status == Status::Succeeded,
            native_success,
            "{name}: {out:?}"
        );
        assert_eq!(out.failure.is_none(), native_success, "{name}");
        assert!(
            !has(&events, |e| matches!(e, EventKind::Unknown { .. })
                && name != "synthetic-function-tool.ndjson"),
            "{name}"
        );
    }
}

#[test]
fn doc_example_success_maps_session_tools_and_final_answer() {
    let (events, out) = replay("synthetic-doc-example.ndjson", 0);
    let sid = "c6b62c6f-7ead-4fd6-9922-e952131177ff";
    assert_eq!(out.status, Status::Succeeded);
    assert_eq!(out.native_session_id.as_deref(), Some(sid));
    assert_eq!(out.billing_evidence.as_deref(), Some("apiKeySource: login"));
    // init.model is a display name, never reported as served model; no usage is invented.
    assert_eq!(out.served_model, None);
    assert_eq!(out.usage, Usage::default());
    assert!(has(
        &events,
        |e| matches!(e, EventKind::SessionStarted { model: Some(m), cwd: Some(_), .. } if m == "Claude 4 Sonnet")
    ));
    assert!(has(
        &events,
        |e| matches!(e, EventKind::UserMessage { text } if text == "Read README.md and create a summary")
    ));
    assert!(has(
        &events,
        |e| matches!(e, EventKind::ToolCall { name, input, call_id: Some(_) }
        if name == "read" && input["path"] == "README.md")
    ));
    assert!(has(
        &events,
        |e| matches!(e, EventKind::ToolResult { output, is_error: false, .. }
        if output.starts_with("# Project"))
    ));
    assert!(has(
        &events,
        |e| matches!(e, EventKind::ToolCall { name, input, .. }
        if name == "write" && input["path"] == "summary.txt")
    ));
    assert!(has(
        &events,
        |e| matches!(e, EventKind::ToolResult { output, is_error: false, .. }
        if output.contains("linesCreated"))
    ));
    assert!(has(&events, |e| matches!(e, EventKind::TurnCompleted {})));
    // Native result is the three segments glued together; the last segment is the answer.
    assert_eq!(
        out.final_text.as_deref(),
        Some("Done! I've created the summary in summary.txt")
    );
    assert!(out
        .warnings
        .iter()
        .any(|w| w.contains("last of 3 assistant segments")));
}

#[test]
fn exit_code_is_not_evidence_either_way() {
    let (_, out) = replay("synthetic-doc-example.ndjson", 1);
    assert_eq!(out.status, Status::Succeeded);
    let (_, out) = replay("synthetic-no-result.ndjson", 0);
    assert_eq!(out.status, Status::Failed);
    assert_eq!(out.failure.unwrap().class, FailureClass::ProtocolError);
    let (_, out) = replay("synthetic-no-result.ndjson", 137);
    let f = out.failure.unwrap();
    assert_eq!(f.class, FailureClass::HarnessCrash);
    assert_eq!(f.native_code.as_deref(), Some("137"));
}

#[test]
fn no_result_with_not_authenticated_stderr_is_auth() {
    let exit = ExitInfo {
        code: Some(1),
        stderr_tail: "Error: Not authenticated. Run `agent login`.".into(),
        ..Default::default()
    };
    let (_, out) = replay_with("synthetic-no-result.ndjson", exit, &[]);
    let f = out.failure.unwrap();
    assert_eq!(f.class, FailureClass::Auth);
    assert_eq!(f.source, "stderr");
}

#[test]
fn error_result_is_never_success_and_is_classified_from_its_message() {
    let (events, out) = replay("synthetic-result-error.ndjson", 1);
    assert_eq!(out.status, Status::Failed);
    let f = out.failure.unwrap();
    assert_eq!(f.class, FailureClass::Auth);
    assert_eq!(f.native_code.as_deref(), Some("error"));
    assert!(f.message.contains("Not authenticated"));
    assert_eq!(out.billing_evidence.as_deref(), Some("apiKeySource: flag"));
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, EventKind::Error { .. }))
            .count(),
        1
    );
}

#[test]
fn function_tool_envelope_parses_name_and_json_arguments() {
    let (events, out) = replay("synthetic-function-tool.ndjson", 0);
    assert_eq!(out.status, Status::Succeeded);
    assert!(has(
        &events,
        |e| matches!(e, EventKind::ToolCall { name, input, .. }
        if name == "run_terminal_cmd" && input["command"] == "ls")
    ));
    // A completion without a documented result is surfaced, not turned into output.
    assert!(has(
        &events,
        |e| matches!(e, EventKind::Unknown { native_type } if native_type.contains("no result"))
    ));
    assert_eq!(out.final_text.as_deref(), Some("Listed."));
}

#[test]
fn partial_stream_keeps_only_true_deltas_and_uses_native_result() {
    let (events, out) = replay_with(
        "synthetic-partial-stream.ndjson",
        ExitInfo {
            code: Some(0),
            ..Default::default()
        },
        &["--stream-partial-output"],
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
    assert_eq!(deltas, vec!["Hel", "lo"]);
    assert!(!has(&events, |e| matches!(
        e,
        EventKind::AssistantText { .. }
    )));
    assert_eq!(out.final_text.as_deref(), Some("Hello"));
    assert_eq!(
        out.warnings,
        vec![rhand_cursor::PROMPT_ARGV_WARNING.to_string()],
        "only the argv warning"
    );
}

#[test]
fn non_json_stdout_is_a_notice_and_a_warning_not_a_crash() {
    let req = RunRequest {
        prompt: "x".into(),
        harness: "cursor".into(),
        ..Default::default()
    };
    let mut p = Cursor.parser(&req);
    let evs = p.on_stdout("not json at all");
    assert!(matches!(&evs[0], EventKind::Notice { text } if text.contains("non-JSON")));
    let out = p.finish(&ExitInfo {
        code: Some(0),
        ..Default::default()
    });
    assert_eq!(out.status, Status::Failed);
    assert!(out.warnings.iter().any(|w| w.contains("non-JSON")));
}
