#![forbid(unsafe_code)]
//! Check the plan schema, local links and git-absorb interoperability.

pub mod absorb;
mod command;
mod limits;
pub mod links;
mod schema;

pub use command::{run, run_with};
pub use schema::{Error, schema_json, workspace_schemas};
