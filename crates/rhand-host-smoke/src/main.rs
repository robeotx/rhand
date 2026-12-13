//! `hostsmoke`: the smallest realistic Rust host that mounts rhand (DESIGN hosted §6.2, T10).
//! Test-only and never shipped. Like a real host's own command tree, it knows one verb,
//! `rhand`: `hostsmoke rhand <args>` runs `rhand <args>` out of process in this very binary and
//! mirrors the exit code. Anything else is an unknown command (exit 2), so the hidden
//! `__supervise` and `__api` re-exec words reach rhand only through `internal_main`.

fn main() {
    // Must be first: a re-exec'd hostsmoke (`__rhand`, `__supervise`, `__api`) becomes rhand here.
    rhand_cli::internal_main();

    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    match args.first().and_then(|a| a.to_str()) {
        Some("rhand") => {}
        other => {
            let shown = other.map_or_else(
                || {
                    args.first()
                        .map_or(String::new(), |a| a.to_string_lossy().into_owned())
                },
                str::to_owned,
            );
            eprintln!("hostsmoke: unknown command '{shown}'");
            std::process::exit(2);
        }
    }
    let status = rhand_cli::command(&args[1..], None).and_then(|mut c| c.status());
    match status {
        Ok(status) => std::process::exit(status.code().unwrap_or(1)),
        Err(e) => {
            eprintln!("hostsmoke: cannot run rhand: {e}");
            std::process::exit(1);
        }
    }
}
