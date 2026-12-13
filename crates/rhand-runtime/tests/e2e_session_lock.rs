//! Real supervisors, shell processes, process groups and files; no provider simulation.
use rhand_config::Config;
use rhand_core::*;
use rhand_runtime::{App, ExecOptions, RunStore};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::Arc;
use std::time::{Duration, Instant};

struct Shell;
impl Harness for Shell {
    fn manifest(&self) -> HarnessManifest {
        HarnessManifest {
            id: "lock-shell".into(),
            display_name: "shell".into(),
            default_binary: "/bin/sh".into(),
            binary_env: String::new(),
            efforts: vec![],
            billing_sensitive_env: vec![],
            version_args: vec![],
            capabilities: Capabilities::default(),
        }
    }
    fn home(&self) -> Option<HarnessHome> {
        if std::env::var_os("SESSION_LOCK_TEST_NO_HOME").is_some() {
            return None;
        }
        Some(HarnessHome {
            locators: vec![Locator {
                kind: LocatorKind::Config,
                env: vec![EnvPath {
                    var: "LOCK_NATIVE_HOME".into(),
                    under: String::new(),
                }],
                under_home: ".lock-shell".into(),
                depth: 0,
            }],
            ..Default::default()
        })
    }
    fn command(&self, request: &RunRequest, _: &LaunchContext) -> Result<CommandSpec, RhandError> {
        if request.env.contains_key("LOCK_CLOSE_FDS") {
            return Ok(CommandSpec {
                program: "/usr/bin/python3".into(),
                args: vec!["-c".into(), "import os,signal,time\nsignal.signal(signal.SIGTERM, signal.SIG_IGN)\nos.closerange(3,256)\nopen(os.environ['LOCK_MARKER'],'w').write('started')\nwhile not os.path.exists(os.environ['LOCK_RELEASE']): time.sleep(.05)\nprint('done')".into()],
                ..Default::default()
            });
        }
        Ok(CommandSpec { program: "/bin/sh".into(),
            args: vec!["-c".into(), "trap '' TERM; printf 'session\\n'; printf started > \"$LOCK_MARKER\"; while [ ! -e \"$LOCK_RELEASE\" ]; do sleep 0.05; done; printf 'done\\n'".into()],
            ..Default::default() })
    }
    fn parser(&self, request: &RunRequest) -> Box<dyn StreamParser> {
        Box::new(Parser {
            session_id: request.resume.clone().unwrap_or_else(|| {
                std::env::var("SESSION_LOCK_TEST_ID").unwrap_or("native-session".into())
            }),
        })
    }
}
struct Parser {
    session_id: String,
}
impl StreamParser for Parser {
    fn on_stdout(&mut self, line: &str) -> Vec<EventKind> {
        if line == "session" {
            vec![EventKind::SessionStarted {
                native_session_id: Some(self.session_id.clone()),
                model: None,
                cwd: None,
            }]
        } else {
            vec![EventKind::TurnCompleted {}]
        }
    }
    fn finish(&mut self, _: &ExitInfo) -> Outcome {
        let mut outcome = Outcome::failed(Failure::new(FailureClass::Unknown, "unused", "test"));
        outcome.status = Status::Succeeded;
        outcome.failure = None;
        outcome
    }
}

#[test]
fn session_lock_child() {
    let Ok(root) = std::env::var("SESSION_LOCK_TEST_ROOT") else {
        return;
    };
    let root = PathBuf::from(root);
    let name = std::env::var("SESSION_LOCK_TEST_NAME").unwrap();
    if std::env::var_os("SESSION_LOCK_TEST_REFRESH_ERROR").is_some() {
        deny_timestamp_updates();
    }
    let mut registry = Registry::new();
    registry.register(Arc::new(Shell));
    let app = App::new(
        registry,
        Config::default(),
        RunStore::at(root.join(&name).join("runs")),
    );
    let mut request = RunRequest {
        harness: "lock-shell".into(),
        prompt: "hold".into(),
        resume: Some(std::env::var("SESSION_LOCK_TEST_ID").unwrap_or("native-session".into())),
        cwd: Some(root.clone()),
        timeout_secs: Some(8),
        env: [
            (
                "LOCK_NATIVE_HOME".into(),
                std::env::var("SESSION_LOCK_TEST_HOME").unwrap(),
            ),
            (
                "LOCK_MARKER".into(),
                root.join(format!("{name}.started")).display().to_string(),
            ),
            (
                "LOCK_RELEASE".into(),
                root.join("release").display().to_string(),
            ),
        ]
        .into(),
        ..Default::default()
    };
    if std::env::var_os("SESSION_LOCK_TEST_CLOSE_FDS").is_some() {
        request.env.insert("LOCK_CLOSE_FDS".into(), "1".into());
    }
    if std::env::var_os("SESSION_LOCK_TEST_FRESH").is_some() {
        request.resume = None;
    }
    let result = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(app.run(request, ExecOptions::default()))
        .unwrap();
    std::fs::write(
        root.join(format!("{name}.json")),
        serde_json::to_vec(&result).unwrap(),
    )
    .unwrap();
}

// A real kernel EROFS from set_times leaves the open flock intact. The filter applies
// only in this dedicated helper process and its children, never the test runner.
fn deny_timestamp_updates() {
    let mut filter = [
        libc::sock_filter {
            code: (libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16,
            jt: 0,
            jf: 0,
            k: 0,
        },
        libc::sock_filter {
            code: (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16,
            jt: 0,
            jf: 1,
            k: libc::SYS_utimensat as u32,
        },
        libc::sock_filter {
            code: (libc::BPF_RET | libc::BPF_K) as u16,
            jt: 0,
            jf: 0,
            k: libc::SECCOMP_RET_ERRNO | libc::EROFS as u32,
        },
        libc::sock_filter {
            code: (libc::BPF_RET | libc::BPF_K) as u16,
            jt: 0,
            jf: 0,
            k: libc::SECCOMP_RET_ALLOW,
        },
    ];
    let program = libc::sock_fprog {
        len: filter.len() as u16,
        filter: filter.as_mut_ptr(),
    };
    assert_eq!(
        unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) },
        0,
        "cannot enable test syscall filter: {}",
        std::io::Error::last_os_error()
    );
    assert_eq!(
        unsafe {
            libc::prctl(
                libc::PR_SET_SECCOMP,
                libc::SECCOMP_MODE_FILTER,
                &program as *const libc::sock_fprog,
            )
        },
        0,
        "cannot install test syscall filter: {}",
        std::io::Error::last_os_error()
    );
}

fn child_command(root: &Path, name: &str, home: &Path) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", "session_lock_child", "--nocapture"])
        .env("SESSION_LOCK_TEST_ROOT", root)
        .env("SESSION_LOCK_TEST_NAME", name)
        .env("SESSION_LOCK_TEST_HOME", home);
    command
}
fn child(root: &Path, name: &str, home: &Path) -> Child {
    child_command(root, name, home).spawn().unwrap()
}
fn wait_for(path: &Path) {
    let until = Instant::now() + Duration::from_secs(15);
    while !path.exists() {
        assert!(
            Instant::now() < until,
            "timed out waiting for {}",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}
fn fixture() -> tempfile::TempDir {
    let scratch = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.tmp");
    std::fs::create_dir_all(&scratch).unwrap();
    tempfile::tempdir_in(scratch).unwrap()
}
fn busy(root: &Path, name: &str) {
    wait_for(&root.join(format!("{name}.json")));
    let result: serde_json::Value =
        serde_json::from_slice(&std::fs::read(root.join(format!("{name}.json"))).unwrap()).unwrap();
    assert_eq!(result["failure"]["native_code"], "session_busy", "{result}");
    assert!(
        !root.join(format!("{name}.started")).exists(),
        "refused resume spawned a writer"
    );
}

#[test]
fn concurrent_resumes_share_native_home_despite_separate_run_stores_and_aliases() {
    let temp = fixture();
    let root = temp.path();
    std::fs::create_dir(root.join("native")).unwrap();
    std::os::unix::fs::symlink(root.join("native"), root.join("alias")).unwrap();
    let mut first = child(root, "first", &root.join("native"));
    wait_for(&root.join("first.started"));
    let mut second = child(root, "second", Path::new("alias"));
    busy(root, "second");
    assert!(second.wait().unwrap().success());
    std::fs::write(root.join("release"), "").unwrap();
    assert!(first.wait().unwrap().success());
    let mut third = child(root, "third", &root.join("native"));
    assert!(third.wait().unwrap().success());
    wait_for(&root.join("third.started"));
}

#[test]
fn crashed_supervisor_does_not_admit_while_native_process_survives() {
    let temp = fixture();
    let root = temp.path();
    std::fs::create_dir(root.join("native")).unwrap();
    // The native process closes extra descriptors and ignores TERM; persistent identity
    // evidence must protect its orphan grace period after the supervisor dies.
    let mut first = child_command(root, "first", &root.join("native"))
        .env("SESSION_LOCK_TEST_CLOSE_FDS", "1")
        .spawn()
        .unwrap();
    wait_for(&root.join("first.started"));
    first.kill().unwrap();
    first.wait().unwrap();
    let mut second = child(root, "second", &root.join("native"));
    busy(root, "second");
    assert!(second.wait().unwrap().success());
    std::fs::write(root.join("release"), "").unwrap();
    // The real process-group guard owns a three-second orphan grace period.
    std::thread::sleep(Duration::from_secs(4));
    let mut third = child(root, "third", &root.join("native"));
    assert!(third.wait().unwrap().success());
    wait_for(&root.join("third.started"));
}

#[test]
fn identical_session_ids_in_different_native_homes_do_not_contend() {
    let temp = fixture();
    let root = temp.path();
    for home in ["native-one", "native-two"] {
        std::fs::create_dir(root.join(home)).unwrap();
    }
    let mut first = child(root, "first", &root.join("native-one"));
    wait_for(&root.join("first.started"));
    let mut second = child(root, "second", &root.join("native-two"));
    wait_for(&root.join("second.started"));
    std::fs::write(root.join("release"), "").unwrap();
    assert!(first.wait().unwrap().success());
    assert!(second.wait().unwrap().success());
}

fn wait_for_discovery(root: &Path) {
    let until = Instant::now() + Duration::from_secs(10);
    let events = std::fs::read_dir(root.join("first/runs"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path()
        .join("events.ndjson");
    // The shell can write its start marker before the supervisor creates the event log.
    loop {
        match std::fs::read_to_string(&events) {
            Ok(log) if log.contains("session_started") => break,
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => panic!("cannot read {}: {e}", events.display()),
        }
        assert!(
            Instant::now() < until,
            "native session discovery was not persisted"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn fresh_session_discovery_reserves_its_native_session_for_subsequent_resumes() {
    let temp = fixture();
    let root = temp.path();
    std::fs::create_dir(root.join("native")).unwrap();
    let mut first = child_command(root, "first", &root.join("native"))
        .env("SESSION_LOCK_TEST_FRESH", "1")
        .spawn()
        .unwrap();
    wait_for(&root.join("first.started"));
    wait_for_discovery(root);
    let mut second = child(root, "second", &root.join("native"));
    busy(root, "second");
    assert!(second.wait().unwrap().success());
    std::fs::write(root.join("release"), "").unwrap();
    assert!(first.wait().unwrap().success());
}

#[test]
fn undeclared_home_resumes_serialize_per_user_across_apparent_homes() {
    let temp = fixture();
    let root = temp.path();
    let id = format!("no-home-{}", root.file_name().unwrap().to_string_lossy());
    let start = |name: &str, home: &str| {
        child_command(root, name, &root.join(home))
            .env("HOME", root.join(home))
            .env("SESSION_LOCK_TEST_NO_HOME", "1")
            .env("SESSION_LOCK_TEST_ID", &id)
            .spawn()
            .unwrap()
    };
    let mut first = child_command(root, "first", &root.join("home-one"))
        .env("HOME", root.join("home-one"))
        .env("SESSION_LOCK_TEST_NO_HOME", "1")
        .env("SESSION_LOCK_TEST_ID", &id)
        .env("SESSION_LOCK_TEST_FRESH", "1")
        .spawn()
        .unwrap();
    wait_for(&root.join("first.started"));
    wait_for_discovery(root);
    let mut second = start("second", "home-two");
    wait_for(&root.join("second.json"));
    std::fs::write(root.join("release"), "").unwrap();
    assert!(first.wait().unwrap().success());
    assert!(second.wait().unwrap().success());
    busy(root, "second");
    let mut third = start("third", "home-three");
    assert!(third.wait().unwrap().success());
    wait_for(&root.join("third.started"));
}

#[test]
fn refresh_error_warns_without_killing_native_or_releasing_flock() {
    let temp = fixture();
    let root = temp.path();
    let home = root.join("native");
    std::fs::create_dir(&home).unwrap();
    let mut first = child_command(root, "first", &home)
        .env("SESSION_LOCK_TEST_REFRESH_ERROR", "1")
        .spawn()
        .unwrap();
    wait_for(&root.join("first.started"));
    // Tokio's first interval tick is immediate, so the real EROFS occurs before release.
    std::thread::sleep(Duration::from_millis(250));
    let mut second = child(root, "second", &home);
    wait_for(&root.join("second.json"));
    let flock_held = std::fs::read_dir(format!("/proc/{}/fd", first.id()))
        .ok()
        .into_iter()
        .flatten()
        .filter_map(|entry| std::fs::read_link(entry.ok()?.path()).ok())
        .filter(|path| path.to_string_lossy().contains("rhand-session-locks"))
        .filter_map(|path| std::fs::OpenOptions::new().read(true).write(true).open(path).ok())
        .any(|file| unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::EWOULDBLOCK));
    std::fs::write(root.join("release"), "").unwrap();
    assert!(first.wait().unwrap().success());
    assert!(second.wait().unwrap().success());
    busy(root, "second");
    assert!(
        flock_held,
        "the holder lost its kernel flock after a refresh error"
    );
    let result: serde_json::Value =
        serde_json::from_slice(&std::fs::read(root.join("first.json")).unwrap()).unwrap();
    assert_eq!(result["status"], "succeeded", "{result}");
    assert!(
        result["warnings"].as_array().unwrap().iter().any(|w| w
            .as_str()
            .is_some_and(|w| w.contains("mtime") && w.contains("flock remains held"))),
        "{result}"
    );
}
