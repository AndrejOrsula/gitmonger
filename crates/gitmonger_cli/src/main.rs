#![forbid(unsafe_code)]
//! gitmonger CLI entry point.

use std::process::ExitCode;

fn main() -> ExitCode {
    sigpipe::reset();
    gitmonger_cli::run()
}
