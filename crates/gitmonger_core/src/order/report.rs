use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use gitmonger_vcs::{Storage, VcsBackend, Writer};

use super::graph;
use super::resolve;
use super::{Analysis, BinarySize, OrderEdge, OrderError, OrderReport, PathDependency, Plan};
use crate::hunks::Catalog;
use crate::limits::{
    MAX_ORDER_EDGE_PATH_BYTES, MAX_ORDER_GRAPH_EDGES, MAX_PLAN_ASSIGNMENTS, MAX_PLAN_PATH_BYTES,
    MAX_SPLIT_COMMITS,
};
use crate::{Finding, Severity};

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
        if plan.units.len() > MAX_SPLIT_COMMITS {
            return Err(OrderError::new(
                "order.resources",
                format!("plan exceeds {MAX_SPLIT_COMMITS} units"),
            ));
        }
        check_plan_bounds(plan)?;
        let mut checked = crate::check_with_catalog(plan, &self.snapshot, &self.catalog);
        checked
            .findings
            .try_reserve(self.findings.len())
            .map_err(super::resources)?;
        checked.findings.extend(self.findings.iter().cloned());
        let owners = Owners::new(plan, &self.catalog);
        let edges = unit_edges(&self.dependencies, &owners, &self.catalog)?;
        let mut graph_edges = Vec::new();
        graph_edges
            .try_reserve(edges.len())
            .map_err(super::resources)?;
        for edge in &edges {
            graph_edges.push((edge.before - 1, edge.after - 1));
        }
        let sorted = graph::sort(plan.units.len(), &graph_edges).map_err(super::resources)?;
        checked
            .findings
            .try_reserve(edges.len().saturating_add(sorted.cycles.len()))
            .map_err(super::resources)?;
        let mut cycle_members = BTreeMap::new();
        let mut cycles = Vec::new();
        cycles
            .try_reserve(sorted.cycles.len())
            .map_err(super::resources)?;
        for (component, cycle) in sorted.cycles.into_iter().enumerate() {
            let mut units: Vec<usize> = Vec::new();
            units.try_reserve(cycle.len()).map_err(super::resources)?;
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
        report_edges
            .try_reserve(edges.len())
            .map_err(super::resources)?;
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
            .ok_or_else(|| super::resources("assignment count overflow"))?;
        let assignment_paths = unit
            .paths
            .iter()
            .chain(unit.hunks.iter().map(|hunk| &hunk.path));
        for path in assignment_paths {
            path_bytes = path_bytes
                .checked_add(path.len())
                .ok_or_else(|| super::resources("assignment path text overflow"))?;
        }
        if assignments > MAX_PLAN_ASSIGNMENTS || path_bytes > MAX_PLAN_PATH_BYTES {
            const _: () = assert!(
                MAX_PLAN_ASSIGNMENTS == 1_000_000,
                "the message below spells the assignment limit as one million"
            );
            return Err(super::resources(format!(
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
                let edge = OrderEdge {
                    before,
                    after,
                    consumer: dependency.consumer.clone(),
                    prerequisite: dependency.prerequisite.clone(),
                    deletion: dependency.deletion,
                };
                ensure_edge_capacity(&edges, &edge, MAX_ORDER_GRAPH_EDGES)?;
                path_bytes = path_bytes
                    .checked_add(dependency.consumer.len())
                    .and_then(|bytes| bytes.checked_add(dependency.prerequisite.len()))
                    .ok_or_else(|| super::resources("unit edge path text overflow"))?;
                if path_bytes > MAX_ORDER_EDGE_PATH_BYTES {
                    return Err(super::resources(format!(
                        "unit edge path text exceeds {}",
                        BinarySize(MAX_ORDER_EDGE_PATH_BYTES)
                    )));
                }
                edges.insert(edge);
            }
        }
    }
    Ok(edges)
}

/// Refuse an edge that would grow the graph beyond `limit` edges. An edge
/// already in the graph does not grow it.
fn ensure_edge_capacity(
    edges: &BTreeSet<OrderEdge>,
    edge: &OrderEdge,
    limit: usize,
) -> Result<(), OrderError> {
    if edges.len() >= limit && !edges.contains(edge) {
        const _: () = assert!(
            MAX_ORDER_GRAPH_EDGES == 1_000_000,
            "the message below spells the edge limit as one million"
        );
        return Err(OrderError::new(
            "order.resources",
            "dependency graph exceeds one million edges",
        ));
    }
    Ok(())
}

#[derive(Default)]
struct Owners {
    paths: BTreeMap<String, BTreeSet<usize>>,
    whole: BTreeMap<String, BTreeSet<usize>>,
    hunks: BTreeMap<(String, usize), BTreeSet<usize>>,
}

impl Owners {
    fn new(plan: &Plan, catalog: &Catalog) -> Self {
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::{OrderEdge, ensure_edge_capacity};

    #[test]
    fn a_graph_at_the_edge_limit_accepts_a_duplicate_edge() {
        let edge = |after| OrderEdge {
            before: 1,
            after,
            consumer: "consumer".to_owned(),
            prerequisite: "prerequisite".to_owned(),
            deletion: false,
        };
        let edges = BTreeSet::from([edge(2)]);
        // A duplicate does not grow the graph, so exactly the limit stays
        // valid, as `graph::validate_size` accepts it.
        assert!(ensure_edge_capacity(&edges, &edge(2), 1).is_ok());
        let error = ensure_edge_capacity(&edges, &edge(3), 1).expect_err("a new edge exceeds");
        assert_eq!(error.code(), "order.resources");
        assert!(ensure_edge_capacity(&edges, &edge(3), 2).is_ok());
    }
}
