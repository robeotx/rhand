//! Output rendering: JSON helpers, the one-line failure message, transcript text.

#[cfg(test)]
use rhand_core::RunRequest;
use rhand_core::{ContextObservation, Event, EventKind, RunResult, Transcript};
use rhand_runtime::ledger::Cost;
use rhand_runtime::resume_policy::{append_cost, last_input};
use rhand_runtime::App;
use serde::Serialize;
use std::io::Write;

pub const REDACTED: &str = "<redacted>";

pub fn print_line<T: Serialize>(v: &T) -> std::io::Result<()> {
    let mut out = std::io::stdout().lock();
    serde_json::to_writer(&mut out, v)?;
    writeln!(out)?;
    out.flush()
}

pub fn write_stdout(text: &str) -> std::io::Result<()> {
    let mut out = std::io::stdout().lock();
    out.write_all(text.as_bytes())?;
    out.flush()
}

fn snake<T: Serialize>(v: &T) -> String {
    serde_json::to_value(v)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_else(|| "unknown".into())
}

/// `rhand: <status> <class>: <message> (run <id>)`
pub fn failure_line(r: &RunResult) -> String {
    let status = snake(&r.status);
    match &r.failure {
        Some(f) => {
            let mut s = format!("rhand: {status} {}: {}", snake(&f.class), f.message);
            if let Some(reset) = &f.reset_at {
                s.push_str(&format!(" [resets {reset}]"));
            }
            s.push_str(&format!(" (run {})", r.run_id));
            s
        }
        None => format!(
            "rhand: {status} unknown: no failure detail reported (run {})",
            r.run_id
        ),
    }
}

/// A RunResult with `failure_hint` appended as a sibling field, keeping RunResult's key order.
#[derive(Serialize)]
pub struct ResultOut<'a> {
    #[serde(flatten)]
    pub result: &'a RunResult,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_hint: Option<String>,
}

impl<'a> ResultOut<'a> {
    pub fn new(result: &'a RunResult) -> Self {
        ResultOut {
            result,
            failure_hint: rhand_mcp::failure_hint(result),
        }
    }
}

pub fn append_run_context(
    line: &mut String,
    harness: &str,
    context: Option<&ContextObservation>,
    cost: &Cost,
) {
    if let Some(context) = context {
        line.push_str(" | ");
        line.push_str(&last_input(context));
    }
    append_cost(line, harness, cost, false);
}

pub fn settled_footer(app: &App, r: &RunResult) -> String {
    let cost = app
        .store
        .open(&r.run_id)
        .and_then(|handle| handle.state())
        .map(|state| state.cost)
        .unwrap_or_else(|_| {
            rhand_runtime::ledger::cost_for(
                &r.usage,
                &r.harness.id,
                None,
                r.route.effective_billing,
                &Default::default(),
            )
        });
    footer(r, &cost)
}

/// One stderr line after every text-mode run and terminal wait.
fn footer(r: &RunResult, cost: &Cost) -> String {
    let model = match r.model.served.as_deref() {
        Some(served) => served.to_owned(),
        None => {
            let selected = r
                .model
                .selected
                .as_deref()
                .map(|m| format!("selected {m}; "))
                .unwrap_or_default();
            format!(
                "served ? ({selected}unverified: {})",
                r.model
                    .served_unverified
                    .as_deref()
                    .unwrap_or("harness reported no served model for this run")
            )
        }
    };
    let mut line = format!(
        "rhand: run {} {} in {:.1}s ({} {} -> {})",
        r.run_id,
        snake(&r.status),
        r.duration_ms as f64 / 1000.0,
        r.harness.id,
        r.model.requested.as_deref().unwrap_or("default"),
        model
    );
    append_run_context(&mut line, &r.harness.id, r.context.as_ref(), cost);
    if r.route.billing_basis == "declared" {
        line.push_str(" | billing declared only");
    }
    line
}

/// Fan-out text block header: `== <preset> (<harness> <model>) <status> ==`.
pub fn block_header(r: &RunResult) -> String {
    let model = r
        .model
        .served
        .as_deref()
        .or(r.model.requested.as_deref())
        .unwrap_or("default");
    format!(
        "== {} ({} {model}) {} ==",
        r.preset.as_deref().unwrap_or("-"),
        r.harness.id,
        snake(&r.status)
    )
}

/// Route env and request `--env` values are secrets-bearing: keep keys, hide values.
/// Same redaction the run store applies to request.json.
#[cfg(test)]
pub fn redact_request(req: &RunRequest) -> RunRequest {
    rhand_runtime::store::redact_request(req)
}

fn one_line(s: &str) -> String {
    s.replace("\r\n", "\\n").replace('\n', "\\n")
}

fn clip(s: &str, max: usize) -> String {
    let flat = one_line(s);
    if flat.chars().count() <= max {
        flat
    } else {
        let head: String = flat.chars().take(max).collect();
        format!("{head}… (+{} chars)", flat.chars().count() - max)
    }
}

/// One line per event: `[src] [role] text`. Message text is never clipped;
/// tool payloads are clipped (the full record stays in the native file at `src`).
pub fn event_line(e: &Event) -> String {
    let body = match &e.kind {
        EventKind::RunStarted { harness, pid } => {
            format!(
                "[run] started {harness}{}",
                pid.map(|p| format!(" pid={p}")).unwrap_or_default()
            )
        }
        EventKind::SessionStarted {
            native_session_id,
            model,
            cwd,
        } => {
            let mut s = "[session]".to_string();
            if let Some(v) = native_session_id {
                s.push_str(&format!(" id={v}"));
            }
            if let Some(v) = model {
                s.push_str(&format!(" model={v}"));
            }
            if let Some(v) = cwd {
                s.push_str(&format!(" cwd={v}"));
            }
            s
        }
        EventKind::UserMessage { text } => format!("[user] {}", one_line(text)),
        EventKind::AssistantText { text } => format!("[assistant] {}", one_line(text)),
        EventKind::TextDelta { text } => format!("[delta] {}", one_line(text)),
        EventKind::Thinking { text } => format!("[thinking] {}", clip(text, 400)),
        EventKind::ToolCall {
            name,
            input,
            call_id,
        } => {
            let id = call_id
                .as_deref()
                .map(|c| format!(" #{c}"))
                .unwrap_or_default();
            format!("[tool] {name}{id} {}", clip(&input.to_string(), 300))
        }
        EventKind::ToolResult {
            output,
            is_error,
            call_id,
        } => {
            let tag = if *is_error {
                "[tool error]"
            } else {
                "[tool result]"
            };
            let id = call_id
                .as_deref()
                .map(|c| format!(" #{c}"))
                .unwrap_or_default();
            format!("{tag}{id} {}", clip(output, 300))
        }
        EventKind::ContextObserved { observation } => format!(
            "[context] last-request input={} cached={:?} window={:?} estimate={} staleness={:?}",
            observation.input_tokens,
            observation.cached_input_tokens,
            observation.context_window,
            observation.estimated,
            observation.staleness
        ),
        EventKind::ContextCeiling {
            phase,
            role,
            last_input_tokens,
            threshold_tokens,
            context_ceiling,
            reserve_tokens,
        } => format!(
            "[context ceiling] {} role={} last input={last_input_tokens} >= {threshold_tokens} (ceiling {context_ceiling}, reserve {reserve_tokens})",
            one_line(phase),
            one_line(role)
        ),
        EventKind::Usage { usage, delta } => {
            let mut parts = Vec::new();
            let mut push = |k: &str, v: Option<u64>| {
                if let Some(v) = v {
                    parts.push(format!("{k}={v}"));
                }
            };
            push("in", usage.input_tokens);
            push("out", usage.output_tokens);
            push("cache_read", usage.cache_read_tokens);
            push("cache_write", usage.cache_write_tokens);
            push("reasoning", usage.reasoning_tokens);
            if let Some(c) = usage.cost_usd {
                parts.push(format!("cost_usd={c}"));
            }
            format!(
                "[usage{}] {}",
                if *delta { " delta" } else { "" },
                parts.join(" ")
            )
        }
        EventKind::Retry {
            attempt,
            reason,
            delay_ms,
        } => format!(
            "[retry]{}{} {}",
            attempt.map(|a| format!(" attempt={a}")).unwrap_or_default(),
            delay_ms
                .map(|d| format!(" delay_ms={d}"))
                .unwrap_or_default(),
            one_line(reason)
        ),
        EventKind::Error { failure } => format!(
            "[error] {}: {}",
            snake(&failure.class),
            one_line(&failure.message)
        ),
        EventKind::Notice { text } => format!("[notice] {}", one_line(text)),
        EventKind::TurnCompleted {} => "[turn completed]".to_string(),
        EventKind::Unknown { native_type } => format!("[unknown] {native_type}"),
        EventKind::RunFinished { status } => format!("[run] finished {}", snake(status)),
    };
    match e.src {
        Some(n) => format!("{n:>5} {body}"),
        None => format!("    - {body}"),
    }
}

/// Text-mode cap per transcript line: one injected AGENTS.md was a single
/// ~9 KB line and buried the real prompt. `--json` / `--format md|uas` stay complete.
pub const TEXT_LINE_MAX: usize = 1200;

fn cap_line(line: String) -> String {
    let n = line.chars().count();
    if n <= TEXT_LINE_MAX {
        return line;
    }
    let head: String = line.chars().take(TEXT_LINE_MAX).collect();
    format!(
        "{head}… [+{} chars truncated; `--json` has the full text]",
        n - TEXT_LINE_MAX
    )
}

pub fn transcript_text(t: &Transcript) -> String {
    let mut out = format!(
        "# {} session {} ({})\n",
        t.session.harness,
        t.session.native_session_id,
        t.session.path.display()
    );
    for e in &t.events {
        out.push_str(&cap_line(event_line(e)));
        out.push('\n');
    }
    out.push_str(&format!(
        "# lines={} parsed={} unknown={} malformed={}\n",
        t.stats.lines, t.stats.parsed, t.stats.unknown, t.stats.malformed
    ));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use rhand_core::*;
    use rhand_runtime::ledger::CostSource;
    use std::path::PathBuf;

    fn ev(src: Option<u64>, kind: EventKind) -> Event {
        Event {
            seq: 1,
            ts: None,
            src,
            kind,
        }
    }

    #[test]
    fn event_lines_have_role_markers_and_stay_single_line() {
        let l = event_line(&ev(
            Some(3),
            EventKind::AssistantText {
                text: "a\nb".into(),
            },
        ));
        assert_eq!(l, "    3 [assistant] a\\nb");
        let l = event_line(&ev(
            Some(12),
            EventKind::ToolCall {
                call_id: Some("t1".into()),
                name: "Bash".into(),
                input: serde_json::json!({"cmd":"ls"}),
            },
        ));
        assert_eq!(l, "   12 [tool] Bash #t1 {\"cmd\":\"ls\"}");
        let l = event_line(&ev(
            None,
            EventKind::ToolResult {
                call_id: None,
                output: "x".repeat(400),
                is_error: true,
            },
        ));
        assert!(
            l.starts_with("    - [tool error] xxx") && l.ends_with("(+100 chars)"),
            "{l}"
        );
        assert!(!l.contains('\n'));
    }

    #[test]
    fn transcript_text_truncates_long_lines_with_a_marker() {
        let t = Transcript {
            session: SessionRef {
                harness: "codex".into(),
                native_session_id: "abc".into(),
                path: PathBuf::from("/x/rollout.jsonl"),
                cwd: None,
                started_at: None,
                updated_at: None,
                title: None,
            },
            events: vec![
                ev(
                    Some(1),
                    EventKind::UserMessage {
                        text: "y".repeat(9000),
                    },
                ),
                ev(
                    Some(2),
                    EventKind::UserMessage {
                        text: "short".into(),
                    },
                ),
            ],
            stats: ReadStats::default(),
        };
        let s = transcript_text(&t);
        let long = s.lines().find(|l| l.contains("[user] yyy")).unwrap();
        assert!(long.chars().count() < TEXT_LINE_MAX + 200, "{}", long.len());
        assert!(
            long.contains("[+") && long.contains("chars truncated"),
            "{long}"
        );
        assert!(s.contains("[user] short"));
        assert!(!s.contains(&"y".repeat(TEXT_LINE_MAX + 1)));
    }

    #[test]
    fn usage_line_only_shows_reported_fields() {
        let u = Usage {
            input_tokens: Some(5),
            output_tokens: Some(2),
            ..Default::default()
        };
        assert_eq!(
            event_line(&ev(
                Some(1),
                EventKind::Usage {
                    usage: u,
                    delta: false
                }
            )),
            "    1 [usage] in=5 out=2"
        );
    }

    #[test]
    fn transcript_text_has_header_events_and_stats() {
        let t = Transcript {
            session: SessionRef {
                harness: "codex".into(),
                native_session_id: "abc".into(),
                path: PathBuf::from("/x/rollout.jsonl"),
                cwd: None,
                started_at: None,
                updated_at: None,
                title: None,
            },
            events: vec![ev(Some(1), EventKind::UserMessage { text: "hi".into() })],
            stats: ReadStats {
                lines: 2,
                parsed: 1,
                unknown: 1,
                malformed: 0,
            },
        };
        let s = transcript_text(&t);
        assert_eq!(
            s,
            "# codex session abc (/x/rollout.jsonl)\n    1 [user] hi\n# lines=2 parsed=1 unknown=1 malformed=0\n"
        );
    }

    fn result(failure: Option<Failure>) -> RunResult {
        RunResult {
            context: None,
            schema: RESULT_SCHEMA.into(),
            run_id: "01RUN".into(),
            status: Status::TimedOut,
            final_text: None,
            structured_output: None,
            failure,
            harness: HarnessInfo::default(),
            model: ModelInfo::default(),
            effort: None,
            perms: Perms::Native,
            persona: None,
            preset: None,
            route: RouteInfo::default(),
            resume_policy: None,
            native_session_id: None,
            native_session_path: None,
            evidence: None,
            invoker: None,
            parent_run_id: None,
            usage: Usage::default(),
            exit: ExitInfo::default(),
            started_at: String::new(),
            finished_at: String::new(),
            duration_ms: 0,
            run_dir: PathBuf::new(),
            warnings: vec![],
            tags: Default::default(),
        }
    }

    #[test]
    fn footer_explains_client_selection_without_claiming_serving() {
        let mut r = result(None);
        let cost = Cost::default();
        r.model.selected = Some("client-model".into());
        r.model.served_unverified = Some("no provider identity".into());
        assert!(footer(&r, &cost)
            .contains("served ? (selected client-model; unverified: no provider identity)"));
        r.model.selected = None;
        assert!(footer(&r, &cost).contains("served ? (unverified: no provider identity)"));
        r.model.served = Some("provider-model".into());
        r.model.served_unverified = None;
        assert!(footer(&r, &cost).ends_with("-> provider-model)"));
    }

    #[test]
    fn footer_omits_unknown_window_and_labels_the_run_estimate() {
        let mut r = result(None);
        r.harness.id = "codex".into();
        r.context = Some(ContextObservation {
            thread_id: "thread".into(),
            turn_id: None,
            request_id: None,
            input_tokens: 123,
            output_tokens: 2,
            cached_input_tokens: None,
            context_window: None,
            source: "codex.app_server.tokenUsage.last".into(),
            observed_at: None,
            estimated: true,
            staleness: ContextStaleness::LastRequest,
        });
        let cost = Cost {
            usd: Some(0.0004),
            source: CostSource::ListPriceEstimate,
            basis: "price table".into(),
        };
        assert!(
            footer(&r, &cost).ends_with(" | last input=123 | run list-price estimate=$0.000400")
        );
    }

    #[test]
    fn failure_line_format() {
        let r = result(Some(Failure::new(
            FailureClass::Timeout,
            "killed after 5s",
            "supervisor",
        )));
        assert_eq!(
            failure_line(&r),
            "rhand: timed_out timeout: killed after 5s (run 01RUN)"
        );
        let mut f = Failure::new(FailureClass::UsageLimit, "limit hit", "stream");
        f.reset_at = Some("2026-10-22T00:00:00Z".into());
        let mut r = result(Some(f));
        r.status = Status::Failed;
        assert_eq!(
            failure_line(&r),
            "rhand: failed usage_limit: limit hit [resets 2026-10-22T00:00:00Z] (run 01RUN)"
        );
    }

    #[test]
    fn hints_footer_and_header() {
        let mut r = result(Some(Failure::new(
            FailureClass::ModelUnavailable,
            "no such model",
            "stream",
        )));
        r.harness.id = "claude".into();
        assert!(rhand_mcp::failure_hint(&r)
            .unwrap()
            .contains("rhand list models"));
        let b = result(Some(Failure::new(
            FailureClass::BillingMismatch,
            "api_credits",
            "preflight",
        )));
        assert!(rhand_mcp::failure_hint(&b)
            .unwrap()
            .starts_with("required billing could not be guaranteed: use --route"));
        assert!(rhand_mcp::cancel_outcome_note("abandoned_settled")
            .unwrap()
            .contains("harness_crash"));
        assert!(rhand_mcp::cancel_outcome_note("identity_mismatch")
            .unwrap()
            .contains("refused"));
        assert!(rhand_mcp::cancel_outcome_note("signalled").is_none());
        r.failure = Some(Failure::new(
            FailureClass::HarnessMissing,
            "not found",
            "supervisor",
        ));
        assert!(rhand_mcp::failure_hint(&r)
            .unwrap()
            .contains("RHAND_CLAUDE_BIN"));
        let mut f = Failure::new(FailureClass::UsageLimit, "limit", "stream");
        f.reset_at = Some("2026-10-22T00:00:00Z".into());
        r.failure = Some(f);
        assert!(rhand_mcp::failure_hint(&r)
            .unwrap()
            .starts_with("resets at 2026-10-22T00:00:00Z"));
        r.failure = None;
        assert!(rhand_mcp::failure_hint(&r).is_none());

        r.harness.id = "api".into();
        for (status, expected) in [(402, true), (429, false)] {
            r.failure = Some(Failure::new(
                FailureClass::UsageLimit,
                format!("HTTP {status}: Insufficient Balance"),
                "api",
            ));
            assert_eq!(
                rhand_mcp::failure_hint(&r)
                    .unwrap()
                    .contains("provider balance"),
                expected
            );
        }
        r.failure = None;
        r.harness.id = "claude".into();
        r.duration_ms = 1234;
        r.model.requested = Some("haiku".into());
        assert_eq!(
            footer(&r, &Cost::default()),
            "rhand: run 01RUN timed_out in 1.2s (claude haiku -> served ? (unverified: harness reported no served model for this run))"
        );
        for basis in ["declared", "declared+evidence", "evidence", "none"] {
            r.route.billing_basis = basis.into();
            assert_eq!(
                footer(&r, &Cost::default())
                    .matches(" | billing declared only")
                    .count(),
                usize::from(basis == "declared")
            );
        }
        r.preset = Some("p".into());
        r.model.served = Some("claude-haiku-5-5".into());
        assert_eq!(
            block_header(&r),
            "== p (claude claude-haiku-5-5) timed_out =="
        );
    }

    #[test]
    fn result_out_keeps_key_order_and_adds_hint_last() {
        let r = result(Some(Failure::new(
            FailureClass::ProtocolError,
            "x",
            "supervisor",
        )));
        let s = serde_json::to_string(&ResultOut::new(&r)).unwrap();
        assert!(s.starts_with("{\"schema\":"), "{s}");
        assert!(s.find("\"run_id\"").unwrap() < s.find("\"status\"").unwrap());
        assert!(s.trim_end_matches('}').ends_with("\"failure_hint\":\"inspect rhand logs 01RUN and /stdout.native (raw native output)\""), "{s}");
    }

    #[test]
    fn redaction_hides_route_values_keeps_keys() {
        let mut req = RunRequest::default();
        let mut route = Route {
            name: "kimi".into(),
            ..Default::default()
        };
        route
            .env_set
            .insert("ANTHROPIC_AUTH_TOKEN".into(), "sk-secret".into());
        req.route = Some(route);
        req.env.insert("MY_TOKEN".into(), "env-secret".into());
        let r = redact_request(&req);
        let s = serde_json::to_string(&r).unwrap();
        assert!(s.contains("ANTHROPIC_AUTH_TOKEN") && !s.contains("sk-secret"));
        assert!(s.contains("MY_TOKEN") && !s.contains("env-secret"), "{s}");
    }
}
