//! MCP server (stdio, newline-delimited JSON-RPC 2.0) over `rhand_runtime::App`.
//!
//! Layers: `tools` (catalogue + argument mapping) -> `server` (pure dispatch over
//! a `Backend`) -> this file (line I/O, concurrency). stdout carries protocol
//! messages only; all diagnostics go to stderr.

pub mod backend;
pub mod hints;
pub mod mail;
pub mod server;
pub mod tools;

pub use backend::{AppBackend, Backend, InboxOp, SessionsQuery};
pub use hints::{cancel_outcome_note, cancel_outcome_word, failure_hint};
pub use server::Server;

use rhand_core::{Perms, RhandError};
use rhand_runtime::App;
use std::rc::Rc;
use std::time::Duration;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::task::{JoinSet, LocalSet};

/// How long to let in-flight requests finish after stdin reaches EOF.
const DRAIN_GRACE: Duration = Duration::from_secs(10);

/// The effective ceiling: the `--max-perms` flag, else the config value. A `native` ceiling is
/// rejected here, before the server starts: native passes no flags, so it cannot bound anything.
pub fn resolve_ceiling(flag: Option<Perms>, config: Perms) -> Result<Perms, RhandError> {
    let (ceiling, source) = match flag {
        Some(p) => (p, "the --max-perms flag"),
        None => (config, "[mcp] max_perms in the user config"),
    };
    if ceiling == Perms::Native {
        return Err(RhandError::Config(format!(
            "invalid MCP ceiling 'native' (set by {source}): native passes no permission flags, so the \
             harness's own default applies and cannot be a bound. Use one of: read-only, workspace-write \
             (the default), yolo."
        )));
    }
    Ok(ceiling)
}

/// Serve MCP on stdin/stdout until EOF. `max_perms` (the operator's `--max-perms`) overrides the
/// config ceiling (`[mcp] max_perms`, default workspace-write) for every rhand_run/rhand_start.
pub async fn serve_stdio(app: App, max_perms: Option<Perms>) -> Result<(), RhandError> {
    serve_stdio_with_feedback(app, max_perms, false).await
}

/// Allow the two journal tools only when the server operator explicitly enables them.
pub async fn serve_stdio_with_feedback(
    app: App,
    max_perms: Option<Perms>,
    local_feedback: bool,
) -> Result<(), RhandError> {
    let max_perms = resolve_ceiling(max_perms, app.config.mcp_max_perms())?;
    let reader = tokio::io::BufReader::new(tokio::io::stdin());
    serve(
        Server::with_feedback(AppBackend { app, max_perms }, local_feedback),
        reader,
        tokio::io::stdout(),
    )
    .await
}

/// Serve any backend over any line-oriented reader/writer. Each request runs as
/// its own local task so a long `rhand_run` never blocks `ping` or other calls;
/// responses are serialised through one writer, one JSON object per line.
pub async fn serve_io<B, R, W>(backend: B, reader: R, writer: W) -> Result<(), RhandError>
where
    B: Backend + 'static,
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin + 'static,
{
    serve(Server::new(backend), reader, writer).await
}

async fn serve<B, R, W>(server: Server<B>, reader: R, writer: W) -> Result<(), RhandError>
where
    B: Backend + 'static,
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin + 'static,
{
    let local = LocalSet::new();
    local
        .run_until(async move {
            let server = Rc::new(server);
            let (tx, mut rx) = mpsc::unbounded_channel::<String>();
            let writer_task = tokio::task::spawn_local(async move {
                let mut writer = writer;
                while let Some(line) = rx.recv().await {
                    if writer.write_all(line.as_bytes()).await.is_err()
                        || writer.write_all(b"\n").await.is_err()
                        || writer.flush().await.is_err()
                    {
                        eprintln!("rhand mcp: stdout closed; dropping further responses");
                        break;
                    }
                }
            });

            let mut inflight: JoinSet<()> = JoinSet::new();
            let mut lines = reader.lines();
            while let Some(line) = lines.next_line().await? {
                if line.trim().is_empty() {
                    continue;
                }
                let (server, tx) = (server.clone(), tx.clone());
                inflight.spawn_local(async move {
                    if let Some(resp) = server.handle_line(&line).await {
                        let _ = tx.send(resp.to_string());
                    }
                });
            }
            // EOF: let quick calls answer, but do not hang forever on a long wait.
            let drain = async { while inflight.join_next().await.is_some() {} };
            if tokio::time::timeout(DRAIN_GRACE, drain).await.is_err() {
                eprintln!("rhand mcp: stdin closed with requests still running; exiting (runs continue in the background)");
                inflight.abort_all();
            }
            drop(tx);
            let _ = writer_task.await;
            Ok(())
        })
        .await
}
