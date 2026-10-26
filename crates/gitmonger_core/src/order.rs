//! Read-only dependency analysis and stable ordering diagnostics.

mod graph;
mod model;
mod report;
mod resolve;
mod resource;

use std::path::Path;

use crate::Plan;

/// Repository or resource failure during dependency analysis.
pub use gitmonger_vcs::BackendError as OrderError;
pub use model::{Analysis, OrderEdge, OrderReport, PathDependency};
pub(crate) use resource::resources;
pub(crate) use resource::{BinarySize, Grouped};

/// Report dependency violations without modifying a plan or repository.
///
/// # Errors
/// Returns endpoint read errors, source extraction errors, or resource-limit failures.
pub fn order(repository: &Path, plan: &Plan) -> Result<OrderReport, OrderError> {
    Analysis::read_for_plan(repository, plan)?.report(plan)
}
