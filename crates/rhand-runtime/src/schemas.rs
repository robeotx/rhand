//! Machine-readable JSON Schemas for every rhand output shape, generated from the
//! Rust types themselves (schemars) so they cannot drift from what rhand emits.

use crate::mailbox::{Message, MESSAGE_SCHEMA};
use crate::store::RunState;
use rhand_core::{Event, RunResult, Transcript, EVENT_SCHEMA, RESULT_SCHEMA};
use serde_json::Value;

pub const RUN_STATE_SCHEMA: &str = "rhand.run_state/v1";
pub const TRANSCRIPT_SCHEMA: &str = "rhand.transcript/v1";

fn stamp(mut schema: Value, id: &str, title: &str) -> Value {
    if let Some(obj) = schema.as_object_mut() {
        obj.insert(
            "$id".into(),
            Value::String(format!("https://github.com/robeotx/rhand/schemas/{id}")),
        );
        obj.insert("title".into(), Value::String(title.to_string()));
    }
    schema
}

/// Named schemas; the existing run schemas keep their order, followed by local wait schemas.
/// Absolute document identifiers resolve local references without a retrieval URI.
pub fn schemas() -> Vec<(&'static str, Value)> {
    vec![
        (
            "run-result",
            stamp(
                schemars::schema_for!(RunResult).to_value(),
                RESULT_SCHEMA,
                "rhand RunResult",
            ),
        ),
        (
            "event",
            stamp(
                schemars::schema_for!(Event).to_value(),
                EVENT_SCHEMA,
                "rhand Event",
            ),
        ),
        (
            "run-state",
            stamp(
                schemars::schema_for!(RunState).to_value(),
                RUN_STATE_SCHEMA,
                "rhand RunState",
            ),
        ),
        (
            "transcript",
            stamp(
                schemars::schema_for!(Transcript).to_value(),
                TRANSCRIPT_SCHEMA,
                "rhand Transcript",
            ),
        ),
        (
            "message",
            stamp(
                schemars::schema_for!(Message).to_value(),
                MESSAGE_SCHEMA,
                "rhand Message",
            ),
        ),
        (
            "wait-condition",
            stamp(
                schemars::schema_for!(crate::WaitCondition).to_value(),
                crate::wait_event::CONDITION_SCHEMA,
                "rhand WaitCondition",
            ),
        ),
        (
            "wait-event",
            stamp(
                schemars::schema_for!(crate::WaitEvent).to_value(),
                crate::wait_event::WAIT_EVENT_SCHEMA,
                "rhand WaitEvent",
            ),
        ),
        (
            "usage",
            stamp(
                schemars::schema_for!(crate::ledger::UsageReport).to_value(),
                crate::ledger::USAGE_SCHEMA,
                "rhand UsageReport",
            ),
        ),
    ]
}
