//! Run-store commands: status, wait, cancel, logs, result, runs.

use crate::exit::{self, CliError, CliResult};
use crate::render;
use rhand_core::EventKind;
use rhand_runtime::mailbox::MailboxStatus;
use rhand_runtime::{App, Lifecycle, WaitOutcome};
use std::io::{IsTerminal, Write};
use std::time::Duration;

const LOG_POLL: Duration = Duration::from_millis(200);

const STATE_FIELDS: &[&str] = &[
    "on_settle",
    "usage",
    "cost",
    "model",
    "caller",
    "adopted_by",
    "adoptions",
    "invoker",
    "custody",
    "context",
    "mailbox",
    "mail_envelope",
    "run_id",
    "state",
    "harness",
    "cwd",
    "tags",
    "native_session_id",
    "invocation",
    "pid",
    "child_pid",
    "started_at",
    "last_event_at",
    "finished_at",
    "status",
    "cancel_requested",
    "pid_start",
    "child_start",
    "boot_id",
];

fn check_fields(fields: &[String], status: bool) -> CliResult<()> {
    if let Some(unknown) = fields
        .iter()
        .find(|key| !(STATE_FIELDS.contains(&key.as_str()) || status && key.as_str() == "run_dir"))
    {
        let mut valid = STATE_FIELDS.join(", ");
        if status {
            valid.push_str(", run_dir");
        }
        return Err(CliError::usage(format!(
            "unknown field {unknown:?}; valid fields: {valid}"
        )));
    }
    Ok(())
}

// Serialize directly: serde_json::Value's object map sorts keys instead of retaining request order.
struct Projection<'a> {
    state: &'a serde_json::Value,
    fields: &'a [String],
}

impl serde::Serialize for Projection<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(self.fields.len()))?;
        for key in self.fields {
            map.serialize_entry(key, &self.state[key])?;
        }
        map.end()
    }
}

fn print_state(
    app: &App,
    state: &rhand_runtime::RunState,
    run_dir: Option<std::path::PathBuf>,
    brief: bool,
    fields: &[String],
) -> CliResult<()> {
    if !brief && fields.is_empty() && run_dir.is_none() {
        render::print_line(state)?;
        return Ok(());
    }
    if brief {
        use rhand_runtime::launch_ack::atom;
        let word = |value: serde_json::Value| value.as_str().unwrap_or("-").to_string();
        let time = |value: Option<&str>| -> CliResult<String> {
            value.map_or_else(
                || Ok("-".into()),
                |value| {
                    rhand_runtime::ledger::parse_since(value)
                        .map(|at| at.format("%H:%M:%SZ").to_string())
                        .map_err(CliError::failed)
                },
            )
        };
        let mut lifecycle = word(serde_json::to_value(state.state)?);
        if let Some(status) = state.status {
            lifecycle.push('/');
            lifecycle.push_str(&word(serde_json::to_value(status)?));
        }
        let effort = state
            .invocation
            .as_ref()
            .and_then(|summary| summary.get("effort"))
            .and_then(|field| field.value.as_str())
            .unwrap_or("-");
        let mut line = format!(
            "{} {lifecycle} {}/{} e={} started={} last_event={}",
            atom(&state.run_id),
            atom(&state.harness),
            atom(state.model.as_deref().unwrap_or("-")),
            atom(effort),
            time(Some(&state.started_at))?,
            time(state.last_event_at.as_deref())?,
        );
        match &state.mailbox {
            Some(MailboxStatus::Open) => line.push_str(" mailbox=open"),
            Some(MailboxStatus::Closed(close)) => line.push_str(&format!(
                " mailbox=closed reason={} at={}",
                atom(&close.reason),
                atom(&close.at),
            )),
            None => {}
        }
        if let Some(claim) = &state.adopted_by {
            line.push_str(&format!(
                " adopted_by={}/{}",
                atom(&claim.adopter.harness),
                atom(&claim.adopter.session_id)
            ));
        }
        if !state.tags.is_empty() {
            line.push_str(" tags=");
            line.push_str(
                &state
                    .tags
                    .iter()
                    .map(|(key, value)| format!("{}={}", atom(key), atom(value)))
                    .collect::<Vec<_>>()
                    .join(","),
            );
        }
        if state.status == Some(rhand_core::Status::Failed) {
            let failure = app.result(&state.run_id)?.and_then(|result| result.failure);
            let class = failure
                .map(|failure| serde_json::to_value(failure.class))
                .transpose()?;
            line.push_str(&format!(
                " failure={}",
                atom(class.as_ref().and_then(|v| v.as_str()).unwrap_or("-"))
            ));
        }
        if run_dir.is_some() {
            render::append_run_context(
                &mut line,
                &state.harness,
                state.context.as_ref(),
                &state.cost,
            );
        }
        render::write_stdout(&format!("{line}\n"))?;
    } else {
        let mut value = serde_json::to_value(state)?;
        if let Some(run_dir) = run_dir {
            value["run_dir"] = serde_json::to_value(run_dir)?;
        }
        if fields.is_empty() {
            render::print_line(&value)?;
        } else {
            render::print_line(&Projection {
                state: &value,
                fields,
            })?;
        }
    }
    Ok(())
}

pub fn mine(mine: bool) -> CliResult<Option<rhand_runtime::ledger::Caller>> {
    if !mine {
        return Ok(None);
    }
    rhand_runtime::ledger::current_caller()
        .map(Some)
        .ok_or_else(|| CliError::usage(
            "--mine could not detect a caller session; checked CLAUDE_CODE_SESSION_ID, CODEX_SESSION_ID, CODEX_THREAD_ID, MUSE_SESSION_ID, MUSE_THREAD_ID. Use --caller-session <ID>."
        ))
}

pub fn adopt(app: &App, ids: &[String], reason: Option<&str>) -> CliResult {
    for id in ids {
        render::print_line(&app.adopt(id, reason)?)?;
    }
    Ok(exit::SUCCEEDED)
}

pub fn status(app: &App, id: &str, brief: bool, fields: &[String]) -> CliResult {
    check_fields(fields, true)?;
    let state = app.status(id)?;
    let dir = std::path::absolute(app.store.open(id)?.dir)?;
    print_state(app, &state, Some(dir), brief, fields)?;
    Ok(exit::SUCCEEDED)
}

fn print_settled_wait(terminal_summary: Option<&App>, result: &rhand_core::RunResult) -> CliResult {
    render::print_line(&render::ResultOut::new(result))?;
    if let Some(app) = terminal_summary.filter(|_| std::io::stderr().is_terminal()) {
        let _ = writeln!(
            std::io::stderr().lock(),
            "{}",
            render::settled_footer(app, result)
        );
    }
    Ok(exit::for_status(result.status))
}

fn print_wait_outcome(terminal_summary: Option<&App>, outcome: WaitOutcome) -> CliResult {
    match outcome {
        WaitOutcome::Settled { result } => print_settled_wait(terminal_summary, &result),
        still @ WaitOutcome::StillRunning { .. } => {
            render::print_line(&still)?;
            Ok(exit::WAIT_TIMED_OUT)
        }
    }
}

pub async fn wait(
    app: &App,
    ids: &[String],
    timeout: Option<u64>,
    idle_after: Option<u64>,
    as_json: bool,
    mail: bool,
) -> CliResult {
    use std::time::{Instant, SystemTime};

    type NativeSnapshot = Vec<Option<(u64, SystemTime)>>;
    struct IdleClock {
        snapshot: NativeSnapshot,
        since: Instant,
        prior_idle: Duration,
        last_output: Option<SystemTime>,
    }

    fn native_snapshot(handle: &rhand_runtime::RunHandle) -> CliResult<NativeSnapshot> {
        [handle.stdout_path(), handle.stderr_path()]
            .iter()
            .map(|path| match std::fs::metadata(path) {
                Ok(m) => Ok(Some((m.len(), m.modified()?))),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(CliError::failed(format!(
                    "cannot inspect native output {}: {e}",
                    path.display()
                ))),
            })
            .collect()
    }

    let outcome = if ids.len() == 1 && idle_after.is_none() && !mail {
        // Preserve the original single-ID path, including cancel --wait and orphan handling.
        app.wait(&ids[0], timeout.map(Duration::from_secs)).await?
    } else {
        // Resolve every ID before observing outcomes so a bad ID cannot be silently ignored.
        let handles = ids
            .iter()
            .map(|id| app.store.open(id))
            .collect::<Result<Vec<_>, _>>()?;
        let started = Instant::now();
        let mut clocks = Vec::new();
        if idle_after.is_some() {
            for handle in &handles {
                let snapshot = native_snapshot(handle)?;
                let last_output = snapshot
                    .iter()
                    .flatten()
                    .filter(|(len, _)| *len > 0)
                    .map(|(_, at)| *at)
                    .max();
                // Empty logs have no output timestamp. Count their silence from run creation.
                let base = match last_output {
                    Some(at) => at,
                    None => std::fs::metadata(handle.dir.join("request.json"))?.modified()?,
                };
                clocks.push(IdleClock {
                    snapshot,
                    since: Instant::now(),
                    prior_idle: SystemTime::now().duration_since(base).unwrap_or_default(),
                    last_output,
                });
            }
        }
        loop {
            let mut states = Vec::new();
            for handle in &handles {
                // A zero wait polls status and retains App's abandoned-run settlement behavior.
                match app.wait(&handle.run_id, Some(Duration::ZERO)).await? {
                    WaitOutcome::Settled { result } => {
                        return print_settled_wait(Some(app), &result);
                    }
                    WaitOutcome::StillRunning { state } => states.push(state),
                }
            }
            // After every run had its chance to settle (a settled result wins over mail), report
            // pending mail for the caller. Read-only: nothing is consumed (`inbox --take` does that).
            if mail {
                for handle in &handles {
                    let messages = rhand_mcp::mail::unread_for_caller(handle)?;
                    if !messages.is_empty() {
                        render::print_line(&serde_json::json!({
                            "outcome": "mail",
                            "run_id": handle.run_id,
                            "messages": messages,
                            "hint": format!("read and consume it with `rhand inbox {} --take`, then wait again", handle.run_id),
                        }))?;
                        return Ok(exit::MAIL);
                    }
                }
            }
            if timeout.is_some_and(|secs| started.elapsed() >= Duration::from_secs(secs))
                || states.iter().all(|s| s.state == Lifecycle::Unknown)
            {
                if states.len() == 1 {
                    break WaitOutcome::StillRunning {
                        state: states.remove(0),
                    };
                }
                render::print_line(
                    &serde_json::json!({"outcome": "still_running", "states": states}),
                )?;
                return Ok(exit::WAIT_TIMED_OUT);
            }
            if let Some(secs) = idle_after {
                for (handle, clock) in handles.iter().zip(&mut clocks) {
                    let snapshot = native_snapshot(handle)?;
                    if snapshot != clock.snapshot {
                        let last_output = snapshot
                            .iter()
                            .flatten()
                            .filter(|(len, _)| *len > 0)
                            .map(|(_, at)| *at)
                            .max();
                        // Creating empty log files is not native output.
                        if last_output > clock.last_output {
                            clock.last_output = last_output;
                            clock.since = Instant::now();
                            clock.prior_idle = Duration::ZERO;
                        }
                        clock.snapshot = snapshot;
                    }
                    let idle_secs = (clock.prior_idle + clock.since.elapsed()).as_secs();
                    if idle_secs >= secs {
                        let last_native_output_at = clock
                            .last_output
                            .and_then(|at| at.duration_since(SystemTime::UNIX_EPOCH).ok())
                            .and_then(|age| {
                                rhand_claude::parse::epoch_to_rfc3339(&serde_json::json!(
                                    age.as_secs()
                                ))
                            });
                        if as_json {
                            render::print_line(&serde_json::json!({
                                "outcome": "stalled", "run_id": handle.run_id,
                                "idle_secs": idle_secs, "last_native_output_at": last_native_output_at,
                            }))?;
                        } else {
                            eprintln!("rhand: wait {} stalled (no native output for {idle_secs}s; run keeps running; nothing cancelled)", handle.run_id);
                        }
                        return Ok(exit::WAIT_TIMED_OUT);
                    }
                }
            }
            let poll = Duration::from_secs(1);
            let delay = timeout.map_or(poll, |secs| {
                poll.min(Duration::from_secs(secs).saturating_sub(started.elapsed()))
            });
            tokio::time::sleep(delay).await;
        }
    };
    print_wait_outcome(Some(app), outcome)
}

pub async fn cancel(app: &App, id: &str, wait_secs: Option<u64>) -> CliResult {
    let c = app.cancel(id)?;
    let Some(secs) = wait_secs else {
        let mut v = serde_json::json!({
            "run_id": c.run_id,
            "requested": c.requested,
            "outcome": rhand_mcp::cancel_outcome_word(&c.outcome),
        });
        if c.outcome == "signalled" {
            v["poll"] = serde_json::json!(format!("rhand wait {}", c.run_id));
        }
        if let Some(note) = rhand_mcp::cancel_outcome_note(&c.outcome) {
            v["note"] = serde_json::json!(note);
        }
        if let Some(m) = &c.message {
            v["message"] = serde_json::json!(m);
        }
        render::print_line(&v)?;
        return Ok(exit::SUCCEEDED);
    };
    eprintln!(
        "rhand: cancel {}: {}; waiting up to {secs}s",
        c.run_id,
        rhand_mcp::cancel_outcome_word(&c.outcome)
    );
    if let Some(note) = rhand_mcp::cancel_outcome_note(&c.outcome) {
        eprintln!("rhand: note: {note}");
    }
    let outcome = app.wait(&c.run_id, Some(Duration::from_secs(secs))).await?;
    print_wait_outcome(None, outcome)
}

pub fn result(app: &App, id: &str) -> CliResult {
    let h = app.store.open(id)?;
    match app.result(id)? {
        Some(r) => {
            render::print_line(&render::ResultOut::new(&r))?;
            Ok(exit::for_status(r.status))
        }
        None => Err(CliError {
            code: exit::WAIT_TIMED_OUT,
            message: format!(
                "run {} has not settled yet. Use `rhand wait {}` to block until it does, or `rhand status {}`.",
                h.run_id, h.run_id, h.run_id
            ),
        }),
    }
}

pub fn runs(
    app: &App,
    filter: rhand_runtime::store::RunFilter,
    brief: bool,
    fields: &[String],
) -> CliResult {
    check_fields(fields, false)?;
    for s in app.runs_query(&filter)? {
        print_state(app, &s, None, brief, fields)?;
    }
    Ok(exit::SUCCEEDED)
}

pub fn usage(
    since: Option<&str>,
    by: &[rhand_runtime::ledger::GroupBy],
    as_json: bool,
) -> CliResult {
    use rhand_runtime::ledger::{parse_since, rollup};
    let filter = rhand_runtime::store::RunFilter {
        since: since
            .map(parse_since)
            .transpose()
            .map_err(CliError::usage)?,
        ..Default::default()
    };
    // Queries need no harness registry, native CLI, credentials or session scan.
    let store = rhand_runtime::RunStore::open_default()?;
    let report = rollup(&store.query(&filter)?, by)?;
    if as_json {
        render::print_line(&report)?;
    } else {
        let number = |n: Option<u64>| n.map(|n| n.to_string()).unwrap_or_else(|| "?".into());
        let dollars = |n: Option<f64>| n.map(|n| format!("{n:.8}")).unwrap_or_else(|| "?".into());
        let mut text = "group\truns\tinput\toutput\tcache_read\tcache_write\treasoning\tnative_usd(runs)\testimate_usd(runs)\tunknown\n".to_string();
        for group in &report.groups {
            let key = if group.keys.is_empty() {
                "all".into()
            } else {
                serde_json::to_string(&group.keys)?
            };
            text.push_str(&format!(
                "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}({})\t{}({})\t{}\n",
                key,
                group.runs,
                number(group.usage.input_tokens),
                number(group.usage.output_tokens),
                number(group.usage.cache_read_tokens),
                number(group.usage.cache_write_tokens),
                number(group.usage.reasoning_tokens),
                dollars(group.costs.native.usd),
                group.costs.native.runs,
                dollars(group.costs.list_price_estimate.usd),
                group.costs.list_price_estimate.runs,
                group.costs.unknown
            ));
        }
        text.push_str("Tokens sum reported counters only; ? = unreported. JSON includes per-class reporting-run counts. Costs are separate estimates/equivalents, not subscription charges.\n");
        render::write_stdout(&text)?;
    }
    Ok(exit::SUCCEEDED)
}

/// Events NDJSON. With `follow`, poll until the run settles. The settled check
/// happens before each read: result.json is written last, so the read that
/// follows a positive check sees every event.
pub async fn logs(
    app: &App,
    id: &str,
    follow: bool,
    no_notices: bool,
    native: bool,
    as_json: bool,
) -> CliResult {
    let h = app.store.open(id)?;
    if native {
        return native_logs(&h, follow, as_json).await;
    }
    let mut last: Option<u64> = None;
    let mut skipped_max = 0u64;
    loop {
        let settled = !follow || h.result()?.is_some();
        let (events, skipped) = h.events_counted(last)?;
        // Undecodable lines carry no readable seq, so each read counts the whole file.
        skipped_max = skipped_max.max(skipped);
        for e in events {
            last = Some(last.map_or(e.seq, |l| l.max(e.seq)));
            if no_notices && matches!(e.kind, EventKind::Notice { .. }) {
                continue;
            }
            render::print_line(&e)?;
        }
        if settled {
            if skipped_max > 0 {
                eprintln!(
                    "rhand: {skipped_max} event line(s) in {} could not be decoded and were skipped (written by a newer rhand?)",
                    h.events_path().display()
                );
            }
            return Ok(exit::SUCCEEDED);
        }
        if h.state()?.state == Lifecycle::Unknown {
            return Err(CliError::failed(format!(
                "run {} is orphaned (supervisor gone, no result). `rhand status {}` shows the last known state.",
                h.run_id, h.run_id
            )));
        }
        tokio::time::sleep(LOG_POLL).await;
    }
}

async fn native_logs(h: &rhand_runtime::RunHandle, follow: bool, as_json: bool) -> CliResult {
    use std::io::{BufRead, BufReader, Seek, SeekFrom};

    // Separate files record only per-stream order, never a combined timeline.
    let mut streams = [
        (h.stdin_native_path(), "stdin", ">", 0u64, 0u64),
        (h.stdout_path(), "stdout", "<", 0u64, 0u64),
        (h.stderr_path(), "stderr", "!", 0u64, 0u64),
    ];
    loop {
        // As with events, checking settlement first ensures a final drain of every file.
        let settled = !follow || h.result()?.is_some();
        for (path, dir, prefix, offset, seq) in &mut streams {
            let file = match std::fs::File::open(&*path) {
                Ok(file) => file,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => {
                    return Err(CliError::failed(format!(
                        "cannot read {}: {e}",
                        path.display()
                    )))
                }
            };
            let mut reader = BufReader::new(file);
            reader.seek(SeekFrom::Start(*offset))?;
            let mut section = false;
            let mut bytes = Vec::new();
            loop {
                bytes.clear();
                let read = reader.read_until(b'\n', &mut bytes).map_err(|e| {
                    CliError::failed(format!("cannot read {}: {e}", path.display()))
                })?;
                if read == 0 || (!settled && bytes.last() != Some(&b'\n')) {
                    break;
                }
                if bytes.last() == Some(&b'\n') {
                    bytes.pop();
                    if bytes.last() == Some(&b'\r') {
                        bytes.pop();
                    }
                }
                let line = std::str::from_utf8(&bytes).map_err(|e| {
                    CliError::failed(format!(
                        "{} line {} is not UTF-8: {e}; inspect the native file directly",
                        path.display(),
                        *seq + 1
                    ))
                })?;
                *seq += 1;
                if as_json {
                    render::print_line(
                        &serde_json::json!({"dir": *dir, "seq": *seq, "line": line}),
                    )?;
                } else {
                    if !section {
                        render::write_stdout(&format!(
                            "== {} (per-stream order; no cross-stream ordering) ==\n",
                            path.file_name().unwrap_or_default().to_string_lossy()
                        ))?;
                        section = true;
                    }
                    render::write_stdout(&format!("{prefix} {line}\n"))?;
                }
                *offset += read as u64;
            }
        }
        if settled {
            return Ok(exit::SUCCEEDED);
        }
        if h.state()?.state == Lifecycle::Unknown {
            return Err(CliError::failed(format!(
                "run {} is orphaned (supervisor gone, no result). `rhand status {}` shows the last known state.",
                h.run_id, h.run_id
            )));
        }
        tokio::time::sleep(LOG_POLL).await;
    }
}

/// Standalone event mode deliberately routes before App/store/registry construction.
pub async fn wait_event(path: &std::path::Path, timeout: Option<u64>, as_json: bool) -> CliResult {
    use rhand_runtime::wait_event::{load_condition, WaitEvent, WaitEventError, WaitOutcomeKind};
    use tokio::signal::unix::{signal, SignalKind};
    let started = tokio::time::Instant::now();
    let condition = load_condition(path).await;
    let result = match condition {
        Err(e) => WaitEvent::failure(started, None, e),
        Ok(condition) => {
            // Install both handlers before any predicate can execute.
            let mut int = signal(SignalKind::interrupt())
                .map_err(|e| CliError::failed(format!("cannot install SIGINT handler: {e}")))?;
            let mut term = signal(SignalKind::terminate())
                .map_err(|e| CliError::failed(format!("cannot install SIGTERM handler: {e}")))?;
            if timeout == Some(0) {
                WaitEvent::failure(
                    started,
                    None,
                    WaitEventError::invalid("event --timeout must be at least 1 second"),
                )
            } else {
                rhand_runtime::wait_event(condition, timeout.map(Duration::from_secs), async move {
                    tokio::select! { _ = int.recv() => (), _ = term.recv() => () }
                })
                .await
            }
        }
    };
    let code = match result.outcome {
        WaitOutcomeKind::Ready => exit::SUCCEEDED,
        WaitOutcomeKind::NotReady => exit::WAIT_TIMED_OUT,
        WaitOutcomeKind::Error => match result.error.as_ref().map(|e| e.code.as_str()) {
            Some("invalid_request") => exit::USAGE,
            Some("interrupted") => exit::CANCELLED,
            _ => exit::FAILED,
        },
    };
    if as_json {
        render::print_line(&result)?;
    } else if let Some(e) = &result.error {
        eprintln!("rhand: {}: {} {}", e.code, e.message, e.hint);
    } else {
        render::write_stdout(if code == 0 {
            "ready\n"
        } else {
            "not ready by the wait deadline; producer was not cancelled\n"
        })?;
    }
    Ok(code)
}

#[cfg(test)]
mod tests {
    use super::STATE_FIELDS;
    use std::collections::BTreeSet;

    #[test]
    fn projection_fields_match_run_state_schema() {
        let (_, schema) = rhand_runtime::schemas::schemas()
            .into_iter()
            .find(|(name, _)| *name == "run-state")
            .expect("generated RunState schema");
        let expected: BTreeSet<_> = schema["properties"]
            .as_object()
            .expect("RunState schema properties")
            .keys()
            .map(String::as_str)
            .collect();
        let actual: BTreeSet<_> = STATE_FIELDS.iter().copied().collect();
        assert_eq!(
            actual, expected,
            "update the --fields allowlist with RunState"
        );
    }
}
