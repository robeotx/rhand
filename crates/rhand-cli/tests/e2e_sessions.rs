//! E2E: `rhand sessions show <path> -H claude` on a sanitized real claude
//! session JSONL (~/.claude/projects/<key>/<uuid>.jsonl shape, claude 2.1.308).
//! Contract: docs/ARCHITECTURE.md §5 (`rhand sessions show`), rhand-core Transcript.

mod common;

const FIXTURE: &str = "claude/sessions/tool-use-session.jsonl";
const PROMPT: &str = "Run the shell command: echo agx-tool   and then report its output.\n";

fn line_count(path: &str) -> u64 {
    std::fs::read_to_string(path).unwrap().lines().count() as u64
}

#[test]
fn sessions_show_text_contains_prompt_and_reply() {
    let env = common::TestEnv::new();
    let path = common::fixture(FIXTURE);
    let out = env
        .rhand_bare()
        .args(["sessions", "show", &path, "-H", "claude"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "sessions show failed: {}\n{}",
        stdout,
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        stdout.contains(PROMPT.trim_end()),
        "transcript lacks the user prompt:\n{stdout}"
    );
    assert!(
        stdout.contains("The command printed:"),
        "transcript lacks the assistant reply:\n{stdout}"
    );
}

#[test]
fn sessions_show_json_accounts_for_every_line() {
    let env = common::TestEnv::new();
    let path = common::fixture(FIXTURE);
    let out = env
        .rhand_bare()
        .args(["sessions", "show", &path, "-H", "claude", "--json"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let t: rhand_core::Transcript = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "not a Transcript ({e}): {}",
            String::from_utf8_lossy(&out.stdout)
        )
    });
    let n = line_count(&path);
    assert_eq!(
        t.stats.lines, n,
        "stats.lines must equal the file's line count"
    );
    assert_eq!(
        t.stats.parsed + t.stats.unknown + t.stats.malformed,
        n,
        "every line accounted for: {:?}",
        t.stats
    );
    assert_eq!(t.stats.malformed, 0);
    assert_eq!(t.session.harness, "claude");
    assert_eq!(
        t.session.native_session_id,
        "23064a44-d027-416e-8e36-1439fc701840"
    );

    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let events = v["events"].as_array().unwrap();
    let user = events
        .iter()
        .find(|e| e["type"] == "user_message")
        .expect("a user_message event");
    assert_eq!(user["text"], PROMPT);
    assert_eq!(user["src"], 4, "user_message points at native line 4");
    let asst = events
        .iter()
        .find(|e| e["type"] == "assistant_text")
        .expect("an assistant_text event");
    assert_eq!(asst["text"], "The command printed:\n\n```\nagx-tool\n```");
    assert_eq!(asst["src"], 10);
}

#[test]
fn sessions_show_missing_path_fails_loud() {
    let env = common::TestEnv::new();
    let out = env
        .rhand_bare()
        .args([
            "sessions",
            "show",
            "/nonexistent/rhand-e2e/none.jsonl",
            "-H",
            "claude",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success(), "missing session file must fail");
    assert!(
        !out.stderr.is_empty(),
        "failure must explain itself on stderr"
    );
}
