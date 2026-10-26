#![forbid(unsafe_code)]
//! Command-line interface for gitmonger.

pub mod cli;
pub mod error;
pub mod findings;
pub mod gate;
pub mod generated;
pub mod interop;
mod interrupt;
mod limits;
mod logging;
pub mod output;

mod run;
pub use run::run;
