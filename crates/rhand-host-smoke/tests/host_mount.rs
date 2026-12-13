//! T10, T11 and personal-mode delta 7 (DESIGN hosted §9, §8.5): real binaries, real processes,
//! no mocks. `hostsmoke` is this crate's bin; the plain `rhand` binary is built on demand next
//! to it (same profile dir) so the comparisons are against the real standalone binary.

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;

fn hostsmoke() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_hostsmoke"))
}

/// The standalone `rhand` binary from the same target profile dir, built if absent.
fn rhand() -> &'static Path {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        let dir = hostsmoke().parent().unwrap().to_path_buf();
        let bin = dir.join("rhand");
        // Always ask cargo (a no-op when fresh) so a stale binary never passes for current.
        let release = dir.file_name().is_some_and(|n| n == "release");
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let mut build = Command::new(cargo);
        build.args(["build", "-p", "rhand-cli", "--bin", "rhand"]);
        // A command-line --target-dir is not inherited by nested Cargo commands.
        build.arg("--target-dir").arg(dir.parent().unwrap());
        if release {
            build.arg("--release");
        }
        let st = build.status().expect("cannot run cargo to build rhand");
        assert!(st.success(), "building the rhand binary failed");
        assert!(bin.exists(), "no rhand binary at {}", bin.display());
        bin
    })
}

/// A hermetic rhand-style command: ambient RHAND_* removed, own RHAND_HOME and cwd.
struct Sandbox {
    dir: tempfile::TempDir,
}

impl Sandbox {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("home")).unwrap();
        std::fs::create_dir_all(dir.path().join("work")).unwrap();
        Sandbox { dir }
    }

    fn config(&self, toml: &str) {
        std::fs::write(self.dir.path().join("config.toml"), toml).unwrap();
    }

    fn cmd(&self, exe: &Path) -> Command {
        let mut c = Command::new(exe);
        for (k, _) in std::env::vars_os() {
            if k.to_str().is_some_and(|k| k.starts_with("RHAND_")) {
                c.env_remove(k);
            }
        }
        for k in ["RHAND_API_KEY", "RHAND_API_BASE_URL", "RHAND_API_BIN"] {
            c.env_remove(k);
        }
        c.current_dir(self.dir.path().join("work"))
            .env("RHAND_HOME", self.dir.path().join("home"));
        if self.dir.path().join("config.toml").exists() {
            c.env("RHAND_CONFIG", self.dir.path().join("config.toml"));
        } else {
            c.env("RHAND_NO_USER_CONFIG", "1");
        }
        c
    }
}

fn run(mut c: Command) -> Output {
    c.output().expect("spawn")
}

fn show(o: &Output) -> String {
    format!(
        "code={:?} stdout={} stderr={}",
        o.status.code(),
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

const FREE_HARNESS: &str = r#"[harnesses.truebin]
bin = "echo"
args = ["{prompt}"]
prompt = "arg"
output = "text"
success = "exit_code"
"#;

// ---- T10 ----

#[test]
fn t10_run_help_is_byte_identical_to_rhand() {
    let sb = Sandbox::new();
    let mut a = sb.cmd(&hostsmoke());
    a.args(["rhand", "run", "--help"]);
    let mut b = sb.cmd(rhand());
    b.args(["run", "--help"]);
    let (a, b) = (run(a), run(b));
    assert_eq!(a.status.code(), Some(0), "{}", show(&a));
    assert!(!b.stdout.is_empty());
    assert_eq!(a.stdout, b.stdout, "help text differs");
    assert_eq!(a.stderr, b.stderr);
}

#[test]
fn t10_detach_then_wait_settles_through_hosts_supervise() {
    let sb = Sandbox::new();
    sb.config(FREE_HARNESS);
    let mut c = sb.cmd(&hostsmoke());
    c.args(["rhand", "run", "-H", "truebin", "--detach", "--json", "hi"]);
    let out = run(c);
    assert_eq!(out.status.code(), Some(0), "{}", show(&out));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("detach json");
    let id = v["run_id"].as_str().expect("run_id").to_owned();

    let mut w = sb.cmd(&hostsmoke());
    w.args(["rhand", "wait", &id, "--timeout", "30", "--json"]);
    let out = run(w);
    assert_eq!(out.status.code(), Some(0), "{}", show(&out));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("wait json");
    assert_eq!(v["status"], "succeeded", "{v}");
}

#[test]
fn t10_api_harness_runs_hostsmoke_dunder_api_and_fails_typed() {
    // A port that was open a moment ago and is closed now.
    let port = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let sb = Sandbox::new();
    sb.config("[routes.local]\nharness = 'api'\n");
    let mut c = sb.cmd(&hostsmoke());
    c.env("RHAND_API_BASE_URL", format!("http://127.0.0.1:{port}"))
        .env("RHAND_API_KEY", "k")
        .args([
            "rhand",
            "call",
            "--provider",
            "local",
            "-m",
            "mock-model",
            "--json",
            "x",
        ]);
    let out = run(c);
    assert_eq!(out.status.code(), Some(1), "{}", show(&out));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("run json");
    assert_eq!(v["status"], "failed", "{v}");
    let class = v["failure"]["class"].as_str().unwrap_or_default();
    assert!(!class.is_empty(), "failure is not typed: {v}");

    // The child that ran was hostsmoke's own `__api`: its meta line is in stdout.native.
    let run_id = v["run_id"].as_str().expect("run_id");
    let mut logs = sb.cmd(&hostsmoke());
    logs.args(["rhand", "logs", run_id]);
    let native = find_native_log(&sb.dir.path().join("home"), run_id);
    let text = std::fs::read_to_string(&native).unwrap_or_else(|e| {
        panic!(
            "no stdout.native at {}: {e}; logs: {}",
            native.display(),
            show(&run(logs))
        )
    });
    assert!(
        text.contains("rhand_api_meta"),
        "no rhand_api_meta line in {}: {text}",
        native.display()
    );
}

fn find_native_log(home: &Path, run_id: &str) -> PathBuf {
    fn walk(dir: &Path, run_id: &str, out: &mut Option<PathBuf>) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, run_id, out);
            } else if p.file_name().is_some_and(|n| n == "stdout.native")
                && p.to_string_lossy().contains(run_id)
            {
                *out = Some(p);
            }
        }
    }
    let mut found = None;
    walk(home, run_id, &mut found);
    found.unwrap_or_else(|| home.join(run_id).join("stdout.native"))
}

#[test]
fn t10_unknown_command_is_the_hosts_own_error() {
    let sb = Sandbox::new();
    let mut c = sb.cmd(&hostsmoke());
    c.args(["run", "--help"]);
    let out = run(c);
    assert_eq!(out.status.code(), Some(2), "{}", show(&out));
    assert!(String::from_utf8_lossy(&out.stderr).contains("hostsmoke: unknown command 'run'"));
}

// ---- delta 7 ----

#[test]
fn delta7_dunder_rhand_prints_the_version_on_the_standalone_binary() {
    let sb = Sandbox::new();
    let mut a = sb.cmd(rhand());
    a.args(["__rhand", "--version"]);
    let mut b = sb.cmd(rhand());
    b.arg("--version");
    let (a, b) = (run(a), run(b));
    assert_eq!(a.status.code(), Some(0), "{}", show(&a));
    assert!(String::from_utf8_lossy(&a.stdout).starts_with("rhand "));
    assert_eq!(a.stdout, b.stdout);
}

// ---- T11: the Python passthrough of DESIGN §6.1 ----

const FORWARDER: &str = r#"import os, subprocess, sys
env = dict(os.environ)
host = os.environ.get("FORWARD_HOST_FILE")
if host:
    env["RHAND_HOST"] = host
sys.exit(subprocess.run([sys.argv[1], *sys.argv[2:]], env=env).returncode)
"#;

#[test]
fn t11_python_passthrough_forwards_exit_codes_0_1_2() {
    if Command::new("python3").arg("--version").output().is_err() {
        eprintln!("SKIPPED LOUDLY: t11 needs python3 on PATH, and it is missing");
        return;
    }
    let sb = Sandbox::new();
    sb.config(&format!(
        "{FREE_HARNESS}\n[harnesses.falsebin]\nbin = \"false\"\nargs = [\"{{prompt}}\"]\nprompt = \"arg\"\noutput = \"text\"\nsuccess = \"exit_code\"\n"
    ));
    let script = sb.dir.path().join("forward.py");
    std::fs::write(&script, FORWARDER).unwrap();
    let forward = |args: &[&str]| -> Output {
        let mut c = sb.cmd(Path::new("python3"));
        c.arg(&script).arg(rhand()).args(args);
        run(c)
    };

    let ok = forward(&["run", "-H", "truebin", "--json", "hi"]);
    assert_eq!(ok.status.code(), Some(0), "{}", show(&ok));
    let v: serde_json::Value = serde_json::from_slice(&ok.stdout).unwrap();
    assert_eq!(v["status"], "succeeded", "{v}");

    let failed = forward(&["run", "-H", "falsebin", "--json", "hi"]);
    assert_eq!(failed.status.code(), Some(1), "{}", show(&failed));

    let usage = forward(&["run", "--no-such-flag"]);
    assert_eq!(usage.status.code(), Some(2), "{}", show(&usage));
}

/// T11, hosted (H4 review F3): the forwarder passes its whole env plus `RHAND_HOST`, and rhand
/// builds the clean view itself, so T1's hosted env is what the harness child sees.
#[test]
fn t11_python_passthrough_carries_the_hosted_env() {
    use std::os::unix::fs::PermissionsExt;
    if Command::new("python3").arg("--version").output().is_err() {
        eprintln!("SKIPPED LOUDLY: t11 needs python3 on PATH, and it is missing");
        return;
    }
    let sb = Sandbox::new();
    let root = std::fs::canonicalize(sb.dir.path()).unwrap();
    let home = root.join("hosthome");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
    let cfg = root.join("host-config.toml");
    std::fs::write(
        &cfg,
        "[harnesses.envdump]\nbin = \"env\"\noutput = \"text\"\nsuccess = \"exit_code\"\n",
    )
    .unwrap();
    let host = root.join("host.toml");
    let store = root.join("hoststore");
    std::fs::write(
        &host,
        format!(
            "store = \"{}\"\nconfig = \"{}\"\n[env]\nHOME = \"{}\"\n",
            store.display(),
            cfg.display(),
            home.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&host, std::fs::Permissions::from_mode(0o600)).unwrap();
    let script = root.join("forward.py");
    std::fs::write(&script, FORWARDER).unwrap();
    let mut c = sb.cmd(Path::new("python3"));
    c.arg(&script)
        .arg(rhand())
        .args(["run", "-H", "envdump", "--json", "hi"])
        .env("FORWARD_HOST_FILE", &host)
        .env("FORWARDER_ONLY", "leak");
    let out = run(c);
    assert_eq!(out.status.code(), Some(0), "{}", show(&out));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["status"], "succeeded", "{v}");
    assert_eq!(v["tags"]["rhand_host"], host.to_str().unwrap());
    let child: std::collections::BTreeMap<&str, &str> = v["final_text"]
        .as_str()
        .unwrap()
        .lines()
        .filter_map(|l| l.split_once('='))
        .collect();
    assert_eq!(child.get("HOME"), Some(&home.to_str().unwrap()));
    assert_eq!(child.get("RHAND_HOST"), Some(&host.to_str().unwrap()));
    assert_eq!(child.get("RHAND_HOME"), Some(&store.to_str().unwrap()));
    assert_eq!(child.get("RHAND_CONFIG"), Some(&cfg.to_str().unwrap()));
    assert!(
        !child.contains_key("FORWARDER_ONLY") && !child.contains_key("FORWARD_HOST_FILE"),
        "the forwarder's other env stayed out of the clean view: {child:?}"
    );
    assert!(v["run_dir"]
        .as_str()
        .unwrap()
        .starts_with(store.to_str().unwrap()));
}
