//! Real filesystem/Git and native Codex checks; no mock harness or paid endpoint.
mod common;

use common::TestEnv;
use std::path::Path;
use std::process::Command;

fn git_root(work: &Path) -> std::path::PathBuf {
    let out = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(work)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    Path::new(String::from_utf8_lossy(&out.stdout).trim()).to_path_buf()
}

#[test]
fn fresh_live_cwds_share_one_git_root() {
    let scratch = TestEnv::new();
    let root = scratch.path("live-cwd");
    let mut a = TestEnv::new();
    let mut b = TestEnv::new();
    std::thread::scope(|scope| {
        scope.spawn(|| a.use_codex_live_cwd_in(&root));
        scope.spawn(|| b.use_codex_live_cwd_in(&root));
    });
    assert_ne!(a.work, b.work);
    for env in [&a, &b] {
        assert_eq!(std::fs::read_dir(&env.work).unwrap().count(), 0);
        assert_eq!(git_root(&env.work), root.canonicalize().unwrap());
    }
}

#[test]
#[should_panic(expected = "live-cwd root must have no .codex")]
fn live_cwd_rejects_project_codex_config() {
    let scratch = TestEnv::new();
    let root = scratch.path("live-cwd");
    std::fs::create_dir_all(root.join(".codex")).unwrap();
    std::fs::write(root.join(".codex/config.toml"), "model='unexpected'\n").unwrap();
    TestEnv::new().use_codex_live_cwd_in(&root);
}
