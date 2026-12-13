//! Runtime contract checks use actual local files/processes, never harness mocks.
use rhand_runtime::wait_event::{parse_condition, wait_event};
use serde_json::json;
use std::time::Duration;

#[test]
fn argv_bounds_and_exact_condition_shapes() {
    for argv in [
        vec!["/bin/true".to_string(); 1025],
        vec!["/bin/true".into(), "x".repeat(65536)],
    ] {
        let error = parse_condition(
            json!({"schema":"rhand.wait_condition/v1","kind":"command","argv":argv}),
        )
        .unwrap_err();
        assert_eq!(error.code, "invalid_request");
        assert!(error.message.contains("64 KiB"));
    }
    assert!(parse_condition(
        json!({"schema":"rhand.wait_condition/v1","kind":"command","argv":["/bin/true",""]})
    )
    .is_ok());
}

#[tokio::test]
async fn emitted_outcomes_validate_against_exported_schemas() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("ready");
    std::fs::write(&target, "never output file content").unwrap();
    let schemas = rhand_runtime::schemas();
    let schema = |name| &schemas.iter().find(|(key, _)| *key == name).unwrap().1;
    let condition = json!({"schema":"rhand.wait_condition/v1","kind":"file","path":target});
    jsonschema::validate(schema("wait-condition"), &condition).unwrap();
    let ready = wait_event(
        parse_condition(condition).unwrap(),
        Some(Duration::from_secs(1)),
        std::future::pending(),
    )
    .await;
    let missing = parse_condition(
        json!({"schema":"rhand.wait_condition/v1","kind":"file","path":dir.path().join("missing")}),
    )
    .unwrap();
    let not_ready = wait_event(
        missing,
        Some(Duration::from_millis(20)),
        std::future::pending(),
    )
    .await;
    let error = rhand_runtime::WaitEvent::failure(
        tokio::time::Instant::now(),
        None,
        rhand_runtime::WaitEventError::invalid("invalid test condition"),
    );
    for outcome in [ready, not_ready, error] {
        let value = serde_json::to_value(outcome).unwrap();
        jsonschema::validate(schema("wait-event"), &value).unwrap();
    }
}

#[test]
fn published_condition_schema_and_parser_agree_on_examples_and_structural_boundaries() {
    let schema = rhand_runtime::schemas()
        .into_iter()
        .find(|(name, _)| *name == "wait-condition")
        .unwrap()
        .1;
    let validator = jsonschema::validator_for(&schema).unwrap();
    let published = serde_json::to_string(&schema).unwrap();
    assert!(
        published.contains("64 KiB (65,536 bytes)") && published.contains("enforced at runtime")
    );
    let command = |argv| json!({"schema":"rhand.wait_condition/v1","kind":"command","argv":argv});
    let file = |path| json!({"schema":"rhand.wait_condition/v1","kind":"file","path":path});
    let cases = [
        (true, file(json!("/work/approval.ready"))),
        (true, command(json!(["/work/check-ready"]))),
        (
            true,
            command(json!([
                "python3",
                "/work/check-queue.py",
                "/work/review.sqlite"
            ])),
        ),
        (true, command(json!(["/bin/true", ""]))),
        (true, command(json!(["/bin/true", "日本語", "\n"]))),
        (false, command(json!([""]))),
        (false, command(json!(["a\u{0}"]))),
        (false, command(json!(["/bin/true", "\u{0}"]))),
        (false, command(json!([]))),
        (false, command(json!(null))),
        (false, command(json!(["/bin/true", 1]))),
        (true, command(json!(vec!["x"; 1024]))),
        (false, command(json!(vec!["x"; 1025]))),
        (false, file(json!(""))),
        (false, file(json!("a\u{0}"))),
        (
            false,
            json!({"schema":"rhand.wait_condition/v1","kind":"file","path":"x","extra":true}),
        ),
        (
            false,
            json!({"schema":"rhand.wait_condition/v2","kind":"file","path":"x"}),
        ),
        (
            false,
            json!({"schema":"rhand.wait_condition/v1","kind":"time","path":"x"}),
        ),
    ];
    for (expected, value) in cases {
        assert_eq!(validator.is_valid(&value), expected, "schema: {value}");
        assert_eq!(
            parse_condition(value.clone()).is_ok(),
            expected,
            "parser: {value}"
        );
    }
}

#[test]
fn argv_aggregate_utf8_byte_budget_is_checked_at_its_boundary() {
    for argument in ["a".repeat(65533), format!("{}a", "é".repeat(32766))] {
        // JSON Schema expresses structural constraints; aggregate UTF-8 bytes are an admission cap.
        let value =
            json!({"schema":"rhand.wait_condition/v1","kind":"command","argv":["x",argument]});
        assert!(
            parse_condition(value.clone()).is_ok(),
            "exactly 64 KiB including terminators"
        );
        let mut over = value;
        over["argv"][1] = json!(format!("{}a", over["argv"][1].as_str().unwrap()));
        let error = parse_condition(over).unwrap_err();
        assert_eq!(error.code, "invalid_request");
        assert!(error.message.contains("64 KiB"));
    }
}
