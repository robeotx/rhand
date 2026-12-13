//! Embeds the build commit for `rhand --version`.
//! Order: `RHAND_BUILD_COMMIT` env (hermetic/packaged builds), else `git rev-parse
//! --short=10 HEAD` in this source tree, else "unknown". Never fails the build.

use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=RHAND_BUILD_COMMIT");
    let commit = std::env::var("RHAND_BUILD_COMMIT")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(git_head)
        .unwrap_or_else(|| "unknown".into());
    println!("cargo:rustc-env=RHAND_BUILD_COMMIT={}", commit.trim());
}

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
}

fn git_head() -> Option<String> {
    // Source archives may sit inside another checkout.
    let manifest = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR")?);
    let workspace = manifest.parent()?.parent()?.canonicalize().ok()?;
    let root = git(&["rev-parse", "--show-toplevel"])?;
    if std::fs::canonicalize(root).ok()? != workspace {
        return None;
    }
    // Resolve through git: a linked worktree's HEAD and shared refs live in different dirs.
    let mut paths = vec!["HEAD".to_string(), "packed-refs".to_string()];
    if let Some(branch) = git(&["symbolic-ref", "--quiet", "HEAD"]) {
        paths.push(branch);
    }
    for path in paths {
        if let Some(resolved) = git(&["rev-parse", "--git-path", &path]) {
            println!("cargo:rerun-if-changed={resolved}");
        }
    }
    git(&["rev-parse", "--short=10", "HEAD"])
}
