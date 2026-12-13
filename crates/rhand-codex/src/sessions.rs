//! Historical reader for codex rollout files:
//! `$CODEX_HOME/sessions/YYYY/MM/DD/rollout-<local ts>-<uuid>.jsonl`, one record per line:
//! `{timestamp, ordinal?, type, payload}`. Read-only: never writes the native store.
//!
//! Canonical content comes from `response_item` records; `event_msg` item/agent/user
//! records duplicate them and are counted as parsed without emitting events.

use crate::parse::usage_from_native;
use rhand_core::*;
use serde_json::Value;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

pub struct CodexSessions {
    root: PathBuf,
}

impl CodexSessions {
    pub fn new(root: PathBuf) -> Self {
        CodexSessions { root }
    }

    /// All rollout files, newest first (directory and file names sort chronologically).
    fn files(&self) -> Vec<PathBuf> {
        fn sorted_desc(dir: &Path) -> Vec<PathBuf> {
            let mut v: Vec<PathBuf> = std::fs::read_dir(dir)
                .map(|rd| rd.flatten().map(|e| e.path()).collect())
                .unwrap_or_default();
            v.sort();
            v.reverse();
            v
        }
        let mut out = Vec::new();
        for y in sorted_desc(&self.root).into_iter().filter(|p| p.is_dir()) {
            for m in sorted_desc(&y).into_iter().filter(|p| p.is_dir()) {
                for d in sorted_desc(&m).into_iter().filter(|p| p.is_dir()) {
                    out.extend(sorted_desc(&d).into_iter().filter(|p| is_rollout(p)));
                }
            }
        }
        out
    }
}

fn is_rollout(p: &Path) -> bool {
    p.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with("rollout-") && n.ends_with(".jsonl"))
}

/// The session uuid embedded at the end of a rollout file name.
fn id_from_name(p: &Path) -> Option<String> {
    let stem = p.file_stem()?.to_str()?;
    (stem.len() >= 36).then(|| stem[stem.len() - 36..].to_string())
}

fn text_of(content: Option<&Value>) -> String {
    let Some(Value::Array(items)) = content else {
        return content
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
    };
    items
        .iter()
        .filter_map(|c| c.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Injected context codex records as user-role messages; skipped for titles only.
fn is_injected(text: &str) -> bool {
    let t = text.trim_start();
    t.starts_with("# AGENTS.md") || t.starts_with('<')
}

/// Session metadata from the first line plus a title from the first real user message.
fn session_ref(path: &Path, want_cwd: Option<&str>) -> Option<SessionRef> {
    let file = std::fs::File::open(path).ok()?;
    let mut lines = BufReader::new(file).lines();
    let first: Value = serde_json::from_str(&lines.next()?.ok()?).ok()?;
    if first.get("type").and_then(Value::as_str) != Some("session_meta") {
        return None;
    }
    let p = first.get("payload")?;
    let id = p
        .get("id")
        .or_else(|| p.get("session_id"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| id_from_name(path))?;
    // Cheap reject before the title scan: a cwd-filtered list walks every rollout.
    if want_cwd.is_some_and(|c| p.get("cwd").and_then(Value::as_str) != Some(c)) {
        return None;
    }
    let mut title = None;
    for line in lines.take(80).map_while(Result::ok) {
        if !line.contains("\"role\":\"user\"") {
            continue;
        }
        let Ok(r) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let text = text_of(r.pointer("/payload/content"));
        if !is_injected(&text) {
            title = Some(text.trim().chars().take(80).collect());
            break;
        }
    }
    let updated_at = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .map(|t| {
            chrono::DateTime::<chrono::Utc>::from(t)
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        });
    Some(SessionRef {
        harness: "codex".into(),
        native_session_id: id,
        path: path.to_path_buf(),
        cwd: p.get("cwd").and_then(Value::as_str).map(str::to_string),
        started_at: p
            .get("timestamp")
            .or_else(|| first.get("timestamp"))
            .and_then(Value::as_str)
            .map(str::to_string),
        updated_at,
        title,
    })
}

impl SessionReader for CodexSessions {
    fn list(&self, filter: &SessionFilter) -> Result<Vec<SessionRef>, RhandError> {
        let want_cwd = filter
            .cwd
            .as_ref()
            .map(|c| c.to_string_lossy().into_owned());
        let mut out = Vec::new();
        for path in self.files() {
            let Some(r) = session_ref(&path, want_cwd.as_deref()) else {
                continue;
            };
            out.push(r);
            if filter.limit > 0 && out.len() >= filter.limit {
                break;
            }
        }
        Ok(out)
    }

    /// Matches on the uuid in the file name (cheap), newest first; a prefix matching
    /// more than one session is an error that lists the candidates.
    fn find(&self, id: &str) -> Result<Option<SessionRef>, RhandError> {
        let hits: Vec<PathBuf> = self
            .files()
            .into_iter()
            .filter(|p| id_from_name(p).is_some_and(|n| n.starts_with(id)))
            .collect();
        let mut ids: Vec<String> = hits.iter().filter_map(|p| id_from_name(p)).collect();
        ids.dedup();
        if ids.len() > 1 {
            const SHOWN: usize = 20;
            let more = ids.len().saturating_sub(SHOWN);
            let mut list = ids
                .iter()
                .take(SHOWN)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n");
            if more > 0 {
                list.push_str(&format!("\n... and {more} more"));
            }
            return Err(RhandError::Other(format!(
                "codex session prefix '{id}' is ambiguous ({} matches); give more characters. Candidates:\n{list}",
                ids.len()
            )));
        }
        Ok(hits.first().and_then(|p| session_ref(p, None)))
    }

    fn read(&self, session: &SessionRef) -> Result<Transcript, RhandError> {
        read_rollout(&session.path, session.clone())
    }
}

/// Parse one rollout file. Public so `sessions show <path>` can read any file.
pub fn read_rollout(path: &Path, session: SessionRef) -> Result<Transcript, RhandError> {
    let file = std::fs::File::open(path)
        .map_err(|e| RhandError::NotFound(format!("codex session file {}: {e}", path.display())))?;
    let mut stats = ReadStats::default();
    let mut events: Vec<Event> = Vec::new();
    let mut first_model: Option<String> = None;
    for (i, line) in BufReader::new(file).lines().enumerate() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        stats.lines += 1;
        let Ok(r) = serde_json::from_str::<Value>(&line) else {
            stats.malformed += 1;
            continue;
        };
        let ts = r
            .get("timestamp")
            .and_then(Value::as_str)
            .map(str::to_string);
        let kinds = match map_record(&r, &mut first_model) {
            Some(k) => {
                stats.parsed += 1;
                k
            }
            None => {
                stats.unknown += 1;
                let ty = r.get("type").and_then(Value::as_str).unwrap_or("<untyped>");
                let sub = r.pointer("/payload/type").and_then(Value::as_str);
                vec![EventKind::Unknown {
                    native_type: sub.map_or(ty.to_string(), |s| format!("{ty}/{s}")),
                }]
            }
        };
        for kind in kinds {
            events.push(Event {
                seq: events.len() as u64 + 1,
                ts: ts.clone(),
                src: Some(i as u64 + 1),
                kind,
            });
        }
    }
    // The model is only named in turn_context; attach the first one to SessionStarted.
    if let Some(m) = first_model {
        if let Some(EventKind::SessionStarted { model, .. }) = events
            .iter_mut()
            .map(|e| &mut e.kind)
            .find(|k| matches!(k, EventKind::SessionStarted { .. }))
        {
            *model = Some(m);
        }
    }
    Ok(Transcript {
        session,
        events,
        stats,
    })
}

/// `None` = record type not understood. `Some(vec![])` = understood, nothing to emit.
fn map_record(r: &Value, first_model: &mut Option<String>) -> Option<Vec<EventKind>> {
    let ty = r.get("type")?.as_str()?;
    let p = r.get("payload").cloned().unwrap_or(Value::Null);
    let sub = p.get("type").and_then(Value::as_str).unwrap_or("");
    let s = |k: &str| p.get(k).and_then(Value::as_str).map(str::to_string);
    Some(match (ty, sub) {
        ("session_meta", _) => vec![EventKind::SessionStarted {
            native_session_id: s("id").or_else(|| s("session_id")),
            model: None,
            cwd: s("cwd"),
        }],
        ("turn_context", _) => {
            if first_model.is_none() {
                *first_model = s("model");
            }
            vec![]
        }
        ("response_item", "message") => {
            let text = text_of(p.get("content"));
            match p.get("role").and_then(Value::as_str) {
                Some("user") => vec![EventKind::UserMessage { text }],
                Some("assistant") => vec![EventKind::AssistantText { text }],
                // developer/system: injected instructions, kept on disk via src.
                _ => vec![],
            }
        }
        ("response_item", "reasoning") => {
            let text = p
                .get("summary")
                .map(|v| text_of(Some(v)))
                .unwrap_or_default();
            if text.is_empty() {
                vec![]
            } else {
                vec![EventKind::Thinking { text }]
            }
        }
        ("response_item", "function_call") => {
            let args = s("arguments").unwrap_or_default();
            vec![EventKind::ToolCall {
                call_id: s("call_id"),
                name: s("name").unwrap_or_default(),
                input: serde_json::from_str(&args).unwrap_or(Value::String(args)),
            }]
        }
        ("response_item", "custom_tool_call") => vec![EventKind::ToolCall {
            call_id: s("call_id"),
            name: s("name").unwrap_or_default(),
            input: p.get("input").cloned().unwrap_or(Value::Null),
        }],
        ("response_item", "local_shell_call") => vec![EventKind::ToolCall {
            call_id: s("call_id"),
            name: "shell".into(),
            input: p.get("action").cloned().unwrap_or(Value::Null),
        }],
        ("response_item", "web_search_call") => vec![EventKind::ToolCall {
            call_id: s("call_id").or_else(|| s("id")),
            name: "web_search".into(),
            input: p.get("action").cloned().unwrap_or(Value::Null),
        }],
        ("response_item", "function_call_output" | "custom_tool_call_output") => {
            let output = match p.get("output") {
                Some(Value::String(t)) => t.clone(),
                Some(Value::Object(o)) => o
                    .get("content")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| Value::Object(o.clone()).to_string()),
                other => text_of(other),
            };
            vec![EventKind::ToolResult {
                call_id: s("call_id"),
                output,
                is_error: false,
            }]
        }
        ("event_msg", "token_count") => match p.pointer("/info/total_token_usage") {
            Some(u) => vec![EventKind::Usage {
                usage: usage_from_native(u),
                delta: false,
            }],
            None => vec![],
        },
        ("event_msg", "task_complete") => vec![EventKind::TurnCompleted {}],
        ("event_msg", "turn_aborted") => vec![EventKind::Notice {
            text: format!("turn aborted: {}", s("reason").unwrap_or_default()),
        }],
        ("event_msg", "error") => vec![EventKind::Error {
            failure: crate::parse::classify(&s("message").unwrap_or_default(), "stream"),
        }],
        // Duplicates of response_items / bookkeeping, understood and intentionally silent.
        (
            "event_msg",
            "item_completed"
            | "item_started"
            | "task_started"
            | "thread_settings_applied"
            | "user_message"
            | "agent_message"
            | "agent_reasoning"
            | "exec_command_end"
            | "patch_apply_end",
        ) => vec![],
        ("compacted", _) => vec![EventKind::Notice {
            text: "context compacted".into(),
        }],
        ("world_state" | "token_usage_record" | "inter_agent_communication_metadata", _) => vec![],
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stats_account_for_every_line() {
        let d = tempfile::tempdir().unwrap();
        let day = d.path().join("2026/10/21");
        std::fs::create_dir_all(&day).unwrap();
        let f = day.join("rollout-2026-10-21T00-00-00-01a16200-0000-7000-8000-00000000abcd.jsonl");
        std::fs::write(
            &f,
            concat!(
                r#"{"timestamp":"t1","type":"session_meta","payload":{"id":"01a16200-0000-7000-8000-00000000abcd","cwd":"/w"}}"#, "\n",
                "garbage\n",
                r#"{"timestamp":"t3","type":"brand_new_kind","payload":{}}"#, "\n",
                r#"{"timestamp":"t4","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"hello"}]}}"#, "\n",
            ),
        )
        .unwrap();
        let r = CodexSessions::new(d.path().into());
        let s = r.find("01a16200").unwrap().unwrap();
        assert_eq!(s.title.as_deref(), Some("hello"));
        let t = r.read(&s).unwrap();
        assert_eq!(
            t.stats,
            ReadStats {
                lines: 4,
                parsed: 2,
                unknown: 1,
                malformed: 1
            }
        );
        assert_eq!(t.events.last().unwrap().src, Some(4));
        assert!(t.events.iter().any(|e| matches!(&e.kind, EventKind::Unknown { native_type } if native_type == "brand_new_kind")));
    }
}
