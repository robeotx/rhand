//! Real process pre-acknowledgement failure: the test executable rejects __supervise.
use rhand_core::{Registry, RunRequest, Status};
use rhand_runtime::{App, Lifecycle, RunStore};
use std::sync::Arc;

#[tokio::test]
async fn supervisor_exit_before_readiness_is_a_typed_launch_failure() {
    for detached in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let mut registry = Registry::new();
        registry.register(Arc::new(rhand_claude::Claude));
        let app = App::new(
            registry,
            Default::default(),
            RunStore::at(dir.path().join("runs")),
        );
        let req = RunRequest {
            harness: "claude".into(),
            mailbox: true,
            extra_args: vec!["--settings".into(), "{}".into()],
            // Exceeds pipe capacity so early executable exit also exercises BrokenPipe.
            prompt: "not executed".repeat(20_000),
            ..Default::default()
        };
        // start_detached re-executes current_exe: this real test binary has no supervisor entry.
        if detached {
            let error = app.start_detached(req).unwrap_err().to_string();
            assert!(error.contains("detached_launch_failed"), "{error}");
        } else {
            // A conflicting flag fails admission after the record is created, before native launch.
            let result = app.run(req, Default::default()).await.unwrap();
            let failure = result.failure.unwrap();
            assert!(
                failure.class == rhand_core::FailureClass::HarnessMissing
                    || failure.native_code.as_deref() == Some("provenance_conflict"),
                "{failure:?}"
            );
        }
        let runs = std::fs::read_dir(app.store.root())
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(runs.len(), 1);
        let id = runs[0].file_name().into_string().unwrap();
        let handle = app.store.open(&id).unwrap();
        let state = handle.state().unwrap();
        assert_eq!(state.state, Lifecycle::Settled);
        if detached {
            assert!(!state.custody.unwrap().ready);
        }
        let result = handle.result().unwrap().unwrap();
        assert_eq!(result.status, Status::Failed);
        if detached {
            assert_eq!(
                result.failure.unwrap().native_code.as_deref(),
                Some("detached_launch_failed")
            );
        }
        use rhand_runtime::mailbox::{MailCode, MailMode, SendRequest, To};
        let late = SendRequest {
            to: To::Agent,
            text: "late".into(),
            mode: MailMode::Queue,
            key: None,
            from: Default::default(),
        };
        assert_eq!(
            app.send(&id, &late, None).unwrap_err().code,
            MailCode::MailboxClosed
        );
        assert!(app.inbox(&id).unwrap().messages.is_empty());
        assert!(matches!(
            app.wait(&id, Some(std::time::Duration::ZERO))
                .await
                .unwrap(),
            rhand_runtime::WaitOutcome::Settled { .. }
        ));
    }
}
