//! Real-file persistence failure with a real local native process; no provider calls.
use rhand_core::{Perms, Registry, RunRequest, Status};
use rhand_runtime::{App, ExecOptions, Lifecycle, RunStore};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

#[tokio::test]
async fn failed_snapshot_write_does_not_strand_an_accepted_run() {
    let tmp = tempfile::tempdir().unwrap();
    let mut registry = Registry::new();
    registry.register(Arc::new(
        rhand_generic::Generic::from_spec(
            "local",
            &serde_json::json!({
                "bin":"/bin/sh", "args":["-c","printf done"],
                "output":"text", "success":"exit_code"
            }),
        )
        .unwrap(),
    ));
    let app = App::new(
        registry,
        rhand_config::Config::default(),
        RunStore::at(tmp.path().join("runs")),
    );
    let blocked_snapshot = Arc::new(AtomicBool::new(false));
    let callback_blocked_snapshot = blocked_snapshot.clone();
    let result = app
        .run(
            RunRequest {
                harness: "local".into(),
                prompt: "fresh".into(),
                perms: Perms::Native,
                cwd: Some(tmp.path().to_path_buf()),
                ..Default::default()
            },
            ExecOptions {
                on_created: Some(Arc::new(move |handle| {
                    // Block only supplemental provenance; ordinary run files remain writable.
                    callback_blocked_snapshot.store(
                        std::fs::create_dir(handle.dir.join("resume-policy.json")).is_ok(),
                        Ordering::SeqCst,
                    );
                })),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(
        blocked_snapshot.load(Ordering::SeqCst),
        "callback did not block the snapshot destination"
    );
    assert_eq!(result.status, Status::Succeeded, "{result:?}");
    assert_eq!(result.final_text.as_deref(), Some("done"));
    let handle = app.store.open(&result.run_id).unwrap();
    assert!(handle.dir.join("resume-policy.json").is_dir());
    assert_eq!(handle.state().unwrap().state, Lifecycle::Settled);
    assert!(
        result.warnings.iter().any(|w| w.contains("provenance gap")),
        "{result:?}"
    );
    assert_eq!(handle.result().unwrap().unwrap().warnings, result.warnings);
}
