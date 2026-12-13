//! Local, append-only feedback shared by the CLI and MCP. Reports stay at their author's path.

use crate::RunStore;
use rhand_core::{now_rfc3339, Invoker, RhandError};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{DirBuilder, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// Keep CLI usage/operational errors unchanged while MCP maps them to typed tool errors.
#[derive(Debug)]
pub enum Error {
    Usage(String),
    Failed(String),
    Io(std::io::Error),
    Runtime(RhandError),
}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<Error> for RhandError {
    fn from(error: Error) -> Self {
        match error {
            Error::Usage(message) => Self::Config(message),
            Error::Failed(message) => Self::Other(message),
            Error::Io(error) => Self::Io(error),
            Error::Runtime(error) => error,
        }
    }
}

pub const KINDS: [&str; 6] = ["bug", "friction", "suggestion", "docs", "praise", "other"];

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Bug,
    Friction,
    Suggestion,
    Docs,
    Praise,
    Other,
}

#[derive(Serialize, Deserialize)]
pub struct ReportFile {
    pub path: PathBuf,
    pub bytes: u64,
    pub sha256: String,
}

#[derive(Serialize, Deserialize)]
pub struct Feedback {
    pub schema: String,
    pub id: String,
    pub at: String,
    pub kind: Kind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<ReportFile>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    pub rhand_version: String,
    pub cwd: PathBuf,
    /// CLI caller; over MCP, the server launcher detected at startup, not the submitter (see evidence).
    pub invoker: Invoker,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rhand_run_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rhand_parent_run_id: Option<String>,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Bug => "bug",
            Self::Friction => "friction",
            Self::Suggestion => "suggestion",
            Self::Docs => "docs",
            Self::Praise => "praise",
            Self::Other => "other",
        }
    }
}

impl std::str::FromStr for Kind {
    type Err = RhandError;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        serde_json::from_value(serde_json::Value::String(value.into())).map_err(|_| {
            RhandError::Config(format!(
                "unknown feedback kind '{value}'. Use one of: {}",
                KINDS.join(", ")
            ))
        })
    }
}

pub enum Source<'a> {
    /// CLI text/path/stdin autodetection, retained for compatibility.
    Auto(&'a str),
    Text(&'a str),
    /// Explicit MCP file: a missing path is never interpreted as text.
    File(&'a Path),
}

pub struct Submission<'a> {
    pub kind: Kind,
    pub source: Source<'a>,
    pub command: Option<String>,
    pub run_id: Option<&'a str>,
}

pub fn path(store: &RunStore) -> PathBuf {
    let base = store
        .root()
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(store.root());
    base.join("feedback.jsonl")
}

pub fn submit(
    store: &RunStore,
    spec: Submission<'_>,
    version: &str,
    invoker: Invoker,
) -> Result<Feedback, Error> {
    let path = path(store);
    let run_id = spec
        .run_id
        .map(|id| store.open(id).map(|h| h.run_id))
        .transpose()
        .map_err(Error::Runtime)?;
    let (text, file) = source(spec.source)?;
    let record = Feedback {
        schema: "rhand.feedback/v1".into(),
        id: ulid::Ulid::new().to_string(),
        at: now_rfc3339(),
        kind: spec.kind,
        text,
        file,
        command: spec.command,
        run_id,
        rhand_version: version.into(),
        cwd: std::env::current_dir()?,
        invoker,
        rhand_run_id: std::env::var("RHAND_RUN_ID").ok(),
        rhand_parent_run_id: std::env::var("RHAND_PARENT_RUN_ID").ok(),
    };
    append(&path, &record).map_err(|e| {
        Error::Failed(format!(
            "cannot save feedback to {}: {e}. Set RHAND_HOME to a private writable directory.",
            path.display()
        ))
    })?;
    Ok(record)
}

fn source(input: Source<'_>) -> Result<(Option<String>, Option<ReportFile>), Error> {
    let text = match input {
        Source::Text(text) => text.to_owned(),
        Source::File(path) => {
            match std::fs::metadata(path) {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Err(Error::Runtime(RhandError::NotFound(format!(
                        "feedback report '{}' is missing (relative paths use the MCP server's cwd). Pass an existing regular file, or use 'text' for inline feedback.", path.display()
                    ))));
                }
                Err(e) => return Err(Error::Io(e)),
            }
            return Ok((None, Some(report_file(path)?)));
        }
        Source::Auto("-") => {
            let mut text = String::new();
            std::io::stdin().read_to_string(&mut text)?;
            text
        }
        Source::Auto(input) => match std::fs::metadata(input) {
            Ok(_) => return Ok((None, Some(report_file(Path::new(input))?))),
            Err(e)
                if e.kind() == std::io::ErrorKind::NotFound
                    || e.raw_os_error() == Some(libc::ENAMETOOLONG) =>
            {
                input.to_owned()
            }
            Err(e) => {
                return Err(Error::Usage(format!(
                    "cannot inspect feedback report path: {e}"
                )))
            }
        },
    };
    if text.trim().is_empty() {
        return Err(Error::Usage("feedback text is empty; pass a report, non-empty text, or pipe text to `rhand feedback -`".into()));
    }
    Ok((Some(text), None))
}

fn report_file(input: &Path) -> Result<ReportFile, Error> {
    if !std::fs::metadata(input)?.is_file() {
        return Err(Error::Usage(
            "feedback report must be a regular file; pass text or '-' for stdin".into(),
        ));
    }
    let path = std::fs::canonicalize(input)?;
    let mut file = File::open(&path)?;
    let mut hasher = Sha256::new();
    let mut bytes = 0;
    let mut buffer = [0u8; 65536];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
        bytes += count as u64;
    }
    Ok(ReportFile {
        path,
        bytes,
        sha256: format!("{:x}", hasher.finalize()),
    })
}

fn append(path: &Path, record: &Feedback) -> std::io::Result<()> {
    let parent = path.parent().expect("feedback path has a state directory");
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)?;
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o077 != 0
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "feedback.jsonl must be an owned regular file with mode 0600",
        ));
    }
    // Hold the lock across the complete line so concurrent writers cannot interleave bytes.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut line = serde_json::to_vec(record)?;
    line.push(b'\n');
    (&file).write_all(&line)?;
    file.sync_data()
}

pub fn list(path: &Path, limit: usize) -> Result<Vec<Feedback>, Error> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => Some(file),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            return Err(Error::Failed(format!(
                "cannot read {}: {e}",
                path.display()
            )))
        }
    };
    let mut recent = std::collections::VecDeque::new();
    if let Some(file) = file {
        if !file.metadata()?.is_file() {
            return Err(Error::Failed(format!(
                "{} must be a regular file",
                path.display()
            )));
        }
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        for (n, line) in BufReader::new(file).lines().enumerate() {
            let line = line?;
            let record: Feedback = serde_json::from_str(&line).map_err(|e| {
                Error::Failed(format!(
                    "invalid feedback at {} line {}: {e}",
                    path.display(),
                    n + 1
                ))
            })?;
            if limit > 0 {
                if recent.len() == limit {
                    recent.pop_front();
                }
                recent.push_back(record);
            }
        }
    }
    let records: Vec<_> = recent.into_iter().rev().collect();
    Ok(records)
}
