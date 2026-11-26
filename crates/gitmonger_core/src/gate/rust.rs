//! Lists the Rust sources a Cargo command used. Only new or changed dep-info
//! files count. Older files may describe an earlier build.

mod api;
mod dep_info;
mod evidence;
mod invocation;
mod makefile;
mod metadata;
mod negative;
mod paths;

pub(super) use api::capture_before_with_target_dir;
pub use api::{DepSnapshot, ProbeError, RustEvidence, capture_before};
#[cfg(test)]
use invocation::CargoInvocation;
pub(super) use invocation::{can_isolate_target_dir, is_cargo_gate};

#[cfg(test)]
mod tests;
