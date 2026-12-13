//! E2E: `rhand login` and the hosted `doctor` block (hosted DESIGN §4, §5 rows 24-25, §9 T8 and
//! T16) through the real `rhand` binary.
//!
//! All real: declared harnesses whose binaries are real system tools (`sh`), and (behind
//! `RHAND_LIVE=1`, `free_` names) the real claude and codex status commands, which are free and
//! exit 1 in an empty home. No rhand-mock anywhere in this file. No test runs a real login,
//! touches the passwd home, or makes a paid call: every home here is a temp directory.

mod common;

use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// One hosted environment in a temp dir (outside the passwd home).
struct Host {
    _dir: tempfile::TempDir,
    root: PathBuf,
    home: PathBuf,
    file: PathBuf,
}

impl Host {
    fn new() -> Host {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let home = root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
        Host {
            file: root.join("host.toml"),
            _dir: dir,
            root,
            home,
        }
    }

    /// Write `config.toml` and the host file (`store`, `config`, `[env] HOME` + `env`).
    fn host(&self, config: &str, top: &str, env: &str) {
        let cfg = self.root.join("config.toml");
        std::fs::write(&cfg, config).unwrap();
        let body = format!(
            "store = \"{}\"\nconfig = \"{}\"\n{top}\n[env]\nHOME = \"{}\"\n{env}\n",
            self.root.join("store").display(),
            cfg.display(),
            self.home.display()
        );
        std::fs::write(&self.file, body).unwrap();
        std::fs::set_permissions(&self.file, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    /// The caller's env P: PATH and RHAND_HOST, plus `extra`.
    fn cmd(&self, extra: &[(&str, &str)]) -> assert_cmd::Command {
        let mut c = assert_cmd::Command::new(common::rhand_bin());
        c.env_clear()
            .env("PATH", std::env::var("PATH").unwrap())
            .env("RHAND_HOST", &self.file)
            .envs(extra.iter().copied())
            .current_dir(&self.root)
            .timeout(Duration::from_secs(90));
        c
    }
}

fn stdout(o: &std::process::Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}
fn stderr(o: &std::process::Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

/// A declared harness `loginh` (bin `sh`): its login writes env, cwd and args into HOME and
/// exits 7; its status prints two lines and exits 0.
const LOGINH: &str = r#"
[harnesses.loginh]
bin = "sh"
output = "text"
success = "exit_code"
[harnesses.loginh.home]
login_args = ["-c", "env > \"$HOME/login.env\"; pwd > \"$HOME/login.cwd\"; printf '%s\\n' \"$0\" \"$@\" > \"$HOME/login.args\"; exit 7"]
status_args = ["-c", "echo status-first-line; echo second-line"]
[[harnesses.loginh.home.locators]]
kind = "auth_file"
under_home = ".loginh/auth.json"
depth = 0
env = [{ var = "LOGINH_HOME", under = "auth.json" }]
[[harnesses.loginh.home.locators]]
kind = "config"
under_home = ".loginh"
depth = 1
env = [{ var = "LOGINH_HOME" }]
[harnesses.nologin]
bin = "sh"
output = "text"
success = "exit_code"
"#;

fn env_names(text: &str) -> BTreeMap<String, String> {
    text.lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

// ---------------------------------------------------------------------------
// T16: rhand login mechanics.

#[test]
fn t16_login_runs_in_e_plus_display_names_and_mirrors_the_exit() {
    let h = Host::new();
    let lh = h.root.join("lh");
    h.host(
        LOGINH,
        "",
        &format!(
            "LOGINH_HOME = \"{}\"\nDISPLAY = \"declared:1\"\n",
            lh.display()
        ),
    );
    assert!(!lh.exists(), "the auth directory starts missing");
    let out = h
        .cmd(&[
            ("DISPLAY", ":0"),
            ("BROWSER", "my-browser"),
            ("WAYLAND_DISPLAY", "wayland-9"),
            ("XDG_RUNTIME_DIR", "/run/user/test"),
            ("FOO", "leak"),
            ("ANTHROPIC_API_KEY", "sk-ant-FAKE"),
        ])
        .args(["login", "loginh", "--", "first", "second"])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(7),
        "native exit mirrored: {}",
        stderr(&out)
    );

    let env = env_names(&std::fs::read_to_string(h.home.join("login.env")).unwrap());
    assert_eq!(
        env["DISPLAY"], "declared:1",
        "a declared name is never overridden"
    );
    assert_eq!(env["BROWSER"], "my-browser");
    assert_eq!(env["WAYLAND_DISPLAY"], "wayland-9");
    assert_eq!(env["XDG_RUNTIME_DIR"], "/run/user/test");
    assert_eq!(env["HOME"], h.home.to_str().unwrap());
    assert_eq!(env["LOGINH_HOME"], lh.to_str().unwrap());
    assert_eq!(env["RHAND_HOST"], h.file.to_str().unwrap());
    let allowed: BTreeSet<&str> = [
        "PATH",
        "HOME",
        "LOGINH_HOME",
        "DISPLAY",
        "BROWSER",
        "WAYLAND_DISPLAY",
        "XDG_RUNTIME_DIR",
        "PWD",
        "OLDPWD",
        "_",
        "SHLVL",
    ]
    .into();
    for name in env.keys() {
        assert!(
            allowed.contains(name.as_str()) || name.starts_with("RHAND_"),
            "login ran with {name}, which is neither E nor a display name: {env:?}"
        );
    }
    assert!(!env.contains_key("FOO") && !env.contains_key("ANTHROPIC_API_KEY"));

    let cwd = std::fs::read_to_string(h.home.join("login.cwd")).unwrap();
    assert_eq!(Path::new(cwd.trim()), h.home, "cwd is the declared HOME");
    let args = std::fs::read_to_string(h.home.join("login.args")).unwrap();
    assert_eq!(
        args, "first\nsecond\n",
        "args after -- reach the native login"
    );

    let mode = std::fs::metadata(&lh).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o700, "auth directory created 0700");

    let o = stdout(&out);
    assert!(
        o.contains("loginh login status: logged in: status-first-line"),
        "{o}"
    );
    assert!(!o.contains("second-line"), "only the first line: {o}");
}

#[test]
fn t16_login_mirrors_a_zero_exit_too() {
    let h = Host::new();
    h.host(
        &LOGINH.replace("exit 7", "exit 0"),
        "",
        &format!("LOGINH_HOME = \"{}\"\n", h.root.join("lh").display()),
    );
    let out = h.cmd(&[]).args(["login", "loginh"]).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
}

#[test]
fn t16_personal_mode_login_exits_2_with_the_native_command_and_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let before: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
    assert!(before.is_empty());
    let out = assert_cmd::Command::new(common::rhand_bin())
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap())
        .env("HOME", dir.path())
        .env("RHAND_NO_USER_CONFIG", "1")
        .current_dir(dir.path())
        .args(["login", "claude"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let e = stderr(&out);
    assert!(
        e.contains("hosted environment (RHAND_HOST)") && e.contains("claude auth login"),
        "{e}"
    );
    assert_eq!(
        std::fs::read_dir(dir.path()).unwrap().count(),
        0,
        "personal mode wrote nothing"
    );
}

#[test]
fn t16_harness_without_a_login_command_exits_2_with_the_teaching_message() {
    let h = Host::new();
    h.host(LOGINH, "", "");
    for (harness, needle) in [
        ("nologin", "[harnesses.nologin] home table"),
        ("api", "keys come from routes"),
        ("cursor", "own CLI"),
        ("nonesuch", "nonesuch"),
    ] {
        let out = h.cmd(&[]).args(["login", harness]).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{harness}: {}", stderr(&out));
        assert!(stderr(&out).contains(needle), "{harness}: {}", stderr(&out));
    }
}

/// H3 review F1: a native status line that echoes part of a key is never printed, by `login`
/// or by hosted `doctor` (text and JSON).
#[test]
fn status_lines_never_print_key_fragments() {
    const KEYED: &str = r#"
[harnesses.keyed]
bin = "sh"
output = "text"
success = "exit_code"
[harnesses.keyed.home]
login_args = ["-c", "exit 0"]
status_args = ["-c", "echo 'Logged in using an API key - sk-proj-***12345'"]
"#;
    let h = Host::new();
    h.host(KEYED, "", "");
    let login = h.cmd(&[]).args(["login", "keyed"]).output().unwrap();
    let doctor = h.cmd(&[]).arg("doctor").output().unwrap();
    let json = h.cmd(&[]).args(["doctor", "--json"]).output().unwrap();
    for (what, o) in [
        ("login", &login),
        ("doctor", &doctor),
        ("doctor --json", &json),
    ] {
        let text = stdout(o);
        assert!(
            text.contains("Logged in using an API key"),
            "{what}: {text}"
        );
        assert!(
            !text.contains("12345") && !text.contains("sk-proj"),
            "{what} printed a key fragment: {text}"
        );
    }
    assert!(stdout(&login)
        .contains("keyed login status: logged in: Logged in using an API key - sk-<redacted>"));
}

/// H3 review F2: a locator inside a personal anchor is refused before `login` creates or
/// spawns anything. The path does not exist (DESIGN §9.1); nothing is created under the real home.
#[test]
fn login_refuses_a_locator_inside_a_personal_anchor_and_creates_nothing() {
    let h = Host::new();
    let pw = common_pw();
    let anchor = pw.join(".loginh");
    let guard = anchor.join(format!(
        "rhand-guard-{}-{}",
        std::process::id(),
        h.root.display().to_string().len()
    ));
    assert!(
        !anchor.exists(),
        "precondition: the synthetic anchor does not exist"
    );
    h.host(
        LOGINH,
        "",
        &format!("LOGINH_HOME = \"{}\"\n", guard.display()),
    );
    let out = h.cmd(&[]).args(["login", "loginh"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    assert!(stderr(&out).contains("personal"), "{}", stderr(&out));
    assert!(
        !anchor.exists(),
        "nothing was created under the personal home"
    );
    assert!(
        !h.home.join("login.env").exists(),
        "the native login never ran"
    );
}

#[test]
fn login_help_names_the_hosted_contract() {
    let out = assert_cmd::Command::new(common::rhand_bin())
        .env_clear()
        .args(["login", "--help"])
        .output()
        .unwrap();
    let o = stdout(&out);
    assert!(out.status.success());
    assert!(
        o.contains("hosted environment")
            && o.contains("personal mode")
            && o.contains("--device-auth"),
        "{o}"
    );
}

// ---------------------------------------------------------------------------
// Hosted doctor, free parts: declared harnesses with real `sh` status commands.

const DOC_CFG: &str = r#"
[harnesses.stat_ok]
bin = "sh"
output = "text"
success = "exit_code"
[harnesses.stat_ok.home]
status_args = ["-c", "echo Logged in as someone"]
[[harnesses.stat_ok.home.locators]]
kind = "config"
under_home = ".stat_ok"
depth = 1
env = [{ var = "STAT_HOME" }]
[harnesses.stat_no]
bin = "sh"
output = "text"
success = "exit_code"
[harnesses.stat_no.home]
status_args = ["-c", "echo >&2 'WARNING: noise'; echo 'No credentials' >&2; exit 1"]
[harnesses.stat_none]
bin = "sh"
output = "text"
success = "exit_code"
[harnesses.stat_slow]
bin = "sh"
output = "text"
success = "exit_code"
[harnesses.stat_slow.home]
status_args = ["-c", "sleep 30"]
"#;

#[test]
fn hosted_doctor_shows_host_block_locators_and_login_rows() {
    let h = Host::new();
    let sh = h.root.join("stat");
    h.host(
        DOC_CFG,
        "inherit = [\"PATH\", \"NOT_SET_ANYWHERE\", \"FOO_*\"]",
        &format!("STAT_HOME = \"{}\"\nZED = \"z\"\n", sh.display()),
    );
    let started = Instant::now();
    let out = h.cmd(&[("FOO_A", "1")]).arg("doctor").output().unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(25),
        "the 5 s status cap held"
    );
    let o = stdout(&out);
    assert!(out.status.code() == Some(0), "{o}\n{}", stderr(&out));
    assert!(
        o.contains(&format!("  file:     {}", h.file.display())),
        "{o}"
    );
    assert!(
        o.contains(&format!("  store:    {}", h.root.join("store").display())),
        "{o}"
    );
    assert!(
        o.contains(&format!("  HOME:     {}", h.home.display())),
        "{o}"
    );
    assert!(o.contains("declared env:  HOME, STAT_HOME, ZED"), "{o}");
    assert!(o.contains("inherited env: FOO_A, PATH"), "{o}");
    assert!(o.contains("inherit (absent): NOT_SET_ANYWHERE"), "{o}");
    assert!(o.contains("policy paths (apply to every run): "), "{o}");
    for p in ["/etc/claude-code", "/etc/codex", "/etc/gemini-cli"] {
        assert_eq!(o.contains(p), Path::new(p).exists(), "{p}: {o}");
    }

    let block = |id: &str| {
        let start = o
            .find(&format!("\n{id} ("))
            .unwrap_or_else(|| panic!("no {id}: {o}"));
        let rest = &o[start + 1..];
        rest[..rest.find("\n\n").unwrap_or(rest.len())].to_string()
    };
    let ok = block("stat_ok");
    assert!(
        ok.contains(&format!("locator:  config {} [STAT_HOME]", sh.display())),
        "{ok}"
    );
    assert!(
        ok.contains("login:    logged in: Logged in as someone"),
        "{ok}"
    );
    let no = block("stat_no");
    assert!(
        no.contains("login:    not logged in: No credentials"),
        "{no}"
    );
    assert!(!no.contains("noise"), "WARNING lines are skipped: {no}");
    assert!(block("stat_none").contains("login:    unknown: no status command"));
    assert!(
        block("stat_slow").contains("login:    unknown: `"),
        "{}",
        block("stat_slow")
    );
    assert!(block("stat_slow").contains("timed out after 5s"));
    // Built-in claude: default locators resolve under the declared HOME.
    let claude = block("claude");
    assert!(
        claude.contains(&format!("{}/.claude [HOME]", h.home.display())),
        "{claude}"
    );
    assert!(
        claude.contains("login caveat: reports any CLAUDE_CODE_OAUTH_TOKEN"),
        "{claude}"
    );
}

/// A harness whose native status says "not logged in" is not "ready" in hosted mode, where the
/// login is the point; "unknown" (no status command) is not penalised. Personal mode keeps its
/// documented "login not checked" wording (see `personal_doctor_has_no_hosted_additions`).
#[test]
fn uat2_hosted_doctor_does_not_call_a_not_logged_in_harness_ready() {
    // DOC_CFG's harnesses declare no version probe, so give each a working one: the only
    // thing left to separate them is the login state.
    let cfg = DOC_CFG.replace(
        "bin = \"sh\"\n",
        "bin = \"sh\"\nversion_args = [\"-c\", \"echo v1\"]\n",
    );
    let h = Host::new();
    h.host(
        &cfg,
        "inherit = [\"PATH\"]",
        &format!("STAT_HOME = \"{}\"\n", h.root.join("s").display()),
    );
    let out = h.cmd(&[]).arg("doctor").output().unwrap();
    let o = stdout(&out);
    let head = |id: &str| {
        o.lines()
            .find(|l| l.starts_with(&format!("{id} (")))
            .unwrap_or_else(|| panic!("no {id}: {o}"))
            .to_string()
    };
    assert!(
        head("stat_no").contains(": degraded (no login in this environment)"),
        "{}",
        head("stat_no")
    );
    assert!(!head("stat_no").contains("ready"), "{}", head("stat_no"));
    assert!(head("stat_ok").contains(": ready ("), "{}", head("stat_ok"));
    assert!(
        head("stat_none").contains(": ready ("),
        "unknown is not degraded"
    );
    // Footer counts agree with the rows.
    let rows: Vec<&str> = o.lines().filter(|l| l.contains("): ")).collect();
    let n = |w: &str| {
        rows.iter()
            .filter(|l| l.contains(&format!(": {w} (")))
            .count()
    };
    let footer = o.lines().find(|l| l.starts_with("overall: ")).unwrap();
    assert_eq!(
        footer,
        format!(
            "overall: {} ready, {} degraded, {} unavailable",
            n("ready"),
            n("degraded"),
            n("unavailable")
        )
    );
    assert!(n("degraded") >= 1, "{o}");
    // JSON agrees.
    let out = h.cmd(&[]).args(["doctor", "--json"]).output().unwrap();
    let v: Value = serde_json::from_str(&stdout(&out)).unwrap();
    let rows = v["harnesses"].as_array().unwrap();
    let row = |id: &str| rows.iter().find(|r| r["id"] == id).unwrap().clone();
    assert_eq!(row("stat_no")["verdict"], "degraded");
    assert_eq!(row("stat_no")["reason"], "no login in this environment");
    assert_eq!(row("stat_none")["verdict"], "ready");
}

#[test]
fn hosted_doctor_json_carries_host_and_rows_and_never_values() {
    let h = Host::new();
    h.host(
        DOC_CFG,
        "inherit = [\"PATH\"]",
        &format!(
            "STAT_HOME = \"{}\"\nSECRET_TOKEN = \"hunter2-VALUE\"\n",
            h.root.join("s").display()
        ),
    );
    let out = h.cmd(&[]).args(["doctor", "--json"]).output().unwrap();
    let raw = stdout(&out);
    assert!(!raw.contains("hunter2-VALUE"), "values are never printed");
    let v: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(v["host"]["file"], h.file.to_str().unwrap());
    assert_eq!(
        v["host"]["declared_env"],
        serde_json::json!(["HOME", "SECRET_TOKEN", "STAT_HOME"])
    );
    let rows = v["harnesses"].as_array().unwrap();
    let ok = rows.iter().find(|r| r["id"] == "stat_ok").unwrap();
    assert_eq!(ok["login"], "logged in: Logged in as someone");
    assert_eq!(ok["locators"][0]["via"], "STAT_HOME");
}

#[test]
fn hosted_doctor_with_an_invalid_locator_still_exits_2() {
    // §16.2b is H2's; this pins that H3's rows did not reintroduce a fallback.
    let h = Host::new();
    h.host(
        DOC_CFG,
        "",
        &format!(
            "CODEX_HOME = \"{}\"\n",
            common_pw().join(".codex/rhand-guard-h3").display()
        ),
    );
    let out = h.cmd(&[]).arg("doctor").output().unwrap();
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    assert!(stderr(&out).contains("personal"), "{}", stderr(&out));
}

fn common_pw() -> PathBuf {
    let out = std::process::Command::new("getent")
        .args(["passwd", &unsafe { libc::geteuid() }.to_string()])
        .output()
        .unwrap();
    let line = String::from_utf8(out.stdout).unwrap();
    PathBuf::from(line.trim().split(':').nth(5).unwrap())
}

/// H2 review F6: a hosted doctor probe that never launches (here: a route that does not
/// exist; no model call can happen) records the hosted tags in request.json and the result.
#[test]
fn hosted_doctor_probe_records_hosted_tags_in_request_and_result() {
    let h = Host::new();
    h.host(
        &format!(
            "{DOC_CFG}\n[models.broken]\nharness = 'stat_ok'\nid = 'x'\nroute = 'missing-route'\n"
        ),
        "",
        "",
    );
    let out = h
        .cmd(&[])
        .args(["doctor", "--probe", "broken", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let rows: Value = serde_json::from_slice(&out.stdout).unwrap();
    let r = &rows[0];
    assert_eq!(r["status"], "failed", "{r}");
    let tags = &r["tags"];
    assert_eq!(tags["rhand_host"], h.file.to_str().unwrap(), "{r}");
    assert!(
        tags["rhand_isolation"]
            .as_str()
            .unwrap_or("")
            .starts_with("unverified:"),
        "{r}"
    );
    let dir = Path::new(r["run_dir"].as_str().unwrap());
    let req: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("request.json")).unwrap()).unwrap();
    assert_eq!(req["tags"]["rhand_host"], h.file.to_str().unwrap(), "{req}");
    assert!(req["tags"]["rhand_isolation"].is_string(), "{req}");
    assert!(
        dir.starts_with(h.root.join("store")),
        "probe ran in the host store"
    );
}

// ---------------------------------------------------------------------------
// Personal-mode doctor is unchanged.

#[test]
fn personal_doctor_has_no_hosted_additions() {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        assert_cmd::Command::new(common::rhand_bin())
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap())
            .env("HOME", dir.path())
            .env("RHAND_NO_USER_CONFIG", "1")
            .current_dir(dir.path())
            .args(args)
            .output()
            .unwrap()
    };
    let text = stdout(&run(&["doctor"]));
    for needle in [
        "host:",
        "locator:",
        "  login:",
        "login caveat",
        "policy paths",
    ] {
        assert!(
            !text.contains(needle),
            "personal doctor printed '{needle}': {text}"
        );
    }
    let v: Value = serde_json::from_str(&stdout(&run(&["doctor", "--json"]))).unwrap();
    assert!(v.get("host").is_none());
    for r in v["harnesses"].as_array().unwrap() {
        for k in ["locators", "login", "login_caveat"] {
            assert!(r.get(k).is_none(), "{k} leaked into personal JSON: {r}");
        }
    }
    let keys: Vec<_> = v.as_object().unwrap().keys().cloned().collect();
    assert_eq!(
        keys,
        ["config_sources", "harnesses", "overall"].map(String::from)
    );
}

// ---------------------------------------------------------------------------
// Live (real CLIs, free): RHAND_LIVE=1 cargo test -p rhand-cli --test e2e_hosted_login -- --ignored

/// T8: hosted `doctor` with empty homes against the real claude and codex status commands.
#[test]
#[ignore = "live: real claude + codex status commands, free (exit 1 in empty homes)"]
fn free_t8_hosted_doctor_shows_real_login_rows_with_caveats() {
    common::require_live("free_t8_hosted_doctor_shows_real_login_rows_with_caveats");
    let h = Host::new();
    let (claude, codex) = (h.root.join("claude"), h.root.join("codex"));
    for d in [&claude, &codex] {
        std::fs::create_dir_all(d).unwrap();
        std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    h.host(
        "",
        "",
        &format!(
            "CLAUDE_CONFIG_DIR = \"{}\"\nCODEX_HOME = \"{}\"\n",
            claude.display(),
            codex.display()
        ),
    );
    let out = h
        .cmd(&[])
        .timeout(Duration::from_secs(60))
        .arg("doctor")
        .output()
        .unwrap();
    let o = stdout(&out);
    assert!(out.status.code() != Some(2), "{o}\n{}", stderr(&out));
    let block = |id: &str| {
        let start = o
            .find(&format!("\n{id} ("))
            .unwrap_or_else(|| panic!("no {id}: {o}"));
        let rest = &o[start + 1..];
        rest[..rest.find("\n\n").unwrap_or(rest.len())].to_string()
    };
    let c = block("claude");
    assert!(
        c.contains(&format!("config {} [CLAUDE_CONFIG_DIR]", claude.display())),
        "{c}"
    );
    assert!(
        c.contains(&format!(
            "auth_file {}/.credentials.json [CLAUDE_CONFIG_DIR]",
            claude.display()
        )),
        "{c}"
    );
    assert!(
        c.contains("login:    not logged in: {\"apiProvider\""),
        "{c}"
    );
    assert!(
        !c.contains("projectsDirectory"),
        "only state keys are shown: {c}"
    );
    assert!(
        c.contains("login caveat: reports any CLAUDE_CODE_OAUTH_TOKEN"),
        "{c}"
    );
    let x = block("codex");
    assert!(
        x.contains(&format!(
            "auth_file {}/auth.json [CODEX_HOME]",
            codex.display()
        )),
        "{x}"
    );
    assert!(x.contains("login:    not logged in: Not logged in"), "{x}");
    assert!(x.contains("login caveat: ignores CODEX_API_KEY"), "{x}");
    assert!(!o.contains("\ngemini ("), "{o}");
    for p in ["/etc/claude-code", "/etc/codex", "/etc/gemini-cli"] {
        assert_eq!(o.contains(p), Path::new(p).exists(), "{p}");
    }
    common::live_report(
        "free_t8",
        serde_json::json!({"claude": "not logged in", "codex": "not logged in"}),
    );
}
