//! `rhand doctor`: what each harness looks like from here. Diagnostic, so a broken
//! config is reported (exit 2) rather than hiding the harness checks.

use crate::commands::login::{probe_status, LoginState};
use crate::context::{self, StatusBinaryError};
use crate::exit::{self, CliError, CliResult};
use crate::render;
use rhand_config::{Config, Overrides};
use rhand_core::{
    now_rfc3339, Capabilities, Event, EventKind, Failure, FailureClass, HarnessInfo,
    HarnessManifest, ModelInfo, RunRequest, RunResult, Status,
};
use rhand_runtime::host::{self, HostSnapshot};
use rhand_runtime::{App, ExecOptions, Lifecycle};
use serde::Serialize;
use std::path::PathBuf;
use std::time::{Duration, Instant};

const VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(15);

const PROBE_PROMPT: &str = "Reply with exactly OK";
const CODEX_UNVERIFIABLE: &str = "unverifiable: codex reports no served model";
const ALIAS_TAG: &str = "rhand_doctor_alias";

pub async fn probe(aliases: Vec<String>, effort: Option<String>, as_json: bool) -> CliResult {
    let aliases: Vec<&str> = aliases.iter().map(|a| a.trim()).collect();
    if aliases.is_empty() || aliases.iter().any(|a| a.is_empty()) {
        return Err(CliError::usage(
            "--probe requires a non-empty alias list (e.g. --probe haiku,gpt-mini). \
             See `rhand list models`; probes are paid and there is no sweep.",
        ));
    }
    let app = context::app()?;
    let mut results = Vec::with_capacity(aliases.len());
    let mut cancelled = false;
    for alias in aliases {
        let failure = if cancelled {
            Some(Failure::new(
                FailureClass::Cancelled,
                "probe cancelled before launch",
                "doctor",
            ))
        } else if !app.config.models.contains_key(alias) {
            Some(Failure::new(
                FailureClass::InvalidRequest,
                format!(
                    "unknown model alias '{alias}'. Choose a named alias from `rhand list models`."
                ),
                "doctor",
            ))
        } else {
            None
        };
        let mut result = if let Some(failure) = failure {
            unlaunched_probe(&app, alias, effort.clone(), failure)?
        } else {
            match app.config.resolve(
                &Overrides {
                    prompt: PROBE_PROMPT.into(),
                    model: Some(alias.into()),
                    effort: effort.clone(),
                    // Fixed availability probes retain native MCP; record the opt-in per row.
                    allow_mcp: true,
                    tags: [(ALIAS_TAG.into(), alias.into())].into(),
                    ..Default::default()
                },
                &app.registry,
            ) {
                Ok(resolved) => {
                    for warning in &resolved.warnings {
                        eprintln!("rhand: warning: {warning}");
                    }
                    let workspace = ProbeWorkspace::new()?;
                    let mut request = resolved.request;
                    request.cwd = Some(workspace.path.clone());
                    // Probes are sequential: only this run owns descendants in the process.
                    let mut result = app
                        .run(
                            request,
                            ExecOptions {
                                handle_signals: true,
                                reap_descendants: true,
                                ..Default::default()
                            },
                        )
                        .await?;
                    workspace.close()?;
                    result.warnings.extend(resolved.warnings);
                    result
                }
                Err(error) => unlaunched_probe(
                    &app,
                    alias,
                    effort.clone(),
                    Failure::new(FailureClass::InvalidRequest, error.to_string(), "doctor"),
                )?,
            }
        };
        // Unlaunched rows record the same probe policy as requests that reach the runtime.
        result
            .tags
            .insert("rhand_mcp_isolation".into(), "none".into());
        cancelled |= result.status == Status::Cancelled;
        let launched = app.store.open(&result.run_id)?.state()?.child_pid.is_some();
        if launched && result.harness.id == "codex" && result.model.served.is_none() {
            result.warnings.push(CODEX_UNVERIFIABLE.into());
        }
        app.store.open(&result.run_id)?.write_result(&result)?;
        results.push(result);
    }
    if as_json {
        let rows: Vec<_> = results.iter().map(render::ResultOut::new).collect();
        render::print_line(&rows)?;
    } else {
        render::write_stdout(
            "alias\tharness\trequested\tserved\tbilling (basis)\toutcome/failure\tms\n",
        )?;
        for result in &results {
            let launched = app.store.open(&result.run_id)?.state()?.child_pid.is_some();
            let served = result.model.served.as_deref().unwrap_or_else(|| {
                if !launched {
                    "n/a (not launched)"
                } else if result.harness.id == "codex" {
                    CODEX_UNVERIFIABLE
                } else {
                    "unverifiable: not reported"
                }
            });
            let outcome = match &result.failure {
                Some(failure) => format!("{}/{}", snake(&result.status), snake(&failure.class)),
                None => snake(&result.status),
            };
            render::write_stdout(&format!(
                "{}\t{}\t{}\t{}\t{} ({})\t{}\t{}\n",
                result.tags[ALIAS_TAG],
                if result.harness.id.is_empty() {
                    "unresolved"
                } else {
                    &result.harness.id
                },
                result.model.requested.as_deref().unwrap_or("unresolved"),
                served,
                snake(&result.route.effective_billing),
                result.route.billing_basis,
                outcome,
                result.duration_ms,
            ))?;
            if let Some(failure) = &result.failure {
                eprintln!("rhand: {}: {}", result.tags[ALIAS_TAG], failure.message);
            }
        }
    }
    Ok(if results.iter().all(|r| r.status == Status::Succeeded) {
        exit::SUCCEEDED
    } else {
        exit::FAILED
    })
}

/// Own only this probe's disposable repository; never change the CLI process cwd.
struct ProbeWorkspace {
    path: PathBuf,
    removed: bool,
}

impl ProbeWorkspace {
    fn new() -> CliResult<Self> {
        use std::os::unix::fs::DirBuilderExt;
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|e| CliError::failed(format!("cannot timestamp probe workspace: {e}")))?
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("rhand-doctor-{}-{nonce}", std::process::id()));
        std::fs::DirBuilder::new().mode(0o700).create(&path)?;
        let workspace = Self {
            path,
            removed: false,
        };
        let mut git = std::process::Command::new("git");
        git.current_dir(&workspace.path)
            .args(["init", "--quiet", "--template="]);
        // Caller Git redirects must not initialize a repository outside this workspace.
        for (key, _) in std::env::vars_os() {
            if key.to_str().is_some_and(|key| key.starts_with("GIT_")) {
                git.env_remove(key);
            }
        }
        let out = git.output().map_err(|e| {
            CliError::failed(format!(
            "cannot initialize doctor probe repository: {e}; install git and ensure it is on PATH"
        ))
        })?;
        if !out.status.success() {
            return Err(CliError::failed(format!(
                "git init for doctor probe failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Ok(workspace)
    }

    fn close(mut self) -> CliResult<()> {
        std::fs::remove_dir_all(&self.path)?;
        self.removed = true;
        Ok(())
    }
}

impl Drop for ProbeWorkspace {
    fn drop(&mut self) {
        if !self.removed {
            if let Err(error) = std::fs::remove_dir_all(&self.path) {
                eprintln!(
                    "rhand: cannot remove probe repository {}: {error}",
                    self.path.display()
                );
            }
        }
    }
}

/// Resolution refusals have durable results, but never reach the process supervisor.
fn unlaunched_probe(
    app: &App,
    alias: &str,
    effort: Option<String>,
    failure: Failure,
) -> CliResult<RunResult> {
    let started = Instant::now();
    let model = app.config.models.get(alias);
    let request = RunRequest {
        prompt: PROBE_PROMPT.into(),
        harness: model.map(|m| m.harness.clone()).unwrap_or_default(),
        model: model.map(|m| m.id.clone()),
        effort,
        allow_mcp: true,
        perms: app.config.defaults.perms.unwrap_or_default(),
        tags: [(ALIAS_TAG.into(), alias.into())].into(),
        ..Default::default()
    };
    // Hosted tags go in request.json and the result, like any hosted run (DESIGN §8.3).
    let mut request = request;
    if let Ok(harness) = app.registry.get(&request.harness) {
        let tags = host::run_tags(harness.as_ref(), &request);
        request.tags.extend(tags);
    }
    let handle = app.store.create(&request)?;
    let mut state = handle.state()?;
    let status = if failure.class == FailureClass::Cancelled {
        Status::Cancelled
    } else {
        Status::Failed
    };
    let finished_at = now_rfc3339();
    for (index, kind) in [
        EventKind::RunStarted {
            harness: request.harness.clone(),
            pid: None,
        },
        EventKind::Error {
            failure: failure.clone(),
        },
        EventKind::RunFinished { status },
    ]
    .into_iter()
    .enumerate()
    {
        handle.append_event(&Event {
            seq: index as u64 + 1,
            ts: Some(finished_at.clone()),
            src: None,
            kind,
        })?;
    }
    state.state = Lifecycle::Settled;
    state.status = Some(status);
    state.finished_at = Some(finished_at.clone());
    handle.write_state(&state)?;
    Ok(RunResult {
        context: None,
        schema: "rhand.run_result/v1".into(),
        run_id: handle.run_id,
        run_dir: handle.dir,
        status,
        failure: Some(failure),
        harness: HarnessInfo {
            id: request.harness,
            ..Default::default()
        },
        model: ModelInfo {
            requested: request.model,
            served: None,
            selected: None,
            served_unverified: Some("probe was not launched; no provider model identity".into()),
        },
        effort: request.effort,
        perms: request.perms,
        tags: request.tags,
        started_at: state.started_at,
        finished_at,
        duration_ms: started.elapsed().as_millis() as u64,
        resume_policy: request.resume_policy.clone(),
        route: rhand_core::RouteInfo {
            billing_basis: "none".into(),
            billing_note: "Probe was not launched; billing is unknown.".into(),
            ..Default::default()
        },
        final_text: None,
        structured_output: None,
        persona: None,
        preset: None,
        native_session_id: None,
        native_session_path: None,
        evidence: None,
        invoker: Some(rhand_runtime::current_invoker()),
        parent_run_id: std::env::var("RHAND_RUN_ID").ok(),
        usage: Default::default(),
        exit: rhand_core::ExitInfo {
            cancelled: status == Status::Cancelled,
            ..Default::default()
        },
        warnings: Vec::new(),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Ready,
    Degraded,
    Unavailable,
}

/// Binary missing -> unavailable; version probe failed -> degraded; billing-sensitive env
/// present -> degraded (the run may bill a metered API instead of the subscription login).
/// Login state is not probed (it would cost a call), so `ready` means "launchable from here".
pub fn verdict(
    binary_found: bool,
    version_error: Option<&str>,
    billing_env: &[String],
) -> (Verdict, String) {
    if !binary_found {
        return (Verdict::Unavailable, "binary not found".into());
    }
    let mut reasons = Vec::new();
    if let Some(e) = version_error {
        reasons.push(format!("version probe failed: {e}"));
    }
    if !billing_env.is_empty() {
        reasons.push(format!(
            "{} set: may bill metered API",
            billing_env.join(", ")
        ));
    }
    if reasons.is_empty() {
        (
            Verdict::Ready,
            "binary found, version probe ok (login not checked)".into(),
        )
    } else {
        (Verdict::Degraded, reasons.join("; "))
    }
}

/// Hosted mode only (`not_logged_in` is false otherwise): a launchable harness whose native
/// status command says it has no login here cannot run anything, so it is not `ready`. A
/// harness with no status command (`unknown`) is left alone. Plain `doctor` keeps "login not
/// checked" and never reaches this branch.
fn hosted_login_verdict(v: Verdict, reason: String, not_logged_in: bool) -> (Verdict, String) {
    const NO_LOGIN: &str = "no login in this environment";
    match (v, not_logged_in) {
        (Verdict::Ready, true) => (Verdict::Degraded, NO_LOGIN.into()),
        (Verdict::Degraded, true) => (Verdict::Degraded, format!("{reason}; {NO_LOGIN}")),
        _ => (v, reason),
    }
}

#[derive(Debug, Serialize)]
pub struct HarnessCheck {
    pub id: String,
    pub display_name: String,
    pub verdict: Verdict,
    pub reason: String,
    pub binary: Option<PathBuf>,
    /// "env:<VAR>" | "path" | null (not found)
    pub binary_source: Option<String>,
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version_error: Option<String>,
    /// Billing-sensitive env keys present in this environment (names only).
    pub billing_env_present: Vec<String>,
    pub session_reader: bool,
    pub efforts: Vec<String>,
    pub capabilities: Capabilities,
    /// Hosted mode only: each locator's resolved path in the environment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub locators: Option<Vec<LocatorRow>>,
    /// Hosted mode only: the native status command's answer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub login: Option<String>,
    /// Hosted mode only: what the native status command does not tell (DESIGN §4).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub login_caveat: Option<String>,
}

/// One locator of a harness, resolved in E.
#[derive(Debug, Serialize)]
pub struct LocatorRow {
    pub kind: rhand_core::LocatorKind,
    pub path: PathBuf,
    /// The variable that relocated it, or `HOME` for the default.
    pub via: String,
}

/// The hosted environment, from the snapshot (names only, never values except paths).
#[derive(Debug, Serialize)]
pub struct HostReport {
    pub file: PathBuf,
    pub store: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config: Option<PathBuf>,
    pub home: String,
    /// `[env]` names.
    pub declared_env: Vec<String>,
    /// Names in E that came from the caller through `inherit`.
    pub inherited_env: Vec<String>,
    /// Exact `inherit` names absent from the caller's env (DESIGN §5 row 27).
    pub inherit_absent: Vec<String>,
    /// Host-wide managed policy that applies to every run and exists on this machine.
    pub policy_paths: Vec<String>,
}

/// Host-level policy locations no per-run setting controls (DESIGN §3.9).
const POLICY_PATHS: &[&str] = &["/etc/claude-code", "/etc/codex", "/etc/gemini-cli"];

fn host_report(s: &HostSnapshot) -> HostReport {
    let inherited_env = s
        .env
        .keys()
        .filter(|k| !s.declared.contains(k) && !k.starts_with("RHAND_"))
        .cloned()
        .collect();
    let inherit_absent = s
        .inherit
        .iter()
        .filter(|p| !p.ends_with('*') && !s.env.contains_key(*p))
        .cloned()
        .collect();
    HostReport {
        file: s.path.clone(),
        store: s.store.clone(),
        config: s.config.clone(),
        home: s.env.get("HOME").cloned().unwrap_or_default(),
        declared_env: s.declared.clone(),
        inherited_env,
        inherit_absent,
        policy_paths: POLICY_PATHS
            .iter()
            .filter(|p| std::path::Path::new(p).exists())
            .map(|p| p.to_string())
            .collect(),
    }
}

/// Facts the status command cannot show (ISO §1), for the built-ins that have them.
fn login_caveat(id: &str) -> Option<&'static str> {
    match id {
        "claude" => Some("reports any CLAUDE_CODE_OAUTH_TOKEN as logged in, even a rejected one"),
        "codex" => {
            Some("ignores CODEX_API_KEY: a key can authenticate runs while this says not logged in")
        }
        _ => None,
    }
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub config_sources: Vec<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config_error: Option<String>,
    /// "N ready, M degraded, K unavailable"
    pub overall: String,
    /// Hosted mode only (RHAND_HOST); absent in personal mode.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<HostReport>,
    pub harnesses: Vec<HarnessCheck>,
}

pub fn billing_env_present(m: &HarnessManifest, is_set: impl Fn(&str) -> bool) -> Vec<String> {
    m.billing_sensitive_env
        .iter()
        .filter(|k| is_set(k))
        .cloned()
        .collect()
}

fn env_is_set(k: &str) -> bool {
    std::env::var_os(k).is_some_and(|v| !v.is_empty())
}

async fn probe_version(bin: PathBuf, args: Vec<String>) -> Result<String, String> {
    if args.is_empty() {
        return Err("manifest declares no version_args".into());
    }
    let mut cmd = tokio::process::Command::new(&bin);
    cmd.args(&args)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let out = tokio::time::timeout(VERSION_PROBE_TIMEOUT, cmd.output())
        .await
        .map_err(|_| {
            format!(
                "`{} {}` timed out after {}s",
                bin.display(),
                args.join(" "),
                VERSION_PROBE_TIMEOUT.as_secs()
            )
        })?
        .map_err(|e| format!("could not execute {}: {e}", bin.display()))?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let text = if text.is_empty() {
        String::from_utf8_lossy(&out.stderr).trim().to_string()
    } else {
        text
    };
    if !out.status.success() {
        return Err(format!(
            "exited {}: {}",
            out.status,
            text.lines().next().unwrap_or("")
        ));
    }
    Ok(text.lines().next().unwrap_or("").to_string())
}

pub async fn doctor(as_json: bool) -> CliResult {
    let (config, config_error) = match context::load_config() {
        Ok(c) => (c, None),
        Err(e) => (Config::builtin(), Some(e.message)),
    };
    let (registry, config_error) = match context::build_registry(&config) {
        Ok(r) => (r, config_error),
        Err(e) => (
            context::build_registry(&Config::builtin())?,
            Some(e.message),
        ),
    };
    // Hosted guard errors are fatal here too: never the personal-mode fallback above.
    context::validate_hosted(&registry)?;

    let hosted = host::active();
    let mut tasks = Vec::new();
    for h in registry.all() {
        let m = h.manifest();
        if context::is_retired_harness(&m.id) {
            continue;
        }
        let session_reader = h.sessions().is_some();
        let resolved = context::resolve_status_binary(&m);
        let binary = resolved.as_ref().ok();
        let binary_source = binary.map(|_| {
            if env_is_set(&m.binary_env) {
                format!("env:{}", m.binary_env)
            } else if m.default_binary == "@self" {
                "@self".to_string()
            } else {
                "path".to_string()
            }
        });
        let probe = binary.map(|b| tokio::spawn(probe_version(b.clone(), m.version_args.clone())));
        // Hosted only: locator paths in E and the free native status command (5 s cap).
        let hosted_rows = hosted.as_ref().map(|snap| {
            let home = h.home();
            let locators = home
                .iter()
                .flat_map(|x| x.locators.iter())
                .filter_map(|l| {
                    let (path, via) = host::resolve_locator(l, &snap.env)?;
                    Some(LocatorRow {
                        kind: l.kind,
                        path,
                        via,
                    })
                })
                .collect::<Vec<_>>();
            let status_args = home.map(|x| x.status_args).unwrap_or_default();
            let login = match (binary, status_args.is_empty()) {
                (_, true) => {
                    tokio::spawn(async { LoginState::Unknown("no status command".into()) })
                }
                (None, false) => {
                    tokio::spawn(async { LoginState::Unknown("binary not found".into()) })
                }
                (Some(b), false) => tokio::spawn(probe_status(b.clone(), status_args)),
            };
            (locators, login)
        });
        tasks.push((
            m,
            session_reader,
            resolved,
            binary_source,
            probe,
            hosted_rows,
        ));
    }
    let mut checks = Vec::new();
    for (m, session_reader, resolved, binary_source, probe, hosted_rows) in tasks {
        let (locators, login) = match hosted_rows {
            None => (None, None),
            Some((locators, login)) => {
                let state = login
                    .await
                    .unwrap_or_else(|e| LoginState::Unknown(format!("status probe panicked: {e}")));
                let not_logged_in = matches!(state, LoginState::NotLoggedIn(_));
                (Some(locators), Some((state.render(), not_logged_in)))
            }
        };
        let (login, not_logged_in) = match login {
            Some((rendered, no)) => (Some(rendered), no),
            None => (None, false),
        };
        let login_caveat = login.as_ref().and(login_caveat(&m.id)).map(String::from);
        let show_resolution_error = matches!(&resolved, Err(StatusBinaryError::MuseSelection(_)))
            || (resolved.is_err() && env_is_set(&m.binary_env));
        let (binary, resolution_error) = match resolved {
            Ok(binary) => (Some(binary), None),
            Err(StatusBinaryError::Lookup(message) | StatusBinaryError::MuseSelection(message)) => {
                (None, Some(message))
            }
        };
        let (version, version_error) = match probe {
            None => (None, resolution_error),
            Some(t) => match t.await {
                Ok(Ok(v)) => (Some(v), None),
                Ok(Err(e)) => (None, Some(e)),
                Err(e) => (None, Some(format!("version probe panicked: {e}"))),
            },
        };
        let billing = billing_env_present(&m, env_is_set);
        // A missing binary is reported by the verdict; do not double it as a probe failure.
        let probe_err = if binary.is_some() {
            version_error.as_deref()
        } else {
            None
        };
        let (v, reason) = verdict(binary.is_some(), probe_err, &billing);
        let reason = if show_resolution_error {
            version_error.clone().unwrap_or(reason)
        } else {
            reason
        };
        let (v, reason) = hosted_login_verdict(v, reason, not_logged_in);
        checks.push(HarnessCheck {
            billing_env_present: billing,
            verdict: v,
            reason,
            id: m.id,
            display_name: m.display_name,
            binary,
            binary_source,
            version,
            version_error,
            session_reader,
            efforts: m.efforts,
            capabilities: m.capabilities,
            locators,
            login,
            login_caveat,
        });
    }
    let count = |v: Verdict| checks.iter().filter(|c| c.verdict == v).count();
    let ready = count(Verdict::Ready);
    let overall = format!(
        "{ready} ready, {} degraded, {} unavailable",
        count(Verdict::Degraded),
        count(Verdict::Unavailable)
    );
    let report = Report {
        config_sources: config.sources.clone(),
        config_error,
        overall,
        host: hosted.as_deref().map(host_report),
        harnesses: checks,
    };
    if as_json {
        render::print_line(&report)?;
    } else {
        print_text(&report);
    }
    Ok(if report.config_error.is_some() {
        exit::USAGE
    } else if ready > 0 {
        exit::SUCCEEDED
    } else {
        exit::FAILED
    })
}

fn print_text(r: &Report) {
    if let Some(e) = &r.config_error {
        println!("config: ERROR {e}");
    }
    let srcs: Vec<String> = r
        .config_sources
        .iter()
        .map(|p| p.display().to_string())
        .collect();
    println!(
        "config: {}",
        if srcs.is_empty() {
            "built-ins only".to_string()
        } else {
            srcs.join(", ")
        }
    );
    if let Some(h) = &r.host {
        print_host(h);
    }
    for h in &r.harnesses {
        println!();
        println!(
            "{} ({}): {} ({})",
            h.id,
            h.display_name,
            snake(&h.verdict),
            h.reason
        );
        match &h.binary {
            Some(b) => println!(
                "  binary:   {} [{}]",
                b.display(),
                h.binary_source.as_deref().unwrap_or("?")
            ),
            None => println!("  binary:   NOT FOUND"),
        }
        match (&h.version, &h.version_error) {
            (Some(v), _) => println!("  version:  {v}"),
            (None, Some(e)) => println!("  version:  unknown ({e})"),
            (None, None) => println!("  version:  unknown"),
        }
        if h.billing_env_present.is_empty() {
            println!("  billing env: none set");
        } else {
            println!(
                "  billing env: {} set (may silently change who pays; a route can unset them)",
                h.billing_env_present.join(", ")
            );
        }
        println!(
            "  sessions: {}",
            if h.session_reader {
                "readable"
            } else {
                "no reader"
            }
        );
        if let Ok(serde_json::Value::Object(caps)) = serde_json::to_value(&h.capabilities) {
            let caps: Vec<String> = caps
                .iter()
                .map(|(k, v)| format!("{k}={}", v.as_str().unwrap_or("?")))
                .collect();
            println!("  capabilities: {}", caps.join(" "));
        }
        for l in h.locators.iter().flatten() {
            println!(
                "  locator:  {} {} [{}]",
                snake(&l.kind),
                l.path.display(),
                l.via
            );
        }
        if let Some(login) = &h.login {
            println!("  login:    {login}");
        }
        if let Some(c) = &h.login_caveat {
            println!("  login caveat: {c}");
        }
    }
    println!();
    println!("overall: {}", r.overall);
}

fn print_host(h: &HostReport) {
    let list = |v: &[String], none: &str| {
        if v.is_empty() {
            none.to_string()
        } else {
            v.join(", ")
        }
    };
    println!();
    println!("host:");
    println!("  file:     {}", h.file.display());
    println!("  store:    {}", h.store.display());
    println!(
        "  config:   {}",
        h.config
            .as_ref()
            .map_or("built-ins only".to_string(), |c| c.display().to_string())
    );
    println!("  HOME:     {}", h.home);
    println!("  declared env:  {}", list(&h.declared_env, "none"));
    println!("  inherited env: {}", list(&h.inherited_env, "none"));
    for n in &h.inherit_absent {
        println!("  inherit (absent): {n}");
    }
    println!(
        "  policy paths (apply to every run): {}",
        list(&h.policy_paths, "none exist")
    );
}

fn snake<T: Serialize>(v: &T) -> String {
    serde_json::to_value(v)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn billing_env_reports_only_present_names() {
        let m = HarnessManifest {
            id: "claude".into(),
            display_name: "Claude Code".into(),
            default_binary: "claude".into(),
            binary_env: "RHAND_CLAUDE_BIN".into(),
            efforts: vec![],
            billing_sensitive_env: vec!["ANTHROPIC_API_KEY".into(), "ANTHROPIC_BASE_URL".into()],
            capabilities: Capabilities::default(),
            version_args: vec!["--version".into()],
        };
        assert_eq!(
            billing_env_present(&m, |k| k == "ANTHROPIC_API_KEY"),
            vec!["ANTHROPIC_API_KEY"]
        );
    }

    #[test]
    fn host_report_splits_declared_inherited_and_absent_names() {
        let snap = HostSnapshot {
            path: "/h/host.toml".into(),
            store: "/h/store".into(),
            config: None,
            declared: vec!["HOME".into(), "X".into()],
            inherit: vec!["PATH".into(), "GONE".into(), "FOO_*".into()],
            env: [
                ("HOME", "/h/home"),
                ("X", "1"),
                ("PATH", "/bin"),
                ("FOO_A", "a"),
                ("RHAND_HOST", "/h/host.toml"),
            ]
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .into(),
        };
        let r = host_report(&snap);
        assert_eq!(r.inherited_env, ["FOO_A", "PATH"]);
        assert_eq!(r.inherit_absent, ["GONE"]);
        assert_eq!(r.home, "/h/home");
    }

    #[test]
    fn hosted_login_verdict_demotes_only_a_launchable_harness_with_no_login() {
        let ready = || (Verdict::Ready, "binary found".to_string());
        let (v, r) = hosted_login_verdict(Verdict::Ready, ready().1, true);
        assert_eq!(
            (v, r.as_str()),
            (Verdict::Degraded, "no login in this environment")
        );
        let (v, r) =
            hosted_login_verdict(Verdict::Degraded, "version probe failed: x".into(), true);
        assert_eq!(v, Verdict::Degraded);
        assert_eq!(r, "version probe failed: x; no login in this environment");
        assert_eq!(
            hosted_login_verdict(Verdict::Ready, ready().1, false).0,
            Verdict::Ready
        );
        assert_eq!(
            hosted_login_verdict(Verdict::Unavailable, "binary not found".into(), true).0,
            Verdict::Unavailable
        );
    }

    #[test]
    fn verdicts() {
        assert_eq!(verdict(false, None, &[]).0, Verdict::Unavailable);
        assert_eq!(verdict(true, None, &[]).0, Verdict::Ready);
        assert_eq!(verdict(true, Some("exited 1"), &[]).0, Verdict::Degraded);
        let (v, r) = verdict(true, None, &["ANTHROPIC_API_KEY".into()]);
        assert_eq!(v, Verdict::Degraded);
        assert!(
            r.contains("may bill metered API") && r.contains("ANTHROPIC_API_KEY"),
            "{r}"
        );
    }

    #[tokio::test]
    async fn version_probe_reads_first_line_and_types_failures() {
        assert_eq!(
            probe_version("echo".into(), vec!["v1.2\nmore".into()])
                .await
                .unwrap(),
            "v1.2"
        );
        assert!(probe_version("false".into(), vec!["x".into()])
            .await
            .unwrap_err()
            .starts_with("exited"));
        assert!(probe_version("echo".into(), vec![]).await.is_err());
    }
}
