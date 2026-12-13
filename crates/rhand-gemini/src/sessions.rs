//! Reader for Gemini CLI's native chat store (read-only; never writes).
//!
//! Layout (verified on gemini 0.42.0): `~/.gemini/tmp/<project>/chats/session-<ts>-<id8>.{jsonl,json}`
//! where `<project>/.project_root` holds the absolute project cwd (older stores
//! use a 64-hex projectHash dir with no `.project_root`; cwd is then unknown).
//!
//! Two formats:
//! - `.jsonl` (0.42): line 1 is metadata `{sessionId, projectHash, startTime, lastUpdated, kind}`;
//!   later lines are message records `{id, timestamp, type, content, ...}` (the same id may be
//!   re-appended when updated: last write wins), `{"$set": {...}}` metadata updates, and
//!   `{"$rewindTo": "<message id>"}` (drops that message and everything after it).
//!   `Event.src` = 1-based line number of the record's last write.
//! - `.json` (legacy, whole-file): `{sessionId, ..., messages: [...]}`.
//!   `Event.src` = message index + 1; `ReadStats.lines` counts messages.

use crate::parse::classify;
use rhand_core::*;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};

pub struct GeminiSessions {
    root: PathBuf,
}

impl GeminiSessions {
    /// `root` is the directory holding per-project dirs (normally `~/.gemini/tmp`).
    pub fn new(root: impl Into<PathBuf>) -> Self {
        GeminiSessions { root: root.into() }
    }

    /// `$GEMINI_CLI_HOME/.gemini/tmp` when `GEMINI_CLI_HOME` is set (the variable replaces
    /// the home dir, ISO §1), else `~/.gemini/tmp`.
    pub fn default_root() -> Option<PathBuf> {
        Self::root_for(
            std::env::var_os("GEMINI_CLI_HOME").map(PathBuf::from),
            dirs::home_dir(),
        )
    }

    /// Pure form of [`Self::default_root`]; an empty `GEMINI_CLI_HOME` counts as unset.
    pub fn root_for(gemini_cli_home: Option<PathBuf>, home: Option<PathBuf>) -> Option<PathBuf> {
        gemini_cli_home
            .filter(|p| !p.as_os_str().is_empty())
            .or(home)
            .map(|h| h.join(".gemini").join("tmp"))
    }

    fn session_files(&self) -> Vec<(PathBuf, Option<String>)> {
        let mut out = Vec::new();
        let Ok(projects) = fs::read_dir(&self.root) else {
            return out;
        };
        for p in projects.flatten() {
            let dir = p.path();
            let chats = dir.join("chats");
            let Ok(files) = fs::read_dir(&chats) else {
                continue;
            };
            let cwd = fs::read_to_string(dir.join(".project_root"))
                .ok()
                .map(|s| s.trim().to_string());
            for f in files.flatten() {
                let path = f.path();
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if name.starts_with("session-")
                    && (name.ends_with(".jsonl") || name.ends_with(".json"))
                {
                    out.push((path, cwd.clone()));
                }
            }
        }
        out
    }
}

struct Loaded {
    meta: serde_json::Map<String, Value>,
    /// (src, message record) in conversation order, after updates/rewinds.
    messages: Vec<(u64, Value)>,
    stats: ReadStats,
    /// Lines whose record type we do not understand: (src, native_type).
    unknown: Vec<(u64, String)>,
}

fn load(path: &Path) -> Result<Loaded, RhandError> {
    let text = fs::read_to_string(path)?;
    let mut l = Loaded {
        meta: Default::default(),
        messages: Vec::new(),
        stats: ReadStats::default(),
        unknown: Vec::new(),
    };
    if path.extension().and_then(|e| e.to_str()) == Some("json") {
        let v: Value = serde_json::from_str(&text).map_err(|e| {
            RhandError::Parse(format!(
                "{}: not a gemini session JSON file: {e}",
                path.display()
            ))
        })?;
        let Value::Object(mut obj) = v else {
            return Err(RhandError::Parse(format!(
                "{}: expected a JSON object",
                path.display()
            )));
        };
        let msgs = match obj.remove("messages") {
            Some(Value::Array(a)) => a,
            _ => Vec::new(),
        };
        l.meta = obj;
        for (i, m) in msgs.into_iter().enumerate() {
            l.stats.lines += 1;
            l.stats.parsed += 1;
            l.messages.push((i as u64 + 1, m));
        }
        return Ok(l);
    }
    for (i, raw) in text.lines().enumerate() {
        let src = i as u64 + 1;
        if raw.trim().is_empty() {
            continue;
        }
        l.stats.lines += 1;
        let Ok(Value::Object(rec)) = serde_json::from_str::<Value>(raw) else {
            l.stats.malformed += 1;
            continue;
        };
        if let Some(Value::Object(set)) = rec.get("$set") {
            l.meta.extend(set.clone());
            l.stats.parsed += 1;
        } else if let Some(target) = rec.get("$rewindTo").and_then(Value::as_str) {
            if let Some(pos) = l
                .messages
                .iter()
                .position(|(_, m)| m.get("id").and_then(Value::as_str) == Some(target))
            {
                l.messages.truncate(pos);
            }
            l.stats.parsed += 1;
        } else if let (Some(id), Some(_)) = (rec.get("id").and_then(Value::as_str), rec.get("type"))
        {
            let id = id.to_string();
            let v = Value::Object(rec);
            match l
                .messages
                .iter_mut()
                .find(|(_, m)| m.get("id").and_then(Value::as_str) == Some(id.as_str()))
            {
                Some(slot) => *slot = (src, v),
                None => l.messages.push((src, v)),
            }
            l.stats.parsed += 1;
        } else if rec.contains_key("sessionId") {
            l.meta.extend(rec);
            l.stats.parsed += 1;
        } else {
            let key = rec.keys().next().cloned().unwrap_or_default();
            l.unknown.push((src, format!("record/{key}")));
            l.stats.unknown += 1;
        }
    }
    Ok(l)
}

fn content_text(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

fn first_user_text(messages: &[(u64, Value)]) -> Option<String> {
    messages
        .iter()
        .find(|(_, m)| m.get("type").and_then(Value::as_str) == Some("user"))
        .map(|(_, m)| content_text(m.get("content")))
        .filter(|t| !t.is_empty())
        .map(|t| t.chars().take(80).collect())
}

fn meta_str(meta: &serde_json::Map<String, Value>, k: &str) -> Option<String> {
    meta.get(k).and_then(Value::as_str).map(String::from)
}

fn session_ref(path: &Path, cwd: Option<String>, l: &Loaded) -> Option<SessionRef> {
    Some(SessionRef {
        harness: "gemini".into(),
        native_session_id: meta_str(&l.meta, "sessionId")?,
        path: path.to_path_buf(),
        cwd,
        started_at: meta_str(&l.meta, "startTime"),
        updated_at: meta_str(&l.meta, "lastUpdated"),
        title: first_user_text(&l.messages),
    })
}

fn cwd_for(path: &Path) -> Option<String> {
    let project = path.parent()?.parent()?;
    fs::read_to_string(project.join(".project_root"))
        .ok()
        .map(|s| s.trim().to_string())
}

fn u(v: &Value, k: &str) -> Option<u64> {
    v.get(k).and_then(Value::as_u64)
}

impl SessionReader for GeminiSessions {
    fn list(&self, filter: &SessionFilter) -> Result<Vec<SessionRef>, RhandError> {
        let want_cwd = filter
            .cwd
            .as_ref()
            .map(|p| p.to_string_lossy().trim_end_matches('/').to_string());
        let mut out = Vec::new();
        for (path, cwd) in self.session_files() {
            if let Some(w) = &want_cwd {
                if cwd.as_deref().map(|c| c.trim_end_matches('/')) != Some(w.as_str()) {
                    continue;
                }
            }
            // A corrupt file must not hide every other session.
            let Ok(l) = load(&path) else { continue };
            if let Some(r) = session_ref(&path, cwd, &l) {
                out.push(r);
            }
        }
        // RFC 3339 UTC strings sort lexically; fall back to startTime.
        out.sort_by(|a, b| {
            let ka = a.updated_at.as_ref().or(a.started_at.as_ref());
            let kb = b.updated_at.as_ref().or(b.started_at.as_ref());
            kb.cmp(&ka)
        });
        if filter.limit > 0 {
            out.truncate(filter.limit);
        }
        Ok(out)
    }

    fn read(&self, session: &SessionRef) -> Result<Transcript, RhandError> {
        let l = load(&session.path)?;
        let is_jsonl = session.path.extension().and_then(|e| e.to_str()) == Some("jsonl");
        let cwd = session.cwd.clone().or_else(|| cwd_for(&session.path));
        let mut fresh =
            session_ref(&session.path, cwd.clone(), &l).unwrap_or_else(|| session.clone());
        if fresh.cwd.is_none() {
            fresh.cwd = cwd.clone();
        }

        let mut ev: Vec<(Option<String>, Option<u64>, EventKind)> = Vec::new();
        let first_model = l
            .messages
            .iter()
            .find_map(|(_, m)| m.get("model").and_then(Value::as_str))
            .map(String::from);
        ev.push((
            meta_str(&l.meta, "startTime"),
            is_jsonl.then_some(1),
            EventKind::SessionStarted {
                native_session_id: meta_str(&l.meta, "sessionId"),
                model: first_model,
                cwd,
            },
        ));

        let mut unknown = l.unknown.clone();
        for (src, m) in &l.messages {
            let ts = m.get("timestamp").and_then(Value::as_str).map(String::from);
            let at = |k: EventKind| (ts.clone(), Some(*src), k);
            let text = content_text(m.get("content"));
            match m.get("type").and_then(Value::as_str).unwrap_or("") {
                "user" => ev.push(at(EventKind::UserMessage { text })),
                "gemini" => {
                    for t in m
                        .get("thoughts")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                    {
                        let subj = t.get("subject").and_then(Value::as_str).unwrap_or("");
                        let desc = t.get("description").and_then(Value::as_str).unwrap_or("");
                        let text = if subj.is_empty() {
                            desc.to_string()
                        } else {
                            format!("{subj}: {desc}")
                        };
                        ev.push(at(EventKind::Thinking { text }));
                    }
                    if !text.is_empty() {
                        ev.push(at(EventKind::AssistantText { text }));
                    }
                    for tc in m
                        .get("toolCalls")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                    {
                        let call_id = tc.get("id").and_then(Value::as_str).map(String::from);
                        ev.push(at(EventKind::ToolCall {
                            call_id: call_id.clone(),
                            name: tc
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("?")
                                .to_string(),
                            input: tc.get("args").cloned().unwrap_or(Value::Null),
                        }));
                        if tc.get("result").is_some() || tc.get("resultDisplay").is_some() {
                            let output = match tc.get("resultDisplay") {
                                Some(Value::String(s)) => s.clone(),
                                Some(other) => other.to_string(),
                                None => tc.get("result").map(|r| r.to_string()).unwrap_or_default(),
                            };
                            let is_error = tc
                                .get("status")
                                .and_then(Value::as_str)
                                .is_some_and(|s| s != "success");
                            ev.push(at(EventKind::ToolResult {
                                call_id,
                                output,
                                is_error,
                            }));
                        }
                    }
                    if let Some(t) = m.get("tokens") {
                        let usage = Usage {
                            // tokens.input is the full prompt (incl. cached) in the chat store.
                            input_tokens: u(t, "input")
                                .map(|i| i.saturating_sub(u(t, "cached").unwrap_or(0))),
                            output_tokens: u(t, "output"),
                            cache_read_tokens: u(t, "cached"),
                            reasoning_tokens: u(t, "thoughts"),
                            ..Default::default()
                        };
                        ev.push(at(EventKind::Usage { usage, delta: true }));
                    }
                }
                "info" | "warning" => ev.push(at(EventKind::Notice { text })),
                "error" => ev.push(at(EventKind::Error {
                    failure: classify(&text, None, "stream"),
                })),
                other => unknown.push((*src, format!("message/{other}"))),
            }
        }
        for (src, native_type) in unknown {
            ev.push((None, Some(src), EventKind::Unknown { native_type }));
        }
        ev.sort_by_key(|(_, src, _)| src.unwrap_or(0));

        let mut stats = l.stats.clone();
        // Unknown message types were counted as parsed records; reclassify them.
        let unknown_msgs = ev.iter().filter(|(_, _, k)| matches!(k, EventKind::Unknown { native_type } if native_type.starts_with("message/"))).count() as u64;
        stats.parsed -= unknown_msgs;
        stats.unknown += unknown_msgs;

        let events = ev
            .into_iter()
            .enumerate()
            .map(|(i, (ts, src, kind))| Event {
                seq: i as u64 + 1,
                ts,
                src,
                kind,
            })
            .collect();
        Ok(Transcript {
            session: fresh,
            events,
            stats,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_chat(tmp_root: &Path, session_id: &str) {
        let chats = tmp_root.join("proj").join("chats");
        fs::create_dir_all(&chats).unwrap();
        let meta = format!(
            r#"{{"sessionId":"{session_id}","projectHash":"p","startTime":"2026-10-22T05:00:00.000Z","lastUpdated":"2026-10-22T05:00:01.000Z","kind":"main"}}"#
        );
        let msg = r#"{"id":"m1","timestamp":"2026-10-22T05:00:00.500Z","type":"user","content":[{"text":"hi"}]}"#;
        fs::write(
            chats.join("session-2026-10-22T05-00-aaaaaaaa.jsonl"),
            format!("{meta}\n{msg}\n"),
        )
        .unwrap();
    }

    fn ids(root: PathBuf) -> Vec<String> {
        GeminiSessions::new(root)
            .list(&SessionFilter::default())
            .unwrap()
            .into_iter()
            .map(|s| s.native_session_id)
            .collect()
    }

    #[test]
    fn gemini_cli_home_replaces_the_home_dir() {
        let t = tempfile::tempdir().unwrap();
        let (cli_home, home) = (t.path().join("cli"), t.path().join("home"));
        write_chat(&cli_home.join(".gemini/tmp"), "from-cli-home");
        write_chat(&home.join(".gemini/tmp"), "from-home");
        let root = |g: Option<&Path>| {
            GeminiSessions::root_for(g.map(Path::to_path_buf), Some(home.clone())).unwrap()
        };
        assert_eq!(ids(root(Some(&cli_home))), ["from-cli-home"]);
        assert_eq!(ids(root(None)), ["from-home"]);
        assert_eq!(
            ids(root(Some(Path::new("")))),
            ["from-home"],
            "empty counts as unset"
        );
    }
}
