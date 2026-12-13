//! Real auth files: resolve the same path for exec and app-server construction.
use rhand_codex::{auth_mode, codex_home, Codex};
use rhand_core::*;
use std::path::Path;
fn auth(root: &Path, mode: &str) {
    std::fs::create_dir_all(root).unwrap();
    std::fs::write(
        root.join("auth.json"),
        format!(r#"{{"auth_mode":"{mode}"}}"#),
    )
    .unwrap();
}
fn check(req: &RunRequest) {
    let mut parser = Codex::new().parser(req);
    parser.on_stdout(r#"{"type":"thread.started","thread_id":"local"}"#);
    assert_eq!(parser.abort().unwrap().class, FailureClass::BillingMismatch);
    let t = tempfile::tempdir().unwrap();
    let ctx = LaunchContext {
        run_dir: t.path().into(),
        binary: "codex".into(),
    };
    let mut held = Codex::new().held_session(req, &ctx).unwrap();
    assert_eq!(held.abort().unwrap().class, FailureClass::BillingMismatch);
}
#[test]
fn relative_codex_home_uses_child_cwd_for_both_transports() {
    let t = tempfile::tempdir().unwrap();
    auth(&t.path().join("child/codex"), "apikey");
    let mut r = RunRequest {
        cwd: Some(t.path().join("child")),
        require_billing: Some(Billing::Subscription),
        perms: Perms::Yolo,
        ..Default::default()
    };
    r.env.insert("CODEX_HOME".into(), "codex".into());
    assert_eq!(codex_home(Some(&r)).unwrap(), t.path().join("child/codex"));
    check(&r);
}
#[test]
fn unset_codex_home_uses_route_home_and_request_wins() {
    let t = tempfile::tempdir().unwrap();
    auth(&t.path().join("route/.codex"), "apikey");
    auth(&t.path().join("request/.codex"), "apikey");
    let mut r = RunRequest {
        require_billing: Some(Billing::Subscription),
        perms: Perms::Yolo,
        route: Some(Route {
            env_unset: vec!["CODEX_HOME".into()],
            env_set: [("HOME".into(), t.path().join("route").display().to_string())].into(),
            ..Default::default()
        }),
        ..Default::default()
    };
    assert_eq!(
        auth_mode(&codex_home(Some(&r)).unwrap()).as_deref(),
        Some("apikey")
    );
    check(&r);
    r.env.insert(
        "HOME".into(),
        t.path().join("request").display().to_string(),
    );
    assert_eq!(
        codex_home(Some(&r)).unwrap(),
        t.path().join("request/.codex")
    );
    check(&r);
}
#[test]
fn empty_codex_home_falls_back_and_relative_cwd_is_joined() {
    let cwd = std::env::current_dir().unwrap();
    let mut r = RunRequest {
        cwd: Some("child".into()),
        ..Default::default()
    };
    r.env.insert("CODEX_HOME".into(), "".into());
    r.env.insert("HOME".into(), "relative-home".into());
    assert_eq!(
        codex_home(Some(&r)).unwrap(),
        cwd.join("child/relative-home/.codex")
    );
}

#[test]
fn inherited_codex_home_unset_does_not_leak_back_into_evidence() {
    let t = tempfile::tempdir().unwrap();
    auth(&t.path().join("ambient"), "chatgpt");
    auth(&t.path().join("home/.codex"), "apikey");
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "auth_env_child"])
        .env("CODEX_HOME", t.path().join("ambient"))
        .env("AUTH_TEST_ROOT", t.path())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
}
#[test]
fn auth_env_child() {
    let Some(root) = std::env::var_os("AUTH_TEST_ROOT") else {
        return;
    };
    let root = std::path::PathBuf::from(root);
    let mut r = RunRequest {
        require_billing: Some(Billing::Subscription),
        perms: Perms::Yolo,
        route: Some(Route {
            env_unset: vec!["CODEX_HOME".into()],
            env_set: [("HOME".into(), root.join("home").display().to_string())].into(),
            ..Default::default()
        }),
        ..Default::default()
    };
    assert_eq!(codex_home(Some(&r)).unwrap(), root.join("home/.codex"));
    check(&r);
    r.route.as_mut().unwrap().env_set.insert(
        "CODEX_HOME".into(),
        root.join("ambient").display().to_string(),
    );
    assert_eq!(codex_home(Some(&r)).unwrap(), root.join("ambient"));
    r.env.insert(
        "CODEX_HOME".into(),
        root.join("home/.codex").display().to_string(),
    );
    check(&r);
}
