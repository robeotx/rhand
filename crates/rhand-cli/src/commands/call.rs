//! Direct API calls over the same supervisor and run store as agent launches.

use super::run::{print_text, read_all_stdin, read_schema, resolve_prompt};
use crate::cli::{CallArgs, CallCommand};
use crate::exit::{self, CliError, CliResult};
use crate::{context, render};
use rhand_config::{CallOptions, Overrides};
use rhand_core::Perms;
use rhand_runtime::{admission::CheckStatus, ExecOptions};
use serde_json::json;
use std::io::IsTerminal;
use std::sync::Arc;

pub async fn dispatch(args: CallArgs) -> CliResult {
    let (target, describe) = match args.command {
        Some(CallCommand::Describe(target)) => (target, true),
        None => (args.target, false),
    };
    let provider = target.provider.ok_or_else(|| {
        CliError::usage("pass --provider <name>; see `rhand list routes` for API providers")
    })?;
    let body = target
        .body
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|_| CliError::usage("--body must be a JSON object"))?;
    if let Some(body) = &body {
        rhand_api::validate_body(body).map_err(CliError::usage)?;
    }
    let prompt = if describe {
        match target.prompt.as_deref() {
            Some("-") => read_all_stdin()?,
            Some(prompt) => prompt.to_string(),
            None => String::new(),
        }
    } else {
        resolve_prompt(
            &format!("rhand call --provider {provider}"),
            target.prompt.as_deref(),
            std::io::stdin().is_terminal(),
            read_all_stdin,
        )?
    };
    let overrides = Overrides {
        call: Some(CallOptions {
            system: target.system,
            max_tokens: target.max_tokens,
            body,
        }),
        harness: Some("api".into()),
        route: Some(provider),
        model: target.model,
        effort: target.effort,
        perms: Some(Perms::ReadOnly),
        prompt,
        on_settle: target.on_settle,
        use_settle_default: true,
        require_billing: target.require_billing,
        timeout_secs: target.timeout,
        tags: target.tags.into_iter().collect(),
        output_schema: target.schema.as_ref().map(read_schema).transpose()?,
        ..Overrides::default()
    };
    let app = context::app()?;
    let prepared = app.prepare_invocation(&overrides)?;
    if describe {
        let refused = prepared.plan.admission == CheckStatus::Refused;
        if target.detach {
            let mut plan = serde_json::to_value(&prepared.plan)?;
            plan["detach_preview"] = super::run::detach_preview(false);
            render::print_line(&plan)?;
        } else {
            render::print_line(&prepared.plan)?;
        }
        return Ok(if refused {
            exit::USAGE
        } else {
            exit::SUCCEEDED
        });
    }

    let preview = prepared.plan.request;
    let mut warnings = prepared.plan.warnings;
    if target.detach && prepared.plan.admission == CheckStatus::Refused {
        warnings.insert(0, "Preview refused. Check the settled result.".into());
    }
    let announce: rhand_runtime::supervisor::RunCreatedSink = Arc::new(move |handle| {
        eprintln!(
            "{}",
            rhand_runtime::launch_ack::launch_ack(&handle.run_id, &preview, &overrides, &warnings)
        );
    });
    if target.detach {
        let handle = app.start_detached(prepared.request)?;
        announce(&handle);
        if target.json {
            render::print_line(&json!({"run_id": handle.run_id, "run_dir": handle.dir}))?;
        } else {
            println!("{}", handle.run_id);
        }
        return Ok(exit::SUCCEEDED);
    }

    let result = app
        .run(
            prepared.request,
            ExecOptions {
                on_created: Some(announce),
                handle_signals: true,
                reap_descendants: true,
                ..ExecOptions::default()
            },
        )
        .await?;
    if target.json {
        render::print_line(&render::ResultOut::new(&result))?;
    } else {
        print_text(&app, &result)?;
    }
    Ok(exit::for_status(result.status))
}
