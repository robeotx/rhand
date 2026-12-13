//! rhand's CLI as a library: a thin clap frontend over rhand_runtime::App.
//! Layout: cli.rs (args), context.rs (config/registry/store), exit.rs (codes,
//! errors), render.rs (output), commands/* (one module per command family).
//!
//! The standalone `rhand` binary is a three-line `main` over [`internal_main`] and
//! [`rhand_main`]. A Rust host that embeds rhand ("mounts" it) calls [`internal_main`]
//! first in its own `main` and spawns rhand verbs with [`command`]; every verb then runs
//! out of process in the host's own binary (DESIGN hosted §6.2). The public API is exactly
//! these three functions.

mod cli;
mod commands;
mod context;
mod exit;
mod render;

use clap::Parser;
use cli::{Cli, Command, SessionsCommand};
use commands::{doctor, freeze, list, mail, run, runs, sessions};
use exit::CliResult;
use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::path::Path;

/// The agent guide, embedded at build time so `rhand guide` always matches this binary.
const GUIDE: &str = include_str!("../AGENT-GUIDE.md");

async fn dispatch(cli: Cli) -> CliResult {
    match cli.command {
        Command::Setup { command } => commands::setup::run(command),
        Command::Feedback(args) => commands::feedback::run(args),
        Command::Run(args) => run::run(args).await,
        Command::Call(args) => commands::call::dispatch(args).await,
        Command::Describe(args) => run::describe(args),
        Command::Status {
            run_id,
            brief,
            fields,
            ..
        } => runs::status(&context::app()?, &run_id, brief, &fields),
        Command::Wait {
            event,
            run_id,
            timeout,
            idle_after,
            json,
            mail,
        } => match event {
            Some(path) => runs::wait_event(&path, timeout, json).await,
            None => runs::wait(&context::app()?, &run_id, timeout, idle_after, json, mail).await,
        },
        Command::Send(args) => mail::send(args).await,
        Command::Inbox(args) => mail::inbox(args),
        Command::Adopt { run_id, reason } => {
            runs::adopt(&context::app()?, &run_id, reason.as_deref())
        }
        Command::Cancel { run_id, wait, .. } => runs::cancel(&context::app()?, &run_id, wait).await,
        Command::Freeze { run_id, json } => freeze::run(&context::app()?.store, &run_id, json),
        Command::Logs {
            run_id,
            follow,
            no_notices,
            native,
            json,
        } => runs::logs(&context::app()?, &run_id, follow, no_notices, native, json).await,
        Command::Result { run_id, .. } => runs::result(&context::app()?, &run_id),
        Command::Runs {
            limit,
            tags,
            cwd,
            cwd_prefix,
            caller_session,
            mine,
            brief,
            fields,
            since,
            harness,
            status,
            ..
        } => runs::runs(
            &context::app()?,
            rhand_runtime::store::RunFilter {
                limit,
                tags,
                cwd,
                cwd_prefix,
                caller_session,
                mine: runs::mine(mine)?,
                harness,
                status,
                since: since
                    .as_deref()
                    .map(rhand_runtime::ledger::parse_since)
                    .transpose()
                    .map_err(exit::CliError::usage)?,
            },
            brief,
            &fields,
        ),
        Command::Usage { since, by, json } => runs::usage(since.as_deref(), &by, json),
        Command::Sessions { command } => {
            let (_, registry) = context::load()?;
            match command {
                SessionsCommand::List {
                    harness,
                    limit,
                    cwd,
                    ..
                } => {
                    // Run store is optional here: without it rows simply carry no run_id.
                    let store = rhand_runtime::RunStore::open_default().ok();
                    sessions::list(&registry, store.as_ref(), harness.as_deref(), limit, cwd)
                }
                SessionsCommand::Show {
                    id_or_path,
                    harness,
                    json,
                    format,
                    all,
                } => {
                    let format = format.unwrap_or(if json {
                        cli::SessionFormat::Json
                    } else {
                        cli::SessionFormat::Text
                    });
                    sessions::show(&registry, &id_or_path, harness.as_deref(), format, all)
                }
            }
        }
        Command::List {
            what,
            json,
            template,
        } => {
            if template {
                return list::template(what);
            }
            let (config, registry) = context::load()?;
            list::list(&config, &registry, what, json)
        }
        Command::Doctor {
            probe,
            effort,
            json,
        } => match probe {
            Some(aliases) => doctor::probe(aliases, effort, json).await,
            None => doctor::doctor(json).await,
        },
        Command::Login {
            harness,
            native_args,
        } => commands::login::run(harness, native_args).await,
        Command::Mcp {
            max_perms,
            local_feedback,
        } => {
            rhand_mcp::serve_stdio_with_feedback(context::app()?, max_perms, local_feedback)
                .await?;
            Ok(exit::SUCCEEDED)
        }
        Command::Guide => {
            render::write_stdout(GUIDE)?;
            Ok(exit::SUCCEEDED)
        }
        Command::Schema { what, .. } => {
            let schema = rhand_runtime::schemas()
                .into_iter()
                .find(|(k, _)| *k == what.key())
                .map(|(_, v)| v)
                .ok_or_else(|| {
                    exit::CliError::usage(format!("no schema named '{}' in this build", what.key()))
                })?;
            render::print_line(&schema)?;
            Ok(exit::SUCCEEDED)
        }
        Command::Supervise { run_id } => {
            // Hosted: the snapshot is read and installed before config and registry
            // validation, and every hosted failure settles the record (H2S-M4).
            let hosted =
                std::env::var_os(rhand_runtime::host::HOST_VAR).is_some_and(|v| !v.is_empty());
            let r = if hosted {
                rhand_runtime::app::supervise_hosted(&run_id, || {
                    context::app().map_err(|e| e.message)
                })
                .await?
            } else {
                context::app()?.supervise(&run_id).await?
            };
            Ok(exit::for_status(r.status))
        }
    }
}

/// Run rhand with `args` (`args[0]` is the program name, as in `std::env::args_os()`) and
/// return its process exit code. Nothing in here calls `process::exit` except clap's own
/// usage/`--help`/`--version` handling, which prints and exits exactly as the standalone binary.
///
/// This installs a process-wide panic hook, signal handlers and (for `run`) child-subreaper
/// state, and builds its own tokio runtime: call it only in a process that is dedicated to
/// one rhand invocation (the standalone binary, or a host re-exec'd through [`command`]).
pub fn rhand_main<I, T>(args: I) -> i32
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let args: Vec<OsString> = args.into_iter().map(Into::into).collect();
    // `rhand __api` is the api harness child: raw stdin/stdout protocol owned by
    // rhand-api, so it is dispatched before clap (which would reject its `--version`).
    if args.get(1).map(OsString::as_os_str) == Some(OsStr::new("__api")) {
        return rhand_api::child_main();
    }
    // A closed stdout (`rhand ... | head`) is not an error worth a message or a panic report.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if !exit::panic_message(info.payload()).contains("Broken pipe") {
            default_hook(info);
        }
    }));
    // clap prints usage errors itself and exits 2.
    let cli = Cli::parse_from(&args);
    // Hosted mode (RHAND_HOST): replace the env with the host's, while still single-threaded.
    // `__supervise` takes its snapshot from the launcher's payload instead (never re-reads H).
    if !matches!(cli.command, Command::Supervise { .. }) {
        if let Err(e) = rhand_runtime::host::apply() {
            eprintln!("rhand: {e}");
            return exit::USAGE;
        }
    }
    let rt = match tokio::runtime::Runtime::new() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("rhand: cannot start the async runtime: {e}");
            return exit::FAILED;
        }
    };
    // Safety net: an adapter bug must never surface as Rust's exit 101. The default panic hook
    // has already printed the location; this adds a typed line and exit 1.
    let outcome =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| rt.block_on(dispatch(cli))));
    let code = match outcome {
        Ok(Ok(code)) => code,
        Ok(Err(e)) if e.message == exit::BROKEN_PIPE => exit::BROKEN_PIPE_CODE,
        Ok(Err(e)) => {
            eprintln!("rhand: {e}");
            e.code
        }
        Err(p) if exit::panic_message(&*p).contains("Broken pipe") => exit::BROKEN_PIPE_CODE,
        Err(p) => {
            eprintln!(
                "rhand: internal error (panic): {}. This is an rhand bug; please report it.",
                exit::panic_message(&*p)
            );
            exit::FAILED
        }
    };
    let _ = std::io::stdout().flush();
    code
}

/// The re-exec entry points that a host binary routes to rhand.
const HIDDEN_ENTRY: &str = "__rhand";

/// Route the process to rhand when it was started as rhand's own child. **Call this FIRST in
/// the host's synchronous `main`**, before any async runtime, GUI toolkit, single-instance
/// lock, logger or telemetry is initialised: a re-exec'd host binary runs the host's `main`,
/// so anything started earlier would run twice (a second window instead of a supervisor).
/// A host whose `main` is an async-main macro has already built a runtime and does not meet
/// this precondition; put the call in a plain `fn main` that then starts its runtime.
///
/// - `argv[1] == "__rhand"`: run rhand on `["rhand", argv[2..]]` and exit with its code.
/// - `argv[1] == "__supervise"` or `"__api"`: run rhand on `["rhand", argv[1..]]` and exit
///   (the detached supervisor and the api harness child re-exec `current_exe()`).
/// - anything else: return, and the host carries on.
pub fn internal_main() {
    let argv: Vec<OsString> = std::env::args_os().collect();
    let rhand_args: Vec<OsString> = match argv.get(1).and_then(|a| a.to_str()) {
        Some(HIDDEN_ENTRY) => std::iter::once(OsString::from("rhand"))
            .chain(argv.into_iter().skip(2))
            .collect(),
        Some("__supervise" | "__api") => std::iter::once(OsString::from("rhand"))
            .chain(argv.into_iter().skip(1))
            .collect(),
        _ => return,
    };
    std::process::exit(rhand_main(rhand_args));
}

/// A [`Command`](std::process::Command) that runs `rhand <args>` inside this binary:
/// `current_exe() __rhand <args>`. `RHAND_HOST` is set to `host` when given; with `None` the
/// child inherits this process's environment unchanged. On Linux the child gets
/// `PR_SET_PDEATHSIG = SIGTERM`, so it does not outlive the host (the signal fires when the
/// spawning *thread* exits, so spawn from a thread that lives as long as the child).
///
/// The host chooses `.exec()`, `.status()` or `.output()`. The binary at `current_exe()` must
/// call [`internal_main`] first in a synchronous `main`, or the child starts the host app.
///
/// # Errors
/// Fails if this process's own executable path cannot be resolved (`current_exe()`). There is
/// deliberately no fallback to a `rhand` found on `PATH`: that could be another version.
pub fn command<I, S>(args: I, host: Option<&Path>) -> std::io::Result<std::process::Command>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let exe = std::env::current_exe().map_err(|e| {
        std::io::Error::new(
            e.kind(),
            format!("rhand: cannot locate this program's own executable (current_exe failed: {e}); refusing to fall back to a `rhand` on PATH, which could be a different version"),
        )
    })?;
    let mut cmd = std::process::Command::new(exe);
    cmd.arg(HIDDEN_ENTRY).args(args);
    if let Some(host) = host {
        cmd.env("RHAND_HOST", host);
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;
        let parent = std::process::id() as libc::pid_t;
        // SAFETY: the closure only calls prctl(2), getppid(2) and _exit(2), all async-signal-safe.
        unsafe {
            cmd.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM as libc::c_ulong) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                // The parent may have died between fork and prctl; the signal would then
                // never fire. getppid() != the spawner means we were reparented: stop now.
                if libc::getppid() != parent {
                    libc::_exit(1);
                }
                Ok(())
            });
        }
    }
    Ok(cmd)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_of(cmd: &std::process::Command, key: &str) -> Option<Option<OsString>> {
        cmd.get_envs()
            .find(|(k, _)| *k == OsStr::new(key))
            .map(|(_, v)| v.map(OsStr::to_owned))
    }

    #[test]
    fn command_sets_rhand_host_only_when_given() {
        let host = Path::new("/some/host.toml");
        let with = command(["status", "x"], Some(host)).unwrap();
        assert_eq!(
            env_of(&with, "RHAND_HOST"),
            Some(Some(host.as_os_str().to_owned()))
        );
        let without = command(["status", "x"], None).unwrap();
        assert_eq!(
            env_of(&without, "RHAND_HOST"),
            None,
            "None must inherit, not set"
        );
    }

    #[test]
    fn command_runs_this_exe_with_the_hidden_dispatcher_first() {
        let cmd = command(["run", "--help"], None).unwrap();
        assert_eq!(cmd.get_program(), std::env::current_exe().unwrap());
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(args, ["__rhand", "run", "--help"]);
    }
}
