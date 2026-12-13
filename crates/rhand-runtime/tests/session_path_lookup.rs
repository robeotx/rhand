//! `native_session_path` must come from `SessionReader::find` (cheap, by id),
//! not only from `list`, whose full scan can exceed the lookup cap on a big store.

use rhand_config::Config;
use rhand_core::*;
use rhand_runtime::{App, ExecOptions, RunStore};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

struct H;

impl Harness for H {
    fn manifest(&self) -> HarnessManifest {
        HarnessManifest {
            id: "fake".into(),
            display_name: "Fake".into(),
            default_binary: "sh".into(),
            binary_env: String::new(),
            efforts: vec![],
            billing_sensitive_env: vec![],
            capabilities: Capabilities::default(),
            version_args: vec![],
        }
    }
    fn command(&self, _req: &RunRequest, ctx: &LaunchContext) -> Result<CommandSpec, RhandError> {
        Ok(CommandSpec {
            program: ctx.binary.clone(),
            args: vec!["-c".into(), "echo OK".into()],
            ..Default::default()
        })
    }
    fn parser(&self, _req: &RunRequest) -> Box<dyn StreamParser> {
        Box::new(P)
    }
    fn sessions(&self) -> Option<Box<dyn SessionReader>> {
        Some(Box::new(SlowListReader))
    }
}

struct P;
impl StreamParser for P {
    fn on_stdout(&mut self, _line: &str) -> Vec<EventKind> {
        vec![EventKind::TurnCompleted {}]
    }
    fn finish(&mut self, _e: &ExitInfo) -> Outcome {
        let mut o = Outcome::failed(Failure::new(FailureClass::ProtocolError, "x", "x"));
        (o.status, o.final_text, o.failure) = (Status::Succeeded, Some("ok".into()), None);
        o.native_session_id = Some("sess-9".into());
        o
    }
}

/// `list` models the full scan that blows the cap; `find` is the cheap by-id lookup.
// a controlled fake reader is necessary to prove cheap find succeeds while the slow list exceeds the lookup cap.
struct SlowListReader;
impl SessionReader for SlowListReader {
    fn list(&self, _f: &SessionFilter) -> Result<Vec<SessionRef>, RhandError> {
        std::thread::sleep(Duration::from_secs(5));
        Ok(vec![])
    }
    fn find(&self, id: &str) -> Result<Option<SessionRef>, RhandError> {
        Ok(Some(SessionRef {
            harness: "fake".into(),
            native_session_id: id.into(),
            path: PathBuf::from(format!("/sessions/{id}.jsonl")),
            cwd: None,
            started_at: None,
            updated_at: None,
            title: None,
        }))
    }
    fn read(&self, _s: &SessionRef) -> Result<Transcript, RhandError> {
        unreachable!()
    }
}

#[tokio::test]
async fn native_session_path_uses_the_cheap_find_not_the_slow_list() {
    let tmp = tempfile::tempdir().unwrap();
    let mut reg = Registry::new();
    reg.register(Arc::new(H));
    let app = App::new(
        reg,
        Config::default(),
        RunStore::at(tmp.path().join("runs")),
    );
    let req = RunRequest {
        prompt: "hi".into(),
        harness: "fake".into(),
        ..Default::default()
    };
    let r = app.run(req, ExecOptions::default()).await.unwrap();
    assert_eq!(
        r.native_session_path,
        Some(PathBuf::from("/sessions/sess-9.jsonl"))
    );
}
