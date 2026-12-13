//! Own test binary: mutates process env (binary_env override), so keep it single-test.
use rhand_core::{Capabilities, HarnessManifest};
use rhand_runtime::supervisor::resolve_binary;

#[test]
fn binary_env_overrides_path_and_bad_override_teaches() {
    let mut m = HarnessManifest {
        id: "x".into(),
        display_name: "X".into(),
        default_binary: "rhand-not-installed-zzz".into(),
        binary_env: "RHAND_RT_TEST_X_BIN".into(),
        efforts: vec![],
        billing_sensitive_env: vec![],
        capabilities: Capabilities::default(),
        version_args: vec![],
    };
    let err = resolve_binary(&m).unwrap_err();
    assert!(
        err.contains("rhand-not-installed-zzz") && err.contains("RHAND_RT_TEST_X_BIN"),
        "{err}"
    );
    std::env::set_var("RHAND_RT_TEST_X_BIN", "/bin/sh");
    // the directory is canonicalized (/bin may be a symlink to /usr/bin); the name is kept.
    assert_eq!(
        resolve_binary(&m).unwrap(),
        std::fs::canonicalize("/bin").unwrap().join("sh")
    );
    std::env::set_var("RHAND_RT_TEST_X_BIN", "/nonexistent/rhand-bin");
    let err = resolve_binary(&m).unwrap_err();
    assert!(
        err.contains("/nonexistent/rhand-bin") && err.contains("not an executable"),
        "{err}"
    );
    std::env::remove_var("RHAND_RT_TEST_X_BIN");
    m.default_binary = "sh".into();
    assert!(resolve_binary(&m).unwrap().ends_with("sh"));
}
