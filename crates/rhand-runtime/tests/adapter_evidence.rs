//! F3 cross-check: every adapter's recorded success fixture, replayed through the
//! REAL supervisor (`/bin/cat <fixture>` stands in for the harness), must settle
//! `succeeded` with recorded evidence. If an adapter reports success without
//! emitting `TurnCompleted` (or `terminal_evidence()`), the supervisor would
//! downgrade it and this test names the adapter + fixture.

use rhand_config::Config;
use rhand_core::*;
use rhand_runtime::{App, ExecOptions, RunStore};
use std::path::PathBuf;
use std::sync::Arc;

struct Replay {
    inner: Arc<dyn Harness>,
    fixture: PathBuf,
}

impl Harness for Replay {
    fn manifest(&self) -> HarnessManifest {
        let mut m = self.inner.manifest();
        m.default_binary = "cat".into();
        m.binary_env = String::new();
        m.version_args = vec![];
        m
    }
    fn command(&self, _req: &RunRequest, ctx: &LaunchContext) -> Result<CommandSpec, RhandError> {
        Ok(CommandSpec {
            program: ctx.binary.clone(),
            args: vec![self.fixture.display().to_string()],
            ..Default::default()
        })
    }
    fn parser(&self, req: &RunRequest) -> Box<dyn StreamParser> {
        self.inner.parser(req)
    }
}

fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures")
}

#[tokio::test]
async fn every_adapter_success_fixture_carries_terminal_evidence() {
    let cases: Vec<(Arc<dyn Harness>, &str, &[&str])> = vec![
        (
            Arc::new(rhand_claude::Claude),
            "claude",
            &[
                "success",
                "tool-use",
                "structured-output",
                "resume",
                "synthetic-e2e-success",
            ],
        ),
        (
            Arc::new(rhand_codex::Codex::new()),
            "codex",
            &["success", "tool-use", "persona", "resume-schema"],
        ),
        (
            Arc::new(rhand_gemini::Gemini),
            "gemini",
            &["synthetic-success", "synthetic-tool-use"],
        ),
        (
            Arc::new(rhand_api::Api::new()),
            "api",
            &["deepseek-success"],
        ),
        (
            Arc::new(rhand_cursor::Cursor),
            "cursor",
            &["synthetic-doc-example", "synthetic-function-tool"],
        ),
        (
            Arc::new(rhand_muse::Muse::new()),
            "muse",
            &[
                "echo-success",
                "meta-success-1.4.14",
                "synthetic-success-meta",
                "synthetic-success-schema",
            ],
        ),
    ];
    let mut failures = Vec::new();
    let mut checked = 0;
    let mut real_captures = 0;
    let mut synthetic = 0;
    for (inner, dir, names) in cases {
        for name in names {
            let fixture = fixtures().join(dir).join(format!("{name}.ndjson"));
            assert!(fixture.is_file(), "missing fixture {}", fixture.display());
            let id = inner.id();
            let tmp = tempfile::tempdir().unwrap();
            let mut reg = Registry::new();
            reg.register(Arc::new(Replay {
                inner: inner.clone(),
                fixture: fixture.clone(),
            }));
            let app = App::new(
                reg,
                Config::default(),
                RunStore::at(tmp.path().join("runs")),
            );
            let req = RunRequest {
                prompt: "hi".into(),
                harness: id.clone(),
                ..Default::default()
            };
            let r = app.run(req, ExecOptions::default()).await.unwrap();
            checked += 1;
            // Synthetic rows check runtime wiring; they are not evidence about real CLIs.
            if name.starts_with("synthetic-") {
                synthetic += 1;
            } else {
                real_captures += 1;
            }
            if r.status != Status::Succeeded || r.evidence.is_none() {
                failures.push(format!(
                    "{id}/{name}: status={:?} evidence={:?} failure={:?}",
                    r.status, r.evidence, r.failure
                ));
            }
        }
    }
    println!("adapter evidence: {real_captures} real captures, {synthetic} synthetic cases");
    assert!(
        failures.is_empty(),
        "{} of {checked} success fixtures lost success:\n{}",
        failures.len(),
        failures.join("\n")
    );
}
