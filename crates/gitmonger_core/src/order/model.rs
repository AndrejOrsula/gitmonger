use gitmonger_vcs::Snapshot;
use serde::Serialize;

use crate::hunks::Catalog;
use crate::{Finding, Summary};

/// A resolved reference between two changed paths.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct PathDependency {
    /// Path containing the reference.
    pub consumer: String,
    /// Path referenced by the consumer.
    pub prerequisite: String,
    /// Zero-based first source line containing the reference.
    pub start_line: usize,
    /// Exclusive end of the reference's source line span.
    pub end_line: usize,
    /// Whether this reference declares an out-of-line module.
    pub declaration: bool,
    /// Whether this is a base-side reference to a deleted dependency.
    pub deletion: bool,
}

/// Endpoint evidence shared by checking and the dependency planner.
#[derive(Debug)]
pub struct Analysis {
    /// Resolved repository state and net changes.
    pub snapshot: Snapshot,
    /// Canonical endpoint hunk addresses.
    pub catalog: Catalog,
    /// Resolved, sorted references between changed paths.
    pub dependencies: Vec<PathDependency>,
    /// Extraction gaps and other advisory diagnostics.
    pub findings: Vec<Finding>,
}

/// One ordering constraint between authored plan units.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize)]
pub struct OrderEdge {
    /// One-based unit that must occur first.
    pub before: usize,
    /// One-based unit that consumes the prerequisite.
    pub after: usize,
    /// Source path containing the reference.
    pub consumer: String,
    /// Referenced repository-relative path.
    pub prerequisite: String,
    /// True when removing a dependency reverses the usual ordering.
    pub deletion: bool,
}

/// Read-only dependency report; the input plan is never reordered in place.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct OrderReport {
    /// Coverage, extraction and ordering diagnostics.
    pub findings: Vec<Finding>,
    /// Counts of plan units and changed paths.
    pub summary: Summary,
    /// Deterministic constraints between units.
    pub edges: Vec<OrderEdge>,
    /// Strongly connected components, each containing one-based unit numbers.
    pub cycles: Vec<Vec<usize>>,
    /// Stable proposed order, expressed as one-based original unit numbers.
    pub suggested_order: Vec<usize>,
}

impl OrderReport {
    /// Return the usual repository/plan error classification.
    #[must_use]
    pub fn exit_code(&self) -> u8 {
        crate::check::report_exit_code(&self.findings)
    }
}
