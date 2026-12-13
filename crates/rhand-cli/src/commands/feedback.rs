//! CLI formatting over the shared local feedback journal.

use crate::exit::{self, CliError, CliResult};
use crate::render;
use clap::{Args as ClapArgs, Subcommand};
use rhand_runtime::{
    feedback::{self, Source, Submission},
    RunStore,
};

#[derive(Debug, ClapArgs)]
#[command(args_conflicts_with_subcommands = true, subcommand_negates_reqs = true)]
pub struct Args {
    #[command(subcommand)]
    action: Option<Action>,
    /// Feedback text, an existing report file (stored by reference), or '-' for stdin.
    #[arg(value_name = "TEXT|PATH|-", required = true)]
    input: Option<String>,
    /// Kind of firsthand feedback.
    #[arg(short = 'k', long, value_parser = feedback::KINDS, default_value = "other")]
    kind: String,
    /// The rhand command you ran.
    #[arg(long)]
    command: Option<String>,
    /// Existing run id or unique prefix (see `rhand runs`).
    #[arg(long = "run", value_parser = crate::cli::nonempty_run_id)]
    run_id: Option<String>,
    /// Print the saved rhand.feedback/v1 record.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Subcommand)]
enum Action {
    /// Show recent feedback, newest first.
    List {
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// Print an array of rhand.feedback/v1 records.
        #[arg(long)]
        json: bool,
    },
}

fn feedback_error(error: feedback::Error) -> CliError {
    match error {
        feedback::Error::Usage(message) => CliError::usage(message),
        feedback::Error::Failed(message) => CliError::failed(message),
        feedback::Error::Io(error) => error.into(),
        feedback::Error::Runtime(error) => error.into(),
    }
}

pub fn run(args: Args) -> CliResult {
    let store = RunStore::open_default()?;
    let path = feedback::path(&store);
    if let Some(Action::List { limit, json }) = args.action {
        let records = feedback::list(&path, limit).map_err(feedback_error)?;
        if json {
            render::print_line(&records)?;
        } else {
            for record in records {
                let summary = record
                    .text
                    .as_deref()
                    .map(str::to_owned)
                    .unwrap_or_else(|| {
                        record
                            .file
                            .as_ref()
                            .map(|f| f.path.display().to_string())
                            .unwrap_or_default()
                    });
                render::write_stdout(&format!(
                    "{} {} {} {}\n",
                    record.id,
                    record.at,
                    record.kind.as_str(),
                    summary.replace('\n', "\\n").replace('\r', "\\r")
                ))?;
            }
        }
        return Ok(exit::SUCCEEDED);
    }
    let input = args
        .input
        .as_deref()
        .ok_or_else(|| CliError::usage("pass feedback text, a report file, or '-' for stdin"))?;
    let record = feedback::submit(
        &store,
        Submission {
            kind: args.kind.parse()?,
            source: Source::Auto(input),
            command: args.command,
            run_id: args.run_id.as_deref(),
        },
        concat!(
            "rhand ",
            env!("CARGO_PKG_VERSION"),
            " (",
            env!("RHAND_BUILD_COMMIT"),
            ")"
        ),
        rhand_runtime::current_invoker(),
    )
    .map_err(feedback_error)?;
    if args.json {
        render::print_line(&record)?;
    } else {
        render::write_stdout(&format!(
            "feedback {} saved to {}\n",
            record.id,
            path.display()
        ))?;
    }
    Ok(exit::SUCCEEDED)
}
