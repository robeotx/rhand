//! an ambiguous session-id prefix lists every full candidate id, one per line.

use rhand_codex::sessions::CodexSessions;
use rhand_core::SessionReader;

#[test]
fn ambiguous_prefix_lists_full_ids_one_per_line() {
    let dir = tempfile::tempdir().unwrap();
    let day = dir.path().join("2026/10/22");
    std::fs::create_dir_all(&day).unwrap();
    let ids = [
        "01a162fa-6f5e-7090-a037-3be9c286d28c",
        "01a162fa-aaaa-7090-a037-3be9c286d28d",
        "01a162fa-bbbb-7090-a037-3be9c286d28e",
        "01a162fa-cccc-7090-a037-3be9c286d28f",
    ];
    for id in ids {
        let meta = format!(
            r#"{{"type":"session_meta","payload":{{"id":"{id}","cwd":"/x","timestamp":"2026-10-22T10:00:00Z"}}}}"#
        );
        std::fs::write(
            day.join(format!("rollout-2026-10-22T03-00-00-{id}.jsonl")),
            meta,
        )
        .unwrap();
    }
    let err = CodexSessions::new(dir.path().to_path_buf())
        .find("01a162fa")
        .unwrap_err()
        .to_string();
    for id in ids {
        assert!(
            err.lines().any(|l| l.trim() == id),
            "full id {id} on its own line in:\n{err}"
        );
    }
}
