//! `rhand send` and `rhand inbox` (DESIGN §6.1). Thin over `rhand_mcp::mail`, the one
//! implementation the MCP tools also use; the journal protocol is `rhand_runtime::mailbox`.

use crate::cli::{InboxArgs, SendArgs};
use crate::context;
use crate::exit::{self, CliError, CliResult};
use crate::render;
use rhand_core::EventKind;
use rhand_mcp::mail::{self, Listing, SendSpec, Sent};
use rhand_runtime::mailbox::{MailState, Message, To};
use serde::Serialize;
use std::io::{BufRead, BufReader, IsTerminal, Read};
use std::time::Duration;

/// Text source rules: an explicit argument wins; `-` means stdin; absent means stdin when it is
/// not a TTY. `read_stdin` is injected for tests. The text is never rewritten.
pub fn resolve_text(
    arg: Option<&str>,
    stdin_is_tty: bool,
    read_stdin: impl FnOnce() -> std::io::Result<String>,
) -> CliResult<String> {
    match arg {
        Some("-") => {}
        Some(t) => return Ok(t.to_string()),
        None if stdin_is_tty => {
            return Err(CliError::usage(
                "no message text. Pass it as an argument (rhand send <RUN_ID> \"...\"), or pipe it on stdin (echo ... | rhand send <RUN_ID> -).",
            ))
        }
        None => {}
    }
    read_stdin().map_err(|e| CliError::usage(format!("could not read the message from stdin: {e}")))
}

fn read_all_stdin() -> std::io::Result<String> {
    let mut s = String::new();
    std::io::stdin().read_to_string(&mut s)?;
    Ok(s)
}

/// The serde word for a mailbox enum (`pending`, `agent`, `auto`, ...).
fn word<T: Serialize>(v: &T) -> String {
    serde_json::to_value(v)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

/// One line of `rhand inbox`: id, direction, state, mode, then the text on one line.
pub fn inbox_line(m: &Message) -> String {
    let one_line = m.text.replace('\r', "").replace('\n', "\\n");
    let shown: String = one_line.chars().take(80).collect();
    let more = if one_line.chars().count() > 80 {
        "..."
    } else {
        ""
    };
    format!(
        "{}  {:<6}  {:<9}  {:<7}  {shown}{more}",
        m.id,
        word(&m.to),
        m.state.as_str(),
        word(&m.mode)
    )
}

pub async fn send(args: SendArgs) -> CliResult {
    let text = resolve_text(
        args.text.as_deref(),
        std::io::stdin().is_terminal(),
        read_all_stdin,
    )?;
    let app = context::app()?;
    let spec = SendSpec {
        text,
        mode: args.mode.mode(),
        key: args.key.clone(),
    };
    let mut sent: Sent = mail::send(&app, &args.target, &spec, mail::sender_identity(), None)?;
    for w in &sent.warnings {
        eprintln!("rhand: warning: {w}");
    }
    let id = sent.message.id.clone();
    let run = sent.message.run_id.clone();
    let toward = if sent.message.to == To::Caller {
        format!("the caller of run {run}")
    } else {
        format!("run {run}")
    };
    let mut terminal = sent.message.state.is_terminal();
    let mut note = None;
    if let Some(secs) = args.wait {
        let timeout = Some(Duration::from_secs(secs));
        let w = mail::wait_message(&app, &run, &id, timeout).await?;
        sent.message = w.message;
        terminal = w.terminal;
        note = w.note;
    }
    if args.json {
        render::print_line(&mail::sent_json(&sent))?;
    } else {
        println!("{id}");
    }
    let m = &sent.message;
    if sent.duplicate {
        eprintln!(
            "rhand: message {id} to {toward} is a duplicate of an earlier send with this key (state {}); nothing was sent again",
            m.state.as_str()
        );
    } else {
        eprintln!(
            "rhand: message {id} to {toward} accepted (mode {}, state {})",
            word(&m.mode),
            m.state.as_str()
        );
    }
    if args.wait.is_none() {
        return Ok(exit::SUCCEEDED);
    }
    if m.state == MailState::Consumed {
        eprintln!("rhand: message {id} consumed");
        return Ok(exit::SUCCEEDED);
    }
    if terminal {
        eprintln!(
            "rhand: message {id} ended {}{}",
            m.state.as_str(),
            m.reason
                .as_deref()
                .map(|r| format!(": {r}"))
                .unwrap_or_default()
        );
        return Ok(exit::FAILED);
    }
    eprintln!(
        "rhand: message {id} is still {} (it was NOT withdrawn){}. See it with `rhand inbox {run}`",
        m.state.as_str(),
        note.map(|n| format!("; {n}")).unwrap_or_default()
    );
    Ok(exit::WAIT_TIMED_OUT)
}

fn print_messages(messages: &[Message], as_json: bool) -> CliResult {
    for m in messages {
        if as_json {
            render::print_line(m)?;
        } else {
            render::write_stdout(&format!("{}\n", inbox_line(m)))?;
        }
    }
    Ok(exit::SUCCEEDED)
}

fn print_listing_notices(listing: &Listing, as_json: bool) -> CliResult<()> {
    if let Some(w) = &listing.warning {
        eprintln!("rhand: warning: {w}");
    }
    if let (false, Some(close)) = (as_json, &listing.close) {
        render::write_stdout(&format!(
            "run {} mailbox closed at {} (reason: {})\n",
            listing.run_id, close.at, close.reason
        ))?;
    }
    Ok(())
}

pub fn inbox(args: InboxArgs) -> CliResult {
    let run_id = args
        .run_id
        .clone()
        .or_else(|| std::env::var("RHAND_RUN_ID").ok())
        .ok_or_else(|| {
            CliError::usage(
                "no run id. Pass one (rhand inbox <RUN_ID>), or run this inside a run, where \
                $RHAND_RUN_ID names your own run. Find run ids with `rhand runs`.",
            )
        })?;
    let run_id = crate::cli::nonempty_run_id(&run_id).map_err(CliError::usage)?;
    let app = context::app()?;
    let from = mail::sender_identity();
    if let Some(id) = &args.cancel {
        let m = mail::cancel(&app, &run_id, id, from)?;
        if args.json {
            render::print_line(&m)?;
        } else {
            println!("cancelled {}", m.id);
        }
        return Ok(exit::SUCCEEDED);
    }
    if let Some(id) = &args.steer {
        let (m, warnings) = mail::steer(&app, &run_id, id, from, None)?;
        for w in warnings {
            eprintln!("rhand: warning: {w}");
        }
        if args.json {
            render::print_line(&m)?;
        } else {
            println!("message {} is now mode {}", m.id, word(&m.mode));
        }
        return Ok(exit::SUCCEEDED);
    }
    if args.take {
        let l = mail::take(&app, &run_id)?;
        print_listing_notices(&l, args.json)?;
        if l.messages.is_empty() {
            eprintln!("rhand: run {} has no pending mail for you", l.run_id);
        }
        for m in &l.messages {
            if args.json {
                render::print_line(m)?;
            } else {
                let sender = m.from.run_id.as_deref().unwrap_or("-");
                render::write_stdout(&format!(
                    "--- message {} from run {sender} at {} ---\n{}\n",
                    m.id,
                    m.created_at,
                    m.text.trim_end_matches('\n')
                ))?;
            }
        }
        return Ok(exit::SUCCEEDED);
    }
    let l = mail::list(&app, &run_id)?;
    print_listing_notices(&l, args.json)?;
    if l.messages.is_empty() {
        eprintln!("rhand: run {} has no messages", l.run_id);
    }
    let events = match std::fs::File::open(app.store.open(&l.run_id)?.events_path()) {
        Ok(events) => events,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return print_messages(&l.messages, args.json);
        }
        Err(e) => return Err(e.into()),
    };
    for line in BufReader::new(events).lines() {
        let line = line?;
        let Ok(event) = serde_json::from_str::<rhand_core::Event>(&line) else {
            continue; // A live writer can leave a partial final event.
        };
        if let EventKind::Notice { text } = event.kind {
            if text.starts_with("declared mailbox: unparseable ") {
                eprintln!("rhand: warning: {text}");
                break;
            }
        }
    }
    print_messages(&l.messages, args.json)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_argument_wins_dash_and_piped_read_stdin_and_a_tty_needs_text() {
        let never = || -> std::io::Result<String> { panic!("stdin must not be read") };
        assert_eq!(resolve_text(Some("hi"), true, never).unwrap(), "hi");
        assert_eq!(
            resolve_text(Some("-"), true, || Ok("a\nb\n".into())).unwrap(),
            "a\nb\n",
            "stdin text is verbatim"
        );
        assert_eq!(
            resolve_text(None, false, || Ok("piped".into())).unwrap(),
            "piped"
        );
        let e = resolve_text(None, true, never).unwrap_err();
        assert_eq!(e.code, 2);
        assert!(e.message.contains("rhand send <RUN_ID> -"), "{}", e.message);
    }
}
