//! Existing-only guard for `exec --session-id`, which otherwise creates a missing session.
use crate::{child_env_var, is_uuid};
use rhand_core::{Failure, FailureClass, RunRequest};
use serde_json::Value;
use std::fs::File;
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};

fn session_root(req: &RunRequest) -> io::Result<Option<PathBuf>> {
    let data = child_env_var(Some(req), "XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            child_env_var(Some(req), "HOME").map(|home| PathBuf::from(home).join(".local/share"))
        });
    let Some(data) = data else { return Ok(None) };
    let root = data.join("muse/sessions");
    if root.is_absolute() {
        return Ok(Some(root));
    }
    let cwd = match &req.cwd {
        Some(cwd) if cwd.is_absolute() => cwd.clone(),
        Some(cwd) => std::env::current_dir()?.join(cwd),
        None => std::env::current_dir()?,
    };
    Ok(Some(cwd.join(root)))
}

fn has_retained_turn(path: &Path, id: &str) -> io::Result<bool> {
    let file = File::open(path)?;
    for line in BufReader::new(file).lines() {
        let record: Value = serde_json::from_str(&line?).map_err(io::Error::other)?;
        // 1.4.14 persists prior turn input here; permission frames/metadata alone are no history.
        if record.pointer("/stream/kind").and_then(Value::as_str) == Some("session")
            && record
                .pointer("/stream/id")
                .and_then(Value::as_str)
                .is_some_and(|found| found.eq_ignore_ascii_case(id))
            && record.get("payload_type").and_then(Value::as_str) == Some("runtime.session")
            && record
                .pointer("/payload/event/kind")
                .and_then(Value::as_str)
                == Some("started")
            && record
                .pointer("/payload/event/prompt")
                .and_then(Value::as_str)
                .is_some()
        {
            return Ok(true);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        format!(
            "{} has no supported retained turn with the requested identity",
            path.display()
        ),
    ))
}

fn find_retained_turn(root: &Path, id: &str, date_levels: u8) -> io::Result<bool> {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if date_levels == 3 && error.kind() == io::ErrorKind::NotFound => {
            return Ok(false)
        }
        Err(error) => return Err(error),
    };
    let mut orphaned_view = false;
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let is_directory = entry.file_type()?.is_dir();
        // 1.4.14 also stores MSP projections here; a projection alone cannot verify history.
        if date_levels == 3 && is_directory && name == ".msp-view-g6" {
            orphaned_view = entry.path().join(id.to_ascii_lowercase()).try_exists()?;
            continue;
        }
        // Other hidden root entries are Muse bookkeeping (locks, crash markers, older views),
        // never history; rejecting them made resume depend on directory iteration order.
        if date_levels == 3 && name.starts_with('.') {
            continue;
        }
        let expected_width = if date_levels == 3 { 4 } else { 2 };
        let recognized_name = if date_levels > 0 {
            name.len() == expected_width && name.bytes().all(|byte| byte.is_ascii_digit())
        } else {
            is_uuid(&name)
        };
        if !is_directory || !recognized_name {
            return Err(io::Error::new(io::ErrorKind::InvalidData,
                format!("unrecognized retained-store layout at {} (expected YYYY/MM/DD/<uuid>/session.jsonl)", entry.path().display())));
        }
        if date_levels > 0 {
            if find_retained_turn(&entry.path(), id, date_levels - 1)? {
                return Ok(true);
            }
        } else if name.eq_ignore_ascii_case(id) {
            return has_retained_turn(&entry.path().join("session.jsonl"), id);
        }
    }
    if orphaned_view {
        return Err(io::Error::new(io::ErrorKind::InvalidData,
            "an MSP retained view exists for this identity but no supported dated journal could be verified"));
    }
    Ok(false)
}

fn resume_failure(id: &str, store: &str, code: &str, reason: &str) -> Failure {
    let mut failure = Failure::new(
        FailureClass::InvalidRequest,
        format!("Muse --resume {id}: {reason}; checked store {store} using the retained layout verified on Muse Code 1.4.14-R7309.1. No native process was launched. Use a native_session_id from a previous rhand result with its original XDG_DATA_HOME/HOME and cwd, or omit --resume to start a new session."),
        "adapter",
    );
    failure.native_code = Some(code.into());
    failure
}

pub(crate) fn preflight(req: &RunRequest) -> Result<(), Failure> {
    let Some(id) = &req.resume else {
        return Ok(());
    };
    let root = match session_root(req) {
        Ok(Some(root)) => root,
        Ok(None) => {
            return Err(resume_failure(
                id,
                "<unresolved>",
                "session_unverifiable",
                "neither effective XDG_DATA_HOME nor HOME identifies a retained session store",
            ))
        }
        Err(error) => {
            return Err(resume_failure(
                id,
                "<unresolved>",
                "session_unverifiable",
                &error.to_string(),
            ))
        }
    };
    let store = root.display().to_string();
    match find_retained_turn(&root, id, 3) {
        Ok(true) => Ok(()),
        Ok(false) => Err(resume_failure(
            id,
            &store,
            "session_not_found",
            "no session with that identity in the supported retained-store layout",
        )),
        Err(error) => Err(resume_failure(
            id,
            &store,
            "session_unverifiable",
            &error.to_string(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rhand_core::Route;

    const ID: &str = "11111111-2222-4333-8444-555555555555";

    fn request(data: &Path) -> RunRequest {
        RunRequest {
            resume: Some(ID.into()),
            env: [("XDG_DATA_HOME".into(), data.to_string_lossy().into_owned())].into(),
            ..Default::default()
        }
    }

    #[test]
    fn fresh_runs_do_not_require_a_session_store() {
        let mut req = request(Path::new("/not/a/session/store"));
        req.resume = None;
        assert!(preflight(&req).is_ok());
    }

    #[test]
    fn unknown_store_layout_is_unverifiable_not_absent() {
        let temp = tempfile::tempdir().unwrap();
        let store = temp.path().join("muse/sessions");
        std::fs::create_dir_all(store.join(ID)).unwrap();
        std::fs::write(
            store.join(ID).join("session.jsonl"),
            "retained bytes in an unknown layout",
        )
        .unwrap();
        let failure = preflight(&request(temp.path())).unwrap_err();
        assert_eq!(failure.class, FailureClass::InvalidRequest);
        assert_eq!(failure.native_code.as_deref(), Some("session_unverifiable"));
        assert!(failure.message.contains("1.4.14"));
        assert!(failure.message.contains(store.to_str().unwrap()));

        let view_data = temp.path().join("only-view");
        std::fs::create_dir_all(view_data.join("muse/sessions/.msp-view-g6").join(ID)).unwrap();
        let failure = preflight(&request(&view_data)).unwrap_err();
        assert_eq!(failure.native_code.as_deref(), Some("session_unverifiable"));
        assert!(failure.message.contains("no supported dated journal"));
    }

    #[test]
    fn hidden_root_bookkeeping_is_not_an_unknown_layout() {
        // The real 1.4.14 store root on this host (2026-10-28) holds these beside the dated tree.
        let temp = tempfile::tempdir().unwrap();
        let store = temp.path().join("muse/sessions");
        std::fs::create_dir_all(store.join(".msp-view-g6")).unwrap();
        std::fs::create_dir_all(store.join(".msp-view-v1")).unwrap();
        std::fs::write(store.join(".msp-maintenance-owner.lock"), "").unwrap();
        std::fs::write(store.join(".prior-crash-telemetry-markers-v1"), "").unwrap();
        let req = request(temp.path());
        assert_eq!(
            preflight(&req).unwrap_err().native_code.as_deref(),
            Some("session_not_found")
        );
        let log = store.join(format!("2026/10/28/{ID}/session.jsonl"));
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        std::fs::write(&log, serde_json::json!({"stream":{"kind":"session","id":ID},"payload_type":"runtime.session","payload":{"event":{"kind":"started","prompt":"old"}}}).to_string()).unwrap();
        assert!(preflight(&req).is_ok());
        // Visible unknown entries still fail loud.
        std::fs::write(store.join("stray.txt"), "").unwrap();
        std::fs::remove_file(&log).unwrap();
        assert_eq!(
            preflight(&req).unwrap_err().native_code.as_deref(),
            Some("session_unverifiable")
        );
    }

    #[test]
    fn directory_names_and_unverifiable_logs_are_not_history() {
        let temp = tempfile::tempdir().unwrap();
        let req = request(temp.path());
        let log = temp
            .path()
            .join(format!("muse/sessions/2026/10/27/{ID}/session.jsonl"));
        let failure = preflight(&req).unwrap_err();
        assert_eq!(failure.class, FailureClass::InvalidRequest);
        assert_eq!(failure.native_code.as_deref(), Some("session_not_found"));
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        assert!(preflight(&req).is_err());
        for contents in [
            String::new(),
            "not JSON".into(),
            serde_json::json!({"stream":{"kind":"session","id":ID},"payload_type":"session.started"}).to_string(),
            serde_json::json!({"stream":{"kind":"session","id":"wrong-id"},"payload_type":"runtime.session","payload":{"event":{"kind":"started","prompt":"old"}}}).to_string(),
        ] {
            std::fs::write(&log, contents).unwrap();
            assert_eq!(preflight(&req).unwrap_err().native_code.as_deref(), Some("session_unverifiable"));
        }
        // Reduced from the real 1.4.14 echo journal's retained turn-start record.
        std::fs::write(&log, serde_json::json!({"stream":{"kind":"session","id":ID},"payload_type":"runtime.session","payload":{"event":{"kind":"started","prompt":"old"}}}).to_string()).unwrap();
        assert!(preflight(&req).is_ok());
    }

    #[test]
    fn relative_store_paths_resolve_from_child_cwd() {
        let temp = tempfile::tempdir().unwrap();
        let child = temp.path().join("child");
        let mut req = request(Path::new("data"));
        req.cwd = Some(child.clone());
        assert_eq!(
            session_root(&req).unwrap(),
            Some(child.join("data/muse/sessions"))
        );
        req.env.insert("XDG_DATA_HOME".into(), String::new());
        req.env.insert("HOME".into(), "relative-home".into());
        assert_eq!(
            session_root(&req).unwrap(),
            Some(child.join("relative-home/.local/share/muse/sessions"))
        );
        req.env.insert("XDG_DATA_HOME".into(), "data".into());
        req.cwd = Some("child".into());
        assert_eq!(
            session_root(&req).unwrap(),
            Some(
                std::env::current_dir()
                    .unwrap()
                    .join("child/data/muse/sessions")
            )
        );
    }

    #[test]
    fn session_root_follows_request_route_and_home_namespace() {
        let temp = tempfile::tempdir().unwrap();
        let mut req = request(&temp.path().join("request"));
        req.env.insert(
            "HOME".into(),
            temp.path().join("home").to_string_lossy().into_owned(),
        );
        req.route = Some(Route {
            env_set: [(
                "XDG_DATA_HOME".into(),
                temp.path().join("route").to_string_lossy().into_owned(),
            )]
            .into(),
            ..Default::default()
        });
        assert_eq!(
            session_root(&req).unwrap(),
            Some(temp.path().join("request/muse/sessions"))
        );
        req.env.remove("XDG_DATA_HOME");
        assert_eq!(
            session_root(&req).unwrap(),
            Some(temp.path().join("route/muse/sessions"))
        );
        req.route.as_mut().unwrap().env_set.clear();
        req.route
            .as_mut()
            .unwrap()
            .env_unset
            .push("XDG_DATA_HOME".into());
        assert_eq!(
            session_root(&req).unwrap(),
            Some(temp.path().join("home/.local/share/muse/sessions"))
        );
        req.env.insert("HOME".into(), String::new());
        assert_eq!(session_root(&req).unwrap(), None);
        assert!(preflight(&req).is_err());
    }
}
