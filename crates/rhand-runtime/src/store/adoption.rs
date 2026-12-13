use super::{check_private_md, check_private_parent, io_ctx, read_json, RunHandle, RunState};
use crate::ledger::Caller;
use rhand_core::{now_rfc3339, RhandError};
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

const JOURNAL: &str = "adoptions.ndjson";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
enum AdoptionVersion {
    #[serde(rename = "rhand.adoption/v1")]
    V1,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AdoptionRecord {
    schema: AdoptionVersion,
    pub run_id: String,
    pub adopter: Caller,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adopter_run_id: Option<String>,
    pub at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<Caller>,
}

#[derive(Debug, Serialize)]
pub struct AdoptionClaim {
    pub adopted_by: AdoptionRecord,
    pub note: &'static str,
}

impl From<AdoptionRecord> for AdoptionClaim {
    fn from(adopted_by: AdoptionRecord) -> Self {
        Self {
            adopted_by,
            note: "Adoption is a cooperative claim. The predecessor retains access. Mail routing, takes, cancellation, and completion hooks keep their existing behavior.",
        }
    }
}

impl RunHandle {
    pub(crate) fn adopt(
        &self,
        adopter: Caller,
        reason: Option<&str>,
    ) -> Result<AdoptionClaim, RhandError> {
        let path = self.dir.join(JOURNAL);
        let mut file = open_journal(&path, true)
            .map_err(|e| io_ctx(e, "cannot lock adoption journal", &path))?;
        let journal = Journal::read(&mut file, &path, &self.run_id)?;
        let record = match journal.latest {
            Some(record) if record.adopter.same_session(&adopter) => record,
            latest => {
                let previous = match latest {
                    Some(record) => Some(record.adopter),
                    None => read_json::<RunState>(&self.dir.join("state.json"))?.caller,
                };
                let record = AdoptionRecord {
                    schema: AdoptionVersion::V1,
                    run_id: self.run_id.clone(),
                    adopter,
                    adopter_run_id: std::env::var("RHAND_RUN_ID")
                        .ok()
                        .filter(|id| !id.trim().is_empty()),
                    at: now_rfc3339(),
                    reason: reason.map(str::to_owned),
                    previous,
                };
                let mut line = serde_json::to_vec(&record)?;
                line.push(b'\n');
                // Recover an interrupted append without changing any complete record.
                if journal.torn_tail {
                    file.set_len(journal.complete_len).map_err(|e| {
                        io_ctx(e, "cannot repair partial adoption record in", &path)
                    })?;
                }
                file.write_all(&line)
                    .map_err(|e| io_ctx(e, "cannot append to adoption journal", &path))?;
                record
            }
        };
        file.sync_all()
            .map_err(|e| io_ctx(e, "cannot sync adoption journal", &path))?;
        File::open(&self.dir)
            .and_then(|dir| dir.sync_all())
            .map_err(|e| io_ctx(e, "cannot sync adoption journal directory", &self.dir))?;
        Ok(record.into())
    }

    pub(crate) fn project_adoptions(&self, state: &mut RunState) -> Result<(), RhandError> {
        let path = self.dir.join(JOURNAL);
        let journal = match open_journal(&path, false) {
            Ok(mut file) => Journal::read(&mut file, &path, &self.run_id)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Journal::default(),
            Err(e) => return Err(io_ctx(e, "cannot read adoption journal", &path)),
        };
        state.adopted_by = journal.latest;
        state.adoptions = Some(journal.count);
        Ok(())
    }
}

fn open_journal(path: &Path, write: bool) -> io::Result<File> {
    check_private_parent(path)?;
    let file = OpenOptions::new()
        .read(true)
        .append(write)
        .create(write)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    check_private_md(path, &file.metadata()?, false)?;
    let mode = if write { libc::LOCK_EX } else { libc::LOCK_SH };
    while unsafe { libc::flock(file.as_raw_fd(), mode) } != 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    Ok(file)
}

#[derive(Default)]
struct Journal {
    latest: Option<AdoptionRecord>,
    count: usize,
    complete_len: u64,
    torn_tail: bool,
}

impl Journal {
    fn read(file: &mut File, path: &Path, run_id: &str) -> Result<Self, RhandError> {
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)
            .map_err(|e| io_ctx(e, "cannot read adoption journal", path))?;
        let mut journal = Self::default();
        for line in bytes.split_inclusive(|&b| b == b'\n') {
            if !line.ends_with(b"\n") {
                journal.torn_tail = true;
                break;
            }
            let invalid = |why: &str| {
                RhandError::Parse(format!(
                    "invalid adoption record at {} line {}: {why}",
                    path.display(),
                    journal.count + 1
                ))
            };
            let record = serde_json::from_slice::<AdoptionRecord>(line)
                .map_err(|e| invalid(&e.to_string()))?;
            if record.run_id != run_id {
                return Err(invalid("record names a different run"));
            }
            journal.latest = Some(record);
            journal.count += 1;
            journal.complete_len += line.len() as u64;
        }
        Ok(journal)
    }
}
