//! Read-only request preparation. No run store, session factory, callback, file write or spawn.
use crate::redact::{redact_secrets, Scrubber, SCRUB_MIN_LEN};
use crate::supervisor::{self, adapter_panic, billing_name, child_env, guarded, ChildEnv};
use rhand_config::{Config, Overrides};
use rhand_core::{
    Billing, Capabilities, CommandSpec, Failure, FailureClass, Harness, LaunchContext, Perms,
    Registry, RhandError, RunRequest, RunTransport, Support,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Allowed,
    Refused,
    Unverified,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AdmissionCheck {
    pub name: String,
    pub status: CheckStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<Failure>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct InvocationField {
    pub value: Value,
    /// requested | runtime | declared | unknown; never claims native enforcement.
    pub evidence: String,
    pub source: String,
}

/// Small enough for status; contains no prompt, persona body, argv or environment values.
pub type InvocationSummary = BTreeMap<String, InvocationField>;

pub(crate) fn web_choice(req: &RunRequest) -> Option<bool> {
    if req.harness == "codex" && !req.allow_web && !req.provenance.contains_key("allow_web") {
        None
    } else {
        Some(req.allow_web)
    }
}

pub fn invocation(req: &RunRequest, scrub: &Scrubber) -> InvocationSummary {
    let mut fields = BTreeMap::new();
    let mut field = |name: &str, mut value: Value, evidence: &str, fallback: &str| {
        // Scrub caller values, retaining protocol constants such as timeout "none".
        if matches!(name, "model" | "effort" | "role") {
            scrub.json(&mut value);
        }
        fields.insert(
            name.into(),
            InvocationField {
                value,
                evidence: evidence.into(),
                source: scrub.str(
                    req.provenance
                        .get(name)
                        .filter(|_| {
                            name != "disable_sandbox"
                                || req.disable_sandbox
                                || fallback == "native_default"
                        })
                        .map(String::as_str)
                        .unwrap_or(fallback),
                ),
            },
        );
    };
    field(
        "model",
        json!(req.model),
        if req.model.is_some() {
            "requested"
        } else {
            "unknown"
        },
        "native_default",
    );
    field(
        "effort",
        json!(req.effort),
        if req.effort.is_some() {
            "requested"
        } else {
            "unknown"
        },
        "native_default",
    );
    if let Some(role) = &req.role {
        field("role", json!(role), "requested", "request");
    }
    field("perms", json!(req.perms), "requested", "request");
    field(
        "timeout_secs",
        req.timeout_secs.map_or(json!("none"), |v| json!(v)),
        "runtime",
        "request",
    );
    field(
        "first_event_timeout_secs",
        req.first_event_timeout_secs
            .map_or(json!("none"), |v| json!(v)),
        "runtime",
        if req.first_event_timeout_secs.is_some() {
            "request"
        } else {
            "unset"
        },
    );
    field(
        "idle_timeout_secs",
        req.idle_timeout_secs.map_or(json!("none"), |v| json!(v)),
        "runtime",
        if req.idle_timeout_secs.is_some() {
            "request"
        } else {
            "unset"
        },
    );
    field("mailbox", json!(req.mailbox), "runtime", "request");
    field("allow_mcp", json!(req.allow_mcp), "requested", "request");
    if let Some(allowed) = web_choice(req) {
        field("allow_web", json!(allowed), "requested", "request");
    } else {
        field("allow_web", Value::Null, "unknown", "harness_default");
    }
    if req.harness == "muse" {
        let native_opt_out = req.perms == Perms::Yolo
            || req
                .extra_args
                .iter()
                .any(|a| matches!(a.as_str(), "--disable-sandbox" | "--yolo"));
        let source = if req.disable_sandbox {
            "request"
        } else if req.perms == Perms::Yolo {
            "perms"
        } else if native_opt_out {
            "extra_args"
        } else {
            "native_default"
        };
        let value = req.disable_sandbox || native_opt_out;
        let origin = if !req.disable_sandbox && native_opt_out {
            req.provenance
                .get(source)
                .map(|origin| format!("{source}:{origin}"))
                .unwrap_or_else(|| source.into())
        } else {
            source.into()
        };
        field("disable_sandbox", json!(value), "requested", &origin);
    }
    let billing = req
        .route
        .as_ref()
        .map(|r| r.billing)
        .filter(|b| *b != Billing::Unknown);
    field(
        "billing_payer",
        json!(billing),
        if billing.is_some() {
            "declared"
        } else {
            "unknown"
        },
        "route_declaration",
    );
    fields
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandPreview {
    pub program: PathBuf,
    pub args: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EnvironmentPreview {
    pub set: Vec<String>,
    pub unset: Vec<String>,
    pub billing_conflicts: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RoutePreview {
    #[serde(flatten)]
    pub info: rhand_core::RouteInfo,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env_files: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub models: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LaunchPlan {
    pub request: RunRequest,
    pub provenance: BTreeMap<String, String>,
    pub command: Option<CommandPreview>,
    pub binary_found: Option<bool>,
    /// Allowed means only that the known local checks passed at preparation time.
    pub admission: CheckStatus,
    pub checks: Vec<AdmissionCheck>,
    pub invocation: InvocationSummary,
    pub environment: EnvironmentPreview,
    pub route: RoutePreview,
    pub capabilities: Capabilities,
    pub warnings: Vec<String>,
}

impl LaunchPlan {
    fn redacted(&self, scrub: &Scrubber) -> Result<Self, RhandError> {
        // Scrub the whole plan as main did, while retaining protocol and identity fields.
        let mut fixed: Vec<String> = [
            "/admission",
            "/capabilities",
            "/route/name",
            "/route/declared_billing",
            "/route/effective_billing",
            "/route/billing_basis",
            "/request/perms",
            "/request/require_billing",
            "/request/route/billing",
            "/request/harness",
            "/request/cwd",
            "/request/route/name",
            "/request/route/env_unset",
            "/request/preset",
            "/request/persona/name",
            "/request/persona/source",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        for (i, _) in self.checks.iter().enumerate() {
            for field in ["name", "status", "failure/class", "failure/source"] {
                fixed.push(format!("/checks/{i}/{field}"));
            }
        }
        for name in self.invocation.keys() {
            fixed.push(format!("/invocation/{name}/evidence"));
            if !matches!(name.as_str(), "model" | "effort") {
                fixed.push(format!("/invocation/{name}/value"));
            }
        }
        Ok(scrub.typed(
            self,
            &fixed.iter().map(String::as_str).collect::<Vec<_>>(),
            false,
        )?)
    }

    /// MCP exposes body identity without returning prompt/persona text, including argv echoes.
    pub fn for_mcp(mut self, req: &RunRequest) -> Result<Value, RhandError> {
        let summary = |text: &str| json!({"sha256":format!("{:x}", Sha256::digest(text.as_bytes())), "bytes":text.len()});
        let mut scrub = Scrubber::default();
        let mut exact = BTreeMap::new();
        let bodies = std::iter::once((&req.prompt, &self.request.prompt)).chain(
            req.persona
                .iter()
                .zip(self.request.persona.iter())
                .map(|(raw, redacted)| (&raw.system_prompt, &redacted.system_prompt)),
        );
        for (raw, redacted) in bodies {
            // A secret may already have changed part of the body in the displayed argv.
            let mask = format!("<body {}>", summary(raw));
            for text in [raw, redacted] {
                if raw.len() >= SCRUB_MIN_LEN {
                    scrub.credential_with_mask(text, &mask);
                } else if !text.is_empty() {
                    exact.insert(text.to_owned(), mask.clone());
                }
            }
        }
        // Short placeholder bodies must not rewrite unrelated argv or diagnostic substrings.
        let hide = |text: &str| {
            exact
                .get(text)
                .cloned()
                .unwrap_or_else(|| scrub.credential_str(text))
        };
        // Codex's TOML string encoding also escapes DEL and control characters beyond JSON.
        if req.harness == "codex" {
            if let (Some(command), Some(persona)) = (&mut self.command, &req.persona) {
                for arg in &mut command.args {
                    if arg.starts_with("developer_instructions=") {
                        *arg = format!(
                            "developer_instructions=<body {}>",
                            summary(&persona.system_prompt)
                        );
                    }
                }
            }
        }
        // Body hiding is a projection of text-bearing channels, not a rewrite of provenance.
        if let Some(command) = &mut self.command {
            for arg in &mut command.args {
                *arg = hide(arg);
            }
        }
        for arg in &mut self.request.extra_args {
            *arg = hide(arg);
        }
        for text in self
            .request
            .tags
            .values_mut()
            .chain(self.warnings.iter_mut())
        {
            *text = hide(text);
        }
        for check in &mut self.checks {
            if let Some(failure) = &mut check.failure {
                failure.message = hide(&failure.message);
            }
        }
        let mut value = serde_json::to_value(self)?;
        value["request"]["prompt"] = summary(&req.prompt);
        if let Some(persona) = &req.persona {
            value["request"]["persona"]["system_prompt"] = summary(&persona.system_prompt);
        }
        Ok(value)
    }
}

/// Unredacted request stays in memory; only `plan` is suitable for display/persistence.
pub struct Preparation {
    pub request: RunRequest,
    pub plan: LaunchPlan,
    pub role_policy: crate::resume_policy::RolePolicy,
}

pub fn prepare(
    config: &Config,
    registry: &Registry,
    overrides: &Overrides,
) -> Result<Preparation, RhandError> {
    let resolved = config.resolve(overrides, registry)?;
    let harness = registry.get(&resolved.request.harness)?;
    let scrub = Scrubber::for_config_request(&resolved.request, harness.as_ref(), config)?;
    let route_spec = resolved
        .request
        .route
        .as_ref()
        .and_then(|r| config.routes.get(&r.name));
    let mut admission = prepare_request(
        harness.as_ref(),
        &resolved.request,
        route_spec,
        "<run_id>",
        Path::new("<run_dir>"),
        scrub,
    )?;
    admission.plan.warnings.extend(
        resolved
            .warnings
            .into_iter()
            .map(|w| redact_secrets(&admission.scrub.str(&w))),
    );
    Ok(Preparation {
        request: resolved.request,
        plan: admission.plan,
        role_policy: Default::default(),
    })
}

/// Also used after MCP has applied the operator ceiling to the resolved request.
pub fn prepare_resolved(
    config: &Config,
    registry: &Registry,
    req: &RunRequest,
) -> Result<Preparation, RhandError> {
    let harness = registry.get(&req.harness)?;
    let scrub = Scrubber::for_config_request(req, harness.as_ref(), config)?;
    let route_spec = req.route.as_ref().and_then(|r| config.routes.get(&r.name));
    let admission = prepare_request(
        harness.as_ref(),
        req,
        route_spec,
        "<run_id>",
        Path::new("<run_dir>"),
        scrub,
    )?;
    Ok(Preparation {
        request: req.clone(),
        plan: admission.plan,
        role_policy: Default::default(),
    })
}

pub(crate) struct Launch {
    pub binary: PathBuf,
    pub spec: CommandSpec,
    pub cenv: ChildEnv,
    pub host_tags: BTreeMap<String, String>,
}

pub(crate) struct Admission {
    pub plan: LaunchPlan,
    pub launch: Result<Launch, Failure>,
    pub scrub: Scrubber,
    pub from_evidence: Option<Billing>,
}

fn adapter_error(error: RhandError) -> Failure {
    let message = error.to_string();
    let invalid_resume = message.contains("resume id ") && message.contains(" is invalid;");
    let class = if matches!(error, RhandError::Unsupported(_)) && !invalid_resume {
        FailureClass::Unsupported
    } else {
        FailureClass::InvalidRequest
    };
    let mut failure = Failure::new(class, message, "adapter");
    if invalid_resume {
        failure.native_code = Some("invalid_resume_id".into());
    }
    failure
}

struct Checks(Vec<AdmissionCheck>);
impl Checks {
    fn check<T>(
        &mut self,
        name: &str,
        run: impl FnOnce() -> Result<T, Failure>,
    ) -> Result<T, Failure> {
        let out = run();
        let check = self
            .0
            .iter_mut()
            .find(|c| c.name == name)
            .expect("named admission check");
        check.status = if out.is_ok() {
            CheckStatus::Allowed
        } else {
            CheckStatus::Refused
        };
        check.failure = out.as_ref().err().cloned();
        out
    }
}

pub(crate) const MCP_CHECK_NOTE: &str = "Read-only MCP isolation was not requested. Native MCP availability is unverified by this check.";

/// Shared with the sole spawner; launch calls it again with its actual identity and directory.
pub(crate) fn prepare_request(
    harness: &dyn Harness,
    req: &RunRequest,
    route_spec: Option<&rhand_config::RouteSpec>,
    run_id: &str,
    run_dir: &Path,
    mut scrub: Scrubber,
) -> Result<Admission, RhandError> {
    let manifest = harness.manifest();
    let mut checks = Checks(
        [
            "extra_args",
            "mcp_isolation",
            "context_budget",
            "timeouts",
            "depth",
            "binary",
            "command",
            "command_redaction",
            "host",
            "session_identity",
            "adapter_preflight",
            "billing",
            "strict_model",
            "billing_guard",
            "sandbox",
            "account_entitlement",
        ]
        .into_iter()
        .map(|name| AdmissionCheck {
            name: name.into(),
            status: CheckStatus::Unverified,
            failure: None,
        })
        .collect(),
    );
    let mut warnings = req
        .resume_policy
        .as_ref()
        .map(|policy| {
            policy
                .changes
                .iter()
                .map(|(field, change)| {
                    format!("resume {field}: {} -> {}", change.before, change.after)
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let summary = invocation(req, &scrub);
    if let Some(choice) = summary.get("disable_sandbox").filter(|f| f.value == true) {
        warnings.push(format!(
            "Muse sandbox explicitly disabled (source: {}); sandbox preflight skipped",
            choice.source
        ));
    }
    let mut command = None;
    let mut binary_found = None;
    let mut environment = EnvironmentPreview::default();
    let mut route_unset_applied = Vec::new();
    let mut route = supervisor::route_info_base(req);
    let mut from_evidence = None;
    let launch = (|| {
        checks.check("extra_args", || {
            guarded(|| harness.validate_extra_args(req.perms, &req.extra_args))
                .map_err(|m| adapter_panic(&manifest.id, &m))?
        })?;
        checks.check("mcp_isolation", || {
            if req.perms == Perms::ReadOnly && !req.allow_mcp
                && !guarded(|| harness.isolates_mcp()).map_err(|m| adapter_panic(&manifest.id, &m))? {
                let (name, extra) = match manifest.id.as_str() {
                    "agy" => ("agy ACP", " It does not make agy read-only."),
                    "muse" => ("Muse", ""),
                    id => (id, ""),
                };
                let message = format!(
                    "rhand could not verify MCP isolation for {name}. Read-only launch refused before any native process starts. \
                     Do not bypass this refusal with broader permissions or a different tool. \
                     Choose the built-in Claude or API adapter if available and suitable. Otherwise, stop and ask whoever can grant access. \
                     --allow-mcp (MCP: allow_mcp: true) requires explicit authority and does not isolate MCP.{extra}"
                );
                let mut f = Failure::new(FailureClass::InvalidRequest, message, "supervisor");
                f.native_code = Some("mcp_isolation_unverified".into());
                return Err(f);
            }
            Ok(())
        })?;
        checks.check("context_budget", || {
            if let Some(b) = req.context_budget {
                if b.max_input_tokens == 0 {
                    return Err(Failure::new(FailureClass::InvalidRequest, "context max_input_tokens must be positive", "supervisor"));
                }
                if guarded(|| harness.context_enforcement(req)).map_err(|m| adapter_panic(&manifest.id, &m))? != Some(b.enforcement) {
                    return Err(Failure::new(FailureClass::Unsupported, "context control supports only codex --mailbox reactive_interrupt; request_gate and refuse_new_turn are not verified native admission guarantees. Select reactive_interrupt explicitly or omit context_budget", "supervisor"));
                }
            }
            Ok(())
        })?;
        checks.check("timeouts", || {
            for (name, v) in [("timeout_secs", req.timeout_secs), ("first_event_timeout_secs", req.first_event_timeout_secs), ("idle_timeout_secs", req.idle_timeout_secs)] {
                if v == Some(0) { return Err(Failure::new(FailureClass::InvalidRequest,
                    format!("{name} must be at least 1 (0 would kill the harness at once); omit it for no limit"), "supervisor")); }
            }
            Ok(())
        })?;
        checks.check("depth", || {
            supervisor::launch_depth(&supervisor::process_env())
                .map_err(|m| Failure::new(FailureClass::InvalidRequest, m, "supervisor"))
        })?;
        let binary_result = checks.check("binary", || {
            let binary = supervisor::resolve_binary(&manifest);
            binary_found = Some(binary.is_ok());
            binary.map_err(|m| Failure::new(FailureClass::HarnessMissing, m, "supervisor"))
        });
        let binary = binary_result
            .as_ref()
            .cloned()
            .unwrap_or_else(|_| PathBuf::from(&manifest.default_binary));
        let ctx = LaunchContext {
            binary: binary.clone(),
            run_dir: run_dir.to_path_buf(),
        };
        let mut spec = checks.check("command", || {
            guarded(|| {
                if req.mailbox || harness.run_transport() == RunTransport::Duplex {
                    harness.held_command(req, &ctx)
                } else {
                    harness.command(req, &ctx)
                }
            })
            .map_err(|m| adapter_panic(&manifest.id, &m))?
            .map_err(adapter_error)
        })?;
        let command_scrub = checks.check("command_redaction", || {
            Scrubber::for_harness(req, harness, Some(&spec)).map_err(|error| {
                Failure::new(
                    FailureClass::InvalidRequest,
                    error.to_string(),
                    "supervisor",
                )
            })
        })?;
        // Keep declared config credentials as well as run-specific command inputs.
        scrub.extend(command_scrub);
        let cenv = child_env(&manifest, req, &spec, run_id);
        scrub.add_env_values(&manifest.billing_sensitive_env, cenv.env.iter());
        environment.set = req
            .route
            .iter()
            .flat_map(|r| r.env_set.keys())
            .chain(spec.env_set.keys())
            .chain(req.env.keys())
            .cloned()
            .collect();
        environment
            .set
            .extend(["RHAND_RUN_ID".into(), "RHAND_DEPTH".into()]);
        if cenv.env.contains_key("RHAND_PARENT_RUN_ID") {
            environment.set.push("RHAND_PARENT_RUN_ID".into());
        }
        environment.set.sort();
        environment.set.dedup();
        route_unset_applied = cenv.unset_applied.clone();
        environment.unset = cenv.unset_applied.clone();
        environment.unset.extend(
            supervisor::process_env()
                .into_keys()
                .filter(|k| !cenv.env.contains_key(k)),
        );
        environment.unset.sort();
        environment.unset.dedup();
        environment.billing_conflicts = cenv.conflicts.clone();
        let mut host_tags = crate::host::run_tags(harness, req);
        // Capture pure translation even when a later host or billing check refuses it.
        command = Some(CommandPreview {
            program: spec.program.clone(),
            args: spec.args.clone(),
        });
        checks.check("host", || {
            if let Some(hosted) = crate::host::check_run(harness, req, &spec, &cenv.env)? {
                host_tags = hosted.tags;
                guarded(|| harness.apply_prepend(&mut spec.args, hosted.prepend))
                    .map_err(|m| adapter_panic(&manifest.id, &m))?
                    .map_err(adapter_error)?;
                warnings.extend(hosted.warnings);
            }
            Ok(())
        })?;
        command = Some(CommandPreview {
            program: spec.program.clone(),
            args: spec.args.clone(),
        });
        checks.check("session_identity", || {
            guarded(|| crate::session_lock::validate_resume(harness, req, &spec, &cenv.env))
                .map_err(|m| adapter_panic(&manifest.id, &m))?
        })?;
        checks.check("adapter_preflight", || {
            let report = guarded(|| harness.preflight_report(req))
                .map_err(|m| adapter_panic(&manifest.id, &m))?;
            route.evidence = report.billing_evidence;
            from_evidence = report.billing;
            match report.failure {
                Some(failure) => Err(failure),
                None => Ok(()),
            }
        })?;
        checks.check("billing", || {
            if let Some(msg) = supervisor::billing_refusal(req, &cenv.conflicts) {
                return Err(Failure::new(FailureClass::BillingMismatch, msg, "supervisor"));
            }
            if let Some(want) = req.require_billing {
                let declared = req.route.as_ref().is_some_and(|r| crate::billing::agrees(want, r.billing));
                if !declared && manifest.capabilities.billing_evidence != Support::Supported {
                    let w = billing_name(want);
                    return Err(Failure::new(FailureClass::BillingMismatch, format!(
                        "require_billing={w} refused to launch: harness '{}' reports no billing evidence and no route declaring {w} was given, so rhand could not establish who pays. Use a route that declares {w} (rhand list routes; e.g. --route claude-subscription) or drop --require-billing.", manifest.id), "supervisor"));
                }
            }
            Ok(())
        })?;
        checks.check("strict_model", || {
            match supervisor::strict_model_refusal(req, manifest.capabilities.served_model) {
                Some(msg) => Err(Failure::new(
                    FailureClass::InvalidRequest,
                    msg,
                    "supervisor",
                )),
                None => Ok(()),
            }
        })?;
        checks.check("billing_guard", || {
            if !cenv.conflicts.is_empty() {
                let names = cenv.conflicts.join(", ");
                if std::env::var("RHAND_BILLING_GUARD").is_ok_and(|v| v.trim().eq_ignore_ascii_case("strict")) {
                    return Err(Failure::new(FailureClass::InvalidRequest, format!(
                        "RHAND_BILLING_GUARD=strict refused to launch: billing-sensitive env present: {names}. The harness could bill a metered API key instead of your subscription. Unset {names}, use --route <subscription route> (its env_unset strips them), or declare an api route that sets them explicitly."), "supervisor"));
                }
                warnings.push(format!("billing-sensitive env present: {names}; this run may bill a metered API key instead of your subscription. Use --route <subscription route> to strip it or declare an api route."));
            }
            Ok(())
        })?;
        if binary_result.is_ok() {
            let verified = checks.check("sandbox", || {
                if req.disable_sandbox && manifest.id != "muse" {
                    return Err(Failure::new(
                        FailureClass::Unsupported,
                        "disable_sandbox is supported only by Muse",
                        "supervisor",
                    ));
                }
                // Probe the pinned command, not a launcher that could select a new version.
                let probe_ctx = LaunchContext {
                    binary: spec.program.clone(),
                    run_dir: ctx.run_dir.clone(),
                };
                let probe = guarded(|| harness.sandbox_probe(req, &probe_ctx))
                    .map_err(|m| adapter_panic(&manifest.id, &m))?
                    .map_err(adapter_error)?;
                if let Some(probe) = probe {
                    if manifest.id == "muse" {
                        crate::sandbox::check_muse(&probe, &cenv.env, false)?;
                    } else {
                        crate::sandbox::check(&probe, &cenv.env, false)?;
                    }
                    Ok(probe.verifies_sandbox)
                } else {
                    Ok(false)
                }
            })?;
            if !verified {
                checks
                    .0
                    .iter_mut()
                    .find(|c| c.name == "sandbox")
                    .unwrap()
                    .status = CheckStatus::Unverified;
            }
        }
        binary_result?;
        Ok(Launch {
            binary: spec.program.clone(),
            spec,
            cenv,
            host_tags,
        })
    })();
    // Keep later preview diagnostics without changing main's missing-binary launch precedence.
    let launch = if let Some(failure) = checks
        .0
        .iter()
        .find(|check| check.name == "binary")
        .and_then(|check| check.failure.clone())
    {
        Err(failure)
    } else {
        launch
    };
    if let Some(command) = &mut command {
        command.program = PathBuf::from(scrub.str(&command.program.to_string_lossy()));
        command
            .args
            .iter_mut()
            .for_each(|s| *s = redact_secrets(&scrub.str(s)));
    }
    for check in &mut checks.0 {
        if let Some(f) = &mut check.failure {
            f.message = redact_secrets(&scrub.str(&f.message));
        }
    }
    if launch.is_ok() && req.perms != Perms::ReadOnly && !req.allow_mcp {
        warnings.push(MCP_CHECK_NOTE.into());
    }
    warnings
        .iter_mut()
        .for_each(|s| *s = redact_secrets(&scrub.str(s)));
    route.conflicts = environment.billing_conflicts.clone();
    route.env_unset_applied = route_unset_applied;
    let verdict = crate::billing::settle_billing(
        &manifest.id,
        route.name.as_deref(),
        route.declared_billing,
        route.evidence.as_deref(),
        from_evidence,
    );
    route.effective_billing = verdict.effective;
    route.billing_basis = verdict.basis.into();
    route.billing_note = verdict.note;
    let route = RoutePreview {
        info: route,
        env_files: route_spec.map(|s| s.env_files.clone()).unwrap_or_default(),
        models: route_spec.and_then(|s| s.models.clone()),
        expires_at: route_spec.and_then(|s| s.expires_at.clone()),
    };
    let plan = LaunchPlan {
        request: scrub.request(req),
        provenance: req
            .provenance
            .iter()
            .map(|(k, v)| (k.clone(), scrub.str(v)))
            .collect(),
        command,
        binary_found,
        admission: if launch.is_ok() {
            CheckStatus::Allowed
        } else {
            CheckStatus::Refused
        },
        checks: checks.0,
        invocation: invocation(req, &scrub),
        environment,
        route,
        capabilities: manifest.capabilities,
        warnings,
    };
    Ok(Admission {
        plan: plan.redacted(&scrub)?,
        launch,
        scrub,
        from_evidence,
    })
}
