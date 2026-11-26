use std::process::Output;

use serde_json::Value;

mod runner;
mod state;

pub(super) use runner::cli;
pub(super) use state::state;

pub(super) fn json(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).expect("JSON command output")
}
