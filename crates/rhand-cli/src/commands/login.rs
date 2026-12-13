//! `rhand login <harness> [-- <native args>]` (hosted only, DESIGN §4): run the harness's own
//! login inside the hosted environment, then show its native login status.
//!
//! rhand never opens or prints a credential: the native CLI owns the login flow and the
//! credential file. This module only prepares the directory, builds the environment, attaches
//! the terminal and mirrors the exit code.

use crate::context;
use crate::exit::{self, CliError, CliResult};
use rhand_core::{Harness, LocatorKind, Registry};
use rhand_runtime::host::{self, Anchors};
use serde_json::Value;
use std::collections::BTreeMap;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Cap on the native status command, like the doctor version probe.
pub const STATUS_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// What the native status command said (exit 0 = logged in).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginState {
    LoggedIn(String),
    NotLoggedIn(String),
    Unknown(String),
}

impl LoginState {
    pub fn render(&self) -> String {
        match self {
            LoginState::LoggedIn(l) if l.is_empty() => "logged in".into(),
            LoginState::LoggedIn(l) => format!("logged in: {l}"),
            LoginState::NotLoggedIn(l) if l.is_empty() => "not logged in".into(),
            LoginState::NotLoggedIn(l) => format!("not logged in: {l}"),
            LoginState::Unknown(why) => format!("unknown: {why}"),
        }
    }
}

/// Run a harness's native status argv in this process's env (E, in hosted mode) with a 5 s
/// cap. Never launches a model call: only the adapter's `status_args` (free; ISO §1).
pub async fn probe_status(bin: PathBuf, args: Vec<String>) -> LoginState {
    let mut cmd = tokio::process::Command::new(&bin);
    cmd.args(&args)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let out = match tokio::time::timeout(STATUS_PROBE_TIMEOUT, cmd.output()).await {
        Err(_) => {
            return LoginState::Unknown(format!(
                "`{} {}` timed out after {}s",
                bin.display(),
                args.join(" "),
                STATUS_PROBE_TIMEOUT.as_secs()
            ))
        }
        Ok(Err(e)) => {
            return LoginState::Unknown(format!("could not execute {}: {e}", bin.display()))
        }
        Ok(Ok(o)) => o,
    };
    let line = status_line(
        &String::from_utf8_lossy(&out.stdout),
        &String::from_utf8_lossy(&out.stderr),
    );
    if out.status.success() {
        LoginState::LoggedIn(line)
    } else {
        LoginState::NotLoggedIn(line)
    }
}

/// The one line shown for a native status output.
///
/// - A JSON object (claude `auth status --json`) is reduced to its non-identifying state keys,
///   so an account email or id is never echoed.
/// - Otherwise the first non-empty line of stdout, else of stderr, skipping `WARNING:` lines
///   (codex prints a PATH-alias warning before its answer).
pub fn status_line(stdout: &str, stderr: &str) -> String {
    redact_status(&raw_status_line(stdout, stderr))
}

/// Status text can echo part of a key (codex: `Logged in using an API key - sk-proj-***12345`).
/// Run it through rhand's secret redaction, then blank any remaining `sk-` token whole, so a
/// masked form the patterns miss is still never printed.
fn redact_status(line: &str) -> String {
    rhand_runtime::redact_secrets(line)
        .split(' ')
        .map(|w| {
            if w.trim_start_matches(|c: char| !c.is_ascii_alphanumeric())
                .starts_with("sk-")
                && !w.ends_with("<redacted>")
            {
                "sk-<redacted>"
            } else {
                w
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn raw_status_line(stdout: &str, stderr: &str) -> String {
    const SAFE_KEYS: &[&str] = &["loggedIn", "authMethod", "apiProvider"];
    if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(stdout.trim()) {
        let kept: serde_json::Map<String, Value> = map
            .into_iter()
            .filter(|(k, v)| SAFE_KEYS.contains(&k.as_str()) && !v.is_object() && !v.is_array())
            .collect();
        return Value::Object(kept).to_string();
    }
    [stdout, stderr]
        .iter()
        .flat_map(|t| t.lines())
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with("WARNING:"))
        .unwrap_or("")
        .chars()
        .take(200)
        .collect()
}

/// Display variables to add to E: those captured from the caller that E does not already
/// carry (a name E declares or inherits is never overridden).
pub fn login_env(
    e: &BTreeMap<String, String>,
    display: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut out = e.clone();
    for (k, v) in display {
        out.entry(k.clone()).or_insert_with(|| v.clone());
    }
    out
}

/// Personal anchors as the locator guard knows them: built-ins plus every registered
/// harness's locator defaults.
fn anchors_for(registry: &Registry) -> CliResult<Anchors> {
    let mut defaults: Vec<(String, String)> = host::BUILTIN_ANCHORS
        .iter()
        .map(|(u, o)| (u.to_string(), o.to_string()))
        .collect();
    for h in registry.all() {
        for l in h.home().iter().flat_map(|x| x.locators.iter()) {
            if !l.under_home.is_empty() {
                defaults.push((l.under_home.clone(), h.id()));
            }
        }
    }
    let pw = host::passwd_home().map_err(CliError::failed)?;
    Anchors::new(&pw, defaults.iter().map(|(u, o)| (u.as_str(), o.as_str())))
        .map_err(CliError::failed)
}

/// Create `dir` (and missing parents) with mode 0700; an existing directory is left alone.
/// The guard ran before this, but a link placed in between would redirect the creation, so
/// the created path is resolved again: if it now lands in a personal anchor, only the
/// directories created here are removed and the login is refused (exit 2).
fn ensure_private_dir(dir: &Path, anchors: &Anchors) -> CliResult<()> {
    if dir.is_dir() {
        return Ok(());
    }
    let missing: Vec<&Path> = dir
        .ancestors()
        .take_while(|p| p.symlink_metadata().is_err())
        .collect();
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|e| {
            CliError::failed(format!(
                "cannot create the login directory {} (mode 0700): {e}. Create it yourself: install -d -m 700 {}",
                dir.display(),
                dir.display()
            ))
        })?;
    let problem = match host::normalize(dir) {
        Ok(n) => anchors.hit(&n).map(|a| format!("resolves into {a}")),
        Err(e) => Some(format!("cannot be resolved ({e})")),
    };
    if let Some(problem) = problem {
        for p in &missing {
            let _ = std::fs::remove_dir(p);
        }
        return Err(CliError::usage(format!(
            "the login directory {} {problem} after it was created; hosted mode never writes a login there. Removed what was created; check for a symlink on that path",
            dir.display()
        )));
    }
    Ok(())
}

/// The directory the login will write into: the auth-file locator's parent, else the first
/// directory-shaped locator.
fn login_dir(h: &dyn Harness, env: &BTreeMap<String, String>) -> Option<PathBuf> {
    let home = h.home()?;
    if let Some(loc) = home
        .locators
        .iter()
        .find(|l| l.kind == LocatorKind::AuthFile)
    {
        let (p, _) = host::resolve_locator(loc, env)?;
        return p.parent().map(Path::to_path_buf);
    }
    let loc = home.locators.iter().find(|l| l.depth > 0)?;
    host::resolve_locator(loc, env).map(|(p, _)| p)
}

/// Why a harness has no login command, in the words that teach the fix (DESIGN §5 row 25).
fn no_login_message(id: &str, declared: bool) -> String {
    if id == "api" {
        "'api' has no login: keys come from routes (see `rhand list routes`)".into()
    } else if declared {
        format!("'{id}' declares no login command; add login = [...] to its [harnesses.{id}] home table")
    } else {
        format!("'{id}' has no login command rhand knows; sign in with its own CLI inside the environment")
    }
}

/// Row 24: the personal-mode refusal, naming the native command when it can be found.
fn personal_mode_error(harness: &str) -> CliError {
    let native = context::load_config()
        .ok()
        .and_then(|c| context::build_registry(&c).ok())
        .and_then(|r| r.get(harness).ok())
        .and_then(|h| {
            let args = h.home()?.login_args?;
            Some(
                std::iter::once(h.manifest().default_binary)
                    .chain(args)
                    .collect::<Vec<_>>()
                    .join(" "),
            )
        })
        .unwrap_or_else(|| format!("{harness}'s own login command"));
    CliError::usage(format!(
        "rhand login sets up a login inside a hosted environment (RHAND_HOST); for your personal login run `{native}`"
    ))
}

pub async fn run(harness: String, native_args: Vec<String>) -> CliResult {
    let Some(snapshot) = host::active() else {
        return Err(personal_mode_error(&harness));
    };
    let (config, registry) = context::load()?;
    let h = registry.get(&harness)?;
    let id = h.id();
    let home = h.home();
    let Some(login_args) = home.as_ref().and_then(|x| x.login_args.clone()) else {
        return Err(CliError::usage(no_login_message(
            &id,
            config.harnesses.contains_key(&id),
        )));
    };
    let manifest = h.manifest();
    let bin = rhand_runtime::resolve_binary(&manifest).map_err(CliError::usage)?;
    if let Some(dir) = login_dir(h.as_ref(), &snapshot.env) {
        ensure_private_dir(&dir, &anchors_for(&registry)?)?;
    }
    let env = login_env(&snapshot.env, &host::display_env());
    let cwd = snapshot.env.get("HOME").ok_or_else(|| {
        CliError::usage("the hosted environment has no HOME (internal inconsistency)")
    })?;
    let status = std::process::Command::new(&bin)
        .args(login_args.iter().chain(native_args.iter()))
        .env_clear()
        .envs(&env)
        .current_dir(cwd)
        .status()
        .map_err(|e| {
            CliError::failed(format!(
                "could not run {} {}: {e}",
                bin.display(),
                login_args.join(" ")
            ))
        })?;
    let code = status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0));
    if let Some(status_args) = home
        .as_ref()
        .map(|x| x.status_args.clone())
        .filter(|a| !a.is_empty())
    {
        let state = probe_status(bin, status_args).await;
        crate::render::write_stdout(&format!("{id} login status: {}\n", state.render()))?;
    }
    Ok(if code == 0 { exit::SUCCEEDED } else { code })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_line_drops_identity_keys_from_json() {
        let json = r#"{"loggedIn":true,"authMethod":"oauth","email":"a@b.c","orgId":"o","configDirectory":"/x"}"#;
        let line = status_line(json, "");
        assert!(
            line.contains("loggedIn") && line.contains("authMethod"),
            "{line}"
        );
        assert!(!line.contains("a@b.c") && !line.contains("orgId") && !line.contains("/x"));
    }

    #[test]
    fn status_line_skips_warnings_and_falls_back_to_stderr() {
        assert_eq!(
            status_line("", "WARNING: proceeding\nNot logged in\n"),
            "Not logged in"
        );
        assert_eq!(status_line("Logged in\nmore", "x"), "Logged in");
        assert_eq!(status_line("", ""), "");
    }

    #[test]
    fn status_line_never_prints_key_fragments() {
        // The exact line codex 0.163 prints for an API-key login (H3 review F1).
        let line = status_line("Logged in using an API key - sk-proj-***12345\n", "");
        assert_eq!(line, "Logged in using an API key - sk-<redacted>");
        for raw in [
            "key sk-ant-api03-AbCdEf123 ok",
            "sk-****abcd",
            "(sk-proj-***12345)",
            "Bearer abc.def",
        ] {
            let out = status_line(raw, "");
            assert!(
                !out.contains("12345")
                    && !out.contains("AbCdEf")
                    && !out.contains("abcd")
                    && !out.contains("abc.def"),
                "{raw} -> {out}"
            );
        }
    }

    #[test]
    fn ensure_private_dir_creates_0700_outside_anchors_and_undoes_a_redirect() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let tmp = tempfile::tempdir().unwrap();
        let t = std::fs::canonicalize(tmp.path()).unwrap();
        let pw = t.join("pw");
        std::fs::create_dir_all(pw.join(".codex")).unwrap();
        let anchors = Anchors::new(&pw, [(".codex", "codex")]).unwrap();

        let ok = t.join("outside/a/b");
        ensure_private_dir(&ok, &anchors).unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&ok), mode(&t.join("outside/a"))), (0o700, 0o700));

        // A link placed after the guard: the creation lands inside the anchor.
        symlink(pw.join(".codex"), t.join("link")).unwrap();
        let err = ensure_private_dir(&t.join("link/sub/deeper"), &anchors).unwrap_err();
        assert_eq!(err.code, exit::USAGE);
        assert!(
            err.message.contains("personal codex home"),
            "{}",
            err.message
        );
        assert!(
            !pw.join(".codex/sub").exists(),
            "what was created inside the anchor is removed"
        );
        assert!(pw.join(".codex").is_dir(), "the anchor itself is untouched");
    }

    #[test]
    fn login_env_never_overrides_e() {
        let e: BTreeMap<_, _> = [("DISPLAY", ":9"), ("HOME", "/h")]
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .into();
        let d: BTreeMap<_, _> = [("DISPLAY", ":0"), ("BROWSER", "b")]
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .into();
        let out = login_env(&e, &d);
        assert_eq!(out["DISPLAY"], ":9");
        assert_eq!(out["BROWSER"], "b");
        assert_eq!(out["HOME"], "/h");
    }

    #[tokio::test]
    async fn probe_status_maps_exit_codes_and_timeouts_to_states() {
        let ok = probe_status("echo".into(), vec!["fine".into()]).await;
        assert_eq!(ok, LoginState::LoggedIn("fine".into()));
        let no = probe_status("false".into(), vec![]).await;
        assert_eq!(no, LoginState::NotLoggedIn(String::new()));
        let missing = probe_status("/nonexistent/rhand-h3".into(), vec![]).await;
        assert!(matches!(missing, LoginState::Unknown(_)));
    }

    #[test]
    fn no_login_messages_teach() {
        assert!(no_login_message("api", false).contains("routes"));
        assert!(no_login_message("x", true).contains("[harnesses.x] home"));
        assert!(no_login_message("cursor", false).contains("own CLI"));
    }
}
