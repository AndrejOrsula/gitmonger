//! Shared structural replacement groups for built-in planner strategies.

use gitmonger_core::Snapshot;

/// Changed path groups that must be committed together to keep every prefix a tree.
pub(crate) fn replacement_groups(snapshot: &Snapshot) -> Vec<Vec<&str>> {
    gitmonger_core::structural::replacement_groups(snapshot)
}
