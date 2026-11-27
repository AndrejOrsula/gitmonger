//! Groups changed files or hunks tied by dependencies, then puts prerequisites
//! first.
//!
//! Paths and hunks come from the endpoint snapshot and hunk catalogue.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Display;
use std::hash::DefaultHasher;
use std::path::Path;

use gitmonger_core::hunks::Catalog;
use gitmonger_core::order::{Analysis, OrderError, PathDependency};
use gitmonger_core::{CheckReport, Finding, Hunk, Plan, Severity, Snapshot, Unit};

use crate::limits::MAX_DEP_ATOMS;
use crate::{BUILT_IN_COUPLES, DraftPlan, PlanContext, PlannerBackend};

/// A dependency strategy result containing the plan and its read-only report.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DependencyPlan {
    /// Ordered plan produced from endpoint dependencies.
    pub plan: Plan,
    /// Coverage, ordering, and extraction findings for [`Self::plan`].
    pub report: CheckReport,
}

/// Dependency planner backend over an already-read core analysis.
#[derive(Debug)]
pub struct Dependency<'a> {
    analysis: &'a Analysis,
}

impl<'a> Dependency<'a> {
    /// Borrow an endpoint analysis for use as a planner backend.
    #[must_use]
    pub const fn new(analysis: &'a Analysis) -> Self {
        Self { analysis }
    }
}

impl PlannerBackend for Dependency<'_> {
    type Error = OrderError;

    fn propose(&self, context: &PlanContext<'_>) -> Result<DraftPlan, Self::Error> {
        if context.snapshot != &self.analysis.snapshot {
            return Err(resource(
                "dependency analysis does not match the planner context snapshot",
            ));
        }
        let plan = ordered_plan(self.analysis)?;
        Ok(DraftPlan { units: plan.units })
    }
}

/// Build a deterministic dependency-ordered plan for a commit or linear range.
///
/// `target` is resolved by the core analysis layer. The base is `auto`: the
/// commit's parent or the range's explicit base, as with directory planning.
/// The operation is read-only.
///
/// # Errors
///
/// Returns repository, analysis, or bounded-resource errors.
pub fn dependency(repository: &Path, target: &str) -> Result<DependencyPlan, OrderError> {
    let analysis = Analysis::read(repository, target, "auto")?;
    dependency_from_analysis(&analysis)
}

fn dependency_from_analysis(analysis: &Analysis) -> Result<DependencyPlan, OrderError> {
    let plan = ordered_plan(analysis)?;
    let final_order = analysis.report(&plan)?;

    let mut report =
        gitmonger_core::check::check_with_catalog(&plan, &analysis.snapshot, &analysis.catalog);
    append_unique(&mut report.findings, &final_order.findings)?;
    Ok(DependencyPlan { plan, report })
}

fn ordered_plan(analysis: &Analysis) -> Result<Plan, OrderError> {
    let seed = crate::directory(&analysis.snapshot)
        .map_err(|error| OrderError::new("order.resources", error.to_string()))?;
    let inventory = atomize(analysis, &seed)?;
    let mut disjoint_sets = DisjointSets::new(inventory.atoms.len())?;

    join_renames(
        &mut disjoint_sets,
        &inventory.path_atoms,
        &analysis.snapshot.renames,
    )?;
    join_structural_replacements(
        &mut disjoint_sets,
        &inventory.path_atoms,
        &analysis.snapshot,
    )?;
    join_builtin_couples(&mut disjoint_sets, &inventory.path_atoms)?;
    join_explicit_couples(
        &mut disjoint_sets,
        &inventory.path_atoms,
        &seed.policy.couples,
    )?;
    join_module_declarations(
        &mut disjoint_sets,
        &inventory.path_atoms,
        &inventory.atom_indices,
        &analysis.catalog,
        &analysis.snapshot,
        &analysis.dependencies,
    )?;

    let mut plan = seed;
    plan.units = grouped_units(&mut disjoint_sets, &inventory.atoms)?;

    let proposed = analysis.report(&plan)?;
    plan.units = reorder_units(&plan.units, &proposed.suggested_order)?;
    Ok(plan)
}

fn join_structural_replacements(
    disjoint_sets: &mut DisjointSets,
    path_atoms: &BTreeMap<String, Vec<usize>>,
    snapshot: &Snapshot,
) -> Result<(), OrderError> {
    for paths in crate::structural::replacement_groups(snapshot) {
        union_paths(disjoint_sets, path_atoms, paths)?;
    }
    Ok(())
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum AtomKey {
    Whole(String),
    Hunk { path: String, index: usize },
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Atom {
    key: AtomKey,
    message: String,
    hunk: Option<Hunk>,
}

struct AtomInventory {
    atoms: Vec<Atom>,
    atom_indices: BTreeMap<AtomKey, usize>,
    path_atoms: BTreeMap<String, Vec<usize>>,
}

impl AtomKey {
    fn path(&self) -> &str {
        match self {
            Self::Whole(path) | Self::Hunk { path, .. } => path,
        }
    }
}

fn atomize(analysis: &Analysis, seed: &Plan) -> Result<AtomInventory, OrderError> {
    let messages = seed_messages(seed);
    let mut atoms = Vec::new();
    let mut atom_indices = BTreeMap::new();
    let mut path_atoms = BTreeMap::new();

    for (path, file) in &analysis.catalog.paths {
        let canonical = file.info.unavailable.is_none() && !file.info.hunks.is_empty();
        if canonical {
            for info in &file.info.hunks {
                let key = AtomKey::Hunk {
                    path: path.clone(),
                    index: info.index,
                };
                let hunk = Hunk {
                    path: path.clone(),
                    index: info.index,
                    fingerprint: info.fingerprint.clone(),
                    lines: None,
                };
                push_atom(
                    &mut atoms,
                    &mut atom_indices,
                    &mut path_atoms,
                    Atom {
                        key,
                        message: message_for_path(seed, &messages, path),
                        hunk: Some(hunk),
                    },
                )?;
            }
        } else {
            let key = AtomKey::Whole(path.clone());
            push_atom(
                &mut atoms,
                &mut atom_indices,
                &mut path_atoms,
                Atom {
                    key,
                    message: message_for_path(seed, &messages, path),
                    hunk: None,
                },
            )?;
        }
    }

    Ok(AtomInventory {
        atoms,
        atom_indices,
        path_atoms,
    })
}

fn push_atom(
    atoms: &mut Vec<Atom>,
    atom_indices: &mut BTreeMap<AtomKey, usize>,
    path_atoms: &mut BTreeMap<String, Vec<usize>>,
    atom: Atom,
) -> Result<(), OrderError> {
    if atoms.len() >= MAX_DEP_ATOMS {
        return Err(resource(format!(
            "dependency atom count exceeds {MAX_DEP_ATOMS}"
        )));
    }
    atoms.try_reserve(1).map_err(resource_display)?;
    let index = atoms.len();
    let key = atom.key.clone();
    let path = atom.key.path().to_owned();
    atoms.push(atom);
    atom_indices.insert(key, index);
    let indices = path_atoms.entry(path).or_default();
    indices.try_reserve(1).map_err(resource_display)?;
    indices.push(index);
    Ok(())
}

fn seed_messages(seed: &Plan) -> BTreeMap<String, String> {
    let mut messages = BTreeMap::new();
    for unit in &seed.units {
        for path in &unit.paths {
            messages
                .entry(path.clone())
                .or_insert_with(|| unit.message.clone());
        }
    }
    messages
}

fn message_for_path(seed: &Plan, messages: &BTreeMap<String, String>, path: &str) -> String {
    if let Some(message) = messages.get(path) {
        return message.clone();
    }
    crate::directory::update_subject(seed.policy.style, path, "file")
}

fn join_renames(
    disjoint_sets: &mut DisjointSets,
    path_atoms: &BTreeMap<String, Vec<usize>>,
    renames: &[(String, String)],
) -> Result<(), OrderError> {
    for (old, new) in renames {
        union_paths(disjoint_sets, path_atoms, [old.as_str(), new.as_str()])?;
    }
    Ok(())
}

fn join_builtin_couples(
    disjoint_sets: &mut DisjointSets,
    path_atoms: &BTreeMap<String, Vec<usize>>,
) -> Result<(), OrderError> {
    for group in BUILT_IN_COUPLES {
        let mut by_directory = BTreeMap::<String, Vec<String>>::new();
        for path in path_atoms.keys() {
            if group.iter().any(|member| coupled_member(path, member)) {
                let directory = directory_of(path).to_owned();
                let paths = by_directory.entry(directory).or_default();
                paths.try_reserve(1).map_err(resource_display)?;
                paths.push(path.clone());
            }
        }
        for paths in by_directory.values() {
            union_paths(disjoint_sets, path_atoms, paths.iter().map(String::as_str))?;
        }
    }
    Ok(())
}

fn join_explicit_couples(
    disjoint_sets: &mut DisjointSets,
    path_atoms: &BTreeMap<String, Vec<usize>>,
    couples: &[Vec<String>],
) -> Result<(), OrderError> {
    for couple in couples {
        union_paths(disjoint_sets, path_atoms, couple.iter().map(String::as_str))?;
    }
    Ok(())
}

fn join_module_declarations(
    disjoint_sets: &mut DisjointSets,
    path_atoms: &BTreeMap<String, Vec<usize>>,
    atom_indices: &BTreeMap<AtomKey, usize>,
    catalog: &Catalog,
    snapshot: &Snapshot,
    dependencies: &[PathDependency],
) -> Result<(), OrderError> {
    let mut changed_paths = HashSet::new();
    changed_paths
        .try_reserve(snapshot.changes.len())
        .map_err(resource_display)?;
    changed_paths.extend(snapshot.changes.iter().map(|change| change.path.as_str()));
    for dependency in dependencies {
        if !dependency.declaration {
            continue;
        }
        let Some(module) = catalog.paths.get(&dependency.prerequisite) else {
            continue;
        };
        let added = module.before.is_none() && module.after.is_some();
        let removed = module.before.is_some() && module.after.is_none();
        let expected_transition = if dependency.deletion { removed } else { added };
        if !expected_transition || !changed_paths.contains(dependency.prerequisite.as_str()) {
            continue;
        }
        let Some(module_atoms) = path_atoms.get(&dependency.prerequisite) else {
            continue;
        };
        join_declaration_span(
            disjoint_sets,
            path_atoms,
            atom_indices,
            catalog,
            dependency,
            module_atoms,
        )?;
    }
    Ok(())
}

fn join_declaration_span(
    disjoint_sets: &mut DisjointSets,
    path_atoms: &BTreeMap<String, Vec<usize>>,
    atom_indices: &BTreeMap<AtomKey, usize>,
    catalog: &Catalog,
    dependency: &PathDependency,
    module_atoms: &[usize],
) -> Result<(), OrderError> {
    let Some(consumer_file) = catalog.paths.get(&dependency.consumer) else {
        return Ok(());
    };
    let canonical =
        consumer_file.info.unavailable.is_none() && !consumer_file.info.hunks.is_empty();
    if !canonical {
        if let Some(consumer_atoms) = path_atoms.get(&dependency.consumer) {
            union_index_groups(disjoint_sets, consumer_atoms, module_atoms)?;
        }
        return Ok(());
    }

    let mut matched = false;
    for hunk in &consumer_file.info.hunks {
        let (start, end) = if dependency.deletion {
            (hunk.before_start, hunk.before_end)
        } else {
            (hunk.after_start, hunk.after_end)
        };
        let dependency_end = dependency
            .end_line
            .max(dependency.start_line.saturating_add(1));
        if start < dependency_end && dependency.start_line < end {
            let key = AtomKey::Hunk {
                path: dependency.consumer.clone(),
                index: hunk.index,
            };
            if let Some(consumer_atom) = atom_indices.get(&key) {
                matched = true;
                union_index_with_group(disjoint_sets, *consumer_atom, module_atoms)?;
            }
        }
    }
    if !matched {
        tracing::debug!(
            consumer = %dependency.consumer,
            prerequisite = %dependency.prerequisite,
            "module declaration did not intersect a canonical consumer hunk"
        );
    }
    Ok(())
}

fn grouped_units(
    disjoint_sets: &mut DisjointSets,
    atoms: &[Atom],
) -> Result<Vec<Unit>, OrderError> {
    let mut groups = BTreeMap::<usize, Vec<usize>>::new();
    for index in 0..atoms.len() {
        let root = disjoint_sets.find(index)?;
        let members = groups.entry(root).or_default();
        members.try_reserve(1).map_err(resource_display)?;
        members.push(index);
    }

    let mut units = Vec::new();
    units.try_reserve(groups.len()).map_err(resource_display)?;
    for members in groups.values() {
        let Some(first_index) = members.first().copied() else {
            continue;
        };
        let Some(first) = atoms.get(first_index) else {
            return Err(resource("dependency atom index became invalid"));
        };
        let mut paths = Vec::new();
        let mut hunks = Vec::new();
        paths.try_reserve(members.len()).map_err(resource_display)?;
        hunks.try_reserve(members.len()).map_err(resource_display)?;
        for index in members {
            let Some(atom) = atoms.get(*index) else {
                return Err(resource("dependency atom index became invalid"));
            };
            match &atom.key {
                AtomKey::Whole(path) => paths.push(path.clone()),
                AtomKey::Hunk { .. } => {
                    let Some(hunk) = &atom.hunk else {
                        return Err(resource("hunk atom lost its endpoint fingerprint"));
                    };
                    hunks.push(hunk.clone());
                }
            }
        }
        units.push(Unit {
            message: first.message.clone(),
            body: None,
            paths,
            hunks,
        });
    }
    Ok(units)
}

fn reorder_units(units: &[Unit], order: &[usize]) -> Result<Vec<Unit>, OrderError> {
    if order.len() != units.len() {
        return Err(resource(
            "ordering report did not return a complete permutation",
        ));
    }
    let mut seen = BTreeSet::new();
    let mut reordered = Vec::new();
    reordered
        .try_reserve(order.len())
        .map_err(resource_display)?;
    for number in order {
        if *number == 0 || *number > units.len() || !seen.insert(*number) {
            return Err(resource(
                "ordering report returned an invalid unit permutation",
            ));
        }
        let index = number
            .checked_sub(1)
            .ok_or_else(|| resource("ordering unit number underflowed"))?;
        let unit = units
            .get(index)
            .cloned()
            .ok_or_else(|| resource("ordering unit index became invalid"))?;
        reordered.push(unit);
    }
    Ok(reordered)
}

fn append_unique(target: &mut Vec<Finding>, additions: &[Finding]) -> Result<(), OrderError> {
    target
        .try_reserve(additions.len())
        .map_err(resource_display)?;
    let capacity = target
        .len()
        .checked_add(additions.len())
        .ok_or_else(|| resource("finding index capacity overflow"))?;
    let mut index = HashMap::<u64, Vec<usize>>::new();
    index.try_reserve(capacity).map_err(resource_display)?;
    for (position, finding) in target.iter().enumerate() {
        let bucket = index.entry(finding_hash(finding)).or_default();
        bucket.try_reserve(1).map_err(resource_display)?;
        bucket.push(position);
    }
    for finding in additions {
        let hash = finding_hash(finding);
        if index.get(&hash).is_some_and(|bucket| {
            bucket.iter().any(|position| {
                target
                    .get(*position)
                    .is_some_and(|existing| existing == finding)
            })
        }) {
            continue;
        }
        let bucket = index.entry(hash).or_default();
        bucket.try_reserve(1).map_err(resource_display)?;
        let position = target.len();
        target.push(finding.clone());
        bucket.push(position);
    }
    Ok(())
}

fn finding_hash(finding: &Finding) -> u64 {
    use std::hash::{Hash, Hasher};

    let mut hasher = DefaultHasher::new();
    finding.code.hash(&mut hasher);
    match &finding.severity {
        Severity::Error => 0_u8,
        Severity::Warn => 1_u8,
    }
    .hash(&mut hasher);
    finding.path.hash(&mut hasher);
    finding.unit.hash(&mut hasher);
    finding.message.hash(&mut hasher);
    hasher.finish()
}

fn union_paths<'a, I>(
    disjoint_sets: &mut DisjointSets,
    path_atoms: &BTreeMap<String, Vec<usize>>,
    paths: I,
) -> Result<(), OrderError>
where
    I: IntoIterator<Item = &'a str>,
{
    let mut first = None;
    for path in paths {
        if let Some(indices) = path_atoms.get(path) {
            for index in indices {
                if let Some(first_index) = first {
                    disjoint_sets.union(first_index, *index)?;
                } else {
                    first = Some(*index);
                }
            }
        }
    }
    Ok(())
}

fn union_index_groups(
    disjoint_sets: &mut DisjointSets,
    first_group: &[usize],
    second_group: &[usize],
) -> Result<(), OrderError> {
    let Some(first) = first_group.first().or_else(|| second_group.first()) else {
        return Ok(());
    };
    for index in first_group.iter().chain(second_group) {
        disjoint_sets.union(*first, *index)?;
    }
    Ok(())
}

fn union_index_with_group(
    disjoint_sets: &mut DisjointSets,
    first: usize,
    group: &[usize],
) -> Result<(), OrderError> {
    for index in group {
        disjoint_sets.union(first, *index)?;
    }
    Ok(())
}

fn directory_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(directory, _)| directory)
}

fn coupled_member(path: &str, member: &str) -> bool {
    if member.contains('/') {
        path == member
    } else {
        path.rsplit('/').next() == Some(member)
    }
}

fn resource(message: impl Into<String>) -> OrderError {
    OrderError::new("plan.resources", message)
}

fn resource_display(error: impl Display) -> OrderError {
    resource(error.to_string())
}

struct DisjointSets {
    parent: Vec<usize>,
}

impl DisjointSets {
    fn new(length: usize) -> Result<Self, OrderError> {
        if length > MAX_DEP_ATOMS {
            return Err(resource(format!(
                "dependency atom count exceeds {MAX_DEP_ATOMS}"
            )));
        }
        let mut parent = Vec::new();
        parent.try_reserve_exact(length).map_err(resource_display)?;
        for index in 0..length {
            parent.push(index);
        }
        Ok(Self { parent })
    }

    fn find(&mut self, index: usize) -> Result<usize, OrderError> {
        if index >= self.parent.len() {
            return Err(resource("dependency atom index became invalid"));
        }
        let mut root = index;
        let mut steps = 0usize;
        loop {
            let Some(parent) = self.parent.get(root).copied() else {
                return Err(resource("dependency parent index became invalid"));
            };
            if parent == root {
                break;
            }
            steps = steps
                .checked_add(1)
                .ok_or_else(|| resource("dependency parent traversal overflowed"))?;
            if steps > self.parent.len() {
                return Err(resource("dependency parent graph contains a cycle"));
            }
            root = parent;
        }

        let mut node = index;
        while node != root {
            let Some(parent) = self.parent.get(node).copied() else {
                return Err(resource("dependency parent index became invalid"));
            };
            let Some(slot) = self.parent.get_mut(node) else {
                return Err(resource("dependency parent index became invalid"));
            };
            *slot = root;
            node = parent;
        }
        Ok(root)
    }

    fn union(&mut self, left: usize, right: usize) -> Result<(), OrderError> {
        let left_root = self.find(left)?;
        let right_root = self.find(right)?;
        if left_root == right_root {
            return Ok(());
        }
        let (small, large) = if left_root < right_root {
            (left_root, right_root)
        } else {
            (right_root, left_root)
        };
        let Some(slot) = self.parent.get_mut(large) else {
            return Err(resource("dependency parent index became invalid"));
        };
        *slot = small;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gitmonger_core::{ApplyOptions, CacheMode, GateOptions, apply};
    use gitmonger_fixtures::{import_dag_fixture, rust_crate_fixture};

    #[test]
    fn finding_union_handles_order_path_cap_without_duplicates() {
        let additions = (0..MAX_DEP_ATOMS)
            .map(|index| Finding {
                code: format!("finding.{index}"),
                severity: Severity::Warn,
                path: Some(format!("path-{index}")),
                unit: None,
                message: String::from("diagnostic"),
            })
            .collect::<Vec<_>>();
        let mut target = Vec::new();

        append_unique(&mut target, &additions).expect("bounded finding union");
        assert_eq!(target.len(), MAX_DEP_ATOMS);
        assert_eq!(
            target.first().map(|finding| finding.code.as_str()),
            Some("finding.0")
        );
        let last_code = format!("finding.{}", MAX_DEP_ATOMS - 1);
        assert_eq!(
            target.last().map(|finding| finding.code.as_str()),
            Some(last_code.as_str())
        );
    }

    #[test]
    fn dsu_is_bounded_and_deterministic() {
        let mut disjoint_sets = DisjointSets::new(4).expect("DSU");
        disjoint_sets.union(3, 1).expect("union");
        disjoint_sets.union(2, 0).expect("union");
        disjoint_sets.union(1, 0).expect("union");
        assert_eq!(disjoint_sets.find(3).expect("find"), 0);
        assert_eq!(disjoint_sets.find(2).expect("find"), 0);
        assert!(disjoint_sets.union(4, 0).is_err());
    }

    #[test]
    fn dependency_fallback_subject_is_brief_and_sanitizes_path_text() {
        let seed = crate::directory(&Snapshot {
            range: None,
            descendants: None,
            head: None,
            branch: None,
            target: "target".into(),
            base: "base".into(),
            target_tree: "target-tree".into(),
            base_tree: "base-tree".into(),
            parent_count: 1,
            target_parent: Some("base".into()),
            dirty: false,
            changes: Vec::new(),
            renames: Vec::new(),
            subjects: Vec::new(),
        })
        .expect("empty seed");
        let long = "界".repeat(100);
        let subject = message_for_path(&seed, &BTreeMap::new(), &long);
        assert_eq!(subject, "Update file");
        let subject = message_for_path(&seed, &BTreeMap::new(), "dir/line\nbreak.txt");
        assert!(!subject.chars().any(char::is_control), "{subject:?}");
        assert_eq!(subject, "Update file");
        let subject = message_for_path(&seed, &BTreeMap::new(), "dir/line\u{2028}break.txt");
        assert_eq!(subject, "Update file");
    }

    #[test]
    fn import_dag_plan_is_complete_and_repeatable() {
        let fixture = import_dag_fixture().expect("fixture");
        let first = dependency(fixture.fixture().path(), fixture.fixture().target_oid())
            .expect("dependency plan");
        let second = dependency(fixture.fixture().path(), fixture.fixture().target_oid())
            .expect("dependency plan");
        assert_eq!(first.plan, second.plan);
        assert!(first.report.ok(), "findings: {:?}", first.report.findings);

        let mut assigned = BTreeSet::new();
        for unit in &first.plan.units {
            for path in &unit.paths {
                assert!(assigned.insert(path.clone()), "duplicate path {path}");
            }
            for hunk in &unit.hunks {
                assert!(assigned.insert(format!("{}#{}", hunk.path, hunk.index)));
            }
        }
        assert_eq!(first.report.summary.paths, 8);
    }

    #[test]
    fn rust_module_declarations_join_matching_hunks_only() {
        let fixture = rust_crate_fixture().expect("fixture");
        let result = dependency(fixture.fixture().path(), fixture.fixture().target_oid())
            .expect("dependency plan");
        assert_eq!(result.plan.units.len(), 4);
        for path in ["src/alpha.rs", "src/beta.rs", "src/gamma.rs"] {
            let unit = result
                .plan
                .units
                .iter()
                .find(|unit| unit.paths.iter().any(|candidate| candidate == path))
                .expect("module unit");
            assert_eq!(unit.hunks.len(), 1);
            assert_eq!(unit.hunks[0].path, "src/lib.rs");
        }
        assert!(result.report.ok(), "findings: {:?}", result.report.findings);
    }

    #[test]
    fn rust_dependency_plan_passes_the_direct_cargo_gate() {
        let fixture = rust_crate_fixture().expect("fixture");
        let mut planned = dependency(fixture.fixture().path(), fixture.fixture().target_oid())
            .expect("dependency plan")
            .plan;
        planned.policy.sign = Some(false);
        let applied = apply(
            fixture.fixture().path(),
            &planned,
            &ApplyOptions {
                write: true,
                gate: Some(GateOptions {
                    argv: ["cargo", "check", "--locked", "--offline", "--quiet"]
                        .map(String::from)
                        .into(),
                    keep_going: false,
                    cache: CacheMode::Bypass,
                    timeout: None,
                }),
                ..ApplyOptions::default()
            },
        )
        .expect("dependency plan should pass the Cargo gate");
        assert_eq!(applied.commits.len(), 4);
        assert!(applied.gate.is_some_and(|gate| {
            gate.runs.iter().all(|run| {
                run.result
                    .as_ref()
                    .is_some_and(|result| result.status.success)
            })
        }));
    }
}
