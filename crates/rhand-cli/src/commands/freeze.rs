use crate::{exit, render};
use rhand_runtime::{freeze, RunStore};

pub fn run(store: &RunStore, run_id: &str, json: bool) -> exit::CliResult {
    let receipt = freeze::freeze(store, run_id)?;
    if json {
        render::print_line(&receipt)?;
    } else {
        let outcome = if receipt.partial {
            "partial pause"
        } else {
            "verified scopes paused"
        };
        println!("{}: {outcome}", receipt.run_id);
        println!("{}", receipt.coverage);
        for (label, scopes) in [
            ("frozen", &receipt.frozen),
            ("pre-existing freeze", &receipt.pre_existing),
        ] {
            for scope in scopes {
                println!(
                    "{label}: {} (InvocationID {})",
                    scope.unit, scope.invocation_id
                );
            }
        }
        for process in &receipt.uncovered {
            println!("uncovered process {} in {}", process.pid, process.cgroup);
        }
        for error in &receipt.errors {
            eprintln!("rhand: freeze: {error}");
        }
        println!("{}", receipt.manual_thaw_policy);
        for candidate in &receipt.manual_thaw {
            println!(
                "{} # InvocationID {}",
                candidate.command, candidate.scope.invocation_id
            );
        }
        println!("Receipt path {}", receipt.record_path.display());
    }
    Ok(if receipt.partial {
        exit::FAILED
    } else {
        exit::SUCCEEDED
    })
}
