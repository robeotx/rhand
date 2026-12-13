//! A codex stream whose provider refusal arrives ONLY as the top-level
//! `error` event (no `turn.failed`) must still settle as a typed, non-retryable refusal. The
//! captured wording ends "... before retrying.", which the broad retry-notice heuristic used to
//! match first, turning the refusal into a `Retry` event and the run into protocol_error (exit 0)
//! or harness_crash (exit 1).
//!
//! Fixture: `synthetic-content-flagged-error-only.ndjson` is the real capture
//! `content-flagged.ndjson` with its `turn.failed` line removed (byte-identical otherwise).
//! Replay through the real parser; no mock.

use rhand_codex::parse::CodexParser;
use rhand_core::*;
use std::path::PathBuf;

fn replay(name: &str, exit_code: i32) -> (Vec<EventKind>, Outcome) {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/codex")
        .join(name);
    let text = std::fs::read_to_string(path).unwrap();
    let mut p = CodexParser::new(false, None);
    let events: Vec<EventKind> = text.lines().flat_map(|l| p.on_stdout(l)).collect();
    let out = p.finish(&ExitInfo {
        code: Some(exit_code),
        ..Default::default()
    });
    (events, out)
}

#[test]
fn error_only_content_flagged_is_a_typed_refusal_not_a_retry() {
    // The real run exited 1; exit 0 is the other settle path the verifier exercised.
    for exit_code in [0, 1] {
        let (events, out) = replay("synthetic-content-flagged-error-only.ndjson", exit_code);
        assert!(
            !events.iter().any(|e| matches!(e, EventKind::Retry { .. })),
            "exit {exit_code}: a provider refusal must not be reported as a retry: {events:?}"
        );
        assert_eq!(out.status, Status::Failed, "exit {exit_code}");
        let f = out.failure.expect("failure");
        assert_eq!(
            f.class,
            FailureClass::InvalidRequest,
            "exit {exit_code}: {f:?}"
        );
        assert_eq!(f.native_code.as_deref(), Some("content_flagged"));
        assert!(!f.retryable);
        assert_eq!(f.source, "stream");
        assert!(f.message.contains("before retrying"), "{}", f.message);
    }
}

#[test]
fn reconnect_notices_are_still_retries() {
    // Control: the fix must not swallow codex's own transport retry notices.
    let (events, _) = replay("synthetic-overloaded.ndjson", 1);
    assert!(
        events.iter().any(|e| matches!(e, EventKind::Retry { .. })),
        "{events:?}"
    );
}

#[test]
fn a_non_safety_notice_that_says_flagged_for_possible_stays_a_retry() {
    // Constructed counterexample: the refusal signature must be the evidenced
    // provider wording ("flagged for possible cybersecurity risk"), not any "flagged for possible".
    let line = serde_json::json!({
        "type": "error",
        "message": "Connection flagged for possible packet loss; retrying."
    })
    .to_string();
    let mut p = CodexParser::new(false, None);
    let events = p.on_stdout(&line);
    assert!(
        matches!(events.as_slice(), [EventKind::Retry { .. }]),
        "{events:?}"
    );
}
