//! Replays every fixture in fixtures/claude/ through the live parser, and the
//! sanitized session fixtures through the SessionReader.

use rhand_claude::{Claude, ClaudeSessions};
use rhand_core::*;
use std::path::{Path, PathBuf};

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/claude")
}

fn replay(name: &str, exit_code: i32) -> (Vec<EventKind>, Outcome) {
    let text =
        std::fs::read_to_string(fixtures().join(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
    let req = RunRequest {
        prompt: "x".into(),
        harness: "claude".into(),
        ..Default::default()
    };
    let mut p = Claude.parser(&req);
    let mut events = Vec::new();
    for line in text.lines() {
        events.extend(p.on_stdout(line));
    }
    let out = p.finish(&ExitInfo {
        code: Some(exit_code),
        ..Default::default()
    });
    (events, out)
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
        // `held-*.wire.ndjson` are wire envelopes (IN/OUT), replayed by tests/held_replay.rs.
        if name.starts_with("held-") {
            continue;
        }
        let (events, out) = replay(&name, 0);
        let text = std::fs::read_to_string(&p).unwrap();
        let native_success = text.lines().any(|l| {
            let v: serde_json::Value = serde_json::from_str(l).unwrap_or_default();
            v["type"] == "result"
                && v["is_error"] == false
                && v["subtype"] == "success"
                && v["stop_reason"] != "refusal"
        });
        assert_eq!(
            out.status == Status::Succeeded,
            native_success,
            "{name}: {out:?}"
        );
        assert_eq!(out.failure.is_none(), native_success, "{name}");
        assert!(
            !has(&events, |e| matches!(e, EventKind::Unknown { .. })),
            "{name}: unexpected Unknown event"
        );
    }
}

#[test]
fn real_capture_success() {
    let (events, out) = replay("success.ndjson", 0);
    assert_eq!(out.status, Status::Succeeded);
    assert_eq!(out.final_text.as_deref(), Some("AGX_OK"));
    assert_eq!(out.served_model.as_deref(), Some("claude-haiku-5-5"));
    assert_eq!(
        out.native_session_id.as_deref(),
        Some("d7bbf76f-abb3-4b94-8464-2dbf8fef6083")
    );
    assert_eq!(out.billing_evidence.as_deref(), Some("apiKeySource: none"));
    assert_eq!(out.usage.output_tokens, Some(47));
    assert_eq!(out.usage.cache_write_tokens, Some(44020));
    assert_eq!(out.usage.reasoning_tokens, Some(39));
    assert_eq!(out.usage.cost_source.as_deref(), Some("native_reported"));
    assert!(out.usage.cost_usd.unwrap() > 0.0);
    assert!(has(&events, |e| matches!(
        e,
        EventKind::SessionStarted { .. }
    )));
    assert!(has(
        &events,
        |e| matches!(e, EventKind::AssistantText { text } if text == "AGX_OK")
    ));
    assert!(has(&events, |e| matches!(e, EventKind::TurnCompleted {})));
}

#[test]
fn real_capture_success_without_exit_zero_is_still_success_and_exit_zero_alone_is_not() {
    // Exit code is not evidence either way: result decides.
    let (_, out) = replay("success.ndjson", 1);
    assert_eq!(out.status, Status::Succeeded);
    let (_, out) = replay("synthetic-no-result.ndjson", 0);
    assert_eq!(out.status, Status::Failed);
    assert_eq!(out.failure.unwrap().class, FailureClass::ProtocolError);
    let (_, out) = replay("synthetic-no-result.ndjson", 137);
    assert_eq!(out.failure.unwrap().class, FailureClass::HarnessCrash);
}

#[test]
fn real_capture_tool_use() {
    let (events, out) = replay("tool-use.ndjson", 0);
    assert_eq!(out.status, Status::Succeeded);
    assert!(has(
        &events,
        |e| matches!(e, EventKind::ToolCall { name, input, call_id: Some(_) }
        if name == "Bash" && input["command"] == "echo agx-tool")
    ));
    assert!(has(
        &events,
        |e| matches!(e, EventKind::ToolResult { output, is_error: false, call_id: Some(_) }
        if output == "agx-tool")
    ));
    assert!(out.final_text.unwrap().contains("agx-tool"));
}

#[test]
fn real_capture_invalid_model_is_model_unavailable_with_no_served_model() {
    let (events, out) = replay("error-invalid-model.ndjson", 1);
    assert_eq!(out.status, Status::Failed);
    let f = out.failure.unwrap();
    assert_eq!(f.class, FailureClass::ModelUnavailable);
    assert_eq!(f.native_code.as_deref(), Some("model_not_found/404"));
    assert!(f.message.contains("agx-no-such-model-xyz"));
    // init echoes the requested model; it is not served-model evidence.
    assert_eq!(out.served_model, None);
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, EventKind::Error { .. }))
            .count(),
        1
    );
}

#[test]
fn real_capture_structured_output() {
    let (_, out) = replay("structured-output.ndjson", 0);
    assert_eq!(out.status, Status::Succeeded);
    assert!(out.structured_output.unwrap().get("answer").is_some());
}

#[test]
fn real_capture_resume_keeps_session_id() {
    let (_, out) = replay("resume.ndjson", 0);
    assert_eq!(out.status, Status::Succeeded);
    assert_eq!(
        out.native_session_id.as_deref(),
        Some("d7bbf76f-abb3-4b94-8464-2dbf8fef6083")
    );
    assert_eq!(out.final_text.as_deref(), Some("AGX_OK"));
}

#[test]
fn real_capture_persona_file() {
    let (_, out) = replay("persona-file-accept-edits.ndjson", 0);
    assert!(out.final_text.unwrap().contains("PERSONA_OK"));
}

#[test]
fn synthetic_usage_limit_has_reset_at() {
    for name in [
        "synthetic-usage-limit.ndjson",
        "synthetic-e2e-usage-limit.ndjson",
    ] {
        let (_, out) = replay(name, 1);
        let f = out.failure.unwrap();
        assert_eq!(f.class, FailureClass::UsageLimit, "{name}");
        assert!(!f.retryable);
        assert!(
            f.reset_at.as_deref().unwrap().ends_with('Z'),
            "{name}: {:?}",
            f.reset_at
        );
    }
    let (_, out) = replay("synthetic-usage-limit.ndjson", 1);
    assert_eq!(
        out.failure.unwrap().reset_at.as_deref(),
        Some("2026-10-22T05:00:00Z")
    );
}

#[test]
fn synthetic_overloaded_is_retryable_with_retry_events() {
    let (events, out) = replay("synthetic-overloaded.ndjson", 1);
    let f = out.failure.unwrap();
    assert_eq!(f.class, FailureClass::Overloaded);
    assert!(f.retryable);
    let retries = events
        .iter()
        .filter(|e| {
            matches!(
                e,
                EventKind::Retry {
                    delay_ms: Some(_),
                    ..
                }
            )
        })
        .count();
    assert_eq!(retries, 2);
}

#[test]
fn synthetic_auth_and_billing_evidence() {
    let (_, out) = replay("synthetic-auth.ndjson", 1);
    assert_eq!(out.failure.unwrap().class, FailureClass::Auth);
    assert_eq!(
        out.billing_evidence.as_deref(),
        Some("apiKeySource: ANTHROPIC_API_KEY")
    );
}

#[test]
fn synthetic_max_turns_is_typed_failure_with_usage() {
    let (_, out) = replay("synthetic-max-turns.ndjson", 1);
    let f = out.failure.unwrap();
    assert_eq!(f.native_code.as_deref(), Some("error_max_turns"));
    assert_eq!(out.usage.output_tokens, Some(20));
}

#[test]
fn stderr_typing_when_no_stream() {
    let req = RunRequest::default();
    let mut p = Claude.parser(&req);
    let out = p.finish(&ExitInfo {
        code: Some(1),
        stderr_tail: "Invalid API key · Please run /login".into(),
        ..Default::default()
    });
    assert_eq!(out.failure.unwrap().class, FailureClass::Auth);
}

#[test]
fn non_json_line_is_notice_not_crash() {
    let mut p = Claude.parser(&RunRequest::default());
    let ev = p.on_stdout("not json");
    assert!(matches!(&ev[..], [EventKind::Notice { .. }]));
}

// ---- SessionReader ----

fn session_store() -> (tempfile::TempDir, ClaudeSessions) {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("-tmp-rhand-fixture-work");
    std::fs::create_dir_all(&dir).unwrap();
    for (src, id) in [
        (
            "tool-use-session.jsonl",
            "23064a44-d027-416e-8e36-1439fc701840",
        ),
        (
            "api-error-session.jsonl",
            "89b38816-10cc-4316-8a1c-113f22900ec4",
        ),
    ] {
        std::fs::copy(
            fixtures().join("sessions").join(src),
            dir.join(format!("{id}.jsonl")),
        )
        .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20)); // distinct mtimes
    }
    let other = tmp.path().join("-elsewhere");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(other.join("aaaaaaaa-0000-4000-8000-000000000000.jsonl"),
        "{\"type\":\"user\",\"cwd\":\"/elsewhere\",\"sessionId\":\"aaaaaaaa\",\"timestamp\":\"2026-01-01T00:00:00Z\",\"message\":{\"role\":\"user\",\"content\":\"hello\"}}\nnot json\n").unwrap();
    let reader = ClaudeSessions::new(tmp.path());
    (tmp, reader)
}

#[test]
fn sessions_list_newest_first_with_cwd_and_limit() {
    let (_tmp, r) = session_store();
    let all = r.list(&SessionFilter::default()).unwrap();
    assert_eq!(all.len(), 3);
    assert_eq!(
        all[0].native_session_id,
        "aaaaaaaa-0000-4000-8000-000000000000"
    );
    let f = SessionFilter {
        cwd: Some("/tmp/rhand-fixture/work".into()),
        limit: 1,
    };
    let some = r.list(&f).unwrap();
    assert_eq!(some.len(), 1);
    assert_eq!(
        some[0].native_session_id,
        "89b38816-10cc-4316-8a1c-113f22900ec4"
    );
    assert_eq!(some[0].title.as_deref(), Some("Reply with exactly: AGX_OK"));
    assert!(some[0].started_at.is_some() && some[0].updated_at.is_some());
}

#[test]
fn sessions_find_by_prefix() {
    let (_tmp, r) = session_store();
    let s = r.find("2306").unwrap().unwrap();
    assert_eq!(s.cwd.as_deref(), Some("/tmp/rhand-fixture/work"));
    assert!(s.title.unwrap().starts_with("Run the shell command"));
    assert!(r.find("ffff").unwrap().is_none());
}

#[test]
fn sessions_read_tool_use_transcript() {
    let (_tmp, r) = session_store();
    let s = r.find("23064a44").unwrap().unwrap();
    let t = r.read(&s).unwrap();
    let st = &t.stats;
    assert_eq!(st.lines, 13);
    assert_eq!(st.parsed + st.unknown + st.malformed, st.lines);
    assert_eq!(st.malformed, 0);
    // 2 user + 3 assistant + 7 accounted bookkeeping lines (queue-operation, last-prompt, cost-state, attachment).
    assert_eq!(st.parsed, 12);
    assert_eq!(st.unknown, 1); // trailing synthetic future-record-type line
    let kinds: Vec<_> = t.events.iter().map(|e| &e.kind).collect();
    assert!(kinds.iter().any(
        |k| matches!(k, EventKind::UserMessage { text } if text.starts_with("Run the shell"))
    ));
    assert!(kinds
        .iter()
        .any(|k| matches!(k, EventKind::ToolCall { name, .. } if name == "Bash")));
    assert!(kinds
        .iter()
        .any(|k| matches!(k, EventKind::ToolResult { output, .. } if output == "agx-tool")));
    // Two API messages (one split across 2 lines) -> exactly 2 usage deltas.
    assert_eq!(
        kinds
            .iter()
            .filter(|k| matches!(k, EventKind::Usage { delta: true, .. }))
            .count(),
        2
    );
    // src points at the native line; seq is 1-based monotonic.
    let tool = t
        .events
        .iter()
        .find(|e| matches!(e.kind, EventKind::ToolCall { .. }))
        .unwrap();
    assert_eq!(tool.src, Some(6));
    assert!(t
        .events
        .iter()
        .enumerate()
        .all(|(i, e)| e.seq == i as u64 + 1));
    assert!(t.events.iter().all(|e| e.src.is_some()));
}

#[test]
fn sessions_read_api_error_and_malformed() {
    let (_tmp, r) = session_store();
    let t = r.read(&r.find("89b3").unwrap().unwrap()).unwrap();
    let f = t
        .events
        .iter()
        .find_map(|e| match &e.kind {
            EventKind::Error { failure } => Some(failure),
            _ => None,
        })
        .unwrap();
    assert_eq!(f.class, FailureClass::ModelUnavailable);
    let t = r.read(&r.find("aaaa").unwrap().unwrap()).unwrap();
    assert_eq!(t.stats.malformed, 1);
    assert_eq!(t.stats.lines, 2);
}

fn require_live(row: &str) {
    assert!(
        std::env::var("RHAND_LIVE").as_deref() == Ok("1"),
        "{row} is a live test: run with RHAND_LIVE=1 cargo test --workspace -- --ignored {row}. paid_ spends real model calls; free_ needs real CLIs/native stores."
    );
}

/// Smoke against the real store on this machine (read-only). Opt-in.
#[test]
#[ignore = "live: RHAND_LIVE=1 + real CLIs; see crates/rhand-cli/tests/e2e_live.rs header"]
fn free_claude_real_store_smoke() {
    require_live("free_claude_real_store_smoke");
    let r = ClaudeSessions::from_env();
    assert!(r.root.is_dir(), "missing Claude native store {}; install/authenticate claude, run a session, or set CLAUDE_CONFIG_DIR", r.root.display());
    let list = r
        .list(&SessionFilter {
            cwd: None,
            limit: 20,
        })
        .unwrap();
    assert!(!list.is_empty(), "no Claude sessions: install/authenticate claude, run a session, and check CLAUDE_CONFIG_DIR");
    let mut totals = ReadStats::default();
    for s in &list {
        let t = r.read(s).unwrap();
        assert_eq!(
            t.stats.parsed + t.stats.unknown + t.stats.malformed,
            t.stats.lines,
            "{:?}",
            s.path
        );
        totals.lines += t.stats.lines;
        totals.parsed += t.stats.parsed;
        totals.unknown += t.stats.unknown;
        totals.malformed += t.stats.malformed;
    }
    eprintln!("real store: {} sessions, {totals:?}", list.len());
}

#[test]
fn background_task_records_are_notices() {
    // Live 2.1.308 capture (rhand e2e_live claude_detach_cancel): Bash run_in_background
    // emits system/task_started|task_notification|task_updated|background_tasks_changed.
    let (events, _out) = replay("background-task-cancel.ndjson", 0);
    let notices: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            EventKind::Notice { text } if text.starts_with("background task") => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(notices.len(), 3, "{notices:?}");
    assert!(notices.iter().any(|n| n.contains("killed")), "{notices:?}");
}

fn replay_req(name: &str, req: &RunRequest) -> (Vec<EventKind>, Option<Failure>, Outcome) {
    let text = std::fs::read_to_string(fixtures().join(name)).unwrap();
    let mut p = Claude.parser(req);
    let (mut events, mut aborted) = (Vec::new(), None);
    for line in text.lines() {
        events.extend(p.on_stdout(line));
        if aborted.is_none() {
            aborted = p.abort();
        }
    }
    let out = p.finish(&ExitInfo {
        code: Some(1),
        ..Default::default()
    });
    (events, aborted, out)
}

#[test]
fn real_capture_resume_of_missing_session_is_typed_never_success() {
    // Live 2.1.308 capture: `--resume=<well-formed bogus uuid>`; exit 1, one result line.
    let (_, out) = replay("resume-missing-session.ndjson", 1);
    assert_eq!(out.status, Status::Failed);
    assert_eq!(out.native_session_id, None, "the bogus id is not a session");
    let f = out.failure.unwrap();
    assert_eq!(f.class, FailureClass::InvalidRequest, "{f:?}");
    assert_eq!(f.native_code.as_deref(), Some("session_not_found"));
    assert!(
        f.message.contains("No conversation found")
            && f.message.contains("never starts a fresh session"),
        "{}",
        f.message
    );
    // Same text on stderr with no stdout at all.
    let stderr =
        std::fs::read_to_string(fixtures().join("resume-missing-session.stderr.txt")).unwrap();
    let mut p = Claude.parser(&RunRequest::default());
    let out = p.finish(&ExitInfo {
        code: Some(1),
        stderr_tail: stderr,
        ..Default::default()
    });
    assert_eq!(
        out.failure.unwrap().native_code.as_deref(),
        Some("session_not_found")
    );
}

#[test]
fn require_subscription_aborts_on_api_key_source() {
    let req = RunRequest {
        require_billing: Some(Billing::Subscription),
        ..Default::default()
    };
    let (_, aborted, _) = replay_req("synthetic-auth.ndjson", &req);
    let f = aborted.expect("abort on apiKeySource=ANTHROPIC_API_KEY");
    assert_eq!(f.class, FailureClass::BillingMismatch);
    assert_eq!(
        f.native_code.as_deref(),
        Some("apiKeySource:ANTHROPIC_API_KEY")
    );
    assert!(f.message.contains("ANTHROPIC_API_KEY"), "{}", f.message);
    // The claude.ai login (`none`) never aborts; neither does a run without the requirement.
    assert!(replay_req("success.ndjson", &req).1.is_none());
    assert!(replay_req("synthetic-auth.ndjson", &RunRequest::default())
        .1
        .is_none());
}

#[test]
fn permission_denials_and_terminal_reason_surface() {
    let mut p = Claude.parser(&RunRequest::default());
    let result = r#"{"type":"result","subtype":"success","is_error":false,"result":"done","session_id":"s1","terminal_reason":"aborted_tools","permission_denials":[{"tool_name":"Bash","tool_use_id":"toolu_1","tool_input":{"command":"rm x"}},{"tool_name":"Write","tool_use_id":"toolu_2","tool_input":{}}]}"#;
    let events = p.on_stdout(result);
    let notices: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            EventKind::Notice { text } => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        notices,
        [
            "permission denied: Bash (toolu_1)",
            "permission denied: Write (toolu_2)"
        ]
    );
    let out = p.finish(&ExitInfo {
        code: Some(0),
        ..Default::default()
    });
    assert_eq!(out.status, Status::Succeeded);
    assert!(
        out.warnings
            .iter()
            .any(|w| w.starts_with("2 tool call(s) were denied")),
        "{:?}",
        out.warnings
    );
    assert!(
        out.warnings
            .iter()
            .any(|w| w == "claude terminal_reason: aborted_tools"),
        "{:?}",
        out.warnings
    );
    // On failure the reason lands in the failure message.
    let (_, out) = replay("synthetic-max-turns.ndjson", 1);
    let m = out.failure.unwrap().message;
    assert!(
        m.contains("terminal_reason") || m.contains("max_turns"),
        "{m}"
    );
}

#[test]
fn strict_model_aborts_at_first_served_model_evidence() {
    let strict = |patterns: &[&str]| RunRequest {
        model: Some("haiku".into()),
        strict_model: true,
        expected_served: patterns.iter().map(|p| p.to_string()).collect(),
        ..Default::default()
    };
    // Served claude-haiku-5-5 matches: no abort.
    assert!(replay_req("success.ndjson", &strict(&["claude-haiku-*"]))
        .1
        .is_none());
    // Mismatch aborts on the first assistant line, before the result record.
    let req = strict(&["claude-sonnet-*"]);
    let text = std::fs::read_to_string(fixtures().join("success.ndjson")).unwrap();
    let mut p = Claude.parser(&req);
    let mut hit = None;
    for (i, line) in text.lines().enumerate() {
        p.on_stdout(line);
        if let Some(f) = p.abort() {
            hit = Some((i, line.contains("\"type\":\"assistant\""), f));
            break;
        }
    }
    let (_, was_assistant, f) = hit.expect("abort on served-model mismatch");
    assert!(was_assistant);
    assert_eq!(f.class, FailureClass::ModelMismatch);
    assert_eq!(f.source, "stream");
    for needle in ["haiku", "claude-haiku-5-5", "claude-sonnet-*"] {
        assert!(f.message.contains(needle), "{}", f.message);
    }
    // Without strict_model the same mismatch never aborts.
    let lax = RunRequest {
        expected_served: vec!["claude-sonnet-*".into()],
        ..Default::default()
    };
    assert!(replay_req("success.ndjson", &lax).1.is_none());
}

#[test]
fn synthetic_refusal_is_a_typed_invalid_request_even_though_claude_says_success() {
    let (_, out) = replay("synthetic-refusal.ndjson", 0);
    assert_eq!(out.status, Status::Failed);
    let f = out.failure.expect("failure");
    assert_eq!(f.class, FailureClass::InvalidRequest);
    assert_eq!(f.native_code.as_deref(), Some("content_flagged"));
    assert!(!f.retryable);
}
