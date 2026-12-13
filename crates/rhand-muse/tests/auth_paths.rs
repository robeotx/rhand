//! Real auth files beneath relative child roots, with differing launcher facts.
use rhand_core::*;
use rhand_muse::{billing_evidence_for, muse_auth_path};
#[test]
fn relative_auth_roots_use_child_cwd() {
    let t = tempfile::tempdir().unwrap();
    for (key, suffix) in [
        ("XDG_CONFIG_HOME", "muse/auth.json"),
        ("HOME", ".config/muse/auth.json"),
    ] {
        let path = t.path().join("child/config").join(suffix);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"providers":{"meta":{"mechanism":"child-root"}}}"#,
        )
        .unwrap();
        let mut r = RunRequest {
            cwd: Some(t.path().join("child")),
            route: Some(Route {
                env_unset: vec!["XDG_CONFIG_HOME".into(), "META_API_KEY".into()],
                ..Default::default()
            }),
            ..Default::default()
        };
        r.env.insert(key.into(), "config".into());
        assert_eq!(muse_auth_path(Some(&r)).unwrap(), path);
        assert!(billing_evidence_for(&r).unwrap().contains("child-root"));
    }
}

#[test]
fn relative_request_cwd_is_resolved_from_the_launcher() {
    let mut r = RunRequest {
        cwd: Some("child".into()),
        ..Default::default()
    };
    r.env.insert("XDG_CONFIG_HOME".into(), "config".into());
    assert_eq!(
        muse_auth_path(Some(&r)).unwrap(),
        std::env::current_dir()
            .unwrap()
            .join("child/config/muse/auth.json")
    );
}
