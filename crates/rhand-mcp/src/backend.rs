//! The seam between the MCP protocol layer and rhand. `AppBackend` is the real
//! implementation over `rhand_runtime::App`; tests fake the trait.

use crate::mail::{self, Authority, SendSpec};
use rhand_config::Overrides;
use rhand_core::{Invoker, Perms, RhandError, RunRequest, RunResult};
use rhand_runtime::feedback::{self, Submission};
use rhand_runtime::resume_policy::RolePolicy;
use rhand_runtime::{App, CancelOutcome, RunHandle, RunState, WaitOutcome};
use serde_json::{json, Value};
use std::time::Duration;

const MAIL_ENVELOPE_UNAVAILABLE: &str =
    "mail_envelope is unavailable on this backend; omit it to deliver raw mailbox text";

/// Everything the tools need from rhand. Futures are deliberately not `Send`:
/// the server runs on a `LocalSet`, so no bound is imposed on the runtime.
#[allow(async_fn_in_trait)]
pub trait Backend {
    /// Runtime-owned value redaction for launch reports, including pre-launch refusals.
    fn scrubber(&self, req: &RunRequest) -> Result<rhand_runtime::redact::Scrubber, RhandError> {
        Ok(rhand_runtime::redact::Scrubber::from_request(req))
    }
    /// Highest perms an MCP caller may request (checked after preset resolution).
    fn max_perms(&self) -> Perms {
        Perms::WorkspaceWrite
    }
    /// Overrides -> concrete request (config resolution; fails loud on unknown names).
    fn resolve(&self, ov: &Overrides) -> Result<RunRequest, RhandError>;
    /// `resolve` plus the non-fatal config warnings (the CLI prints these to stderr; MCP
    /// returns them in `warnings`).
    fn resolve_with_warnings(
        &self,
        ov: &Overrides,
    ) -> Result<(RunRequest, Vec<String>), RhandError> {
        Ok((self.resolve(ov)?, Vec::new()))
    }
    fn resolve_with_role(
        &self,
        ov: &Overrides,
    ) -> Result<(RunRequest, Vec<String>, RolePolicy), RhandError> {
        let (req, warnings) = self.resolve_with_warnings(ov)?;
        Ok((req, warnings, RolePolicy::default()))
    }
    /// Backends that inspect native state must call the gate before that inspection.
    fn resolve_with_launch_authority(
        &self,
        ov: &Overrides,
        authorize: impl FnOnce(&mut RunRequest) -> Result<Option<String>, RhandError>,
    ) -> Result<(RunRequest, Vec<String>, RolePolicy), RhandError> {
        let (mut req, mut warnings, role_policy) = self.resolve_with_role(ov)?;
        warnings.extend(authorize(&mut req)?);
        Ok((req, warnings, role_policy))
    }
    /// Add native role continuity only after the server has enforced launch authority.
    fn recover_native_role(
        &self,
        _req: &mut RunRequest,
        _role_policy: &mut RolePolicy,
    ) -> Result<(), RhandError> {
        Ok(())
    }
    /// Non-mutating admission preview. Older/custom backends may omit this capability.
    fn prepare(
        &self,
        _req: &RunRequest,
    ) -> Result<Option<rhand_runtime::admission::LaunchPlan>, RhandError> {
        Ok(None)
    }
    /// Create the run and detach in inherited custody; returns after supervisor readiness.
    fn start(&self, req: RunRequest) -> Result<RunHandle, RhandError>;
    /// Launch with the mailbox's opt-in sender envelope.
    fn start_with_mail_envelope(&self, _req: RunRequest) -> Result<RunHandle, RhandError> {
        Err(RhandError::Unsupported(MAIL_ENVELOPE_UNAVAILABLE.into()))
    }
    fn start_with_role(
        &self,
        req: RunRequest,
        mail_envelope: bool,
        _role_policy: RolePolicy,
    ) -> Result<RunHandle, RhandError> {
        if mail_envelope {
            self.start_with_mail_envelope(req)
        } else {
            self.start(req)
        }
    }
    /// A backend that implements envelope launch also enables its admission check here.
    fn check_mail_envelope(&self) -> Result<(), RhandError> {
        Err(RhandError::Unsupported(MAIL_ENVELOPE_UNAVAILABLE.into()))
    }
    fn status(&self, run_id: &str) -> Result<RunState, RhandError>;
    fn adopt(
        &self,
        _run_id: &str,
        _reason: Option<&str>,
    ) -> Result<rhand_runtime::store::AdoptionClaim, RhandError> {
        Err(RhandError::Unsupported(
            "rhand_adopt is not available on this backend".into(),
        ))
    }
    async fn wait(
        &self,
        run_id: &str,
        timeout: Option<Duration>,
    ) -> Result<WaitOutcome, RhandError>;
    /// Local event observation; no native harness or run record is created.
    async fn wait_event(
        &self,
        _condition: rhand_runtime::WaitCondition,
        _timeout: Duration,
    ) -> Result<rhand_runtime::WaitEvent, RhandError> {
        Err(RhandError::Unsupported(
            "event wait is not available on this backend".into(),
        ))
    }
    fn cancel(&self, run_id: &str) -> Result<CancelOutcome, RhandError>;
    /// `Ok(None)` = run exists but has not settled.
    fn result(&self, run_id: &str) -> Result<Option<RunResult>, RhandError>;
    /// Discovery listing. `what` is one of `LIST_KINDS`.
    fn list(&self, what: &str, limit: usize) -> Result<Value, RhandError>;
    /// A run's events with seq > after_seq: {run_id, events, last_seq, settled, skipped_lines}.
    fn logs(&self, _run_id: &str, _after_seq: Option<u64>) -> Result<Value, RhandError> {
        Err(RhandError::Unsupported(
            "rhand_logs is not available on this backend".into(),
        ))
    }
    /// Mailbox: refuse a request whose harness cannot hold its input open. Called before any
    /// run record exists.
    fn check_mailbox(&self, _req: &RunRequest) -> Result<(), RhandError> {
        Ok(())
    }
    /// `rhand_send`: put a message in a run's mailbox; with `wait`, block (never cancelling)
    /// until it is terminal or the time passes. `authority` is the MCP target-authority check.
    async fn send_mail(
        &self,
        _run_id: &str,
        _spec: &SendSpec,
        _wait: Option<Duration>,
        _authority: Authority<'_>,
    ) -> Result<Value, RhandError> {
        Err(RhandError::Unsupported(
            "rhand_send is not available on this backend".into(),
        ))
    }
    /// `rhand_inbox`.
    fn inbox(
        &self,
        _run_id: &str,
        _op: &InboxOp,
        _authority: Authority<'_>,
    ) -> Result<Value, RhandError> {
        Err(RhandError::Unsupported(
            "rhand_inbox is not available on this backend".into(),
        ))
    }
    /// Pending mail from a run to its caller (`rhand_wait{mail}`); none for a run without a mailbox.
    fn caller_mail(
        &self,
        _run_id: &str,
    ) -> Result<Vec<rhand_runtime::mailbox::Message>, RhandError> {
        Ok(Vec::new())
    }
    /// Native sessions: `list` (SessionRef rows, + run_id when rhand launched them) or `show` (Transcript).
    fn sessions(&self, _q: &SessionsQuery) -> Result<Value, RhandError> {
        Err(RhandError::Unsupported(
            "rhand_sessions is not available on this backend".into(),
        ))
    }
    fn feedback(&self, _spec: Submission<'_>, _invoker: Invoker) -> Result<Value, RhandError> {
        Err(RhandError::Unsupported(
            "rhand_feedback is not available on this backend".into(),
        ))
    }
    fn feedback_list(&self, _limit: usize) -> Result<Value, RhandError> {
        Err(RhandError::Unsupported(
            "rhand_feedback_list is not available on this backend".into(),
        ))
    }
}

/// What `rhand_inbox` does.
#[derive(Debug, Clone)]
pub enum InboxOp {
    /// Every message, both directions.
    List,
    /// Print and consume the mail addressed to the caller of the run.
    Take,
    /// Withdraw a pending message.
    Cancel(String),
    /// Turn a pending queued message into a steer (target-authority checked).
    Steer(String),
}

/// Parsed rhand_sessions arguments.
#[derive(Debug, Clone, Default)]
pub struct SessionsQuery {
    /// "list" | "show"
    pub action: String,
    pub harness: Option<String>,
    /// Native session id or unique prefix (show).
    pub id: Option<String>,
    pub limit: usize,
}

pub const LIST_KINDS: [&str; 6] = [
    "harnesses",
    "presets",
    "models",
    "routes",
    "personas",
    "runs",
];

pub struct AppBackend {
    pub app: App,
    /// The MCP permission ceiling (operator flag, else config; see `serve_stdio`).
    pub max_perms: Perms,
}

impl Backend for AppBackend {
    fn scrubber(&self, req: &RunRequest) -> Result<rhand_runtime::redact::Scrubber, RhandError> {
        let harness = self.app.registry.get(&req.harness)?;
        rhand_runtime::redact::Scrubber::for_config_request(req, harness.as_ref(), &self.app.config)
    }

    fn feedback(&self, spec: Submission<'_>, invoker: Invoker) -> Result<Value, RhandError> {
        let record = feedback::submit(
            &self.app.store,
            spec,
            concat!(
                "rhand ",
                env!("CARGO_PKG_VERSION"),
                " (",
                env!("RHAND_BUILD_COMMIT"),
                ")"
            ),
            invoker,
        )?;
        Ok(serde_json::to_value(record)?)
    }

    fn feedback_list(&self, limit: usize) -> Result<Value, RhandError> {
        Ok(serde_json::to_value(feedback::list(
            &feedback::path(&self.app.store),
            limit,
        )?)?)
    }

    fn max_perms(&self) -> Perms {
        self.max_perms
    }

    fn resolve(&self, ov: &Overrides) -> Result<RunRequest, RhandError> {
        Ok(self.resolve_with_warnings(ov)?.0)
    }

    fn resolve_with_warnings(
        &self,
        ov: &Overrides,
    ) -> Result<(RunRequest, Vec<String>), RhandError> {
        let (req, warnings, _) = self.resolve_with_role(ov)?;
        Ok((req, warnings))
    }

    fn resolve_with_role(
        &self,
        ov: &Overrides,
    ) -> Result<(RunRequest, Vec<String>, RolePolicy), RhandError> {
        crate::server::resolve_launch(self, ov)
    }

    fn resolve_with_launch_authority(
        &self,
        ov: &Overrides,
        authorize: impl FnOnce(&mut RunRequest) -> Result<Option<String>, RhandError>,
    ) -> Result<(RunRequest, Vec<String>, RolePolicy), RhandError> {
        if let Some(id) = &ov.resume_run {
            if self.app.resume_scope_limits(id)?.is_some() {
                return Err(RhandError::Unsupported("source run has independent custody; resume with `rhand run --resume-run ID --detach` to preserve it (MCP supports inherited custody only)".into()));
            }
        }
        let (r, role_policy) = self.app.resolve_with_launch_authority(ov, authorize)?;
        let req = &r.request;
        let harness = self.app.registry.get(&req.harness)?;
        if let Err(mut failure) = harness.validate_extra_args(req.perms, &req.extra_args) {
            let scrub = rhand_runtime::redact::Scrubber::from_request_metadata(req);
            failure.message = rhand_runtime::redact_secrets(&scrub.str(&failure.message));
            return Err(RhandError::Admission(Box::new(failure)));
        }
        Ok((r.request, r.warnings, role_policy))
    }

    fn recover_native_role(
        &self,
        req: &mut RunRequest,
        role_policy: &mut RolePolicy,
    ) -> Result<(), RhandError> {
        self.app.recover_native_role(req, role_policy)
    }

    fn prepare(
        &self,
        req: &RunRequest,
    ) -> Result<Option<rhand_runtime::admission::LaunchPlan>, RhandError> {
        Ok(Some(
            rhand_runtime::admission::prepare_resolved(&self.app.config, &self.app.registry, req)?
                .plan,
        ))
    }

    fn start(&self, req: RunRequest) -> Result<RunHandle, RhandError> {
        self.app.start_detached(req)
    }

    fn start_with_mail_envelope(&self, req: RunRequest) -> Result<RunHandle, RhandError> {
        self.app.start_detached_with_mail_envelope(req, None, true)
    }

    fn start_with_role(
        &self,
        req: RunRequest,
        mail_envelope: bool,
        role_policy: RolePolicy,
    ) -> Result<RunHandle, RhandError> {
        let advice = self.app.report_resume(&req, role_policy);
        self.app
            .start_detached_with_advice(req, None, mail_envelope, advice)
    }

    fn check_mail_envelope(&self) -> Result<(), RhandError> {
        Ok(())
    }

    fn status(&self, run_id: &str) -> Result<RunState, RhandError> {
        self.app.status(run_id)
    }

    fn adopt(
        &self,
        run_id: &str,
        reason: Option<&str>,
    ) -> Result<rhand_runtime::store::AdoptionClaim, RhandError> {
        self.app.adopt(run_id, reason)
    }

    async fn wait(
        &self,
        run_id: &str,
        timeout: Option<Duration>,
    ) -> Result<WaitOutcome, RhandError> {
        self.app.wait(run_id, timeout).await
    }

    async fn wait_event(
        &self,
        condition: rhand_runtime::WaitCondition,
        timeout: Duration,
    ) -> Result<rhand_runtime::WaitEvent, RhandError> {
        Ok(rhand_runtime::wait_event(condition, Some(timeout), std::future::pending()).await)
    }

    fn cancel(&self, run_id: &str) -> Result<CancelOutcome, RhandError> {
        self.app.cancel(run_id)
    }

    fn result(&self, run_id: &str) -> Result<Option<RunResult>, RhandError> {
        self.app.result(run_id)
    }

    fn check_mailbox(&self, req: &RunRequest) -> Result<(), RhandError> {
        mail::require_held_support(&self.app.registry, req)
    }

    async fn send_mail(
        &self,
        run_id: &str,
        spec: &SendSpec,
        wait: Option<Duration>,
        authority: Authority<'_>,
    ) -> Result<Value, RhandError> {
        let mut sent = mail::send(
            &self.app,
            run_id,
            spec,
            mail::sender_identity(),
            Some(authority),
        )?;
        let mut out_wait = None;
        if let Some(t) = wait {
            let owner = if run_id == mail::CALLER {
                mail::sender_identity().run_id.unwrap_or_default()
            } else {
                run_id.to_string()
            };
            let w = mail::wait_message(&self.app, &owner, &sent.message.id, Some(t)).await?;
            sent.message = w.message.clone();
            out_wait = Some(json!({
                "terminal": w.terminal,
                "note": w.note,
                "hint": if w.terminal { Value::Null } else { json!("Still in flight: the message was NOT withdrawn. Call rhand_inbox to see its state.") },
            }));
        }
        let mut v = mail::sent_json(&sent);
        if let (Value::Object(o), Some(w)) = (&mut v, out_wait) {
            o.insert("wait".into(), w);
        }
        Ok(v)
    }

    fn inbox(
        &self,
        run_id: &str,
        op: &InboxOp,
        authority: Authority<'_>,
    ) -> Result<Value, RhandError> {
        let listing = |l: mail::Listing| {
            json!({
                "run_id": l.run_id,
                "messages": l.messages,
                "warning": l.warning,
                "closed": l.close.is_some(),
                "close": l.close,
            })
        };
        Ok(match op {
            InboxOp::List => listing(mail::list(&self.app, run_id)?),
            InboxOp::Take => listing(mail::take(&self.app, run_id)?),
            InboxOp::Cancel(id) => {
                let m = mail::cancel(&self.app, run_id, id, mail::sender_identity())?;
                json!({"run_id": run_id, "message": m})
            }
            InboxOp::Steer(id) => {
                let (m, warnings) = mail::steer(
                    &self.app,
                    run_id,
                    id,
                    mail::sender_identity(),
                    Some(authority),
                )?;
                json!({"run_id": run_id, "message": m, "warnings": warnings})
            }
        })
    }

    fn caller_mail(
        &self,
        run_id: &str,
    ) -> Result<Vec<rhand_runtime::mailbox::Message>, RhandError> {
        let h = self.app.store.open(run_id)?;
        Ok(mail::unread_for_caller(&h)?)
    }

    fn logs(&self, run_id: &str, after_seq: Option<u64>) -> Result<Value, RhandError> {
        let h = self.app.store.open(run_id)?;
        // Settled check first: result.json is written last, so a read after a positive check sees every event.
        let settled = h.result()?.is_some();
        let (events, skipped) = h.events_counted(after_seq)?;
        let last_seq = events.iter().map(|e| e.seq).max().or(after_seq);
        Ok(json!({
            "run_id": h.run_id,
            "events": events,
            "last_seq": last_seq,
            "settled": settled,
            "skipped_lines": skipped,
            "hint": if settled { "Run settled: this is every event. Fetch the result with rhand_result." }
                    else { "Run still going: call rhand_logs again with after_seq = last_seq for new events." },
        }))
    }

    fn sessions(&self, q: &SessionsQuery) -> Result<Value, RhandError> {
        let harnesses: Vec<_> = match &q.harness {
            Some(id) => vec![self.app.registry.get(id)?],
            None => self.app.registry.all(),
        };
        let readers: Vec<_> = harnesses
            .iter()
            .filter_map(|h| h.sessions().map(|r| (h.id(), r)))
            .collect();
        if readers.is_empty() {
            return Err(RhandError::Unsupported(format!(
                "no session reader for {}",
                q.harness.as_deref().unwrap_or("any harness")
            )));
        }
        match q.action.as_str() {
            "list" => {
                let filter = rhand_core::SessionFilter {
                    cwd: None,
                    limit: q.limit,
                };
                let mut rows = Vec::new();
                let mut warnings = Vec::new();
                for (id, r) in &readers {
                    match r.list(&filter) {
                        Ok(v) => rows.extend(v),
                        Err(e) if q.harness.is_some() => return Err(e),
                        Err(e) => warnings.push(format!("{id} sessions unavailable: {e}")),
                    }
                }
                rows.sort_by(|a, b| {
                    let k =
                        |s: &rhand_core::SessionRef| s.updated_at.clone().or(s.started_at.clone());
                    k(b).cmp(&k(a))
                });
                if q.limit > 0 {
                    rows.truncate(q.limit);
                }
                let rows: Vec<Value> = rows
                    .iter()
                    .map(|s| {
                        let mut v = serde_json::to_value(s).unwrap_or(Value::Null);
                        if let (Value::Object(o), Some(run_id)) =
                            (&mut v, self.app.store.lookup_session(&s.native_session_id))
                        {
                            o.insert("run_id".into(), json!(run_id));
                        }
                        v
                    })
                    .collect();
                Ok(json!({"sessions": rows, "warnings": warnings}))
            }
            "show" => {
                let Some(id) = q.id.as_deref() else {
                    return Err(RhandError::Config(
                        "action=show requires 'id' (a native session id or unique prefix)".into(),
                    ));
                };
                let mut hits = Vec::new();
                for (_, r) in &readers {
                    if let Some(s) = r.find(id)? {
                        hits.push((r, s));
                    }
                }
                let (r, s) = match hits.len() {
                    0 => return Err(RhandError::NotFound(format!("no session matches '{id}'. List candidates with action=list."))),
                    1 => hits.pop().expect("one hit"),
                    _ => {
                        return Err(RhandError::Config(format!(
                            "'{id}' matches sessions in several harnesses; pass 'harness' or a longer id"
                        )))
                    }
                };
                let mut t = r.read(&s)?;
                let before = t.events.len();
                t.events
                    .retain(|e| !matches!(e.kind, rhand_core::EventKind::Unknown { .. }));
                let hidden = before - t.events.len();
                let mut v = serde_json::to_value(&t)?;
                v["unknown_hidden"] = json!(hidden);
                v["run_id"] = json!(self.app.store.lookup_session(&t.session.native_session_id));
                Ok(v)
            }
            other => Err(RhandError::Config(format!(
                "unknown action '{other}'. Use list or show."
            ))),
        }
    }

    fn list(&self, what: &str, limit: usize) -> Result<Value, RhandError> {
        let cfg = &self.app.config;
        Ok(match what {
            "harnesses" => serde_json::to_value(
                self.app
                    .registry
                    .all()
                    .iter()
                    .map(|h| h.manifest())
                    .collect::<Vec<_>>(),
            )?,
            "presets" => serde_json::to_value(rhand_runtime::redact::redacted_presets(cfg)?)?,
            "models" => serde_json::to_value(&cfg.models)?,
            // Routes carry secrets-bearing env: expose env KEYS and env_files paths only, never values.
            "routes" => Value::Object(
                cfg.routes
                    .iter()
                    .map(|(name, r)| {
                        let mut entry = json!({
                            "description": r.description,
                            "harness": r.harness,
                            "billing": r.billing,
                            "env_keys": r.env.keys().collect::<Vec<_>>(),
                            "env_unset": r.env_unset,
                        });
                        if let Some(obj) = entry.as_object_mut() {
                            if !r.env_files.is_empty() {
                                obj.insert("env_files".into(), json!(r.env_files));
                            }
                            if let Some(models) = &r.models {
                                obj.insert("models".into(), json!(models));
                            }
                            if let Some(expires_at) = &r.expires_at {
                                obj.insert("expires_at".into(), json!(expires_at));
                            }
                        }
                        (name.clone(), entry)
                    })
                    .collect(),
            ),
            "personas" => Value::Array(
                cfg.list_personas()
                    .into_iter()
                    .map(|(name, path)| json!({"name": name, "path": path}))
                    .collect(),
            ),
            "runs" => serde_json::to_value(self.app.runs(limit)?)?,
            other => {
                return Err(RhandError::Config(format!(
                    "unknown list kind '{other}'. Use one of: {}",
                    LIST_KINDS.join(", ")
                )))
            }
        })
    }
}
