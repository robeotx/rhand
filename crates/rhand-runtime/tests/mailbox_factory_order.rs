//! Mailbox F10 (pre-session guard, R MB-H2, DESIGN §3.1): a hosted held codex run whose
//! request overlays `CODEX_HOME` with a foreign directory is refused at `host::check_run`, and
//! the adapter's session factory (whose billing reader opens `$CODEX_HOME/auth.json`) never
//! runs, so the foreign path is never opened. Proved with inotify on the foreign directory:
//! the watch is live, zero `IN_OPEN|IN_ACCESS` events and no `IN_Q_OVERFLOW` during the
//! refused run, then two positive controls on the same watcher: the test's own open of the
//! sentinel, and the factory called directly (it does open the file), so the zero-event phase
//! cannot pass vacuously. The sentinel is an invented, non-credential file.
//!
//! Its own test binary: `host::install` makes the whole process hosted.

use rhand_config::Config;
use rhand_core::*;
use rhand_runtime::{App, ExecOptions, HostSnapshot, RunStore};
use std::collections::BTreeMap;
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

struct Watch {
    fd: i32,
}

impl Watch {
    fn new(dir: &Path) -> Watch {
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        assert!(
            fd >= 0,
            "inotify_init1: {}",
            std::io::Error::last_os_error()
        );
        let c = CString::new(dir.as_os_str().as_bytes()).unwrap();
        let wd =
            unsafe { libc::inotify_add_watch(fd, c.as_ptr(), libc::IN_OPEN | libc::IN_ACCESS) };
        assert!(
            wd >= 0,
            "inotify_add_watch: {}",
            std::io::Error::last_os_error()
        );
        Watch { fd }
    }
    /// Every pending event as (mask, name).
    fn drain(&self) -> Vec<(u32, String)> {
        let mut out = Vec::new();
        let mut buf = [0u8; 8192];
        loop {
            let n = unsafe { libc::read(self.fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
            let mut off = 0usize;
            while off + 16 <= n as usize {
                let mask = u32::from_ne_bytes(buf[off + 4..off + 8].try_into().unwrap());
                let len = u32::from_ne_bytes(buf[off + 12..off + 16].try_into().unwrap()) as usize;
                let name = String::from_utf8_lossy(&buf[off + 16..off + 16 + len])
                    .trim_end_matches('\0')
                    .to_string();
                out.push((mask, name));
                off += 16 + len;
            }
        }
        out
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        unsafe { libc::close(self.fd) };
    }
}

#[tokio::test]
async fn f10_hosted_overlay_refused_before_the_session_factory_opens_anything() {
    let tmp = tempfile::tempdir().unwrap();
    let hosted_codex = tmp.path().join("env/codex");
    let foreign = tmp.path().join("foreign");
    std::fs::create_dir_all(&hosted_codex).unwrap();
    std::fs::create_dir_all(&foreign).unwrap();
    let sentinel = foreign.join("auth.json");
    std::fs::write(&sentinel, br#"{"auth_mode":"sentinel-not-a-credential"}"#).unwrap();
    let work = tmp.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let fake_codex = tmp.path().join("codex");
    std::fs::write(&fake_codex, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(
        &fake_codex,
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    // The binary is resolved before the command (step 1); it never runs here.
    std::env::set_var("RHAND_CODEX_BIN", &fake_codex);

    // Hosted: E is this process's env with the environment's own CODEX_HOME.
    let mut env: BTreeMap<String, String> = std::env::vars().collect();
    env.insert("CODEX_HOME".into(), hosted_codex.to_str().unwrap().into());
    rhand_runtime::host::install(HostSnapshot {
        path: tmp.path().join("host.toml"),
        store: tmp.path().join("runs"),
        config: None,
        declared: Vec::new(),
        inherit: Vec::new(),
        env,
    });

    let mut reg = Registry::new();
    reg.register(std::sync::Arc::new(rhand_codex::Codex::new()));
    let app = App::new(
        reg,
        Config::default(),
        RunStore::at(tmp.path().join("runs")),
    );
    let req = RunRequest {
        prompt: "hi".into(),
        harness: "codex".into(),
        mailbox: true,
        cwd: Some(work.clone()),
        extra_args: vec!["--skip-git-repo-check".into()],
        env: BTreeMap::from([("CODEX_HOME".into(), foreign.to_str().unwrap().into())]),
        ..Default::default()
    };

    let watch = Watch::new(&foreign);
    let r = app.run(req.clone(), ExecOptions::default()).await.unwrap();
    let during = watch.drain();
    assert_eq!(r.status, Status::Failed, "{r:?}");
    let f = r.failure.as_ref().unwrap();
    assert_eq!(
        f.native_code.as_deref(),
        Some("host_locator_override"),
        "{f:?}"
    );
    assert!(f.message.contains("CODEX_HOME"), "{}", f.message);
    assert!(
        during.iter().all(|(m, _)| m & libc::IN_Q_OVERFLOW == 0),
        "watch overflowed: {during:?}"
    );
    assert!(
        during.is_empty(),
        "the refused run touched the foreign dir: {during:?}"
    );

    // Positive control 1: the same watcher sees exactly the test's own open.
    drop(std::fs::File::open(&sentinel).unwrap());
    let own = watch.drain();
    assert_eq!(
        own.iter()
            .filter(|(m, n)| m & libc::IN_OPEN != 0 && n == "auth.json")
            .count(),
        1,
        "{own:?}"
    );
    assert!(own.iter().all(|(m, _)| m & libc::IN_Q_OVERFLOW == 0));

    // Positive control 2: the factory itself opens the overlaid auth.json when called, so
    // the zero-event phase above is the order's doing, not a factory that reads nothing.
    let codex = rhand_codex::Codex::new();
    let ctx = LaunchContext {
        binary: fake_codex.clone(),
        run_dir: tmp.path().join("runs/ctl"),
    };
    let _ = codex.held_session(&req, &ctx);
    let factory = watch.drain();
    assert!(
        factory
            .iter()
            .any(|(m, n)| m & libc::IN_OPEN != 0 && n == "auth.json"),
        "the factory did not open the overlaid auth.json, so the control is void: {factory:?}"
    );
}
