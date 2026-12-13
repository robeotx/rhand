//! Replays the real captures in fixtures/api through ApiParser.

use rhand_api::parse::ApiParser;
use rhand_core::*;
use std::path::PathBuf;

fn replay(name: &str, code: i32) -> (Vec<EventKind>, Outcome) {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/api")
        .join(name);
    let text = std::fs::read_to_string(path).unwrap();
    let mut p = ApiParser::new(false);
    let events = text.lines().flat_map(|l| p.on_stdout(l)).collect();
    (
        events,
        p.finish(&ExitInfo {
            code: Some(code),
            ..Default::default()
        }),
    )
}

#[test]
fn deepseek_real_success() {
    let (events, out) = replay("deepseek-success.ndjson", 0);
    assert_eq!(out.status, Status::Succeeded);
    assert_eq!(out.final_text.as_deref(), Some("AGX_OK"));
    // Requested deepseek-chat; the provider reported serving deepseek-flash.
    assert_eq!(out.served_model.as_deref(), Some("deepseek-flash"));
    assert_eq!(out.usage.input_tokens, Some(11));
    assert_eq!(out.usage.output_tokens, Some(3));
    assert_eq!(out.usage.cache_read_tokens, Some(0));
    assert_eq!(
        out.billing_evidence.as_deref(),
        Some("api key from RHAND_API_KEY")
    );
    assert!(!events
        .iter()
        .any(|e| matches!(e, EventKind::Unknown { .. })));
}

#[test]
fn real_auth_failures() {
    for name in [
        "deepseek-auth-401.ndjson",
        "openrouter-auth-expired-401.ndjson",
    ] {
        let (_, out) = replay(name, 1);
        assert_eq!(out.status, Status::Failed, "{name}");
        assert_eq!(out.failure.unwrap().class, FailureClass::Auth, "{name}");
    }
}

#[test]
fn openrouter_real_plain_reply_succeeds() {
    let (_, out) = replay("openrouter-gpt-6.1-sol-plain.ndjson", 0);
    assert_eq!(out.status, Status::Succeeded);
}

#[test]
fn openrouter_real_online_reply_fails() {
    // Admission now refuses :online, so replay the captured reply to exercise detection.
    let (_, out) = replay("openrouter-gpt-6.1-sol-online-web-search.ndjson", 0);
    assert_eq!(out.status, Status::Failed);
    let failure = out.failure.unwrap();
    assert_eq!(failure.native_code.as_deref(), Some("unoffered_tool_use"));
    assert!(failure.message.contains("url_citation"), "{failure:?}");
}
