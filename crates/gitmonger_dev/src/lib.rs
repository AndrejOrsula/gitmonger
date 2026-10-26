#![forbid(unsafe_code)]
//! Development tooling and generated documentation support.

pub mod absorb;
mod command;
mod limits;
pub mod links;
mod schema;

pub use command::{run, run_with};
pub use schema::{Error, schema_json, workspace_schemas};
