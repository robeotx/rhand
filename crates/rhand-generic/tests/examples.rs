//! Every `examples/harnesses/*.toml` must stay loadable by `Generic::from_spec`,
//! must build a command for a plain prompt, and must declare how success is
//! proven. Parsing proves the declaration is well-formed; it does NOT
//! prove the real CLI behaves as declared (see docs/HARNESSES.md verification levels).

use rhand_core::*;
use rhand_generic::Generic;
use std::path::PathBuf;

fn examples_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/harnesses")
}

fn example_files() -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(examples_dir())
        .expect("examples/harnesses must exist")
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "toml"))
        .collect();
    v.sort();
    v
}

#[test]
fn every_example_parses_and_builds_a_command() {
    let files = example_files();
    assert!(
        files.len() >= 8,
        "expected the 8 documented harness examples, found {}",
        files.len()
    );
    for path in files {
        let id = path.file_stem().unwrap().to_string_lossy().to_string();
        let src = std::fs::read_to_string(&path).unwrap();
        let doc: toml::Value =
            toml::from_str(&src).unwrap_or_else(|e| panic!("{id}: invalid TOML: {e}"));
        let table = doc
            .get("harnesses")
            .and_then(|h| h.get(&id))
            .unwrap_or_else(|| panic!("{id}.toml must define [harnesses.{id}]"));
        let json = serde_json::to_value(table).unwrap();
        let h = Generic::from_spec(&id, &json)
            .unwrap_or_else(|e| panic!("{id}: from_spec failed: {e}"));

        let m = h.manifest();
        assert_eq!(m.id, id);
        assert!(!m.default_binary.is_empty());
        // Nothing declarative is ever claimed as Supported.
        assert_ne!(m.capabilities.perms_yolo, Support::Supported);

        let req = RunRequest {
            prompt: "say hi".into(),
            harness: id.clone(),
            ..Default::default()
        };
        let ctx = LaunchContext {
            binary: PathBuf::from("/bin/true"),
            run_dir: PathBuf::from("/tmp/r"),
        };
        let c = h
            .command(&req, &ctx)
            .unwrap_or_else(|e| panic!("{id}: command failed: {e}"));
        let prompt_in_args = c.args.iter().any(|a| a.contains("say hi"));
        assert!(
            prompt_in_args ^ c.stdin.is_some(),
            "{id}: the prompt must reach the CLI exactly once (args={:?}, stdin={:?})",
            c.args,
            c.stdin
        );
        // A text harness must not look like it succeeded on empty output.
        let mut p = h.parser(&req);
        let o = p.finish(&ExitInfo {
            code: Some(0),
            ..Default::default()
        });
        assert_eq!(
            o.status,
            Status::Failed,
            "{id}: exit 0 with no output must not succeed"
        );
        assert!(p.terminal_evidence().is_none());
    }
}

#[test]
fn structured_examples_succeed_only_on_their_declared_marker() {
    // qwen/amp (jsonl) and droid (json) declare json_pointer; replay a synthetic success and a no-marker stream.
    let load = |id: &str| {
        let src = std::fs::read_to_string(examples_dir().join(format!("{id}.toml"))).unwrap();
        let doc: toml::Value = toml::from_str(&src).unwrap();
        Generic::from_spec(id, &serde_json::to_value(&doc["harnesses"][id]).unwrap()).unwrap()
    };
    let req = |id: &str| RunRequest {
        prompt: "p".into(),
        harness: id.into(),
        ..Default::default()
    };
    let ok = ExitInfo {
        code: Some(0),
        ..Default::default()
    };
    for id in ["qwen", "amp"] {
        let h = load(id);
        let mut p = h.parser(&req(id));
        p.on_stdout(r#"{"type":"system","subtype":"init","session_id":"s1"}"#);
        p.on_stdout(
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"partial"}]}}"#,
        );
        let o = p.finish(&ok);
        assert_eq!(
            o.failure.expect(id).class,
            FailureClass::ProtocolError,
            "{id}: no result line => no success"
        );

        let mut p = h.parser(&req(id));
        p.on_stdout(r#"{"type":"system","subtype":"init","session_id":"s1"}"#);
        p.on_stdout(r#"{"type":"result","subtype":"success","is_error":false,"result":"hello","session_id":"s1"}"#);
        let o = p.finish(&ok);
        assert_eq!(o.status, Status::Succeeded, "{id}");
        assert_eq!(o.final_text.as_deref(), Some("hello"));
        assert!(p.terminal_evidence().unwrap().contains("line 1"), "{id}");
    }
    let h = load("droid");
    let mut p = h.parser(&req("droid"));
    p.on_stdout(r#"{"type":"result","subtype":"success","is_error":false,"result":"hello","session_id":"d1"}"#);
    let o = p.finish(&ok);
    assert_eq!(
        (o.status, o.native_session_id.as_deref()),
        (Status::Succeeded, Some("d1"))
    );
}
