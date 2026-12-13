//! Replays real captures and synthetic fixtures through the Gemini adapter.

use rhand_core::*;
use rhand_gemini::{Gemini, GeminiSessions};
use std::path::PathBuf;

fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/gemini")
}

struct Replay {
    events: Vec<EventKind>,
    outcome: Outcome,
}

fn replay(name: &str, exit_code: i32) -> Replay {
    let dir = fixtures();
    let stdout = std::fs::read_to_string(dir.join(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
    let stderr_path = dir.join(name.replace(".ndjson", ".stderr.txt"));
    let stderr = std::fs::read_to_string(&stderr_path).unwrap_or_default();
    let mut p = Gemini.parser(&RunRequest::default());
    let mut events = Vec::new();
    for line in stdout.lines() {
        events.extend(p.on_stdout(line));
    }
    for line in stderr.lines() {
        events.extend(p.on_stderr(line));
    }
    let outcome = p.finish(&ExitInfo {
        code: Some(exit_code),
        stderr_tail: stderr,
        ..Default::default()
    });
    Replay { events, outcome }
}

fn class(r: &Replay) -> FailureClass {
    r.outcome.failure.as_ref().expect("expected failure").class
}

#[test]
fn success_assembles_text_usage_session_and_served_model() {
    let r = replay("synthetic-success.ndjson", 0);
    let o = &r.outcome;
    assert_eq!(o.status, Status::Succeeded);
    assert_eq!(o.final_text.as_deref(), Some("AGX_OK"));
    assert_eq!(
        o.native_session_id.as_deref(),
        Some("5a1e0000-0000-4000-8000-000000000001")
    );
    assert_eq!(o.served_model.as_deref(), Some("gemini-2.5-flash-lite"));
    assert_eq!(o.usage.input_tokens, Some(1030));
    assert_eq!(o.usage.cache_read_tokens, Some(4000));
    assert_eq!(o.usage.output_tokens, Some(4));
    assert!(
        matches!(&r.events[0], EventKind::SessionStarted { model: Some(m), .. } if m == "gemini-2.5-flash-lite")
    );
    assert!(
        matches!(&r.events[1], EventKind::UserMessage { text } if text == "Reply with exactly: AGX_OK")
    );
    assert!(r
        .events
        .iter()
        .any(|e| matches!(e, EventKind::AssistantText { text } if text == "AGX_OK")));
    assert_eq!(
        r.events
            .iter()
            .filter(|e| matches!(e, EventKind::TextDelta { .. }))
            .count(),
        2
    );
    assert!(matches!(r.events.last(), Some(EventKind::TurnCompleted {})));
}

#[test]
fn tool_use_maps_calls_results_and_final_segment() {
    let r = replay("synthetic-tool-use.ndjson", 0);
    let o = &r.outcome;
    assert_eq!(o.status, Status::Succeeded);
    assert_eq!(o.final_text.as_deref(), Some("The output was: agx-tool"));
    assert_eq!(o.served_model.as_deref(), Some("gemini-2.5-flash"));
    assert!(o.warnings.iter().any(|w| w.contains("several models")));
    let call = r.events.iter().find_map(|e| match e {
        EventKind::ToolCall {
            call_id,
            name,
            input,
        } => Some((call_id.clone(), name.clone(), input.clone())),
        _ => None,
    });
    let (id, name, input) = call.expect("tool call");
    assert_eq!(name, "run_shell_command");
    assert_eq!(input["command"], "echo agx-tool");
    assert!(r.events.iter().any(|e| matches!(e,
        EventKind::ToolResult { call_id, output, is_error: false } if *call_id == id && output == "agx-tool")));
    // Deltas before the tool call are flushed as a complete block first.
    let pos_text = r
        .events
        .iter()
        .position(|e| matches!(e, EventKind::AssistantText { text } if text == "Running it now."))
        .unwrap();
    let pos_call = r
        .events
        .iter()
        .position(|e| matches!(e, EventKind::ToolCall { .. }))
        .unwrap();
    assert!(pos_text < pos_call);
}

#[test]
fn usage_limit_is_typed_without_manufactured_reset() {
    let r = replay("synthetic-usage-limit.ndjson", 1);
    assert_eq!(r.outcome.status, Status::Failed);
    let f = r.outcome.failure.as_ref().unwrap();
    assert_eq!(f.class, FailureClass::UsageLimit);
    assert_eq!(f.native_code.as_deref(), Some("TerminalQuotaError"));
    assert_eq!(f.source, "stream");
    assert_eq!(f.reset_at, None);
}

#[test]
fn rate_limit_is_retryable_with_reset_from_native_delay() {
    let r = replay("synthetic-rate-limit.ndjson", 1);
    let f = r.outcome.failure.as_ref().unwrap();
    assert_eq!(f.class, FailureClass::RateLimit);
    assert!(f.retryable);
    assert!(f.reset_at.is_some());
    assert!(r
        .events
        .iter()
        .any(|e| matches!(e, EventKind::Error { .. })));
}

#[test]
fn overloaded_and_model_not_found() {
    let r = replay("synthetic-overloaded.ndjson", 1);
    assert_eq!(class(&r), FailureClass::Overloaded);
    assert!(r.outcome.failure.as_ref().unwrap().retryable);
    let r = replay("synthetic-model-not-found.ndjson", 1);
    assert_eq!(class(&r), FailureClass::ModelUnavailable);
}

#[test]
fn exit_zero_without_result_is_protocol_error_and_unknowns_are_kept() {
    let r = replay("synthetic-no-result.ndjson", 0);
    assert_eq!(r.outcome.status, Status::Failed);
    assert_eq!(class(&r), FailureClass::ProtocolError);
    assert!(r.events.iter().any(
        |e| matches!(e, EventKind::Unknown { native_type } if native_type == "future_record")
    ));
    assert!(r
        .events
        .iter()
        .any(|e| matches!(e, EventKind::Notice { text } if text.contains("non-JSON"))));
    // Partial text is still surfaced, but never as success.
    assert_eq!(r.outcome.final_text.as_deref(), Some("partial"));
}

#[test]
fn real_auth_failure_is_typed_from_stderr() {
    // Real capture: gemini 0.42.0 with an oauth-personal free-tier login prints
    // nothing on stdout, a stack trace on stderr, and exits 1.
    let r = replay("real-auth-ineligible-tier.ndjson", 1);
    assert!(r.events.is_empty());
    let f = r.outcome.failure.as_ref().unwrap();
    assert_eq!(f.class, FailureClass::Auth);
    assert_eq!(f.source, "stderr");
    assert!(f.message.contains("IneligibleTierError"), "{}", f.message);
}

#[test]
fn real_auth_failure_keeps_actionable_message_after_startup_notice() {
    let baseline = replay("real-auth-ineligible-tier.ndjson", 1);
    let expected = baseline.outcome.failure.unwrap();
    let captured =
        std::fs::read_to_string(fixtures().join("real-auth-ineligible-tier.stderr.txt")).unwrap();
    // Synthetic leading notice exercises selection; the auth diagnostic is a real capture.
    let stderr = format!("[WARN] Startup diagnostics are enabled.\n{captured}");
    let mut parser = Gemini.parser(&RunRequest::default());
    for line in stderr.lines() {
        parser.on_stderr(line);
    }
    let outcome = parser.finish(&ExitInfo {
        code: Some(1),
        stderr_tail: stderr,
        ..Default::default()
    });
    let failure = outcome.failure.unwrap();
    assert_eq!(failure.class, expected.class);
    assert_eq!(failure.retryable, expected.retryable);
    assert_eq!(failure.source, expected.source);
    assert_eq!(failure.native_code, expected.native_code);
    assert_eq!(failure.reset_at, expected.reset_at);
    assert!(
        failure.message.contains("IneligibleTierError"),
        "{}",
        failure.message
    );
    assert!(
        failure.message.contains("migrate to the Antigravity suite"),
        "{}",
        failure.message
    );
    assert!(failure.message.chars().count() <= 500);
}

#[test]
fn real_bad_flag_is_invalid_request() {
    let r = replay("real-invalid-approval-mode.ndjson", 1);
    assert_eq!(class(&r), FailureClass::InvalidRequest);
}

#[test]
fn crash_without_any_evidence_is_harness_crash() {
    let mut p = Gemini.parser(&RunRequest::default());
    let o = p.finish(&ExitInfo {
        code: Some(139),
        ..Default::default()
    });
    assert_eq!(o.failure.unwrap().class, FailureClass::HarnessCrash);
}

// ---------- sessions ----------

fn reader() -> GeminiSessions {
    GeminiSessions::new(fixtures().join("sessions/tmp"))
}

#[test]
fn list_is_newest_first_and_honors_cwd_and_limit() {
    let all = reader().list(&SessionFilter::default()).unwrap();
    let ids: Vec<&str> = all.iter().map(|s| s.native_session_id.as_str()).collect();
    assert_eq!(
        ids,
        vec![
            "5a1e0008-0000-4000-8000-000000000008", // updated 05:10:04 via $set
            "8c949800-dd8f-4c5c-bb9d-3e2f7b5594da",
            "306a6dc8-5076-4728-b23a-0aef3a34d63e",
        ]
    );
    assert_eq!(
        all[0].updated_at.as_deref(),
        Some("2026-10-22T05:10:04.000Z")
    );
    assert_eq!(all[0].title.as_deref(), Some("run echo agx-tool"));
    assert_eq!(all[0].cwd.as_deref(), Some("/work/demo"));

    let demo = reader()
        .list(&SessionFilter {
            cwd: Some("/work/demo".into()),
            limit: 0,
        })
        .unwrap();
    assert_eq!(demo.len(), 2);
    let one = reader()
        .list(&SessionFilter {
            cwd: None,
            limit: 1,
        })
        .unwrap();
    assert_eq!(one.len(), 1);
}

#[test]
fn find_by_prefix() {
    let s = reader().find("306a6dc8").unwrap().expect("found");
    assert!(s.path.ends_with("session-2026-03-28T00-04-306a6dc8.json"));
    assert!(reader().find("nope").unwrap().is_none());
}

#[test]
fn read_jsonl_applies_updates_and_rewinds_with_source_accounting() {
    let r = reader();
    let s = r.find("5a1e0008").unwrap().unwrap();
    let t = r.read(&s).unwrap();
    assert_eq!(
        t.stats,
        ReadStats {
            lines: 12,
            parsed: 9,
            unknown: 2,
            malformed: 1
        }
    );
    assert_eq!(
        t.stats.lines,
        t.stats.parsed + t.stats.unknown + t.stats.malformed
    );
    let kinds: Vec<(Option<u64>, &str)> = t
        .events
        .iter()
        .map(|e| {
            (
                e.src,
                match &e.kind {
                    EventKind::SessionStarted { .. } => "session",
                    EventKind::UserMessage { .. } => "user",
                    EventKind::Thinking { .. } => "thinking",
                    EventKind::ToolCall { .. } => "tool_call",
                    EventKind::ToolResult { .. } => "tool_result",
                    EventKind::AssistantText { .. } => "text",
                    EventKind::Usage { .. } => "usage",
                    EventKind::Unknown { .. } => "unknown",
                    _ => "other",
                },
            )
        })
        .collect();
    assert_eq!(
        kinds,
        vec![
            (Some(1), "session"),
            (Some(2), "user"),
            // g1 last written on line 5 (the re-push that added tokens).
            (Some(5), "thinking"),
            (Some(5), "tool_call"),
            (Some(5), "tool_result"),
            (Some(5), "usage"),
            // g2 was rewound away; g3 survives.
            (Some(8), "text"),
            (Some(8), "usage"),
            (Some(9), "unknown"),
            (Some(10), "unknown"),
        ]
    );
    assert!(t
        .events
        .iter()
        .all(|e| !matches!(&e.kind, EventKind::AssistantText { text } if text.contains("WRONG"))));
    let seqs: Vec<u64> = t.events.iter().map(|e| e.seq).collect();
    assert_eq!(seqs, (1..=t.events.len() as u64).collect::<Vec<_>>());
    let usage = t
        .events
        .iter()
        .find_map(|e| match &e.kind {
            EventKind::Usage { usage, delta } => Some((usage.clone(), *delta)),
            _ => None,
        })
        .unwrap();
    assert_eq!(usage.0.input_tokens, Some(1000));
    assert_eq!(usage.0.cache_read_tokens, Some(4000));
    assert!(usage.1);
}

#[test]
fn read_legacy_json_uses_message_index_as_src() {
    let r = reader();
    let s = r.find("306a6dc8").unwrap().unwrap();
    let t = r.read(&s).unwrap();
    assert_eq!(
        t.stats,
        ReadStats {
            lines: 3,
            parsed: 3,
            unknown: 0,
            malformed: 0
        }
    );
    assert!(
        matches!(&t.events[0].kind, EventKind::SessionStarted { model: Some(m), cwd: Some(c), .. } if m == "gemini-3-flash-preview" && c == "/work/demo")
    );
    assert_eq!(t.events[0].src, None);
    assert!(t.events.iter().any(|e| e.src == Some(2)
        && matches!(&e.kind, EventKind::ToolCall { name, .. } if name == "cli_help")));
    assert!(t.events.iter().any(|e| e.src == Some(3) && matches!(&e.kind, EventKind::AssistantText { text } if text == "gemini-3-flash-preview")));
}

#[test]
fn header_only_real_session_reads_cleanly() {
    let r = reader();
    let s = r.find("8c949800").unwrap().unwrap();
    let t = r.read(&s).unwrap();
    assert_eq!(
        t.stats,
        ReadStats {
            lines: 1,
            parsed: 1,
            unknown: 0,
            malformed: 0
        }
    );
    assert_eq!(t.events.len(), 1);
    assert_eq!(s.title, None);
}

fn require_live(row: &str) {
    assert!(
        std::env::var("RHAND_LIVE").as_deref() == Ok("1"),
        "{row} is a live test: run with RHAND_LIVE=1 cargo test --workspace -- --ignored {row}. paid_ spends real model calls; free_ needs real CLIs/native stores."
    );
}

/// Opt-in read-only smoke over the real store; missing prerequisites fail.
#[test]
#[ignore = "live: RHAND_LIVE=1 + real CLIs; see crates/rhand-cli/tests/e2e_live.rs header"]
fn free_gemini_real_store_parses() {
    require_live("free_gemini_real_store_parses");
    let root = GeminiSessions::default_root()
        .filter(|r| r.is_dir())
        .expect(
            "missing Gemini native store; set HOME, install/authenticate gemini and run a session",
        );
    let r = GeminiSessions::new(root);
    let all = r.list(&SessionFilter::default()).unwrap();
    for w in all.windows(2) {
        let a = w[0].updated_at.as_ref().or(w[0].started_at.as_ref());
        let b = w[1].updated_at.as_ref().or(w[1].started_at.as_ref());
        assert!(a >= b, "not newest-first");
    }
    for s in all.iter().take(40) {
        let t = r
            .read(s)
            .unwrap_or_else(|e| panic!("{}: {e}", s.path.display()));
        assert_eq!(
            t.stats.lines,
            t.stats.parsed + t.stats.unknown + t.stats.malformed
        );
        assert_eq!(t.stats.malformed, 0, "{}", s.path.display());
    }
}
