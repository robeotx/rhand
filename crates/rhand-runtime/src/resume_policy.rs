//! Reconstruct continuations from retained invocation facts, never from a current preset name.
use crate::ledger::{Cost, CostSource};
use crate::{admission, redact::Scrubber, store, supervisor, App, RunHandle};
use rhand_config::{set_role_tag, Config, Overrides, Resolved, Role};
use rhand_core::{
    CommandSpec, ContextObservation, ContextStaleness, EventKind, Harness, InvocationChange,
    LaunchContext, Registry, ResumePolicy, RhandError, RunRequest, Support,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Serialize, Deserialize, Default)]
struct Snapshot {
    route_definition: Option<String>,
    preset_args: Option<String>,
    #[serde(default)]
    preset_definition: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    role_definition: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    admission_ceiling: Option<CeilingAdvice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session_namespace: Option<PathBuf>,
    authority: BTreeMap<String, String>,
}

#[derive(Serialize, Deserialize)]
struct CeilingAdvice {
    role: String,
    input: u64,
    threshold: u64,
    ceiling: u64,
    reserve: u64,
}

impl CeilingAdvice {
    fn line(&self) -> String {
        let Self {
            role,
            input,
            threshold,
            ceiling,
            reserve,
        } = self;
        format!(
            "rhand: context ceiling | role={} | last input={input} >= {threshold} (ceiling {ceiling}, reserve {reserve}) | advice: roll this session instead of resuming it (see rhand guide: Context control)",
            role.escape_debug()
        )
    }

    fn event(self, overridden: bool) -> EventKind {
        EventKind::ContextCeiling {
            phase: if overridden {
                "admission_override"
            } else {
                "admission"
            }
            .into(),
            role: self.role,
            last_input_tokens: self.input,
            threshold_tokens: self.threshold,
            context_ceiling: self.ceiling,
            reserve_tokens: self.reserve,
        }
    }
}

pub fn last_input(context: &ContextObservation) -> String {
    let mut text = format!("last input={}", context.input_tokens);
    if let Some(window) = context.context_window {
        text.push_str(&format!("/{window}"));
    }
    if context.staleness == ContextStaleness::Historical {
        text.push_str(" (historical)");
    }
    text
}

pub fn append_cost(line: &mut String, harness: &str, cost: &Cost, prior: bool) {
    let Some(usd) = cost.usd else { return };
    let label = match (cost.source, harness, prior) {
        (CostSource::Native, "claude", false) => "reported session list-price estimate",
        (CostSource::Native, "claude", true) => "prior session list-price estimate",
        (CostSource::Native, _, false) => "reported run cost estimate",
        (CostSource::Native, _, true) => "prior reported run cost estimate",
        (CostSource::ListPriceEstimate, _, false) => "run list-price estimate",
        (CostSource::ListPriceEstimate, _, true) => "prior run list-price estimate",
        (CostSource::Unknown, _, _) => return,
    };
    let decimals = if usd > 0.0 && usd < 0.01 { 6 } else { 2 };
    line.push_str(&format!(" | {label}=${usd:.decimals$}"));
}

fn digest(value: &[u8]) -> String {
    format!("{:x}", Sha256::digest(value))
}
fn fingerprint(value: &impl Serialize) -> Result<String, RhandError> {
    Ok(digest(&serde_json::to_vec(value)?))
}
fn error(message: impl Into<String>) -> RhandError {
    RhandError::Config(message.into())
}
fn masked(value: &impl Serialize) -> Result<bool, RhandError> {
    Ok(serde_json::to_string(value)?.contains("<redacted"))
}
fn command_environment(
    harness: &dyn Harness,
    req: &RunRequest,
) -> Option<(CommandSpec, BTreeMap<String, String>)> {
    let manifest = harness.manifest();
    let context = LaunchContext {
        binary: PathBuf::from(&manifest.default_binary),
        run_dir: PathBuf::from("<run_dir>"),
    };
    let command = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // Admission reports rejected arguments. Fingerprinting must not use them.
        harness
            .validate_extra_args(req.perms, &req.extra_args)
            .ok()?;
        if req.mailbox {
            harness.held_command(req, &context)
        } else {
            harness.command(req, &context)
        }
        .ok()
    }))
    .ok()
    .flatten()?;
    let env = supervisor::child_env(&manifest, req, &command, "").env;
    Some((command, env))
}

fn native_session_namespace(
    harness: &dyn Harness,
    req: &RunRequest,
    command: &CommandSpec,
    env: &BTreeMap<String, String>,
) -> Option<PathBuf> {
    crate::session_lock::native_home(harness, req, command, env)
        .ok()
        .filter(|path| path.is_absolute())
}

fn legacy_native_home(
    req: &RunRequest,
    cwd: &Path,
    env: &BTreeMap<String, String>,
) -> Option<PathBuf> {
    let home = env.get("HOME").map(PathBuf::from);
    let path = match req.harness.as_str() {
        "codex" => env
            .get("CODEX_HOME")
            .map(PathBuf::from)
            .or_else(|| home.map(|home| home.join(".codex"))),
        "claude" => env
            .get("CLAUDE_CONFIG_DIR")
            .map(PathBuf::from)
            .or_else(|| home.map(|home| home.join(".claude"))),
        _ => home,
    }?;
    let path = if path.is_absolute() {
        path
    } else {
        cwd.join(path)
    };
    Some(path.canonicalize().unwrap_or(path))
}

fn snapshot(
    config: &Config,
    registry: &Registry,
    req: &RunRequest,
) -> Result<Snapshot, RhandError> {
    let harness = registry.get(&req.harness)?;
    let manifest = harness.manifest();
    let mut authority = BTreeMap::new();
    if let Some(definition) = config.harnesses.get(&req.harness) {
        authority.insert("adapter_definition".into(), fingerprint(definition)?);
    }
    if let Ok(binary) = supervisor::resolve_binary(&manifest) {
        authority.insert("binary".into(), binary.display().to_string());
    }
    let mut session_namespace = None;
    if let Some((command, env)) = command_environment(harness.as_ref(), req) {
        // Admission reports the refusal; fingerprinting must not read its rejected native home.
        if crate::host::check_run(harness.as_ref(), req, &command, &env).is_ok() {
            session_namespace = native_session_namespace(harness.as_ref(), req, &command, &env);
            let cwd = store::resolved_cwd(command.cwd.as_deref().or(req.cwd.as_deref()))?;
            let native = legacy_native_home(req, &cwd, &env);
            if let Some(native) = &native {
                authority.insert("native_home".into(), native.display().to_string());
            }
            // Only known non-secret routing/config selectors are retained as fingerprints.
            for (key, value) in &env {
                if key.ends_with("_BASE_URL")
                    || key.ends_with("_MODEL")
                    || matches!(
                        key.as_str(),
                        "RHAND_HOST" | "XDG_CONFIG_HOME" | "XDG_DATA_HOME"
                    )
                {
                    authority.insert(format!("env:{key}"), digest(value.as_bytes()));
                }
            }
            let mut files = Vec::new();
            match req.harness.as_str() {
                "codex" => {
                    if let Some(home) = native {
                        files.push(home.join("config.toml"));
                    }
                    files.push(cwd.join(".codex/config.toml"));
                }
                "claude" => {
                    if let Some(home) = native {
                        files.push(home.join("settings.json"));
                    }
                    files.push(cwd.join(".claude/settings.json"));
                    files.push(cwd.join(".claude/settings.local.json"));
                }
                _ => {}
            }
            for path in files {
                let hash = match std::fs::read(&path) {
                    Ok(bytes) => digest(&bytes),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => "absent".into(),
                    Err(e) => format!("unreadable:{:?}", e.kind()),
                };
                authority.insert(format!("config:{}", path.display()), hash);
            }
        } else {
            authority.insert("native_inspection".into(), "refused_by_host".into());
        }
    }
    Ok(Snapshot {
        route_definition: req
            .route
            .as_ref()
            .and_then(|r| config.routes.get(&r.name))
            .map(fingerprint)
            .transpose()?,
        preset_args: req
            .preset
            .as_ref()
            .and_then(|p| config.presets.get(p))
            .map(|p| fingerprint(&p.extra_args))
            .transpose()?,
        preset_definition: req
            .preset
            .as_ref()
            .and_then(|p| config.presets.get(p))
            .map(fingerprint)
            .transpose()?,
        session_namespace,
        authority,
        ..Snapshot::default()
    })
}

/// Policy captured at resolution and carried through admission in memory.
#[derive(Default)]
pub struct RolePolicy {
    effective: Option<Result<Role, String>>,
    native_role_unknown: Option<&'static str>,
    selected: bool,
}

const OVERRIDE_TAG: &str = "rhand_resume_over_ceiling";
const OVERRIDE_NOTICE: &str = "resume ceiling override requested (--resume-over-ceiling)";

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum PriorContextUnavailable {
    NoSession,
    EvidenceHomeUnverified,
    NoIndexedRun,
    SessionIndexUnreadable,
    PriorRunUnreadable,
    PriorResultMissing,
    PriorResultUnreadable,
    IdentityMismatch,
    RetainedHomeUnverified,
    NativeHomeMismatch,
    NoRecordedContext,
    HistoricalOnly,
}

impl PriorContextUnavailable {
    fn message(self) -> &'static str {
        match self {
            Self::NoSession => "no native session selected",
            Self::EvidenceHomeUnverified => {
                "effective native home or session namespace is unverified"
            }
            Self::NoIndexedRun => "no indexed run in this store for the native session",
            Self::SessionIndexUnreadable => "session index is unreadable",
            Self::PriorRunUnreadable => "prior run or request is unreadable",
            Self::PriorResultMissing => "prior run has no settled result",
            Self::PriorResultUnreadable => "prior result is unreadable",
            Self::IdentityMismatch => "prior run, result, or context identity differs",
            Self::RetainedHomeUnverified => {
                "prior run's native home or session namespace is unverified"
            }
            Self::NativeHomeMismatch => "native home or session namespace differs",
            Self::NoRecordedContext => "prior run recorded no context",
            Self::HistoricalOnly => "only historical context is available",
        }
    }
}

#[derive(Serialize)]
pub struct UnverifiedResumeContext {
    reason: PriorContextUnavailable,
    harness: String,
    ceiling_verified: bool,
}

#[derive(Default)]
pub struct ResumeAdvice {
    role: Option<Role>,
    crossing: Option<CeilingAdvice>,
    refusal: Option<String>,
    overridden: bool,
    pub unverified_context: Option<UnverifiedResumeContext>,
}

impl ResumeAdvice {
    pub fn with_override(mut self, enabled: bool) -> Self {
        self.overridden = enabled;
        self
    }

    pub fn check_launch(&self, req: &RunRequest) -> Result<(), RhandError> {
        if self.overridden && req.resume.is_none() {
            return Err(error(
                "--resume-over-ceiling requires --resume or --resume-run",
            ));
        }
        if let Some(message) = self.refusal.as_ref().filter(|_| !self.overridden) {
            return Err(error(message.clone()));
        }
        Ok(())
    }

    pub(crate) fn authorize(&self, req: &mut RunRequest) -> Result<(), RhandError> {
        self.check_launch(req)?;
        req.tags.remove(OVERRIDE_TAG);
        if self.overridden {
            req.tags.insert(OVERRIDE_TAG.into(), "true".into());
        }
        Ok(())
    }
}

/// Extra provenance is private and contains source fingerprints, never reusable credentials.
pub(crate) fn retain(
    app: &App,
    handle: &RunHandle,
    req: &RunRequest,
    scrub: &Scrubber,
    advice: ResumeAdvice,
) {
    let retained = snapshot(&app.config, &app.registry, req).and_then(|mut snapshot| {
        snapshot.role_definition = advice.role.as_ref().map(fingerprint).transpose()?;
        snapshot.admission_ceiling = advice.crossing.map(|mut advice| {
            advice.role = scrub.str(&advice.role);
            advice
        });
        store::write_atomic(
            &handle.dir.join("resume-policy.json"),
            &serde_json::to_vec_pretty(&snapshot)?,
        )
    });
    if let Err(error) = retained {
        eprintln!(
            "rhand: resume provenance gap: {}",
            crate::redact_secrets(&scrub.str(&error.to_string()))
        );
    }
}

fn role_drift(
    retained: Option<&Snapshot>,
    source: &RunRequest,
    name: Option<&str>,
    policy: &RolePolicy,
) -> Result<Option<InvocationChange>, RhandError> {
    let Some(name) = name.filter(|name| source.role.as_deref() == Some(*name)) else {
        return Ok(None);
    };
    let Some(before) = retained.and_then(|snapshot| snapshot.role_definition.as_ref()) else {
        return Ok(None);
    };
    let after = policy
        .effective
        .as_ref()
        .and_then(|role| role.as_ref().ok())
        .map(fingerprint)
        .transpose()?;
    Ok((Some(before) != after.as_ref()).then(|| InvocationChange {
        before: json!({"name": name, "definition_sha256": before}),
        after: json!({"name": name, "definition_sha256": after}),
    }))
}

fn read_snapshot(handle: &RunHandle) -> Result<Snapshot, RhandError> {
    Ok(serde_json::from_slice(&std::fs::read(
        handle.dir.join("resume-policy.json"),
    )?)?)
}

pub(crate) fn retained_ceiling_event(handle: &RunHandle) -> Option<EventKind> {
    let overridden = handle.request().ok().is_some_and(|request| {
        request
            .tags
            .get(OVERRIDE_TAG)
            .is_some_and(|value| value == "true")
    });
    if let Some(crossing) = read_snapshot(handle)
        .ok()
        .and_then(|snapshot| snapshot.admission_ceiling)
    {
        return Some(crossing.event(overridden));
    }
    overridden.then(|| EventKind::Notice {
        text: OVERRIDE_NOTICE.into(),
    })
}

fn snapshot_warnings(snapshot: &Snapshot) -> Vec<String> {
    snapshot.authority.iter().filter_map(|(source, value)| {
        value.strip_prefix("unreadable:").map(|kind| format!(
            "resume provenance gap: cannot inspect native authority {source} ({kind}); native settings remain unverified"
        ))
    }).collect()
}

/// Supplemental provenance never prevents launch, but its gaps remain in the settled result.
pub(crate) fn retained_warnings(handle: &RunHandle) -> Vec<String> {
    let mut warnings = match read_snapshot(handle) {
        Ok(snapshot) => {
            let mut warnings = snapshot_warnings(&snapshot);
            warnings.extend(snapshot.admission_ceiling.map(|advice| advice.line()));
            warnings
        }
        Err(error) => vec![format!("resume provenance gap: cannot read retained resume-policy.json ({error}); source authority remains unverified")],
    };
    if handle
        .request()
        .ok()
        .and_then(|request| request.resume_policy)
        .and_then(|policy| policy.changes.get("native_authority").cloned())
        .is_some_and(|change| change.before == json!("unverified_legacy"))
    {
        warnings
            .push("resume provenance gap: the source run's native authority was unverified".into());
    }
    warnings
}

impl App {
    fn evidence_home(&self, req: &RunRequest, session_namespace: bool) -> Option<PathBuf> {
        let harness = self.registry.get(&req.harness).ok()?;
        let (command, env) = command_environment(harness.as_ref(), req)?;
        crate::host::check_run(harness.as_ref(), req, &command, &env).ok()?;
        if session_namespace {
            native_session_namespace(harness.as_ref(), req, &command, &env)
        } else {
            let cwd = store::resolved_cwd(command.cwd.as_deref().or(req.cwd.as_deref())).ok()?;
            legacy_native_home(req, &cwd, &env)
        }
    }

    /// Advisory only. Never recover runs or relax native authority to fill a display gap.
    fn prior_context(
        &self,
        req: &RunRequest,
    ) -> Result<(ContextObservation, Option<u64>, Cost), PriorContextUnavailable> {
        use PriorContextUnavailable::*;

        let native = req.resume.as_deref().ok_or(NoSession)?;
        // Preserve legacy R38 display for unenrolled callers. A role comparison needs
        // the stored session locator, and Muse's legacy HOME never identified its store.
        let session_namespace = req.role.is_some() || req.harness == "muse";
        let home = self
            .evidence_home(req, session_namespace)
            .ok_or(EvidenceHomeUnverified)?;
        let matches = |handle: &RunHandle| -> Result<bool, PriorContextUnavailable> {
            let snapshot = read_snapshot(handle).map_err(|_| RetainedHomeUnverified)?;
            let retained = if session_namespace {
                snapshot.session_namespace.as_deref()
            } else {
                snapshot.authority.get("native_home").map(Path::new)
            }
            .filter(|path| path.is_absolute())
            .ok_or(RetainedHomeUnverified)?;
            Ok(retained == home)
        };
        if let Some(policy) = &req.resume_policy {
            let source = self
                .store
                .open(&policy.source_run_id)
                .map_err(|_| PriorRunUnreadable)?;
            if !matches(&source)? {
                return Err(NativeHomeMismatch);
            }
        }
        let index = std::fs::read_to_string(self.store.session_index_path()).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                NoIndexedRun
            } else {
                SessionIndexUnreadable
            }
        })?;
        let mut reason = NoIndexedRun;
        for line in index.lines().rev() {
            let Ok(entry) = serde_json::from_str::<store::SessionIndexEntry>(line) else {
                if matches!(reason, NoIndexedRun) {
                    reason = SessionIndexUnreadable;
                }
                continue;
            };
            if entry.native_session_id != native || entry.harness != req.harness {
                continue;
            }
            let handle = self
                .store
                .open(&entry.run_id)
                .map_err(|_| PriorRunUnreadable)?;
            if handle.run_id != entry.run_id
                || handle.request().map_err(|_| PriorRunUnreadable)?.harness != req.harness
            {
                return Err(IdentityMismatch);
            }
            if !matches(&handle)? {
                if matches!(reason, NoIndexedRun | SessionIndexUnreadable) {
                    reason = NativeHomeMismatch;
                }
                continue;
            }
            let result = handle
                .result()
                .map_err(|_| PriorResultUnreadable)?
                .ok_or(PriorResultMissing)?;
            if result.run_id != entry.run_id
                || result.harness.id != req.harness
                || result.native_session_id.as_deref() != Some(native)
            {
                return Err(IdentityMismatch);
            }
            // An older reading cannot establish the ceiling after a newer unknown turn.
            let context = result.context.ok_or(NoRecordedContext)?;
            if context.thread_id != native {
                return Err(IdentityMismatch);
            }
            // A Codex replay is newly received, but its original request time is unknown.
            if context.staleness == ContextStaleness::Historical {
                return Err(HistoricalOnly);
            }
            let age = context
                .observed_at
                .as_deref()
                .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
                .and_then(|at| chrono::Utc::now().signed_duration_since(at).to_std().ok())
                .map(|age| age.as_secs());
            let cost = crate::ledger::cost_for(
                &result.usage,
                &req.harness,
                result
                    .model
                    .served
                    .as_deref()
                    .or(result.model.requested.as_deref()),
                result.route.effective_billing,
                &handle.prices().unwrap_or_default(),
            );
            return Ok((context, age, cost));
        }
        Err(reason)
    }

    pub(crate) fn report_request_resume(&self, req: &RunRequest) -> ResumeAdvice {
        self.report_resume(req, self.retained_role_policy(req.role.as_deref()))
    }

    fn retained_role_policy(&self, role: Option<&str>) -> RolePolicy {
        RolePolicy {
            effective: role.map(|name| self.config.role(name).map_err(|e| e.to_string())),
            ..RolePolicy::default()
        }
    }

    /// Report before launch, using the same observation for R38 and the role comparison.
    pub fn report_resume(&self, req: &RunRequest, policy: RolePolicy) -> ResumeAdvice {
        let RolePolicy {
            effective,
            native_role_unknown,
            selected,
        } = policy;
        if req.resume.is_none() {
            return ResumeAdvice {
                role: effective.and_then(Result::ok),
                ..ResumeAdvice::default()
            };
        }
        let prior = self.prior_context(req);
        let mut stderr = std::io::stderr().lock();
        if let Ok((context, age, cost)) = &prior {
            let age = age.map_or_else(|| "unknown".into(), |secs| format!("{secs}s"));
            let mut line = format!("rhand: prior context | {} | age={age}", last_input(context));
            append_cost(&mut line, &req.harness, cost, true);
            let _ = writeln!(stderr, "{line}");
        }
        let unverified_context = prior.as_ref().err().map(|reason| {
            let message = reason.message();
            let harness = req.harness.escape_debug();
            let role = req.role.as_deref().map_or_else(String::new, |name| {
                format!(" | role={}", name.escape_debug())
            });
            let _ = writeln!(stderr, "rhand: prior context unavailable | {message} ({harness})");
            if req.role.is_some() || self.config.resume.max_prior_input_tokens.is_some() {
                let _ = writeln!(stderr, "rhand: context ceiling not checked{role} | prior context unavailable | ceiling not verified | {message} ({harness})");
            }
            UnverifiedResumeContext {
                reason: *reason,
                harness: req.harness.clone(),
                ceiling_verified: false,
            }
        });
        if let Some(reason) = native_role_unknown {
            let _ = writeln!(stderr, "rhand: role unknown: {reason}");
        }
        let selected_role = effective
            .as_ref()
            .and_then(|role| role.as_ref().ok())
            .zip(req.role.as_deref())
            .filter(|_| selected);
        let limit = selected_role
            .map(|(role, name)| {
                (
                    role.context_ceiling - role.reserve_tokens,
                    format!(
                        "role {} ({}; ceiling {}, reserve {})",
                        name.escape_debug(),
                        role.ceiling_source.escape_debug(),
                        role.context_ceiling,
                        role.reserve_tokens
                    ),
                )
            })
            .or_else(|| {
                self.config
                    .resume
                    .max_prior_input_tokens
                    .map(|limit| (limit, "user config [resume] max_prior_input_tokens".into()))
            });
        let refusal = limit.and_then(|(threshold, source)| match &prior {
            Ok((context, _, _)) if context.input_tokens >= threshold => Some(format!(
                "resume_over_ceiling: prior session input {} >= {threshold} ({source}). Start a fresh run with a handoff, or pass --resume-over-ceiling to accept the cost.",
                context.input_tokens
            )),
            _ => None,
        });
        let Some(name) = req.role.as_deref() else {
            return ResumeAdvice {
                refusal,
                unverified_context,
                ..ResumeAdvice::default()
            };
        };
        let input = prior
            .as_ref()
            .ok()
            .filter(|_| req.resume_policy.is_some())
            .map(|(context, _, _)| context.input_tokens);
        let error = match (&input, &effective) {
            (None, _) => Some("prior context unavailable"),
            (_, Some(Err(error))) => Some(error.as_str()),
            (_, None) => Some("role policy unavailable"),
            _ => None,
        };
        if let Some(error) = error {
            if unverified_context.is_none() {
                let _ = writeln!(
                    stderr,
                    "rhand: context ceiling not checked | role={} | {error}",
                    name.escape_debug()
                );
            }
            return ResumeAdvice {
                role: effective.and_then(Result::ok),
                refusal,
                unverified_context,
                ..ResumeAdvice::default()
            };
        }
        let role = effective
            .and_then(Result::ok)
            .expect("verified effective role");
        let input = input.expect("verified prior input");
        let threshold = role.context_ceiling - role.reserve_tokens;
        let crossing = (input >= threshold).then(|| CeilingAdvice {
            role: name.to_owned(),
            input,
            threshold,
            ceiling: role.context_ceiling,
            reserve: role.reserve_tokens,
        });
        if let Some(advice) = &crossing {
            let _ = writeln!(stderr, "{}", advice.line());
        }
        ResumeAdvice {
            role: Some(role),
            crossing,
            refusal,
            ..ResumeAdvice::default()
        }
    }

    fn native_role_source(
        &self,
        req: &RunRequest,
        native: &str,
    ) -> Result<Option<(RunHandle, RunRequest, Snapshot)>, RhandError> {
        let home = self
            .evidence_home(req, true)
            .ok_or_else(|| error("effective native session namespace is unverified"))?;
        let index = match std::fs::read_to_string(self.store.session_index_path()) {
            Ok(index) => index,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e.into()),
        };
        let indexed: Vec<_> = index
            .lines()
            .rev()
            .filter_map(|line| serde_json::from_str::<store::SessionIndexEntry>(line).ok())
            .filter(|entry| entry.native_session_id == native && entry.harness == req.harness)
            .map(|entry| entry.run_id)
            .collect();
        let inspect = |id: &str, indexed: bool| -> Result<_, RhandError> {
            let handle = self.store.open(id)?;
            let prior = handle.request()?;
            if prior.harness != req.harness {
                return Ok(None);
            }
            let result = handle.result()?;
            if result
                .as_ref()
                .is_some_and(|r| r.run_id != handle.run_id || r.harness.id != req.harness)
            {
                return Err(error("indexed role receipt identity is unverified"));
            }
            let stored_native = result
                .and_then(|r| r.native_session_id)
                .or(handle.state()?.native_session_id);
            let stored_native = match stored_native {
                Some(id) => Some(id),
                None => handle.native_session_id()?,
            };
            if stored_native.as_deref() != Some(native) {
                if indexed && stored_native.is_none() {
                    return Err(error("indexed role receipt native ID is unverified"));
                }
                return Ok(None);
            }
            let retained = read_snapshot(&handle)?;
            let retained_home = retained
                .session_namespace
                .as_deref()
                .filter(|home| home.is_absolute())
                .ok_or_else(|| error("retained native session namespace is unverified"))?;
            Ok((retained_home == home).then_some((handle, prior, retained)))
        };
        for id in &indexed {
            if let Some(source) = inspect(id, true)? {
                return Ok(Some(source));
            }
        }
        // Some interrupted runs never reached the index. Filter before opening their receipts.
        for state in self.store.query(&store::RunFilter {
            harness: Some(req.harness.clone()),
            ..Default::default()
        })? {
            if indexed.contains(&state.run_id)
                || state
                    .native_session_id
                    .as_deref()
                    .is_some_and(|id| id != native)
            {
                continue;
            }
            if let Some(source) = inspect(&state.run_id, false)? {
                return Ok(Some(source));
            }
        }
        Ok(None)
    }

    fn native_resume_source(
        &self,
        harness: &str,
        native: &str,
    ) -> Result<Option<(RunHandle, RunRequest)>, RhandError> {
        let mut source = self.store.lookup_session(native);
        if source.is_none() {
            // Unsettled or interrupted runs may not have reached the existing index.
            let states = self.store.query(&store::RunFilter {
                harness: Some(harness.to_owned()),
                ..Default::default()
            })?;
            source = states
                .iter()
                .find(|state| state.native_session_id.as_deref() == Some(native))
                .map(|state| state.run_id.clone());
            if source.is_none() {
                for state in states
                    .into_iter()
                    .filter(|state| state.native_session_id.is_none())
                {
                    let handle = self.store.open(&state.run_id)?;
                    if handle.native_session_id()?.as_deref() == Some(native) {
                        source = Some(state.run_id);
                        break;
                    }
                }
            }
        }
        let Some(id) = source else { return Ok(None) };
        let handle = self.store.open(&id)?;
        let prior = handle.request()?;
        let mut stored_native = handle
            .result()?
            .and_then(|result| result.native_session_id)
            .or(handle.state()?.native_session_id);
        if stored_native.is_none() {
            stored_native = handle.native_session_id()?;
        }
        Ok(
            (prior.harness == harness && stored_native.as_deref() == Some(native))
                .then_some((handle, prior)),
        )
    }

    /// Read-only resolution shared by CLI and MCP. Does not recover or settle the source run.
    pub fn resolve_invocation(&self, ov: &Overrides) -> Result<Resolved, RhandError> {
        Ok(self.resolve_invocation_with_role(ov)?.0)
    }

    /// Add verified continuity after the caller has finalized native launch authority.
    pub fn recover_native_role(
        &self,
        req: &mut RunRequest,
        policy: &mut RolePolicy,
    ) -> Result<(), RhandError> {
        let Some(native) = req.resume.clone() else {
            return Ok(());
        };
        match self.native_role_source(req, &native) {
            Ok(Some((handle, prior, retained))) => {
                if req.role.is_none() {
                    req.role = prior.role.clone();
                    *policy = self.retained_role_policy(prior.role.as_deref());
                    if prior.role.is_some() {
                        req.provenance
                            .insert("role".into(), format!("run:{}", handle.run_id));
                    }
                }
                if let Some(role) = &req.role {
                    set_role_tag(&mut req.tags, role)?;
                    let mut changes = BTreeMap::new();
                    if prior.role != req.role {
                        changes.insert(
                            "role".into(),
                            InvocationChange {
                                before: json!(prior.role),
                                after: json!(req.role),
                            },
                        );
                    }
                    if let Some(change) = role_drift(Some(&retained), &prior, Some(role), policy)? {
                        changes.insert("source_role_changed".into(), change);
                    }
                    req.resume_policy = Some(ResumePolicy {
                        source_run_id: handle.run_id,
                        changes,
                    });
                }
            }
            Ok(None) => policy.native_role_unknown = Some("no rhand record for this session"),
            Err(_) => {
                policy.native_role_unknown = Some("cannot verify the rhand record for this session")
            }
        }
        Ok(())
    }

    pub fn resolve_invocation_with_role(
        &self,
        ov: &Overrides,
    ) -> Result<(Resolved, RolePolicy), RhandError> {
        let (mut resolved, mut policy) = self.resolve_before_native_role(ov)?;
        if ov.resume.is_some() {
            self.recover_native_role(&mut resolved.request, &mut policy)?;
            resolved.provenance = resolved.request.provenance.clone();
        }
        Ok((resolved, policy))
    }

    /// Resolve selectors and timeout continuity without inspecting native authority for role recovery.
    pub fn resolve_before_native_role(
        &self,
        ov: &Overrides,
    ) -> Result<(Resolved, RolePolicy), RhandError> {
        self.resolve_with_launch_authority(ov, |_| Ok(None))
    }

    /// Authorize the resolved launch before reading native settings, including for resume drift.
    pub fn resolve_with_launch_authority(
        &self,
        ov: &Overrides,
        authorize: impl FnOnce(&mut RunRequest) -> Result<Option<String>, RhandError>,
    ) -> Result<(Resolved, RolePolicy), RhandError> {
        if ov.role.is_some() && ov.preset.is_some() {
            return Err(error("--role conflicts with -c / --preset; choose one"));
        }
        let declared_role = ov
            .role
            .as_deref()
            .map(|name| self.config.role_spec(name))
            .transpose()?;
        let load_selected_role = || {
            ov.role
                .as_deref()
                .map(|name| self.config.role(name))
                .transpose()
        };
        let Some(id) = &ov.resume_run else {
            let (mut resolved, persona) =
                self.config
                    .resolve_launch_fields(ov, &self.registry, declared_role)?;
            if let Some(native) = &ov.resume {
                let preset_name = declared_role
                    .and_then(|r| r.preset.as_deref())
                    .or(ov.preset.as_deref());
                let preset_timeout = preset_name
                    .and_then(|name| self.config.presets.get(name))
                    .and_then(|p| p.timeout_secs);
                let explicit_timeout = ov.timeout_secs.is_some()
                    || ov.no_timeout
                    || declared_role.is_some_and(|r| r.timeout_secs.is_some())
                    || preset_timeout.is_some();
                let timeout_source = resolved.provenance.get("timeout_secs");
                if !explicit_timeout
                    && timeout_source.is_none_or(|src| src == "defaults" || src == "route_expiry")
                {
                    if let Some((handle, prior)) =
                        self.native_resume_source(&resolved.request.harness, native)?
                    {
                        resolved.request.timeout_secs = prior.timeout_secs;
                        resolved
                            .request
                            .provenance
                            .insert("timeout_secs".into(), format!("run:{}", handle.run_id));
                        if let Some(route_name) =
                            resolved.request.route.as_ref().map(|r| r.name.clone())
                        {
                            self.config.enforce_route_expiry_for_request(
                                &route_name,
                                &mut resolved.request,
                            )?;
                        }
                    }
                }
            }
            let ceiling_warning = authorize(&mut resolved.request)?;
            let policy = RolePolicy {
                effective: load_selected_role()?.map(Ok),
                selected: ov.role.is_some(),
                ..RolePolicy::default()
            };
            if let Some(name) = persona {
                resolved.request.persona = Some(self.config.launch_persona(
                    &name,
                    resolved.request.cwd.as_deref(),
                    &mut resolved.warnings,
                )?);
            }
            resolved.warnings.extend(ceiling_warning);
            resolved.provenance.clone_from(&resolved.request.provenance);
            return Ok((resolved, policy));
        };
        if id.trim().is_empty() || ov.resume.is_some() {
            return Err(error(
                "resume_run must be non-empty and conflicts with native resume; choose one",
            ));
        }
        let handle = self.store.open(id)?;
        let mut prior = handle.request()?;
        if ov.agent_only && prior.harness == "api" {
            return Err(rhand_config::api_call_required(
                prior.route.as_ref().map(|route| route.name.as_str()),
                prior.model.as_deref(),
            ));
        }
        let state = handle.state()?;
        prior.cwd = state
            .cwd
            .filter(|path| path.is_absolute())
            .or_else(|| prior.cwd.clone().filter(|path| path.is_absolute()));
        let mut native = handle
            .result()
            .map_err(|_| {
                error(format!(
                    "run {}: prior result is unreadable; inspect result.json before resuming",
                    handle.run_id
                ))
            })?
            .and_then(|r| r.native_session_id)
            .or(state.native_session_id);
        if native.is_none() {
            native = handle.native_session_id()?;
        }
        let native = native.filter(|s| !s.trim().is_empty()).ok_or_else(|| {
            error(format!(
                "run {} has no native session id; inspect its logs or start a new run",
                handle.run_id
            ))
        })?;
        if self
            .registry
            .get(&prior.harness)?
            .manifest()
            .capabilities
            .resume
            == Support::Unsupported
        {
            return Err(error(format!(
                "harness '{}' does not support resume; start a new run",
                prior.harness
            )));
        }
        let mut provenance_warnings = Vec::new();
        let old_snapshot = match read_snapshot(&handle) {
            Ok(snapshot) => Some(snapshot),
            Err(error) => {
                provenance_warnings.push(format!("resume provenance gap: cannot read source resume-policy.json ({error}); source authority remains unverified"));
                None
            }
        };
        let preset_name = declared_role
            .and_then(|role| role.preset.as_ref())
            .or(ov.preset.as_ref());
        let preset = preset_name.and_then(|name| self.config.presets.get(name));
        macro_rules! override_field {
            ($field:ident) => {
                ov.$field.is_some()
                    || declared_role.is_some_and(|role| role.$field.is_some())
                    || preset.is_some_and(|preset| preset.$field.is_some())
            };
        }
        let mut inputs = ov.clone();
        inputs.resume_run = None;
        inputs.harness = ov
            .harness
            .clone()
            .or_else(|| declared_role.and_then(|role| role.harness.clone()))
            .or_else(|| preset.and_then(|preset| preset.harness.clone()))
            .or_else(|| Some(prior.harness.clone()));
        inputs.cwd = Some(
            ov.cwd
                .clone()
                .or(prior.cwd.clone())
                .ok_or_else(|| error("prior cwd is unknown; specify cwd explicitly"))?,
        );
        let model_alias = ov
            .model
            .as_ref()
            .or_else(|| declared_role.and_then(|role| role.model.as_ref()))
            .or_else(|| preset.and_then(|preset| preset.model.as_ref()))
            .and_then(|model| self.config.models.get(model));
        let alias_effort_policy = model_alias
            .is_some_and(|alias| !alias.efforts.is_empty() || alias.default_effort.is_some());
        if alias_effort_policy && !override_field!(effort) {
            inputs.effort = prior.effort.clone();
        }
        let route_override =
            override_field!(route) || model_alias.is_some_and(|alias| alias.route.is_some());
        if !route_override {
            inputs.route = prior.route.as_ref().map(|r| r.name.clone());
        }
        let inherited_model = (!override_field!(model)).then_some(prior.model.as_deref());
        let (mut selected, persona) = self.config.resolve_launch_fields_for_resume(
            &inputs,
            &self.registry,
            declared_role,
            inherited_model,
        )?;
        if selected.request.harness != prior.harness {
            return Err(error(format!(
                "--resume-run {} uses harness '{}'; remove the conflicting harness or preset",
                handle.run_id, prior.harness
            )));
        }
        let mut req = prior.clone();
        req.prompt = ov.prompt.clone();
        req.on_settle = selected.request.on_settle.clone();
        req.resume = Some(native);
        req.resume_policy = None;
        req.cwd = inputs.cwd.clone();
        if ov.tags.is_empty() {
            // Admission evidence describes the old launch, not the caller's labels.
            for key in [
                crate::host::TAG_HOST,
                crate::host::TAG_ISOLATION,
                crate::host::TAG_ANCESTOR_EXCLUDES,
                "rhand_mcp_isolation",
                "rhand_native_passthrough",
                "rhand_perms_substituted",
                OVERRIDE_TAG,
            ] {
                req.tags.remove(key);
            }
        } else {
            req.tags = ov.tags.clone();
        }
        if ov.role.is_some() {
            req.role = selected.request.role.clone();
            req.tags.remove("role");
            req.tags.extend(selected.request.tags.clone());
        }
        if let Some(role) = &req.role {
            set_role_tag(&mut req.tags, role)?;
        }
        req.provenance = prior
            .provenance
            .iter()
            .map(|(k, v)| (k.clone(), format!("run:{}:{v}", handle.run_id)))
            .collect();
        req.provenance.remove("on_settle");
        if let Some(source) = selected.provenance.get("on_settle") {
            req.provenance.insert("on_settle".into(), source.clone());
        }
        macro_rules! choose {
            ($field:ident, $condition:expr) => {
                if $condition {
                    req.$field = selected.request.$field.clone();
                    req.provenance
                        .insert(stringify!($field).into(), "resume_override".into());
                }
            };
        }
        choose!(model, override_field!(model));
        if override_field!(model) {
            req.expected_served = selected.request.expected_served.clone();
        }
        // A full agy ID governs effort when the caller did not select it separately;
        // switching to an alias with default_effort fills an effort-less prior run.
        if override_field!(effort) || (req.harness == "agy" && override_field!(model)) {
            req.effort = selected.request.effort.clone();
            req.provenance
                .insert("effort".into(), "resume_override".into());
        } else if prior.effort.is_none() && selected.request.effort.is_some() {
            req.effort = selected.request.effort.clone();
            let source = selected
                .provenance
                .get("effort")
                .cloned()
                .unwrap_or_else(|| "resume_override".into());
            req.provenance.insert("effort".into(), source);
        }
        if override_field!(perms) {
            req.perms = selected.request.perms;
            req.provenance
                .insert("perms".into(), selected.provenance["perms"].clone());
        }
        if ov.no_timeout || override_field!(timeout_secs) {
            req.timeout_secs = selected.request.timeout_secs;
            let source = if selected
                .provenance
                .get("timeout_secs")
                .is_some_and(|s| s == "route_expiry")
            {
                "route_expiry".into()
            } else {
                "resume_override".into()
            };
            req.provenance.insert("timeout_secs".into(), source);
        }
        choose!(
            first_event_timeout_secs,
            override_field!(first_event_timeout_secs)
        );
        choose!(idle_timeout_secs, override_field!(idle_timeout_secs));
        choose!(require_billing, override_field!(require_billing));
        choose!(output_schema, ov.output_schema.is_some());
        choose!(context_budget, ov.context_budget.is_some());
        choose!(
            disable_sandbox,
            ov.disable_sandbox.is_some() || preset.is_some_and(|p| p.disable_sandbox.is_some())
        );
        req.mailbox = ov.mailbox_override.unwrap_or(prior.mailbox || ov.mailbox);
        req.allow_mcp = ov
            .allow_mcp_override
            .unwrap_or(prior.allow_mcp || ov.allow_mcp);
        req.allow_web = ov
            .allow_web_override
            .unwrap_or(prior.allow_web || ov.allow_web);
        if let Some(source) = selected.provenance.get("allow_web") {
            req.provenance.insert("allow_web".into(), source.clone());
        }
        req.strict_model = ov
            .strict_model_override
            .unwrap_or(prior.strict_model || ov.strict_model);
        if let Some(preset) = preset_name {
            req.preset = Some(preset.clone());
        }
        if ov.role.is_some() {
            for field in ["role", "preset"] {
                if let Some(source) = selected.provenance.get(field) {
                    req.provenance.insert(field.into(), source.clone());
                }
            }
        }
        if let Some(route) = &prior.route {
            if !route_override {
                let current = selected.request.route.as_ref().ok_or_else(|| {
                    error("prior route is no longer configured; choose a current route explicitly")
                })?;
                let same_definition = old_snapshot
                    .as_ref()
                    .and_then(|s| s.route_definition.as_ref())
                    .zip(
                        self.config
                            .routes
                            .get(&route.name)
                            .map(fingerprint)
                            .transpose()?,
                    )
                    .is_some_and(|(old, now)| *old == now);
                // Old records without fingerprints may use only a route whose retained values are verifiable.
                let same_retained = !masked(route)? && route == current;
                if !same_definition && !same_retained {
                    return Err(error(format!("route '{}' changed or its old secret sources are unverified; explicitly select --route {} to accept current routing, or start fresh", route.name, route.name)));
                }
            }
        }
        req.route = selected.request.route.clone();
        if let Some(route_name) = req.route.as_ref().map(|r| r.name.clone()) {
            self.config
                .enforce_route_expiry_for_request(&route_name, &mut req)?;
        }
        let args_override =
            !ov.extra_args.is_empty() || preset.is_some_and(|p| !p.extra_args.is_empty());
        let restored_args = if masked(&req.extra_args)? && !args_override {
            let current_args = prior
                .preset
                .as_ref()
                .and_then(|p| self.config.presets.get(p));
            let verifiable = old_snapshot
                .as_ref()
                .and_then(|s| s.preset_args.as_ref())
                .zip(
                    current_args
                        .map(|p| fingerprint(&p.extra_args))
                        .transpose()?,
                )
                .is_some_and(|(old, now)| *old == now);
            let mut restored = prior.clone();
            restored.extra_args = current_args
                .map(|p| p.extra_args.clone())
                .unwrap_or_default();
            req.extra_args.clone_from(&restored.extra_args);
            if !verifiable || restored.extra_args.len() != prior.extra_args.len() {
                Err(error("prior native arguments contain redacted values whose source cannot be reconstructed; start fresh with current arguments"))
            } else {
                Ok(Some(restored))
            }
        } else {
            Ok(None)
        };
        if args_override {
            req.extra_args = selected.request.extra_args.clone();
        }
        req.env.extend(ov.env.clone());
        let ceiling_warning = authorize(&mut req)?;
        let restored_args = restored_args?;
        let selected_role = load_selected_role()?;
        if let Some(name) = persona {
            req.persona = Some(self.config.launch_persona(
                &name,
                req.cwd.as_deref(),
                &mut selected.warnings,
            )?);
            let source = if ov.role.is_some() {
                selected.provenance["persona"].clone()
            } else {
                "resume_override".into()
            };
            req.provenance.insert("persona".into(), source);
        } else if let Some(persona) = &prior.persona {
            let current =
                self.config
                    .launch_persona(&persona.name, req.cwd.as_deref(), &mut Vec::new())?;
            if &current != persona {
                return Err(error(format!("persona '{}' changed; explicitly select --persona {} to accept its current content", persona.name, persona.name)));
            }
        }
        for (name, value) in &prior.env {
            if !ov.env.contains_key(name) && value.contains("<redacted") {
                return Err(error(format!("prior env '{name}' is redacted; supply --env {name}=VALUE from its approved source, or start fresh")));
            }
        }
        if let Some(restored) = restored_args {
            let scrub = Scrubber::for_config_request(
                &restored,
                self.registry.get(&prior.harness)?.as_ref(),
                &self.config,
            )?;
            if scrub.request(&restored).extra_args != prior.extra_args {
                return Err(error("prior native arguments contain redacted values whose source cannot be reconstructed; start fresh with current arguments"));
            }
        }
        // The new prompt/labels and a verified current persona are not replayed credentials.
        let mut replay = req.clone();
        replay.prompt.clear();
        replay.tags.clear();
        replay.provenance.clear();
        replay.persona = None;
        replay.on_settle = None;
        if ov.output_schema.is_some() {
            replay.output_schema = None;
        }
        if masked(&replay)? {
            return Err(error("prior invocation contains redacted values that cannot be reconstructed; start a fresh run"));
        }
        let current = snapshot(&self.config, &self.registry, &req)?;
        let scrub = Scrubber::for_config_request(
            &req,
            self.registry.get(&req.harness)?.as_ref(),
            &self.config,
        )?;
        let mut before = serde_json::to_value(scrub.request(&prior))?;
        let mut after = serde_json::to_value(scrub.request(&req))?;
        for (field, old, new) in [
            ("mailbox", prior.mailbox, req.mailbox),
            ("allow_mcp", prior.allow_mcp, req.allow_mcp),
            ("strict_model", prior.strict_model, req.strict_model),
            (
                "disable_sandbox",
                prior.disable_sandbox,
                req.disable_sandbox,
            ),
        ] {
            before[field] = json!(old);
            after[field] = json!(new);
        }
        before["allow_web"] = json!(admission::web_choice(&prior));
        after["allow_web"] = json!(admission::web_choice(&req));
        let mut changes = BTreeMap::new();
        if let Some(old_definition) = old_snapshot
            .as_ref()
            .and_then(|s| s.preset_definition.as_ref())
        {
            let current_definition = prior
                .preset
                .as_ref()
                .and_then(|name| self.config.presets.get(name))
                .map(fingerprint)
                .transpose()?;
            if Some(old_definition) != current_definition.as_ref() {
                changes.insert("source_preset_changed".into(), InvocationChange {
                    before: json!({"name": prior.preset, "definition_sha256": old_definition}),
                    after: json!({"name": prior.preset, "definition_sha256": current_definition}),
                });
            }
        }
        let role_policy = match selected_role {
            Some(role) => RolePolicy {
                effective: Some(Ok(role)),
                selected: true,
                ..RolePolicy::default()
            },
            None => self.retained_role_policy(req.role.as_deref()),
        };
        if let Some(change) = role_drift(
            old_snapshot.as_ref(),
            &prior,
            req.role.as_deref(),
            &role_policy,
        )? {
            changes.insert("source_role_changed".into(), change);
        }
        for field in [
            "harness",
            "model",
            "effort",
            "perms",
            "allow_mcp",
            "allow_web",
            "disable_sandbox",
            "cwd",
            "timeout_secs",
            "first_event_timeout_secs",
            "idle_timeout_secs",
            "extra_args",
            "output_schema",
            "context_budget",
            "persona",
            "route",
            "require_billing",
            "strict_model",
            "expected_served",
            "env",
            "mailbox",
            "preset",
            "role",
        ] {
            if before[field] != after[field] {
                if field == "persona" {
                    // Diffs expose retained body identity; MCP must not regain bodies through metadata.
                    for value in [&mut before[field], &mut after[field]] {
                        if let Some(body) = value.get("system_prompt").and_then(|v| v.as_str()) {
                            value["system_prompt"] = json!({
                                "sha256": digest(body.as_bytes()), "bytes": body.len()
                            });
                        }
                    }
                }
                changes.insert(
                    field.into(),
                    InvocationChange {
                        before: if field == "timeout_secs" && before[field].is_null() {
                            json!("none")
                        } else {
                            before[field].clone()
                        },
                        after: if field == "timeout_secs" && after[field].is_null() {
                            json!("none")
                        } else {
                            after[field].clone()
                        },
                    },
                );
            }
        }
        let old_route = old_snapshot
            .as_ref()
            .and_then(|s| s.route_definition.as_ref());
        if route_override && old_route != current.route_definition.as_ref() {
            changes.insert("route".into(), InvocationChange {
                before: json!({"name": prior.route.as_ref().map(|r| &r.name), "definition_sha256": old_route}),
                after: json!({"name": req.route.as_ref().map(|r| &r.name), "definition_sha256": current.route_definition}),
            });
        }
        for name in ov.env.keys() {
            changes.insert(
                format!("env.{name}"),
                InvocationChange {
                    before: json!(if prior.env.contains_key(name) {
                        "retained_redacted_value"
                    } else {
                        "absent"
                    }),
                    after: json!("explicit_current_value"),
                },
            );
        }
        let authority_before = old_snapshot
            .as_ref()
            .map(|s| json!(s.authority))
            .unwrap_or(json!("unverified_legacy"));
        if authority_before != json!(current.authority) {
            changes.insert(
                "native_authority".into(),
                InvocationChange {
                    before: authority_before,
                    after: json!(current.authority),
                },
            );
        }
        req.resume_policy = Some(ResumePolicy {
            source_run_id: handle.run_id,
            changes,
        });
        provenance_warnings.extend(snapshot_warnings(&current));
        provenance_warnings.extend(selected.warnings);
        provenance_warnings.extend(ceiling_warning);
        Ok((
            Resolved {
                provenance: req.provenance.clone(),
                request: req,
                warnings: provenance_warnings,
            },
            role_policy,
        ))
    }

    pub fn prepare_invocation(&self, ov: &Overrides) -> Result<admission::Preparation, RhandError> {
        let (resolved, role_policy) = self.resolve_invocation_with_role(ov)?;
        let mut prepared =
            admission::prepare_resolved(&self.config, &self.registry, &resolved.request)?;
        let scrub = Scrubber::for_config_request(
            &resolved.request,
            self.registry.get(&resolved.request.harness)?.as_ref(),
            &self.config,
        )?;
        prepared.plan.warnings.extend(
            resolved
                .warnings
                .into_iter()
                .map(|warning| crate::redact_secrets(&scrub.str(&warning))),
        );
        prepared.role_policy = role_policy;
        Ok(prepared)
    }

    /// Only --resume-run retains independent custody.
    pub fn resume_scope_limits(
        &self,
        id: &str,
    ) -> Result<Option<crate::scope::ScopeLimits>, RhandError> {
        let handle = self.store.open(id)?;
        let prior = handle.request()?;
        if prior.harness == "api" {
            return Err(rhand_config::api_call_required(
                prior.route.as_ref().map(|route| route.name.as_str()),
                prior.model.as_deref(),
            ));
        }
        let Some(custody) = handle.state()?.custody.filter(|c| c.mode == "independent") else {
            return Ok(None);
        };
        if !custody.ready {
            return Err(error("source independent custody was never verified; pass --detach --own-scope --scope-memory-mib N --scope-swap-mib N explicitly"));
        }
        let memory_max_bytes = custody.memory_max_bytes.filter(|v| *v > 0)
            .ok_or_else(|| error("source run has no verified memory bound; pass --detach --own-scope --scope-memory-mib N --scope-swap-mib N"))?;
        let memory_swap_max_bytes = custody.memory_swap_max_bytes
            .ok_or_else(|| error("source run has no verified swap bound; pass --detach --own-scope --scope-memory-mib N --scope-swap-mib N"))?;
        Ok(Some(crate::scope::ScopeLimits {
            memory_max_bytes,
            memory_swap_max_bytes,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::RunStore;
    use rhand_config::{Config, Overrides};
    use rhand_core::*;
    use std::sync::Arc;

    struct DummyHarness {
        id: &'static str,
    }

    struct DummyParser;
    impl StreamParser for DummyParser {
        fn on_stdout(&mut self, _line: &str) -> Vec<EventKind> {
            Vec::new()
        }
        fn finish(&mut self, _exit: &ExitInfo) -> Outcome {
            Outcome::failed(Failure::new(FailureClass::Unknown, "", "dummy"))
        }
    }

    impl Harness for DummyHarness {
        fn manifest(&self) -> HarnessManifest {
            HarnessManifest {
                id: self.id.into(),
                display_name: self.id.into(),
                default_binary: "/bin/true".into(),
                binary_env: format!("RHAND_{}_BIN", self.id.to_ascii_uppercase()),
                efforts: Vec::new(),
                billing_sensitive_env: Vec::new(),
                capabilities: Capabilities {
                    resume: Support::Supported,
                    ..Default::default()
                },
                version_args: Vec::new(),
            }
        }
        fn command(
            &self,
            req: &RunRequest,
            ctx: &LaunchContext,
        ) -> Result<CommandSpec, RhandError> {
            Ok(CommandSpec {
                program: ctx.binary.clone(),
                args: Vec::new(),
                stdin: None,
                env_set: Default::default(),
                env_unset: Vec::new(),
                cwd: req.cwd.clone(),
                files: Vec::new(),
            })
        }
        fn parser(&self, _req: &RunRequest) -> Box<dyn StreamParser> {
            Box::new(DummyParser)
        }
    }

    fn seed_prior_run(store: &RunStore, cwd: &Path, harness: &str, effort: Option<&str>) -> String {
        let mut req = RunRequest {
            prompt: "prior".into(),
            harness: harness.into(),
            model: Some("haiku".into()),
            effort: effort.map(str::to_string),
            cwd: Some(cwd.to_path_buf()),
            ..Default::default()
        };
        if effort.is_some() {
            req.provenance.insert("effort".into(), "cli".into());
        }
        let handle = store.create(&req).unwrap();
        let mut state = handle.state().unwrap();
        state.native_session_id = Some("00000000-0000-4000-8000-000000000001".into());
        handle.write_state(&state).unwrap();
        handle.run_id
    }

    #[test]
    fn resume_applies_non_agy_alias_default_effort_and_validates_prior_effort() {
        let dir = tempfile::tempdir().unwrap();
        let store = RunStore::at(dir.path().join("runs"));
        let cwd = dir.path().join("work");
        std::fs::create_dir_all(&cwd).unwrap();

        let cfg = Config::from_toml_str(
            r#"
            [models.bounded]
            harness = "claude"
            id = "Vendor-M4[1m]"
            efforts = ["low", "medium", "high"]
            default_effort = "medium"
            "#,
        )
        .unwrap();
        let mut reg = Registry::new();
        reg.register(Arc::new(DummyHarness { id: "claude" }));
        let app = App::new(reg, cfg, store.clone());

        // 1. Effort-less prior run switched to alias with default_effort -> gets default + provenance
        let id_none = seed_prior_run(&store, &cwd, "claude", None);
        let resolved = app
            .resolve_invocation(&Overrides {
                prompt: "continue".into(),
                resume_run: Some(id_none),
                model: Some("bounded".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(resolved.request.model.as_deref(), Some("Vendor-M4[1m]"));
        assert_eq!(resolved.request.effort.as_deref(), Some("medium"));
        assert_eq!(resolved.provenance["effort"], "model-alias:bounded");
        let changes = &resolved.request.resume_policy.as_ref().unwrap().changes;
        assert_eq!(changes["effort"].before, serde_json::Value::Null);
        assert_eq!(changes["effort"].after, serde_json::json!("medium"));

        // 2. Prior run with valid effort keeps prior effort
        let id_low = seed_prior_run(&store, &cwd, "claude", Some("low"));
        let resolved = app
            .resolve_invocation(&Overrides {
                prompt: "continue".into(),
                resume_run: Some(id_low),
                model: Some("bounded".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(resolved.request.effort.as_deref(), Some("low"));
        assert!(resolved.provenance["effort"].ends_with(":cli"));

        // 3. Prior run with out-of-list effort is refused
        let id_ultra = seed_prior_run(&store, &cwd, "claude", Some("ultra"));
        let err = app
            .resolve_invocation(&Overrides {
                prompt: "continue".into(),
                resume_run: Some(id_ultra),
                model: Some("bounded".into()),
                ..Default::default()
            })
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("effort 'ultra'") && err.contains("low, medium, high"),
            "{err}"
        );
    }
}
