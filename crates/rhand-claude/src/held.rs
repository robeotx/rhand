//! Held claude session (mailbox slice 1, DESIGN §2.3, §3.2, §3.4, §8c).
//!
//! `claude -p --output-format stream-json --verbose --input-format stream-json
//! --replay-user-messages` with stdin kept open. This module is pure per run: it turns
//! native stdout lines into events, receipts and writes, and never touches a pipe, file or
//! clock after construction. The supervisor owns all I/O.
//!
//! Interface assumptions for the runtime (L2):
//! - `Step.writes` are single JSON lines WITHOUT a trailing newline; the writer appends it.
//! - `deliver` is refused (typed `Err`) for text starting with `/` (`slash_text`), for a
//!   non-UUID message id, for a repeated id, for `Queue` while a turn may be running, and
//!   after `close`.
//! - A `Restart` delivery writes the interrupt at once and HOLDS the user frame inside the
//!   session; the frame is released by the next `result` (the interrupted turn's, normally).
//!   While a frame is held the phase is never `Idle`.
//!
//! Evidence rules:
//! - `delivered` = `command_lifecycle{queued}` and `consumed` = the `isReplay` echo, both
//!   keyed by the frame `uuid` (= the rhand message id). Nothing else is a receipt.
//! - Idle is proved only at a NEW `result` for which every frame written so far had already
//!   `started`. Any later `started`, `init`, `assistant`/`stream_event`, or frame write is a
//!   turn-advance signal; it drops the proof and the last-turn answer. An older result is
//!   never re-used (MB-H3).

use crate::parse::ClaudeParser;
use rhand_core::held::{
    Delivery, DeliveryMode, HeldSession, Phase, Receipt, ReceiptKind, Step, WireDir,
};
use rhand_core::*;
use serde_json::{json, Value};

/// Error-message prefix the CLI/MCP layers map to exit 2 `slash_text` (DESIGN §9).
pub const SLASH_TEXT: &str = "slash_text";

/// Native flags the held transport adds; a caller's `extra_args` must not redefine them.
pub const HELD_FLAGS: &[&str] = &["--input-format", "--replay-user-messages"];

/// Text that starts with `/` is a Claude slash command: it completes locally with no replay
/// echo, so it would break `consumed` evidence (DESIGN §8c). Whitespace-prefixed text is not
/// refused (F7).
pub fn refuse_slash(what: &str, text: &str) -> Result<(), RhandError> {
    if text.starts_with('/') {
        return Err(RhandError::Unsupported(format!(
            "{SLASH_TEXT}: held claude refuses {what} that starts with '/' (claude would run it \
             as a local slash command: no replay echo, so no consumed receipt). Reword it so it \
             does not start with '/'"
        )));
    }
    Ok(())
}

/// `--input-format stream-json --replay-user-messages` after the base flags (DESIGN §3.4).
/// Pure; reads no files. The prompt is NOT on stdin here: it is the session's first frame.
pub fn held_args(base: Vec<String>, extra_args: &[String]) -> Result<Vec<String>, RhandError> {
    for a in extra_args {
        let flag = a.split('=').next().unwrap_or(a);
        if HELD_FLAGS.contains(&flag) {
            return Err(RhandError::Unsupported(format!(
                "held claude sets {flag} itself; remove '{a}' from the passthrough args"
            )));
        }
    }
    let mut args = base;
    // Right after `-p --output-format stream-json --verbose`.
    let at = 4.min(args.len());
    args.splice(
        at..at,
        ["--input-format", "stream-json", "--replay-user-messages"].map(String::from),
    );
    Ok(args)
}

/// Serialized JSON never contains a raw newline, but U+2028/U+2029 are line terminators to
/// some JS line splitters; escape them so one frame is always one line.
fn one_line(v: &Value) -> String {
    let s = v.to_string();
    debug_assert!(!s.contains(['\n', '\r']));
    s.replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

/// The user frame (DESIGN §3.4). Text is user content only, never rewritten.
pub fn user_frame(id: &str, text: &str) -> String {
    one_line(&json!({
        "type": "user",
        "uuid": id,
        "session_id": "",
        "parent_tool_use_id": null,
        "message": { "role": "user", "content": text },
    }))
}

/// The interrupt control request (B P2).
pub fn interrupt_frame(request_id: &str) -> String {
    one_line(&json!({
        "type": "control_request",
        "request_id": request_id,
        "request": { "subtype": "interrupt" },
    }))
}

pub fn is_uuid_shaped(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 36
        && b.iter().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => *c == b'-',
            _ => c.is_ascii_hexdigit(),
        })
}

/// A random v4 UUID for the prompt frame (no new dependency: std `RandomState` is OS-seeded).
pub fn fresh_uuid() -> String {
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut b = [0u8; 16];
    for half in b.chunks_mut(8) {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u128(nanos);
        h.write_u64(N.fetch_add(1, Ordering::Relaxed));
        half.copy_from_slice(&h.finish().to_le_bytes());
    }
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

/// Recovery decode of one native line (DESIGN §4.6, `Harness::held_receipts`). Pure.
pub fn receipts_of(dir: WireDir, line: &str) -> Vec<Receipt> {
    let Ok(rec) = serde_json::from_str::<Value>(line.trim()) else {
        return Vec::new();
    };
    let ty = rec.get("type").and_then(Value::as_str);
    let mk = |id: &str, kind, detail: &str| {
        vec![Receipt {
            id: id.to_string(),
            kind,
            native_ref: None,
            detail: detail.to_string(),
        }]
    };
    match (dir, ty) {
        // Intent line: only a top-level user frame with a uuid; the text is never scanned.
        (WireDir::In, Some("user")) => match rec.get("uuid").and_then(Value::as_str) {
            Some(id) if rec.get("message").is_some() => {
                mk(id, ReceiptKind::Attempted, "intent: user frame")
            }
            _ => Vec::new(),
        },
        (WireDir::Out, Some("command_lifecycle")) => {
            match (
                rec.get("state").and_then(Value::as_str),
                rec.get("command_uuid").and_then(Value::as_str),
            ) {
                (Some("queued"), Some(id)) => {
                    mk(id, ReceiptKind::Delivered, "command_lifecycle queued")
                }
                _ => Vec::new(),
            }
        }
        (WireDir::Out, Some("user"))
            if rec.get("isReplay").and_then(Value::as_bool) == Some(true) =>
        {
            match rec.get("uuid").and_then(Value::as_str) {
                Some(id) => mk(id, ReceiptKind::Consumed, "user isReplay echo"),
                None => Vec::new(),
            }
        }
        _ => Vec::new(),
    }
}

struct Frame {
    id: String,
    /// The prompt is not a mailbox message: it never produces receipts.
    is_prompt: bool,
    started: bool,
    delivered: bool,
    consumed: bool,
}

struct TurnResult {
    usage: Usage,
    cumulative_usage: Option<Usage>,
    success: bool,
    interrupted: bool,
    failure_message: Option<String>,
}

/// How the stream stands after the latest `result`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Boundary {
    /// Every frame written had started before that result: idle is proved.
    Proven,
    /// Some written frame had not started: another turn is owed, so not idle.
    Unproven,
}

pub struct ClaudeHeld {
    parser: ClaudeParser,
    prompt: String,
    frames: Vec<Frame>,
    /// Frames held back behind an interrupt (restart), released by the next `result`.
    deferred: Vec<String>,
    interrupt_pending: Option<String>,
    interrupts_sent: u32,
    results: Vec<TurnResult>,
    boundary: Option<Boundary>,
    /// A turn-advance signal arrived (or the session just opened) after the latest result.
    advanced: bool,
    /// Anything at all from the child yet?
    seen_signal: bool,
    inits: u32,
    closed: bool,
    last_text: Option<String>,
    last_structured: Option<Value>,
    evidence: Option<String>,
    /// Set when a reported `total_cost_usd` fell below the last known running total: the
    /// cumulative model is contradicted, so the run's cost is unknown (MBD-M2).
    cost_decrease: Option<String>,
}

impl ClaudeHeld {
    /// `prompt_id` is the `uuid` of the first frame (use [`fresh_uuid`] in production).
    pub fn new(parser: ClaudeParser, prompt: String, prompt_id: String) -> Self {
        let mut s = ClaudeHeld {
            parser,
            prompt,
            frames: Vec::new(),
            deferred: Vec::new(),
            interrupt_pending: None,
            interrupts_sent: 0,
            results: Vec::new(),
            boundary: None,
            advanced: true,
            seen_signal: false,
            cost_decrease: None,
            inits: 0,
            closed: false,
            last_text: None,
            last_structured: None,
            evidence: None,
        };
        s.frames.push(Frame {
            id: prompt_id,
            is_prompt: true,
            started: false,
            delivered: false,
            consumed: false,
        });
        s
    }

    /// The last proved-or-ended turn's answer; cleared by any turn-advance signal.
    pub fn last_turn_text(&self) -> Option<&str> {
        self.last_text.as_deref()
    }

    /// Results seen so far in this process.
    pub fn results_seen(&self) -> usize {
        self.results.len()
    }

    fn advance(&mut self) {
        self.advanced = true;
        self.seen_signal = true;
        self.last_text = None;
        self.last_structured = None;
        self.evidence = None;
    }

    fn idle(&self) -> bool {
        !self.closed
            && !self.advanced
            && self.boundary == Some(Boundary::Proven)
            && self.deferred.is_empty()
            && self.interrupt_pending.is_none()
    }

    fn push_frame(&mut self, id: &str) {
        self.frames.push(Frame {
            id: id.to_string(),
            is_prompt: false,
            started: false,
            delivered: false,
            consumed: false,
        });
    }

    fn on_lifecycle(&mut self, rec: &Value, step: &mut Step) {
        let state = rec.get("state").and_then(Value::as_str).unwrap_or("");
        let id = rec
            .get("command_uuid")
            .and_then(Value::as_str)
            .unwrap_or("");
        if state == "started" {
            // Any `started` (ours or not) is a turn beginning.
            self.advance();
        }
        let Some(f) = self.frames.iter_mut().find(|f| f.id == id) else {
            return;
        };
        match state {
            "queued" if !f.delivered => {
                f.delivered = true;
                if !f.is_prompt {
                    step.receipts.push(Receipt {
                        id: id.to_string(),
                        kind: ReceiptKind::Delivered,
                        native_ref: None,
                        detail: "command_lifecycle queued".into(),
                    });
                }
            }
            "started" => f.started = true,
            _ => {}
        }
    }

    fn on_replay_echo(&mut self, rec: &Value, step: &mut Step) {
        if rec.get("isReplay").and_then(Value::as_bool) != Some(true) {
            return;
        }
        let id = rec.get("uuid").and_then(Value::as_str).unwrap_or("");
        if let Some(f) = self.frames.iter_mut().find(|f| f.id == id) {
            if !f.consumed {
                f.consumed = true;
                if !f.is_prompt {
                    step.receipts.push(Receipt {
                        id: id.to_string(),
                        kind: ReceiptKind::Consumed,
                        native_ref: None,
                        detail: "user isReplay echo".into(),
                    });
                }
            }
        }
    }

    fn on_control_response(&mut self, rec: &Value, step: &mut Step) {
        let rid = rec.pointer("/response/request_id").and_then(Value::as_str);
        if rid.is_some() && rid == self.interrupt_pending.as_deref() {
            // The result (not this ack) ends the interrupted turn, so the interrupt stays
            // pending; a refused interrupt is surfaced, and the held frame still waits for
            // the turn to end on its own.
            if rec.pointer("/response/subtype").and_then(Value::as_str) != Some("success") {
                step.events.push(EventKind::Notice {
                    text: format!("claude refused the restart interrupt: {rec}"),
                });
            }
        }
    }

    fn on_result(&mut self, line: &str, rec: &Value, step: &mut Step) {
        let interrupted = self.interrupt_pending.is_some()
            && rec.get("is_error").and_then(Value::as_bool) == Some(true)
            && rec.get("subtype").and_then(Value::as_str) == Some("error_during_execution");
        let n = self.results.len() + 1;
        let mut turn = TurnResult {
            usage: Usage::default(),
            cumulative_usage: None,
            success: false,
            interrupted,
            failure_message: None,
        };
        let mut completed = false;
        for e in self.parser.on_stdout(line) {
            match e {
                EventKind::Usage { usage, .. } => {
                    let usage = if crate::parse::model_usage(rec).is_some() {
                        turn.cumulative_usage = Some(usage.clone());
                        Usage {
                            cost_usd: usage.cost_usd,
                            cost_source: usage.cost_source,
                            ..crate::parse::usage_from(&rec["usage"])
                        }
                    } else {
                        usage
                    };
                    turn.usage = usage.clone();
                    // Tokens are per turn here (Q1, L2a), so the event is a delta. `total_cost_usd`
                    // is a RUNNING total over the process (L2a, 2 live runs, exact to 8 digits), so
                    // the delta is this total minus the previous turn's; unknown if either is.
                    // A total below the last KNOWN total (looking past missing values) contradicts
                    // the running-total model: that delta is unknown, never a clamped zero, and
                    // the run's cost becomes unknown (MBD-M2).
                    let mut u = usage;
                    if n > 1 {
                        let prev = self.results.last().and_then(|r| r.usage.cost_usd);
                        let last_known = self.results.iter().rev().find_map(|r| r.usage.cost_usd);
                        let decreased = matches!(
                            (u.cost_usd, last_known),
                            (Some(now), Some(before)) if now < before
                        );
                        if decreased {
                            let msg = format!(
                                "claude cost unknown: total_cost_usd decreased from {} to {} at turn \
                                 {n}; it is a running total, so a decrease contradicts it and no \
                                 incremental or run cost can be trusted",
                                last_known.unwrap_or_default(),
                                u.cost_usd.unwrap_or_default()
                            );
                            step.events.push(EventKind::Notice { text: msg.clone() });
                            self.cost_decrease.get_or_insert(msg);
                        }
                        // Once any decrease broke the model (this turn's included, recorded just
                        // above), no later delta is known again either (MBE-M2).
                        u.cost_usd = match (u.cost_usd, prev) {
                            (Some(now), Some(before)) if self.cost_decrease.is_none() => {
                                Some(now - before)
                            }
                            _ => None,
                        };
                        if u.cost_usd.is_none() {
                            u.cost_source = None;
                        }
                    }
                    step.events.push(EventKind::Usage {
                        usage: u,
                        delta: true,
                    });
                }
                EventKind::TurnCompleted {} => {
                    completed = true;
                    step.events.push(e);
                }
                EventKind::Error { failure } if interrupted => {
                    let why = rec
                        .get("terminal_reason")
                        .and_then(Value::as_str)
                        .unwrap_or("interrupted");
                    turn.failure_message = Some(failure.message);
                    step.events.push(EventKind::Notice {
                        text: format!(
                            "turn {n} interrupted by rhand restart (terminal_reason: {why})"
                        ),
                    });
                }
                EventKind::Error { failure } => {
                    turn.failure_message = Some(failure.message.clone());
                    step.events.push(EventKind::Error { failure });
                }
                other => step.events.push(other),
            }
        }
        turn.success = completed && turn.failure_message.is_none();

        // The snapshot: did every frame written so far start BEFORE this result?
        let all_started = self.frames.iter().all(|f| f.started);
        let proves = all_started && self.deferred.is_empty();
        self.boundary = Some(if proves {
            Boundary::Proven
        } else {
            Boundary::Unproven
        });
        self.advanced = false;
        self.seen_signal = true;
        self.interrupt_pending = None;
        self.last_text = None;
        self.last_structured = None;
        self.evidence = None;
        if turn.success {
            self.last_text = rec.get("result").and_then(Value::as_str).map(String::from);
            self.last_structured = rec
                .get("structured_output")
                .filter(|v| !v.is_null())
                .cloned();
            if proves {
                self.evidence = Some(format!("idle_proof@result#{n}"));
            }
        }
        self.results.push(turn);

        // Release frames held behind a restart interrupt. The write is itself a turn advance.
        if !self.deferred.is_empty() {
            step.writes.append(&mut self.deferred);
            self.advance();
        }
    }

    fn in_flight_failure(&self, exit: &ExitInfo) -> Failure {
        let stderr = exit.stderr_tail.trim().lines().last().unwrap_or("");
        let mut f = Failure::new(
            FailureClass::ProtocolError,
            format!(
                "turn {} was in flight when the harness exited (exit code {:?}, signal {:?}); \
                 the last idle proof does not cover it, so the run cannot be judged a success. {stderr}",
                self.results.len() + 1,
                exit.code,
                exit.signal
            ),
            "adapter",
        );
        f.native_code = Some("held_turn_in_flight".into());
        f
    }

    fn unproven_failure(&self) -> Failure {
        let pending: Vec<&str> = self
            .frames
            .iter()
            .filter(|f| !f.started)
            .map(|f| f.id.as_str())
            .collect();
        let mut f = Failure::new(
            FailureClass::ProtocolError,
            format!(
                "claude ended turn {} without proving idle: frame(s) [{}] were written but never \
                 started, so rhand cannot show the session finished its work",
                self.results.len(),
                pending.join(", ")
            ),
            "adapter",
        );
        f.native_code = Some("held_idle_unproven".into());
        f
    }

    /// Prefer the final cumulative model snapshot; otherwise sum per-turn reports.
    fn aggregate_usage(&self, warnings: &mut Vec<String>) -> Usage {
        fn sum(us: &[&Usage], get: impl Fn(&Usage) -> Option<u64>) -> Option<u64> {
            us.iter()
                .map(|u| get(u))
                .try_fold(0u64, |acc, v| v.map(|v| acc.saturating_add(v)))
        }
        let partial = self.parser.partial_usage();
        let mut us: Vec<&Usage> = match self
            .results
            .last()
            .and_then(|r| r.cumulative_usage.as_ref())
        {
            Some(usage) => vec![usage],
            None => self.results.iter().map(|r| &r.usage).collect(),
        };
        if partial != Usage::default() {
            us.push(&partial);
        }
        let mut out = Usage {
            input_tokens: sum(&us, |u| u.input_tokens),
            output_tokens: sum(&us, |u| u.output_tokens),
            cache_read_tokens: sum(&us, |u| u.cache_read_tokens),
            cache_write_tokens: sum(&us, |u| u.cache_write_tokens),
            reasoning_tokens: sum(&us, |u| u.reasoning_tokens),
            cost_usd: None,
            cost_source: None,
        };
        if us.len() == 1 {
            out.cost_usd = us[0].cost_usd;
            out.cost_source = us[0].cost_source.clone();
        } else if us.len() > 1 {
            // `total_cost_usd` is a running total across the process's turns (L2a), so the
            // last result's value is the run's cost. Unknown if that result reported none.
            out.cost_usd = us[us.len() - 1].cost_usd;
            out.cost_source = out.cost_usd.and(us[us.len() - 1].cost_source.clone());
            if out.cost_usd.is_none() && self.cost_decrease.is_none() {
                warnings.push(
                    "claude multi-turn cost unknown: the last result reported no cost".into(),
                );
            }
        }
        if let Some(why) = &self.cost_decrease {
            out.cost_usd = None;
            out.cost_source = None;
            warnings.push(why.clone());
        }
        out
    }
}

impl HeldSession for ClaudeHeld {
    fn open(&mut self) -> Step {
        let id = self.frames[0].id.clone();
        Step {
            writes: vec![user_frame(&id, &self.prompt)],
            ..Step::default()
        }
    }

    fn on_stdout(&mut self, line: &str) -> Step {
        let mut step = Step::default();
        let rec = match serde_json::from_str::<Value>(line.trim()) {
            Ok(v) if v.is_object() => v,
            // Malformed: the parser counts it and notes it.
            _ => {
                step.events = self.parser.on_stdout(line);
                return step;
            }
        };
        let ty = rec.get("type").and_then(Value::as_str).unwrap_or("");
        let sub = rec.get("subtype").and_then(Value::as_str).unwrap_or("");
        match ty {
            // Evidence only: they feed receipts and the idle proof, not the event stream.
            "command_lifecycle" => self.on_lifecycle(&rec, &mut step),
            "control_response" => self.on_control_response(&rec, &mut step),
            "result" => self.on_result(line, &rec, &mut step),
            _ => {
                match (ty, sub) {
                    ("system", "init") => {
                        self.advance();
                        self.inits += 1;
                    }
                    ("assistant", _) | ("stream_event", _) => self.advance(),
                    ("user", _) => self.on_replay_echo(&rec, &mut step),
                    _ => {}
                }
                let events = self.parser.on_stdout(line);
                // `init` repeats at every turn start; only the first is a session start.
                step.events.extend(events.into_iter().filter(|e| {
                    !(self.inits > 1 && matches!(e, EventKind::SessionStarted { .. }))
                }));
            }
        }
        step
    }

    fn on_stderr(&mut self, line: &str) -> Vec<EventKind> {
        self.parser.on_stderr(line)
    }

    fn deliver(&mut self, d: &Delivery) -> Result<Step, RhandError> {
        if self.closed {
            return Err(RhandError::Unsupported(
                "held claude input is closed; start a new run with --resume".into(),
            ));
        }
        refuse_slash("message text", &d.text)?;
        if !is_uuid_shaped(&d.id) {
            return Err(RhandError::Unsupported(format!(
                "held claude needs a UUID message id (it is the frame uuid that proves delivery); got {:?}",
                d.id
            )));
        }
        if self.frames.iter().any(|f| f.id == d.id) {
            return Err(RhandError::Unsupported(format!(
                "message id {} was already written to this claude session; rhand never resends",
                d.id
            )));
        }
        let mut step = Step::default();
        match d.mode {
            DeliveryMode::Queue if !self.idle() => {
                return Err(RhandError::Unsupported(
                    "a queued message is written only at a proved idle boundary; the runtime must hold it until phase() is idle".into(),
                ));
            }
            DeliveryMode::Restart if !self.idle() => {
                // Interrupt now; the frame waits for the turn to end (B P2: frame after result).
                if self.interrupt_pending.is_none() {
                    self.interrupts_sent += 1;
                    let rid = format!("rhand_int_{}", self.interrupts_sent);
                    step.writes.push(interrupt_frame(&rid));
                    step.events.push(EventKind::Notice {
                        text: format!("restart: interrupting the active turn for message {}", d.id),
                    });
                    self.interrupt_pending = Some(rid);
                }
                self.push_frame(&d.id);
                self.deferred.push(user_frame(&d.id, &d.text));
                // Not a new turn yet: the frame is not written. But idle is off (deferred).
            }
            _ => {
                self.push_frame(&d.id);
                step.writes.push(user_frame(&d.id, &d.text));
                // A frame write invalidates any idle proof and the last answer.
                self.advance();
            }
        }
        Ok(step)
    }

    fn close(&mut self) -> Step {
        self.closed = true;
        Step {
            close_input: true,
            ..Step::default()
        }
    }

    fn phase(&self) -> Phase {
        if self.closed {
            Phase::Closed
        } else if self.idle() {
            Phase::Idle
        } else if !self.seen_signal && self.results.is_empty() {
            Phase::Opening
        } else {
            Phase::InTurn
        }
    }

    fn abort(&mut self) -> Option<Failure> {
        self.parser.abort()
    }

    fn finish(&mut self, exit: &ExitInfo) -> Outcome {
        let mut base = self.parser.finish(exit);
        if self.results.is_empty() {
            // No turn ever ended: the parser's stream/stderr/exit classification stands.
            return base;
        }
        let mut warnings = std::mem::take(&mut base.warnings);
        base.usage = self.aggregate_usage(&mut warnings);
        let last = self.results.len() - 1;
        let earlier: Vec<String> = self.results[..last]
            .iter()
            .enumerate()
            .filter(|(_, r)| !r.success && !r.interrupted)
            .map(|(i, r)| {
                format!(
                    "turn {} ended in error: {}",
                    i + 1,
                    r.failure_message.as_deref().unwrap_or("unknown")
                )
            })
            .collect();
        warnings.extend(earlier);
        let last_ok = self.results[last].success;
        if self.advanced {
            // A turn advanced after the last result: no proof covers it (§3.2).
            base.status = Status::Failed;
            base.final_text = None;
            base.structured_output = None;
            base.failure = Some(self.in_flight_failure(exit));
        } else if last_ok && self.boundary == Some(Boundary::Unproven) {
            base.status = Status::Failed;
            base.final_text = None;
            base.structured_output = None;
            base.failure = Some(self.unproven_failure());
        } else if last_ok {
            // Proven success: the answer belongs to the turn that proved idle.
            base.status = Status::Succeeded;
            base.final_text = self.last_text.clone();
            base.structured_output = self.last_structured.clone();
        } else if self.boundary == Some(Boundary::Unproven) {
            warnings.push("frames were written that claude never started".into());
        }
        base.warnings = warnings;
        base
    }

    fn terminal_evidence(&self) -> Option<String> {
        self.evidence.clone()
    }
}
