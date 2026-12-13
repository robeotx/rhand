//! Synthetic native rows are necessary: duplicate message snapshots followed by
//! interruption cannot be requested deterministically from a live provider.
use rhand_claude::ClaudeParser;
use rhand_core::{ExitInfo, StreamParser};
use serde_json::json;

#[test]
fn interrupted_usage_counts_distinct_messages_not_repeated_snapshots() {
    let mut parser = ClaudeParser::new(None);
    parser.on_stdout(&json!({"type":"system","subtype":"init","session_id":"parent"}).to_string());
    for (id, input, output, parent) in [
        ("a", 3, 1, None),
        ("a", 3, 2, None),
        ("b", 4, 2, None),
        ("child", 100, 100, Some("tool")),
    ] {
        parser.on_stdout(&json!({"type":"assistant","session_id":"parent","parent_tool_use_id":parent,
            "message":{"id":id,"model":"claude-haiku-5-5","content":[],"usage":{"input_tokens":input,"output_tokens":output}}}).to_string());
    }
    assert_eq!(parser.pending_usage().unwrap().input_tokens, Some(7));
    let result = parser.finish(&ExitInfo {
        cancelled: true,
        ..Default::default()
    });
    assert_eq!(result.usage.input_tokens, Some(7));
    assert_eq!(result.usage.output_tokens, Some(4));
    assert_eq!(result.usage.cache_read_tokens, None);
    assert_eq!(result.usage.cost_usd, None);
}

#[test]
fn terminal_usage_remains_authoritative() {
    let mut parser = ClaudeParser::new(None);
    parser.on_stdout(
        &json!({"type":"result","subtype":"success","is_error":false,"session_id":"parent",
        "usage":{"input_tokens":9,"output_tokens":3},"total_cost_usd":0.12,"result":"ok"})
        .to_string(),
    );
    let result = parser.finish(&ExitInfo::default());
    assert_eq!(result.usage.input_tokens, Some(9));
    assert_eq!(result.usage.cost_usd, Some(0.12));
}
