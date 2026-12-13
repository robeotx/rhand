//! E2E: hosted mode (`RHAND_HOST`) through the real `rhand` binary.
//! Contract: `docs/ARCHITECTURE.md` §3b (hosted mode).
//!
//! All real: declared harnesses whose binaries are real system tools (`env`, `sh`), the real
//! built-in adapters refusing before spawn, and (behind `RHAND_LIVE=1`, `free_` names) the real
//! claude, codex and muse CLIs. No rhand-mock anywhere in this file.
//!
//! Safety (§9.1): no test points at a real personal credential or creates anything under a
//! personal directory. Guard tests aim at paths that do not exist inside the real passwd-home
//! anchors (`<pw>/.codex/rhand-guard-<uuid>`) or at symlinks to such paths, and assert under
//! strace that rhand never opens them.

mod common;

use common::{parse_result, rhand_bin};
use serde_json::Value;
use std::collections::BTreeMap;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The passwd home, as rhand computes it (getpwuid, not $HOME).
fn pw() -> PathBuf {
    let out = std::process::Command::new("getent")
        .args(["passwd", &unsafe { libc::geteuid() }.to_string()])
        .output()
        .expect("getent");
    let line = String::from_utf8(out.stdout).unwrap();
    let dir = line.trim().split(':').nth(5).expect("passwd home field");
    std::fs::canonicalize(dir).unwrap_or_else(|_| PathBuf::from(dir))
}

fn uuid() -> String {
    format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    )
}

const ENVDUMP: &str = r#"
[harnesses.envdump]
bin = "env"
output = "text"
success = "exit_code"
"#;

/// One hosted environment in a temp dir outside the passwd home.
struct Host {
    _dir: tempfile::TempDir,
    root: PathBuf,
    home: PathBuf,
    store: PathBuf,
    work: PathBuf,
    file: PathBuf,
}

impl Host {
    fn new() -> Host {
        Host::under(None)
    }

    /// `base`: create the temp dir there (e.g. under the repo's `.tmp` for a cwd inside `<pw>`).
    fn under(base: Option<&Path>) -> Host {
        let dir = match base {
            Some(b) => {
                std::fs::create_dir_all(b).unwrap();
                tempfile::tempdir_in(b).unwrap()
            }
            None => tempfile::tempdir().unwrap(),
        };
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let home = root.join("home");
        let work = root.join("work");
        for d in [&home, &work] {
            std::fs::create_dir_all(d).unwrap();
            std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        Host {
            store: root.join("store"),
            file: root.join("host.toml"),
            _dir: dir,
            root,
            home,
            work,
        }
    }

    fn write(&self, rel: &str, body: &str) -> PathBuf {
        let p = self.root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, body).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        p
    }

    /// Write the host file: `store`, `config` (written next to it when given), extra top-level
    /// lines (e.g. `inherit = [...]`) and extra `[env]` lines after `HOME`.
    fn host(&self, config: Option<&str>, top: &str, env: &str) {
        let cfg = config.map(|c| {
            let p = self.write("config.toml", c);
            format!("config = \"{}\"\n", p.display())
        });
        self.write(
            "host.toml",
            &format!(
                "store = \"{}\"\n{}{top}\n[env]\nHOME = \"{}\"\n{env}\n",
                self.store.display(),
                cfg.unwrap_or_default(),
                self.home.display()
            ),
        );
    }

    /// The caller's env P for a hosted command: PATH and RHAND_HOST only, plus `extra`.
    fn p(&self) -> BTreeMap<String, String> {
        let mut p = BTreeMap::new();
        p.insert("PATH".to_string(), std::env::var("PATH").unwrap());
        p.insert("RHAND_HOST".to_string(), self.file.display().to_string());
        p
    }

    fn cmd_with(&self, p: &BTreeMap<String, String>) -> assert_cmd::Command {
        let mut c = assert_cmd::Command::new(rhand_bin());
        c.env_clear()
            .envs(p)
            .current_dir(&self.work)
            .timeout(Duration::from_secs(90));
        c
    }

    fn cmd(&self) -> assert_cmd::Command {
        self.cmd_with(&self.p())
    }

    fn std_cmd(&self, program: &Path) -> std::process::Command {
        let mut c = std::process::Command::new(program);
        c.env_clear().envs(self.p()).current_dir(&self.work);
        c
    }
}

fn env_lines(text: &str) -> BTreeMap<String, String> {
    text.lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn run_json(out: &std::process::Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "not RunResult JSON ({e}); stdout: {} stderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    })
}

fn stderr(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn native_code(r: &Value) -> &str {
    r["failure"]["native_code"].as_str().unwrap_or("")
}

// ---------------------------------------------------------------------------
// T1, T2: the final child env.

#[test]
fn t1_hosted_child_env_is_inherit_plus_env_plus_owned_plus_attribution() {
    let h = Host::new();
    let codex = h.root.join("codex");
    h.host(
        Some(ENVDUMP),
        "",
        &format!("CODEX_HOME = \"{}\"\nFOO_DECLARED = \"d\"", codex.display()),
    );
    let mut p = h.p();
    for (k, v) in [
        ("ANTHROPIC_API_KEY", "sk-ant-FAKE"),
        ("CLAUDE_CONFIG_DIR", "/personal/claude"),
        ("RHAND_CONFIG", "/personal/rhand.toml"),
        ("RHAND_RUNS_DIR", h.root.join("elsewhere").to_str().unwrap()),
        ("FOO", "bar"),
        ("LANG", "C.UTF-8"),
        ("TERM", "xterm"),
        ("SSH_AUTH_SOCK", "/tmp/agent.sock"),
    ] {
        p.insert(k.into(), v.into());
    }
    let out = h
        .cmd_with(&p)
        .args(["run", "-H", "envdump", "--json", "hi"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let r = parse_result(&out.stdout);
    let env = env_lines(r.final_text.as_deref().unwrap());
    let mut want: BTreeMap<String, String> = [
        ("PATH", p["PATH"].as_str()),
        ("LANG", "C.UTF-8"),
        ("TERM", "xterm"),
        ("HOME", h.home.to_str().unwrap()),
        ("CODEX_HOME", codex.to_str().unwrap()),
        ("FOO_DECLARED", "d"),
        ("GIT_TERMINAL_PROMPT", "0"),
        ("RHAND_HOST", h.file.to_str().unwrap()),
        ("RHAND_HOME", h.store.to_str().unwrap()),
        ("RHAND_CONFIG", h.root.join("config.toml").to_str().unwrap()),
        ("RHAND_DEPTH", "1"),
    ]
    .iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    want.insert("RHAND_RUN_ID".into(), r.run_id.clone());
    assert_eq!(env, want, "the hosted child env, names and values");
    assert!(
        r.run_dir.starts_with(h.store.join("runs")),
        "{}",
        r.run_dir.display()
    );
    assert!(
        !h.root.join("elsewhere").exists(),
        "P's RHAND_RUNS_DIR was not used"
    );
    assert_eq!(r.tags["rhand_host"], h.file.to_str().unwrap());
    assert_eq!(r.tags["rhand_isolation"], "unverified:no locators declared");
    assert!(
        r.warnings
            .iter()
            .any(|w| w.contains("isolation unverified for envdump")),
        "{:?}",
        r.warnings
    );
    // request.json carries the tags too (DESIGN §8.3).
    let req: Value =
        serde_json::from_slice(&std::fs::read(r.run_dir.join("request.json")).unwrap()).unwrap();
    assert_eq!(req["tags"]["rhand_host"], h.file.to_str().unwrap());
    // Row 14: the shell's RHAND_CONFIG is announced as ignored.
    assert!(
        stderr(&out).contains("hosted mode ignores RHAND_CONFIG from your shell"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn r53_hosted_git_credentials_preserve_host_declarations_only() {
    for declared in ["", "SSH_ASKPASS = '/explicit/askpass'"] {
        let h = Host::new();
        h.host(
            Some(ENVDUMP),
            r#"inherit = ["PATH", "SSH_ASKPASS", "GIT_ASKPASS", "GIT_TERMINAL_PROMPT"]"#,
            declared,
        );
        let mut p = h.p();
        p.insert("SSH_ASKPASS".into(), "/inherited/askpass".into());
        p.insert("GIT_ASKPASS".into(), "/inherited/askpass".into());
        p.insert("GIT_TERMINAL_PROMPT".into(), "1".into());
        let out = h
            .cmd_with(&p)
            .args(["run", "-H", "envdump", "--json", "probe"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", stderr(&out));
        let result = parse_result(&out.stdout);
        let env = env_lines(result.final_text.as_deref().unwrap());
        assert_eq!(env["GIT_TERMINAL_PROMPT"], "0");
        assert!(!env.contains_key("GIT_ASKPASS"));
        assert_eq!(
            env.get("SSH_ASKPASS").map(String::as_str),
            (!declared.is_empty()).then_some("/explicit/askpass")
        );
    }
}

#[test]
fn t2_personal_mode_child_env_equals_the_invocation_env_after_internal_removals() {
    let h = Host::new();
    let cfg = h.write("config.toml", ENVDUMP);
    let mut p = BTreeMap::new();
    for (k, v) in [
        ("PATH", std::env::var("PATH").unwrap()),
        ("HOME", h.home.display().to_string()),
        ("RHAND_HOME", h.store.display().to_string()),
        ("RHAND_CONFIG", cfg.display().to_string()),
        ("RHAND_INVOKER", "agent".into()),
        ("RHAND_RUNS_DIR", h.store.join("runs").display().to_string()),
        ("FOO", "bar".into()),
        ("CLAUDE_CONFIG_DIR", "/x/claude".into()),
    ] {
        p.insert(k.to_string(), v);
    }
    let out = h
        .cmd_with(&p)
        .args(["run", "-H", "envdump", "--json", "hi"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let r = parse_result(&out.stdout);
    let env = env_lines(r.final_text.as_deref().unwrap());
    // The same removals as before hosted mode existed: RHAND_INTERNAL_ENV and RHAND_INVOKER;
    // then the supervisor's Git default and attribution.
    let mut want = p.clone();
    want.remove("RHAND_RUNS_DIR");
    want.remove("RHAND_INVOKER");
    want.insert("GIT_TERMINAL_PROMPT".into(), "0".into());
    want.insert("RHAND_RUN_ID".into(), r.run_id.clone());
    want.insert("RHAND_DEPTH".into(), "1".into());
    assert_eq!(env, want);
    assert!(!r.tags.contains_key("rhand_host"));
}

// ---------------------------------------------------------------------------
// T3: nested rhand, and the run invariant.

#[test]
fn t3_nested_rhand_stays_in_the_environment_and_overlays_are_refused() {
    let h = Host::new();
    let nest = h.write(
        "nest.sh",
        &format!(
            "#!/bin/sh\nexec '{}' run -H envdump --json hi\n",
            rhand_bin().display()
        ),
    );
    std::fs::set_permissions(&nest, std::fs::Permissions::from_mode(0o700)).unwrap();
    let cfg = format!(
        "{ENVDUMP}\n[harnesses.nest]\nbin = \"{}\"\noutput = \"text\"\nsuccess = \"exit_code\"\n\n[routes.nohome]\nharness = \"envdump\"\nenv_unset = [\"HOME\"]\n\n[routes.sethost]\nharness = \"envdump\"\nenv = {{ RHAND_HOST = \"/elsewhere/host.toml\" }}\n\n[harnesses.envset]\nbin = \"env\"\noutput = \"text\"\nsuccess = \"exit_code\"\nenv = {{ CODEX_HOME = \"/tmp/other-codex\" }}\n",
        nest.display()
    );
    // F5: declared locators, so the nested run's locator equality is asserted too.
    let (cx, cl) = (h.root.join("codex"), h.root.join("claude"));
    h.host(
        Some(&cfg),
        "",
        &format!(
            "CODEX_HOME = \"{}\"\nCLAUDE_CONFIG_DIR = \"{}\"",
            cx.display(),
            cl.display()
        ),
    );
    let out = h
        .cmd()
        .args(["run", "-H", "nest", "--json", "hi"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let outer = parse_result(&out.stdout);
    let inner: Value = serde_json::from_str(outer.final_text.as_deref().unwrap()).unwrap();
    assert_eq!(inner["status"], "succeeded", "{inner}");
    assert_eq!(inner["tags"]["rhand_host"], h.file.to_str().unwrap());
    assert_eq!(inner["parent_run_id"], outer.run_id.as_str());
    assert!(inner["run_dir"]
        .as_str()
        .unwrap()
        .starts_with(h.store.join("runs").to_str().unwrap()));
    let child = env_lines(inner["final_text"].as_str().unwrap());
    for (k, v) in [
        ("HOME", h.home.to_str().unwrap()),
        ("RHAND_HOST", h.file.to_str().unwrap()),
        ("RHAND_HOME", h.store.to_str().unwrap()),
        ("RHAND_CONFIG", h.root.join("config.toml").to_str().unwrap()),
        ("RHAND_DEPTH", "2"),
        ("RHAND_PARENT_RUN_ID", outer.run_id.as_str()),
        ("CODEX_HOME", cx.to_str().unwrap()),
        ("CLAUDE_CONFIG_DIR", cl.to_str().unwrap()),
    ] {
        assert_eq!(child.get(k).map(String::as_str), Some(v), "{k}");
    }

    for (args, needle) in [
        (
            vec!["--route", "nohome"],
            "route 'nohome' env_unset unsets HOME",
        ),
        (
            vec!["--route", "sethost"],
            "route 'sethost' env_set sets RHAND_HOST",
        ),
        (vec!["--env", "HOME=/tmp"], "request env sets HOME"),
        (
            vec!["--env", "XDG_CONFIG_HOME=/tmp"],
            "request env sets XDG_CONFIG_HOME",
        ),
    ] {
        let out = h
            .cmd()
            .args(["run", "-H", "envdump", "--json"])
            .args(&args)
            .arg("hi")
            .output()
            .unwrap();
        let r = run_json(&out);
        assert_eq!(r["status"], "failed", "{args:?}: {r}");
        assert_eq!(native_code(&r), "host_locator_override", "{args:?}");
        assert!(
            r["failure"]["message"].as_str().unwrap().contains(needle),
            "{args:?}: {r}"
        );
        assert!(
            std::fs::read(Path::new(r["run_dir"].as_str().unwrap()).join("stdout.native"))
                .map_or(true, |b| b.is_empty())
        );
    }
    let out = h
        .cmd()
        .args(["run", "-H", "envset", "--json", "hi"])
        .output()
        .unwrap();
    let r = run_json(&out);
    assert_eq!(native_code(&r), "host_locator_override", "{r}");
    assert!(
        r["failure"]["message"]
            .as_str()
            .unwrap()
            .contains("harness 'envset' env"),
        "{r}"
    );
}

// ---------------------------------------------------------------------------
// T4: detached runs carry the snapshot.

#[test]
fn t4_detached_run_settles_in_the_launch_store_after_the_host_file_moves() {
    let h = Host::new();
    let cfg = format!("{ENVDUMP}\n[harnesses.slow]\nbin = \"sh\"\nargs = [\"-c\", \"sleep 1; env\"]\noutput = \"text\"\nsuccess = \"exit_code\"\n");
    h.host(Some(&cfg), "", "");
    let original = std::fs::read_to_string(&h.file).unwrap();
    let out = h
        .cmd()
        .args(["run", "-H", "slow", "--detach", "--json", "hi"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let handle = run_json(&out);
    let id = handle["run_id"].as_str().unwrap().to_string();
    // Move the store while the supervisor is in flight.
    let moved = h.root.join("store2");
    std::fs::write(
        &h.file,
        original.replace(h.store.to_str().unwrap(), moved.to_str().unwrap()),
    )
    .unwrap();
    let result = h.store.join("runs").join(&id).join("result.json");
    let t = Instant::now();
    while !result.exists() && t.elapsed() < Duration::from_secs(30) {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(result.exists(), "the run settled in the launch store");
    assert!(
        !moved.join("runs").exists(),
        "the edited host file did not move the run"
    );
    std::fs::write(&h.file, &original).unwrap();
    let out = h.cmd().args(["wait", &id, "--json"]).output().unwrap();
    let r = run_json(&out);
    assert_eq!(r["status"], "succeeded", "{r}");
    assert_eq!(r["tags"]["rhand_host"], h.file.to_str().unwrap());
    let child = env_lines(r["final_text"].as_str().unwrap());
    assert_eq!(child["HOME"], h.home.to_str().unwrap());
    assert!(!child.contains_key("RHAND_RUNS_DIR"));
    for verb in [vec!["status", &id], vec!["logs", &id], vec!["runs"]] {
        let out = h.cmd().args(&verb).output().unwrap();
        assert!(out.status.success(), "{verb:?}: {}", stderr(&out));
    }
}

/// A fresh unsettled record in `h`'s store, seeded from a real settled hosted run (its
/// request and state, re-accepted under a new id). Returns (run id, run dir).
fn seed_accepted(h: &Host, id: &str) -> (String, PathBuf) {
    let out = h
        .cmd()
        .args(["run", "-H", "envdump", "--json", "hi"])
        .output()
        .unwrap();
    let r = parse_result(&out.stdout);
    let dir = h.store.join("runs").join(id);
    std::fs::create_dir(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::copy(r.run_dir.join("request.json"), dir.join("request.json")).unwrap();
    let mut st: Value =
        serde_json::from_slice(&std::fs::read(r.run_dir.join("state.json")).unwrap()).unwrap();
    st["run_id"] = id.into();
    st["state"] = "accepted".into();
    for k in [
        "status",
        "finished_at",
        "pid",
        "child_pid",
        "pid_start",
        "child_start",
    ] {
        st[k] = Value::Null;
    }
    std::fs::write(dir.join("state.json"), serde_json::to_vec(&st).unwrap()).unwrap();
    (id.to_string(), dir)
}

/// `rhand __supervise <id>` with the launcher's pin, `stdin` as the payload, and `extra` env.
fn supervise(
    h: &Host,
    id: &str,
    pin: &Path,
    stdin: &str,
    extra: &[(&str, &str)],
) -> std::process::Output {
    let mut p = h.p();
    p.insert("RHAND_RUNS_DIR".into(), pin.display().to_string());
    for (k, v) in extra {
        p.insert(k.to_string(), v.to_string());
    }
    h.cmd_with(&p)
        .args(["__supervise", id])
        .write_stdin(stdin.to_string())
        .output()
        .unwrap()
}

/// The payload a hosted launcher sends: a snapshot of `h`.
fn payload(h: &Host) -> String {
    let env = serde_json::json!({
        "PATH": std::env::var("PATH").unwrap(),
        "HOME": h.home,
        "RHAND_HOST": h.file,
        "RHAND_HOME": h.store,
        "RHAND_CONFIG": h.root.join("config.toml"),
    });
    serde_json::json!({"host": {
        "path": h.file, "store": h.store, "config": h.root.join("config.toml"),
        "declared": ["HOME"], "inherit": ["PATH"], "env": env,
    }})
    .to_string()
}

fn settled(dir: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(dir.join("result.json")).unwrap_or_else(|e| {
        panic!(
            "{} has no result.json ({e}): the record was left unsettled",
            dir.display()
        )
    }))
    .unwrap()
}

/// Row 23 and H2S-M4: under a host, a missing or malformed snapshot always settles the record
/// (terminal result in the pinned store), even when config/registry validation would fail.
#[test]
fn row23_h2s_m4_supervisor_without_a_snapshot_always_settles() {
    let h = Host::new();
    h.host(Some(ENVDUMP), "", "");
    let pin = h.store.join("runs");
    for (n, (stdin, extra)) in [
        ("{}", vec![]),
        ("", vec![]),
        ("not json", vec![]),
        // The review's reproduction: an invalid locator in the supervisor's env would make
        // registry validation exit 2 before the snapshot check.
        ("{}", vec![("CODEX_HOME", "relative-invalid-locator")]),
    ]
    .into_iter()
    .enumerate()
    {
        let (id, dir) = seed_accepted(&h, &format!("01JHOSTSNAPSHOTMISSING0000{n}"));
        let out = supervise(&h, &id, &pin, stdin, &extra);
        assert_eq!(
            out.status.code(),
            Some(1),
            "{stdin:?} {extra:?}: {}",
            stderr(&out)
        );
        let res = settled(&dir);
        assert_eq!(res["failure"]["class"], "protocol_error", "{res}");
        assert_eq!(
            res["failure"]["native_code"], "host_snapshot_missing",
            "{res}"
        );
    }
    // A valid snapshot, then a guard error in config/registry validation: settled, typed.
    let (id, dir) = seed_accepted(&h, "01JHOSTGUARDFAILS000000000");
    let out = supervise(
        &h,
        &id,
        &pin,
        &payload(&h),
        &[("CODEX_HOME", "relative-invalid-locator")],
    );
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let res = settled(&dir);
    assert_eq!(res["failure"]["native_code"], "host_guard", "{res}");
    // With the snapshot installed first, the inherit-reach check runs here too (review F7):
    // CODEX_HOME is in the supervisor's env but not declared in the snapshot.
    assert!(
        res["failure"]["message"]
            .as_str()
            .unwrap()
            .contains("CODEX_HOME (a codex locator) reaches this environment through inherit"),
        "{res}"
    );
    // And the normal path still works with that payload.
    let (id, dir) = seed_accepted(&h, "01JHOSTSNAPSHOTPRESENT0000");
    // The supervisor inherits the launcher's E (here: the snapshot's env) plus the pin.
    let (home, store, cfg) = (
        h.home.display().to_string(),
        h.store.display().to_string(),
        h.root.join("config.toml").display().to_string(),
    );
    let e = [
        ("HOME", home.as_str()),
        ("RHAND_HOME", store.as_str()),
        ("RHAND_CONFIG", cfg.as_str()),
    ];
    let out = supervise(&h, &id, &pin, &payload(&h), &e);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(settled(&dir)["status"], "succeeded");
}

/// H2S-H1 (detached pin): a pin that is not the snapshot's store, or that sits inside a
/// personal anchor, is refused without touching it.
#[test]
fn h2s_h1_the_detached_store_pin_is_guarded() {
    let h = Host::new();
    h.host(Some(ENVDUMP), "", "");
    // A pin elsewhere (a second, copied store) is not the snapshot's store.
    let (id, dir) = seed_accepted(&h, "01JHOSTPINELSEWHERE0000000");
    let other = h.root.join("other/runs");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::set_permissions(h.root.join("other"), std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::set_permissions(&other, std::fs::Permissions::from_mode(0o700)).unwrap();
    let copy = other.join(&id);
    std::fs::create_dir(&copy).unwrap();
    for f in ["request.json", "state.json"] {
        std::fs::copy(dir.join(f), copy.join(f)).unwrap();
    }
    let out = supervise(&h, &id, &other, &payload(&h), &[]);
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("is not") && stderr(&out).contains("refusing to touch it"),
        "{}",
        stderr(&out)
    );
    assert!(!copy.join("result.json").exists() && !dir.join("result.json").exists());
    // A pin inside the personal rhand state (does not exist; nothing is created there).
    let personal = pw()
        .join(".local/state/rhand/runs")
        .join(format!("rhand-guard-{}", uuid()));
    let out = supervise(&h, &id, &personal, &payload(&h), &[]);
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("inside your personal rhand home"),
        "{}",
        stderr(&out)
    );
    assert!(!personal.exists());
}

// ---------------------------------------------------------------------------
// T5: fail-loud rows through the binary.

fn exit2(h: &Host, verb: &[&str], needle: &str) {
    let out = h.cmd().args(verb).output().unwrap();
    assert_eq!(
        out.status.code(),
        Some(2),
        "{verb:?} wanted exit 2 for '{needle}': {}",
        stderr(&out)
    );
    assert!(
        stderr(&out).contains(needle),
        "wanted '{needle}', got: {}",
        stderr(&out)
    );
    assert!(!h.store.exists(), "no store was created for '{needle}'");
}

#[test]
fn t5_fail_loud_rows_exit_2_before_any_run() {
    let h = Host::new();
    let r = h.root.display().to_string();
    let hp = h.file.display().to_string();
    let with = |val: &str, needle: &str| {
        let mut p = h.p();
        p.insert("RHAND_HOST".into(), val.into());
        let out = h.cmd_with(&p).arg("runs").output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{val}");
        assert!(stderr(&out).contains(needle), "{val}: {}", stderr(&out));
    };
    with("", "RHAND_HOST is set but empty");
    with("rel/host.toml", "must be an absolute path");
    with("~/host.toml", "must be an absolute path");
    with(&format!("{r}/../x.toml"), "must be an absolute path");
    with(&format!("{r}/missing.toml"), "does not exist");
    // Row 4.
    h.host(None, "", "");
    std::fs::set_permissions(&h.file, std::fs::Permissions::from_mode(0o666)).unwrap();
    exit2(&h, &["runs"], "chmod 600");
    let body = |s: &str| {
        std::fs::write(&h.file, s).unwrap();
        std::fs::set_permissions(&h.file, std::fs::Permissions::from_mode(0o600)).unwrap();
    };
    let home = h.home.display().to_string();
    let st = h.store.display().to_string();
    body(&format!(
        "store = \"{st}\"\nhome = \"x\"\n[env]\nHOME = \"{home}\""
    ));
    exit2(&h, &["runs"], "knows: store, config, inherit, env");
    body(&format!(
        "store = \"{st}\"\n[env]\nHOME = \"{home}\"\n\"BAD=NAME\" = \"v\""
    ));
    exit2(
        &h,
        &["runs"],
        "[env] key 'BAD=NAME' is not a valid environment variable (contains '=')",
    );
    body(&format!(
        "store = \"{st}\"\n[env]\nHOME = \"{home}\"\nX = \"a\\u0000TOPSECRET\""
    ));
    let out = h.cmd().arg("runs").output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(
        stderr(&out).contains("value contains NUL") && !stderr(&out).contains("TOPSECRET"),
        "{}",
        stderr(&out)
    );
    assert!(!stderr(&out).contains("panicked"));
    body(&format!("store = \"relative\"\n[env]\nHOME = \"{home}\""));
    exit2(
        &h,
        &["runs"],
        "store is required and must be an absolute directory",
    );
    body(&format!(
        "store = \"{st}\"\nconfig = \"{r}/nope.toml\"\n[env]\nHOME = \"{home}\""
    ));
    exit2(
        &h,
        &["runs"],
        &format!("config = {r}/nope.toml does not exist; create it or remove the key"),
    );
    body(&format!("store = \"{st}\"\n[env]\nX = \"1\""));
    exit2(&h, &["runs"], "the environment needs its own HOME");
    body(&format!(
        "store = \"{st}\"\ninherit = [\"PATH\", \"HOME\"]\n[env]\nHOME = \"{home}\""
    ));
    exit2(&h, &["runs"], "would inherit HOME");
    body(&format!(
        "store = \"{st}\"\ninherit = [\"CODEX_HOME\"]\n[env]\nHOME = \"{home}\""
    ));
    exit2(&h, &["runs"], "would inherit CODEX_HOME");
    body(&format!(
        "store = \"{st}\"\n[env]\nHOME = \"{home}\"\nRHAND_RUNS_DIR = \"/tmp/x\""
    ));
    exit2(&h, &["runs"], "[env] may not set RHAND_RUNS_DIR; it is rhand-internal launcher plumbing. The run store comes from store =");
    body(&format!("store = \"{st}\"\n[env]\nHOME = \"{r}/nohome\""));
    exit2(&h, &["runs"], "install -d -m 700");
    body(&format!(
        "store = \"{st}\"\n[env]\nHOME = \"{}\"",
        pw().display()
    ));
    exit2(&h, &["runs"], "is your personal home");
    let g = format!(
        "{}/.local/state/rhand/rhand-guard-{}",
        pw().display(),
        uuid()
    );
    body(&format!("store = \"{g}\"\n[env]\nHOME = \"{home}\""));
    exit2(&h, &["runs"], "inside your personal rhand home");
    assert!(!Path::new(&g).exists());
    let _ = hp;
}

#[test]
fn row16_cwd_at_the_passwd_home_is_refused() {
    let h = Host::new();
    h.host(Some(ENVDUMP), "", "");
    let pw = pw();
    let out = h
        .cmd()
        .args([
            "run",
            "-H",
            "envdump",
            "--json",
            "--cwd",
            pw.to_str().unwrap(),
            "hi",
        ])
        .output()
        .unwrap();
    let r = run_json(&out);
    assert_eq!(native_code(&r), "host_cwd_personal", "{r}");
    assert!(
        r["failure"]["message"]
            .as_str()
            .unwrap()
            .contains("is your personal home"),
        "{r}"
    );
    if pw.join(".codex").is_dir() {
        let out = h
            .cmd()
            .args([
                "run",
                "-H",
                "envdump",
                "--json",
                "--cwd",
                pw.join(".codex").to_str().unwrap(),
                "hi",
            ])
            .output()
            .unwrap();
        let r = run_json(&out);
        assert_eq!(native_code(&r), "host_cwd_personal", "{r}");
        assert!(
            r["failure"]["message"]
                .as_str()
                .unwrap()
                .contains("inside your personal codex home"),
            "{r}"
        );
    }
}

#[test]
fn row26_personal_not_found_names_the_host_store() {
    let h = Host::new();
    let out = assert_cmd::Command::new(rhand_bin())
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap())
        .env("RHAND_HOME", &h.store)
        .env("RHAND_NO_USER_CONFIG", "1")
        .current_dir(&h.work)
        .args(["status", "01JNOSUCHRUN"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(
        stderr(&out).contains("repeat with the same RHAND_HOST"),
        "{}",
        stderr(&out)
    );
}

// ---------------------------------------------------------------------------
// T6 + §16.2c: the guard, observed with strace.

fn codex(h: &Host) -> PathBuf {
    h.root.join("codex")
}

fn strace_available() -> bool {
    std::process::Command::new("strace")
        .args(["-f", "-e", "trace=openat", "-o", "/dev/null", "true"])
        .output()
        .is_ok_and(|o| o.status.success())
}

/// Run `rhand <args>` under strace; returns (output, the open-family trace lines). Without
/// strace (or ptrace) the command still runs, untraced, and the trace is `None`: callers keep
/// every exit-code and message assertion and skip only the no-open check (review F3).
fn traced(h: &Host, args: &[&str]) -> (std::process::Output, Option<Vec<String>>) {
    if !strace_available() {
        eprintln!(
            "SKIP no-open check only: strace is missing or ptrace is not permitted, so rhand {args:?} runs untraced; its exit code and message are still asserted"
        );
        let out = h.std_cmd(&rhand_bin()).args(args).output().unwrap();
        return (out, None);
    }
    let log = h.root.join(format!("trace-{}.log", uuid()));
    let out = h
        .std_cmd(Path::new("strace"))
        .args([
            "-f",
            "-qq",
            "-e",
            "trace=open,openat,openat2,creat,mkdir,mkdirat",
            "-o",
        ])
        .arg(&log)
        .arg(rhand_bin())
        .args(args)
        .output()
        .unwrap();
    let lines = std::fs::read_to_string(&log)
        .unwrap_or_default()
        .lines()
        .map(String::from)
        .collect::<Vec<_>>();
    assert!(!lines.is_empty(), "strace produced no trace");
    (out, Some(lines))
}

fn assert_never_touched(trace: &Option<Vec<String>>, needles: &[String]) {
    let Some(trace) = trace else {
        return;
    };
    for n in needles {
        let hits: Vec<&String> = trace.iter().filter(|l| l.contains(n.as_str())).collect();
        assert!(hits.is_empty(), "rhand touched {n}: {hits:#?}");
    }
}

#[test]
fn t6_the_guard_refuses_personal_locators_without_opening_them() {
    let pw = pw();
    let id = uuid();
    let tag = format!("rhand-guard-{id}");
    struct Case {
        name: &'static str,
        env: String,
        setup: Box<dyn Fn(&Host)>,
        needle: &'static str,
    }
    let pwc = pw.clone();
    let tg = tag.clone();
    let cases = vec![
        Case {
            name: "CODEX_HOME inside ~/.codex (does not exist)",
            env: format!("CODEX_HOME = \"{}/.codex/{tag}\"", pw.display()),
            setup: Box::new(|_| {}),
            needle: "inside your personal codex home",
        },
        Case {
            name: "auth.json symlink into ~/.codex",
            env: String::new(),
            setup: Box::new(move |h| {
                std::fs::create_dir_all(codex(h)).unwrap();
                symlink(
                    pwc.join(".codex").join(&tg).join("auth.json"),
                    codex(h).join("auth.json"),
                )
                .unwrap();
            }),
            needle: "is a symlink into your personal codex home",
        },
        Case {
            name: "nested sessions/2026 symlink into ~/.codex/sessions",
            env: String::new(),
            setup: {
                let pw = pw.clone();
                let tag = tag.clone();
                Box::new(move |h| {
                    std::fs::create_dir_all(codex(h).join("sessions")).unwrap();
                    symlink(
                        pw.join(".codex/sessions").join(&tag),
                        codex(h).join("sessions/2026"),
                    )
                    .unwrap();
                })
            },
            needle: "is a symlink into your personal codex home",
        },
        Case {
            name: "dangling link",
            env: String::new(),
            setup: Box::new(|h| {
                std::fs::create_dir_all(codex(h).join("sessions")).unwrap();
                symlink(h.root.join("gone"), codex(h).join("sessions/2025")).unwrap();
            }),
            needle: "cannot be resolved",
        },
        Case {
            name: "MUSE_AUTH_PATH inside ~/.config/muse",
            env: format!("MUSE_AUTH_PATH = \"{}/.config/muse/{tag}\"", pw.display()),
            setup: Box::new(|_| {}),
            needle: "inside your personal muse home",
        },
        Case {
            name: "XDG_DATA_HOME = ~/.local/share (muse data = the anchor)",
            env: format!("XDG_DATA_HOME = \"{}/.local/share\"", pw.display()),
            setup: Box::new(|_| {}),
            needle: "inside your personal muse home",
        },
    ];
    let never: Vec<String> = vec![
        tag.clone(),
        format!("{}/.codex/", pw.display()),
        format!("{}/.config/muse", pw.display()),
        format!("{}/.local/share/muse", pw.display()),
    ];
    for c in cases {
        for verb in [
            &["sessions", "list"][..],
            &["doctor"][..],
            &["run", "-H", "codex", "hi"][..],
        ] {
            let h = Host::new();
            (c.setup)(&h);
            let env = if c.env.is_empty() {
                format!("CODEX_HOME = \"{}\"", codex(&h).display())
            } else {
                c.env.clone()
            };
            h.host(None, "", &env);
            let (out, trace) = traced(&h, verb);
            assert_eq!(
                out.status.code(),
                Some(2),
                "{} / {verb:?}: {}",
                c.name,
                stderr(&out)
            );
            assert!(
                stderr(&out).contains(c.needle),
                "{} / {verb:?}: {}",
                c.name,
                stderr(&out)
            );
            assert_never_touched(&trace, &never);
            assert!(!h.store.exists(), "{}: no store before the guard", c.name);
        }
    }
    assert!(
        !pw.join(".codex").join(&tag).exists(),
        "nothing was created under the passwd home"
    );
}

#[test]
fn s16_2c_a_config_alias_of_the_personal_rhand_config_is_never_opened() {
    let pw = pw();
    let h = Host::new();
    let alias = h.root.join("cfg.toml");
    symlink(pw.join(".config/rhand/config.toml"), &alias).unwrap();
    std::fs::write(
        &h.file,
        format!(
            "store = \"{}\"\nconfig = \"{}\"\n[env]\nHOME = \"{}\"\n",
            h.store.display(),
            alias.display(),
            h.home.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&h.file, std::fs::Permissions::from_mode(0o600)).unwrap();
    for verb in [&["runs"][..], &["doctor"][..]] {
        let (out, trace) = traced(&h, verb);
        assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
        assert!(
            stderr(&out).contains("inside your personal rhand home"),
            "{}",
            stderr(&out)
        );
        assert_never_touched(
            &trace,
            &[".config/rhand/config.toml".into(), "cfg.toml".into()],
        );
    }
}

// ---------------------------------------------------------------------------
// T7a: codex preflight (before spawn, no codex process).

#[test]
fn t7a_codex_preflight_refuses_before_spawn() {
    for (env, cfg, code) in [
        ("", None, "host_not_logged_in"),
        ("CODEX_API_KEY = \"\"", None, "host_not_logged_in"),
        (
            "",
            Some("cli_auth_credentials_store = \"keyring\"\n"),
            "host_keyring_store",
        ),
    ] {
        let h = Host::new();
        let ch = h.root.join("codex");
        std::fs::create_dir_all(&ch).unwrap();
        if let Some(c) = cfg {
            std::fs::write(ch.join("config.toml"), c).unwrap();
        }
        h.host(
            None,
            "",
            &format!(
                "CODEX_HOME = \"{}\"\n{env}{}",
                ch.display(),
                bin_or_stand_in("codex")
            ),
        );
        let t = Instant::now();
        let out = h
            .cmd()
            .args(["run", "-H", "codex", "--json", "hi"])
            .output()
            .unwrap();
        let took = t.elapsed();
        let r = run_json(&out);
        assert_eq!(r["status"], "failed", "{r}");
        assert_eq!(r["failure"]["class"], "auth");
        assert_eq!(native_code(&r), code, "{env} {cfg:?}: {r}");
        assert_eq!(r["failure"]["retryable"], false);
        assert!(took < Duration::from_secs(1), "preflight took {took:?}");
        let dir = Path::new(r["run_dir"].as_str().unwrap());
        assert!(std::fs::read(dir.join("stdout.native")).map_or(true, |b| b.is_empty()));
        let st: Value =
            serde_json::from_slice(&std::fs::read(dir.join("state.json")).unwrap()).unwrap();
        assert!(st["child_pid"].is_null(), "no child was spawned");
        let hint = r["failure_hint"].as_str().unwrap_or("");
        if code == "host_not_logged_in" {
            let msg = r["failure"]["message"].as_str().unwrap();
            assert!(msg.contains("rhand login codex"), "{r}");
            // Agents read this message: login is human-only and interactive.
            assert!(
                msg.contains("A human must run")
                    && msg.contains("once")
                    && msg.contains("interactive")
                    && msg.contains("report the missing login instead of retrying"),
                "{msg}"
            );
            assert!(!msg.contains("Log in once:"), "{msg}");
        }
        assert!(
            hint.contains(&format!("RHAND_HOST={}", h.file.display())),
            "{hint}"
        );
        assert_eq!(r["tags"]["rhand_isolation"], "isolated");
    }
}

/// `[env]` line pointing `RHAND_<H>_BIN` at an existing file when `harness`'s CLI is not on
/// PATH, so a default-suite test that refuses before spawn still runs without it (review F4).
/// With the CLI installed this is empty and the real binary is resolved.
fn bin_or_stand_in(harness: &str) -> String {
    if which(harness).is_some() {
        return String::new();
    }
    eprintln!("NOTE: {harness} is not on PATH; RHAND_{}_BIN points at /bin/false (the test refuses before any spawn)", harness.to_uppercase());
    format!("\nRHAND_{}_BIN = \"/bin/false\"", harness.to_uppercase())
}

fn which(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|p| {
        std::env::split_paths(&p)
            .map(|d| d.join(name))
            .find(|c| c.is_file())
    })
}

// ---------------------------------------------------------------------------
// §16.5, §16.1, T17: refusals of conflicting native flags, the codex root rule.

#[test]
fn s16_5_claude_settings_flags_are_refused_in_every_form() {
    let h = Host::new();
    h.host(
        Some(
            "[presets.withsettings]\nharness = \"claude\"\nextra_args = [\"--settings\", \"{}\"]\n",
        ),
        "",
        &format!(
            "CLAUDE_CONFIG_DIR = \"{}\"{}",
            h.root.join("claude").display(),
            bin_or_stand_in("claude")
        ),
    );
    let out = h
        .cmd()
        .args(["run", "-c", "withsettings", "--json", "hi"])
        .output()
        .unwrap();
    let r = run_json(&out);
    assert_eq!(native_code(&r), "host_settings_conflict", "{r}");
    let msg = r["failure"]["message"].as_str().unwrap();
    assert!(
        msg.contains("extra_args from preset 'withsettings' pass --settings")
            && msg.contains("settings.json, which merges"),
        "{msg}"
    );
    for flag in [
        "--settings={}",
        "--setting-sources",
        "--setting-sources=user",
    ] {
        let out = h
            .cmd()
            .args(["run", "-H", "claude", "--json", "hi", "--", flag])
            .output()
            .unwrap();
        let r = run_json(&out);
        assert_eq!(native_code(&r), "host_settings_conflict", "{flag}: {r}");
        // F2: each flag's message names its own effect.
        let msg = r["failure"]["message"].as_str().unwrap();
        if flag.starts_with("--setting-sources") {
            assert!(
                msg.contains("changes which settings sources claude loads")
                    && !msg.contains("a later --settings wins"),
                "{msg}"
            );
        } else {
            assert!(msg.contains("a later --settings wins"), "{msg}");
        }
    }
}

#[test]
fn t17_codex_from_a_fresh_repo_under_the_passwd_home_passes_the_ancestor_rule() {
    if which("git").is_none() {
        panic!("T17 needs git on PATH to make its fresh repository");
    }
    // Only the temporary Git fixture needs a passwd-home ancestor.
    let h = Host::under(Some(&pw()));
    assert!(h.work.starts_with(pw()));
    let git = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&h.work)
        .status()
        .unwrap();
    assert!(git.success());
    let ch = h.root.join("codex");
    std::fs::create_dir_all(&ch).unwrap();
    h.host(
        None,
        "",
        &format!(
            "CODEX_HOME = \"{}\"{}",
            ch.display(),
            bin_or_stand_in("codex")
        ),
    );
    let out = h
        .cmd()
        .args(["run", "-H", "codex", "--json", "hi"])
        .output()
        .unwrap();
    let r = run_json(&out);
    let personal = pw().join("AGENTS.md").exists() || pw().join("AGENTS.override.md").exists();
    // The real decision on this machine: with no ~/AGENTS.md the ancestor rule allows the run
    // and the preflight (next) refuses it for the missing login; with one, it is refused.
    let want = if personal {
        "host_ancestor_personal"
    } else {
        "host_not_logged_in"
    };
    assert_eq!(native_code(&r), want, "{r}");
    // F8: --worktree moves the working directory too (codex 0.163 `exec --help`).
    for flag in [
        vec!["-C", "/tmp"],
        vec!["-C/tmp"],
        vec!["--cd=/tmp"],
        vec!["--cd", "/tmp"],
        vec!["--worktree"],
        vec!["--worktree=true"],
    ] {
        let out = h
            .cmd()
            .args(["run", "-H", "codex", "--json", "hi", "--"])
            .args(&flag)
            .output()
            .unwrap();
        let r = run_json(&out);
        assert_eq!(native_code(&r), "host_settings_conflict", "{flag:?}: {r}");
        assert!(
            r["failure"]["message"]
                .as_str()
                .unwrap()
                .contains("use rhand's --cwd"),
            "{r}"
        );
    }
}

// ---------------------------------------------------------------------------
// MCP redirect check covers env_unset and RHAND_HOST (§2.4, personal mode too).

#[test]
fn mcp_refuses_routes_that_unset_home_or_set_rhand_host() {
    let h = Host::new();
    let cfg = h.write(
        "config.toml",
        &format!("{ENVDUMP}\n[routes.nohome]\nharness = \"envdump\"\nenv_unset = [\"HOME\"]\n\n[routes.sethost]\nharness = \"envdump\"\nenv = {{ RHAND_HOST = \"/x/host.toml\" }}\n"),
    );
    for (route, needle) in [("nohome", "env_unset HOME"), ("sethost", "env RHAND_HOST")] {
        let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}"#;
        let call = serde_json::json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"rhand_run","arguments":{"harness":"envdump","prompt":"hi","route":route}}});
        let out = assert_cmd::Command::new(rhand_bin())
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap())
            .env("HOME", &h.home)
            .env("RHAND_HOME", &h.store)
            .env("RHAND_CONFIG", &cfg)
            .current_dir(&h.work)
            .arg("mcp")
            .write_stdin(format!("{init}\n{call}\n"))
            .timeout(Duration::from_secs(60))
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        let resp = text
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .find(|r| r["id"] == 2)
            .unwrap_or_else(|| panic!("no response: {}", stderr(&out)));
        let s = resp.to_string();
        assert!(s.contains(needle), "{route}: {s}");
        assert!(
            !h.store.join("runs").exists()
                || std::fs::read_dir(h.store.join("runs")).unwrap().count() == 0,
            "no run was created"
        );
    }
}

// ---------------------------------------------------------------------------
// The built-in constants in host.rs match the adapters (T12's companion).

#[test]
fn builtin_locator_constants_match_the_adapters() {
    use rhand_core::Harness;
    use rhand_runtime::host::{BUILTIN_ANCHORS, BUILTIN_LOCATOR_VARS};
    let adapters: Vec<Box<dyn Harness>> = vec![
        Box::new(rhand_claude::Claude),
        Box::new(rhand_codex::Codex),
        Box::new(rhand_gemini::Gemini),
        Box::new(rhand_agy::Agy),
        Box::new(rhand_muse::Muse),
        Box::new(rhand_api::Api),
        Box::new(rhand_cursor::Cursor),
    ];
    assert!(
        rhand_agy::Agy.home().is_none(),
        "review agy locator coverage when home support changes"
    );
    for a in &adapters {
        for l in a.home().map(|h| h.locators).unwrap_or_default() {
            for e in &l.env {
                assert!(
                    BUILTIN_LOCATOR_VARS.contains(&e.var.as_str()),
                    "{} var {} missing from BUILTIN_LOCATOR_VARS",
                    a.id(),
                    e.var
                );
            }
            // An anchor list entry equal to, or a parent of, every default.
            assert!(
                BUILTIN_ANCHORS
                    .iter()
                    .any(|(u, _)| Path::new(&l.under_home).starts_with(u)),
                "{} default {} is not covered by BUILTIN_ANCHORS",
                a.id(),
                l.under_home
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Live (real CLIs, free): RHAND_LIVE=1 cargo test -p rhand-cli --test e2e_hosted -- --ignored

/// T7b: rejected credentials give native 401 evidence, typed auth, and the hosted hint.
#[test]
#[ignore = "live: real claude + codex, networked, free (rejected keys bill nothing)"]
fn free_t7b_rejected_credentials_are_typed_auth_with_the_hosted_hint() {
    common::require_live("free_t7b_rejected_credentials_are_typed_auth_with_the_hosted_hint");
    for (harness, env) in [
        ("claude", "CLAUDE_CODE_OAUTH_TOKEN = \"bad\""),
        (
            "codex",
            "CODEX_API_KEY = \"sk-FAKE0000000000000000000000000000\"",
        ),
    ] {
        let h = Host::new();
        h.host(
            None,
            "",
            &format!(
                "CLAUDE_CONFIG_DIR = \"{}\"\nCODEX_HOME = \"{}\"\n{env}",
                h.root.join("claude").display(),
                h.root.join("codex").display()
            ),
        );
        std::fs::create_dir_all(h.root.join("codex")).unwrap();
        let out = h
            .cmd()
            .timeout(Duration::from_secs(120))
            .args(["run", "-H", harness, "--json", "Reply OK"])
            .args(if harness == "codex" {
                &["--", "--skip-git-repo-check"][..]
            } else {
                &[][..]
            })
            .output()
            .unwrap();
        let r = run_json(&out);
        assert_eq!(r["status"], "failed", "{harness}: {r}");
        assert_eq!(r["failure"]["class"], "auth", "{harness}: {r}");
        let native = std::fs::read_to_string(
            Path::new(r["run_dir"].as_str().unwrap()).join("stdout.native"),
        )
        .unwrap_or_default()
            + &std::fs::read_to_string(
                Path::new(r["run_dir"].as_str().unwrap()).join("stderr.native"),
            )
            .unwrap_or_default();
        assert!(
            native.contains("401"),
            "{harness}: no native 401 evidence: {native}"
        );
        assert!(
            r["failure_hint"]
                .as_str()
                .unwrap_or("")
                .contains(&format!("RHAND_HOST={}", h.file.display())),
            "{harness}: {r}"
        );
        common::live_report(
            "free_t7b",
            serde_json::json!({"harness": harness, "class": r["failure"]["class"]}),
        );
    }
}

/// §16.3: a no-login hosted codex run with `--oss` is not refused by the preflight.
#[test]
#[ignore = "live: real codex, local provider, free"]
fn free_s16_3_codex_oss_is_not_refused_by_the_preflight() {
    common::require_live("free_s16_3_codex_oss_is_not_refused_by_the_preflight");
    let h = Host::new();
    let ch = h.root.join("codex");
    std::fs::create_dir_all(&ch).unwrap();
    h.host(None, "", &format!("CODEX_HOME = \"{}\"", ch.display()));
    let out = h
        .cmd()
        .args([
            "run",
            "-H",
            "codex",
            "--timeout",
            "30",
            "--json",
            "hi",
            "--",
            "--oss",
            "--skip-git-repo-check",
        ])
        .output()
        .unwrap();
    let r = run_json(&out);
    // Codex's own outcome is whatever it is; only the preflight's absence is asserted.
    assert!(!native_code(&r).starts_with("host_"), "{r}");
}

/// T13: codex sees no personal skills root in a hosted environment.
#[test]
#[ignore = "live: real codex debug prompt-input, free"]
fn free_t13_codex_prompt_has_no_personal_skills() {
    common::require_live("free_t13_codex_prompt_has_no_personal_skills");
    let h = Host::new();
    let ch = h.root.join("codex");
    std::fs::create_dir_all(&ch).unwrap();
    h.host(
        Some("[harnesses.codexprompt]\nbin = \"codex\"\nargs = [\"debug\", \"prompt-input\"]\nprompt = \"arg\"\noutput = \"text\"\nsuccess = \"exit_code\"\n"),
        "",
        &format!("CODEX_HOME = \"{}\"", ch.display()),
    );
    let out = h
        .cmd()
        .args(["run", "-H", "codexprompt", "--json", "hello"])
        .output()
        .unwrap();
    let r = run_json(&out);
    assert_eq!(r["status"], "succeeded", "{r}");
    let text = r["final_text"].as_str().unwrap();
    assert!(text.contains("hello"), "the prompt input was printed");
    let personal = format!("{}/.agents/skills", pw().display());
    assert!(
        !text.contains(&personal),
        "personal skills root in the hosted prompt"
    );
}

/// T14: built-in Muse echo with an explicit sandbox opt-out opens nothing personal.
#[test]
#[ignore = "live: real muse --provider echo, offline, free"]
fn free_t14_muse_echo_hosted_opens_nothing_personal() {
    common::require_live("free_t14_muse_echo_hosted_opens_nothing_personal");
    if !strace_available() {
        panic!("T14 needs strace");
    }
    let h = Host::new();
    h.host(None, "", &format!("MUSE_NO_AUTO_UPDATE = \"1\"\nXDG_CONFIG_HOME = \"{0}/xdg-config\"\nXDG_DATA_HOME = \"{0}/xdg-data\"", h.root.display()));
    let (out, trace) = traced(
        &h,
        &[
            "run",
            "-H",
            "muse",
            "--disable-sandbox",
            "--json",
            "say hi",
            "--",
            "--provider",
            "echo",
        ],
    );
    let trace = trace.expect("T14 needs strace");
    let r = run_json(&out);
    assert_eq!(r["status"], "succeeded", "{r} {}", stderr(&out));
    let pw = pw();
    let opened: Vec<&String> = trace
        .iter()
        .filter(|l| !l.contains("ENOENT"))
        .filter(|l| {
            [
                ".agents",
                ".claude",
                ".codex",
                ".config/muse",
                ".local/share/muse",
            ]
            .iter()
            .any(|d| l.contains(&format!("\"{}/{d}", pw.display())))
        })
        .collect();
    assert!(opened.is_empty(), "muse opened personal paths: {opened:#?}");
    let attempted: Vec<&String> = trace
        .iter()
        .filter(|l| {
            [
                ".agents",
                ".claude",
                ".codex",
                ".config/muse",
                ".local/share/muse",
            ]
            .iter()
            .any(|d| l.contains(&format!("\"{}/{d}", pw.display())))
        })
        .collect();
    assert!(
        attempted.is_empty(),
        "muse tried personal paths: {attempted:#?}"
    );
    assert_eq!(
        r["tags"]["rhand_isolation"],
        "unverified:ancestor instructions not verified for muse"
    );
}

/// T15: claude `/context` (free, unauthenticated) with cwd under the passwd home: the personal
/// ancestor files are excluded, the project's CLAUDE.md loads, the host's own exclude applies.
#[test]
#[ignore = "live: real claude /context, unauthenticated, free"]
fn free_t15_claude_ancestor_exclusion_in_context() {
    common::require_live("free_t15_claude_ancestor_exclusion_in_context");
    let pw = pw();
    // Exercise real home ancestors even when the checkout lives on another filesystem.
    let h = Host::under(Some(&pw));
    assert!(h.work.starts_with(&pw));
    std::fs::write(h.work.join("CLAUDE.md"), "Project instructions for T15.\n").unwrap();
    std::fs::write(
        h.work.join("CLAUDE.local.md"),
        "Host-excluded local file.\n",
    )
    .unwrap();
    let cc = h.root.join("claude");
    std::fs::create_dir_all(&cc).unwrap();
    let host_excluded = h.work.join("CLAUDE.local.md");
    std::fs::write(
        cc.join("settings.json"),
        serde_json::json!({"claudeMdExcludes": [host_excluded]}).to_string(),
    )
    .unwrap();
    h.host(
        None,
        "",
        &format!("CLAUDE_CONFIG_DIR = \"{}\"", cc.display()),
    );
    let out = h
        .cmd()
        .args([
            "run",
            "-H",
            "claude",
            "--json",
            "/context",
            "--",
            "--strict-mcp-config",
            "--mcp-config",
            "{\"mcpServers\":{}}",
        ])
        .output()
        .unwrap();
    let r = run_json(&out);
    assert_eq!(r["status"], "succeeded", "{r} {}", stderr(&out));
    let text = r["final_text"].as_str().unwrap();
    let project = format!("| {} |", h.work.join("CLAUDE.md").display());
    assert!(text.contains(&project), "project CLAUDE.md listed: {text}");
    for personal in [
        "CLAUDE.md",
        ".claude/CLAUDE.md",
        ".claude/rules",
        "AGENTS.md",
        ".agents/",
    ] {
        let p = format!("{}/{personal}", pw.display());
        let short = format!("~/{personal}");
        assert!(
            !text.contains(&p) && !text.contains(&short),
            "{p} still listed: {text}"
        );
    }
    assert!(
        !text.contains("CLAUDE.local.md"),
        "the host's own exclude applied: {text}"
    );
    let tag: Vec<String> =
        serde_json::from_str(r["tags"]["rhand_ancestor_excludes"].as_str().unwrap()).unwrap();
    assert!(
        tag.contains(&format!("{}/.claude/**", pw.display())),
        "{tag:?}"
    );
    assert_eq!(r["tags"]["rhand_isolation"], "isolated");
    common::live_report("free_t15", serde_json::json!({"excludes": tag}));
}

// ---------------------------------------------------------------------------
// Review fixes (security read H2S-*, conformance F*).

/// H2S-H1: a pre-existing `store/runs` (or `store/index`) link into a personal anchor is refused
/// before the store is touched. Targets are non-existent paths inside the real anchor.
#[test]
fn h2s_h1_a_store_runs_link_into_an_anchor_is_refused() {
    let pw = pw();
    for sub in ["runs", "index"] {
        let h = Host::new();
        std::fs::create_dir_all(&h.store).unwrap();
        std::fs::set_permissions(&h.store, std::fs::Permissions::from_mode(0o700)).unwrap();
        let target = pw
            .join(".local/state/rhand")
            .join(sub)
            .join(format!("rhand-guard-{}", uuid()));
        symlink(&target, h.store.join(sub)).unwrap();
        h.host(Some(ENVDUMP), "", "");
        for verb in [&["runs"][..], &["run", "-H", "envdump", "--json", "hi"][..]] {
            let (out, trace) = traced(&h, verb);
            assert_eq!(
                out.status.code(),
                Some(2),
                "{sub} {verb:?}: {}",
                stderr(&out)
            );
            assert!(
                stderr(&out).contains(&format!("store {sub} = "))
                    && stderr(&out).contains("inside your personal rhand home"),
                "{sub} {verb:?}: {}",
                stderr(&out)
            );
            assert_never_touched(&trace, &[target.display().to_string()]);
        }
        assert!(
            !target.exists(),
            "nothing was created in the personal store"
        );
    }
}

/// H2S-M1: a dangling link anywhere in a locator's ancestry fails closed; an ordinary missing
/// tail under a real directory is still allowed.
#[test]
fn h2s_m1_a_dangling_link_in_a_locator_parent_fails_closed() {
    let h = Host::new();
    symlink(h.root.join("missing"), h.root.join("dangling")).unwrap();
    h.host(
        None,
        "",
        &format!("CODEX_HOME = \"{}\"", h.root.join("dangling/sub").display()),
    );
    let out = h.cmd().arg("runs").output().unwrap();
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("does not resolve")
            && stderr(&out).contains("refuses what it cannot check"),
        "{}",
        stderr(&out)
    );
    let h = Host::new();
    h.host(
        None,
        "",
        &format!("CODEX_HOME = \"{}\"", h.root.join("not-yet/sub").display()),
    );
    let out = h.cmd().arg("runs").output().unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "an ordinary missing tail is allowed: {}",
        stderr(&out)
    );
}

/// H2S-M2: a declared harness cannot vouch for its own ancestor behavior, under its own id or
/// a built-in's.
#[test]
fn h2s_m2_declared_ancestors_cannot_buy_isolated() {
    for id in ["envdump", "claude"] {
        let h = Host::new();
        h.host(
            Some(&format!("[harnesses.{id}]\nbin = \"env\"\noutput = \"text\"\nsuccess = \"exit_code\"\n[harnesses.{id}.home]\nlocators = [{{ kind = \"config\", under_home = \".test-home\", depth = 1 }}]\nancestors = {{ from_git_root = false, files = [] }}\n")),
            "",
            "",
        );
        let out = h
            .cmd()
            .args(["run", "-H", id, "--json", "hi"])
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(2),
            "{id}: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        assert!(
            stderr(&out).contains("`home.ancestors` cannot be declared"),
            "{id}: {}",
            stderr(&out)
        );
    }
    // Without ancestors, the declared harness runs and is labelled unverified.
    let h = Host::new();
    h.host(
        Some("[harnesses.envdump]\nbin = \"env\"\noutput = \"text\"\nsuccess = \"exit_code\"\n[harnesses.envdump.home]\nlocators = [{ kind = \"config\", under_home = \".test-home\", depth = 1 }]\n"),
        "",
        "",
    );
    let r = run_json(
        &h.cmd()
            .args(["run", "-H", "envdump", "--json", "hi"])
            .output()
            .unwrap(),
    );
    assert_eq!(r["status"], "succeeded", "{r}");
    assert_eq!(
        r["tags"]["rhand_isolation"],
        "unverified:ancestor instructions not verified for envdump"
    );
}

/// H2S-M3: the codex keyring refusal follows argv credential-store overrides; a `file`
/// override is honored.
#[test]
fn h2s_m3_codex_keyring_override_in_argv_is_refused() {
    let run = |base: Option<&str>, auth: bool, args: &[&str]| -> Value {
        let h = Host::new();
        let ch = h.root.join("codex");
        std::fs::create_dir_all(&ch).unwrap();
        if let Some(b) = base {
            std::fs::write(ch.join("config.toml"), b).unwrap();
        }
        if auth {
            // An empty marker: only stat-ed by the preflight, never read.
            std::fs::write(ch.join("auth.json"), "").unwrap();
        }
        h.host(
            None,
            "",
            &format!(
                "CODEX_HOME = \"{}\"{}",
                ch.display(),
                bin_or_stand_in("codex")
            ),
        );
        let out = h
            .cmd()
            .args(["run", "-H", "codex", "--json", "hi", "--"])
            .args(args)
            .output()
            .unwrap();
        run_json(&out)
    };
    for args in [
        &["-c", "cli_auth_credentials_store=\"keyring\""][..],
        &["--config=cli_auth_credentials_store=\"auto\""][..],
        &["-ccli_auth_credentials_store=keyring"][..],
        &["--config", "cli_auth_credentials_store=auto"][..],
    ] {
        let r = run(None, true, args);
        assert_eq!(native_code(&r), "host_keyring_store", "{args:?}: {r}");
        assert!(
            r["failure"]["message"]
                .as_str()
                .unwrap()
                .contains("in this run's extra_args"),
            "{r}"
        );
    }
    // Base config says keyring, argv says file: the override is honored, so the preflight
    // goes on to the (missing) login instead of refusing for keyring.
    let r = run(
        Some("cli_auth_credentials_store = \"keyring\"\n"),
        false,
        &["-c", "cli_auth_credentials_store=\"file\""],
    );
    assert_eq!(native_code(&r), "host_not_logged_in", "{r}");
}

/// F1: rhand's own paths are re-checked once declared harnesses' defaults are anchors.
#[test]
fn f1_store_inside_a_declared_harness_default_is_refused() {
    let pw = pw();
    let tool = format!(".rhand-guard-{}", uuid());
    let store = pw.join(&tool).join("store");
    let h = Host::new();
    let cfg = h.write(
        "config.toml",
        &format!("{ENVDUMP}\n[harnesses.xtool]\nbin = \"env\"\noutput = \"text\"\nsuccess = \"exit_code\"\n[harnesses.xtool.home]\nlocators = [{{ kind = \"config\", under_home = \"{tool}\", depth = 1 }}]\n"),
    );
    h.write(
        "host.toml",
        &format!(
            "store = \"{}\"\nconfig = \"{}\"\n[env]\nHOME = \"{}\"\n",
            store.display(),
            cfg.display(),
            h.home.display()
        ),
    );
    let out = h.cmd().arg("runs").output().unwrap();
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("inside your personal xtool home"),
        "{}",
        stderr(&out)
    );
    assert!(
        !pw.join(&tool).exists(),
        "nothing was created under the passwd home"
    );
}

// ---------------------------------------------------------------------------
// Hosted-mode first-time-agent fixes (a fresh agent run through the hosted setup).

/// An agent that names an undeclared harness in hosted mode is told how to declare it there:
/// in the host file's `config`, never in the operator's `~/.config/rhand`.
#[test]
fn uat1_unknown_harness_in_hosted_mode_points_at_the_host_config_not_the_personal_one() {
    // No `config` key in the host file: say to add one.
    let h = Host::new();
    h.host(None, "", "");
    let out = h
        .cmd()
        .args(["describe", "-H", "ghostcli", "hi"])
        .output()
        .unwrap();
    let e = stderr(&out);
    assert_eq!(out.status.code(), Some(2), "{e}");
    assert!(e.contains("unknown harness 'ghostcli'"), "{e}");
    assert!(
        e.contains("sets no `config`") && e.contains("add `config = \"/abs/path/config.toml\"`"),
        "{e}"
    );
    assert!(e.contains(&h.file.display().to_string()), "{e}");
    assert!(e.contains("rhand list harnesses --template"), "{e}");
    for stale in ["~/.config/rhand", "$RHAND_CONFIG"] {
        assert!(!e.contains(stale), "hosted message still says {stale}: {e}");
    }

    // A `config` key: name that file.
    let h = Host::new();
    h.host(Some(ENVDUMP), "", "");
    let cfg = h.root.join("config.toml");
    let out = h
        .cmd()
        .args(["describe", "-H", "ghostcli", "hi"])
        .output()
        .unwrap();
    let e = stderr(&out);
    assert_eq!(out.status.code(), Some(2), "{e}");
    assert!(
        e.contains(&format!("in {}", cfg.display())) && e.contains("host file's `config`"),
        "{e}"
    );
    assert!(e.contains("rhand list harnesses --template"), "{e}");
    for stale in ["~/.config/rhand", "$RHAND_CONFIG", "sets no `config`"] {
        assert!(!e.contains(stale), "hosted message still says {stale}: {e}");
    }

    // The template an agent is pointed at does not send it to the personal path either.
    let out = h
        .cmd()
        .args(["list", "harnesses", "--template"])
        .output()
        .unwrap();
    let t = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(t.contains("host file's `config`"), "{t}");
    assert!(
        !t.lines().take(3).any(|l| l.contains("~/.config/rhand")),
        "{t}"
    );
}

/// `docs/EMBEDDING.md` §2 shows `config` in the minimal host file or says declared harnesses
/// need it (an agent reads that page before writing its first host file).
#[test]
fn uat1_embedding_doc_says_declared_harnesses_need_a_config_key() {
    let doc = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/EMBEDDING.md"),
    )
    .unwrap();
    let s2 = doc.split("\n## 3.").next().unwrap().to_lowercase();
    assert!(
        s2.contains("declared harness") && s2.contains("`config`"),
        "EMBEDDING.md §2 must say declared harnesses need a `config` key"
    );
}

/// `RHAND_NO_USER_CONFIG=1` disables an explicit `RHAND_CONFIG` too (pre-existing, kept); the
/// unknown-harness message says so instead of pointing at a file that is not read.
#[test]
fn uat3_no_user_config_flag_is_named_when_it_hides_an_explicit_rhand_config() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("config.toml");
    std::fs::write(&cfg, ENVDUMP.replace("envdump", "ghostcli")).unwrap();
    let run = |no_user: bool| {
        let mut c = std::process::Command::new(rhand_bin());
        c.env_clear()
            .env("PATH", std::env::var("PATH").unwrap())
            .env("HOME", dir.path())
            .env("RHAND_HOME", dir.path().join("store"))
            .env("RHAND_CONFIG", &cfg)
            .current_dir(dir.path())
            .args(["describe", "-H", "ghostcli", "hi"]);
        if no_user {
            c.env("RHAND_NO_USER_CONFIG", "1");
        }
        c.output().unwrap()
    };
    // Control: the config is read and declares the harness.
    let ok = run(false);
    assert!(ok.status.success(), "{}", stderr(&ok));
    let out = run(true);
    let e = stderr(&out);
    assert_eq!(out.status.code(), Some(2), "{e}");
    assert!(
        e.contains(
            "RHAND_NO_USER_CONFIG=1 is set, so no user config file (including $RHAND_CONFIG) is read"
        ),
        "{e}"
    );
    // Without the flag the unknown-harness text must not claim it.
    let plain = std::process::Command::new(rhand_bin())
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap())
        .env("HOME", dir.path())
        .env("RHAND_HOME", dir.path().join("store"))
        .env("RHAND_CONFIG", &cfg)
        .current_dir(dir.path())
        .args(["describe", "-H", "other", "hi"])
        .output()
        .unwrap();
    assert!(
        !stderr(&plain).contains("RHAND_NO_USER_CONFIG"),
        "{}",
        stderr(&plain)
    );
}

/// `rhand --help` and the agent guide both state the same gotcha.
#[test]
fn uat3_help_and_guide_say_the_flag_disables_rhand_config() {
    let out = std::process::Command::new(rhand_bin())
        .env_clear()
        .arg("--help")
        .output()
        .unwrap();
    let help = String::from_utf8_lossy(&out.stdout);
    assert!(
        help.contains("RHAND_NO_USER_CONFIG=1 (built-ins only; also ignores RHAND_CONFIG)"),
        "{help}"
    );
    let guide =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("AGENT-GUIDE.md"))
            .unwrap();
    assert!(
        guide.contains("`RHAND_NO_USER_CONFIG=1` also disables an explicit `RHAND_CONFIG`"),
        "AGENT-GUIDE gotchas must say RHAND_NO_USER_CONFIG=1 disables RHAND_CONFIG"
    );
}

/// The login hint is read by agents: it must say a human runs the interactive login and an
/// agent reports the missing login rather than retrying.
#[test]
fn uat4_login_hint_tells_an_agent_to_report_not_retry() {
    let h = Host::new();
    let ch = h.root.join("codex");
    std::fs::create_dir_all(&ch).unwrap();
    h.host(
        None,
        "",
        &format!(
            "CODEX_HOME = \"{}\"\n{}",
            ch.display(),
            bin_or_stand_in("codex")
        ),
    );
    let out = h
        .cmd()
        .args(["run", "-H", "codex", "--json", "hi"])
        .output()
        .unwrap();
    let r = run_json(&out);
    assert_eq!(native_code(&r), "host_not_logged_in", "{r}");
    let hint = r["failure_hint"].as_str().unwrap_or("");
    assert!(
        hint.contains("a human must run")
            && hint.contains("interactive")
            && hint.contains("report the missing login instead of retrying"),
        "{hint}"
    );
    assert!(
        hint.contains(&format!(
            "`RHAND_HOST={} rhand login codex`",
            h.file.display()
        )),
        "the command stays in the hint: {hint}"
    );
}

/// A host file that is already yours but group/world-writable needs `chmod 600` only; `chown`
/// is suggested only when the owner differs.
#[test]
fn uat5_host_file_mode_message_suggests_chown_only_when_the_owner_differs() {
    let h = Host::new();
    h.host(None, "", "");
    std::fs::set_permissions(&h.file, std::fs::Permissions::from_mode(0o666)).unwrap();
    let out = h.cmd().arg("runs").output().unwrap();
    let e = stderr(&out);
    assert_eq!(out.status.code(), Some(2), "{e}");
    assert!(
        e.contains(&format!("chmod 600 {}", h.file.display())),
        "{e}"
    );
    assert!(!e.contains("chown"), "owner already matches: {e}");
    assert!(!e.contains("&&"), "{e}");

    // A root-owned file (read-only here, never modified): both are suggested.
    let mut p = h.p();
    p.insert("RHAND_HOST".into(), "/etc/passwd".into());
    let out = h.cmd_with(&p).arg("runs").output().unwrap();
    let e = stderr(&out);
    if std::fs::metadata("/etc/passwd").unwrap().uid() != unsafe { libc::geteuid() } {
        assert_eq!(out.status.code(), Some(2), "{e}");
        assert!(
            e.contains("chown") && e.contains("chmod 600 /etc/passwd"),
            "{e}"
        );
    }
}

#[test]
fn resume_snapshot_does_not_read_settings_from_a_host_refused_locator() {
    let h = Host::new();
    h.host(None, "", "RHAND_CLAUDE_BIN = '/bin/false'");
    let settings = h.write(
        "rejected-native/settings.json",
        "{\"permissions\":{\"defaultMode\":\"plan\"}}",
    );
    let overlay = format!("CLAUDE_CONFIG_DIR={}", settings.parent().unwrap().display());
    let (out, trace) = traced(
        &h,
        &["run", "-H", "claude", "--json", "--env", &overlay, "hi"],
    );
    let result = run_json(&out);
    assert_eq!(native_code(&result), "host_locator_override", "{result}");
    assert_never_touched(&trace, &[settings.display().to_string()]);
}
