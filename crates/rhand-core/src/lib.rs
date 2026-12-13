//! rhand-core — the frozen contract every other crate builds on.
//! See docs/ARCHITECTURE.md. Do not change serialized shapes casually.

pub mod adapter;
pub mod error;
pub mod held;
pub mod model;
pub mod registry;
pub mod session_env;

pub use adapter::*;
pub use error::{Result, RhandError};
pub use held::*;
pub use model::*;
pub use registry::Registry;

/// RFC 3339 "now" with millisecond precision, UTC. Use everywhere for consistency.
pub fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}
