//! SessionReader against the sanitized real rollout fixture and (read-only) the real store.

use rhand_codex::sessions::{read_rollout, CodexSessions};
use rhand_core::*;
use std::path::PathBuf;

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/codex/sessions/rollout-sanitized.jsonl")
}

fn placeholder_ref(path: PathBuf) -> SessionRef {
    SessionRef {
        harness: "codex".into(),
        native_session_id: "x".into(),
        path,
        cwd: None,
        started_at: None,
        updated_at: None,
        title: None,
    }
}

#[test]
fn sanitized_rollout_maps_to_events() {
    let t = read_rollout(&fixture(), placeholder_ref(fixture())).unwrap();
    assert_eq!(t.stats.malformed, 0);
    assert_eq!(
        t.stats.unknown,
        0,
        "{:?}",
        t.events
            .iter()
            .filter(|e| matches!(e.kind, EventKind::Unknown { .. }))
            .collect::<Vec<_>>()
    );
    assert_eq!(t.stats.lines, t.stats.parsed);
    match &t.events[0].kind {
        EventKind::SessionStarted {
            native_session_id,
            model,
            cwd,
        } => {
            assert_eq!(
                native_session_id.as_deref(),
                Some("01a161f5-9010-7622-80f6-61191fad8ba2")
            );
            assert_eq!(model.as_deref(), Some("gpt-6-luna"));
            assert_eq!(cwd.as_deref(), Some("/tmp/rhand-fixture"));
        }
        k => panic!("first event {k:?}"),
    }
    assert_eq!(t.events[0].src, Some(1));
    let kinds: Vec<&EventKind> = t.events.iter().map(|e| &e.kind).collect();
    assert!(kinds
        .iter()
        .any(|k| matches!(k, EventKind::UserMessage { text } if text.contains("echo agx-tool"))));
    assert!(kinds
        .iter()
        .any(|k| matches!(k, EventKind::ToolCall { name, .. } if name == "exec")));
    assert!(kinds
        .iter()
        .any(|k| matches!(k, EventKind::ToolResult { output, .. } if output.contains("agx-tool"))));
    assert!(kinds
        .iter()
        .any(|k| matches!(k, EventKind::AssistantText { text } if text == "agx-tool")));
    assert!(matches!(kinds.last().unwrap(), EventKind::TurnCompleted {}));
    // Final cumulative usage matches the live turn.completed of the same run.
    let last_usage = kinds
        .iter()
        .rev()
        .find_map(|k| match k {
            EventKind::Usage { usage, .. } => Some(usage.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(last_usage.input_tokens, Some(61515 - 30592));
    assert_eq!(last_usage.cache_read_tokens, Some(30592));
    assert_eq!(last_usage.output_tokens, Some(43));
    // src is the native line number, monotonic.
    assert!(t.events.windows(2).all(|w| w[0].src <= w[1].src));
}

#[test]
fn list_and_find_in_a_store_layout() {
    let d = tempfile::tempdir().unwrap();
    let day = d.path().join("2026/10/21");
    std::fs::create_dir_all(&day).unwrap();
    std::fs::copy(
        fixture(),
        day.join("rollout-2026-10-21T21-54-05-01a161f5-9010-7622-80f6-61191fad8ba2.jsonl"),
    )
    .unwrap();
    let r = CodexSessions::new(d.path().into());
    let all = r.list(&SessionFilter::default()).unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].cwd.as_deref(), Some("/tmp/rhand-fixture"));
    assert!(
        all[0]
            .title
            .as_deref()
            .unwrap()
            .starts_with("Run the shell command"),
        "{:?}",
        all[0].title
    );
    assert!(r
        .list(&SessionFilter {
            cwd: Some("/elsewhere".into()),
            limit: 0
        })
        .unwrap()
        .is_empty());
    assert_eq!(
        r.find("01a161f5-90").unwrap().unwrap().native_session_id,
        "01a161f5-9010-7622-80f6-61191fad8ba2"
    );
    assert!(r.find("ffff").unwrap().is_none());
}

fn require_live(row: &str) {
    assert!(
        std::env::var("RHAND_LIVE").as_deref() == Ok("1"),
        "{row} is a live test: run with RHAND_LIVE=1 cargo test --workspace -- --ignored {row}. paid_ spends real model calls; free_ needs real CLIs/native stores."
    );
}

/// Opt-in read-only smoke over the real ~/.codex store; missing prerequisites fail.
#[test]
#[ignore = "live: RHAND_LIVE=1 + real CLIs; see crates/rhand-cli/tests/e2e_live.rs header"]
fn free_codex_real_store_newest_sessions_parse() {
    require_live("free_codex_real_store_newest_sessions_parse");
    let root = dirs::home_dir()
        .expect("set HOME for the Codex native store")
        .join(".codex/sessions");
    assert!(
        root.is_dir(),
        "missing native store {}; install/authenticate codex and run a session",
        root.display()
    );
    let r = CodexSessions::new(root);
    let list = r
        .list(&SessionFilter {
            cwd: None,
            limit: 5,
        })
        .unwrap();
    assert!(
        !list.is_empty(),
        "no Codex sessions: run codex once to populate ~/.codex/sessions"
    );
    assert!(
        list.windows(2).all(|w| w[0].path >= w[1].path),
        "newest first"
    );
    for s in &list {
        let t = r.read(s).unwrap();
        assert_eq!(
            t.stats.lines,
            t.stats.parsed + t.stats.unknown + t.stats.malformed
        );
        assert_eq!(t.stats.malformed, 0, "{}", s.path.display());
        eprintln!(
            "{} lines={} unknown={}",
            s.native_session_id, t.stats.lines, t.stats.unknown
        );
    }
}
