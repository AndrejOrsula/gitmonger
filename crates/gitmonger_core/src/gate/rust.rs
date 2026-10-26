//! Bounded reachability evidence for direct Cargo gates.
//!
//! Cargo's textual dep-info files are useful only when the gate rewrites them.
//! An old dep-info file can describe a previous compilation and therefore
//! cannot prove that the current unit was reachable. This module records a
//! fingerprint before a direct Cargo gate and accepts only new or rewritten,
//! Makefile-shaped dep-info files afterwards. A rewrite is evidenced by
//! changed bytes or a changed filesystem modification timestamp.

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
