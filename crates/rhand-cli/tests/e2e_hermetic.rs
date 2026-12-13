//! The rhand-cli test harness is hermetic under ambient rhand env. Inside
//! an rhand run (or with a leaked RHAND_RUNS_DIR) the test process carries RHAND_* vars;
//! `TestEnv::rhand_bare` must not pass them on, or RHAND_RUNS_DIR overrides the test's
//! RHAND_HOME and test runs land in the caller's real store.
//!
//! One test per binary: it sets process env, which other tests in the same
//! binary would see.

mod common;

use common::*;
use serde_json::json;

#[test]
fn test_runs_stay_in_the_test_home_under_ambient_rhand_runs_dir() {
    let env = TestEnv::new();
    let elsewhere = env.path("ambient-runs");
    std::fs::create_dir_all(&elsewhere).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&elsewhere, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    std::env::set_var("RHAND_RUNS_DIR", &elsewhere);
    std::env::set_var("RHAND_RUN_ID", "01AMBIENTPARENTRUN000000000");
    let sc = env.scenario(
        "ok",
        json!({"stdout_file": fixture("claude/synthetic-e2e-success.ndjson")}),
    );
    let out = env
        .rhand("claude", &sc)
        .args(["run", "--json", "-H", "claude", "hi"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let res = parse_result(&out.stdout);
    let leaked: Vec<_> = std::fs::read_dir(&elsewhere).unwrap().flatten().collect();
    assert!(
        leaked.is_empty(),
        "test run went to the ambient store: {leaked:?}"
    );
    assert!(
        res.run_dir.starts_with(&env.home),
        "run dir {} is not under the test RHAND_HOME {}",
        res.run_dir.display(),
        env.home.display()
    );
    assert_eq!(
        res.parent_run_id, None,
        "ambient RHAND_RUN_ID leaked into the test"
    );
}
