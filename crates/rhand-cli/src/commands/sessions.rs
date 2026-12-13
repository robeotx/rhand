//! `rhand sessions list|show`: dispatch to each harness's SessionReader.

use crate::cli::SessionFormat;
use crate::exit::{self, CliError, CliResult};
use crate::render;
use rhand_core::{
    EventKind, Harness, Registry, SessionFilter, SessionReader, SessionRef, Transcript,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Infer the harness that owns a native session file from its location.
pub fn infer_harness(path: &Path) -> Option<&'static str> {
    let s = path.to_string_lossy();
    if s.contains("/.claude/projects/") {
        Some("claude")
    } else if s.contains("/.codex/sessions/") || s.contains("/.codex/archived_sessions/") {
        Some("codex")
    } else if s.contains("/.gemini/") {
        Some("gemini")
    } else {
        None
    }
}

fn reader_for(h: &Arc<dyn Harness>) -> CliResult<Box<dyn SessionReader>> {
    h.sessions().ok_or_else(|| {
        CliError::usage(format!(
            "harness '{}' has no session reader. Harnesses with one: see `rhand doctor` (session_reader).",
            h.id()
        ))
    })
}

/// The harnesses to search: `-H` if given, else every harness with a reader.
fn readers(
    reg: &Registry,
    harness: Option<&str>,
) -> CliResult<Vec<(String, Box<dyn SessionReader>)>> {
    match harness {
        Some(id) => {
            let h = reg.get(id)?;
            Ok(vec![(
                h.id(),
                exit::guard(&h.id(), "sessions()", || reader_for(&h))?,
            )])
        }
        None => {
            let mut v = Vec::new();
            for h in reg.all() {
                if let Some(r) = exit::guard(&h.id(), "sessions()", || Ok(h.sessions()))? {
                    v.push((h.id(), r));
                }
            }
            Ok(v)
        }
    }
}

fn newest_key(s: &SessionRef) -> Option<&str> {
    s.updated_at.as_deref().or(s.started_at.as_deref())
}

/// A session row plus `run_id` when rhand launched it (from the run store's session index).
#[derive(serde::Serialize)]
struct SessionRow<'a> {
    #[serde(flatten)]
    session: &'a SessionRef,
    #[serde(skip_serializing_if = "Option::is_none")]
    run_id: Option<String>,
}

pub fn list(
    reg: &Registry,
    store: Option<&rhand_runtime::RunStore>,
    harness: Option<&str>,
    limit: usize,
    cwd: Option<PathBuf>,
) -> CliResult {
    // Readers compare cwd strings exactly, so `--cwd .` must become an absolute path.
    let cwd = cwd.map(|c| std::path::absolute(&c).unwrap_or(c));
    let filter = SessionFilter { cwd, limit };
    let mut all = Vec::new();
    let mut panicked: Vec<String> = Vec::new();
    for (id, r) in readers(reg, harness)? {
        match exit::guard(&id, "sessions list", || Ok(r.list(&filter))) {
            Ok(Ok(v)) => all.extend(v),
            // With -H the caller asked for this store: fail. Across all harnesses, one broken store
            // must not hide the others, but it is reported, never dropped silently.
            Ok(Err(e)) if harness.is_some() => return Err(e.into()),
            Ok(Err(e)) => eprintln!("rhand: warning: {id} sessions unavailable: {e}"),
            // A panicking adapter is a bug: fatal with -H; across harnesses the others still
            // print and the exit code is 1.
            Err(e) if harness.is_some() => return Err(e),
            Err(e) => panicked.push(e.message),
        }
    }
    sort_newest_first(&mut all);
    if limit > 0 {
        all.truncate(limit);
    }
    for s in &all {
        let run_id = store.and_then(|st| st.lookup_session(&s.native_session_id));
        render::print_line(&SessionRow { session: s, run_id })?;
    }
    if panicked.is_empty() {
        Ok(exit::SUCCEEDED)
    } else {
        Err(CliError::failed(format!(
            "sessions list incomplete: {}",
            panicked.join("; ")
        )))
    }
}

pub fn sort_newest_first(v: &mut [SessionRef]) {
    // RFC 3339 strings in UTC sort lexically; sessions without a time go last.
    v.sort_by(|a, b| newest_key(b).cmp(&newest_key(a)));
}

fn looks_like_path(arg: &str) -> bool {
    arg.contains('/') || Path::new(arg).exists()
}

/// A session opened by path starts with the file stem as a placeholder id; the
/// native evidence in the file (`session_started`) is authoritative when present.
pub fn adopt_native_identity(t: &mut Transcript) {
    for e in &t.events {
        if let EventKind::SessionStarted {
            native_session_id,
            cwd,
            ..
        } = &e.kind
        {
            if let Some(id) = native_session_id {
                t.session.native_session_id = id.clone();
            }
            if t.session.cwd.is_none() {
                t.session.cwd = cwd.clone();
            }
            return;
        }
    }
}

pub fn show(
    reg: &Registry,
    id_or_path: &str,
    harness: Option<&str>,
    format: SessionFormat,
    all: bool,
) -> CliResult {
    let by_path = looks_like_path(id_or_path);
    let (reader, session) = if by_path {
        let path = std::path::absolute(id_or_path)?;
        if !path.is_file() {
            return Err(CliError::usage(format!(
                "session file not found: {}",
                path.display()
            )));
        }
        let hid = match harness.or_else(|| infer_harness(&path)) {
            Some(h) => h,
            None => {
                return Err(CliError::usage(format!(
                    "cannot tell which harness wrote {}. Pass -H <harness> (e.g. -H claude).",
                    path.display()
                )))
            }
        };
        let h = reg.get(hid)?;
        let session = SessionRef {
            harness: h.id(),
            native_session_id: path
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default(),
            path,
            cwd: None,
            started_at: None,
            updated_at: None,
            title: None,
        };
        (reader_for(&h)?, session)
    } else {
        let mut hits = Vec::new();
        for (hid, r) in readers(reg, harness)? {
            match exit::guard(&hid, "sessions find", || Ok(r.find(id_or_path)))? {
                Ok(Some(s)) => hits.push((r, s)),
                Ok(None) => {}
                Err(e) if harness.is_some() => return Err(e.into()),
                Err(e) => eprintln!("rhand: warning: {hid} sessions unavailable: {e}"),
            }
        }
        match hits.len() {
            0 => {
                return Err(CliError::usage(format!(
                "no session matches '{id_or_path}'. List candidates with `rhand sessions list`{}.",
                harness.map(|h| format!(" -H {h}")).unwrap_or_default()
            )))
            }
            1 => hits.pop().expect("one hit"),
            _ => {
                let names: Vec<String> = hits
                    .iter()
                    .map(|(_, s)| format!("{}:{}", s.harness, s.native_session_id))
                    .collect();
                return Err(CliError::usage(format!(
                    "'{id_or_path}' matches sessions in several harnesses ({}). Pass -H <harness> or a longer id.",
                    names.join(", ")
                )));
            }
        }
    };
    let hid = session.harness.clone();
    let mut t = exit::guard(&hid, "sessions read", || Ok(reader.read(&session)?))?;
    if by_path {
        adopt_native_identity(&mut t);
    }
    use std::io::Write;
    let text = match format {
        SessionFormat::Json => {
            render::print_line(&t)?;
            return Ok(exit::SUCCEEDED);
        }
        SessionFormat::Md => rhand_export::to_markdown(&t),
        SessionFormat::Uas => rhand_export::to_uas_jsonl(&t),
        SessionFormat::Text => {
            let hidden = if all { 0 } else { hide_unknown(&mut t) };
            let mut s = render::transcript_text(&t);
            if hidden > 0 {
                s.push_str(&format!(
                    "# {hidden} unrecognized native records hidden (use --all)\n"
                ));
            }
            s
        }
    };
    let mut out = std::io::stdout().lock();
    out.write_all(text.as_bytes())?;
    out.flush()?;
    Ok(exit::SUCCEEDED)
}

/// Drop `unknown` events (native records rhand does not map); returns how many were dropped.
pub fn hide_unknown(t: &mut Transcript) -> usize {
    let before = t.events.len();
    t.events
        .retain(|e| !matches!(e.kind, EventKind::Unknown { .. }));
    before - t.events.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn infers_harness_from_native_store_paths() {
        assert_eq!(
            infer_harness(Path::new("/home/u/.claude/projects/-home-u-x/abc.jsonl")),
            Some("claude")
        );
        assert_eq!(
            infer_harness(Path::new(
                "/home/u/.codex/sessions/2026/10/21/rollout-x.jsonl"
            )),
            Some("codex")
        );
        assert_eq!(
            infer_harness(Path::new(
                "/home/u/.gemini/tmp/h/chats/session-example.json"
            )),
            Some("gemini")
        );
        assert_eq!(infer_harness(Path::new("/tmp/some.jsonl")), None);
    }

    fn sref(id: &str, updated: Option<&str>) -> SessionRef {
        SessionRef {
            harness: "claude".into(),
            native_session_id: id.into(),
            path: PathBuf::from(id),
            cwd: None,
            started_at: None,
            updated_at: updated.map(str::to_string),
            title: None,
        }
    }

    #[test]
    fn merged_listing_sorts_newest_first_untimed_last() {
        let mut v = vec![
            sref("old", Some("2026-01-01T00:00:00Z")),
            sref("none", None),
            sref("new", Some("2026-10-01T00:00:00Z")),
        ];
        sort_newest_first(&mut v);
        let ids: Vec<_> = v.iter().map(|s| s.native_session_id.as_str()).collect();
        assert_eq!(ids, ["new", "old", "none"]);
    }

    #[test]
    fn path_opened_session_adopts_native_id_from_evidence() {
        let mut t = Transcript {
            session: sref("file-stem", None),
            events: vec![rhand_core::Event {
                seq: 1,
                ts: None,
                src: Some(1),
                kind: EventKind::SessionStarted {
                    native_session_id: Some("uuid-1".into()),
                    model: None,
                    cwd: Some("/w".into()),
                },
            }],
            stats: Default::default(),
        };
        adopt_native_identity(&mut t);
        assert_eq!(t.session.native_session_id, "uuid-1");
        assert_eq!(t.session.cwd.as_deref(), Some("/w"));
    }

    #[test]
    fn path_detection() {
        assert!(looks_like_path("./x.jsonl"));
        assert!(looks_like_path("/abs/x.jsonl"));
        assert!(!looks_like_path("0193abcd-uuid-like"));
    }
}
