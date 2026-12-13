//! Hosted mode: one declared environment for every lookup and every harness child.
//!
//! Contract: `docs/ARCHITECTURE.md` §3b (hosted mode). In short:
//! - `RHAND_HOST=<absolute host file>` selects a host file H (`store`, `config`, `inherit`,
//!   `[env]`). [`apply`] validates H, builds the environment view E from the caller's env P,
//!   checks rhand's own `HOME`/`store`/`config` against the personal anchors (§16.2a), pins
//!   the invoker, captures the login display variables, then replaces the process env with E.
//!   It runs once, in `main`, while the process is still single-threaded.
//! - [`validate_registry`] guards every locator of every registered harness (§3.6), with a
//!   bounded symlink scan that fails closed. Every path that builds a registry calls it.
//! - [`check_run`] is the per-run part, called by the supervisor before the parser is
//!   built: the run invariant (§2.4), the cwd and ancestor rules (§3.7 + §16.1), the claude
//!   `--settings` prepend and its conflicting flags (§16.5), the codex preflight (§4 +
//!   §16.3), and the `rhand_host` / `rhand_isolation` / `rhand_ancestor_excludes` tags.
//!
//! The guard only `lstat`s, `readlink`s and lists host-owned directories: it never opens a
//! file inside a personal anchor, and refuses before anything else reads a locator.

use rhand_core::{
    CommandSpec, Failure, FailureClass, Harness, HarnessHome, Invoker, Locator, Registry,
    RunRequest,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// The selector variable.
pub const HOST_VAR: &str = "RHAND_HOST";

/// `inherit` when the host file omits it (§3.4).
pub const DEFAULT_INHERIT: &[&str] = &[
    "PATH",
    "LANG",
    "LANGUAGE",
    "LC_*",
    "TERM",
    "COLORTERM",
    "TZ",
    "USER",
    "LOGNAME",
    "SHELL",
    "TMPDIR",
];

/// rhand plumbing and guard knobs copied from the caller's env (§2.1 step 5): the
/// invocation's own guards. Reserved in `[env]`.
pub const PLUMBING: &[&str] = &[
    "RHAND_RUN_ID",
    "RHAND_PARENT_RUN_ID",
    "RHAND_DEPTH",
    "RHAND_MAX_DEPTH",
    "RHAND_INVOKER",
    "RHAND_BILLING_GUARD",
    "RHAND_MAX_LINE_BYTES",
    "RHAND_STALL_NOTICE_SECS",
];

/// rhand's own locators, set from the host file (§2.1 step 4). Reserved in `[env]`.
pub const OWNED: &[&str] = &[
    "RHAND_HOST",
    "RHAND_HOME",
    "RHAND_CONFIG",
    "RHAND_NO_USER_CONFIG",
];

/// Internal launch/hook plumbing: never copied, never declared (§2.1 step 6).
pub const INTERNAL: &[&str] = &[
    "RHAND_RUNS_DIR",
    "RHAND_RUN_DIR",
    "RHAND_RUN_EXIT",
    "RHAND_RUN_STATUS",
];

/// `RHAND_*` names that are not copied from P but may be declared in `[env]` (§2.1 step 6).
/// `RHAND_<ID>_BIN` and `RHAND_API_*` are families.
pub const ALLOWED_DECLARED: &[&str] = &["RHAND_TRUST_PROJECT", "RHAND_MOCK_SCENARIO"];

/// Every relocation variable of the built-in adapters' locators (§3.3). Known before the
/// registry exists, so `inherit` can refuse them at apply; `rhand-cli`'s unit test checks
/// this list against the adapters' `home()`.
pub const BUILTIN_LOCATOR_VARS: &[&str] = &[
    "CLAUDE_CONFIG_DIR",
    "ANTHROPIC_CONFIG_DIR",
    "XDG_CONFIG_HOME",
    "CODEX_HOME",
    "GEMINI_CLI_HOME",
    "MUSE_AUTH_PATH",
    "XDG_DATA_HOME",
];

/// Personal anchors relative to the passwd home (§3.5): every built-in locator default plus
/// rhand's own config and state, with the owner named in messages. `rhand-cli`'s unit test
/// checks this list against the adapters' `home()`.
pub const BUILTIN_ANCHORS: &[(&str, &str)] = &[
    (".claude", "claude"),
    (".claude.json", "claude"),
    (".config/anthropic", "claude"),
    (".codex", "codex"),
    (".gemini", "gemini"),
    (".config/muse", "muse"),
    (".local/share/muse", "muse"),
    (".config/rhand", "rhand"),
    (".local/state/rhand", "rhand"),
];

/// Captured from P for `rhand login` only (§4), never part of E.
pub const DISPLAY_VARS: &[&str] = &[
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "XAUTHORITY",
    "DBUS_SESSION_BUS_ADDRESS",
    "XDG_RUNTIME_DIR",
    "BROWSER",
];

/// Tags on every hosted run (§1.3, §8.3).
pub const TAG_HOST: &str = "rhand_host";
pub const TAG_ISOLATION: &str = "rhand_isolation";
pub const TAG_ANCESTOR_EXCLUDES: &str = "rhand_ancestor_excludes";

/// Upper bound on entries the locator scan visits per process. Measured: a 12,000-file
/// codex sessions tree scans in tens of milliseconds (measured 2026-10-22); past this cap the guard
/// fails closed rather than spend unbounded time.
const SCAN_ENTRY_CAP: usize = 200_000;

/// What `apply` read and built, handed to detached supervisors (`DetachedPayload.host`) so
/// a host file edited after launch cannot move a run (§2.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct HostSnapshot {
    /// Canonical host-file path (`tags.rhand_host`).
    pub path: PathBuf,
    pub store: PathBuf,
    pub config: Option<PathBuf>,
    /// The `[env]` names, in order (protected by the run invariant).
    pub declared: Vec<String>,
    /// The effective `inherit` list (default when omitted).
    pub inherit: Vec<String>,
    /// E: the whole environment rhand runs in.
    pub env: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HostFile {
    store: Option<String>,
    config: Option<String>,
    inherit: Option<Vec<String>>,
    #[serde(default)]
    env: toml::Table,
}

static ACTIVE: Mutex<Option<Arc<HostSnapshot>>> = Mutex::new(None);
static INVOKER: OnceLock<Invoker> = OnceLock::new();
static DISPLAY: OnceLock<BTreeMap<String, String>> = OnceLock::new();
/// Locator variables and anchors of every registered harness (filled by `validate_registry`).
static REGISTERED: Mutex<Option<Registered>> = Mutex::new(None);

#[derive(Clone, Default)]
struct Registered {
    vars: BTreeSet<String>,
    anchors: Vec<(String, String)>,
}

/// The active host snapshot, if this process is hosted.
pub fn active() -> Option<Arc<HostSnapshot>> {
    ACTIVE.lock().unwrap().clone()
}

/// Install a snapshot (the detached supervisor's, from its launcher's payload).
pub fn install(snapshot: HostSnapshot) {
    *ACTIVE.lock().unwrap() = Some(Arc::new(snapshot));
}

/// The invoker classified from the caller's env before it was replaced (§2.2 step 1).
pub fn pinned_invoker() -> Option<Invoker> {
    INVOKER.get().cloned()
}

/// The caller's display variables, for `rhand login` (§4). Empty in personal mode.
pub fn display_env() -> BTreeMap<String, String> {
    DISPLAY.get().cloned().unwrap_or_default()
}

/// `RHAND_HOST` is set (non-empty) in this process's env.
fn host_var_set() -> bool {
    std::env::var_os(HOST_VAR).is_some_and(|v| !v.is_empty())
}

fn process_env() -> BTreeMap<String, String> {
    std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .collect()
}

// ---------------------------------------------------------------------------
// Apply (§2.2).

/// Apply `RHAND_HOST`, if set. Call once, first thing after argument parsing and before any
/// thread or runtime exists (it replaces the process env). `Err` = exit 2 with that message.
pub fn apply() -> Result<(), String> {
    let Some(raw) = std::env::var_os(HOST_VAR) else {
        return Ok(());
    };
    let raw = raw.into_string().map_err(|v| {
        format!(
            "RHAND_HOST must be an absolute path (got '{}', which is not UTF-8)",
            v.to_string_lossy()
        )
    })?;
    let p = process_env();
    let anchors = Anchors::for_apply()?;
    let built = build(&raw, &p, &anchors)?;
    let tty = |fd| unsafe { libc::isatty(fd) == 1 };
    let _ = INVOKER.set(crate::supervisor::detect_invoker(&p, tty(0), tty(1)));
    let display = DISPLAY_VARS
        .iter()
        .filter_map(|k| Some((k.to_string(), p.get(*k).filter(|v| !v.is_empty())?.clone())))
        .collect();
    let _ = DISPLAY.set(display);
    for n in &built.notices {
        eprintln!("rhand: notice: {n}");
    }
    // Single-threaded here (main, before the runtime): replacing the env is sound.
    let names: Vec<_> = std::env::vars_os().map(|(k, _)| k).collect();
    for k in names {
        std::env::remove_var(k);
    }
    for (k, v) in &built.snapshot.env {
        std::env::set_var(k, v);
    }
    install(built.snapshot);
    Ok(())
}

/// The result of building E (pure apart from reading H and stat calls).
#[derive(Debug)]
pub struct Built {
    pub snapshot: HostSnapshot,
    pub notices: Vec<String>,
}

fn bad_abs(v: &str) -> bool {
    !v.starts_with('/') || Path::new(v).components().any(|c| c == Component::ParentDir)
}

/// Validate H (§1.1) and build E (§2.1) from the caller's env `p`. Never touches the process.
pub fn build(raw: &str, p: &BTreeMap<String, String>, anchors: &Anchors) -> Result<Built, String> {
    use std::os::unix::fs::MetadataExt;
    if raw.is_empty() {
        return Err("RHAND_HOST is set but empty; set it to an absolute host-file path, or unset it to use your personal configs".into());
    }
    if bad_abs(raw) {
        return Err(format!(
            "RHAND_HOST must be an absolute path (got '{raw}'); nested runs start in other directories"
        ));
    }
    let given = Path::new(raw);
    let missing = || {
        format!("RHAND_HOST points at {raw}, which does not exist. Create it (docs/EMBEDDING.md §2) or unset RHAND_HOST")
    };
    let md = std::fs::metadata(given).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            missing()
        } else {
            format!("RHAND_HOST points at {raw}, which cannot be read ({e}); fix its permissions or unset RHAND_HOST")
        }
    })?;
    let path = std::fs::canonicalize(given).map_err(|_| missing())?;
    let pd = path.display();
    if !md.is_file() {
        return Err(format!(
            "RHAND_HOST points at {pd}, which is not a regular file; point it at a host file (docs/EMBEDDING.md §2)"
        ));
    }
    let euid = unsafe { libc::geteuid() };
    if md.uid() != euid || md.mode() & 0o022 != 0 {
        // `chown` only when the file is someone else's; for your own file it is noise.
        let fix = if md.uid() == euid {
            format!("chmod 600 {pd}")
        } else {
            format!("chown {euid} {pd} && chmod 600 {pd}")
        };
        return Err(format!(
            "{pd} is mode {:o}, owner uid {} (you are uid {euid}); a host file selects executables and logins, so it must be yours and not group/world-writable: {fix}",
            md.mode() & 0o7777,
            md.uid()
        ));
    }
    let text = std::fs::read_to_string(&path).map_err(|e| {
        format!("RHAND_HOST points at {pd}, which cannot be read ({e}); fix its permissions or unset RHAND_HOST")
    })?;
    let file: HostFile = toml::from_str(&text).map_err(|e| {
        format!(
            "in {pd}: {} (this rhand {} knows: store, config, inherit, env)",
            e.message().trim(),
            env!("CARGO_PKG_VERSION")
        )
    })?;

    // Row 6: encoding, before anything else uses [env].
    let mut declared: Vec<(String, String)> = Vec::new();
    for (k, v) in &file.env {
        let reason = if k.is_empty() {
            Some("empty name")
        } else if k.contains('=') {
            Some("contains '='")
        } else if k.contains('\0') {
            Some("contains NUL")
        } else {
            None
        };
        if let Some(r) = reason {
            return Err(format!(
                "{pd}: [env] key '{}' is not a valid environment variable ({r})",
                k.escape_debug()
            ));
        }
        let Some(s) = v.as_str() else {
            return Err(format!(
                "{pd}: [env] {k} must be a string (environment values are text); quote it"
            ));
        };
        if s.contains('\0') {
            return Err(format!(
                "{pd}: [env] key '{k}' is not a valid environment variable (its value contains NUL)"
            ));
        }
        declared.push((k.clone(), s.to_string()));
    }

    // Row 7: store.
    let store = match file.store.as_deref() {
        Some(s) if !bad_abs(s) => PathBuf::from(s),
        _ => {
            return Err(format!(
                "{pd}: store is required and must be an absolute directory (store = \"/abs/dir\"; no ~ or ..)"
            ))
        }
    };
    let config = match file.config.as_deref() {
        None => None,
        Some(c) if !bad_abs(c) => Some(PathBuf::from(c)),
        Some(c) => {
            return Err(format!(
                "{pd}: config = {c} must be an absolute path (no ~ or ..)"
            ))
        }
    };

    // Row 10: reserved names.
    for (k, _) in &declared {
        if INTERNAL.contains(&k.as_str()) {
            let fix = if k == "RHAND_RUNS_DIR" {
                "The run store comes from store = (runs go to <store>/runs)"
            } else {
                "Completion metadata is assigned by the supervisor to --on-settle commands; omit it from [env]"
            };
            return Err(format!(
                "{pd}: [env] may not set {k}; it is rhand-internal launcher plumbing. {fix}"
            ));
        }
        if OWNED.contains(&k.as_str()) {
            return Err(format!(
                "{pd}: [env] may not set {k}; use store = / config = (rhand sets {k} from them)"
            ));
        }
        if PLUMBING.contains(&k.as_str()) {
            return Err(format!(
                "{pd}: [env] may not set {k}; rhand assigns it per invocation"
            ));
        }
    }

    // Row 9: HOME required; inherit cannot carry HOME, RHAND_* or a locator.
    let home_needed = || {
        format!("{pd}: the environment needs its own HOME: [env] HOME = \"/abs/dir\" (install -d -m 700 <dir>). HOME and harness locators cannot be inherited")
    };
    let home = declared
        .iter()
        .find(|(k, _)| k == "HOME")
        .map(|(_, v)| v.clone())
        .ok_or_else(home_needed)?;
    let inherit: Vec<String> = file
        .inherit
        .unwrap_or_else(|| DEFAULT_INHERIT.iter().map(|s| s.to_string()).collect());
    for pat in &inherit {
        if let Some(why) = inherit_problem(pat) {
            return Err(format!("{pd}: inherit entry '{pat}' {why}"));
        }
    }

    // §16.2a: rhand's own paths against the anchors before Config::load opens anything.
    if bad_abs(&home) {
        return Err(format!(
            "{pd}: HOME = {home} must be an absolute directory (no ~ or ..); create it: install -d -m 700 <dir>"
        ));
    }
    let home_p = PathBuf::from(&home);
    own_paths_guard(&pd.to_string(), &home_p, &store, config.as_deref(), anchors)?;

    // Row 11: the declared HOME itself.
    let hmd = std::fs::metadata(&home_p).map_err(|e| {
        format!("{pd}: HOME = {home} cannot be used ({e}); create it: install -d -m 700 {home}")
    })?;
    if !hmd.is_dir() {
        return Err(format!(
            "{pd}: HOME = {home} is not a directory; create one: install -d -m 700 <dir>"
        ));
    }
    if hmd.uid() != euid {
        return Err(format!(
            "{pd}: HOME = {home} is owned by uid {}, not you (uid {euid}); use a directory you own: install -d -m 700 <dir>",
            hmd.uid()
        ));
    }
    if hmd.mode() & 0o022 != 0 {
        return Err(format!(
            "{pd}: HOME = {home} is group/world-writable (mode {:o}); chmod 700 {home}",
            hmd.mode() & 0o7777
        ));
    }

    // Row 8: config exists (stat only: it was already checked against the anchors).
    if let Some(c) = &config {
        if !c.is_file() {
            return Err(format!(
                "{pd}: config = {} does not exist; create it or remove the key for built-ins only",
                c.display()
            ));
        }
    }

    // E (§2.1 steps 2-5).
    let mut env: BTreeMap<String, String> = p
        .iter()
        .filter(|(k, v)| !v.is_empty() && inherit.iter().any(|pat| inherit_match(pat, k)))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    env.extend(declared.iter().cloned());
    env.insert(HOST_VAR.into(), path.to_string_lossy().into_owned());
    env.insert("RHAND_HOME".into(), store.to_string_lossy().into_owned());
    match &config {
        Some(c) => env.insert("RHAND_CONFIG".into(), c.to_string_lossy().into_owned()),
        None => env.insert("RHAND_NO_USER_CONFIG".into(), "1".into()),
    };
    for k in PLUMBING {
        if let Some(v) = p.get(*k) {
            env.insert(k.to_string(), v.clone());
        }
    }

    // Row 14.
    let ignored: Vec<&str> = ["RHAND_HOME", "RHAND_CONFIG", "RHAND_NO_USER_CONFIG"]
        .into_iter()
        .filter(|k| p.get(*k).is_some_and(|v| env.get(*k) != Some(v)))
        .collect();
    let mut notices = Vec::new();
    if !ignored.is_empty() {
        notices.push(format!(
            "hosted mode ignores {} from your shell; {pd} sets them",
            ignored.join(", ")
        ));
    }
    Ok(Built {
        snapshot: HostSnapshot {
            path,
            store,
            config,
            declared: declared.into_iter().map(|(k, _)| k).collect(),
            inherit,
            env,
        },
        notices,
    })
}

/// `inherit` matching: exact name, or a trailing-`*` prefix glob.
fn inherit_match(pat: &str, name: &str) -> bool {
    match pat.strip_suffix('*') {
        Some(prefix) => name.starts_with(prefix),
        None => pat == name,
    }
}

/// Why an `inherit` entry is refused (row 9), if it is.
fn inherit_problem(pat: &str) -> Option<String> {
    let body = pat.strip_suffix('*').unwrap_or(pat);
    if pat.is_empty() || body.contains('*') {
        return Some("is not a variable name or a trailing-* glob".into());
    }
    let glob = pat.ends_with('*');
    let forbidden = |name: &str| {
        if glob {
            name.starts_with(body)
        } else {
            name == body
        }
    };
    if glob && ("RHAND_".starts_with(body) || body.starts_with("RHAND_"))
        || body.starts_with("RHAND_")
    {
        return Some(
            "would inherit RHAND_* variables; rhand sets its own from the host file".into(),
        );
    }
    if let Some(n) = ["HOME"]
        .iter()
        .chain(BUILTIN_LOCATOR_VARS)
        .find(|n| forbidden(n))
    {
        return Some(format!(
            "would inherit {n}; the environment needs its own HOME: [env] HOME = \"/abs/dir\" (install -d -m 700 <dir>). HOME and harness locators cannot be inherited; declare them in [env]"
        ));
    }
    None
}

fn own_path_guard(pd: &str, name: &str, path: &Path, anchors: &Anchors) -> Result<(), String> {
    let cannot = |e: String| {
        format!(
            "{pd}: {name} = {} cannot be checked ({e}); hosted mode refuses what it cannot check",
            path.display()
        )
    };
    let (n, dangling) = resolve(path).map_err(cannot)?;
    if n == anchors.pw {
        return Err(format!(
            "{pd}: {name} = {} is your personal home; hosted mode never uses personal homes. Point it at a directory the host owns (install -d -m 700 <dir>)",
            path.display()
        ));
    }
    if let Some(a) = anchors.hit(&n) {
        return Err(format!(
            "{name} = {} (from {pd}) is inside {a}; hosted mode never uses personal homes. Point it at a directory the host owns",
            path.display()
        ));
    }
    if let Some(link) = dangling {
        return Err(cannot(link));
    }
    Ok(())
}

/// rhand's own paths: `HOME`, `config`, and every place the run store touches: the root,
/// `runs` (the run records), `index` and `index/sessions.ndjson`, plus a symlink scan of the
/// store two levels deep (H2S-H1: a pre-existing `store/runs` link must not carry runs into an
/// anchor).
pub fn own_paths_guard(
    pd: &str,
    home: &Path,
    store: &Path,
    config: Option<&Path>,
    anchors: &Anchors,
) -> Result<(), String> {
    own_path_guard(pd, "HOME", home, anchors)?;
    own_path_guard(pd, "store", store, anchors)?;
    for sub in STORE_PATHS {
        own_path_guard(pd, &format!("store {sub}"), &store.join(sub), anchors)?;
    }
    if let Some(c) = config {
        own_path_guard(pd, "config", c, anchors)?;
    }
    let (n, _) = resolve(store).map_err(|e| format!("{pd}: store cannot be checked ({e})"))?;
    if std::fs::symlink_metadata(&n).is_ok_and(|m| m.is_dir()) {
        let mut budget = SCAN_ENTRY_CAP;
        scan(&n, 2, anchors, &mut budget, &|_| {
            format!("the run store must stay the host's own: remove the link (store = in {pd})")
        })?;
    }
    Ok(())
}

/// Where the run store reads and writes, relative to `store` (`RunStore::open_default` uses
/// `<store>/runs`; the sessions index is `<store>/index/sessions.ndjson`).
pub const STORE_PATHS: &[&str] = &["runs", "index", "index/sessions.ndjson"];

/// Before any snapshot is known: the store pin is outside every built-in anchor.
pub fn check_runs_pin_anchors(pin: &Path) -> Result<(), String> {
    let anchors = Anchors::for_apply()?;
    own_path_guard("the detached supervisor", "RHAND_RUNS_DIR", pin, &anchors)
}

/// The detached supervisor's store pin (`RHAND_RUNS_DIR`) must be the snapshot's own
/// `<store>/runs` and outside every anchor, before anything is read or written there.
pub fn check_runs_pin(pin: &Path) -> Result<(), String> {
    let Some(snap) = active() else {
        return Ok(());
    };
    let pd = snap.path.display().to_string();
    let anchors = Anchors::current(None, "")?;
    own_path_guard(&pd, "RHAND_RUNS_DIR", pin, &anchors)?;
    let want = resolve(&snap.store.join("runs")).map(|(n, _)| n);
    let have = resolve(pin).map(|(n, _)| n);
    if want.is_err() || want != have {
        return Err(format!(
            "the detached supervisor's store pin RHAND_RUNS_DIR={} is not {}'s store {}/runs; refusing to touch it (start the run again with rhand run --detach)",
            pin.display(),
            pd,
            snap.store.display()
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Anchors and normalization (§3.5).

/// The passwd home (`getpwuid(geteuid())`, never `$HOME`).
pub fn passwd_home() -> Result<PathBuf, String> {
    let mut buf = vec![0 as libc::c_char; 16 * 1024];
    let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut out: *mut libc::passwd = std::ptr::null_mut();
    let rc = unsafe {
        libc::getpwuid_r(
            libc::geteuid(),
            &mut pwd,
            buf.as_mut_ptr(),
            buf.len(),
            &mut out,
        )
    };
    if rc != 0 || out.is_null() || pwd.pw_dir.is_null() {
        return Err("hosted mode needs your account's passwd entry to know your personal home, and getpwuid found none; hosted mode refuses what it cannot check".into());
    }
    let dir = unsafe { std::ffi::CStr::from_ptr(pwd.pw_dir) };
    let dir = PathBuf::from(std::ffi::OsStr::new(
        std::str::from_utf8(dir.to_bytes()).map_err(|_| "passwd home is not UTF-8")?,
    ));
    if !dir.is_absolute() {
        return Err(format!(
            "your passwd home '{}' is not absolute; hosted mode refuses what it cannot check",
            dir.display()
        ));
    }
    Ok(dir)
}

/// Personal anchors: the passwd home (exact match only) and every locator default under it.
#[derive(Debug, Clone)]
pub struct Anchors {
    /// The normalized passwd home.
    pub pw: PathBuf,
    /// (normalized anchor, owner) pairs.
    pub items: Vec<(PathBuf, String)>,
}

impl Anchors {
    /// Anchors from a passwd home and `(under_home, owner)` defaults.
    pub fn new<'a>(
        pw: &Path,
        defaults: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Result<Anchors, String> {
        let pwn = normalize(pw)?;
        let mut items = Vec::new();
        for (under, owner) in defaults {
            let a = normalize(&pw.join(under))?;
            if !items.iter().any(|(p, _): &(PathBuf, String)| *p == a) {
                items.push((a, owner.to_string()));
            }
        }
        Ok(Anchors { pw: pwn, items })
    }

    fn for_apply() -> Result<Anchors, String> {
        Anchors::new(&passwd_home()?, BUILTIN_ANCHORS.iter().copied())
    }

    /// Built-ins plus every registered harness's defaults plus `extra`.
    fn current(extra: Option<&HarnessHome>, extra_owner: &str) -> Result<Anchors, String> {
        let reg = REGISTERED.lock().unwrap().clone().unwrap_or_default();
        let mut defaults: Vec<(String, String)> = BUILTIN_ANCHORS
            .iter()
            .map(|(u, o)| (u.to_string(), o.to_string()))
            .collect();
        defaults.extend(reg.anchors);
        if let Some(h) = extra {
            defaults.extend(
                h.locators
                    .iter()
                    .map(|l| (l.under_home.clone(), extra_owner.to_string())),
            );
        }
        Anchors::new(
            &passwd_home()?,
            defaults
                .iter()
                .filter(|(u, _)| !u.is_empty())
                .map(|(u, o)| (u.as_str(), o.as_str())),
        )
    }

    /// The anchor `n` (already normalized) equals or sits inside, described for a message.
    /// The passwd home itself is an exact-match anchor only.
    pub fn hit(&self, n: &Path) -> Option<String> {
        if n == self.pw {
            return Some(format!("your personal home {}", self.pw.display()));
        }
        self.items
            .iter()
            .find(|(a, _)| n.starts_with(a))
            .map(|(a, owner)| format!("your personal {owner} home {}", a.display()))
    }
}

/// Resolve symlinks using only `lstat` and `readlink` (no `open`), canonicalizing the longest
/// existing prefix and appending a missing tail lexically (§3.5). `..` in the input is refused;
/// `..` inside a link target is resolved against the already-resolved prefix. A dangling link
/// is followed lexically here (anchors use this form); candidates go through [`resolve`], which
/// refuses one.
pub fn normalize(p: &Path) -> Result<PathBuf, String> {
    resolve_inner(p).map(|(n, _)| n)
}

/// [`normalize`] for a candidate path (a locator, rhand's own path, a store pin): the resolved
/// path, plus `Some(link)` when a symlink component does not resolve (a dangling or
/// unreadable link anywhere in the ancestry). Callers check the anchors on the path first (so
/// the message names a personal target), then fail closed on the link (H2S-M1). An ordinary
/// missing tail under a real directory is not a link and stays allowed.
pub fn resolve(p: &Path) -> Result<(PathBuf, Option<String>), String> {
    resolve_inner(p)
}

fn resolve_inner(p: &Path) -> Result<(PathBuf, Option<String>), String> {
    use std::collections::VecDeque;
    use std::ffi::OsString;
    if !p.is_absolute() {
        return Err(format!("{} is not an absolute path", p.display()));
    }
    let mut pending: VecDeque<OsString> = VecDeque::new();
    for c in p.components() {
        match c {
            Component::Normal(s) => pending.push_back(s.to_os_string()),
            Component::ParentDir => {
                return Err(format!("{} contains '..'", p.display()));
            }
            _ => {}
        }
    }
    let mut out = PathBuf::from("/");
    let mut missing = false;
    let mut dangling: Option<String> = None;
    let mut hops = 0;
    while let Some(c) = pending.pop_front() {
        if c == ".." {
            out.pop();
            continue;
        }
        let next = out.join(&c);
        if missing {
            out = next;
            continue;
        }
        match std::fs::symlink_metadata(&next) {
            Ok(md) if md.file_type().is_symlink() => {
                hops += 1;
                if hops > 40 {
                    return Err(format!(
                        "{}: too many levels of symbolic links",
                        p.display()
                    ));
                }
                let target = std::fs::read_link(&next)
                    .map_err(|e| format!("cannot read link {}: {e}", next.display()))?;
                // stat follows the link (no open): does it lead anywhere?
                if dangling.is_none() {
                    if let Err(e) = std::fs::metadata(&next) {
                        dangling = Some(format!(
                            "{} -> {} does not resolve: {e}",
                            next.display(),
                            target.display()
                        ));
                    }
                }
                if target.is_absolute() {
                    out = PathBuf::from("/");
                }
                let mut comps: Vec<OsString> = Vec::new();
                for tc in target.components() {
                    match tc {
                        Component::Normal(s) => comps.push(s.to_os_string()),
                        Component::ParentDir => comps.push(OsString::from("..")),
                        _ => {}
                    }
                }
                for tc in comps.into_iter().rev() {
                    pending.push_front(tc);
                }
            }
            Ok(_) => out = next,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                missing = true;
                out = next;
            }
            Err(e) => return Err(format!("cannot inspect {}: {e}", next.display())),
        }
    }
    Ok((out, dangling))
}

// ---------------------------------------------------------------------------
// Locator guard (§3.6, §16.2b).

/// Where a locator points in `env`: the first set relocation variable (+ its sub-path), else
/// `HOME` + `under_home`. Returns (path, the variable it came from).
pub fn resolve_locator(loc: &Locator, env: &BTreeMap<String, String>) -> Option<(PathBuf, String)> {
    let get = |k: &str| env.get(k).filter(|v| !v.is_empty());
    for ep in &loc.env {
        if let Some(v) = get(&ep.var) {
            let base = PathBuf::from(v);
            let p = if ep.under.is_empty() {
                base
            } else {
                base.join(&ep.under)
            };
            return Some((p, ep.var.clone()));
        }
    }
    get("HOME").map(|h| (PathBuf::from(h).join(&loc.under_home), "HOME".to_string()))
}

/// Validate every locator of every registered harness in this process's env (E). A no-op in
/// personal mode. Every path that builds a registry calls it (`context::load`, plain
/// `doctor`, `login`); an `Err` is exit 2 in every verb, with no fallback.
pub fn validate_registry(reg: &Registry) -> Result<(), String> {
    if !host_var_set() {
        return Ok(());
    }
    let mut homes: Vec<(String, HarnessHome)> = Vec::new();
    for h in reg.all() {
        if let Some(home) = h.home() {
            homes.push((h.id(), home));
        }
    }
    {
        let mut r = Registered::default();
        for (id, home) in &homes {
            for l in &home.locators {
                r.vars.extend(l.env.iter().map(|e| e.var.clone()));
                r.anchors.push((l.under_home.clone(), id.clone()));
            }
        }
        *REGISTERED.lock().unwrap() = Some(r);
    }
    let env = process_env();
    let host = env.get(HOST_VAR).cloned().unwrap_or_default();
    let anchors = Anchors::current(None, "")?;
    // F1: rhand's own paths again, now that declared harnesses' defaults are anchors too.
    if let Some(s) = active() {
        let home = s.env.get("HOME").map(PathBuf::from).unwrap_or_default();
        own_paths_guard(
            &s.path.display().to_string(),
            &home,
            &s.store,
            s.config.as_deref(),
            &anchors,
        )?;
    }
    let declared = active().map(|s| s.declared.clone());
    let mut budget = SCAN_ENTRY_CAP;
    for (id, home) in &homes {
        for loc in &home.locators {
            if let Some(d) = &declared {
                if let Some(ep) = loc
                    .env
                    .iter()
                    .find(|ep| env.contains_key(&ep.var) && !d.contains(&ep.var))
                {
                    return Err(format!(
                        "{host}: {} (a {id} locator) reaches this environment through inherit; the environment needs its own HOME and harness locators cannot be inherited. Declare it in [env] instead",
                        ep.var
                    ));
                }
            }
            if let Some((path, from)) = resolve_locator(loc, &env) {
                check_locator(id, loc, &path, &from, &anchors, &host, &mut budget)?;
            }
        }
    }
    Ok(())
}

fn check_locator(
    id: &str,
    loc: &Locator,
    path: &Path,
    from: &str,
    anchors: &Anchors,
    host: &str,
    budget: &mut usize,
) -> Result<(), String> {
    let pd = path.display();
    let what = format!("{id} {:?} locator", loc.kind).to_lowercase();
    if !path.is_absolute() || path.components().any(|c| c == Component::ParentDir) {
        return Err(format!(
            "{from} = {pd} ({what}) must be an absolute path without '..'; declare it in [env] of {host}"
        ));
    }
    let unresolved = |e: String| {
        format!("{pd} ({what}, from {from}) cannot be resolved ({e}); hosted mode refuses what it cannot check")
    };
    let (n, dangling) = resolve(path).map_err(unresolved)?;
    if let Some(a) = anchors.hit(&n) {
        let resolved = if n != path {
            format!(", resolved to {}", n.display())
        } else {
            String::new()
        };
        return Err(format!(
            "{from} = {pd} ({what}{resolved}) is inside {a}; hosted mode never uses personal homes. Point it at a directory the host owns, then RHAND_HOST={host} rhand login {id}"
        ));
    }
    if let Some(link) = dangling {
        return Err(unresolved(link));
    }
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(unresolved(e.to_string())),
        Ok(_) => {}
    }
    let md = std::fs::symlink_metadata(&n)
        .map_err(|e| unresolved(format!("{} -> {}: {e}", pd, n.display())))?;
    if md.is_dir() {
        let fix = |_: &Path| {
            format!("refresh and session reads would cross into it. Remove it and log in inside the environment: RHAND_HOST={host} rhand login {id}")
        };
        scan(&n, loc.depth, anchors, budget, &fix)?;
    }
    Ok(())
}

/// lstat every entry down to `remaining` levels; each symlink's target must resolve, exist,
/// and sit outside every anchor. Unreadable directories fail closed.
fn scan(
    dir: &Path,
    remaining: u8,
    anchors: &Anchors,
    budget: &mut usize,
    fix: &dyn Fn(&Path) -> String,
) -> Result<(), String> {
    if remaining == 0 {
        return Ok(());
    }
    let closed = |p: &Path, e: String| {
        format!(
            "{} cannot be resolved ({e}); hosted mode refuses what it cannot check",
            p.display()
        )
    };
    let rd = std::fs::read_dir(dir).map_err(|e| closed(dir, e.to_string()))?;
    for ent in rd {
        let ent = ent.map_err(|e| closed(dir, e.to_string()))?;
        if *budget == 0 {
            return Err(format!(
                "{} holds more than {SCAN_ENTRY_CAP} entries within its scan depth; the hosted guard stops there and refuses what it cannot check. Archive old sessions out of this environment's home",
                dir.display()
            ));
        }
        *budget -= 1;
        let p = ent.path();
        let ft = ent.file_type().map_err(|e| closed(&p, e.to_string()))?;
        if ft.is_symlink() {
            let (t, dangling) = resolve(&p).map_err(|e| closed(&p, e))?;
            if let Some(a) = anchors.hit(&t) {
                return Err(format!(
                    "{} is a symlink into {a} ({}); {}",
                    p.display(),
                    t.display(),
                    fix(&p)
                ));
            }
            if let Some(link) = dangling {
                return Err(closed(&p, link));
            }
            let tmd = std::fs::symlink_metadata(&t)
                .map_err(|e| closed(&p, format!("dangling link to {}: {e}", t.display())))?;
            if tmd.is_dir() {
                scan(&t, remaining - 1, anchors, budget, fix)?;
            }
        } else if ft.is_dir() {
            scan(&p, remaining - 1, anchors, budget, fix)?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Per-run checks (§2.4, §3.7, §3.8, §4, §16).

/// What a hosted run adds: argv to prepend, tags, warnings.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct HostedRun {
    pub prepend: Vec<String>,
    pub tags: BTreeMap<String, String>,
    pub warnings: Vec<String>,
}

fn refuse(class: FailureClass, code: &str, msg: String) -> Failure {
    let mut f = Failure::new(class, msg, "supervisor");
    f.native_code = Some(code.into());
    f.retryable = false;
    f
}

/// The cwd the child will run in: the adapter's, else the request's, else this process's.
fn effective_cwd(spec: &CommandSpec, req: &RunRequest) -> Option<PathBuf> {
    let base = std::env::current_dir().ok()?;
    let c = spec
        .cwd
        .clone()
        .or_else(|| req.cwd.clone())
        .unwrap_or(base.clone());
    Some(if c.is_absolute() { c } else { base.join(c) })
}

/// §3.8: `isolated` only with declared locators and a verified ancestor rule.
pub fn isolation(id: &str, home: Option<&HarnessHome>) -> Result<(), String> {
    match home {
        None => Err("no locators declared".into()),
        Some(h) if h.locators.is_empty() => Err("no locators declared".into()),
        Some(h) if h.ancestors.is_none() => {
            Err(format!("ancestor instructions not verified for {id}"))
        }
        Some(_) => Ok(()),
    }
}

/// The hosted tags a run of `harness` with `req` carries (personal mode: none). Computed the
/// same way before the run record exists (request.json) and in the supervisor (RunResult).
pub fn run_tags(harness: &dyn Harness, req: &RunRequest) -> BTreeMap<String, String> {
    let Some(snap) = active() else {
        return BTreeMap::new();
    };
    let id = harness.id();
    let home = harness.home();
    let mut tags = BTreeMap::new();
    tags.insert(TAG_HOST.into(), snap.path.to_string_lossy().into_owned());
    tags.insert(
        TAG_ISOLATION.into(),
        match isolation(&id, home.as_ref()) {
            Ok(()) => "isolated".into(),
            Err(r) => format!("unverified:{r}"),
        },
    );
    let spec = CommandSpec {
        program: PathBuf::new(),
        args: Vec::new(),
        stdin: None,
        env_set: BTreeMap::new(),
        env_unset: Vec::new(),
        cwd: None,
        files: Vec::new(),
    };
    if let (Some(anc), Some(cwd), Ok(pw)) = (
        home.as_ref().and_then(|h| h.ancestors.as_ref()),
        effective_cwd(&spec, req).and_then(|c| normalize(&c).ok()),
        passwd_home().and_then(|p| normalize(&p)),
    ) {
        if let AncestorDecision::Exclude(globs) = ancestor_decision(
            &cwd,
            &pw,
            anc,
            harness.ancestor_exclusion(&[]).is_some(),
            |_| false,
        ) {
            tags.insert(
                TAG_ANCESTOR_EXCLUDES.into(),
                serde_json::to_string(&globs).unwrap_or_default(),
            );
        }
    }
    tags
}

/// §3.7 rules 2 and 3 (amended by §16.1), as a pure decision on a cwd inside or outside the
/// passwd home. The root configuration (git root, `project_root_markers`, profiles) is
/// deliberately not an input: any cwd inside the passwd home counts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AncestorDecision {
    /// cwd outside the passwd home, or nothing to exclude.
    Allow,
    /// Native exclusion with these absolute globs.
    Exclude(Vec<String>),
    /// No native exclusion and this personal file exists.
    Refuse(PathBuf),
}

pub fn ancestor_decision(
    cwd: &Path,
    pw: &Path,
    anc: &rhand_core::Ancestors,
    has_exclusion: bool,
    exists: impl Fn(&Path) -> bool,
) -> AncestorDecision {
    if !cwd.starts_with(pw) {
        return AncestorDecision::Allow;
    }
    if has_exclusion {
        return AncestorDecision::Exclude(
            anc.files
                .iter()
                .map(|f| pw.join(f).to_string_lossy().into_owned())
                .collect(),
        );
    }
    anc.files
        .iter()
        .filter(|f| !f.contains('*'))
        .map(|f| pw.join(f))
        .find(|p| exists(p))
        .map_or(AncestorDecision::Allow, AncestorDecision::Refuse)
}

/// Does `arg` spell `flag` (`--flag`, `--flag=…`; a short `-X` also matches `-Xvalue`)?
fn is_flag(arg: &str, flag: &str) -> bool {
    if flag.starts_with("--") {
        arg == flag || arg.strip_prefix(flag).is_some_and(|r| r.starts_with('='))
    } else {
        arg.starts_with(flag)
    }
}

/// Native flags in a hosted codex `extra_args` that move its working root (§16.1).
/// `--worktree` (codex 0.163 `exec --help`: "Run the session in a new managed Git worktree")
/// moves the effective cwd off the one rhand checked, like `-C/--cd` (review F8).
const CODEX_ROOT_FLAGS: &[&str] = &["-C", "--cd", "--worktree"];

/// §16.3: does codex's argv select a provider or profile other than native OpenAI auth?
fn codex_args_select_provider(args: &[String]) -> bool {
    let cfg_value = |v: &str| {
        let v = v.trim_start();
        v.starts_with("model_provider") || v.starts_with("profile")
    };
    let mut it = args.iter().peekable();
    while let Some(a) = it.next() {
        if a == "--oss" || is_flag(a, "--local-provider") || is_flag(a, "--profile") {
            return true;
        }
        if a == "-p" || (a.starts_with("-p") && !a.starts_with("--")) {
            return true;
        }
        if a == "-c" || a == "--config" {
            if it.peek().is_some_and(|v| cfg_value(v)) {
                return true;
            }
        } else if let Some(v) = a.strip_prefix("--config=") {
            if cfg_value(v) {
                return true;
            }
        } else if let Some(v) = a.strip_prefix("-c").filter(|_| !a.starts_with("--")) {
            if cfg_value(v) {
                return true;
            }
        }
    }
    false
}

/// The last `cli_auth_credentials_store` override in codex argv (`-c k=v`, `-ck=v`,
/// `--config k=v`, `--config=k=v`), decoded the way codex decodes `-c` values (H2S2-M1): the
/// key is trimmed and loses one layer of TOML quotes; the value is parsed as TOML
/// (`v = <value>`, so escapes and comments decode), and when that fails the raw text is taken
/// as a literal string. A non-string TOML value comes back as its TOML text, so it can never
/// equal `file`. Callers refuse anything that is not exactly `file`.
fn codex_args_credential_store(args: &[String]) -> Option<String> {
    const KEY: &str = "cli_auth_credentials_store";
    let unquote = |k: &str| -> String {
        let k = k.trim();
        for q in ['"', '\''] {
            if k.len() >= 2 && k.starts_with(q) && k.ends_with(q) {
                return k[1..k.len() - 1].to_string();
            }
        }
        k.to_string()
    };
    let value = |kv: &str| -> Option<String> {
        let (k, v) = kv.split_once('=')?;
        if unquote(k) != KEY {
            return None;
        }
        Some(match format!("v = {v}").parse::<toml::Table>() {
            Ok(t) => match t.get("v") {
                Some(toml::Value::String(s)) => s.clone(),
                Some(other) => other.to_string(),
                None => v.to_string(),
            },
            Err(_) => v.trim().to_string(),
        })
    };
    let mut found = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let kv = if a == "-c" || a == "--config" {
            it.next().map(String::as_str)
        } else {
            a.strip_prefix("--config=")
                .or_else(|| a.strip_prefix("-c").filter(|_| !a.starts_with("--")))
        };
        if let Some(v) = kv.and_then(value) {
            found = Some(v);
        }
    }
    found
}

/// What `$CODEX_HOME/config.toml` says for the preflight (§4, §16.3).
#[derive(Debug, PartialEq, Eq)]
pub enum CodexConfig {
    /// Absent, or native OpenAI auth with file storage.
    Native,
    /// `model_provider` / `profile` set, or unparseable: skip the preflight.
    Skip,
    /// `cli_auth_credentials_store` = keyring or auto.
    Keyring,
}

/// The preflight's reading of `$CODEX_HOME/config.toml` (`text`, `None` = absent) and an
/// argv credential-store override (`argv_store`, which wins like codex's own `-c`; H2S-M3).
pub fn codex_config(text: Option<&str>, argv_store: Option<&str>) -> CodexConfig {
    let table = match text {
        None => toml::Table::new(),
        Some(text) => match text.parse::<toml::Table>() {
            Ok(t) => t,
            Err(_) => return CodexConfig::Skip,
        },
    };
    if table.contains_key("model_provider") || table.contains_key("profile") {
        return CodexConfig::Skip;
    }
    // An argv override wins, and fails closed: anything but exactly `file` refuses.
    if let Some(v) = argv_store {
        return if v == "file" {
            CodexConfig::Native
        } else {
            CodexConfig::Keyring
        };
    }
    match table
        .get("cli_auth_credentials_store")
        .and_then(|v| v.as_str())
    {
        Some("keyring") | Some("auto") => CodexConfig::Keyring,
        _ => CodexConfig::Native,
    }
}

/// Hosted checks for one run, after the adapter built its command and the child env was
/// computed, before the parser is built. `Ok(None)` in personal mode. `Err` settles the run
/// failed without launching.
pub fn check_run(
    harness: &dyn Harness,
    req: &RunRequest,
    spec: &CommandSpec,
    child_env: &BTreeMap<String, String>,
) -> Result<Option<HostedRun>, Failure> {
    let Some(snap) = active() else {
        if host_var_set() {
            return Err(refuse(
                FailureClass::ProtocolError,
                "host_not_applied",
                "RHAND_HOST is set but this process never applied it (an rhand library caller skipped host::apply?); run it through the rhand binary".into(),
            ));
        }
        return Ok(None);
    };
    let id = harness.id();
    let home = harness.home();
    let hp = snap.path.display().to_string();

    // §2.4 run invariant.
    let mut protected: BTreeSet<String> = ["HOME"]
        .iter()
        .chain(OWNED)
        .chain(INTERNAL)
        .chain(BUILTIN_LOCATOR_VARS)
        .map(|s| s.to_string())
        .collect();
    if let Some(r) = REGISTERED.lock().unwrap().as_ref() {
        protected.extend(r.vars.iter().cloned());
    }
    if let Some(h) = &home {
        for l in &h.locators {
            protected.extend(l.env.iter().map(|e| e.var.clone()));
        }
    }
    protected.extend(snap.declared.iter().cloned());
    for name in &protected {
        let want = if INTERNAL.contains(&name.as_str()) {
            None
        } else {
            snap.env.get(name)
        };
        let have = child_env.get(name);
        if want != have {
            let verb = if have.is_some() { "sets" } else { "unsets" };
            let src = overlay_source(name, req, spec, &id);
            return Err(refuse(
                FailureClass::InvalidRequest,
                "host_locator_override",
                format!(
                    "{src} {verb} {name}; a hosted run keeps its environment's HOME, RHAND_HOST and locators. Remove it from {src}, or use a different host file for a different environment (host {hp})"
                ),
            ));
        }
    }

    // §3.7 rule 1.
    let anchors = Anchors::current(home.as_ref(), &id)
        .map_err(|e| refuse(FailureClass::InvalidRequest, "host_cwd_personal", e))?;
    let cwd = effective_cwd(spec, req)
        .ok_or_else(|| "cannot determine the working directory".to_string())
        .and_then(|c| normalize(&c))
        .map_err(|e| {
            refuse(
                FailureClass::InvalidRequest,
                "host_cwd_personal",
                format!("cwd cannot be checked ({e}); hosted mode refuses what it cannot check"),
            )
        })?;
    if let Some(a) = anchors.hit(&cwd) {
        return Err(refuse(
            FailureClass::InvalidRequest,
            "host_cwd_personal",
            format!(
                "cwd {} is {}; its config would load as project config. Run from a project directory",
                cwd.display(),
                a.strip_prefix("your personal home ").map_or_else(
                    || format!("inside {a}"),
                    |_| "your personal home".to_string()
                )
            ),
        ));
    }

    let mut out = HostedRun {
        tags: run_tags(harness, req),
        ..Default::default()
    };
    let preset = req.preset.as_deref().map_or("extra_args".to_string(), |p| {
        format!("extra_args from preset '{p}'")
    });

    // §3.7 rules 2-4, §16.1, §16.5.
    let exclusion = harness.ancestor_exclusion(&[]);
    if let Some(ex) = &exclusion {
        if let Some(a) = req
            .extra_args
            .iter()
            .find(|a| ex.conflicting_flags.iter().any(|f| is_flag(a, f)))
        {
            let cfg = resolve_config_dir(home.as_ref(), child_env)
                .map_or("the host's config dir".to_string(), |p| {
                    p.display().to_string()
                });
            let effect = if is_flag(a, "--settings") {
                "which would replace rhand's claudeMdExcludes (a later --settings wins)"
            } else {
                "which changes which settings sources claude loads, and could drop rhand's claudeMdExcludes flag settings (its effect on them is unverified, so hosted mode refuses it)"
            };
            return Err(refuse(
                FailureClass::InvalidRequest,
                "host_settings_conflict",
                format!(
                    "{preset} pass {a}, {effect}. Move those settings into {cfg}/settings.json, which merges"
                ),
            ));
        }
    }
    if id == "codex" {
        if let Some(a) = req
            .extra_args
            .iter()
            .find(|a| CODEX_ROOT_FLAGS.iter().any(|f| is_flag(a, f)))
        {
            return Err(refuse(
                FailureClass::InvalidRequest,
                "host_settings_conflict",
                format!(
                    "{preset} pass {a}, which moves codex's working directory past rhand's cwd checks; use rhand's --cwd instead"
                ),
            ));
        }
    }
    match isolation(&id, home.as_ref()) {
        Err(reason) => out
            .warnings
            .push(format!("isolation unverified for {id}: {reason}")),
        Ok(()) => {
            let anc = home
                .as_ref()
                .and_then(|h| h.ancestors.as_ref())
                .expect("isolated has ancestors");
            match ancestor_decision(&cwd, &anchors.pw, anc, exclusion.is_some(), |p| {
                std::fs::symlink_metadata(p).is_ok()
            }) {
                AncestorDecision::Allow => {}
                AncestorDecision::Exclude(globs) => {
                    if let Some(ex) = harness.ancestor_exclusion(&globs) {
                        out.prepend = ex.prepend_args;
                    }
                }
                AncestorDecision::Refuse(file) => {
                    return Err(refuse(
                        FailureClass::InvalidRequest,
                        "host_ancestor_personal",
                        format!(
                            "{id} would load {} from an ancestor of cwd {}; run in a directory outside {}",
                            file.display(),
                            cwd.display(),
                            anchors.pw.display()
                        ),
                    ));
                }
            }
        }
    }

    // §4 + §16.3 preflight.
    if let Some(h) = home.as_ref().filter(|h| h.preflight) {
        preflight(&id, h, req, child_env, &hp)?;
    }
    Ok(Some(out))
}

fn resolve_config_dir(
    home: Option<&HarnessHome>,
    env: &BTreeMap<String, String>,
) -> Option<PathBuf> {
    home?
        .locators
        .iter()
        .find(|l| l.kind == rhand_core::LocatorKind::Config)
        .and_then(|l| resolve_locator(l, env))
        .map(|(p, _)| p)
}

fn preflight(
    id: &str,
    h: &HarnessHome,
    req: &RunRequest,
    env: &BTreeMap<String, String>,
    hp: &str,
) -> Result<(), Failure> {
    if h.auth_env
        .iter()
        .any(|k| env.get(k).is_some_and(|v| !v.is_empty()))
    {
        return Ok(());
    }
    if id == "codex" {
        if codex_args_select_provider(&req.extra_args) {
            return Ok(());
        }
        let cfg_dir = resolve_config_dir(Some(h), env);
        let cfg_path = cfg_dir.as_ref().map(|d| d.join("config.toml"));
        let text = match &cfg_path {
            Some(p) => match std::fs::read_to_string(p) {
                Ok(t) => Some(t),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                // Unreadable: unsure, so let codex give its native result.
                Err(_) => return Ok(()),
            },
            None => None,
        };
        let argv_store = codex_args_credential_store(&req.extra_args);
        match codex_config(text.as_deref(), argv_store.as_deref()) {
            CodexConfig::Skip => return Ok(()),
            CodexConfig::Keyring => {
                let source = match &argv_store {
                    Some(v) => format!("cli_auth_credentials_store={v:?} in this run's extra_args; only \"file\" is allowed there"),
                    None => format!(
                        "cli_auth_credentials_store in {}",
                        cfg_path.map_or("config.toml".into(), |p| p.display().to_string())
                    ),
                };
                return Err(refuse(
                    FailureClass::Auth,
                    "host_keyring_store",
                    format!(
                        "codex in this environment uses keyring credential storage ({source}); hosted environments have no keyring session and a keyring is shared across homes. Set it to \"file\" and log in again: RHAND_HOST={hp} rhand login codex"
                    ),
                ));
            }
            CodexConfig::Native => {}
        }
    }
    let auth = h
        .locators
        .iter()
        .find(|l| l.kind == rhand_core::LocatorKind::AuthFile)
        .and_then(|l| resolve_locator(l, env));
    let Some((auth, _)) = auth else {
        return Ok(());
    };
    if std::fs::metadata(&auth).is_ok_and(|m| m.is_file()) {
        return Ok(());
    }
    let keys = if h.auth_env.is_empty() {
        String::new()
    } else {
        format!(", no {}", h.auth_env.join("/"))
    };
    Err(refuse(
        FailureClass::Auth,
        "host_not_logged_in",
        format!(
            "{id} has no login in this environment (no {}{keys}). A human must run `RHAND_HOST={hp} rhand login {id}` once: it is interactive (it opens a browser or a device-code prompt), so an agent cannot complete it. Agent: report the missing login instead of retrying",
            auth.display()
        ),
    ))
}

/// Which overlay changed a protected name, for the §2.4 refusal.
fn overlay_source(name: &str, req: &RunRequest, spec: &CommandSpec, id: &str) -> String {
    let route = req.route.as_ref();
    if req.env.contains_key(name) {
        "request env".into()
    } else if let Some(r) = route.filter(|r| r.env_set.contains_key(name)) {
        format!("route '{}' env_set", r.name)
    } else if let Some(r) = route.filter(|r| r.env_unset.iter().any(|k| k == name)) {
        format!("route '{}' env_unset", r.name)
    } else if spec.env_set.contains_key(name) {
        format!("harness '{id}' env (its adapter, or [harnesses.{id}] env)")
    } else if spec.env_unset.iter().any(|k| k == name) {
        format!("harness '{id}' adapter env_unset")
    } else {
        "this supervisor's process env (it differs from the host snapshot; was it started outside rhand?)".into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    fn tmp() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    /// Anchors rooted in a synthetic passwd home inside a temp dir (no real home touched).
    fn fake_anchors(pw: &Path) -> Anchors {
        Anchors::new(pw, BUILTIN_ANCHORS.iter().copied()).unwrap()
    }

    struct Fixture {
        _t: tempfile::TempDir,
        root: PathBuf,
        pw: PathBuf,
        anchors: Anchors,
    }

    fn fixture() -> Fixture {
        let t = tmp();
        let root = std::fs::canonicalize(t.path()).unwrap();
        let pw = root.join("pw");
        std::fs::create_dir_all(pw.join(".codex")).unwrap();
        let anchors = fake_anchors(&pw);
        let fx = Fixture {
            _t: t,
            root,
            pw,
            anchors,
        };
        std::fs::create_dir_all(fx.root.join("h/home")).unwrap();
        std::fs::set_permissions(
            fx.root.join("h/home"),
            std::fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        fx
    }

    fn host_file(fx: &Fixture, body: &str) -> String {
        let p = fx.root.join("h/host.toml");
        std::fs::write(&p, body).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        p.to_string_lossy().into_owned()
    }

    fn basic(fx: &Fixture) -> String {
        format!(
            "store = \"{r}/h/store\"\n[env]\nHOME = \"{r}/h/home\"\n",
            r = fx.root.display()
        )
    }

    fn p(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn builds_e_from_inherit_env_owned_and_plumbing() {
        let fx = fixture();
        let h = host_file(&fx, &basic(&fx));
        let caller = p(&[
            ("PATH", "/usr/bin"),
            ("LC_ALL", "C"),
            ("TERM", ""),
            ("ANTHROPIC_API_KEY", "sk-x"),
            ("CLAUDE_CONFIG_DIR", "/x"),
            ("RHAND_RUNS_DIR", "/elsewhere"),
            ("RHAND_CONFIG", "/personal.toml"),
            ("RHAND_DEPTH", "2"),
            ("FOO", "bar"),
        ]);
        let b = build(&h, &caller, &fx.anchors).unwrap();
        let e = &b.snapshot.env;
        let names: Vec<&str> = e.keys().map(String::as_str).collect();
        assert_eq!(
            names,
            [
                "HOME",
                "LC_ALL",
                "PATH",
                "RHAND_DEPTH",
                "RHAND_HOME",
                "RHAND_HOST",
                "RHAND_NO_USER_CONFIG"
            ]
        );
        assert_eq!(e["RHAND_HOME"], format!("{}/h/store", fx.root.display()));
        assert_eq!(e["RHAND_HOST"], h);
        assert_eq!(b.notices.len(), 1, "{:?}", b.notices);
        assert!(b.notices[0].contains("RHAND_CONFIG"), "{:?}", b.notices);
    }

    #[test]
    fn fail_loud_rows() {
        let fx = fixture();
        let r = fx.root.display().to_string();
        let anchors = &fx.anchors;
        let err = |body: &str| build(&host_file(&fx, body), &BTreeMap::new(), anchors).unwrap_err();
        assert!(build("", &BTreeMap::new(), anchors)
            .unwrap_err()
            .contains("set but empty"));
        assert!(build("rel/h.toml", &BTreeMap::new(), anchors)
            .unwrap_err()
            .contains("absolute"));
        assert!(build("~/h.toml", &BTreeMap::new(), anchors)
            .unwrap_err()
            .contains("absolute"));
        assert!(build("/a/../h.toml", &BTreeMap::new(), anchors)
            .unwrap_err()
            .contains("absolute"));
        assert!(build(&format!("{r}/nope.toml"), &BTreeMap::new(), anchors)
            .unwrap_err()
            .contains("does not exist"));
        assert!(err("stor = 1").contains("knows: store, config, inherit, env"));
        assert!(err(&format!(
            "store = \"{r}/s\"\n[env]\n\"A=B\" = \"x\"\nHOME = \"{r}/h/home\""
        ))
        .contains("contains '='"));
        let nul = err(&format!(
            "store = \"{r}/s\"\n[env]\nHOME = \"{r}/h/home\"\nX = \"a\\u0000secretvalue\""
        ));
        assert!(
            nul.contains("contains NUL") && !nul.contains("secretvalue"),
            "{nul}"
        );
        assert!(err("[env]\nHOME = \"/x\"").contains("store is required"));
        assert!(err(&format!("store = \"{r}/s\"\n[env]\nX = \"1\"")).contains("needs its own HOME"));
        assert!(err(&format!(
            "store = \"{r}/s\"\ninherit = [\"HOME\"]\n[env]\nHOME = \"{r}/h/home\""
        ))
        .contains("would inherit HOME"));
        assert!(err(&format!(
            "store = \"{r}/s\"\ninherit = [\"XDG_*\"]\n[env]\nHOME = \"{r}/h/home\""
        ))
        .contains("would inherit XDG_CONFIG_HOME"));
        assert!(err(&format!(
            "store = \"{r}/s\"\ninherit = [\"RHAND_*\"]\n[env]\nHOME = \"{r}/h/home\""
        ))
        .contains("RHAND_*"));
        assert!(err(&format!(
            "store = \"{r}/s\"\ninherit = [\"*\"]\n[env]\nHOME = \"{r}/h/home\""
        ))
        .contains("RHAND_*"));
        for k in ["RHAND_RUNS_DIR", "RHAND_HOME", "RHAND_HOST", "RHAND_DEPTH"] {
            assert!(
                err(&format!(
                    "store = \"{r}/s\"\n[env]\nHOME = \"{r}/h/home\"\n{k} = \"x\""
                ))
                .contains(&format!("may not set {k}")),
                "{k}"
            );
        }
        assert!(err(&format!(
            "store = \"{r}/s\"\nconfig = \"{r}/none.toml\"\n[env]\nHOME = \"{r}/h/home\""
        ))
        .contains("does not exist"));
        assert!(err(&format!(
            "store = \"{r}/s\"\n[env]\nHOME = \"{r}/h/nohome\""
        ))
        .contains("install -d -m 700"));
        assert!(err(&format!(
            "store = \"{r}/s\"\n[env]\nHOME = \"{}\"",
            fx.pw.display()
        ))
        .contains("is your personal home"));
        assert!(err(&format!(
            "store = \"{}/.local/state/rhand/x\"\n[env]\nHOME = \"{r}/h/home\"",
            fx.pw.display()
        ))
        .contains("personal rhand home"));
        // Row 4: group-writable host file.
        let h = host_file(&fx, &basic(&fx));
        std::fs::set_permissions(&h, std::fs::Permissions::from_mode(0o620)).unwrap();
        assert!(build(&h, &BTreeMap::new(), anchors)
            .unwrap_err()
            .contains("chmod 600"));
    }

    #[test]
    fn config_alias_into_personal_rhand_config_is_refused() {
        let fx = fixture();
        let r = fx.root.display().to_string();
        let alias = fx.root.join("h/cfg.toml");
        symlink(fx.pw.join(".config/rhand/config.toml"), &alias).unwrap();
        let e = build(
            &host_file(
                &fx,
                &format!(
                    "store = \"{r}/s\"\nconfig = \"{}\"\n[env]\nHOME = \"{r}/h/home\"",
                    alias.display()
                ),
            ),
            &BTreeMap::new(),
            &fx.anchors,
        )
        .unwrap_err();
        assert!(e.contains("personal rhand home"), "{e}");
    }

    #[test]
    fn normalize_resolves_links_and_missing_tails() {
        let fx = fixture();
        let link = fx.root.join("alias");
        symlink(&fx.pw, &link).unwrap();
        assert_eq!(
            normalize(&link.join(".codex/new/x")).unwrap(),
            fx.pw.join(".codex/new/x")
        );
        let rel = fx.root.join("rel");
        symlink("pw/.codex", &rel).unwrap();
        assert_eq!(normalize(&rel.join("a")).unwrap(), fx.pw.join(".codex/a"));
        let up = fx.root.join("h/up");
        symlink("../pw/.gemini/y", &up).unwrap();
        assert_eq!(normalize(&up).unwrap(), fx.pw.join(".gemini/y"));
        assert!(normalize(Path::new("/a/../b")).is_err());
        assert!(fx
            .anchors
            .hit(&normalize(&up).unwrap())
            .unwrap()
            .contains("gemini"));
        assert!(
            fx.anchors.hit(&fx.pw.join("projects")).is_none(),
            "the passwd home is exact-match"
        );
    }

    fn codex_loc(
        kind: rhand_core::LocatorKind,
        under: &str,
        under_home: &str,
        depth: u8,
    ) -> Locator {
        Locator {
            kind,
            env: vec![rhand_core::EnvPath {
                var: "CODEX_HOME".into(),
                under: under.into(),
            }],
            under_home: under_home.into(),
            depth,
        }
    }

    #[test]
    fn locator_scan_catches_nested_links_and_fails_closed() {
        use rhand_core::LocatorKind::*;
        let fx = fixture();
        let ch = fx.root.join("h/codex");
        let sessions = codex_loc(Sessions, "sessions", ".codex/sessions", 4);
        let config = codex_loc(Config, "", ".codex", 1);
        let env = p(&[("CODEX_HOME", ch.to_str().unwrap()), ("HOME", "/nowhere")]);
        let check = |loc: &Locator| {
            let (path, from) = resolve_locator(loc, &env).unwrap();
            let mut budget = SCAN_ENTRY_CAP;
            check_locator(
                "codex",
                loc,
                &path,
                &from,
                &fx.anchors,
                "/h.toml",
                &mut budget,
            )
        };
        // Missing home: fine.
        check(&config).unwrap();
        std::fs::create_dir_all(ch.join("sessions/2026/10")).unwrap();
        std::fs::write(ch.join("sessions/2026/10/r.jsonl"), "{}").unwrap();
        check(&sessions).unwrap();
        // Nested link at depth 2 into the personal sessions tree.
        symlink(
            fx.pw.join(".codex/sessions/2026/11"),
            ch.join("sessions/2026/11"),
        )
        .unwrap();
        let e = check(&sessions).unwrap_err();
        assert!(e.contains("symlink into your personal codex home"), "{e}");
        std::fs::remove_file(ch.join("sessions/2026/11")).unwrap();
        // Dangling link fails closed.
        symlink(fx.root.join("gone"), ch.join("sessions/2026/x")).unwrap();
        assert!(check(&sessions).unwrap_err().contains("cannot be resolved"));
        std::fs::remove_file(ch.join("sessions/2026/x")).unwrap();
        // Top-level auth.json link (REM §4.4).
        symlink(fx.pw.join(".codex/auth.json"), ch.join("auth.json")).unwrap();
        assert!(check(&config).unwrap_err().contains("symlink into"));
        std::fs::remove_file(ch.join("auth.json")).unwrap();
        // Beyond the scan depth: not visited.
        std::fs::create_dir_all(ch.join("sessions/2026/10/01/deep")).unwrap();
        symlink(fx.pw.join(".codex"), ch.join("sessions/2026/10/01/deep/l")).unwrap();
        check(&sessions).unwrap();
        // The locator itself inside an anchor (non-existent path, lexical).
        let env2 = p(&[(
            "CODEX_HOME",
            fx.pw.join(".codex/rhand-guard-x").to_str().unwrap(),
        )]);
        let (path, from) = resolve_locator(&config, &env2).unwrap();
        let mut b = SCAN_ENTRY_CAP;
        let e = check_locator(
            "codex",
            &config,
            &path,
            &from,
            &fx.anchors,
            "/h.toml",
            &mut b,
        )
        .unwrap_err();
        assert!(
            e.contains("CODEX_HOME = ") && e.contains("inside your personal codex home"),
            "{e}"
        );
        // Unreadable directory fails closed.
        let locked = ch.join("sessions/2027");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let r = check(&sessions);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
        if unsafe { libc::geteuid() } != 0 {
            assert!(r.unwrap_err().contains("cannot be resolved"));
        }
    }

    #[test]
    fn scan_cost_on_a_realistic_sessions_tree() {
        use rhand_core::LocatorKind::*;
        let fx = fixture();
        let ch = fx.root.join("h/codex");
        // 12 months x 30 days x 34 files ~= 12,240 rollouts (REM §4.4 saw ~10,900).
        for m in 1..=12 {
            for d in 1..=30 {
                let dir = ch.join(format!("sessions/2026/{m:02}/{d:02}"));
                std::fs::create_dir_all(&dir).unwrap();
                for f in 0..34 {
                    std::fs::write(dir.join(format!("r{f}.jsonl")), "").unwrap();
                }
            }
        }
        let loc = codex_loc(Sessions, "sessions", ".codex/sessions", 4);
        let env = p(&[("CODEX_HOME", ch.to_str().unwrap())]);
        let (path, from) = resolve_locator(&loc, &env).unwrap();
        let t = std::time::Instant::now();
        let mut b = SCAN_ENTRY_CAP;
        check_locator("codex", &loc, &path, &from, &fx.anchors, "/h.toml", &mut b).unwrap();
        let ms = t.elapsed().as_millis();
        eprintln!("scan of {} entries took {ms} ms", SCAN_ENTRY_CAP - b);
        assert!(ms < 2000, "scan took {ms} ms");
        let mut small = 100;
        let e = check_locator(
            "codex",
            &loc,
            &path,
            &from,
            &fx.anchors,
            "/h.toml",
            &mut small,
        )
        .unwrap_err();
        assert!(e.contains("refuses what it cannot check"), "{e}");
    }

    #[test]
    fn ancestor_decision_ignores_root_configuration() {
        let pw = Path::new("/export/u");
        let codex = rhand_core::Ancestors {
            from_git_root: true,
            files: vec!["AGENTS.md".into(), "AGENTS.override.md".into()],
        };
        let has_agents = |p: &Path| p == Path::new("/export/u/AGENTS.md");
        let none = |_: &Path| false;
        // A nested repo under the passwd home: refused whatever root markers say (§16.1),
        // including a custom project_root_markers that would or would not reach ~.
        for cwd in [
            "/export/u/projects/repo",
            "/export/u/projects/repo/sub",
            "/export/u/x",
        ] {
            assert_eq!(
                ancestor_decision(Path::new(cwd), pw, &codex, false, has_agents),
                AncestorDecision::Refuse(PathBuf::from("/export/u/AGENTS.md")),
                "{cwd}"
            );
            assert_eq!(
                ancestor_decision(Path::new(cwd), pw, &codex, false, none),
                AncestorDecision::Allow
            );
        }
        let ov = |p: &Path| p == Path::new("/export/u/AGENTS.override.md");
        assert!(matches!(
            ancestor_decision(Path::new("/export/u/r"), pw, &codex, false, ov),
            AncestorDecision::Refuse(_)
        ));
        assert_eq!(
            ancestor_decision(Path::new("/srv/r"), pw, &codex, false, has_agents),
            AncestorDecision::Allow
        );
        assert_eq!(
            ancestor_decision(Path::new("/export/user2/r"), pw, &codex, false, has_agents),
            AncestorDecision::Allow
        );
        let claude = rhand_core::Ancestors {
            from_git_root: false,
            files: vec!["CLAUDE.md".into(), ".claude/**".into()],
        };
        assert_eq!(
            ancestor_decision(Path::new("/export/u/r"), pw, &claude, true, none),
            AncestorDecision::Exclude(vec![
                "/export/u/CLAUDE.md".into(),
                "/export/u/.claude/**".into()
            ])
        );
        assert_eq!(
            ancestor_decision(Path::new("/srv/r"), pw, &claude, true, none),
            AncestorDecision::Allow
        );
    }

    #[test]
    fn flag_forms() {
        assert!(is_flag("--settings", "--settings"));
        assert!(is_flag("--settings={}", "--settings"));
        assert!(!is_flag("--settingsx", "--settings"));
        assert!(is_flag("--setting-sources=user", "--setting-sources"));
        assert!(is_flag("-C", "-C") && is_flag("-C/tmp", "-C") && is_flag("--cd=/x", "--cd"));
        let a = |v: &[&str]| {
            codex_args_select_provider(&v.iter().map(|s| s.to_string()).collect::<Vec<_>>())
        };
        assert!(a(&["--oss"]));
        assert!(a(&["--local-provider", "ollama"]) && a(&["--local-provider=lmstudio"]));
        assert!(a(&["-p", "x"]) && a(&["-px"]) && a(&["--profile", "x"]) && a(&["--profile=x"]));
        assert!(a(&["-c", "model_provider=oss"]) && a(&["-cmodel_provider=oss"]));
        assert!(a(&["--config", "model_provider=x"]) && a(&["--config=model_provider=x"]));
        assert!(a(&["-c", "profile=x"]));
        assert!(!a(&["-c", "model=gpt-5"]) && !a(&["--json"]) && !a(&[]));
    }

    #[test]
    fn codex_config_reading() {
        let codex_config2 = |t: Option<&str>| codex_config(t, None);
        assert_eq!(codex_config(None, None), CodexConfig::Native);
        assert_eq!(codex_config2(Some("model = \"x\"")), CodexConfig::Native);
        assert_eq!(
            codex_config2(Some("model_provider = \"oss\"")),
            CodexConfig::Skip
        );
        assert_eq!(codex_config2(Some("profile = \"p\"")), CodexConfig::Skip);
        assert_eq!(codex_config2(Some("not = [toml")), CodexConfig::Skip);
        assert_eq!(
            codex_config2(Some("cli_auth_credentials_store = \"keyring\"")),
            CodexConfig::Keyring
        );
        assert_eq!(
            codex_config2(Some("cli_auth_credentials_store = \"auto\"")),
            CodexConfig::Keyring
        );
        assert_eq!(
            codex_config2(Some("cli_auth_credentials_store = \"file\"")),
            CodexConfig::Native
        );
    }

    /// H2S-H1: every place the run store touches is guarded, with synthetic anchors.
    #[test]
    fn store_descendants_are_guarded() {
        let fx = fixture();
        let personal_runs = fx.pw.join(".local/state/rhand/runs");
        std::fs::create_dir_all(&personal_runs).unwrap();
        let home = fx.root.join("h/home");
        let fresh = |name: &str| {
            let st = fx.root.join(name);
            std::fs::create_dir_all(&st).unwrap();
            st
        };
        let st = fresh("s1");
        own_paths_guard("/h.toml", &home, &st, None, &fx.anchors).unwrap();
        symlink(&personal_runs, st.join("runs")).unwrap();
        let e = own_paths_guard("/h.toml", &home, &st, None, &fx.anchors).unwrap_err();
        assert!(
            e.contains("store runs = ") && e.contains("personal rhand home"),
            "{e}"
        );
        let st = fresh("s2");
        std::fs::create_dir_all(st.join("index")).unwrap();
        symlink(
            fx.pw.join(".local/state/rhand/index/sessions.ndjson"),
            st.join("index/sessions.ndjson"),
        )
        .unwrap();
        let e = own_paths_guard("/h.toml", &home, &st, None, &fx.anchors).unwrap_err();
        assert!(e.contains("store index/sessions.ndjson"), "{e}");
        let st = fresh("s3");
        std::fs::create_dir_all(st.join("runs")).unwrap();
        symlink(&personal_runs, st.join("runs/01JX")).unwrap();
        let e = own_paths_guard("/h.toml", &home, &st, None, &fx.anchors).unwrap_err();
        assert!(
            e.contains("is a symlink into your personal rhand home"),
            "{e}"
        );
    }

    /// H2S-M1: a dangling component anywhere in the ancestry is reported; a missing tail is not.
    #[test]
    fn resolve_reports_dangling_ancestors_only() {
        let fx = fixture();
        symlink(fx.root.join("missing"), fx.root.join("dangling")).unwrap();
        let (_, d) = resolve(&fx.root.join("dangling/sub/x")).unwrap();
        assert!(d.unwrap().contains("does not resolve"));
        let (n, d) = resolve(&fx.root.join("h/not-yet/sub")).unwrap();
        assert!(d.is_none());
        assert_eq!(n, fx.root.join("h/not-yet/sub"));
        // The anchor is still found through a dangling link into it.
        symlink(fx.pw.join(".codex/gone"), fx.root.join("into")).unwrap();
        let (n, d) = resolve(&fx.root.join("into/auth.json")).unwrap();
        assert!(d.is_some() && fx.anchors.hit(&n).unwrap().contains("codex"));
        let loc = codex_loc(rhand_core::LocatorKind::Config, "", ".codex", 1);
        let env = p(&[("CODEX_HOME", fx.root.join("dangling/sub").to_str().unwrap())]);
        let (path, from) = resolve_locator(&loc, &env).unwrap();
        let mut b = SCAN_ENTRY_CAP;
        let e =
            check_locator("codex", &loc, &path, &from, &fx.anchors, "/h.toml", &mut b).unwrap_err();
        assert!(e.contains("does not resolve"), "{e}");
    }

    /// Row 11 branches the e2e suite cannot reach cheaply (review F5).
    #[test]
    fn declared_home_must_be_a_private_directory() {
        let fx = fixture();
        let r = fx.root.display().to_string();
        let file_home = fx.root.join("h/file-home");
        std::fs::write(&file_home, "").unwrap();
        let gw = fx.root.join("h/gw-home");
        std::fs::create_dir_all(&gw).unwrap();
        std::fs::set_permissions(&gw, std::fs::Permissions::from_mode(0o770)).unwrap();
        for (home, needle) in [
            (file_home.display().to_string(), "is not a directory"),
            (
                gw.display().to_string(),
                "is group/world-writable (mode 770); chmod 700",
            ),
        ] {
            let e = build(
                &host_file(&fx, &format!("store = \"{r}/s\"\n[env]\nHOME = \"{home}\"")),
                &BTreeMap::new(),
                &fx.anchors,
            )
            .unwrap_err();
            assert!(e.contains(needle), "{e}");
        }
    }

    /// H2S-M3: an argv credential-store override is the effective one.
    #[test]
    fn codex_keyring_override_in_argv() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        for args in [
            v(&["-c", "cli_auth_credentials_store=\"keyring\""]),
            v(&["-ccli_auth_credentials_store=keyring"]),
            v(&["--config", "cli_auth_credentials_store='auto'"]),
            v(&["--config=cli_auth_credentials_store=\"auto\""]),
        ] {
            let store = codex_args_credential_store(&args);
            assert_eq!(
                codex_config(None, store.as_deref()),
                CodexConfig::Keyring,
                "{args:?}"
            );
        }
        // H2S2-M1: values codex decodes as TOML (escapes, comments, quoted keys) and anything
        // that is not exactly `file` refuse.
        for args in [
            v(&["-c", r#"cli_auth_credentials_store="key\u0072ing""#]),
            v(&["-c", r#"cli_auth_credentials_store="keyring" # comment"#]),
            v(&["--config", r#""cli_auth_credentials_store" = 'auto'"#]),
            v(&["-c", r#" cli_auth_credentials_store = """keyring""" "#]),
            v(&["-c", "cli_auth_credentials_store=ephemeral"]),
            v(&["-c", "cli_auth_credentials_store=1"]),
            v(&["-c", r#"cli_auth_credentials_store="file" junk"#]),
        ] {
            let store = codex_args_credential_store(&args);
            assert_eq!(
                codex_config(None, store.as_deref()),
                CodexConfig::Keyring,
                "{args:?} -> {store:?}"
            );
        }
        for args in [
            v(&["-c", "cli_auth_credentials_store=file"]),
            v(&["-c", r#"cli_auth_credentials_store = "file" # ok"#]),
            v(&["-c", r#"'cli_auth_credentials_store'="fil\u0065""#]),
        ] {
            let store = codex_args_credential_store(&args);
            assert_eq!(
                codex_config(
                    Some("cli_auth_credentials_store = \"keyring\""),
                    store.as_deref()
                ),
                CodexConfig::Native,
                "{args:?} -> {store:?}"
            );
        }
        let file = codex_args_credential_store(&v(&["-c", "cli_auth_credentials_store=\"file\""]));
        assert_eq!(file.as_deref(), Some("file"));
        assert_eq!(
            codex_config(
                Some("cli_auth_credentials_store = \"keyring\""),
                file.as_deref()
            ),
            CodexConfig::Native,
            "a file override is honored over the base config"
        );
        let last = codex_args_credential_store(&v(&[
            "-c",
            "cli_auth_credentials_store=file",
            "-c",
            "cli_auth_credentials_store=keyring",
        ]));
        assert_eq!(last.as_deref(), Some("keyring"), "the last override wins");
        assert_eq!(
            codex_args_credential_store(&v(&["-c", "model=x", "--json"])),
            None
        );
    }

    /// T12: every `RHAND_` name read under crates/*/src is classified (inventory only).
    #[test]
    fn every_rhand_name_is_classified() {
        let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let mut names = BTreeSet::new();
        let mut stack: Vec<PathBuf> = std::fs::read_dir(crates)
            .unwrap()
            .filter_map(|e| Some(e.ok()?.path().join("src")))
            .filter(|p| p.is_dir())
            .collect();
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    stack.push(p);
                } else if p.extension().is_some_and(|x| x == "rs") {
                    let text = std::fs::read_to_string(&p).unwrap();
                    for (i, _) in text.match_indices("\"RHAND_") {
                        let rest = &text[i + 1..];
                        let end = rest
                            .find(|c: char| {
                                !(c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
                            })
                            .unwrap_or(rest.len());
                        let name = &rest[..end];
                        // `"RHAND_{}_BIN"`: the dynamic binary family.
                        let next = rest[end..].chars().next();
                        names.insert(if next == Some('{') {
                            "RHAND_{ID}_BIN".to_string()
                        } else {
                            name.to_string()
                        });
                    }
                }
            }
        }
        let classify = |n: &str| -> Option<&str> {
            if PLUMBING.contains(&n) {
                Some("copied")
            } else if OWNED.contains(&n) {
                Some("owned")
            } else if INTERNAL.contains(&n) {
                Some("reserved")
            } else if n == "RHAND_BUILD_COMMIT" {
                Some("build-time (env!), never read at run time")
            } else if n == "RHAND_" || n == "RHAND__BIN" {
                Some("a prefix test, not a name")
            } else if ALLOWED_DECLARED.contains(&n)
                || n.starts_with("RHAND_API_")
                || n == "RHAND_{ID}_BIN"
                || (n.ends_with("_BIN") && n.len() > "RHAND__BIN".len())
            {
                Some("allowed-declared")
            } else {
                None
            }
        };
        let unclassified: Vec<&String> = names.iter().filter(|n| classify(n).is_none()).collect();
        assert!(names.len() > 10, "scan found too few names: {names:?}");
        assert!(unclassified.is_empty(), "unclassified RHAND_ names (add each to host.rs PLUMBING/OWNED/INTERNAL/ALLOWED_DECLARED): {unclassified:?}");
    }
}
