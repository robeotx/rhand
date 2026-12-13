//! rhand-export — pure transcript exporters (no I/O, no process spawning).
//!
//! * [`to_markdown`] — a human-readable transcript.
//! * [`to_uas_jsonl`] — GitHub Unified Agent Session Specification canonical events
//!   (see `README.md` for the mapping table and the losses).

mod markdown;
mod uas;

pub use markdown::to_markdown;
pub use uas::to_uas_jsonl;
