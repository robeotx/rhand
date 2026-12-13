//! Tests that mutate this process's env (own test binary; ONE test so nothing races):
//! nested-rhand attribution (RHAND_RUN_ID -> parent_run_id, RHAND_PARENT_RUN_ID, invoker)
//! and the strict billing guard.

use rhand_config::Config;
use rhand_core::*;
use rhand_runtime::{App, ExecOptions, RunStore};
use std::collections::BTreeMap;
use std::sync::Arc;

struct Sh {
    script: String,
    sensitive: Vec<String>,
}

impl Harness for Sh {
    fn manifest(&self) -> HarnessManifest {
        HarnessManifest {
            id: "sh".into(),
            display_name: "sh".into(),
            default_binary: "sh".into(),
            binary_env: String::new(),
            efforts: vec![],
            billing_sensitive_env: self.sensitive.clone(),
            capabilities: Capabilities::default(),
            version_args: vec![],
        }
    }
    fn command(&self, _r: &RunRequest, ctx: &LaunchContext) -> Result<CommandSpec, RhandError> {
        Ok(CommandSpec {
            program: ctx.binary.clone(),
            args: vec!["-c".into(), self.script.clone()],
            ..Default::default()
        })
    }
    fn parser(&self, _r: &RunRequest) -> Box<dyn StreamParser> {
        Box::new(Last(None))
    }
}

struct Last(Option<String>);
impl StreamParser for Last {
    fn on_stdout(&mut self, line: &str) -> Vec<EventKind> {
        self.0 = Some(line.to_string());
        vec![
            EventKind::AssistantText { text: line.into() },
            EventKind::TurnCompleted {},
        ]
    }
    fn finish(&mut self, _e: &ExitInfo) -> Outcome {
        let mut o = Outcome::failed(Failure::new(FailureClass::Unknown, "", "x"));
        (o.status, o.failure, o.final_text) = (Status::Succeeded, None, self.0.take());
        o
    }
}

fn app(script: &str, sensitive: &[&str]) -> (App, tempfile::TempDir) {
    let tmp = tempfile::tempdir().unwrap();
    let mut reg = Registry::new();
    reg.register(Arc::new(Sh {
        script: script.into(),
        sensitive: sensitive.iter().map(|s| s.to_string()).collect(),
    }));
    (
        App::new(
            reg,
            Config::default(),
            RunStore::at(tmp.path().join("runs")),
        ),
        tmp,
    )
}

#[tokio::test]
async fn nested_attribution_and_strict_billing_guard() {
    std::env::set_var("RHAND_RUN_ID", "01PARENTRUN");
    std::env::set_var("RHAND_INVOKER", "agent");
    let (a, _t) = app(
        r#"echo "id=$RHAND_RUN_ID parent=$RHAND_PARENT_RUN_ID inv=${RHAND_INVOKER-unset}""#,
        &[],
    );
    let r = a
        .run(
            RunRequest {
                prompt: "p".into(),
                harness: "sh".into(),
                ..Default::default()
            },
            ExecOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(r.status, Status::Succeeded, "{r:?}");
    assert_eq!(
        r.final_text.unwrap(),
        format!("id={} parent=01PARENTRUN inv=unset", r.run_id)
    );
    assert_eq!(r.parent_run_id.as_deref(), Some("01PARENTRUN"));
    assert_eq!(r.invoker.unwrap().kind, InvokerKind::Agent);
    std::env::remove_var("RHAND_INVOKER");

    // Strict guard: a billing-sensitive var in the final child env refuses launch.
    std::env::set_var("RHAND_BILLING_GUARD", "strict");
    let marker = _t.path().join("launched");
    let (a, _t2) = app(
        &format!("touch {}; echo hi", marker.display()),
        &["METERED_API_KEY"],
    );
    let mut rq = RunRequest {
        prompt: "p".into(),
        harness: "sh".into(),
        ..Default::default()
    };
    rq.env = BTreeMap::from([("METERED_API_KEY".into(), "sk-x".into())]);
    let r = a.run(rq, ExecOptions::default()).await.unwrap();
    assert_eq!(r.status, Status::Failed);
    let f = r.failure.unwrap();
    assert_eq!(f.class, FailureClass::InvalidRequest);
    assert!(
        f.message.contains("METERED_API_KEY") && f.message.contains("--route"),
        "{}",
        f.message
    );
    assert!(!marker.exists(), "strict guard must not launch the harness");
    assert_eq!(r.route.conflicts, ["METERED_API_KEY"]);
}
