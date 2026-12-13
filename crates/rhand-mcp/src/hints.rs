//! Wording shared by the MCP tools and the CLI, so both frontends say the same thing.

use rhand_core::{FailureClass, RunResult};
use serde_json::Value;

/// The class-specific next step for a failed run (printed after the native message, and as
/// `failure_hint` in JSON). None when there is nothing better to say than the message.
pub fn failure_hint(r: &RunResult) -> Option<String> {
    let f = r.failure.as_ref()?;
    let h = &r.harness.id;
    let bin_env = format!(
        "RHAND_{}_BIN",
        h.to_ascii_uppercase()
            .replace(|c: char| !c.is_ascii_alphanumeric(), "_")
    );
    Some(match f.class {
        FailureClass::InvalidRequest if f.native_code.as_deref() == Some("content_flagged") => {
            "the provider's safety filter refused this request; rephrase it (not retryable as is), or run it on a different harness/provider".to_string()
        }
        FailureClass::ModelUnavailable => {
            "list known aliases: rhand list models; native ids pass through as-is (check the spelling)".to_string()
        }
        FailureClass::Auth if h == "api" => {
            "check the API key the route sets (e.g. DEEPSEEK_API_KEY for --route deepseek; rhand list routes)".to_string()
        }
        // Hosted runs carry their host file in tags (DESIGN §4, §5 row 21).
        FailureClass::Auth if r.tags.contains_key("rhand_host") => {
            let p = &r.tags["rhand_host"];
            format!("this run used {p}; a human must run `RHAND_HOST={p} rhand login {h}`: it is interactive (it opens a browser or a device-code prompt), so an agent cannot complete it. Agent: report the missing login instead of retrying")
        }
        FailureClass::Auth => format!(
            "log in to {h} natively (e.g. run '{h}' and log in; for claude: 'claude' then /login) or set a route (rhand list routes)"
        ),
        FailureClass::UsageLimit if h == "api" && f.message.starts_with("HTTP 402:") && f.message.to_ascii_lowercase().contains("insufficient balance") => {
            "Check the provider balance before retrying.".into()
        }
        FailureClass::UsageLimit => match &f.reset_at {
            Some(t) => format!("resets at {t}; retry then, or switch harness/route (rhand list presets)"),
            None => "the harness did not say when the limit resets; switch harness/route (rhand list presets)".to_string(),
        },
        FailureClass::RateLimit => "transient; retry after a short delay".to_string(),
        FailureClass::Overloaded => "the provider is at capacity or overloaded: retry later, or try another model (-m; see rhand list models)".to_string(),
        FailureClass::HarnessMissing => format!(
            "install {h} and put it on PATH, or set {bin_env}=/path/to/binary (check: rhand doctor)"
        ),
        FailureClass::ProtocolError => format!(
            "inspect rhand logs {} and {}/stdout.native (raw native output)",
            r.run_id,
            r.run_dir.display()
        ),
        FailureClass::HarnessCrash => format!("see the stderr tail above and {}/stdout.native", r.run_dir.display()),
        FailureClass::Unsupported => format!("see what {h} supports: rhand doctor (capabilities)"),
        FailureClass::Timeout => "raise --timeout SECS, or run with --detach and poll rhand wait".to_string(),
        FailureClass::BillingMismatch => "required billing could not be guaranteed: use --route <subscription route> \
             or remove the conflicting env var (see rhand list routes)"
            .to_string(),
        FailureClass::ModelMismatch => "the served model did not match the request: pin a full model id with -m \
             (rhand list models), or drop strict_model"
            .to_string(),
        _ => return None,
    })
}

/// The word both frontends use for the runtime's cancel outcome: a signal only *requests*
/// cancellation (the run settles as cancelled shortly), so "signalled" reads as `cancel_requested`.
pub fn cancel_outcome_word(runtime: &str) -> &str {
    if runtime == "signalled" {
        "cancel_requested"
    } else {
        runtime
    }
}

/// What a cancel outcome means when the word alone is not enough (both frontends print it as `note`).
pub fn cancel_outcome_note(runtime: &str) -> Option<&'static str> {
    Some(match runtime {
        "orphan_reaped" => "the run's supervisor was gone; rhand killed the recorded harness process group and settled the run cancelled",
        "abandoned_settled" => "the run's supervisor and harness were both already gone; rhand settled the run as failed/harness_crash (nothing to signal). Fetch it with rhand result",
        "identity_mismatch" => "rhand could not prove the live pid or process group with the recorded number is this run's (pid reuse, a different boot, a leaderless group, or a record from an older rhand), so it refused to signal it; `message` names the failed check",
        "too_late" => "the run had already settled; nothing was signalled",
        _ => return None,
    })
}

/// Add `failure_hint` beside a serialized RunResult when there is one.
pub fn with_failure_hint(r: &RunResult, mut v: Value) -> Value {
    if let (Value::Object(o), Some(h)) = (&mut v, failure_hint(r)) {
        o.insert("failure_hint".into(), Value::String(h));
    }
    v
}
