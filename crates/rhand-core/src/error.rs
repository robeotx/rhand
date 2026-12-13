use thiserror::Error;

/// Errors teach: every message should say what to do next.
#[derive(Debug, Error)]
pub enum RhandError {
    #[error("unsupported: {0}")]
    Unsupported(String),
    #[error("config: {0}")]
    Config(String),
    #[error("{}", .0.message)]
    Admission(Box<crate::Failure>),
    #[error("harness '{harness}' not found (looked for '{binary}'). {hint}")]
    HarnessNotFound {
        harness: String,
        binary: String,
        hint: String,
    },
    #[error("not found: {0}")]
    NotFound(String),
    #[error("parse: {0}")]
    Parse(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Other(String),
}

pub type Result<T, E = RhandError> = std::result::Result<T, E>;
