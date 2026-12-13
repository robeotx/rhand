//! Historical reader for Claude Code's native session store (read-only):
//! `$CLAUDE_CONFIG_DIR/projects` or `~/.claude/projects`, one directory per cwd
//! (every char not `[a-zA-Z0-9]` -> `-`; past 200 chars CC truncates and appends
//! `-<hash>`), one `<session-id>.jsonl` per session. Subagent transcripts live in
//! `<session-id>/subagents/` and are not listed.
//!
//! Record types seen on 2.1.308 (survey of 200 real session files, 2026-10-21):
//! user, assistant (one API message split across several lines sharing
//! `message.id`), system, summary, attachment, and a long tail of bookkeeping.
//!
//! Mapping:
//! - user / assistant -> conversation events (assistant API-error rows -> `Error`).
//! - `system/<subtype>` -> `Notice` (`api_error` -> `Error`); `turn_duration`
//!   carries its `durationMs`.
//! - `summary`, `ai-title` -> `Notice`.
//! - `attachment` -> `Notice` for kinds that carry meaning to a reader (hook
//!   context/messages/failures, queued prompts, edited/opened/selected files,
//!   memory files, plan mode, diagnostics), as `attachment/<kind>: <summary>`
//!   with the summary capped at [`SUMMARY_CAP`] chars; never the full payload.
//!   Every other attachment kind (token reminders, tool/skill listings, output
//!   style, environment, ...) is accounted, not emitted.
//! - Accounted, not emitted ([`ACCOUNTED`]): queue-operation,
//!   file-history-snapshot, file-history-delta, last-prompt, cost-state, mode,
//!   permission-mode, atis-latch, api-request, api-request-blob,
//!   api-request-shape, bridge-session. These are understood bookkeeping with no
//!   transcript content: they count in `ReadStats.parsed` and produce no event.
//! - Anything else -> `Unknown{native_type}`, counted in `ReadStats.unknown`.
//!
//! `ReadStats` always balances: lines = parsed + unknown + malformed.

use crate::parse::{
    api_error_failure, assistant_events, content_text, is_api_error_row, usage_from, user_events,
};
use rhand_core::*;
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

const MAX_ENCODED: usize = 200;
/// How many head lines `list` reads per file to find cwd / start / title.
const HEAD_LINES: usize = 300;
/// Max chars of native payload carried into a `Notice` summary.
pub const SUMMARY_CAP: usize = 200;
/// Native record types understood as content-free bookkeeping: parsed, no event.
pub const ACCOUNTED: &[&str] = &[
    "queue-operation",
    "file-history-snapshot",
    "file-history-delta",
    "last-prompt",
    "cost-state",
    "mode",
    "permission-mode",
    "atis-latch",
    "api-request",
    "api-request-blob",
    "api-request-shape",
    "bridge-session",
];

fn cap(s: &str) -> String {
    let one = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if one.chars().count() <= SUMMARY_CAP {
        return one;
    }
    let mut out: String = one.chars().take(SUMMARY_CAP).collect();
    out.push('…');
    out
}

fn str_at<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

/// Short reader-facing summary of an attachment, or None when it is accounted only.
fn attachment_notice(a: &Value) -> Option<String> {
    let kind = str_at(a, "type").unwrap_or("<no kind>");
    let hook = str_at(a, "hookName").unwrap_or("hook");
    let body = match kind {
        "hook_additional_context" | "hook_system_message" => {
            let c = a.get("content").map(content_text).unwrap_or_default();
            format!("{hook}: {c}")
        }
        "hook_success" => {
            // Only surface hooks that wrote to stderr or exited non-zero.
            let code = a.get("exitCode").and_then(Value::as_i64).unwrap_or(0);
            let err = str_at(a, "stderr").unwrap_or("");
            if code == 0 && err.trim().is_empty() {
                return None;
            }
            format!("{hook} exit {code}: {err}")
        }
        "hook_non_blocking_error" | "hook_blocking_error" | "hook_error" => {
            let c = str_at(a, "stderr")
                .map(String::from)
                .or_else(|| a.get("content").map(content_text))
                .unwrap_or_default();
            format!("{hook}: {c}")
        }
        "queued_command" => str_at(a, "prompt").unwrap_or("").to_string(),
        "edited_text_file"
        | "opened_file_in_ide"
        | "file"
        | "nested_memory"
        | "selected_lines_in_ide"
        | "diagnostics" => str_at(a, "filename")
            .or_else(|| str_at(a, "path"))
            .or_else(|| str_at(a, "displayPath"))
            .unwrap_or("")
            .to_string(),
        "plan_mode" | "skill_mention" => String::new(),
        _ => return None,
    };
    let body = cap(&body);
    Some(if body.is_empty() {
        format!("attachment/{kind}")
    } else {
        format!("attachment/{kind}: {body}")
    })
}

pub struct ClaudeSessions {
    pub root: PathBuf,
}

/// CC's project-directory name for a cwd (without the >200-char hash suffix).
// Naming rule and the 200-char cap match claude-agent-sdk-python
// `_internal/sessions.py` `_sanitize_path` / `_find_project_dir` (MIT); both describe
// CC's on-disk format. rhand's code is independent and matches long names by prefix only.
pub fn encode_cwd(cwd: &str) -> String {
    cwd.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

impl ClaudeSessions {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        ClaudeSessions { root: root.into() }
    }

    pub fn from_env() -> Self {
        let base = std::env::var_os("CLAUDE_CONFIG_DIR")
            .map(PathBuf::from)
            .or_else(|| dirs::home_dir().map(|h| h.join(".claude")))
            .unwrap_or_else(|| PathBuf::from(".claude"));
        Self::new(base.join("projects"))
    }

    fn project_dirs(&self, cwd: Option<&Path>) -> Vec<PathBuf> {
        let Ok(rd) = fs::read_dir(&self.root) else {
            return Vec::new();
        };
        let want = cwd.map(|c| encode_cwd(&c.to_string_lossy()));
        rd.filter_map(|e| e.ok())
            .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
            .filter(|e| match &want {
                None => true,
                Some(w) => {
                    let name = e.file_name().to_string_lossy().into_owned();
                    if w.len() <= MAX_ENCODED {
                        name == *w
                    } else {
                        name.starts_with(&format!("{}-", &w[..MAX_ENCODED]))
                    }
                }
            })
            .map(|e| e.path())
            .collect()
    }

    /// Session files, newest first by mtime.
    fn files(&self, cwd: Option<&Path>) -> Vec<(PathBuf, std::time::SystemTime)> {
        let mut out = Vec::new();
        for dir in self.project_dirs(cwd) {
            let Ok(rd) = fs::read_dir(&dir) else { continue };
            for e in rd.filter_map(|e| e.ok()) {
                let p = e.path();
                if p.extension().and_then(|x| x.to_str()) != Some("jsonl") {
                    continue;
                }
                if let Ok(m) = e.metadata() {
                    if m.is_file() {
                        out.push((p, m.modified().unwrap_or(std::time::UNIX_EPOCH)));
                    }
                }
            }
        }
        out.sort_by_key(|e| std::cmp::Reverse(e.1));
        out
    }

    /// Build a SessionRef from a file by reading only its head.
    pub fn session_ref(&self, path: &Path) -> Result<SessionRef, RhandError> {
        let file = fs::File::open(path)?;
        let id = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let updated_at = fs::metadata(path).and_then(|m| m.modified()).ok().map(|t| {
            chrono::DateTime::<chrono::Utc>::from(t)
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        });
        let (mut cwd, mut started_at, mut title) = (None, None, None);
        for line in BufReader::new(file).lines().take(HEAD_LINES) {
            let Ok(line) = line else { break };
            let Ok(rec) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if cwd.is_none() {
                cwd = rec.get("cwd").and_then(Value::as_str).map(String::from);
            }
            if started_at.is_none() {
                started_at = rec
                    .get("timestamp")
                    .and_then(Value::as_str)
                    .map(String::from);
            }
            if title.is_none() && rec.get("type").and_then(Value::as_str) == Some("user") {
                title = title_of(&rec);
            }
            if cwd.is_some() && started_at.is_some() && title.is_some() {
                break;
            }
        }
        Ok(SessionRef {
            harness: "claude".into(),
            native_session_id: id,
            path: path.to_path_buf(),
            cwd,
            started_at,
            updated_at,
            title,
        })
    }
}

fn title_of(rec: &Value) -> Option<String> {
    if rec.get("isMeta").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let content = rec.pointer("/message/content")?;
    let text = match content {
        Value::String(s) => s.clone(),
        Value::Array(_)
            if content
                .as_array()?
                .iter()
                .any(|b| b.get("type").and_then(Value::as_str) == Some("text")) =>
        {
            content_text(content)
        }
        _ => return None,
    };
    let t = text.trim();
    if t.is_empty() || t.starts_with('<') || t.starts_with("[Request interrupted") {
        return None;
    }
    let one_line = t.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut snip: String = one_line.chars().take(80).collect();
    if one_line.chars().count() > 80 {
        snip.push('…');
    }
    Some(snip)
}

impl SessionReader for ClaudeSessions {
    fn list(&self, filter: &SessionFilter) -> Result<Vec<SessionRef>, RhandError> {
        let want = filter
            .cwd
            .as_ref()
            .map(|c| c.to_string_lossy().into_owned());
        let mut out = Vec::new();
        for (path, _) in self.files(filter.cwd.as_deref()) {
            let Ok(s) = self.session_ref(&path) else {
                continue;
            };
            if let Some(w) = &want {
                if s.cwd.as_deref() != Some(w.as_str()) {
                    continue;
                }
            }
            out.push(s);
            if filter.limit > 0 && out.len() >= filter.limit {
                break;
            }
        }
        Ok(out)
    }

    fn find(&self, id: &str) -> Result<Option<SessionRef>, RhandError> {
        let hits: Vec<_> = self
            .files(None)
            .into_iter()
            .filter(|(p, _)| {
                p.file_stem()
                    .map(|s| s.to_string_lossy().starts_with(id))
                    .unwrap_or(false)
            })
            .collect();
        match hits.len() {
            0 => Ok(None),
            1 => Ok(Some(self.session_ref(&hits[0].0)?)),
            n => {
                let ids: Vec<String> = hits
                    .iter()
                    .take(20)
                    .filter_map(|(p, _)| p.file_stem().map(|s| s.to_string_lossy().into_owned()))
                    .collect();
                let more = if n > ids.len() {
                    format!("\n... and {} more", n - ids.len())
                } else {
                    String::new()
                };
                Err(RhandError::Other(format!(
                    "claude session id prefix '{id}' is ambiguous ({n} matches); pass more characters. Candidates:\n{}{more}",
                    ids.join("\n")
                )))
            }
        }
    }

    fn read(&self, session: &SessionRef) -> Result<Transcript, RhandError> {
        let text = fs::read_to_string(&session.path)?;
        let mut stats = ReadStats::default();
        let lines: Vec<(u64, Option<Value>)> = text
            .lines()
            .enumerate()
            .filter(|(_, l)| !l.trim().is_empty())
            .map(|(i, l)| {
                (
                    i as u64 + 1,
                    serde_json::from_str::<Value>(l)
                        .ok()
                        .filter(Value::is_object),
                )
            })
            .collect();

        // Usage per API message: emit once, at the last line carrying that message.id.
        let mut last_line_of: HashMap<String, u64> = HashMap::new();
        for (n, rec) in &lines {
            if let Some(rec) = rec {
                if rec.get("type").and_then(Value::as_str) == Some("assistant") {
                    if let Some(id) = rec.pointer("/message/id").and_then(Value::as_str) {
                        last_line_of.insert(id.to_string(), *n);
                    }
                }
            }
        }

        let mut events = Vec::new();
        let push = |events: &mut Vec<Event>, ts: Option<String>, src: u64, kind: EventKind| {
            let seq = events.len() as u64 + 1;
            events.push(Event {
                seq,
                ts,
                src: Some(src),
                kind,
            });
        };
        let mut first = true;
        for (n, rec) in lines {
            stats.lines += 1;
            let Some(rec) = rec else {
                stats.malformed += 1;
                continue;
            };
            let ts = rec
                .get("timestamp")
                .and_then(Value::as_str)
                .map(String::from);
            let ty = rec
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if first {
                if let Some(sid) = rec.get("sessionId").and_then(Value::as_str) {
                    first = false;
                    push(
                        &mut events,
                        ts.clone(),
                        n,
                        EventKind::SessionStarted {
                            native_session_id: Some(sid.to_string()),
                            model: None,
                            cwd: rec
                                .get("cwd")
                                .and_then(Value::as_str)
                                .map(String::from)
                                .or(session.cwd.clone()),
                        },
                    );
                }
            }
            let kinds: Vec<EventKind> = match ty.as_str() {
                "user" => {
                    if rec.get("isMeta").and_then(Value::as_bool) == Some(true) {
                        vec![]
                    } else {
                        user_events(&rec)
                    }
                }
                "assistant" => {
                    if is_api_error_row(&rec) {
                        vec![EventKind::Error {
                            failure: api_error_failure(&rec, None, "stream"),
                        }]
                    } else {
                        let mut k = assistant_events(&rec);
                        let id = rec.pointer("/message/id").and_then(Value::as_str);
                        if let (Some(id), Some(u)) = (id, rec.pointer("/message/usage")) {
                            if last_line_of.get(id) == Some(&n) {
                                k.push(EventKind::Usage {
                                    usage: usage_from(u),
                                    delta: true,
                                });
                            }
                        }
                        k
                    }
                }
                "summary" => vec![EventKind::Notice {
                    text: format!("summary: {}", cap(str_at(&rec, "summary").unwrap_or(""))),
                }],
                "ai-title" => vec![EventKind::Notice {
                    text: format!("title: {}", cap(str_at(&rec, "aiTitle").unwrap_or(""))),
                }],
                "attachment" => rec
                    .get("attachment")
                    .and_then(attachment_notice)
                    .map(|text| vec![EventKind::Notice { text }])
                    .unwrap_or_default(),
                t if ACCOUNTED.contains(&t) => vec![],
                "system" => {
                    let sub = str_at(&rec, "subtype").unwrap_or("system");
                    if sub == "api_error" {
                        vec![EventKind::Error {
                            failure: api_error_failure(&rec, None, "session"),
                        }]
                    } else {
                        let mut body = rec.get("content").map(content_text).unwrap_or_default();
                        if body.is_empty() {
                            if let Some(ms) = rec.get("durationMs").and_then(Value::as_i64) {
                                body = format!("{ms}ms");
                            }
                        }
                        let body = cap(&body);
                        vec![EventKind::Notice {
                            text: if body.is_empty() {
                                format!("system/{sub}")
                            } else {
                                format!("system/{sub}: {body}")
                            },
                        }]
                    }
                }
                other => {
                    stats.unknown += 1;
                    let native_type = if other.is_empty() {
                        "<no type>".to_string()
                    } else {
                        other.to_string()
                    };
                    push(&mut events, ts, n, EventKind::Unknown { native_type });
                    continue;
                }
            };
            stats.parsed += 1;
            for k in kinds {
                push(&mut events, ts.clone(), n, k);
            }
        }
        Ok(Transcript {
            session: session.clone(),
            events,
            stats,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn real_shaped_session_maps_meaningful_records_and_accounts_bookkeeping() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/claude/sessions/synthetic-shaped-session.jsonl");
        let r = ClaudeSessions::new("/nonexistent");
        let s = r.session_ref(&path).unwrap();
        let t = r.read(&s).unwrap();
        let st = &t.stats;
        assert_eq!(st.lines, 18);
        assert_eq!(st.malformed, 1);
        assert_eq!(st.unknown, 1);
        assert_eq!(st.parsed, 16);
        assert_eq!(st.parsed + st.unknown + st.malformed, st.lines);

        let notices: Vec<&str> = t
            .events
            .iter()
            .filter_map(|e| match &e.kind {
                EventKind::Notice { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        let has = |p: &str| notices.iter().any(|n| n.starts_with(p));
        assert!(has(
            "attachment/hook_success: SessionStart:startup exit 0: /bin/sh"
        ));
        assert!(has(
            "attachment/hook_additional_context: PreToolUse:Agent: Reminder"
        ));
        assert!(has("attachment/edited_text_file: /tmp/proj/README.md"));
        assert!(has("attachment/queued_command: also check the tests"));
        assert!(has("system/turn_duration: 1234ms"));
        assert!(has("title: Say hello"));
        assert!(has("summary: Greeting exchange"));
        // Silent hook success and token reminders are accounted, not emitted.
        assert_eq!(
            notices
                .iter()
                .filter(|n| n.contains("hook_success"))
                .count(),
            1
        );
        assert!(!notices.iter().any(|n| n.contains("total_tokens_reminder")));
        // Payloads are capped.
        assert!(notices
            .iter()
            .all(|n| n.chars().count() <= SUMMARY_CAP + 80));
        assert!(t
            .events
            .iter()
            .any(|e| matches!(e.kind, EventKind::Error { .. })));
        let unknown: Vec<_> = t
            .events
            .iter()
            .filter_map(|e| match &e.kind {
                EventKind::Unknown { native_type } => Some(native_type.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(unknown, ["brand-new-record"]);
    }
}
