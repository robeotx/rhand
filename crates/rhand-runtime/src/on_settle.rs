//! Per-launch completion command. Result publication precedes the hook and never depends on it.
use crate::{redact::Scrubber, store, RunHandle};
use rhand_core::{now_rfc3339, RhandError, RunRequest, RunResult, Status};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::process::{Command, Stdio};

const STDERR_TAIL_BYTES: usize = 8192;
const FAILURE_CAUSE_MAX_CHARS: usize = 200;

fn last_nonblank_line(stderr_tail: &str) -> Option<&str> {
    let line = stderr_tail
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    let end = line
        .char_indices()
        .nth(FAILURE_CAUSE_MAX_CHARS)
        .map_or(line.len(), |(idx, _)| idx);
    Some(&line[..end])
}

fn format_failure_notice(
    run_id: &str,
    exit: Option<i32>,
    stderr_tail: &str,
    path: &std::path::Path,
) -> String {
    let exit_label = match exit {
        Some(code) => code.to_string(),
        None => "none".to_string(),
    };
    match last_nonblank_line(stderr_tail) {
        Some(cause) => format!(
            "rhand: on-settle for {run_id} failed (exit {exit_label}): {cause}; full output: {}",
            path.display()
        ),
        None => format!(
            "rhand: on-settle for {run_id} failed (exit {exit_label}); inspect {}",
            path.display()
        ),
    }
}

#[derive(Serialize, Deserialize)]
struct Receipt {
    command_sha256: String,
    exit: Option<i32>,
    started_at: String,
    finished_at: Option<String>,
    stderr_tail: String,
}

pub(crate) fn status(
    handle: &RunHandle,
    owner: &store::RunState,
) -> Result<Option<String>, RhandError> {
    let bytes = match std::fs::read(handle.dir.join("on-settle.json")) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let receipt: Receipt = serde_json::from_slice(&bytes)?;
    Ok(Some(
        if receipt.finished_at.is_some() {
            "finished"
        } else if store::same_boot(owner).is_ok()
            && owner
                .pid
                .is_some_and(|pid| store::same_process(pid, owner.pid_start))
        {
            "running"
        } else {
            "interrupted"
        }
        .into(),
    ))
}

pub(crate) fn run(handle: &RunHandle, req: &RunRequest, result: &RunResult, scrub: &Scrubber) {
    let Some(command) = &req.on_settle else {
        return;
    };
    if let Err(error) = execute(handle, req, result, command, scrub) {
        eprintln!(
            "rhand: on-settle for {}: {}",
            handle.run_id,
            scrub.str(&error.to_string())
        );
    }
}

fn execute(
    handle: &RunHandle,
    req: &RunRequest,
    result: &RunResult,
    command: &str,
    scrub: &Scrubber,
) -> Result<(), RhandError> {
    // Claim once before spawning; readers/recovery never retry side effects after a crash.
    let claim = match store::create_private_new(&handle.dir.join("on-settle.claim")) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    claim.sync_all()?;
    std::fs::File::open(handle.dir.join("result.json"))?.sync_all()?;
    std::fs::File::open(&handle.dir)?.sync_all()?;
    let path = handle.dir.join("on-settle.json");
    let mut receipt = Receipt {
        command_sha256: format!("{:x}", Sha256::digest(command.as_bytes())),
        exit: None,
        started_at: now_rfc3339(),
        finished_at: None,
        stderr_tail: String::new(),
    };
    store::write_atomic(&path, &serde_json::to_vec_pretty(&receipt)?)?;
    let exit = match result.status {
        Status::Succeeded => 0,
        Status::Failed => 1,
        Status::TimedOut => 124,
        Status::Cancelled => 130,
    };
    let outcome = (|| -> Result<(), RhandError> {
        let cwd = store::resolved_cwd(req.cwd.as_deref())?;
        let input = serde_json::to_vec(result)?;
        let mut child = Command::new("/bin/sh")
            .args(["-c", command])
            .current_dir(cwd)
            .env("RHAND_RUN_ID", &handle.run_id)
            .env(
                "RHAND_RUN_STATUS",
                serde_json::to_value(result.status)?
                    .as_str()
                    .expect("status string"),
            )
            .env("RHAND_RUN_DIR", &handle.dir)
            .env("RHAND_RUN_EXIT", exit.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        let mut stdin = child.stdin.take().expect("piped stdin");
        // Drain stderr while writing stdin so a verbose hook cannot deadlock on either pipe.
        let writer = std::thread::spawn(move || stdin.write_all(&input));
        let mut stderr = child.stderr.take().expect("piped stderr");
        let mut tail = Vec::new();
        let mut buffer = [0; STDERR_TAIL_BYTES];
        let captured = loop {
            match stderr.read(&mut buffer) {
                Ok(0) => break Ok(()),
                Ok(n) => {
                    tail.extend_from_slice(&buffer[..n]);
                    if tail.len() > STDERR_TAIL_BYTES {
                        tail.drain(..tail.len() - STDERR_TAIL_BYTES);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => break Err(e),
            }
        };
        receipt.exit = child.wait()?.code();
        receipt.stderr_tail = String::from_utf8_lossy(&tail).into_owned();
        captured?;
        let written = writer
            .join()
            .map_err(|_| RhandError::Other("on-settle stdin writer panicked".into()))?;
        // A hook may deliberately ignore stdin (for example a local notification command).
        if let Err(e) = written {
            if e.kind() != std::io::ErrorKind::BrokenPipe {
                return Err(e.into());
            }
        }
        Ok(())
    })();
    let failed = outcome.is_err();
    if let Err(error) = outcome {
        receipt
            .stderr_tail
            .push_str(&format!("\non-settle: {error}"));
    }
    receipt.stderr_tail = crate::redact_secrets(&scrub.str(&receipt.stderr_tail));
    let mut start = receipt.stderr_tail.len().saturating_sub(STDERR_TAIL_BYTES);
    while !receipt.stderr_tail.is_char_boundary(start) {
        start += 1;
    }
    receipt.stderr_tail.drain(..start);
    receipt.finished_at = Some(now_rfc3339());
    store::write_atomic(&path, &serde_json::to_vec_pretty(&receipt)?)?;
    if failed || receipt.exit != Some(0) {
        eprintln!(
            "{}",
            format_failure_notice(&handle.run_id, receipt.exit, &receipt.stderr_tail, &path)
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn failure_notice_includes_last_nonblank_stderr_line() {
        let msg = format_failure_notice(
            "run-1",
            Some(1),
            "first line\n  cause: needs seat tag  \n\n   \n",
            Path::new("/tmp/on-settle.json"),
        );
        assert_eq!(
            msg,
            "rhand: on-settle for run-1 failed (exit 1): cause: needs seat tag; full output: /tmp/on-settle.json"
        );
    }

    #[test]
    fn failure_notice_keeps_original_wording_when_stderr_is_empty_or_blank() {
        for tail in ["", "   \n\t\n"] {
            let msg =
                format_failure_notice("run-2", Some(9), tail, Path::new("/tmp/on-settle.json"));
            assert_eq!(
                msg,
                "rhand: on-settle for run-2 failed (exit 9); inspect /tmp/on-settle.json"
            );
        }
        let msg_none = format_failure_notice("run-2", None, "", Path::new("/tmp/on-settle.json"));
        assert_eq!(
            msg_none,
            "rhand: on-settle for run-2 failed (exit none); inspect /tmp/on-settle.json"
        );
    }

    #[test]
    fn failure_notice_truncates_at_200_chars_and_is_char_boundary_safe() {
        let ascii = "a".repeat(250);
        let msg = format_failure_notice("run-3", Some(1), &ascii, Path::new("/tmp/on-settle.json"));
        let expected_ascii = "a".repeat(FAILURE_CAUSE_MAX_CHARS);
        assert_eq!(
            msg,
            format!(
                "rhand: on-settle for run-3 failed (exit 1): {expected_ascii}; full output: /tmp/on-settle.json"
            )
        );

        let straddle = format!("{}ééé", "x".repeat(199));
        let cause = last_nonblank_line(&straddle).expect("nonblank cause");
        assert_eq!(cause.chars().count(), FAILURE_CAUSE_MAX_CHARS);
        assert!(cause.ends_with('é'));

        let emoji = "🦀".repeat(250);
        let msg_emoji =
            format_failure_notice("run-4", None, &emoji, Path::new("/tmp/on-settle.json"));
        let expected_emoji = "🦀".repeat(FAILURE_CAUSE_MAX_CHARS);
        assert_eq!(
            msg_emoji,
            format!(
                "rhand: on-settle for run-4 failed (exit none): {expected_emoji}; full output: /tmp/on-settle.json"
            )
        );
    }
}
