//! rhand-runtime — everything that touches processes and disk.

#[cfg(not(target_os = "linux"))]
compile_error!("rhand currently supports Linux only.");

pub mod admission;
pub mod app;
pub mod billing;
pub mod feedback;
pub mod freeze;
mod guard;
pub mod host;
pub mod launch_ack;
pub mod ledger;
pub mod mailbox;
mod on_settle;
mod pidfd;
pub mod redact;
pub mod resume_policy;
pub mod sandbox;
pub mod schemas;
pub mod scope;
mod session_lock;
pub mod store;
pub mod supervisor;
pub mod wait_event;
pub use wait_event::{wait_event, WaitCondition, WaitEvent, WaitEventError};

pub use app::{App, CancelOutcome, DetachedPayload, WaitOutcome};
pub use host::HostSnapshot;
pub use mailbox::{Mailbox, Message, MESSAGE_SCHEMA};
pub use redact::{redact_failure_message, redact_secrets};
pub use schemas::{schemas, RUN_STATE_SCHEMA, TRANSCRIPT_SCHEMA};
pub use store::{Lifecycle, RunHandle, RunState, RunStore, SessionIndexEntry};
pub use supervisor::{
    current_invoker, detect_invoker, execute, launch_depth, resolve_binary, ExecOptions,
    SELF_BINARY,
};
