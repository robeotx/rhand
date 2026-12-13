//! Held-session contract (mailbox slice 1, DESIGN §7.5). Additive: nothing here is required
//! of an existing harness. A `HeldSession` is pure per run: it never touches a pipe, clock
//! or file after construction; the supervisor owns all I/O.

use crate::adapter::{Outcome, Support};
use crate::error::RhandError;
use crate::model::{EventKind, ExitInfo, Failure};
use serde::{Deserialize, Serialize};

/// How a message reaches the child. `auto` resolves in the runtime, so it is not here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryMode {
    Steer,
    Queue,
    Restart,
}

/// What a harness's held channel can do. `queue` is runtime-held, so it has no field.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default, schemars::JsonSchema,
)]
pub struct HeldCaps {
    pub steer: Support,
    pub restart: Support,
}

/// One message handed to a held session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Delivery {
    pub id: String,
    pub text: String,
    pub mode: DeliveryMode,
}

/// Held-session phase. `Idle` only on a proved boundary (DESIGN §2.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Opening,
    InTurn,
    Idle,
    Closed,
}

/// Which native file a line came from: `stdin.native` intent or `stdout.native`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WireDir {
    In,
    Out,
}

/// Strength of evidence about one delivery. `Attempted` is decoded from an intent line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReceiptKind {
    Attempted,
    Delivered,
    Consumed,
    /// A transient native refusal eligible for the bounded steer retry.
    Rejected,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Receipt {
    pub id: String,
    pub kind: ReceiptKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_ref: Option<String>,
    #[serde(default)]
    pub detail: String,
}

/// A native terminal disposition outside the ordinary receipt and steer-retry path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalDisposition {
    /// The native harness definitively refused admission.
    Failed,
    /// Native handling after dispatch is ambiguous.
    Unknown,
    /// The native harness cancelled the prompt without consumption evidence.
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalReceipt {
    pub id: String,
    pub native_ref: String,
    pub disposition: TerminalDisposition,
    pub detail: String,
}

/// What a session asks the supervisor to do next.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Step {
    pub events: Vec<EventKind>,
    /// Original one-based stdout.native lines for buffered events, indexed into `events`.
    /// Missing entries use the line currently being processed by the supervisor.
    pub event_sources: std::collections::BTreeMap<usize, u64>,
    /// The same source overrides for `receipts`, preserving crash-recovery evidence.
    pub receipt_sources: std::collections::BTreeMap<usize, u64>,
    /// Native lines to write to the child's stdin, in order.
    pub writes: Vec<String>,
    pub receipts: Vec<Receipt>,
    pub close_input: bool,
}

/// Pure, per run. Never touches a pipe, clock or file after construction.
pub trait HeldSession: Send {
    fn open(&mut self) -> Step;
    fn on_stdout(&mut self, line: &str) -> Step;
    /// Process a line and optionally return one correlated terminal mail disposition.
    fn on_stdout_with_terminal_receipt(&mut self, line: &str) -> (Step, Option<TerminalReceipt>) {
        (self.on_stdout(line), None)
    }
    fn on_stderr(&mut self, _line: &str) -> Vec<EventKind> {
        Vec::new()
    }
    fn deliver(&mut self, d: &Delivery) -> Result<Step, RhandError>;
    fn close(&mut self) -> Step;
    fn phase(&self) -> Phase;
    /// Opt in to one overlapping delivery at a time. `Some(false)` queues new mail
    /// for subsequent turns. `None` keeps the standard mailbox scheduler.
    fn mailbox_overlap_ready(&self) -> Option<bool> {
        None
    }
    fn abort(&mut self) -> Option<Failure> {
        None
    }
    /// MUST fail if a turn advanced after the last idle proof.
    fn finish(&mut self, exit: &ExitInfo) -> Outcome;
    fn terminal_evidence(&self) -> Option<String> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::{
        Capabilities, CommandSpec, Harness, HarnessManifest, LaunchContext, StreamParser,
    };
    use crate::model::RunRequest;

    /// A harness that overrides none of the held methods, like every existing adapter.
    struct Plain;
    struct NoopParser;
    impl StreamParser for NoopParser {
        fn on_stdout(&mut self, _line: &str) -> Vec<EventKind> {
            Vec::new()
        }
        fn finish(&mut self, _exit: &ExitInfo) -> Outcome {
            unreachable!("not driven")
        }
    }
    impl Harness for Plain {
        fn manifest(&self) -> HarnessManifest {
            HarnessManifest {
                id: "plain".into(),
                display_name: "Plain".into(),
                default_binary: "plain".into(),
                binary_env: "RHAND_PLAIN_BIN".into(),
                efforts: Vec::new(),
                billing_sensitive_env: Vec::new(),
                capabilities: Capabilities::default(),
                version_args: Vec::new(),
            }
        }
        fn command(&self, _r: &RunRequest, _c: &LaunchContext) -> crate::Result<CommandSpec> {
            Ok(CommandSpec::default())
        }
        fn parser(&self, _r: &RunRequest) -> Box<dyn StreamParser> {
            Box::new(NoopParser)
        }
    }

    fn ctx() -> LaunchContext {
        LaunchContext {
            binary: "x".into(),
            run_dir: "y".into(),
        }
    }

    #[test]
    fn defaults_match_design_7_5() {
        let (h, req) = (Plain, RunRequest::default());
        assert_eq!(h.held_caps(), None);
        assert!(matches!(
            h.held_command(&req, &ctx()),
            Err(RhandError::Unsupported(m)) if m.contains("plain")
        ));
        assert!(matches!(
            h.held_session(&req, &ctx()),
            Err(RhandError::Unsupported(_))
        ));
        assert!(h.held_receipts(WireDir::In, "{}").is_empty());
        assert!(h.held_receipts(WireDir::Out, "{}").is_empty());
    }

    #[test]
    fn mailbox_is_wire_additive_both_ways() {
        // Old request.json (no key) -> false.
        let old = r#"{"prompt":"p","harness":"claude"}"#;
        let req: RunRequest = serde_json::from_str(old).unwrap();
        assert!(!req.mailbox);
        // false serializes without the key, so old readers see an unchanged file.
        let v = serde_json::to_value(&req).unwrap();
        assert!(v.get("mailbox").is_none());
        // true round-trips.
        let on = RunRequest {
            mailbox: true,
            ..req
        };
        let v = serde_json::to_value(&on).unwrap();
        assert_eq!(v["mailbox"], true);
        let back: RunRequest = serde_json::from_value(v).unwrap();
        assert!(back.mailbox);
    }

    #[test]
    fn step_defaults_empty_and_wire_enums_use_snake_case() {
        let s = Step::default();
        assert!(s.events.is_empty() && s.writes.is_empty() && s.receipts.is_empty());
        assert!(!s.close_input);
        assert_eq!(
            serde_json::to_string(&DeliveryMode::Steer).unwrap(),
            "\"steer\""
        );
        assert_eq!(
            serde_json::to_string(&ReceiptKind::Attempted).unwrap(),
            "\"attempted\""
        );
        let r = Receipt {
            id: "m1".into(),
            kind: ReceiptKind::Rejected,
            native_ref: None,
            detail: String::new(),
        };
        assert!(serde_json::to_value(&r)
            .unwrap()
            .get("native_ref")
            .is_none());
    }
}
