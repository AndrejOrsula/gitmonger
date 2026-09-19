#![forbid(unsafe_code)]
//! Thin binary entry point for development tooling.

fn main() -> std::process::ExitCode {
    gitmonger_dev::run()
}
