//! Real CLI and systemd freeze integration.
mod common;

#[test]
fn freeze_refuses_malformed_and_absent_run_ids() {
    let env = common::TestEnv::new();
    for (id, diagnosis) in [
        ("safe-run-*.scope", "canonical run ID"),
        ("01ARZ3NDEKTSV4RRFFQ69G5FAV", "no run matching"),
    ] {
        let out = env
            .rhand_bare()
            .args(["freeze", id, "--json"])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{out:?}");
        assert!(out.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(diagnosis), "{stderr}");
    }
}

#[test]
#[ignore = "requires real standalone systemd user scopes; run from a plain shell (no heavy scope)"]
fn live_r44_freeze_tagged_writers_and_scope_identity() {
    let output = std::process::Command::new("python3")
        .arg("-I")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/freeze_live.py"
        ))
        .arg(common::rhand_bin())
        .output()
        .unwrap();
    eprint!("{}", String::from_utf8_lossy(&output.stderr));
    print!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(output.status.success(), "{output:?}");
}
