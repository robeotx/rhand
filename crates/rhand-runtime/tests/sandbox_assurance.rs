//! Real local process: a successful availability probe is not native policy proof.
use rhand_core::*;
use rhand_runtime::{admission::CheckStatus, App, RunStore};
use std::sync::Arc;

struct Availability {
    inner: rhand_generic::Generic,
    verified: bool,
}
impl Harness for Availability {
    fn manifest(&self) -> HarnessManifest {
        self.inner.manifest()
    }
    fn command(&self, req: &RunRequest, ctx: &LaunchContext) -> Result<CommandSpec, RhandError> {
        self.inner.command(req, ctx)
    }
    fn parser(&self, req: &RunRequest) -> Box<dyn StreamParser> {
        self.inner.parser(req)
    }
    fn sandbox_probe(
        &self,
        _: &RunRequest,
        _: &LaunchContext,
    ) -> Result<Option<SandboxProbe>, RhandError> {
        Ok(Some(SandboxProbe {
            command: CommandSpec {
                program: "/bin/true".into(),
                ..Default::default()
            },
            failure: Failure::new(
                FailureClass::InvalidRequest,
                "local availability failed",
                "sandbox_preflight",
            ),
            verifies_sandbox: self.verified,
        }))
    }
}

#[test]
fn successful_availability_only_probe_stays_unverified_in_shared_admission() {
    for verified in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let mut registry = Registry::new();
        registry.register(Arc::new(Availability {
            inner: rhand_generic::Generic::from_spec(
                "local",
                &serde_json::json!({"bin":"/bin/true","output":"text","success":"exit_code"}),
            )
            .unwrap(),
            verified,
        }));
        let app = App::new(
            registry,
            rhand_config::Config::default(),
            RunStore::at(directory.path().join("runs")),
        );
        let prepared = app
            .prepare_invocation(&rhand_config::Overrides {
                harness: Some("local".into()),
                prompt: "test".into(),
                cwd: Some(directory.path().into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(prepared.plan.admission, CheckStatus::Allowed);
        let check = prepared
            .plan
            .checks
            .iter()
            .find(|c| c.name == "sandbox")
            .unwrap();
        assert_eq!(
            check.status,
            if verified {
                CheckStatus::Allowed
            } else {
                CheckStatus::Unverified
            }
        );
        assert!(
            !directory.path().join("runs").exists(),
            "describe wrote a run store"
        );
    }
}
