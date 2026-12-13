//! `rhand run` (single, streamed, detached, fan-out) and `rhand describe`.

use crate::cli::{DescribeArgs, LaunchArgs, RunArgs, TargetArgs};
use crate::context;
use crate::exit::{self, CliError, CliResult};
use crate::render;
use rhand_config::Overrides;
use rhand_core::{RhandError, RunRequest, RunResult, Status};
use rhand_runtime::resume_policy::ResumeAdvice;
use rhand_runtime::supervisor::RunCreatedSink;
use rhand_runtime::{App, ExecOptions};
use serde_json::{json, Value};
use std::io::{IsTerminal, Read};
use std::path::PathBuf;
use std::sync::Arc;

/// Prompt source rules: an explicit argument wins; `-` means stdin; absent means
/// stdin when it is not a TTY. `read_stdin` is injected for tests.
pub fn resolve_prompt(
    invocation: &str,
    arg: Option<&str>,
    stdin_is_tty: bool,
    read_stdin: impl FnOnce() -> std::io::Result<String>,
) -> CliResult<String> {
    match arg {
        Some("-") => {}
        Some(p) => return non_empty(p.to_string()),
        None if stdin_is_tty => {
            return Err(CliError::usage(format!(
                "no prompt given. Pass it as an argument ({invocation} \"...\"), or pipe it on stdin (echo ... | {invocation} -).",
            )))
        }
        None => {}
    }
    let s = read_stdin()
        .map_err(|e| CliError::usage(format!("could not read the prompt from stdin: {e}")))?;
    non_empty(s)
}

fn non_empty(p: String) -> CliResult<String> {
    if p.trim().is_empty() {
        Err(CliError::usage(
            "the prompt is empty. Pass a non-empty prompt argument or pipe one on stdin.",
        ))
    } else {
        Ok(p)
    }
}

pub(super) fn read_all_stdin() -> std::io::Result<String> {
    let mut s = String::new();
    std::io::stdin().read_to_string(&mut s)?;
    Ok(s)
}

pub fn read_schema(path: &PathBuf) -> CliResult<Value> {
    let text = std::fs::read_to_string(path).map_err(|e| {
        CliError::usage(format!(
            "--schema {}: cannot read file: {e}",
            path.display()
        ))
    })?;
    let v: Value = serde_json::from_str(&text).map_err(|e| {
        CliError::usage(format!(
            "--schema {}: not valid JSON ({e}). Pass a JSON Schema document.",
            path.display()
        ))
    })?;
    if !v.is_object() {
        return Err(CliError::usage(format!(
            "--schema {}: a JSON Schema must be a JSON object (e.g. {{\"type\":\"object\",...}}).",
            path.display()
        )));
    }
    Ok(v)
}

/// Caller intent for one target (`preset` is one of the -c values, or none).
pub fn overrides(t: &TargetArgs, prompt: String, preset: Option<String>) -> CliResult<Overrides> {
    if let Some(role) = &t.role {
        for (_, tag) in t.tags.iter().filter(|(key, _)| key == "role") {
            if tag != role {
                return Err(CliError::usage(format!(
                    "--tag role={tag} conflicts with --role {role}; remove the tag or use role={role}"
                )));
            }
        }
    }
    Ok(Overrides {
        agent_only: true,
        call: None,
        on_settle: t.on_settle.clone(),
        use_settle_default: true,
        disable_sandbox: t.disable_sandbox.then_some(true),
        context_budget: t
            .context_max_input
            .map(|max_input_tokens| rhand_core::ContextBudget {
                max_input_tokens,
                enforcement: match t.context_enforcement.as_deref() {
                    Some("reactive_interrupt") => rhand_core::ContextEnforcement::ReactiveInterrupt,
                    Some("refuse_new_turn") => rhand_core::ContextEnforcement::RefuseNewTurn,
                    _ => rhand_core::ContextEnforcement::RequestGate,
                },
            }),
        prompt,
        preset,
        role: t.role.clone(),
        harness: t.harness.clone(),
        model: t.model.clone(),
        effort: t.effort.clone(),
        perms: t.perms,
        allow_mcp: t.allow_mcp,
        allow_mcp_override: if t.no_allow_mcp {
            Some(false)
        } else {
            t.allow_mcp.then_some(true)
        },
        allow_web: t.allow_web,
        allow_web_override: if t.no_allow_web {
            Some(false)
        } else {
            t.allow_web.then_some(true)
        },
        route: t.route.clone(),
        persona: t.persona.clone(),
        timeout_secs: t.timeout,
        no_timeout: t.no_timeout,
        require_billing: t.require_billing,
        strict_model: t.strict_model,
        strict_model_override: if t.no_strict_model {
            Some(false)
        } else {
            t.strict_model.then_some(true)
        },
        first_event_timeout_secs: t.first_event_timeout,
        idle_timeout_secs: t.idle_timeout,
        cwd: t.cwd.clone(),
        output_schema: t.schema.as_ref().map(read_schema).transpose()?,
        resume: t.resume.clone(),
        resume_run: t.resume_run.clone(),
        extra_args: t.extra_args.clone(),
        env: t.env.iter().cloned().collect(),
        tags: t.tags.iter().cloned().collect(),
        // Set by `run` / `describe` from their own --mailbox flag.
        mailbox: false,
        mailbox_override: None,
    })
}

fn targets(t: &TargetArgs) -> Vec<Option<String>> {
    if t.presets.is_empty() {
        vec![None]
    } else {
        t.presets.iter().cloned().map(Some).collect()
    }
}

/// Resolve every target before launching any, so a bad preset fails the whole call up front.
fn resolve_all(
    app: &App,
    t: &TargetArgs,
    prompt: &str,
    mailbox: bool,
    no_mailbox: bool,
) -> CliResult<Vec<(rhand_runtime::admission::Preparation, Overrides)>> {
    if t.resume_run.is_some() && t.presets.len() > 1 {
        return Err(CliError::usage(
            "--resume-run selects one session; choose one preset instead of fan-out",
        ));
    }
    targets(t)
        .into_iter()
        .map(|p| {
            let mut ov = overrides(t, prompt.to_string(), p)?;
            ov.mailbox = mailbox;
            ov.mailbox_override = if no_mailbox {
                Some(false)
            } else if mailbox {
                Some(true)
            } else {
                None
            };
            let prepared = app.prepare_invocation(&ov)?;
            Ok((prepared, ov))
        })
        .collect()
}

fn scope_limits(
    app: &App,
    args: &LaunchArgs,
    target: &TargetArgs,
) -> CliResult<Option<rhand_runtime::scope::ScopeLimits>> {
    if args.own_scope && (args.scope_memory_mib.is_none() || args.scope_swap_mib.is_none()) {
        return Err(CliError::usage("--own-scope requires --scope-memory-mib and --scope-swap-mib (for example --scope-memory-mib 8192 --scope-swap-mib 1024)"));
    }
    let scope_limits = if args.own_scope {
        Some(rhand_runtime::scope::ScopeLimits {
            memory_max_bytes: args.scope_memory_mib.expect("checked above") * 1024 * 1024,
            memory_swap_max_bytes: args.scope_swap_mib.expect("checked above") * 1024 * 1024,
        })
    } else {
        target
            .resume_run
            .as_deref()
            .map(|id| app.resume_scope_limits(id))
            .transpose()?
            .flatten()
    };
    if scope_limits.is_some() && !args.detach {
        return Err(CliError::usage("the source run has independent custody; pass --detach to preserve its memory/swap scope"));
    }
    Ok(scope_limits)
}

pub(super) fn detach_preview(independent: bool) -> Value {
    eprintln!("rhand: Preview only. Supervisor readiness and custody are unverified.");
    json!({"custody": if independent { "independent" } else { "inherited" }, "readiness_verified":false})
}

pub async fn run(args: RunArgs) -> CliResult {
    let prompt = resolve_prompt(
        "rhand run",
        args.target.prompt.as_deref(),
        std::io::stdin().is_terminal(),
        read_all_stdin,
    )?;
    let app = context::app()?;
    let scope_limits = scope_limits(&app, &args.launch, &args.target)?;
    let reqs: Vec<_> =
        resolve_all(&app, &args.target, &prompt, args.launch.mailbox, args.launch.no_mailbox)?
            .into_iter()
            .map(|(prepared, ov)| {
                let preview = prepared.plan.request;
                let custody = scope_limits.map(|limits| {
                    let source = if args.launch.own_scope {
                        "cli".into()
                    } else {
                        format!(
                            "run:{}",
                            args.target.resume_run.as_deref().expect("resumed scope")
                        )
                    };
                    format!(
                        " | custody=independent({source}) memory={}B swap={}B",
                        limits.memory_max_bytes, limits.memory_swap_max_bytes
                    )
                });
                let mut warnings = prepared.plan.warnings;
                if args.launch.detach && prepared.plan.admission == rhand_runtime::admission::CheckStatus::Refused {
                    warnings.insert(0,"Preview refused. Check the settled result.".into());
                }
                let default_timeout = args.launch.detach
                    && preview.timeout_secs == Some(3600)
                    && preview.provenance.get("timeout_secs").is_some_and(|source| source == "defaults");
                let announce: RunCreatedSink = Arc::new(move |handle| {
                    let ack = rhand_runtime::launch_ack::launch_ack(
                        &handle.run_id, &preview, &ov, &warnings,
                    );
                    let stop = format!(" | stop: rhand cancel {}", handle.run_id);
                    let mut ack = ack.strip_suffix(&stop).expect("launch acknowledgment stop suffix").to_owned();
                    if let Some(custody) = &custody {
                        ack.push_str(custody);
                    }
                    if default_timeout {
                        ack.push_str(" | warn: default 3600 s wall-clock applies; pass --no-timeout or --timeout for long legs");
                    }
                    ack.push_str(&stop);
                    eprintln!("{ack}");
                });
                (prepared.request, announce, prepared.role_policy)
            })
            .collect();

    for (req, _, _) in &reqs {
        if req.mailbox {
            rhand_mcp::mail::require_held_support(&app.registry, req)?;
        }
    }

    if reqs.len() > 1 && args.stream {
        return Err(CliError::usage(
            "--stream cannot interleave several runs. Fan out with --detach, then `rhand logs --follow <id>` each run.",
        ));
    }
    let reqs: Vec<_> = reqs
        .into_iter()
        .map(|(req, announce, policy)| {
            let advice = app
                .report_resume(&req, policy)
                .with_override(args.resume_over_ceiling);
            advice.check_launch(&req)?;
            Ok((req, announce, advice))
        })
        .collect::<Result<_, RhandError>>()?;
    if reqs.len() > 1 {
        return if args.launch.detach {
            fanout_detached(&app, reqs, scope_limits, args.launch.mail_envelope)
        } else {
            fanout(
                &app,
                reqs,
                args.json,
                args.max_parallel as usize,
                args.launch.mail_envelope,
            )
            .await
        };
    }
    let (req, announce, advice) = reqs.into_iter().next().expect("one target");

    if args.launch.detach {
        let resume_policy = req.resume_policy.clone();
        let h =
            app.start_detached_with_advice(req, scope_limits, args.launch.mail_envelope, advice)?;
        announce(&h);
        if args.json {
            let mut accepted = json!({"run_id": h.run_id, "run_dir": h.dir});
            if let Some(policy) = resume_policy {
                accepted["resume_policy"] = serde_json::to_value(policy)?;
            }
            render::print_line(&accepted)?;
        } else {
            println!("{}", h.run_id);
        }
        return Ok(exit::SUCCEEDED);
    }

    // One foreground run owns this process, so it may become the subreaper and sweep escaped
    // (setsid) descendants after a kill. Never for fan-out (sibling runs share the process) or MCP.
    let mut opts = ExecOptions {
        on_created: Some(announce),
        handle_signals: true,
        reap_descendants: true,
        ..Default::default()
    };
    if args.stream {
        opts.on_event = Some(Arc::new(|e| {
            // A closed stdout (consumer went away) must not kill the run; it is persisted regardless.
            let _ = render::print_line(e);
        }));
    }
    let result = app
        .run_with_advice(req, opts, args.launch.mail_envelope, advice)
        .await?;
    if args.stream || args.json {
        render::print_line(&render::ResultOut::new(&result))?;
    } else {
        print_text(&app, &result)?;
    }
    Ok(exit::for_status(result.status))
}

/// stdout: exactly the final text (or structured output). stderr: warnings, the failure line and
/// its hint, then the one-line footer.
pub(super) fn print_text(app: &App, r: &RunResult) -> std::io::Result<()> {
    use std::io::Write;
    {
        let mut out = std::io::stdout().lock();
        if let Some(text) = &r.final_text {
            out.write_all(text.as_bytes())?;
            if !text.ends_with('\n') {
                writeln!(out)?;
            }
        } else if let Some(v) = &r.structured_output {
            writeln!(out, "{v}")?;
        }
        out.flush()?;
    }
    for w in &r.warnings {
        // Admission already printed this line before launch.
        if !w.starts_with("rhand: context ceiling |") {
            eprintln!("rhand: warning: {w}");
        }
    }
    if r.status != Status::Succeeded {
        eprintln!("{}", render::failure_line(r));
        if let Some(h) = rhand_mcp::failure_hint(r) {
            eprintln!("rhand: hint: {h}");
        }
    }
    eprintln!("{}", render::settled_footer(app, r));
    Ok(())
}

/// One fan-out slot: a RunResult (same key order as single runs) or why the run never executed.
#[derive(serde::Serialize)]
#[serde(untagged)]
enum Slot<'a> {
    Ran(render::ResultOut<'a>),
    NotRun {
        preset: Option<String>,
        error: String,
    },
}

/// Gap between fan-out launches, so N harnesses do not all hit login/config files in the same instant.
const FANOUT_STAGGER: std::time::Duration = std::time::Duration::from_millis(150);

async fn fanout(
    app: &App,
    reqs: Vec<(RunRequest, RunCreatedSink, ResumeAdvice)>,
    as_json: bool,
    max_parallel: usize,
    mail_envelope: bool,
) -> CliResult {
    let gate = Arc::new(tokio::sync::Semaphore::new(max_parallel.max(1)));
    let mut handles = Vec::new();
    for (i, (req, announce, advice)) in reqs.into_iter().enumerate() {
        if i > 0 {
            tokio::time::sleep(FANOUT_STAGGER).await;
        }
        let permit = gate
            .clone()
            .acquire_owned()
            .await
            .expect("semaphore never closed");
        let app = app.clone();
        let preset = req.preset.clone();
        let task = tokio::spawn(async move {
            let _permit = permit;
            app.run_with_advice(
                req,
                ExecOptions {
                    on_created: Some(announce),
                    handle_signals: true,
                    ..Default::default()
                },
                mail_envelope,
                advice,
            )
            .await
        });
        handles.push((preset, task));
    }
    let mut results: Vec<Result<RunResult, (Option<String>, String)>> = Vec::new();
    for (preset, task) in handles {
        results.push(match task.await {
            Ok(Ok(r)) => Ok(r),
            // Not a RunResult: the run could not be executed at all. Keep the slot, say why.
            Ok(Err(e)) => Err((preset, exit::teach(&e.to_string()))),
            Err(e) => Err((preset, format!("run task panicked: {e}"))),
        });
    }
    let all_ok = results
        .iter()
        .all(|r| r.as_ref().is_ok_and(|r| r.status == Status::Succeeded));
    if as_json {
        let slots: Vec<Slot> = results
            .iter()
            .map(|r| match r {
                Ok(r) => Slot::Ran(render::ResultOut::new(r)),
                Err((preset, error)) => Slot::NotRun {
                    preset: preset.clone(),
                    error: error.clone(),
                },
            })
            .collect();
        render::print_line(&slots)?;
    } else {
        for (i, r) in results.iter().enumerate() {
            if i > 0 {
                println!();
            }
            match r {
                Ok(r) => {
                    println!("{}", render::block_header(r));
                    print_text(app, r)?;
                }
                Err((preset, error)) => {
                    println!("== {} not run ==", preset.as_deref().unwrap_or("-"));
                    eprintln!("rhand: {error}");
                }
            }
        }
    }
    Ok(if all_ok {
        exit::SUCCEEDED
    } else {
        exit::FAILED
    })
}

fn fanout_detached(
    app: &App,
    reqs: Vec<(RunRequest, RunCreatedSink, ResumeAdvice)>,
    scope_limits: Option<rhand_runtime::scope::ScopeLimits>,
    mail_envelope: bool,
) -> CliResult {
    let mut out = Vec::new();
    for (req, announce, advice) in reqs {
        let preset = req.preset.clone();
        let h = app.start_detached_with_advice(req, scope_limits, mail_envelope, advice)?;
        announce(&h);
        out.push(json!({"run_id": h.run_id, "run_dir": h.dir, "preset": preset}));
    }
    render::print_line(&out)?;
    Ok(exit::SUCCEEDED)
}

pub fn describe(args: DescribeArgs) -> CliResult {
    if args.stream || args.max_parallel.is_some() {
        return Err(CliError::usage("Omit this run-only option from describe."));
    }
    // Describe never blocks on stdin unless asked with '-': it may be run with an open, idle pipe.
    let prompt = match args.target.prompt.as_deref() {
        Some("-") => read_all_stdin()?,
        Some(p) => p.to_string(),
        None => String::new(),
    };
    let app = context::app()?;
    if let Some(arg) = args.target.prompt.as_deref().filter(|arg| *arg != "-") {
        let arg = arg.trim();
        if arg.len() >= 8 && arg.split_whitespace().count() == 1 {
            if let Ok(handle) = app.store.open(arg) {
                let id = handle.run_id;
                return Err(CliError::usage(format!("'{arg}' is a run id, not a prompt. Inspect that run with `rhand status {id}`; preview continuing it with `rhand describe --resume-run {id} \"<prompt>\"`.")));
            }
        }
    }
    let limits = scope_limits(&app, &args.launch, &args.target)?;
    let prepared = resolve_all(
        &app,
        &args.target,
        &prompt,
        args.launch.mailbox,
        args.launch.no_mailbox,
    )?;
    let refused = prepared
        .iter()
        .any(|(p, _)| p.plan.admission == rhand_runtime::admission::CheckStatus::Refused);
    let custody = args.launch.detach.then(|| detach_preview(limits.is_some()));
    let plans: Vec<_> = prepared
        .into_iter()
        .map(|(p, _)| {
            let advice = app.report_resume(&p.request, p.role_policy);
            for warning in &p.plan.warnings {
                eprintln!("rhand: warning: {warning}");
            }
            let mut plan = serde_json::to_value(p.plan)?;
            if let Some(value) = &custody {
                plan["detach_preview"] = value.clone();
            }
            if let Some(context) = advice.unverified_context {
                plan["resume_context"] = serde_json::to_value(context)?;
            }
            Ok(plan)
        })
        .collect::<Result<_, serde_json::Error>>()?;
    if plans.len() == 1 {
        render::print_line(&plans[0])?;
    } else {
        render::print_line(&plans)?;
    }
    Ok(if refused {
        exit::USAGE
    } else {
        exit::SUCCEEDED
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn never() -> std::io::Result<String> {
        panic!("stdin must not be read")
    }

    #[test]
    fn prompt_argument_wins_and_stdin_is_not_read() {
        assert_eq!(
            resolve_prompt("rhand run", Some("hi"), true, never).unwrap(),
            "hi"
        );
        assert_eq!(
            resolve_prompt("rhand run", Some("hi"), false, never).unwrap(),
            "hi"
        );
    }

    #[test]
    fn dash_or_piped_reads_stdin() {
        assert_eq!(
            resolve_prompt("rhand run", Some("-"), true, || Ok("from pipe".into())).unwrap(),
            "from pipe"
        );
        assert_eq!(
            resolve_prompt("rhand run", None, false, || Ok("piped".into())).unwrap(),
            "piped"
        );
    }

    #[test]
    fn tty_without_prompt_and_empty_prompt_are_usage_errors() {
        let e = resolve_prompt("rhand run", None, true, never).unwrap_err();
        assert_eq!(e.code, 2);
        assert!(e.message.contains("rhand run -"), "{}", e.message);
        assert_eq!(
            resolve_prompt("rhand run", None, false, || Ok("  \n".into()))
                .unwrap_err()
                .code,
            2
        );
        assert_eq!(
            resolve_prompt("rhand run", Some(""), true, never)
                .unwrap_err()
                .code,
            2
        );
    }

    #[test]
    fn schema_file_must_be_a_json_object() {
        let dir = std::env::temp_dir().join(format!("rhand-cli-schema-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ok = dir.join("ok.json");
        std::fs::write(&ok, r#"{"type":"object"}"#).unwrap();
        assert_eq!(read_schema(&ok).unwrap()["type"], "object");
        let bad = dir.join("bad.json");
        std::fs::write(&bad, "nope").unwrap();
        assert!(read_schema(&bad)
            .unwrap_err()
            .message
            .contains("not valid JSON"));
        let arr = dir.join("arr.json");
        std::fs::write(&arr, "[1]").unwrap();
        assert!(read_schema(&arr)
            .unwrap_err()
            .message
            .contains("JSON object"));
        assert_eq!(read_schema(&dir.join("missing.json")).unwrap_err().code, 2);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn overrides_carry_flags_and_one_preset_per_target() {
        let t = TargetArgs {
            presets: vec!["a".into(), "b".into()],
            env: vec![("K".into(), "V".into())],
            tags: vec![("t".into(), "1".into())],
            extra_args: vec!["--x".into()],
            ..Default::default()
        };
        assert_eq!(
            targets(&t),
            vec![Some("a".to_string()), Some("b".to_string())]
        );
        assert_eq!(targets(&TargetArgs::default()), vec![None]);
        let ov = overrides(&t, "p".into(), Some("a".into())).unwrap();
        assert_eq!(ov.preset.as_deref(), Some("a"));
        assert_eq!(ov.env.get("K").map(String::as_str), Some("V"));
        assert_eq!(ov.tags.get("t").map(String::as_str), Some("1"));
        assert_eq!(ov.extra_args, vec!["--x"]);
    }
}
