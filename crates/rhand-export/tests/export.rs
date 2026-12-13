use rhand_claude::ClaudeSessions;
use rhand_codex::sessions::read_rollout;
use rhand_core::*;
use rhand_export::{to_markdown, to_uas_jsonl};
use serde_json::{json, Value};
use std::path::PathBuf;

fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures")
}

fn claude(name: &str) -> Transcript {
    let dir = fixtures().join("claude/sessions");
    let r = ClaudeSessions::new(&dir);
    let s = r.session_ref(&dir.join(name)).expect("session_ref");
    r.read(&s).expect("read")
}

fn codex() -> Transcript {
    let path = fixtures().join("codex/sessions/rollout-sanitized.jsonl");
    let s = SessionRef {
        harness: "codex".into(),
        native_session_id: "fixture".into(),
        path: path.clone(),
        cwd: None,
        started_at: None,
        updated_at: None,
        title: None,
    };
    read_rollout(&path, s).expect("read_rollout")
}

fn uas(t: &Transcript) -> Vec<Value> {
    let out = to_uas_jsonl(t);
    assert!(out.ends_with('\n'), "UAS requires a trailing LF");
    out.lines()
        .map(|l| serde_json::from_str(l).expect("each line is one JSON object"))
        .collect()
}

fn of_type<'a>(v: &'a [Value], ty: &str) -> Vec<&'a Value> {
    v.iter().filter(|r| r["type"] == ty).collect()
}

// ---- real fixtures: markdown -------------------------------------------------

#[test]
fn claude_tool_session_markdown() {
    let md = to_markdown(&claude("tool-use-session.jsonl"));
    assert!(md.starts_with("# Session: Run the shell command"));
    assert!(md.contains("- **Harness:** claude"));
    assert!(md.contains("13 lines = 12 parsed + 1 unknown + 0 malformed"));
    // unknown records collapse into one trailing line
    assert!(md
        .trim_end()
        .ends_with("_1 unrecognized native records (types: future-record-type)_"));
    assert!(!md.contains("unmapped native record"));
    assert!(md.contains("**Tool call** `Bash`"));
    assert!(md.contains(r#"{"command":"echo agx-tool","description":"Print agx-tool string"}"#));
    assert!(md.contains("↳ **Tool result**"));
    // result sits directly under its call
    assert!(md.find("**Tool call**").unwrap() < md.find("↳ **Tool result**").unwrap());
    assert!(
        md.contains("<sub>L6</sub>") && md.contains("<sub>L7</sub>"),
        "native line refs"
    );
    assert!(md.contains("## Usage"));
    // assistant text containing a code fence survives
    assert!(md.contains("The command printed:"));
}

#[test]
fn claude_error_session_markdown() {
    let md = to_markdown(&claude("api-error-session.jsonl"));
    assert!(md.contains("> **Error** `ModelUnavailable`"));
    assert!(md.contains("agx-no-such-model-xyz"));
}

#[test]
fn codex_session_markdown() {
    let md = to_markdown(&codex());
    assert!(md.contains("- **Harness:** codex"));
    assert!(md.contains("model `gpt-6-luna`"));
    assert!(md.contains("**Tool call** `exec`"));
    // string tool input is shown verbatim, not JSON-escaped
    assert!(md.contains("tools.exec_command({cmd:\"echo agx-tool\""));
    assert!(md.contains("Wall time 0.1 seconds"));
    assert!(md.contains("_turn completed"));
    assert!(md.contains("Latest cumulative snapshot: input 30923"));
}

// ---- real fixtures: UAS ------------------------------------------------------

#[test]
fn codex_session_uas() {
    let v = uas(&codex());
    assert_eq!(v[0]["type"], "session.init");
    assert_eq!(v[0]["data"]["sourceEngine"], "codex");
    assert_eq!(v[0]["data"]["model"], "gpt-6-luna");
    let start = of_type(&v, "tool.execution_start");
    let done = of_type(&v, "tool.execution_complete");
    assert_eq!((start.len(), done.len()), (1, 1));
    assert_eq!(start[0]["data"]["toolName"], "exec");
    // result inherits the tool name through the call id
    assert_eq!(done[0]["data"]["toolName"], "exec");
    assert_eq!(
        done[0]["data"]["toolCallId"],
        start[0]["data"]["toolCallId"]
    );
    assert!(
        done[0]["data"].get("success").is_none(),
        "success only when the source establishes it"
    );
    assert_eq!(
        of_type(&v, "assistant.message")[0]["data"]["content"],
        "agx-tool"
    );
    let res = of_type(&v, "session.result");
    assert_eq!(res.len(), 1);
    assert_eq!(res[0]["data"]["numTurns"], 1);
    assert_eq!(
        res[0]["data"]["usage"]["input_tokens"], 30923,
        "latest cumulative snapshot, not a sum"
    );
    assert!(
        res[0]["data"].get("status").is_none(),
        "no RunFinished => no status claim"
    );
    let stats = of_type(&v, "rhand.read_stats")[0];
    assert_eq!(stats["data"]["lines"], 23);
    // every mapped record keeps its native line ref
    assert_eq!(start[0]["rhand"]["src"], 14);
}

#[test]
fn claude_error_session_uas() {
    let v = uas(&claude("api-error-session.jsonl"));
    let e = of_type(&v, "session.error");
    assert_eq!(e.len(), 1);
    assert_eq!(e[0]["data"]["class"], "model_unavailable");
    assert_eq!(e[0]["data"]["nativeCode"], "model_not_found/404");
    assert_eq!(of_type(&v, "user.message").len(), 1);
}

#[test]
fn claude_unknown_records_survive_as_extension() {
    let v = uas(&claude("tool-use-session.jsonl"));
    let unk = of_type(&v, "rhand.unknown");
    assert_eq!(unk.len(), 1);
    assert_eq!(unk[0]["data"]["nativeType"], "future-record-type");
    // claude usage arrives as deltas: kept as extension, never summed into session.result
    assert!(!of_type(&v, "rhand.usage").is_empty());
    assert!(of_type(&v, "session.result").is_empty());
}

// ---- hand-built transcript: golden-ish markdown + UAS edge cases -----------------

fn ev(seq: u64, src: u64, kind: EventKind) -> Event {
    Event {
        seq,
        ts: Some(format!("2026-01-01T00:00:{seq:02}Z")),
        src: Some(src),
        kind,
    }
}

fn hand() -> Transcript {
    let long = "x".repeat(2500);
    Transcript {
        session: SessionRef {
            harness: "claude".into(),
            native_session_id: "sess-1".into(),
            path: "/tmp/s.jsonl".into(),
            cwd: Some("/work".into()),
            started_at: Some("2026-01-01T00:00:00Z".into()),
            updated_at: None,
            title: Some("hello".into()),
        },
        events: vec![
            ev(
                1,
                1,
                EventKind::UserMessage {
                    text: "do it".into(),
                },
            ),
            ev(2, 2, EventKind::Thinking { text: "hmm".into() }),
            ev(
                3,
                3,
                EventKind::ToolCall {
                    call_id: Some("a".into()),
                    name: "Read".into(),
                    input: json!({"p": 1}),
                },
            ),
            ev(
                4,
                4,
                EventKind::ToolCall {
                    call_id: Some("b".into()),
                    name: "Bash".into(),
                    input: json!({"c": "ls"}),
                },
            ),
            // results arrive out of order
            ev(
                5,
                5,
                EventKind::ToolResult {
                    call_id: Some("b".into()),
                    output: long,
                    is_error: false,
                },
            ),
            ev(
                6,
                6,
                EventKind::ToolResult {
                    call_id: Some("a".into()),
                    output: "has ``` fence".into(),
                    is_error: true,
                },
            ),
            ev(
                7,
                7,
                EventKind::Retry {
                    attempt: Some(2),
                    reason: "overloaded".into(),
                    delay_ms: Some(500),
                },
            ),
            ev(
                8,
                8,
                EventKind::Notice {
                    text: "heads up".into(),
                },
            ),
            ev(
                9,
                9,
                EventKind::AssistantText {
                    text: "done".into(),
                },
            ),
            ev(
                10,
                10,
                EventKind::Usage {
                    usage: Usage {
                        input_tokens: Some(10),
                        output_tokens: Some(2),
                        ..Default::default()
                    },
                    delta: false,
                },
            ),
            ev(
                11,
                11,
                EventKind::Usage {
                    usage: Usage {
                        input_tokens: Some(25),
                        output_tokens: Some(7),
                        ..Default::default()
                    },
                    delta: false,
                },
            ),
            ev(
                12,
                12,
                EventKind::RunFinished {
                    status: Status::Succeeded,
                },
            ),
        ],
        stats: ReadStats {
            lines: 12,
            parsed: 12,
            unknown: 0,
            malformed: 0,
        },
    }
}

#[test]
fn hand_built_markdown_golden() {
    let md = to_markdown(&hand());
    let expect_in_order = [
        "# Session: hello",
        "- **Source accounting:** 12 lines = 12 parsed + 0 unknown + 0 malformed",
        "### User · 2026-01-01T00:00:01Z <sub>L1</sub>",
        "<details><summary>Thinking <sub>L2</sub></summary>",
        "**Tool call** `Read` (`a`)",
        "↳ **Tool error** <sub>L6</sub>", // result a paired directly under call a
        "**Tool call** `Bash` (`b`)",
        "↳ **Tool result** <sub>L5</sub>",
        "truncated: showing 2000 of 2500 characters",
        "> **Retry** (attempt 2): overloaded (delay 500 ms) <sub>L7</sub>",
        "> **Notice:** heads up <sub>L8</sub>",
        "### Assistant · 2026-01-01T00:00:09Z <sub>L9</sub>",
        "_run finished · Succeeded <sub>L12</sub>_",
        "## Usage",
        "2 usage snapshot(s) recorded (0 delta).",
        "Latest cumulative snapshot: input 25 · output 7",
    ];
    let mut at = 0;
    for needle in expect_in_order {
        let pos = md[at..]
            .find(needle)
            .unwrap_or_else(|| panic!("missing or out of order: {needle}\n---\n{md}"));
        at += pos + needle.len();
    }
    // a result is rendered once, under its call
    assert_eq!(md.matches("↳ **Tool").count(), 2);
    // content containing ``` gets a longer fence
    assert!(md.contains("````text\nhas ``` fence\n````"));
    // not truncated to 2001 chars
    assert!(!md.contains(&"x".repeat(2001)));
}

#[test]
fn hand_built_uas() {
    let v = uas(&hand());
    let types: Vec<&str> = v.iter().map(|r| r["type"].as_str().unwrap()).collect();
    assert_eq!(
        types,
        [
            "session.init",
            "user.message",
            "assistant.reasoning",
            "tool.execution_start",
            "tool.execution_start",
            "tool.execution_complete",
            "tool.execution_complete",
            "rhand.retry",
            "session.info",
            "assistant.message",
            "rhand.usage",
            "rhand.usage",
            "rhand.run_finished",
            "session.result",
            "rhand.read_stats"
        ]
    );
    let done = of_type(&v, "tool.execution_complete");
    assert_eq!(done[0]["data"]["toolName"], "Bash");
    assert!(done[0]["data"].get("success").is_none());
    assert_eq!(done[1]["data"]["toolName"], "Read");
    assert_eq!(done[1]["data"]["success"], false);
    let res = of_type(&v, "session.result")[0];
    assert_eq!(res["data"]["status"], "success");
    assert_eq!(res["data"]["usage"]["input_tokens"], 25);
    assert_eq!(res["timestamp"], "2026-01-01T00:00:12Z");
    // type is the first key on every line
    assert!(to_uas_jsonl(&hand())
        .lines()
        .all(|l| l.starts_with("{\"type\":")));
}

#[test]
fn empty_transcript_still_valid() {
    let mut t = hand();
    t.events.clear();
    let v = uas(&t);
    assert_eq!(v[0]["type"], "session.init");
    assert_eq!(v[0]["data"]["sessionId"], "sess-1");
    assert!(to_markdown(&t).contains("# Session: hello"));
}
