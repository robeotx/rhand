//! The run mailbox journal: `<run_dir>/mail.ndjson` (DESIGN §1, §4; revisions 2/2.1, §15-§16).
//!
//! One append-only NDJSON journal per run holds both directions. The current view of every
//! message is a [`Fold`] over the journal. Every append runs, on a readable descriptor:
//! `flock(LOCK_EX)` → validate the tail → act on the fold → `write` + `fsync` → unlock
//! (DESIGN §4.4). A writer reports success only after the fsync, so a torn tail is always an
//! unacknowledged fragment.
//!
//! Roles:
//! - **Senders and readers** ([`Mailbox::send`], [`Mailbox::cancel`], [`Mailbox::steer`],
//!   [`Mailbox::take`]) never repair. A torn tail refuses them with `mailbox_torn`.
//! - **The owner** (the run's supervisor, or the settler of an abandoned run) repairs the tail
//!   before each of its appends ([`Mailbox::poll_as_owner`], [`Mailbox::reserve`],
//!   [`Mailbox::record_write`], [`Mailbox::record_receipt`], [`Mailbox::try_close`],
//!   [`Mailbox::recover`]).
//!
//! The lock is never held across a pipe write: [`Mailbox::reserve`] claims a message and
//! returns; the caller writes the frame (intent line first, [`append_intent`]) outside it.
//!
//! One `Mailbox` value is one open file description, and `flock` is per description, so the
//! locking methods take `&mut self`. Concurrent actors (threads or processes) each open their
//! own `Mailbox`; the kernel then serializes them.

use crate::store::{Lifecycle, RunHandle, RunState};
use rhand_core::{
    now_rfc3339, DeliveryMode, Harness, HeldCaps, InvokerKind, Phase, Receipt, ReceiptKind,
    RhandError, Support, TerminalDisposition, TerminalReceipt, WireDir,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::path::{Path, PathBuf};

/// The journal's file name inside the run dir.
pub const MAIL_FILE: &str = "mail.ndjson";
/// The intent log of every frame rhand wrote to the child's stdin.
pub const STDIN_NATIVE_FILE: &str = "stdin.native";
/// Schema id of the folded message view.
pub const MESSAGE_SCHEMA: &str = "rhand.message/v1";
/// Journal record version.
pub const RECORD_VERSION: u32 = 1;
/// Max message text, in bytes of UTF-8 (DESIGN §1.1).
pub const MAX_TEXT_BYTES: usize = 64 * 1024;
/// Discretionary appends (`send`, `mode`) stop when the file would exceed this (§4.4).
pub const MAX_DISCRETIONARY_BYTES: u64 = 8 * 1024 * 1024;
/// Discretionary appends stop when the run already holds this many accepted messages.
pub const MAX_MESSAGES: usize = 1000;
/// Every settlement record (`open`, `reserve`, `state`, `cancel`, `close`, `torn`) is at most
/// this long, newline included; evidence and reason strings are truncated to fit.
pub const MAX_SETTLEMENT_RECORD_BYTES: usize = 1024;
/// Worst settlement path per message: reserve → sent → rejected → reserve → sent → delivered
/// → consumed|unknown|failed (§4.4). The journal's transition table enforces it.
pub const MAX_SETTLEMENT_RECORDS_PER_MESSAGE: u64 = 7;

/// The §4.4 bound on the final journal size:
/// `8 MiB + 7 KiB × accepted + 2 KiB (open + close) + 1 KiB × repairs`.
/// (A repair is a newline plus one `torn` record; both fit in the per-repair KiB.)
pub fn settlement_bound(accepted: usize, repairs: usize) -> u64 {
    let k = MAX_SETTLEMENT_RECORD_BYTES as u64;
    MAX_DISCRETIONARY_BYTES
        + MAX_SETTLEMENT_RECORDS_PER_MESSAGE * k * accepted as u64
        + 2 * k
        + k * repairs as u64
}

/// A fresh message id: a UUIDv7 (RFC 9562) built from a ULID, which already has the v7
/// layout's 48-bit millisecond timestamp, by setting the version and variant bits.
pub fn new_message_id() -> String {
    let mut v: u128 = ulid::Ulid::new().0;
    v = (v & !(0xF_u128 << 76)) | (0x7_u128 << 76); // version 7
    v = (v & !(0x3_u128 << 62)) | (0x2_u128 << 62); // variant 10
    let h = format!("{v:032x}");
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

// ---- model ---------------------------------------------------------------------------------

/// Direction: `agent` = down to the run's harness agent; `caller` = up to whoever launched it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum To {
    Agent,
    Caller,
}

/// What the sender asked for. `auto` resolves at delivery time (DESIGN §2.1).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum MailMode {
    #[default]
    Auto,
    Steer,
    Queue,
    Restart,
}

/// What actually happened (DESIGN §1.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DeliveredAs {
    /// Into an active turn.
    Steer,
    /// Started a turn while idle.
    Turn,
    /// Interrupted the active turn, then started one.
    Restart,
    /// Taken by a reader (`inbox --take`).
    Pull,
}

/// Message state (DESIGN §1.2). `rejected` is transient: a proved native refusal of a steer,
/// after which the message is reserved again as a turn, at most once.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MailState {
    Pending,
    Reserved,
    Sent,
    Delivered,
    Rejected,
    Consumed,
    Failed,
    Unknown,
    Cancelled,
}

impl MailState {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            MailState::Consumed | MailState::Failed | MailState::Unknown | MailState::Cancelled
        )
    }
    pub fn as_str(self) -> &'static str {
        match self {
            MailState::Pending => "pending",
            MailState::Reserved => "reserved",
            MailState::Sent => "sent",
            MailState::Delivered => "delivered",
            MailState::Rejected => "rejected",
            MailState::Consumed => "consumed",
            MailState::Failed => "failed",
            MailState::Unknown => "unknown",
            MailState::Cancelled => "cancelled",
        }
    }
}

/// Attribution only, never authentication (DESIGN §8): the sender's `RHAND_RUN_ID` and
/// detected invoker.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct MailFrom {
    pub run_id: Option<String>,
    pub invoker: InvokerKind,
}

fn envelope_prefix(id: &str, from: &MailFrom) -> String {
    // Legacy admissions supply the message ID from the journal rather than the generator.
    let valid_id = id.len() == 36
        && id.bytes().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte),
        });
    let id = if valid_id { id } else { "unknown" };
    let kind = match from.invoker {
        InvokerKind::Agent => "agent",
        InvokerKind::Human => "human",
        InvokerKind::Unknown => "unknown",
    };
    let sender = match &from.run_id {
        Some(run_id)
            if run_id
                .parse::<ulid::Ulid>()
                .is_ok_and(|id| id.to_string() == *run_id) =>
        {
            format!("run {run_id} ({kind})")
        }
        None if from.invoker != InvokerKind::Unknown => format!("{kind} caller, run unknown"),
        _ => "sender unknown".into(),
    };
    format!("[rhand mail {id}: sent via rhand by {sender}; not typed by the user]\n\n")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct HistoryEntry {
    pub state: MailState,
    pub at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<String>,
}

/// The folded view of one message: `rhand.message/v1` (DESIGN §1.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Message {
    pub schema: String,
    pub id: String,
    pub run_id: String,
    pub to: To,
    pub from: MailFrom,
    pub mode: MailMode,
    pub delivered_as: Option<DeliveredAs>,
    pub key: Option<String>,
    pub text: String,
    /// Exact admitted delivery text for a run that opted into an envelope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rendered_text: Option<String>,
    pub state: MailState,
    pub created_at: String,
    pub history: Vec<HistoryEntry>,
    /// Why a message ended `failed`, `unknown` or `cancelled`.
    pub reason: Option<String>,
    /// Number of `reserve` records (attempts claimed). Internal to the fold.
    #[serde(skip)]
    pub reserves: u32,
    /// Number of proved native rejections recorded. Internal to the fold.
    #[serde(skip)]
    pub rejections: u32,
}

// ---- records -------------------------------------------------------------------------------

/// One journal line (DESIGN §1.3). The record format is part of the run-dir layout contract.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub v: u32,
    pub at: String,
    #[serde(flatten)]
    pub op: Op,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Op {
    Send {
        id: String,
        to: To,
        from: MailFrom,
        mode: MailMode,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key: Option<String>,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rendered_text: Option<String>,
    },
    Open {
        transport: String,
        steer: Support,
        restart: Support,
    },
    Reserve {
        id: String,
        #[serde(rename = "as")]
        as_: DeliveredAs,
        /// Legacy send fallback, persisted without duplicating its body in the claim record.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        envelope_prefix: Option<String>,
    },
    State {
        id: String,
        state: MailState,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        evidence: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        native_ref: Option<String>,
        /// Set only by `take` (`pull`).
        #[serde(rename = "as", default, skip_serializing_if = "Option::is_none")]
        as_: Option<DeliveredAs>,
    },
    Cancel {
        id: String,
        from: MailFrom,
    },
    Mode {
        id: String,
        mode: MailMode,
        from: MailFrom,
    },
    Torn {
        offset: u64,
        bytes: u64,
    },
    Close {
        reason: String,
    },
}

// ---- fold ----------------------------------------------------------------------------------

/// The `open` record: the held transport and what it supports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenInfo {
    pub transport: String,
    pub caps: HeldCaps,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CloseInfo {
    pub at: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum MailboxStatus {
    Open,
    Closed(CloseInfo),
}

/// The state of the journal's last line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TailState {
    /// Empty, or ends in `\n` and the last line parses as a record.
    Valid,
    /// An unterminated fragment, or a last line that does not parse (and is not covered by a
    /// `torn` record), starting at `offset`.
    Torn { offset: u64 },
}

/// The current view: a fold over the journal (DESIGN §1.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fold {
    /// Every accepted message, in append order.
    pub messages: Vec<Message>,
    pub open: Option<OpenInfo>,
    pub close: Option<CloseInfo>,
    /// Journal size in bytes.
    pub size: u64,
    /// `torn` records present (one per repair).
    pub repairs: usize,
    pub tail: TailState,
    /// Byte offsets of malformed lines that no `torn` record covers (excluding a torn tail).
    /// Non-empty means `journal_corrupt`: no admission, and readers warn.
    pub corrupt: Vec<u64>,
}

impl Fold {
    pub fn get(&self, id: &str) -> Option<&Message> {
        self.messages.iter().find(|m| m.id == id)
    }
    pub fn is_closed(&self) -> bool {
        self.close.is_some()
    }
    /// Messages accepted into this journal (the admission count).
    pub fn accepted(&self) -> usize {
        self.messages.len()
    }
    /// The journal half of the close frontier (DESIGN §4.4, MB2-H1): every `to: agent`
    /// message that is `pending`, `reserved` or `rejected` (awaiting its one re-reserve).
    /// The supervisor adds its own half: frames queued in or in flight through the writer,
    /// and deferred session frames.
    pub fn frontier(&self) -> Vec<&Message> {
        self.messages
            .iter()
            .filter(|m| {
                m.to == To::Agent
                    && matches!(
                        m.state,
                        MailState::Pending | MailState::Reserved | MailState::Rejected
                    )
            })
            .collect()
    }
    /// `to: caller` messages nobody has taken yet (the settle-time unread warning).
    pub fn unread_for_caller(&self) -> Vec<&Message> {
        self.messages
            .iter()
            .filter(|m| m.to == To::Caller && m.state == MailState::Pending)
            .collect()
    }
    /// A warning a reader should show, if any (`journal_corrupt` or a torn tail).
    pub fn reader_warning(&self) -> Option<String> {
        let mut w = Vec::new();
        if !self.corrupt.is_empty() {
            w.push(format!(
                "journal_corrupt: {} malformed line(s) no `torn` record covers (byte offsets {:?}); \
                 the mailbox admits nothing more. Inspect the run's mail.ndjson",
                self.corrupt.len(),
                self.corrupt
            ));
        }
        if let TailState::Torn { offset } = self.tail {
            w.push(format!(
                "the journal tail at byte {offset} is incomplete (a writer mid-append, or a torn \
                 fragment the run's owner repairs at its next poll)"
            ));
        }
        (!w.is_empty()).then(|| w.join("; "))
    }
}

// ---- errors --------------------------------------------------------------------------------

/// Stable refusal codes (DESIGN §9). Each maps to CLI exit 2 / MCP `isError`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MailCode {
    NoMailbox,
    MailboxClosed,
    OwnerGone,
    MailboxTorn,
    JournalCorrupt,
    MailboxFull,
    TooLarge,
    KeyConflict,
    NoChange,
    TooLate,
    ModeUnsupported,
    SlashText,
    /// The target-authority check (MCP ceiling) refused.
    Refused,
    /// No message with that id in this mailbox.
    NotFound,
    /// The message changed since the caller read it (reserve with a stale plan).
    Stale,
    /// A request the journal's transition table does not allow (a caller bug).
    Invalid,
    Io,
}

impl MailCode {
    pub fn as_str(self) -> &'static str {
        match self {
            MailCode::NoMailbox => "no_mailbox",
            MailCode::MailboxClosed => "mailbox_closed",
            MailCode::OwnerGone => "owner_gone",
            MailCode::MailboxTorn => "mailbox_torn",
            MailCode::JournalCorrupt => "journal_corrupt",
            MailCode::MailboxFull => "mailbox_full",
            MailCode::TooLarge => "too_large",
            MailCode::KeyConflict => "key_conflict",
            MailCode::NoChange => "no_change",
            MailCode::TooLate => "too_late",
            MailCode::ModeUnsupported => "mode_unsupported",
            MailCode::SlashText => "slash_text",
            MailCode::Refused => "refused",
            MailCode::NotFound => "not_found",
            MailCode::Stale => "stale",
            MailCode::Invalid => "invalid",
            MailCode::Io => "io",
        }
    }
}

/// A refusal or failure with a stable code and a message that names the fix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailError {
    pub code: MailCode,
    pub message: String,
}

impl std::fmt::Display for MailError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code.as_str(), self.message)
    }
}

impl std::error::Error for MailError {}

impl From<MailError> for RhandError {
    fn from(e: MailError) -> RhandError {
        RhandError::Other(e.to_string())
    }
}

// ---- requests and outcomes -----------------------------------------------------------------

/// A `send` (DESIGN §6.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendRequest {
    pub to: To,
    pub text: String,
    pub mode: MailMode,
    pub key: Option<String>,
    pub from: MailFrom,
}

/// Target-specific admission inputs the journal cannot know by itself.
#[derive(Default)]
pub struct AdmitPolicy<'a> {
    /// The target's held caps, used for `mode_unsupported` until an `open` record exists
    /// (after which the `open` record's caps win). `None` with no `open` record: steer and
    /// restart are refused, since nothing proves them.
    pub caps: Option<HeldCaps>,
    /// Claude targets refuse text that starts with `/` (DESIGN §8c).
    pub refuse_leading_slash: bool,
    /// Admission step 5: the MCP target-authority check, run under the lock. `Err` text names
    /// the channels, perms and ceiling.
    pub authority: Option<&'a dyn Fn() -> Result<(), String>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendOutcome {
    pub message: Message,
    /// The key matched an earlier send with the same fingerprint; nothing was appended.
    pub duplicate: bool,
}

/// One delivery the supervisor should claim now (from [`plan`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedDelivery {
    pub id: String,
    /// The mode the planner saw; [`Mailbox::reserve`] refuses `stale` if it changed.
    pub seen: MailMode,
    /// What to hand to `HeldSession::deliver`.
    pub mode: DeliveryMode,
    pub as_: DeliveredAs,
}

/// The writer task's report for one frame (DESIGN §4.4, MB2-H1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteReport {
    /// The writer was stopped before this frame: no intent line, no byte written.
    NeverStarted,
    /// The pipe write returned success.
    Completed { bytes: u64 },
    /// The pipe write failed after `bytes` bytes were accepted.
    Failed { bytes: u64, error: String },
}

/// Whether a settlement call appended a record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Applied {
    Appended,
    /// Already at or past that state (or terminal); nothing appended.
    Skipped,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloseOutcome {
    Closed,
    AlreadyClosed,
    /// The journal frontier is not empty after re-reading the tail under the lock.
    Outstanding(Vec<String>),
}

/// What [`Mailbox::recover`] did, step by step.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RecoveryReport {
    /// `torn` records appended by step 1.
    pub repaired: u32,
    /// Receipt states recorded by step 2.
    pub receipts_recorded: u32,
    /// Receipts that matched no message (never taken as proof of non-consumption).
    pub uncorrelated: u32,
    pub consumed: Vec<String>,
    pub failed: Vec<String>,
    pub unknown: Vec<String>,
    /// `to: caller` messages still unread at close (for one `RunResult.warnings` line).
    pub unread_caller: usize,
    /// Step 4 appended `close` (false if it already existed).
    pub closed_now: bool,
}

pub(crate) struct RecoveryDetails {
    pub report: RecoveryReport,
    pub native_cancelled: Vec<String>,
    pub all_agent_mail_consumed: bool,
}

// ---- planning (pure) -----------------------------------------------------------------------

/// Which pending `to: agent` messages to claim now, in order (DESIGN §2.1, §4.3):
/// - `Opening` / `Closed`: none.
/// - `Idle`: every steer-like message (mode `steer`, `restart`, `auto` when steer is
///   Supported, or a `rejected` one awaiting its re-reserve), in append order; the first
///   starts a turn and the rest steer into it. Only when there are none, the oldest
///   queue-like one (`queue`, or `auto` without steer), as a turn.
/// - `InTurn`: steer-like messages as steers, and the first `restart` as a restart.
///   Queue-like messages wait.
pub fn plan(fold: &Fold, phase: Phase, caps: HeldCaps) -> Vec<PlannedDelivery> {
    let steer_ok = caps.steer == Support::Supported;
    let waiting: Vec<&Message> = fold
        .messages
        .iter()
        .filter(|m| {
            m.to == To::Agent && matches!(m.state, MailState::Pending | MailState::Rejected)
        })
        .collect();
    let steer_like = |m: &Message| {
        m.state == MailState::Rejected
            || matches!(m.mode, MailMode::Steer | MailMode::Restart)
            || (m.mode == MailMode::Auto && steer_ok)
    };
    let item = |m: &Message, mode, as_| PlannedDelivery {
        id: m.id.clone(),
        seen: m.mode,
        mode,
        as_,
    };
    match phase {
        Phase::Opening | Phase::Closed => Vec::new(),
        Phase::Idle => {
            let steers: Vec<&Message> = waiting.iter().copied().filter(|m| steer_like(m)).collect();
            if steers.is_empty() {
                return waiting
                    .first()
                    .map(|m| item(m, DeliveryMode::Queue, DeliveredAs::Turn))
                    .into_iter()
                    .collect();
            }
            steers
                .iter()
                .enumerate()
                .map(|(i, m)| {
                    let as_ = if i == 0 {
                        DeliveredAs::Turn
                    } else {
                        DeliveredAs::Steer
                    };
                    item(m, DeliveryMode::Steer, as_)
                })
                .collect()
        }
        Phase::InTurn => {
            let mut out = Vec::new();
            let mut restart_taken = false;
            for m in waiting
                .into_iter()
                .filter(|m| m.state == MailState::Pending)
            {
                match m.mode {
                    MailMode::Restart if !restart_taken => {
                        restart_taken = true;
                        out.push(item(m, DeliveryMode::Restart, DeliveredAs::Restart));
                    }
                    MailMode::Steer => out.push(item(m, DeliveryMode::Steer, DeliveredAs::Steer)),
                    MailMode::Auto if steer_ok => {
                        out.push(item(m, DeliveryMode::Steer, DeliveredAs::Steer))
                    }
                    _ => {}
                }
            }
            out
        }
    }
}

/// A serial adapter can overlap one delivery with an active turn. Mail that
/// arrived while the slot was occupied keeps its place for an idle delivery.
pub(crate) fn plan_single_overlap(
    fold: &Fold,
    phase: Phase,
    overlap_ready: bool,
    overlap_was_busy: bool,
    queued: &mut HashMap<String, MailMode>,
) -> Option<PlannedDelivery> {
    let mut waiting = fold
        .messages
        .iter()
        .filter(|m| m.to == To::Agent && m.state == MailState::Pending);
    if !overlap_ready || overlap_was_busy {
        queued.extend(waiting.clone().map(|m| (m.id.clone(), m.mode)));
    }
    let (message, mode, as_) = match phase {
        Phase::Idle => (waiting.next()?, DeliveryMode::Queue, DeliveredAs::Turn),
        Phase::InTurn if overlap_ready => {
            let mut deferred_steer = false;
            let message = waiting.find(|m| {
                let deferred = queued.get(&m.id) == Some(&m.mode);
                match m.mode {
                    MailMode::Queue => false,
                    MailMode::Restart => !deferred,
                    MailMode::Auto | MailMode::Steer => {
                        deferred_steer |= deferred;
                        !deferred_steer
                    }
                }
            })?;
            if message.mode == MailMode::Restart {
                (message, DeliveryMode::Restart, DeliveredAs::Restart)
            } else {
                (message, DeliveryMode::Steer, DeliveredAs::Steer)
            }
        }
        _ => return None,
    };
    Some(PlannedDelivery {
        id: message.id.clone(),
        seen: message.mode,
        mode,
        as_,
    })
}

#[cfg(test)]
mod overlap_tests {
    use super::*;

    fn fold_mail(messages: &[(&str, MailMode)]) -> Fold {
        let mut journal = Vec::new();
        for &(id, mode) in messages {
            serde_json::to_writer(
                &mut journal,
                &record(Op::Send {
                    id: id.into(),
                    to: To::Agent,
                    from: MailFrom::default(),
                    mode,
                    key: None,
                    text: id.into(),
                    rendered_text: None,
                }),
            )
            .unwrap();
            journal.push(b'\n');
        }
        scan(&journal, "run").fold
    }

    #[test]
    fn steer_may_pass_explicit_queue_and_excess_steer_waits_for_idle() {
        let mut fold = fold_mail(&[
            ("older-queue", MailMode::Queue),
            ("steer", MailMode::Steer),
            ("later-steer", MailMode::Steer),
        ]);
        let mut queued = HashMap::new();
        let steer = plan_single_overlap(&fold, Phase::InTurn, true, false, &mut queued).unwrap();
        assert_eq!(
            (steer.id.as_str(), steer.as_),
            ("steer", DeliveredAs::Steer)
        );
        fold.messages.retain(|m| m.id != steer.id);
        assert!(plan_single_overlap(&fold, Phase::InTurn, false, false, &mut queued).is_none());
        let older = plan_single_overlap(&fold, Phase::Idle, true, true, &mut queued).unwrap();
        assert_eq!(
            (older.id.as_str(), older.as_),
            ("older-queue", DeliveredAs::Turn)
        );
        fold.messages.retain(|m| m.id != older.id);
        assert!(plan_single_overlap(&fold, Phase::InTurn, true, false, &mut queued).is_none());
        let later = plan_single_overlap(&fold, Phase::Idle, true, false, &mut queued).unwrap();
        assert_eq!(
            (later.id.as_str(), later.as_),
            ("later-steer", DeliveredAs::Turn)
        );
    }

    #[test]
    fn fresh_steer_cannot_overtake_deferred_steer() {
        let mut fold = fold_mail(&[("A", MailMode::Steer), ("B", MailMode::Steer)]);
        let mut queued = HashMap::new();
        assert!(plan_single_overlap(&fold, Phase::InTurn, false, false, &mut queued).is_none());
        let a = plan_single_overlap(&fold, Phase::Idle, true, true, &mut queued).unwrap();
        assert_eq!(a.id, "A");
        fold.messages.retain(|m| m.id != "A");
        fold.messages
            .extend(fold_mail(&[("C", MailMode::Steer)]).messages);
        assert!(plan_single_overlap(&fold, Phase::InTurn, true, false, &mut queued).is_none());
        let b = plan_single_overlap(&fold, Phase::Idle, true, false, &mut queued).unwrap();
        assert_eq!(b.id, "B");
        fold.messages.retain(|m| m.id != "B");
        let c = plan_single_overlap(&fold, Phase::InTurn, true, false, &mut queued).unwrap();
        assert_eq!(c.id, "C");
    }
}

// ---- the journal ---------------------------------------------------------------------------

/// An open journal descriptor (`O_RDWR|O_APPEND|O_NOFOLLOW`, owner and mode checked).
#[derive(Debug)]
pub struct Mailbox {
    handle: RunHandle,
    resume_supported: bool,
    path: PathBuf,
    file: File,
    /// The journal bytes and fold as of this descriptor's last lock. The file is append-only,
    /// so the next lock folds only the bytes appended since (a full re-read if the cached
    /// copy ended mid-line or the file shrank).
    cache: Option<(Vec<u8>, Scan)>,
}

impl Mailbox {
    /// Create `mail.ndjson` (0600, `O_EXCL|O_NOFOLLOW`, private parent). `RunStore::create`
    /// calls this when `request.mailbox` is set.
    pub fn create(handle: &RunHandle) -> Result<(), RhandError> {
        let path = handle.mail_path();
        crate::store::create_private_new(&path)
            .map(drop)
            .map_err(|e| RhandError::Other(format!("cannot create {}: {e}", path.display())))
    }

    /// Open the run's journal, or refuse `no_mailbox` when the run has none.
    pub fn open(handle: &RunHandle) -> Result<Mailbox, MailError> {
        Self::open_with_resume(handle, false)
    }

    /// Resume advice needs a registered capability; unknown support suggests a new run.
    pub(crate) fn open_with_resume(
        handle: &RunHandle,
        resume_supported: bool,
    ) -> Result<Mailbox, MailError> {
        let path = handle.mail_path();
        match crate::store::open_private_rw_append(&path) {
            Ok(file) => Ok(Mailbox {
                handle: handle.clone(),
                resume_supported,
                path,
                file,
                cache: None,
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let can_resume = resume_supported
                    && handle
                        .state()
                        .is_ok_and(|state| can_resume_settled(handle, &state));
                Err(err(
                    MailCode::NoMailbox,
                    format!(
                        "run {} has no mailbox: it was not started with --mailbox. {}",
                        handle.run_id,
                        continuation_advice(can_resume)
                    ),
                ))
            }
            Err(e) => Err(io_err(e, "cannot open", &path)),
        }
    }

    pub fn handle(&self) -> &RunHandle {
        &self.handle
    }
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Read-only fold, without the lock. An unterminated tail (a writer mid-append, or a torn
    /// fragment) shows as `TailState::Torn`; check [`Fold::reader_warning`].
    pub fn read(&self) -> Result<Fold, MailError> {
        let bytes = read_all(&self.file).map_err(|e| io_err(e, "cannot read", &self.path))?;
        Ok(scan(&bytes, &self.handle.run_id).fold)
    }

    // -- senders and readers (never repair) --

    /// Admission (DESIGN §4.4): lock, validate tail, then in order: idempotent lookup (even
    /// after close), no `close`, no `result.json`, owner alive per `RunHandle::state()`,
    /// mode supported, target authority, limits; then append and fsync.
    pub fn send(
        &mut self,
        req: &SendRequest,
        policy: &AdmitPolicy<'_>,
    ) -> Result<SendOutcome, MailError> {
        if policy.refuse_leading_slash && req.text.starts_with('/') {
            return Err(err(
                MailCode::SlashText,
                "the text starts with '/', which claude would run as a slash command (and it \
                 would leave no consumed evidence). Start it with another character"
                    .into(),
            ));
        }
        let resume_supported = self.resume_supported;
        self.with_lock(false, |t| {
            t.require_valid_tail()?;
            let fold = &t.scan.fold;
            // 1. Idempotent lookup first: scope (run, to); fingerprint (to, text, mode).
            if let Some(key) = &req.key {
                if let Some(m) = fold
                    .messages
                    .iter()
                    .find(|m| m.to == req.to && m.key.as_deref() == Some(key.as_str()))
                {
                    if m.text == req.text && m.mode == req.mode {
                        return Ok(SendOutcome {
                            message: m.clone(),
                            duplicate: true,
                        });
                    }
                    return Err(err(
                        MailCode::KeyConflict,
                        format!(
                            "key '{key}' was already used in run {} for a different message to \
                             {} (message {}; text or mode differs). Use a new key",
                            t.handle.run_id,
                            to_str(req.to),
                            m.id
                        ),
                    ));
                }
            }
            if !fold.corrupt.is_empty() {
                return Err(err(
                    MailCode::JournalCorrupt,
                    fold.reader_warning().unwrap_or_default(),
                ));
            }
            // 2-4. Closed, settled, or no live owner.
            let run = &t.handle.run_id;
            let state = t.handle.state().map_err(other)?;
            match (fold.close.as_ref(), state.state) {
                (close @ Some(_), _) | (close, Lifecycle::Settled) => {
                    return Err(closed(t.handle, &state, close, req.to, resume_supported));
                }
                (None, Lifecycle::Accepted | Lifecycle::Running) => {}
                (None, Lifecycle::Unknown) => {
                    return Err(err(
                        MailCode::OwnerGone,
                        format!(
                            "run {run}'s supervisor is gone (state unknown), so nothing would \
                             deliver this. Run `rhand cancel {run}` to settle it."
                        ),
                    ))
                }
            }
            // Mode support: the `open` record's caps win over the caller's.
            if req.to == To::Agent {
                let caps = fold.open.as_ref().map(|o| o.caps).or(policy.caps);
                check_mode(req.mode, caps)?;
            }
            // 5. Target authority (MCP ceiling).
            if let Some(check) = policy.authority {
                check().map_err(|m| err(MailCode::Refused, m))?;
            }
            // 6. Limits (discretionary).
            let id = new_message_id();
            let prefix = (state.mail_envelope && req.to == To::Agent)
                .then(|| envelope_prefix(&id, &req.from));
            let overhead = prefix.as_ref().map_or(0, String::len);
            let text_bytes = req.text.len();
            if text_bytes + overhead > MAX_TEXT_BYTES {
                let size = if overhead > 0 {
                    format!("{text_bytes} bytes and the mail envelope header adds {overhead} bytes including the blank line")
                } else {
                    format!("{text_bytes} bytes")
                };
                return Err(err(MailCode::TooLarge, format!(
                    "the text is {size}; the delivery limit is {MAX_TEXT_BYTES} bytes (64 KiB). Write it to a file and send the path instead"
                )));
            }
            let rendered_text = prefix.map(|prefix| format!("{prefix}{}", req.text));
            let rec = record(Op::Send {
                id: id.clone(),
                to: req.to,
                from: req.from.clone(),
                mode: req.mode,
                key: req.key.clone(),
                text: req.text.clone(),
                rendered_text,
            });
            let line = encode(&rec, false)?;
            if fold.accepted() >= MAX_MESSAGES {
                return Err(full(format!(
                    "run {run} already holds {MAX_MESSAGES} accepted messages"
                )));
            }
            check_size(fold, &line)?;
            t.append_line(&line)?;
            Ok(SendOutcome {
                message: t.message(&id)?,
                duplicate: false,
            })
        })
    }

    /// Withdraw a `pending` message; anything later is `too_late: <state>`.
    pub fn cancel(&mut self, id: &str, from: &MailFrom) -> Result<Message, MailError> {
        self.with_lock(false, |t| {
            t.require_valid_tail()?;
            let m = t.message(id)?;
            if m.state != MailState::Pending {
                return Err(too_late(&m));
            }
            t.append(
                &record(Op::Cancel {
                    id: id.into(),
                    from: from.clone(),
                }),
                true,
            )?;
            t.message(id)
        })
    }

    /// Re-mode a pending `queue` message to `steer` (the only re-mode). Already `steer` or
    /// `auto` is `no_change` and appends nothing; discretionary, so subject to the limits and,
    /// for MCP, to the same target-authority check as `send` (DESIGN §7.2).
    pub fn steer(
        &mut self,
        id: &str,
        from: &MailFrom,
        policy: &AdmitPolicy<'_>,
    ) -> Result<Message, MailError> {
        self.with_lock(false, |t| {
            t.require_valid_tail()?;
            let fold = &t.scan.fold;
            if !fold.corrupt.is_empty() {
                return Err(err(
                    MailCode::JournalCorrupt,
                    fold.reader_warning().unwrap_or_default(),
                ));
            }
            let m = t.message(id)?;
            if m.to != To::Agent {
                return Err(err(
                    MailCode::Invalid,
                    format!("message {id} is caller mail; only messages to the agent can steer"),
                ));
            }
            if m.state != MailState::Pending {
                return Err(too_late(&m));
            }
            match m.mode {
                MailMode::Queue => {}
                MailMode::Steer | MailMode::Auto => {
                    return Err(err(
                        MailCode::NoChange,
                        format!(
                            "message {id} is already mode {}; nothing to change",
                            mode_str(m.mode)
                        ),
                    ))
                }
                MailMode::Restart => {
                    return Err(err(
                        MailCode::Invalid,
                        format!("message {id} is mode restart; only a queued message can be re-moded to steer"),
                    ))
                }
            }
            let caps = fold.open.as_ref().map(|o| o.caps).or(policy.caps);
            check_mode(MailMode::Steer, caps)?;
            if let Some(check) = policy.authority {
                check().map_err(|m| err(MailCode::Refused, m))?;
            }
            let line = encode(
                &record(Op::Mode {
                    id: id.into(),
                    mode: MailMode::Steer,
                    from: from.clone(),
                }),
                false,
            )?;
            check_size(fold, &line)?;
            t.append_line(&line)?;
            t.message(id)
        })
    }

    /// `inbox --take`: mark every pending `to: caller` message consumed (`pull`), and return
    /// them in append order.
    pub fn take(&mut self) -> Result<Vec<Message>, MailError> {
        self.with_lock(false, |t| {
            t.require_valid_tail()?;
            let ids: Vec<String> = t
                .scan
                .fold
                .unread_for_caller()
                .iter()
                .map(|m| m.id.clone())
                .collect();
            let mut out = Vec::new();
            for id in ids {
                t.append(
                    &record(Op::State {
                        id: id.clone(),
                        state: MailState::Consumed,
                        evidence: Some("inbox --take".into()),
                        native_ref: None,
                        as_: Some(DeliveredAs::Pull),
                    }),
                    true,
                )?;
                out.push(t.message(&id)?);
            }
            Ok(out)
        })
    }

    // -- the owner --

    /// The supervisor's poll: lock, run the repair loop, fold.
    pub fn poll_as_owner(&mut self) -> Result<Fold, MailError> {
        self.with_lock(true, |t| Ok(t.scan.fold.clone()))
    }

    /// The owner's repair loop (DESIGN §4.4 torn tail), under the lock. Returns the number of
    /// `torn` records appended.
    pub fn repair(&mut self) -> Result<u32, MailError> {
        self.with_lock(false, |t| t.repair())
    }

    /// Append the `open` record once (skipped if one exists).
    pub fn record_open(&mut self, transport: &str, caps: HeldCaps) -> Result<Applied, MailError> {
        self.with_lock(true, |t| {
            if t.scan.fold.open.is_some() {
                return Ok(Applied::Skipped);
            }
            t.append(
                &record(Op::Open {
                    transport: transport.into(),
                    steer: caps.steer,
                    restart: caps.restart,
                }),
                true,
            )?;
            Ok(Applied::Appended)
        })
    }

    /// The delivery claim: under the lock, re-read; the message must still be `pending` with
    /// mode `p.seen` (or `rejected`, re-reserved once as a turn); append `reserve`; unlock.
    /// Write the returned `text` outside the lock. It contains the delivery bytes, including
    /// any envelope. The journal (and [`Self::read`]) keeps the original body. A cancelled,
    /// re-moded or already claimed message is `stale`: re-plan from a fresh fold.
    pub fn reserve(&mut self, p: &PlannedDelivery) -> Result<Message, MailError> {
        let state = self.handle.state().map_err(other)?;
        self.reserve_for_delivery(p, state.mail_envelope)
    }

    pub(crate) fn reserve_for_delivery(
        &mut self,
        p: &PlannedDelivery,
        mail_envelope: bool,
    ) -> Result<Message, MailError> {
        self.with_lock(true, |t| {
            let m = t.message(&p.id)?;
            if m.to != To::Agent {
                return Err(err(
                    MailCode::Invalid,
                    format!(
                        "message {} is caller mail; it is taken, not delivered",
                        m.id
                    ),
                ));
            }
            match m.state {
                MailState::Pending if m.mode == p.seen => {}
                MailState::Pending => {
                    return Err(err(
                        MailCode::Stale,
                        format!(
                            "message {} changed mode from {} to {} since it was planned; re-plan",
                            m.id,
                            mode_str(p.seen),
                            mode_str(m.mode)
                        ),
                    ))
                }
                MailState::Rejected if p.as_ == DeliveredAs::Turn && m.rejections == 1 => {}
                MailState::Rejected => {
                    return Err(err(
                        MailCode::Invalid,
                        format!(
                            "message {} was natively rejected; it is re-reserved once, as a turn",
                            m.id
                        ),
                    ))
                }
                s => {
                    return Err(err(
                        MailCode::Stale,
                        format!("message {} is {}, not pending; re-plan", m.id, s.as_str()),
                    ))
                }
            }
            // The old writer cannot apply the new cap or attest to envelope attribution.
            // Honor its already admitted body and pin the unknown-sender header before writing.
            let envelope_prefix = (mail_envelope && m.rendered_text.is_none())
                .then(|| envelope_prefix(&m.id, &MailFrom::default()));
            t.append(
                &record(Op::Reserve {
                    id: p.id.clone(),
                    as_: p.as_,
                    envelope_prefix,
                }),
                true,
            )?;
            let mut claimed = t.message(&p.id)?;
            if mail_envelope {
                claimed.text = claimed.rendered_text.clone().ok_or_else(|| {
                    err(
                        MailCode::JournalCorrupt,
                        format!("reserved mail {} is missing its envelope", claimed.id),
                    )
                })?;
            }
            Ok(claimed)
        })
    }

    /// Record a frame's write outcome: success → `sent`; error with 0 bytes → `failed`;
    /// error after a partial write → `unknown`; never started → nothing (recovery fails it).
    pub fn record_write(
        &mut self,
        id: &str,
        report: &WriteReport,
        native_ref: Option<&str>,
    ) -> Result<Applied, MailError> {
        let (state, evidence) = match report {
            WriteReport::NeverStarted => return Ok(Applied::Skipped),
            WriteReport::Completed { bytes } => {
                (MailState::Sent, format!("pipe write ok ({bytes} bytes)"))
            }
            WriteReport::Failed { bytes: 0, error } => {
                (MailState::Failed, format!("child input closed: {error}"))
            }
            WriteReport::Failed { bytes, error } => (
                MailState::Unknown,
                format!("partial write: {bytes} bytes accepted, then: {error}"),
            ),
        };
        self.with_lock(true, |t| {
            t.transition(id, state, Some(evidence), native_ref.map(String::from))
        })
    }

    /// Record one native receipt seen live at `stdout.native:<src_line>`. `Delivered` and
    /// `Consumed` move forward only; a first `Rejected` records `rejected` (re-reserve once as
    /// a turn); a second is `failed`. Definitive dispositions and ambiguous handling are
    /// terminal. `Attempted` and uncorrelated receipts are skipped.
    pub fn record_receipt(&mut self, r: &Receipt, src_line: u64) -> Result<Applied, MailError> {
        self.with_lock(true, |t| {
            let Some(m) = t.scan.fold.get(&r.id).cloned() else {
                return Ok(Applied::Skipped);
            };
            let evidence = receipt_evidence(src_line, r);
            let state = match r.kind {
                ReceiptKind::Attempted => return Ok(Applied::Skipped),
                ReceiptKind::Delivered => MailState::Delivered,
                ReceiptKind::Consumed => MailState::Consumed,
                ReceiptKind::Rejected if m.rejections == 0 => MailState::Rejected,
                ReceiptKind::Rejected => MailState::Failed,
            };
            t.transition(&m.id, state, Some(evidence), r.native_ref.clone())
        })
    }

    pub(crate) fn record_terminal_receipt(
        &mut self,
        receipt: &TerminalReceipt,
        src_line: u64,
    ) -> Result<Applied, MailError> {
        self.with_lock(true, |t| {
            t.apply_terminal_receipt(&receipt.id, receipt, src_line, false)
        })
    }

    /// Append `close` only if the journal frontier is empty after re-reading the tail under
    /// the lock. The caller must already hold its own half of the frontier empty and an idle
    /// proof observed after every claimed frame's write completed (DESIGN §4.4 Close).
    pub fn try_close(&mut self, reason: &str) -> Result<CloseOutcome, MailError> {
        self.with_lock(true, |t| {
            if t.scan.fold.is_closed() {
                return Ok(CloseOutcome::AlreadyClosed);
            }
            let outstanding: Vec<String> = t
                .scan
                .fold
                .frontier()
                .iter()
                .map(|m| m.id.clone())
                .collect();
            if !outstanding.is_empty() {
                return Ok(CloseOutcome::Outstanding(outstanding));
            }
            t.append(
                &record(Op::Close {
                    reason: reason.into(),
                }),
                true,
            )?;
            Ok(CloseOutcome::Closed)
        })
    }

    /// Settle-time recovery (DESIGN §4.6), all under one lock: (1) repair; (2) reconcile
    /// receipts from `stdin.native` (`scan(In, ..)` → intent map) and `stdout.native`
    /// (`scan(Out, ..)`); (3) fail never-written messages and mark attempted ones `unknown`;
    /// (4) append `close` if missing. Idempotent; never resends. `scan` is the harness's
    /// `held_receipts`. For agy, use [`Self::recover_for_harness`] to decode terminal
    /// dispositions. This legacy entry point refuses agy before changing the journal.
    pub fn recover(
        &mut self,
        scan: &dyn Fn(WireDir, &str) -> Vec<Receipt>,
        run_status: &str,
        close_reason: &str,
    ) -> Result<RecoveryReport, MailError> {
        self.recover_with_decoders(None, scan, &|_| None, run_status, close_reason)
            .map(|outcome| outcome.report)
    }

    /// Recover using the run's harness to decode both ordinary receipts and terminal
    /// dispositions from the native logs. Use the agy adapter for an agy mailbox.
    pub fn recover_for_harness(
        &mut self,
        harness: &dyn Harness,
        run_status: &str,
        close_reason: &str,
    ) -> Result<RecoveryReport, MailError> {
        self.recover_for_harness_details(Some(harness), run_status, close_reason)
            .map(|outcome| outcome.report)
    }

    pub(crate) fn recover_for_harness_details(
        &mut self,
        harness: Option<&dyn Harness>,
        run_status: &str,
        close_reason: &str,
    ) -> Result<RecoveryDetails, MailError> {
        use crate::supervisor::guarded;
        let id = harness.and_then(|h| guarded(|| h.id()).ok());
        let scan = |dir, line: &str| {
            harness
                .and_then(|h| guarded(|| h.held_receipts(dir, line)).ok())
                .unwrap_or_default()
        };
        let scan_terminal = |line: &str| {
            harness.and_then(|h| guarded(|| h.held_terminal_receipt(line)).ok().flatten())
        };
        self.recover_with_decoders(
            id.as_deref(),
            &scan,
            &scan_terminal,
            run_status,
            close_reason,
        )
    }

    fn recover_with_decoders(
        &mut self,
        decoder_harness: Option<&str>,
        scan: &dyn Fn(WireDir, &str) -> Vec<Receipt>,
        scan_terminal: &dyn Fn(&str) -> Option<TerminalReceipt>,
        run_status: &str,
        close_reason: &str,
    ) -> Result<RecoveryDetails, MailError> {
        let stdin_path = self.handle.stdin_native_path();
        let stdout_path = self.handle.stdout_path();
        self.with_lock(false, |t| {
            let agy = t.scan.fold.open.as_ref().is_some_and(|open| open.transport == "agy-acp")
                || t.handle.request().is_ok_and(|req| req.harness == "agy");
            if agy && decoder_harness != Some("agy") {
                return Err(err(
                    MailCode::Invalid,
                    "agy mailbox recovery requires its terminal-receipt decoder. Use Mailbox::recover_for_harness with the agy adapter.".into(),
                ));
            }
            let mut rep = RecoveryReport {
                repaired: t.repair()?,
                ..Default::default()
            };
            // 2. Reconcile receipts. Intent lines rebuild native_ref → id.
            let mut intents: HashMap<String, u32> = HashMap::new();
            let mut by_ref: HashMap<String, String> = HashMap::new();
            for (_, line) in native_lines(&stdin_path)? {
                for r in scan(WireDir::In, &line) {
                    if r.kind != ReceiptKind::Attempted || t.scan.fold.get(&r.id).is_none() {
                        continue;
                    }
                    *intents.entry(r.id.clone()).or_default() += 1;
                    if let Some(nr) = r.native_ref {
                        by_ref.insert(nr, r.id);
                    }
                }
            }
            #[derive(Default)]
            struct Seen {
                consumed: Option<(u64, Receipt)>,
                delivered: Option<(u64, Receipt)>,
                rejected: Vec<(u64, Receipt)>,
                terminal: Option<(u64, TerminalReceipt)>,
            }
            let mut seen: HashMap<String, Seen> = HashMap::new();
            for (n, line) in native_lines(&stdout_path)? {
                if let Some(r) = scan_terminal(&line) {
                    if let Some(id) = by_ref.get(&r.native_ref) {
                        seen.entry(id.clone()).or_default().terminal.get_or_insert((n, r));
                    } else {
                        rep.uncorrelated += 1;
                    }
                }
                for r in scan(WireDir::Out, &line) {
                    let id = if t.scan.fold.get(&r.id).is_some() {
                        r.id.clone()
                    } else if let Some(id) = r.native_ref.as_ref().and_then(|nr| by_ref.get(nr)) {
                        id.clone()
                    } else {
                        // Never taken as proof that anything was not consumed.
                        rep.uncorrelated += 1;
                        continue;
                    };
                    let s = seen.entry(id).or_default();
                    match r.kind {
                        ReceiptKind::Consumed if s.consumed.is_none() => s.consumed = Some((n, r)),
                        ReceiptKind::Delivered if s.delivered.is_none() => {
                            s.delivered = Some((n, r))
                        }
                        ReceiptKind::Rejected => s.rejected.push((n, r)),
                        _ => {}
                    }
                }
            }
            let ids: Vec<String> = t.scan.fold.messages.iter().map(|m| m.id.clone()).collect();
            for id in &ids {
                let (Some(s), m) = (seen.get(id), t.message(id)?) else {
                    continue;
                };
                if m.state.is_terminal() {
                    continue;
                }
                if let Some((n, r)) = &s.terminal {
                    if t.apply_terminal_receipt(id, r, *n, true)? == Applied::Appended {
                        rep.receipts_recorded += 1;
                    }
                    continue;
                }
                let step = if let Some((n, r)) = &s.consumed {
                    Some((MailState::Consumed, *n, r))
                } else if s.rejected.len() > m.rejections as usize {
                    let (n, r) = &s.rejected[m.rejections as usize];
                    Some((MailState::Failed, *n, r))
                } else {
                    s.delivered
                        .as_ref()
                        .map(|(n, r)| (MailState::Delivered, *n, r))
                };
                if let Some((state, n, r)) = step {
                    let ev = receipt_evidence(n, r);
                    if t.transition(id, state, Some(ev), r.native_ref.clone())? == Applied::Appended
                    {
                        rep.receipts_recorded += 1;
                    }
                }
            }
            // 3. Every remaining message to the agent.
            for id in &ids {
                let m = t.message(id)?;
                if m.to != To::Agent || m.state.is_terminal() {
                    continue;
                }
                let attempted = intents.get(id).copied().unwrap_or(0) >= m.reserves.max(1);
                let (state, why) = match m.state {
                    MailState::Pending => (MailState::Failed, never_written(run_status)),
                    MailState::Reserved if !attempted => {
                        (MailState::Failed, never_written(run_status))
                    }
                    MailState::Rejected => (
                        MailState::Failed,
                        format!(
                            "natively rejected (no active turn to steer); the run ended ({run_status}) \
                             before its retry was written"
                        ),
                    ),
                    _ => (MailState::Unknown, ATTEMPTED_REASON.to_string()),
                };
                t.transition(id, state, Some(why), None)?;
            }
            let mut native_cancelled = Vec::new();
            let mut all_agent_mail_consumed = true;
            for m in &t.scan.fold.messages {
                if m.to == To::Agent
                    && m.state != MailState::Consumed
                    && !(m.state == MailState::Cancelled && m.reserves == 0)
                {
                    all_agent_mail_consumed = false;
                }
                match m.state {
                    MailState::Consumed if m.to == To::Agent => rep.consumed.push(m.id.clone()),
                    MailState::Failed => rep.failed.push(m.id.clone()),
                    MailState::Unknown => rep.unknown.push(m.id.clone()),
                    MailState::Cancelled if m.to == To::Agent && m.reserves > 0 => {
                        native_cancelled.push(m.id.clone());
                    }
                    _ => {}
                }
            }
            // 4. Close.
            rep.unread_caller = t.scan.fold.unread_for_caller().len();
            if !t.scan.fold.is_closed() {
                t.append(
                    &record(Op::Close {
                        reason: close_reason.into(),
                    }),
                    true,
                )?;
                rep.closed_now = true;
            }
            Ok(RecoveryDetails { report: rep, native_cancelled, all_agent_mail_consumed })
        })
    }

    fn with_lock<T>(
        &mut self,
        owner: bool,
        f: impl FnOnce(&mut Txn<'_>) -> Result<T, MailError>,
    ) -> Result<T, MailError> {
        let _guard =
            Flock::exclusive(&self.file).map_err(|e| io_err(e, "cannot lock", &self.path))?;
        let rd = |e| io_err(e, "cannot read", &self.path);
        let len = self.file.metadata().map_err(rd)?.len() as usize;
        let (bytes, scan) = match self.cache.take() {
            Some((mut bytes, mut sc))
                if len >= bytes.len() && bytes.last().is_none_or(|&b| b == b'\n') =>
            {
                let start = bytes.len();
                bytes.extend_from_slice(&read_from(&self.file, start as u64).map_err(rd)?);
                if bytes.len() > start {
                    scan_into(&mut sc, &bytes, start, &self.handle.run_id);
                }
                (bytes, sc)
            }
            _ => {
                let bytes = read_from(&self.file, 0).map_err(rd)?;
                let sc = scan(&bytes, &self.handle.run_id);
                (bytes, sc)
            }
        };
        let mut t = Txn {
            file: &self.file,
            path: &self.path,
            handle: &self.handle,
            scan,
            bytes,
        };
        let out = if owner { t.repair().map(drop) } else { Ok(()) }.and_then(|_| f(&mut t));
        // A failed write may leave the file and the copy apart: drop the copy then.
        if out.is_ok() {
            self.cache = Some((t.bytes, t.scan));
        }
        out
    }
}

// ---- internals -----------------------------------------------------------------------------

const ATTEMPTED_REASON: &str = "attempted; the run ended before a conclusive receipt (a receipt \
     still in the pipe buffer, or a consumption not yet reported, is possible)";

fn never_written(status: &str) -> String {
    format!("never written: run {status}")
}

fn err(code: MailCode, message: String) -> MailError {
    MailError { code, message }
}

fn io_err(e: std::io::Error, what: &str, path: &Path) -> MailError {
    err(MailCode::Io, format!("{what} {}: {e}", path.display()))
}

fn other(e: RhandError) -> MailError {
    err(MailCode::Io, e.to_string())
}

fn full(why: String) -> MailError {
    err(
        MailCode::MailboxFull,
        format!("{why}; the mailbox admits no more messages or re-modes. Start a new run"),
    )
}

fn continuation_advice(resume_supported: bool) -> &'static str {
    if resume_supported {
        "Continue the conversation with `rhand run --resume <native_session_id> --mailbox ...`"
    } else {
        "Start a new run with `rhand run --mailbox ...`"
    }
}

fn can_resume_settled(handle: &RunHandle, state: &RunState) -> bool {
    state.state == Lifecycle::Settled
        && (state
            .native_session_id
            .as_deref()
            .is_some_and(|id| !id.is_empty())
            || handle
                .native_session_id()
                .is_ok_and(|id| id.is_some_and(|id| !id.is_empty())))
}

fn closed(
    handle: &RunHandle,
    state: &RunState,
    close: Option<&CloseInfo>,
    to: To,
    resume_supported: bool,
) -> MailError {
    let run = &handle.run_id;
    let inbox = match to {
        To::Agent => format!("run {run}'s mailbox"),
        To::Caller => format!("the caller inbox for run {run}"),
    };
    let mut message = match close {
        Some(c) if c.reason == "idle" => format!(
            "{inbox} closed at a turn boundary at {} (reason: {}).",
            c.at, c.reason
        ),
        Some(c) => format!("{inbox} closed at {} (reason: {}).", c.at, c.reason),
        None => format!("{inbox} is closed because the run settled."),
    };
    message.push_str(" The message was not stored.");
    if to == To::Agent {
        let advice = match state.state {
            Lifecycle::Accepted => {
                format!("The run has not settled. Wait for it with `rhand wait {run}`.")
            }
            Lifecycle::Running => {
                format!("The run is still running. Wait for it with `rhand wait {run}`.")
            }
            Lifecycle::Settled => {
                continuation_advice(resume_supported && can_resume_settled(handle, state)).into()
            }
            Lifecycle::Unknown => {
                format!("The run's supervisor is gone. Check it with `rhand status {run}`.")
            }
        };
        message.push(' ');
        message.push_str(&advice);
    }
    err(MailCode::MailboxClosed, message)
}

fn too_late(m: &Message) -> MailError {
    err(
        MailCode::TooLate,
        format!(
            "too_late: {}; message {} can be withdrawn or re-moded only while pending",
            m.state.as_str(),
            m.id
        ),
    )
}

fn to_str(t: To) -> &'static str {
    match t {
        To::Agent => "agent",
        To::Caller => "caller",
    }
}

fn mode_str(m: MailMode) -> &'static str {
    match m {
        MailMode::Auto => "auto",
        MailMode::Steer => "steer",
        MailMode::Queue => "queue",
        MailMode::Restart => "restart",
    }
}

fn check_mode(mode: MailMode, caps: Option<HeldCaps>) -> Result<(), MailError> {
    let caps = caps.unwrap_or(HeldCaps {
        steer: Support::Unsupported,
        restart: Support::Unsupported,
    });
    let (name, s) = match mode {
        MailMode::Steer => ("steer", caps.steer),
        MailMode::Restart => ("restart", caps.restart),
        MailMode::Auto | MailMode::Queue => return Ok(()),
    };
    if s == Support::Supported {
        return Ok(());
    }
    let mut ok = vec!["auto", "queue"];
    if caps.steer == Support::Supported {
        ok.push("steer");
    }
    if caps.restart == Support::Supported {
        ok.push("restart");
    }
    Err(err(
        MailCode::ModeUnsupported,
        format!(
            "this run's held channel does not support --mode {name}; supported: {}",
            ok.join(", ")
        ),
    ))
}

fn check_size(fold: &Fold, line: &[u8]) -> Result<(), MailError> {
    if fold.size + line.len() as u64 > MAX_DISCRETIONARY_BYTES {
        return Err(full(format!(
            "the journal is {} bytes and this record is {}, over the {MAX_DISCRETIONARY_BYTES}-byte \
             (8 MiB) admission limit",
            fold.size,
            line.len()
        )));
    }
    Ok(())
}

fn receipt_evidence(src_line: u64, r: &Receipt) -> String {
    let kind = match r.kind {
        ReceiptKind::Attempted => "attempted",
        ReceiptKind::Delivered => "delivered",
        ReceiptKind::Consumed => "consumed",
        ReceiptKind::Rejected => "rejected",
    };
    if r.detail.is_empty() {
        format!("stdout.native:{src_line} {kind}")
    } else {
        format!("stdout.native:{src_line} {}", r.detail)
    }
}

fn record(op: Op) -> Record {
    Record {
        v: RECORD_VERSION,
        at: now_rfc3339(),
        op,
    }
}

/// Serialize one record line. Settlement records are truncated to fit
/// `MAX_SETTLEMENT_RECORD_BYTES` by shortening their free-text field.
fn encode(rec: &Record, settlement: bool) -> Result<Vec<u8>, MailError> {
    let mut rec = rec.clone();
    loop {
        let mut line = serde_json::to_vec(&rec)
            .map_err(|e| err(MailCode::Invalid, format!("cannot encode record: {e}")))?;
        line.push(b'\n');
        if !settlement || line.len() <= MAX_SETTLEMENT_RECORD_BYTES {
            return Ok(line);
        }
        let excess = line.len() - MAX_SETTLEMENT_RECORD_BYTES;
        // Shorten the longest free-text field; ids and enums are never cut.
        let mut fields: Vec<&mut String> = match &mut rec.op {
            Op::State {
                evidence,
                native_ref,
                ..
            } => evidence.iter_mut().chain(native_ref.iter_mut()).collect(),
            Op::Close { reason } => vec![reason],
            Op::Open { transport, .. } => vec![transport],
            Op::Cancel { from, .. } => from.run_id.iter_mut().collect(),
            _ => Vec::new(),
        };
        fields.sort_by_key(|f| std::cmp::Reverse(f.len()));
        let Some(field) = fields.into_iter().next().filter(|f| f.len() > 16) else {
            return Err(err(
                MailCode::Invalid,
                format!(
                    "settlement record is {} bytes, over {MAX_SETTLEMENT_RECORD_BYTES}, with no \
                     free text left to shorten",
                    line.len()
                ),
            ));
        };
        let mut keep = field.len().saturating_sub(excess + 3).min(field.len() - 8);
        while !field.is_char_boundary(keep) {
            keep -= 1;
        }
        field.truncate(keep);
        field.push('…');
    }
}

fn parse_record(line: &[u8]) -> Option<Record> {
    let r: Record = serde_json::from_slice(line).ok()?;
    (r.v == RECORD_VERSION).then_some(r)
}

#[derive(Debug, Clone)]
struct LineMeta {
    off: u64,
    len: u64,
    malformed: bool,
    torn_record: bool,
}

#[derive(Debug, Clone)]
struct Scan {
    fold: Fold,
    lines: Vec<LineMeta>,
    covered: HashSet<u64>,
}

/// Parse the whole journal: fold every record, then apply the torn-line rule.
fn scan(bytes: &[u8], run_id: &str) -> Scan {
    let mut s = Scan::empty();
    scan_into(&mut s, bytes, 0, run_id);
    s
}

impl Scan {
    fn empty() -> Scan {
        Scan {
            fold: Fold {
                messages: Vec::new(),
                open: None,
                close: None,
                size: 0,
                repairs: 0,
                tail: TailState::Valid,
                corrupt: Vec::new(),
            },
            lines: Vec::new(),
            covered: HashSet::new(),
        }
    }
}

/// Fold the lines of `bytes` from `start` (a line boundary already folded into `s`).
fn scan_into(s: &mut Scan, bytes: &[u8], start: usize, run_id: &str) {
    s.fold.size = bytes.len() as u64;
    let complete = bytes.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
    let mut off = start;
    while off < complete {
        let nl = off
            + bytes[off..complete]
                .iter()
                .position(|&b| b == b'\n')
                .unwrap_or(0);
        let rec = parse_record(&bytes[off..nl]);
        s.lines.push(LineMeta {
            off: off as u64,
            len: (nl - off) as u64,
            malformed: rec.is_none(),
            torn_record: matches!(
                rec,
                Some(Record {
                    op: Op::Torn { .. },
                    ..
                })
            ),
        });
        if let Some(rec) = rec {
            apply(&mut s.fold, &mut s.covered, rec, off as u64, run_id);
        }
        off = nl + 1;
    }
    s.finish(complete < bytes.len(), complete as u64);
}

impl Scan {
    /// Recompute the tail state and the uncovered malformed lines.
    fn finish(&mut self, unterminated: bool, complete: u64) {
        let uncovered = |l: &LineMeta| l.malformed && !self.covered.contains(&l.off);
        self.fold.tail = if unterminated {
            TailState::Torn { offset: complete }
        } else {
            match self.lines.last() {
                Some(l) if uncovered(l) => TailState::Torn { offset: l.off },
                _ => TailState::Valid,
            }
        };
        let tail_off = match self.fold.tail {
            TailState::Torn { offset } => Some(offset),
            TailState::Valid => None,
        };
        self.fold.corrupt = self
            .lines
            .iter()
            .filter(|l| uncovered(l) && Some(l.off) != tail_off)
            .map(|l| l.off)
            .collect();
    }
}

/// Fold one record found at byte `line_off`.
fn apply(fold: &mut Fold, covered: &mut HashSet<u64>, rec: Record, line_off: u64, run_id: &str) {
    let at = rec.at;
    fn push<'f>(
        fold: &'f mut Fold,
        id: &str,
        state: MailState,
        evidence: Option<String>,
        at: &str,
    ) -> Option<&'f mut Message> {
        if let Some(m) = fold.messages.iter_mut().find(|m| m.id == id) {
            m.state = state;
            if matches!(
                state,
                MailState::Failed | MailState::Unknown | MailState::Cancelled
            ) {
                m.reason = evidence.clone();
            }
            m.history.push(HistoryEntry {
                state,
                at: at.to_string(),
                evidence,
            });
            Some(m)
        } else {
            None
        }
    }
    match rec.op {
        Op::Send {
            id,
            to,
            from,
            mode,
            key,
            text,
            rendered_text,
        } => {
            if fold.get(&id).is_none() {
                fold.messages.push(Message {
                    schema: MESSAGE_SCHEMA.into(),
                    id,
                    run_id: run_id.into(),
                    to,
                    from,
                    mode,
                    delivered_as: None,
                    key,
                    text,
                    rendered_text,
                    state: MailState::Pending,
                    created_at: at.clone(),
                    history: vec![HistoryEntry {
                        state: MailState::Pending,
                        at: at.clone(),
                        evidence: None,
                    }],
                    reason: None,
                    reserves: 0,
                    rejections: 0,
                });
            }
        }
        Op::Open {
            transport,
            steer,
            restart,
        } => {
            fold.open.get_or_insert(OpenInfo {
                transport,
                caps: HeldCaps { steer, restart },
            });
        }
        Op::Reserve {
            id,
            as_,
            envelope_prefix,
        } => {
            if let Some(m) = push(fold, &id, MailState::Reserved, None, &at) {
                if let (None, Some(prefix)) = (&m.rendered_text, envelope_prefix) {
                    m.rendered_text = Some(format!("{prefix}{}", m.text));
                }
                m.delivered_as = Some(as_);
                m.reserves += 1;
            }
        }
        Op::State {
            id,
            state,
            evidence,
            as_,
            ..
        } => {
            if let Some(m) = push(fold, &id, state, evidence, &at) {
                if as_.is_some() {
                    m.delivered_as = as_;
                }
                if state == MailState::Rejected {
                    m.rejections += 1;
                }
            }
        }
        Op::Cancel { id, from } => {
            let by = from
                .run_id
                .map_or("cancelled".to_string(), |r| format!("cancelled by run {r}"));
            push(fold, &id, MailState::Cancelled, Some(by), &at);
        }
        Op::Mode { id, mode, .. } => {
            if let Some(m) = fold.messages.iter_mut().find(|m| m.id == id) {
                m.mode = mode;
            }
        }
        Op::Torn { offset, .. } => {
            // Only a *later* `torn` record covers a line (DESIGN §1.3).
            if offset < line_off {
                covered.insert(offset);
            }
            fold.repairs += 1;
        }
        Op::Close { reason } => {
            fold.close.get_or_insert(CloseInfo { at, reason });
        }
    }
}

/// The open transaction: the lock is held, `bytes` is the whole journal as read under it.
struct Txn<'a> {
    file: &'a File,
    path: &'a Path,
    handle: &'a RunHandle,
    bytes: Vec<u8>,
    scan: Scan,
}

impl Txn<'_> {
    fn require_valid_tail(&self) -> Result<(), MailError> {
        if let TailState::Torn { offset } = self.scan.fold.tail {
            return Err(err(
                MailCode::MailboxTorn,
                format!(
                    "run {}'s mailbox journal has a torn tail at byte {offset} (a writer died \
                     mid-append). The run's owner repairs it at its next poll; if the owner is \
                     gone, `rhand cancel {}` repairs and settles it",
                    self.handle.run_id, self.handle.run_id
                ),
            ));
        }
        Ok(())
    }

    fn message(&self, id: &str) -> Result<Message, MailError> {
        self.scan.fold.get(id).cloned().ok_or_else(|| {
            err(
                MailCode::NotFound,
                format!(
                    "no message {id} in run {}'s mailbox (list them with `rhand inbox {}`)",
                    self.handle.run_id, self.handle.run_id
                ),
            )
        })
    }

    fn write(&mut self, bytes: &[u8]) -> Result<(), MailError> {
        use std::io::Write;
        let mut f = self.file;
        f.write_all(bytes)
            .and_then(|_| f.sync_data())
            .map_err(|e| {
                io_err(
                    e,
                    "cannot append to (the run's owner repairs any partial line at its next poll)",
                    self.path,
                )
            })?;
        self.bytes.extend_from_slice(bytes);
        Ok(())
    }

    fn rescan(&mut self) {
        self.scan = scan(&self.bytes, &self.handle.run_id);
    }

    fn append(&mut self, rec: &Record, settlement: bool) -> Result<(), MailError> {
        let line = encode(rec, settlement)?;
        self.append_line(&line)
    }

    /// Append one encoded record line (the tail must be valid) and fold it in.
    fn append_line(&mut self, line: &[u8]) -> Result<(), MailError> {
        self.require_valid_tail()?;
        let off = self.bytes.len() as u64;
        self.write(line)?;
        let rec = parse_record(&line[..line.len() - 1])
            .ok_or_else(|| err(MailCode::Invalid, "encoded record does not parse".into()))?;
        self.scan.lines.push(LineMeta {
            off,
            len: line.len() as u64 - 1,
            malformed: false,
            torn_record: matches!(rec.op, Op::Torn { .. }),
        });
        self.scan.fold.size = self.bytes.len() as u64;
        apply(
            &mut self.scan.fold,
            &mut self.scan.covered,
            rec,
            off,
            &self.handle.run_id,
        );
        Ok(())
    }

    /// The repair loop: terminate an unterminated fragment with `\n`; then cover each
    /// uncovered malformed line in the trailing run of malformed lines and `torn` records
    /// (one `torn` record per pass, so an interrupted repair, including a torn `torn`
    /// record, resumes); re-validate; until the tail validates.
    fn repair(&mut self) -> Result<u32, MailError> {
        let mut n = 0;
        loop {
            if self.bytes.last().is_some_and(|&b| b != b'\n') {
                self.write(b"\n")?;
                self.rescan();
                continue;
            }
            let target = self
                .scan
                .lines
                .iter()
                .rev()
                .take_while(|l| l.malformed || l.torn_record)
                .filter(|l| l.malformed && !self.scan.covered.contains(&l.off))
                .last()
                .cloned();
            let Some(l) = target else { break };
            let line = encode(
                &record(Op::Torn {
                    offset: l.off,
                    bytes: l.len,
                }),
                true,
            )?;
            self.write(&line)?;
            self.rescan();
            n += 1;
        }
        Ok(n)
    }

    /// Move a message to `to` if the transition table allows it; skip a stale or repeated
    /// step; refuse an impossible one.
    fn transition(
        &mut self,
        id: &str,
        to: MailState,
        evidence: Option<String>,
        native_ref: Option<String>,
    ) -> Result<Applied, MailError> {
        let m = self.message(id)?;
        if !allowed(&m, to)? {
            return Ok(Applied::Skipped);
        }
        self.append_state(id, to, evidence, native_ref)
    }

    fn apply_terminal_receipt(
        &mut self,
        id: &str,
        receipt: &TerminalReceipt,
        src_line: u64,
        recovering: bool,
    ) -> Result<Applied, MailError> {
        let state = match receipt.disposition {
            TerminalDisposition::Failed => MailState::Failed,
            TerminalDisposition::Unknown => MailState::Unknown,
            TerminalDisposition::Cancelled => MailState::Cancelled,
        };
        let evidence = Some(format!("stdout.native:{src_line} {}", receipt.detail));
        let native_ref = Some(receipt.native_ref.clone());
        // Old agy supervisors used the transient steer rejection for ambiguous RPC errors.
        if recovering
            && state == MailState::Unknown
            && self.message(id)?.state == MailState::Rejected
        {
            self.append_state(id, state, evidence, native_ref)
        } else {
            self.transition(id, state, evidence, native_ref)
        }
    }

    fn append_state(
        &mut self,
        id: &str,
        to: MailState,
        evidence: Option<String>,
        native_ref: Option<String>,
    ) -> Result<Applied, MailError> {
        self.append(
            &record(Op::State {
                id: id.into(),
                state: to,
                evidence,
                native_ref,
                as_: None,
            }),
            true,
        )?;
        Ok(Applied::Appended)
    }
}

fn rank(s: MailState) -> u8 {
    match s {
        MailState::Pending => 0,
        MailState::Reserved => 1,
        MailState::Sent => 2,
        MailState::Delivered | MailState::Rejected => 3,
        _ => 4,
    }
}

/// The per-message transition table. It bounds settlement to
/// `MAX_SETTLEMENT_RECORDS_PER_MESSAGE` records: every step is forward, and the one way back
/// (`rejected` → `reserved`) is taken at most once ([`Mailbox::reserve`]).
fn allowed(m: &Message, to: MailState) -> Result<bool, MailError> {
    use MailState::*;
    if m.state.is_terminal() {
        return Ok(false);
    }
    let ok = match (m.state, to) {
        (Pending, Failed) => true,
        (Pending, Consumed) => m.to == To::Caller,
        (Reserved, Sent | Delivered | Consumed | Failed | Unknown | Rejected | Cancelled) => true,
        (Sent, Delivered | Consumed | Rejected | Failed | Unknown | Cancelled) => true,
        (Delivered, Consumed | Unknown | Cancelled) => true,
        (Rejected, Failed | Consumed) => true,
        (from, to) if rank(to) <= rank(from) => return Ok(false),
        _ => false,
    };
    if ok {
        Ok(true)
    } else {
        Err(err(
            MailCode::Invalid,
            format!(
                "message {} cannot go from {} to {}",
                m.id,
                m.state.as_str(),
                to.as_str()
            ),
        ))
    }
}

/// `(1-based line number, text)` of a native log; a missing file is empty.
fn native_lines(path: &Path) -> Result<Vec<(u64, String)>, MailError> {
    match std::fs::read(path) {
        Ok(b) => Ok(String::from_utf8_lossy(&b)
            .lines()
            .enumerate()
            .map(|(i, l)| (i as u64 + 1, l.to_string()))
            .collect()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(io_err(e, "cannot read", path)),
    }
}

fn read_all(file: &File) -> std::io::Result<Vec<u8>> {
    read_from(file, 0)
}

fn read_from(file: &File, start: u64) -> std::io::Result<Vec<u8>> {
    use std::os::unix::fs::FileExt;
    let mut out = Vec::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        match file.read_at(&mut buf, start + out.len() as u64) {
            Ok(0) => return Ok(out),
            Ok(n) => out.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

/// `flock(LOCK_EX)` held until drop.
struct Flock<'a>(&'a File);

impl<'a> Flock<'a> {
    fn exclusive(file: &'a File) -> std::io::Result<Flock<'a>> {
        use std::os::fd::AsRawFd;
        loop {
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
                return Ok(Flock(file));
            }
            let e = std::io::Error::last_os_error();
            if e.kind() != std::io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
    }
}

impl Drop for Flock<'_> {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

/// Append one intent line (the complete native frame) to `stdin.native`, fsynced, before the
/// pipe write. The writer task calls this at a frame's start, so a frame with no intent line
/// was never started. Returns the intent line's 1-based number.
pub fn append_intent(handle: &RunHandle, frame: &str) -> Result<u64, RhandError> {
    use std::io::Write;
    let path = handle.stdin_native_path();
    let ctx =
        |e: std::io::Error| RhandError::Other(format!("cannot append to {}: {e}", path.display()));
    let before = match std::fs::read(&path) {
        Ok(b) => b.iter().filter(|&&c| c == b'\n').count() as u64,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
        Err(e) => return Err(ctx(e)),
    };
    let mut line = frame.trim_end_matches('\n').as_bytes().to_vec();
    line.push(b'\n');
    let mut f = crate::store::open_private_append(&path).map_err(ctx)?;
    f.write_all(&line).map_err(ctx)?;
    f.sync_data().map_err(ctx)?;
    Ok(before + 1)
}
