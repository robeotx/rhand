use rhand_core::{Event, EventKind, Transcript, Usage};
use std::collections::HashSet;
use std::fmt::Write;

/// Tool results longer than this many characters are truncated with a note.
const RESULT_LIMIT: usize = 2000;

/// Human-readable Markdown rendering of a normalized transcript.
///
/// Every block ends with a subtle `<sub>L<n></sub>` suffix: the native line
/// (`Event.src`) the block came from. Tool calls are rendered with their result
/// directly beneath, even when other events sit between them in the stream.
pub fn to_markdown(t: &Transcript) -> String {
    let mut out = String::new();
    header(&mut out, t);

    let events = &t.events;
    // Index of the result event for each call, and the set of result events already
    // rendered under their call (so they are not rendered a second time).
    let mut consumed: HashSet<usize> = HashSet::new();
    let mut i = 0;
    while i < events.len() {
        let e = &events[i];
        match &e.kind {
            EventKind::ToolCall {
                call_id,
                name,
                input,
            } => {
                tool_call(&mut out, e, call_id.as_deref(), name, input);
                if let Some(id) = call_id {
                    let found = events.iter().enumerate().skip(i + 1).find(|(j, r)| {
                        !consumed.contains(j)
                            && matches!(&r.kind, EventKind::ToolResult { call_id: Some(c), .. } if c == id)
                    });
                    if let Some((j, r)) = found {
                        consumed.insert(j);
                        tool_result(&mut out, r, true);
                    }
                }
            }
            EventKind::ToolResult { .. } => {
                if !consumed.contains(&i) {
                    tool_result(&mut out, e, false);
                }
            }
            EventKind::TextDelta { .. } => {
                // Coalesce a run of streaming fragments into one assistant block.
                let mut text = String::new();
                let mut last = e;
                while i < events.len() {
                    if let EventKind::TextDelta { text: d } = &events[i].kind {
                        text.push_str(d);
                        last = &events[i];
                        i += 1;
                    } else {
                        break;
                    }
                }
                heading(&mut out, "Assistant (streamed)", e, Some(last));
                let _ = writeln!(out, "{}\n", text.trim_end());
                continue;
            }
            _ => simple(&mut out, e),
        }
        i += 1;
    }

    usage_summary(&mut out, events);
    unknown_summary(&mut out, events);
    out
}

/// One trailing line for all `Unknown` events instead of one block each.
fn unknown_summary(out: &mut String, events: &[Event]) {
    let mut types: Vec<&str> = Vec::new();
    let mut n = 0;
    for e in events {
        if let EventKind::Unknown { native_type } = &e.kind {
            n += 1;
            if !types.contains(&native_type.as_str()) {
                types.push(native_type);
            }
        }
    }
    if n > 0 {
        let _ = writeln!(
            out,
            "_{n} unrecognized native records (types: {})_",
            types.join(", ")
        );
    }
}

fn header(out: &mut String, t: &Transcript) {
    let s = &t.session;
    let title = s.title.as_deref().unwrap_or(&s.native_session_id);
    let _ = writeln!(out, "# Session: {}\n", one_line(title));
    let _ = writeln!(out, "- **Harness:** {}", s.harness);
    let _ = writeln!(out, "- **Session id:** `{}`", s.native_session_id);
    let _ = writeln!(out, "- **Path:** `{}`", s.path.display());
    if let Some(c) = &s.cwd {
        let _ = writeln!(out, "- **Cwd:** `{c}`");
    }
    if let Some(v) = &s.started_at {
        let _ = writeln!(out, "- **Started:** {v}");
    }
    if let Some(v) = &s.updated_at {
        let _ = writeln!(out, "- **Updated:** {v}");
    }
    let st = &t.stats;
    let _ = writeln!(
        out,
        "- **Source accounting:** {} lines = {} parsed + {} unknown + {} malformed",
        st.lines, st.parsed, st.unknown, st.malformed
    );
    let _ = writeln!(out, "- **Events:** {}\n\n---\n", t.events.len());
}

/// `### Title · ts <sub>L12</sub>` — the src suffix is the native line ref.
fn heading(out: &mut String, title: &str, e: &Event, last: Option<&Event>) {
    let mut h = format!("### {title}");
    if let Some(ts) = &e.ts {
        let _ = write!(h, " · {ts}");
    }
    h.push(' ');
    h.push_str(&src_ref(e, last));
    let _ = writeln!(out, "{h}\n");
}

fn src_ref(e: &Event, last: Option<&Event>) -> String {
    match (e.src, last.and_then(|l| l.src)) {
        (Some(a), Some(b)) if a != b => format!("<sub>L{a}-{b}</sub>"),
        (Some(a), _) => format!("<sub>L{a}</sub>"),
        _ => String::new(),
    }
}

fn simple(out: &mut String, e: &Event) {
    let src = src_ref(e, None);
    match &e.kind {
        EventKind::RunStarted { harness, pid } => {
            let _ = writeln!(
                out,
                "_run started · {harness}{} {src}_\n",
                pid.map(|p| format!(" · pid {p}")).unwrap_or_default()
            );
        }
        EventKind::SessionStarted {
            native_session_id,
            model,
            cwd,
        } => {
            let mut bits = Vec::new();
            if let Some(v) = native_session_id {
                bits.push(format!("session `{v}`"));
            }
            if let Some(v) = model {
                bits.push(format!("model `{v}`"));
            }
            if let Some(v) = cwd {
                bits.push(format!("cwd `{v}`"));
            }
            let _ = writeln!(out, "_session started · {} {src}_\n", bits.join(" · "));
        }
        EventKind::UserMessage { text } => {
            heading(out, "User", e, None);
            let _ = writeln!(out, "{}\n", text.trim_end());
        }
        EventKind::AssistantText { text } => {
            heading(out, "Assistant", e, None);
            let _ = writeln!(out, "{}\n", text.trim_end());
        }
        EventKind::Thinking { text } => {
            let _ = writeln!(
                out,
                "<details><summary>Thinking {src}</summary>\n\n{}\n\n</details>\n",
                text.trim_end()
            );
        }
        EventKind::ContextObserved { observation } => {
            let _ = writeln!(out, "> Context: last-request input {} (includes cache), window {:?}; {:?}, estimate={} {src}\n", observation.input_tokens, observation.context_window, observation.staleness, observation.estimated);
        }
        EventKind::ContextCeiling {
            phase,
            role,
            last_input_tokens,
            threshold_tokens,
            context_ceiling,
            reserve_tokens,
        } => {
            let _ = writeln!(
                out,
                "> Context ceiling ({}, role {}): last-request input {last_input_tokens} >= {threshold_tokens} (ceiling {context_ceiling}, reserve {reserve_tokens}) {src}\n",
                one_line(phase),
                one_line(role)
            );
        }
        EventKind::Usage { .. } => {} // summarized at the end
        EventKind::Retry {
            attempt,
            reason,
            delay_ms,
        } => {
            let mut s = format!(
                "> **Retry**{}: {}",
                attempt
                    .map(|a| format!(" (attempt {a})"))
                    .unwrap_or_default(),
                one_line(reason)
            );
            if let Some(d) = delay_ms {
                let _ = write!(s, " (delay {d} ms)");
            }
            let _ = writeln!(out, "{s} {src}\n");
        }
        EventKind::Error { failure } => {
            let mut s = format!(
                "> **Error** `{:?}`: {}",
                failure.class,
                one_line(&failure.message)
            );
            let _ = write!(s, " (source {}", failure.source);
            if failure.retryable {
                s.push_str(", retryable");
            }
            if let Some(r) = &failure.reset_at {
                let _ = write!(s, ", resets {r}");
            }
            if let Some(c) = &failure.native_code {
                let _ = write!(s, ", native code {c}");
            }
            s.push(')');
            let _ = writeln!(out, "{s} {src}\n");
        }
        EventKind::Notice { text } => {
            let _ = writeln!(out, "> **Notice:** {} {src}\n", one_line(text));
        }
        EventKind::TurnCompleted {} => {
            let _ = writeln!(out, "_turn completed {src}_\n\n---\n");
        }
        // Collapsed into one trailing line by `unknown_summary`.
        EventKind::Unknown { .. } => {}
        EventKind::RunFinished { status } => {
            let _ = writeln!(out, "_run finished · {status:?} {src}_\n");
        }
        // Handled by the caller.
        EventKind::ToolCall { .. } | EventKind::ToolResult { .. } | EventKind::TextDelta { .. } => {
        }
    }
}

fn tool_call(
    out: &mut String,
    e: &Event,
    call_id: Option<&str>,
    name: &str,
    input: &serde_json::Value,
) {
    let id = call_id.map(|c| format!(" (`{c}`)")).unwrap_or_default();
    let ts =
        e.ts.as_deref()
            .map(|t| format!(" · {t}"))
            .unwrap_or_default();
    let _ = writeln!(out, "**Tool call** `{name}`{id}{ts} {}\n", src_ref(e, None));
    match input {
        // Some harnesses (codex) pass a raw script string; show it verbatim, not JSON-escaped.
        serde_json::Value::String(s) => block(out, "text", s),
        _ => block(
            out,
            "json",
            &serde_json::to_string(input).unwrap_or_else(|_| "null".into()),
        ),
    }
}

fn tool_result(out: &mut String, e: &Event, paired: bool) {
    let EventKind::ToolResult {
        call_id,
        output,
        is_error,
    } = &e.kind
    else {
        return;
    };
    let label = if *is_error {
        "Tool error"
    } else {
        "Tool result"
    };
    let id = match (paired, call_id) {
        (false, Some(c)) => format!(" (`{c}`, no matching call in this transcript)"),
        (false, None) => " (no call id)".to_string(),
        _ => String::new(),
    };
    let total = output.chars().count();
    let (shown, note) = if total > RESULT_LIMIT {
        let cut: String = output.chars().take(RESULT_LIMIT).collect();
        let n = format!("\n_… truncated: showing {RESULT_LIMIT} of {total} characters; full output at native line ref_\n");
        (cut, n)
    } else {
        (output.clone(), String::new())
    };
    let _ = writeln!(out, "↳ **{label}**{id} {}\n", src_ref(e, None));
    block(out, "text", &shown);
    if !note.is_empty() {
        let _ = writeln!(out, "{note}");
    }
}

/// Fenced block whose fence is longer than any backtick run inside the content.
fn block(out: &mut String, lang: &str, body: &str) {
    let mut longest = 0;
    let mut run = 0;
    for c in body.chars() {
        if c == '`' {
            run += 1;
            longest = longest.max(run);
        } else {
            run = 0;
        }
    }
    let fence = "`".repeat((longest + 1).max(3));
    let _ = writeln!(out, "{fence}{lang}\n{body}\n{fence}\n");
}

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn usage_summary(out: &mut String, events: &[Event]) {
    let mut snapshots = 0usize;
    let mut last_cumulative: Option<&Usage> = None;
    let mut delta_sum = Usage::default();
    let mut deltas = 0usize;
    for e in events {
        if let EventKind::Usage { usage, delta } = &e.kind {
            snapshots += 1;
            if *delta {
                deltas += 1;
                add(&mut delta_sum, usage);
            } else {
                last_cumulative = Some(usage);
            }
        }
    }
    if snapshots == 0 {
        return;
    }
    if !out.ends_with("---\n\n") {
        out.push_str("---\n\n");
    }
    let _ = writeln!(out, "## Usage\n");
    let _ = writeln!(
        out,
        "{snapshots} usage snapshot(s) recorded ({deltas} delta).\n"
    );
    if let Some(u) = last_cumulative {
        let _ = writeln!(out, "Latest cumulative snapshot: {}\n", usage_line(u));
    }
    if deltas > 0 {
        let _ = writeln!(out, "Sum of delta snapshots: {}\n", usage_line(&delta_sum));
    }
}

fn add(acc: &mut Usage, u: &Usage) {
    fn plus(a: &mut Option<u64>, b: Option<u64>) {
        if let Some(b) = b {
            *a = Some(a.unwrap_or(0) + b);
        }
    }
    plus(&mut acc.input_tokens, u.input_tokens);
    plus(&mut acc.output_tokens, u.output_tokens);
    plus(&mut acc.cache_read_tokens, u.cache_read_tokens);
    plus(&mut acc.cache_write_tokens, u.cache_write_tokens);
    plus(&mut acc.reasoning_tokens, u.reasoning_tokens);
    if let Some(c) = u.cost_usd {
        acc.cost_usd = Some(acc.cost_usd.unwrap_or(0.0) + c);
    }
}

fn usage_line(u: &Usage) -> String {
    let mut bits = Vec::new();
    let mut push = |k: &str, v: Option<u64>| {
        if let Some(v) = v {
            bits.push(format!("{k} {v}"));
        }
    };
    push("input", u.input_tokens);
    push("output", u.output_tokens);
    push("cache read", u.cache_read_tokens);
    push("cache write", u.cache_write_tokens);
    push("reasoning", u.reasoning_tokens);
    if let Some(c) = u.cost_usd {
        let src = u
            .cost_source
            .as_deref()
            .map(|s| format!(" ({s})"))
            .unwrap_or_default();
        bits.push(format!("cost ${c:.4}{src}"));
    }
    if bits.is_empty() {
        "no counts reported".into()
    } else {
        bits.join(" · ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rhand_core::{ReadStats, SessionRef};

    fn ev(seq: u64, kind: EventKind) -> Event {
        Event {
            seq,
            ts: None,
            src: Some(seq),
            kind,
        }
    }

    #[test]
    fn unknown_events_collapse_into_one_trailing_line() {
        let t = Transcript {
            session: SessionRef {
                harness: "claude".into(),
                native_session_id: "s".into(),
                path: "/x".into(),
                cwd: None,
                started_at: None,
                updated_at: None,
                title: None,
            },
            events: vec![
                ev(
                    1,
                    EventKind::Unknown {
                        native_type: "foo".into(),
                    },
                ),
                ev(2, EventKind::Notice { text: "hi".into() }),
                ev(
                    3,
                    EventKind::Unknown {
                        native_type: "bar".into(),
                    },
                ),
                ev(
                    4,
                    EventKind::Unknown {
                        native_type: "foo".into(),
                    },
                ),
            ],
            stats: ReadStats::default(),
        };
        let md = to_markdown(&t);
        assert!(!md.contains("unmapped native record"), "{md}");
        assert_eq!(md.matches("unrecognized native records").count(), 1);
        assert!(
            md.trim_end()
                .ends_with("_3 unrecognized native records (types: foo, bar)_"),
            "{md}"
        );
    }
}
