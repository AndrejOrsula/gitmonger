#![forbid(unsafe_code)]
//! Thin binary entry point for the command-line interface.

use std::process::ExitCode;

fn main() -> ExitCode {
    sigpipe::reset();
    gitmonger_cli::run()
}
