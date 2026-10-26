//! Core's resource limits and the shared accounting that enforces them.
//!
//! [`limits`] defines every core limit and is re-exported as
//! `gitmonger_core::limits`. This module also bounds retained commit metadata,
//! administrative reference inventories and plan assignments.

mod assignments;
mod metadata;
mod refs;

pub mod limits;

pub(crate) use assignments::plan_assignment_error;
pub(crate) use metadata::{add_retained, copy_signature, copy_text, ensure_retained, record_bytes};
pub(crate) use refs::{ensure_gitmonger_ref_room, gitmonger_refs};

#[cfg(test)]
pub(crate) use refs::create_numbered_refs;
