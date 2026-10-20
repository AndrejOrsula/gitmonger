//! Read-only dependency analysis and stable ordering diagnostics.

mod graph;
mod resolve;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use gitmonger_vcs::{Snapshot, Storage, VcsBackend, Writer};
use serde::Serialize;

use crate::hunks::Catalog;
use crate::limits::{
    MAX_ORDER_EDGE_PATH_BYTES, MAX_ORDER_GRAPH_EDGES, MAX_PLAN_ASSIGNMENTS, MAX_PLAN_PATH_BYTES,
    MAX_SPLIT_COMMITS,
};
use crate::{CheckReport, Finding, Plan, Severity, Summary};

/// Repository or resource failure during dependency analysis.
pub use gitmonger_vcs::BackendError as OrderError;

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
        CheckReport {
            findings: self.findings.clone(),
            summary: self.summary.clone(),
        }
        .exit_code()
    }
}

impl Analysis {
    /// Read endpoint objects without changing the repository.
    ///
    /// # Errors
    /// Returns repository read failures or bounded analysis resource errors.
    pub fn read(repository: &Path, target: &str, base: &str) -> Result<Self, OrderError> {
        let backend = Writer::open(repository, Storage::Memory)?;
        let snapshot = backend.inspect(target, base)?;
        let catalog = Catalog::read(&backend, &snapshot)?;
        let (dependencies, findings) = resolve::read(&backend, &snapshot)?;
        Ok(Self {
            snapshot,
            catalog,
            dependencies,
            findings,
        })
    }

    /// Read endpoint objects and materialize hunk text only for paths with
    /// hunk assignments in the supplied plan.
    ///
    /// The returned analysis is scoped to the plan's hunk paths. Call
    /// [`Self::report`] only with plans whose hunk-referenced paths are a
    /// subset of those paths. Use [`Self::read`] when plans may change or when
    /// reporting arbitrary plans.
    ///
    /// # Errors
    /// Returns repository read failures or bounded analysis resource errors.
    pub fn read_for_plan(repository: &Path, plan: &Plan) -> Result<Self, OrderError> {
        let backend = Writer::open(repository, Storage::Memory)?;
        let snapshot = backend.inspect(&plan.meta.target, &plan.meta.base)?;
        let catalog = Catalog::read_for_plan(&backend, &snapshot, plan)?;
        let (dependencies, findings) = resolve::read(&backend, &snapshot)?;
        Ok(Self {
            snapshot,
            catalog,
            dependencies,
            findings,
        })
    }

    /// Check dependencies in the supplied unit order and suggest a stable order.
    ///
    /// # Errors
    /// Returns a resource error if the bounded unit graph cannot be allocated.
    pub fn report(&self, plan: &Plan) -> Result<OrderReport, OrderError> {
        check_plan_bounds(plan)?;
        if plan.units.len() > MAX_SPLIT_COMMITS {
            return Err(OrderError::new(
                "order.resources",
                format!("plan exceeds {MAX_SPLIT_COMMITS} units"),
            ));
        }
        let mut checked = crate::check_with_catalog(plan, &self.snapshot, &self.catalog);
        checked
            .findings
            .try_reserve(self.findings.len())
            .map_err(resources)?;
        checked.findings.extend(self.findings.iter().cloned());
        let owners = Owners::read(plan, &self.catalog);
        let edges = unit_edges(&self.dependencies, &owners, &self.catalog)?;
        let mut graph_edges = Vec::new();
        graph_edges.try_reserve(edges.len()).map_err(resources)?;
        for edge in &edges {
            graph_edges.push((edge.before - 1, edge.after - 1));
        }
        let sorted = graph::sort(plan.units.len(), &graph_edges).map_err(resources)?;
        checked
            .findings
            .try_reserve(edges.len().saturating_add(sorted.cycles.len()))
            .map_err(resources)?;
        let mut cycle_members = BTreeMap::new();
        let mut cycles = Vec::new();
        cycles.try_reserve(sorted.cycles.len()).map_err(resources)?;
        for (component, cycle) in sorted.cycles.into_iter().enumerate() {
            let mut units = Vec::new();
            units.try_reserve(cycle.len()).map_err(resources)?;
            for node in cycle {
                cycle_members.insert(node + 1, component);
                units.push(node + 1);
            }
            checked.findings.push(Finding {
                code: "order.cycle".into(),
                severity: Severity::Warn,
                path: None,
                unit: units.first().copied(),
                message: format!(
                    "dependency cycle contains units {units:?}; review or merge this component"
                ),
            });
            cycles.push(units);
        }
        for edge in &edges {
            let same_cycle = cycle_members
                .get(&edge.before)
                .is_some_and(|id| Some(id) == cycle_members.get(&edge.after));
            if edge.before > edge.after && !same_cycle {
                checked.findings.push(Finding {
                    code: "order.forward_reference".into(),
                    severity: Severity::Error,
                    path: Some(if edge.deletion {
                        edge.prerequisite.clone()
                    } else {
                        edge.consumer.clone()
                    }),
                    unit: Some(edge.after),
                    message: format!(
                        "unit {} must precede unit {} for {} and {}{}",
                        edge.before,
                        edge.after,
                        edge.prerequisite,
                        edge.consumer,
                        if edge.deletion {
                            " (dependency removal)"
                        } else {
                            ""
                        }
                    ),
                });
            }
        }
        let mut suggested_order = sorted.order;
        for node in &mut suggested_order {
            *node += 1;
        }
        let mut report_edges = Vec::new();
        report_edges.try_reserve(edges.len()).map_err(resources)?;
        report_edges.extend(edges);
        Ok(OrderReport {
            findings: checked.findings,
            summary: checked.summary,
            edges: report_edges,
            cycles,
            suggested_order,
        })
    }
}

fn check_plan_bounds(plan: &Plan) -> Result<(), OrderError> {
    let mut assignments = 0_usize;
    let mut path_bytes = 0_usize;
    for unit in &plan.units {
        assignments = assignments
            .checked_add(unit.paths.len())
            .and_then(|count| count.checked_add(unit.hunks.len()))
            .ok_or_else(|| resources("assignment count overflow"))?;
        for path in unit
            .paths
            .iter()
            .chain(unit.hunks.iter().map(|hunk| &hunk.path))
        {
            path_bytes = path_bytes
                .checked_add(path.len())
                .ok_or_else(|| resources("assignment path text overflow"))?;
        }
        if assignments > MAX_PLAN_ASSIGNMENTS || path_bytes > MAX_PLAN_PATH_BYTES {
            const _: () = assert!(
                MAX_PLAN_ASSIGNMENTS == 1_000_000,
                "the message below spells the assignment limit as one million"
            );
            return Err(resources(format!(
                "plan exceeds one million assignments or {} of assignment path text",
                BinarySize(MAX_PLAN_PATH_BYTES)
            )));
        }
    }
    Ok(())
}

fn unit_edges(
    dependencies: &[PathDependency],
    owners: &Owners,
    catalog: &Catalog,
) -> Result<BTreeSet<OrderEdge>, OrderError> {
    let mut edges = BTreeSet::new();
    let mut path_bytes = 0_usize;
    for dependency in dependencies {
        let consumers = owners.consumers(dependency, catalog);
        let Some(prerequisites) = owners.paths.get(&dependency.prerequisite) else {
            continue;
        };
        for consumer in &consumers {
            for prerequisite in prerequisites {
                if consumer == prerequisite {
                    continue;
                }
                let (before, after) = if dependency.deletion {
                    (*consumer, *prerequisite)
                } else {
                    (*prerequisite, *consumer)
                };
                if edges.len() >= MAX_ORDER_GRAPH_EDGES {
                    const _: () = assert!(
                        MAX_ORDER_GRAPH_EDGES == 1_000_000,
                        "the message below spells the edge limit as one million"
                    );
                    return Err(OrderError::new(
                        "order.resources",
                        "dependency graph exceeds one million edges",
                    ));
                }
                path_bytes = path_bytes
                    .checked_add(dependency.consumer.len())
                    .and_then(|bytes| bytes.checked_add(dependency.prerequisite.len()))
                    .ok_or_else(|| resources("unit edge path text overflow"))?;
                if path_bytes > MAX_ORDER_EDGE_PATH_BYTES {
                    return Err(resources(format!(
                        "unit edge path text exceeds {}",
                        BinarySize(MAX_ORDER_EDGE_PATH_BYTES)
                    )));
                }
                edges.insert(OrderEdge {
                    before,
                    after,
                    consumer: dependency.consumer.clone(),
                    prerequisite: dependency.prerequisite.clone(),
                    deletion: dependency.deletion,
                });
            }
        }
    }
    Ok(edges)
}

#[derive(Default)]
struct Owners {
    paths: BTreeMap<String, BTreeSet<usize>>,
    whole: BTreeMap<String, BTreeSet<usize>>,
    hunks: BTreeMap<(String, usize), BTreeSet<usize>>,
}

impl Owners {
    fn read(plan: &Plan, catalog: &Catalog) -> Self {
        let mut result = Self::default();
        for (index, unit) in plan.units.iter().enumerate() {
            for path in &unit.paths {
                result
                    .paths
                    .entry(path.clone())
                    .or_default()
                    .insert(index + 1);
                result
                    .whole
                    .entry(path.clone())
                    .or_default()
                    .insert(index + 1);
            }
            for hunk in &unit.hunks {
                if let Ok(address) = catalog.resolve(hunk) {
                    result
                        .paths
                        .entry(hunk.path.clone())
                        .or_default()
                        .insert(index + 1);
                    result
                        .hunks
                        .entry((hunk.path.clone(), address))
                        .or_default()
                        .insert(index + 1);
                }
            }
        }
        result
    }

    fn consumers(&self, dependency: &PathDependency, catalog: &Catalog) -> BTreeSet<usize> {
        let mut owners = self
            .whole
            .get(&dependency.consumer)
            .cloned()
            .unwrap_or_default();
        if let Some(file) = catalog.paths.get(&dependency.consumer) {
            for hunk in &file.info.hunks {
                let (start, end) = if dependency.deletion {
                    (hunk.before_start, hunk.before_end)
                } else {
                    (hunk.after_start, hunk.after_end)
                };
                if start < dependency.end_line
                    && dependency.start_line < end
                    && let Some(units) = self.hunks.get(&(dependency.consumer.clone(), hunk.index))
                {
                    owners.extend(units);
                }
            }
        }
        owners
    }
}

fn resources(error: impl std::fmt::Display) -> OrderError {
    OrderError::new("order.resources", error.to_string())
}

/// A byte limit rendered for a resource message: whole binary units, as in
/// `16 KiB` or `64 MiB`, else grouped bytes.
///
/// Core messages format their limit constants with this and [`Grouped`]
/// rather than spelling the values, so the text follows the constant. The
/// rendering matches the one the documentation tests quote.
#[derive(Clone, Copy, Debug)]
pub(crate) struct BinarySize(pub(crate) usize);

impl std::fmt::Display for BinarySize {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        const KIB: usize = 1024;
        const MIB: usize = 1024 * KIB;
        let bytes = self.0;
        if bytes != 0 && bytes.is_multiple_of(MIB) {
            write!(formatter, "{} MiB", bytes / MIB)
        } else if bytes != 0 && bytes.is_multiple_of(KIB) {
            write!(formatter, "{} KiB", bytes / KIB)
        } else {
            write!(formatter, "{} bytes", Grouped(bytes))
        }
    }
}

/// A count limit rendered for a resource message with comma thousands
/// separators, as in `1,024`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Grouped(pub(crate) usize);

impl std::fmt::Display for Grouped {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let count = self.0;
        if count < 1000 {
            write!(formatter, "{count}")
        } else {
            write!(formatter, "{},{:03}", Self(count / 1000), count % 1000)
        }
    }
}

/// Report dependency violations without modifying a plan or repository.
///
/// # Errors
/// Returns endpoint read errors or resource-limit failures.
pub fn order(repository: &Path, plan: &Plan) -> Result<OrderReport, OrderError> {
    Analysis::read_for_plan(repository, plan)?.report(plan)
}
