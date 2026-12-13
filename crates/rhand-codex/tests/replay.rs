//! Replays every fixture in fixtures/codex through the live parser.

use rhand_codex::parse::CodexParser;
use rhand_core::*;
use std::path::PathBuf;

fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/codex")
}

fn replay(name: &str, schema: bool, exit_code: i32) -> (Vec<EventKind>, Outcome) {
    let text = std::fs::read_to_string(fixtures().join(name)).unwrap();
    let mut p = CodexParser::new(schema, None);
    let events: Vec<EventKind> = text.lines().flat_map(|l| p.on_stdout(l)).collect();
    let out = p.finish(&ExitInfo {
        code: Some(exit_code),
        ..Default::default()
    });
    (events, out)
}

#[test]
fn every_fixture_replays_without_unknowns() {
    for entry in std::fs::read_dir(fixtures()).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("ndjson") {
            continue;
        }
        let name = path.file_name().unwrap().to_str().unwrap().to_string();
        let (events, out) = replay(&name, false, 0);
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, EventKind::Unknown { .. })),
            "{name}: {events:?}"
        );
        assert!(out.native_session_id.is_some(), "{name}");
        match out.status {
            Status::Succeeded => assert!(
                events
                    .iter()
                    .any(|e| matches!(e, EventKind::TurnCompleted {})),
                "{name}"
            ),
            _ => assert!(out.failure.is_some(), "{name}"),
        }
    }
}

#[test]
fn success_real_capture() {
    let (events, out) = replay("success.ndjson", false, 0);
    assert_eq!(out.status, Status::Succeeded);
    assert_eq!(out.final_text.as_deref(), Some("AGX_OK"));
    assert_eq!(
        out.native_session_id.as_deref(),
        Some("01a161f4-ad47-7ec1-ac75-96893fb04a82")
    );
    assert_eq!(out.usage.input_tokens, Some(29470 - 7168));
    assert_eq!(out.usage.cache_read_tokens, Some(7168));
    assert_eq!(out.usage.output_tokens, Some(7));
    assert_eq!(
        out.served_model, None,
        "exec --json never names the served model"
    );
    // Config warnings arrive as item type "error": notices, not failures. codex emits the
    // same warning twice (item_0, item_1): both stay as Notice events, warnings are deduped.
    assert_eq!(out.warnings.len(), 1, "{:?}", out.warnings);
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, EventKind::Notice { .. }))
            .count(),
        2
    );
    assert!(matches!(events[0], EventKind::SessionStarted { .. }));
    assert!(events.iter().any(|e| matches!(e, EventKind::Notice { .. })));
}

#[test]
fn tool_use_real_capture() {
    let (events, out) = replay("tool-use.ndjson", false, 0);
    assert_eq!(out.status, Status::Succeeded);
    assert_eq!(out.final_text.as_deref(), Some("agx-tool"));
    let call = events.iter().find_map(|e| match e {
        EventKind::ToolCall {
            call_id,
            name,
            input,
        } => Some((call_id.clone(), name.clone(), input.clone())),
        _ => None,
    });
    let (id, name, input) = call.expect("tool call");
    assert_eq!(name, "shell");
    assert_eq!(id.as_deref(), Some("item_2"));
    assert!(input["command"].as_str().unwrap().contains("echo agx-tool"));
    let calls = events
        .iter()
        .filter(|e| matches!(e, EventKind::ToolCall { .. }))
        .count();
    assert_eq!(calls, 1, "started+completed must not double the call");
    assert!(events.iter().any(|e| matches!(e, EventKind::ToolResult { output, is_error: false, .. } if output == "agx-tool\n")));
}

#[test]
fn resume_schema_real_capture() {
    let (_, out) = replay("resume-schema.ndjson", true, 0);
    assert_eq!(out.status, Status::Succeeded);
    assert_eq!(
        out.structured_output,
        Some(serde_json::json!({"codeword": "AGX_OK"}))
    );
    // Resume keeps the original thread id.
    assert_eq!(
        out.native_session_id.as_deref(),
        Some("01a161f4-ad47-7ec1-ac75-96893fb04a82")
    );
}

#[test]
fn persona_real_capture() {
    let (_, out) = replay("persona.ndjson", false, 0);
    assert_eq!(out.final_text.as_deref(), Some("PURPLE-AGX"));
}

#[test]
fn invalid_model_real_capture() {
    for fixture in [
        "error-invalid-model.ndjson",
        "error-invalid-model-0.165.0.ndjson",
    ] {
        let (events, out) = replay(fixture, false, 1);
        assert_eq!(out.status, Status::Failed);
        let f = out.failure.unwrap();
        assert_eq!(f.class, FailureClass::ModelUnavailable);
        assert_eq!(f.source, "stream");
        assert!(
            f.message
                .contains("not supported when using Codex with a ChatGPT account"),
            "{fixture}: {}",
            f.message
        );
        // error + turn.failed carry the same message: one Error event, not two.
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, EventKind::Error { .. }))
                .count(),
            1,
            "{fixture}"
        );
    }
}

#[test]
fn synthetic_usage_limit_has_reset() {
    let (_, out) = replay("synthetic-usage-limit.ndjson", false, 1);
    let f = out.failure.unwrap();
    assert_eq!(f.class, FailureClass::UsageLimit);
    assert!(!f.retryable);
    let reset = f.reset_at.expect("reset_at");
    assert!(reset.starts_with("2026-10-2"), "{reset}");
}

#[test]
fn synthetic_overloaded_is_retryable_with_retries() {
    let (events, out) = replay("synthetic-overloaded.ndjson", false, 1);
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, EventKind::Retry { .. }))
            .count(),
        2
    );
    let f = out.failure.unwrap();
    assert_eq!(f.class, FailureClass::Overloaded);
    assert!(f.retryable);
}

#[test]
fn real_capture_model_at_capacity_is_overloaded_and_retryable() {
    // Provider capacity failures cannot be triggered reliably on demand.
    let (_, out) = replay("model-at-capacity.ndjson", false, 1);
    assert_eq!(out.status, Status::Failed);
    let f = out.failure.expect("failure");
    assert_eq!(f.class, FailureClass::Overloaded);
    assert!(f.retryable);
    assert_eq!(
        f.message,
        "Selected model is at capacity. Please try a different model."
    );
}

#[test]
fn assistant_quoting_model_at_capacity_with_terminal_success_stays_succeeded() {
    // Crafted text isolates the error-signature boundary without a model call.
    let text = "The error says: Selected model is at capacity. Please try a different model.";
    let mut p = CodexParser::new(false, None);
    p.on_stdout(
        &serde_json::json!({
            "type": "item.completed",
            "item": {"id": "item_0", "type": "agent_message", "text": text}
        })
        .to_string(),
    );
    p.on_stdout(r#"{"type":"turn.completed"}"#);
    let out = p.finish(&ExitInfo {
        code: Some(0),
        ..Default::default()
    });
    assert_eq!(out.status, Status::Succeeded);
    assert!(out.failure.is_none());
    assert_eq!(out.final_text.as_deref(), Some(text));
}

#[test]
fn synthetic_auth() {
    let (_, out) = replay("synthetic-auth.ndjson", false, 1);
    assert_eq!(out.failure.unwrap().class, FailureClass::Auth);
}

#[test]
fn exit_zero_without_terminal_is_protocol_error() {
    let (_, out) = replay("synthetic-truncated.ndjson", false, 0);
    assert_eq!(out.status, Status::Failed);
    assert_eq!(out.failure.unwrap().class, FailureClass::ProtocolError);
    let (_, out) = replay("synthetic-truncated.ndjson", false, 2);
    assert_eq!(out.failure.unwrap().class, FailureClass::HarnessCrash);
}

#[test]
fn stderr_fallback_types_failure() {
    let mut p = CodexParser::new(false, None);
    let out = p.finish(&ExitInfo {
        code: Some(1),
        stderr_tail: "Error: Not logged in. Run codex login".into(),
        ..Default::default()
    });
    let f = out.failure.unwrap();
    assert_eq!((f.class, f.source.as_str()), (FailureClass::Auth, "stderr"));
}

#[test]
fn unknown_records_are_counted_not_dropped() {
    let mut p = CodexParser::new(false, None);
    assert_eq!(
        p.on_stdout(r#"{"type":"thread.archived"}"#),
        vec![EventKind::Unknown {
            native_type: "thread.archived".into()
        }]
    );
    assert!(matches!(
        p.on_stdout("not json")[0],
        EventKind::Notice { .. }
    ));
}

fn stderr_only(name: &str) -> Outcome {
    let stderr = std::fs::read_to_string(fixtures().join(name)).unwrap();
    CodexParser::new(false, None).finish(&ExitInfo {
        code: Some(1),
        stderr_tail: stderr,
        ..Default::default()
    })
}

#[test]
fn real_capture_resume_of_missing_session_is_typed() {
    // Live 0.163.0: `codex exec resume --json ... -- <bogus uuid> -` -> no stdout, exit 1.
    let out = stderr_only("resume-missing-session.stderr.txt");
    assert_eq!(out.status, Status::Failed);
    let f = out.failure.unwrap();
    assert_eq!(
        (f.class, f.native_code.as_deref()),
        (FailureClass::InvalidRequest, Some("session_not_found")),
        "{f:?}"
    );
    assert!(
        f.message.contains("no rollout found")
            && f.message.contains("never starts a fresh session"),
        "{}",
        f.message
    );
}

#[test]
fn real_capture_not_a_git_repo_refusal_is_invalid_request_with_hint() {
    let f = stderr_only("not-git-repo.stderr.txt").failure.unwrap();
    assert_eq!(
        (f.class, f.native_code.as_deref()),
        (FailureClass::InvalidRequest, Some("not_git_repo")),
        "{f:?}"
    );
    let skip = f.message.find("-- --skip-git-repo-check");
    let relocate = f.message.find("Do not move the run");
    assert!(skip.is_some(), "{}", f.message);
    assert!(
        f.message
            .contains("extra_args = [\"--skip-git-repo-check\"]"),
        "{}",
        f.message
    );
    // Opt-out leads; the relocation warning follows it.
    assert!(relocate > skip, "{}", f.message);
    assert!(
        !f.message.contains("run inside a git repo"),
        "{}",
        f.message
    );
}

#[test]
fn require_subscription_aborts_on_api_key_login() {
    use rhand_codex::Codex;
    let d = tempfile::tempdir().unwrap();
    std::fs::write(
        d.path().join("auth.json"),
        r#"{"auth_mode":"apikey","OPENAI_API_KEY":"SECRET"}"#,
    )
    .unwrap();
    let mut req = RunRequest {
        harness: "codex".into(),
        require_billing: Some(Billing::Subscription),
        ..Default::default()
    };
    req.env
        .insert("CODEX_HOME".into(), d.path().to_string_lossy().into());
    let mut p = Codex.parser(&req);
    let f = p.abort().expect("abort");
    assert_eq!(f.class, FailureClass::BillingMismatch);
    assert!(
        f.message.contains("auth_mode=apikey") && !f.message.contains("SECRET"),
        "{}",
        f.message
    );
    assert!(p.abort().is_none(), "abort fires once");
    // ChatGPT login: no abort.
    std::fs::write(d.path().join("auth.json"), r#"{"auth_mode":"chatgpt"}"#).unwrap();
    assert!(Codex.parser(&req).abort().is_none());
}

#[test]
fn content_flagged_real_capture_is_a_typed_non_retryable_invalid_request() {
    let (events, out) = replay("content-flagged.ndjson", false, 1);
    assert_eq!(out.status, Status::Failed);
    let f = out.failure.expect("failure");
    assert_eq!(f.class, FailureClass::InvalidRequest, "{f:?}");
    assert_eq!(f.native_code.as_deref(), Some("content_flagged"));
    assert!(!f.retryable);
    assert_eq!(f.source, "stream");
    assert!(f
        .message
        .contains("flagged for possible cybersecurity risk"));
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, EventKind::Error { .. }))
            .count(),
        1,
        "the duplicate turn.failed must not double-report"
    );
}
