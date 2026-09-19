#![forbid(unsafe_code)]
//! Thin binary entry point for the command-line interface.

fn main() -> std::process::ExitCode {
    sigpipe::reset();
    gitmonger_cli::run()
}
