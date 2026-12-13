//! Offline end-to-end check of the persona argv channel against the real codex binary.
//! `codex debug prompt-input` renders the model-visible prompt without calling any model
//! (no network, no spend). Runs only with `RHAND_LIVE=1`, like every test that needs a native CLI.
//!
//! For each hostile persona it feeds codex the exact `-c developer_instructions=...` argument
//! rhand builds, then asserts the rendered prompt equals the no-persona control plus exactly one
//! extra item: the persona text, byte for byte. That proves codex parsed the value as one
//! string (nothing injected, nothing dropped) and that the channel is additive.

use rhand_codex::Codex;
use rhand_core::*;
use std::path::Path;
use std::process::Command;

fn texts(binary: &str, config: Option<&str>, home: &Path) -> Vec<String> {
    let mut cmd = Command::new(binary);
    cmd.env("CODEX_HOME", home);
    cmd.args(["debug", "prompt-input"]);
    if let Some(c) = config {
        cmd.args(["-c", c]);
    }
    cmd.arg("probe");
    let out = cmd
        .output()
        .unwrap_or_else(|e| panic!("install codex or set RHAND_CODEX_BIN to a working CLI: {e}"));
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let items: Vec<serde_json::Value> = serde_json::from_slice(&out.stdout).expect("JSON list");
    items
        .iter()
        .flat_map(|m| m["content"].as_array().cloned().unwrap_or_default())
        .filter_map(|c| c["text"].as_str().map(str::to_string))
        .collect()
}

fn persona_arg(binary: &str, text: &str) -> String {
    let req = RunRequest {
        prompt: "probe".into(),
        harness: "codex".into(),
        persona: Some(Persona {
            name: "p".into(),
            system_prompt: text.into(),
            source: None,
        }),
        ..Default::default()
    };
    let ctx = LaunchContext {
        binary: binary.into(),
        run_dir: "/runs/r1".into(),
    };
    let spec = Codex.command(&req, &ctx).unwrap();
    let i = spec.args.iter().position(|a| a == "-c").unwrap();
    spec.args[i + 1].clone()
}

fn require_live(row: &str) {
    assert!(
        std::env::var("RHAND_LIVE").as_deref() == Ok("1"),
        "{row} is a live test: run with RHAND_LIVE=1 cargo test --workspace -- --ignored {row}. paid_ spends real model calls; free_ needs real CLIs/native stores."
    );
}

#[test]
#[ignore = "live: RHAND_LIVE=1 + real CLIs; see crates/rhand-cli/tests/e2e_live.rs header"]
fn free_codex_prompt_input_hostile() {
    require_live("free_codex_prompt_input_hostile");
    let binary = std::env::var("RHAND_CODEX_BIN").unwrap_or_else(|_| "codex".into());
    // User MCP discovery can vary between invocations; this offline test needs only defaults.
    let home = tempfile::tempdir().unwrap();
    let control = texts(&binary, None, home.path());
    let cases = [
        "The codeword is PURPLE-AGX.",
        "say \"hi\" and back\\slash \\n \\u0041 \\",
        "line1\nline2\r\nline3\ttab",
        "\"\n[evil]\nmodel = \"gpt-x\"\n#",
        "\" \nsandbox_mode = \"danger-full-access\"\n\"",
        "a = b [x] {y} # z",
        "\"\"\" ''' 'single'",
        "--config=evil -c model=x",
        "-",
        "\u{7f}del \u{1b}[31mred\u{1b}[0m",
        "caf\u{e9} \u{65e5}\u{672c}\u{8a9e} \u{1f600} \u{2028} \u{feff}",
        "ends with backslash \\",
    ];
    for text in cases {
        let got = texts(&binary, Some(&persona_arg(&binary, text)), home.path());
        let mut expect = control.clone();
        expect.push(text.to_string());
        let (mut g, mut e) = (got.clone(), expect);
        g.sort();
        e.sort();
        assert_eq!(
            g, e,
            "persona {text:?} did not arrive verbatim and additively"
        );
    }
}
