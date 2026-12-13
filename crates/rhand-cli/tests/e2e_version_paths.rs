//! Version, binary-path resolution and session display through the real `rhand` binary.

mod common;

#[test]
fn build_stamp_follows_commits_and_packed_refs_in_a_linked_worktree() {
    use std::path::Path;
    use std::process::Command;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(dir)
            .args([
                "-c",
                "user.name=rhand test",
                "-c",
                "user.email=rhand@example.invalid",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    let env = common::TestEnv::new();
    // Mirror the workspace layout used by both build scripts.
    env.write(
        "Cargo.toml",
        "[workspace]\nmembers = ['crates/probe']\nresolver = '2'\n",
    );
    env.write(
        "crates/probe/Cargo.toml",
        "[package]\nname = 'stamp-probe'\nversion = '0.0.0'\nedition = '2021'\n",
    );
    env.write("crates/probe/build.rs", include_str!("../build.rs"));
    env.write(
        "crates/probe/src/main.rs",
        r#"fn main() { println!("{}", env!("RHAND_BUILD_COMMIT")); }"#,
    );
    let root = env.dir.path();
    git(root, &["init", "-b", "main"]);
    git(
        root,
        &[
            "add",
            "Cargo.toml",
            "crates/probe/Cargo.toml",
            "crates/probe/build.rs",
            "crates/probe/src/main.rs",
        ],
    );
    git(
        root,
        &[
            "commit",
            "-m",
            "initial",
            "--",
            "Cargo.toml",
            "crates/probe/Cargo.toml",
            "crates/probe/build.rs",
            "crates/probe/src/main.rs",
        ],
    );
    let linked = env.path("linked");
    git(
        root,
        &["worktree", "add", "-b", "linked", linked.to_str().unwrap()],
    );
    assert!(
        linked.join(".git").is_file(),
        "exercise a real linked worktree"
    );
    let target_root = std::env::var_os("CARGO_TARGET_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let target = tempfile::Builder::new()
        .prefix("rhand-stamp-")
        .tempdir_in(target_root.canonicalize().unwrap())
        .unwrap();
    if let Some(root) = std::env::var_os("CARGO_TARGET_DIR") {
        assert!(
            target
                .path()
                .canonicalize()
                .unwrap()
                .starts_with(std::path::PathBuf::from(root).canonicalize().unwrap()),
            "stamp-probe builds must stay under the caller's CARGO_TARGET_DIR"
        );
    }
    let build_and_check = || {
        let out = Command::new("cargo")
            .args(["build", "--quiet", "--offline"])
            .current_dir(&linked)
            .env("CARGO_TARGET_DIR", target.path())
            .env_remove("RHAND_BUILD_COMMIT")
            .output()
            .unwrap();
        assert!(out.status.success(), "build stamp probe: {out:?}");
        let out = Command::new(target.path().join("debug/stamp-probe"))
            .output()
            .unwrap();
        assert!(out.status.success());
        assert_eq!(
            String::from_utf8(out.stdout).unwrap().trim(),
            git(&linked, &["rev-parse", "--short=10", "HEAD"]),
            "same-branch commit must update the embedded build stamp"
        );
    };
    build_and_check();
    for label in ["loose-ref", "packed-ref"] {
        std::fs::write(linked.join("change.txt"), label).unwrap();
        git(&linked, &["add", "change.txt"]);
        git(&linked, &["commit", "-m", label, "--", "change.txt"]);
        if label == "packed-ref" {
            git(root, &["pack-refs", "--all", "--prune"]);
        }
        build_and_check();
    }
}

#[test]
fn version_names_the_build_commit() {
    let env = common::TestEnv::new();
    let out = env.rhand_bare().arg("--version").output().unwrap();
    let v = String::from_utf8_lossy(&out.stdout).trim().to_string();
    // `rhand 0.0.5 (<10-hex sha>)`, or `(unknown)` when built outside git with no override.
    assert!(v.starts_with("rhand 0.0.5 ("), "release version: {v}");
    let ok = v.strip_prefix("rhand ").is_some_and(|r| {
        r.split_once(" (").is_some_and(|(ver, rest)| {
            ver.chars().next().is_some_and(|c| c.is_ascii_digit())
                && rest.strip_suffix(')').is_some_and(|c| {
                    c == "unknown" || (c.len() >= 7 && c.chars().all(|x| x.is_ascii_hexdigit()))
                })
        })
    });
    assert!(ok, "rhand --version = {v:?}");
}

/// a PATH entry that is a symlinked directory (fnm's per-shell dir) must show as
/// its canonical location in describe and doctor, matching `RunResult.harness.binary`.
#[test]
fn describe_and_doctor_show_the_canonical_binary_path() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let env = common::TestEnv::new();
    let bin = env.write("real/bin/codex", "#!/bin/sh\necho codex-cli 0.0.0\n");
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    symlink(env.path("real/bin"), env.path("shell-link")).unwrap();
    let expected = std::fs::canonicalize(env.path("real/bin"))
        .unwrap()
        .join("codex");
    let path = format!("{}:/usr/bin:/bin", env.path("shell-link").display());

    let out = env
        .rhand_bare()
        .env("PATH", &path)
        .args(["describe", "-H", "codex", "x"])
        .output()
        .unwrap();
    let d = common::parse_json(&out.stdout);
    assert_eq!(
        d["command"]["program"].as_str(),
        Some(expected.to_str().unwrap()),
        "describe: {d}"
    );

    let out = env
        .rhand_bare()
        .env("PATH", &path)
        .args(["doctor", "--json"])
        .output()
        .unwrap();
    let doc = common::parse_json(&out.stdout);
    let codex = doc
        .as_array()
        .or_else(|| doc["harnesses"].as_array())
        .and_then(|a| a.iter().find(|h| h["id"] == "codex"))
        .unwrap_or_else(|| panic!("no codex row in doctor output: {doc}"));
    assert_eq!(
        codex["binary"].as_str(),
        Some(expected.to_str().unwrap()),
        "doctor: {codex}"
    );
}

/// `sessions list --cwd .` must resolve the filter because
/// readers compare cwd strings exactly.
#[test]
fn sessions_list_accepts_a_relative_cwd() {
    let env = common::TestEnv::new();
    let work = std::fs::canonicalize(&env.work).unwrap();
    let id = "01a161f5-9010-7622-80f6-61191fad8ba2";
    let capture =
        std::fs::read_to_string(common::fixture("codex/sessions/rollout-sanitized.jsonl")).unwrap();
    // Keep the real rollout records, relocating its cwd into this test's work directory.
    let capture = capture.replace("/tmp/rhand-fixture", work.to_str().unwrap());
    env.write(
        &format!("codex/sessions/2026/10/22/rollout-2026-10-22T03-00-00-{id}.jsonl"),
        &capture,
    );
    let out = env
        .rhand_bare()
        .env("CODEX_HOME", env.path("codex"))
        .current_dir(&work)
        .args(["sessions", "list", "-H", "codex", "--cwd", "."])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains(id), "no session for --cwd. in:\n{stdout}");
}
