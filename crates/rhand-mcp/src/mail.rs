//! Mailbox operations shared by the CLI (`rhand send|inbox|wait --mail`) and the MCP tools
//! (`rhand_send`, `rhand_inbox`, `rhand_wait{mail}`): one resolve-target-then-journal path, so
//! the two surfaces cannot drift (DESIGN §6). The journal protocol itself (lock, tail
//! validation, admission, idempotency) is `rhand_runtime::mailbox`; this layer adds only what
//! the callers share and `App` does not provide: the `caller` address, the MCP target-authority
//! callback (with its warning), the one JSON shape, `wait --mail`'s unread read, and a `send
//! --wait` that stops when the owner is gone. Admission, held caps and the slash refusal are
//! `App::{send, inbox, take_caller_mail, cancel_message, remode_message}`.

use rhand_core::RunRequest;
use rhand_runtime::mailbox::{
    CloseInfo, MailCode, MailError, MailFrom, MailMode, MailState, Mailbox, Message, SendRequest,
    To,
};
use rhand_runtime::{current_invoker, App, Lifecycle, RunHandle};
use std::cell::RefCell;
use std::time::{Duration, Instant};

/// The word that addresses the caller of the run this process is inside (DESIGN §5.1).
pub const CALLER: &str = "caller";

/// The MCP target-authority callback: given the TARGET run's `request.json`, `Ok` (with an
/// optional passthrough warning) or `Err` with the refusal text.
pub type Authority<'a> = &'a dyn Fn(&RunRequest) -> Result<Option<String>, String>;

/// A message to send.
#[derive(Debug, Clone)]
pub struct SendSpec {
    pub text: String,
    pub mode: MailMode,
    pub key: Option<String>,
}

/// An accepted (or duplicate) send.
#[derive(Debug, Clone)]
pub struct Sent {
    pub message: Message,
    pub duplicate: bool,
    pub warnings: Vec<String>,
}

/// A run's messages, both directions, in append order.
#[derive(Debug, Clone)]
pub struct Listing {
    pub run_id: String,
    pub messages: Vec<Message>,
    /// `journal_corrupt` or a torn tail, when a reader should be told.
    pub warning: Option<String>,
    pub close: Option<CloseInfo>,
}

/// Who is sending: attribution only, never authentication (DESIGN §8).
pub fn sender_identity() -> MailFrom {
    MailFrom {
        run_id: std::env::var("RHAND_RUN_ID").ok().filter(|v| !v.is_empty()),
        invoker: current_invoker().kind,
    }
}

fn find_run(app: &App, run_id: &str) -> Result<RunHandle, MailError> {
    app.store.open(run_id).map_err(|e| MailError {
        code: MailCode::NoMailbox,
        message: e.to_string(),
    })
}

fn invalid(message: String) -> MailError {
    MailError {
        code: MailCode::Invalid,
        message,
    }
}

/// The journal's admission callback (step 5).
type AdmissionCheck<'a> = Box<dyn Fn() -> Result<(), String> + 'a>;

/// Run `authority` on the TARGET run's `request.json`, keeping its warning. The journal calls the
/// returned closure under the lock (admission step 5), via `App`'s admit policy.
fn authority_closure<'a>(
    app: &App,
    run_id: &str,
    authority: Option<Authority<'a>>,
    warning: &'a RefCell<Option<String>>,
) -> Result<Option<AdmissionCheck<'a>>, MailError> {
    let Some(a) = authority else {
        return Ok(None);
    };
    let request = find_run(app, run_id)?.request().map_err(|e| MailError {
        code: MailCode::Io,
        message: format!("cannot read run {run_id}'s request.json: {e}"),
    })?;
    Ok(Some(Box::new(move || {
        a(&request).map(|w| {
            *warning.borrow_mut() = w;
        })
    })))
}

/// `rhand send` / `rhand_send`: put a message in a run's mailbox. `to` is a run id (or unique
/// prefix), or [`CALLER`] (requires `from.run_id`: the run this process is inside). The
/// journal protocol, held caps and the claude slash refusal are `App::send`'s.
pub fn send(
    app: &App,
    to: &str,
    spec: &SendSpec,
    from: MailFrom,
    authority: Option<Authority<'_>>,
) -> Result<Sent, MailError> {
    if spec.text.trim().is_empty() {
        return Err(invalid(
            "the message is empty. Pass non-empty text (or '-' to read it from stdin)".into(),
        ));
    }
    let (owner, direction, mode) = if to == CALLER {
        let Some(own) = from.run_id.clone() else {
            return Err(invalid(
                "`send caller` is for a process running inside a run (RHAND_RUN_ID is not set), \
                 where it messages whoever launched that run. To message a run, pass its run id: \
                 `rhand send <RUN_ID> \"text\"`"
                    .into(),
            ));
        };
        if spec.mode != MailMode::Auto {
            return Err(invalid(
                "mail to the caller has no delivery modes (a reader pulls it). Omit --mode".into(),
            ));
        }
        (own, To::Caller, MailMode::Auto)
    } else {
        (to.to_string(), To::Agent, spec.mode)
    };
    let warning = RefCell::new(None);
    // Mail to the caller steers nothing, so the target-authority check applies to agent mail only.
    let check = authority_closure(
        app,
        &owner,
        authority.filter(|_| direction == To::Agent),
        &warning,
    )?;
    let out = app.send(
        &owner,
        &SendRequest {
            to: direction,
            text: spec.text.clone(),
            mode,
            key: spec.key.clone(),
            from,
        },
        check.as_deref(),
    )?;
    Ok(Sent {
        message: out.message,
        duplicate: out.duplicate,
        warnings: warning.take().into_iter().collect(),
    })
}

/// `inbox`: every message in the run's mailbox, both directions.
pub fn list(app: &App, run_id: &str) -> Result<Listing, MailError> {
    let v = app.inbox(run_id)?;
    Ok(Listing {
        run_id: v.run_id,
        messages: v.messages,
        warning: v.warning,
        close: v.close,
    })
}

/// `inbox --take`: print-and-consume the pending mail addressed to the caller of `run_id`.
pub fn take(app: &App, run_id: &str) -> Result<Listing, MailError> {
    let messages = app.take_caller_mail(run_id)?;
    let v = app.inbox(run_id)?;
    Ok(Listing {
        run_id: v.run_id,
        messages,
        warning: v.warning,
        close: v.close,
    })
}

/// `inbox --cancel`: withdraw a still-`pending` message (never gated: it only withdraws input
/// that has not been delivered).
pub fn cancel(app: &App, run_id: &str, id: &str, from: MailFrom) -> Result<Message, MailError> {
    app.cancel_message(run_id, id, &from)
}

/// `inbox --steer`: turn a pending queued message into a steer. For MCP callers `authority`
/// runs the same target check as `send` (DESIGN §7.2).
pub fn steer(
    app: &App,
    run_id: &str,
    id: &str,
    from: MailFrom,
    authority: Option<Authority<'_>>,
) -> Result<(Message, Vec<String>), MailError> {
    let warning = RefCell::new(None);
    let check = authority_closure(app, run_id, authority, &warning)?;
    let m = app.remode_message(run_id, id, &from, check.as_deref())?;
    Ok((m, warning.take().into_iter().collect()))
}

/// Pending mail from a run to its caller, for `wait --mail`. A run without a mailbox has none.
pub fn unread_for_caller(handle: &RunHandle) -> Result<Vec<Message>, MailError> {
    match Mailbox::open(handle) {
        Ok(mb) => Ok(mb
            .read()?
            .unread_for_caller()
            .into_iter()
            .cloned()
            .collect()),
        Err(e) if e.code == MailCode::NoMailbox => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

/// How `wait_message` ended.
#[derive(Debug, Clone)]
pub struct Waited {
    pub message: Message,
    /// The message reached a terminal state (`consumed`, `failed`, `unknown` or `cancelled`).
    pub terminal: bool,
    /// Why waiting stopped early without a terminal state, if it did.
    pub note: Option<String>,
}

const POLL: Duration = Duration::from_millis(100);

/// Block until the message is terminal, `timeout` passes, or nothing can settle it any more (the
/// owner is gone). Never cancels anything.
pub async fn wait_message(
    app: &App,
    run_id: &str,
    id: &str,
    timeout: Option<Duration>,
) -> Result<Waited, MailError> {
    let handle = find_run(app, run_id)?;
    let mb = Mailbox::open(&handle)?;
    let start = Instant::now();
    let mut grace: Option<Instant> = None;
    loop {
        let fold = mb.read()?;
        let message = fold.get(id).cloned().ok_or_else(|| MailError {
            code: MailCode::NotFound,
            message: format!("no message {id} in run {}'s mailbox", handle.run_id),
        })?;
        if message.state.is_terminal() {
            return Ok(Waited {
                message,
                terminal: true,
                note: None,
            });
        }
        let lifecycle = handle
            .state()
            .map(|s| s.state)
            .unwrap_or(Lifecycle::Unknown);
        if lifecycle == Lifecycle::Unknown {
            return Ok(Waited {
                message,
                terminal: false,
                note: Some(format!(
                    "run {}'s supervisor is gone, so nothing will deliver or settle this message. \
                     `rhand cancel {}` settles it (pending becomes failed, attempted becomes unknown)",
                    handle.run_id, handle.run_id
                )),
            });
        }
        if lifecycle == Lifecycle::Settled {
            // Settling records every message's terminal state before result.json; give a racing
            // reader a moment, then report what is there rather than hanging.
            let g = *grace.get_or_insert_with(Instant::now);
            if g.elapsed() > Duration::from_secs(2) {
                return Ok(Waited {
                    message,
                    terminal: false,
                    note: Some(format!("run {} has settled", handle.run_id)),
                });
            }
        }
        if let Some(t) = timeout {
            if start.elapsed() >= t {
                return Ok(Waited {
                    message,
                    terminal: false,
                    note: None,
                });
            }
        }
        tokio::time::sleep(POLL).await;
    }
}

/// Is `state` one of the three terminal states that mean the message did not (provably) get in?
pub fn is_not_consumed(state: MailState) -> bool {
    matches!(
        state,
        MailState::Failed | MailState::Cancelled | MailState::Unknown
    )
}

/// A message as JSON (`rhand.message/v1`) plus `duplicate` and any authority `warnings`. The
/// one shape `send --json` and `rhand_send` both print.
pub fn sent_json(s: &Sent) -> serde_json::Value {
    let mut v = serde_json::to_value(&s.message).unwrap_or(serde_json::Value::Null);
    if let serde_json::Value::Object(o) = &mut v {
        o.insert("duplicate".into(), s.duplicate.into());
        if !s.warnings.is_empty() {
            o.insert("warnings".into(), serde_json::json!(s.warnings));
        }
    }
    v
}

/// `--mailbox` needs a harness with a held (input-kept-open) channel. Refused BEFORE any run
/// record exists, naming the harnesses that do support it (DESIGN §2.2, §9).
pub fn require_held_support(
    registry: &rhand_core::Registry,
    req: &RunRequest,
) -> Result<(), rhand_core::RhandError> {
    let harness = registry.get(&req.harness)?;
    if harness.held_caps().is_some() {
        return Ok(());
    }
    let mut supported: Vec<String> = registry
        .all()
        .iter()
        .filter(|h| h.held_caps().is_some())
        .map(|h| h.id().to_string())
        .collect();
    supported.sort();
    Err(rhand_core::RhandError::Unsupported(format!(
        "--mailbox is not supported on harness '{}': it cannot keep its input open for later \
         messages. Harnesses that support it: {} (a declared harness gains it with a \
         [harnesses.<id>.mailbox] table; see `rhand list harnesses --template`). Drop --mailbox, \
         or pick one of those with -H.",
        req.harness,
        if supported.is_empty() {
            "none are registered".to_string()
        } else {
            supported.join(", ")
        }
    )))
}
