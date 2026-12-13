//! The `rhand` binary: see the library crate for everything.

fn main() {
    rhand_cli::internal_main();
    std::process::exit(rhand_cli::rhand_main(std::env::args_os()))
}
