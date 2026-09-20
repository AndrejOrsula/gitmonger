//! Deterministic bounded churn planner.
//!
//! Churn uses only typed VCS evidence: repeated co-change pairs and shared
//! base-side line origins.  Each connected component becomes one whole-path
//! unit.  New files without a base-side origin stay independent unless an
//! independent co-change or rename/coupling rule joins them.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use gitmonger_core::order::Analysis;
use gitmonger_core::{
    CheckReport, Finding, MessageStyle, Plan, Severity, Unit, check_with_catalog,
};
use gitmonger_vcs::BackendError;
use gitmonger_vcs::churn::{ChangedPaths, ChurnError as EvidenceError};
use thiserror::Error;

use crate::{DraftPlan, PlanContext, PlannerBackend};

const BUILT_IN_COUPLES: &[&[&str]] = &[
    &["Cargo.toml", "Cargo.lock"],
    &[
        "package.json",
        "package-lock.json",
        "yarn.lock",
        "pnpm-lock.yaml",
    ],
    &["pyproject.toml", "uv.lock", "poetry.lock"],
];

/// A churn proposal, semantic report, and the evidence that produced it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChurnPlan {
    /// Whole-path plan proposed from bounded churn evidence.
    pub plan: Plan,
    /// Coverage and evidence findings for [`Self::plan`].
    pub report: CheckReport,
    /// Read-only bounded evidence used by the grouping rule.
    pub evidence: ChangedPaths,
}

/// Repository, evidence, or bounded planning failure.
#[derive(Debug, Error)]
pub enum ChurnError {
    /// Core endpoint analysis failed.
    #[error(transparent)]
    Analysis(#[from] BackendError),
    /// VCS churn evidence failed.
    #[error(transparent)]
    Evidence(#[from] EvidenceError),
    /// A planner invariant or allocation bound failed.
    #[error("{code}: {message}")]
    Resource {
        /// Stable machine-readable error code.
        code: &'static str,
        /// Human-readable detail.
        message: String,
    },
}

impl ChurnError {
    /// Return the stable machine-readable error code.
    #[must_use]
    pub fn code(&self) -> String {
        match self {
            Self::Analysis(error) => error.code().to_owned(),
            Self::Evidence(error) => error.code().to_owned(),
            Self::Resource { code, .. } => (*code).to_owned(),
        }
    }

    /// Return the command exit classification for this planner failure.
    #[must_use]
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::Analysis(_) | Self::Evidence(EvidenceError::Backend(_)) => 5,
            Self::Evidence(EvidenceError::Resource { .. }) | Self::Resource { .. } => 2,
        }
    }
}

/// Churn backend over already-read endpoint analysis and VCS evidence.
pub struct Churn<'a> {
    analysis: &'a Analysis,
    evidence: &'a ChangedPaths,
}

impl<'a> Churn<'a> {
    /// Borrow endpoint analysis and matching churn evidence.
    #[must_use]
    pub const fn new(analysis: &'a Analysis, evidence: &'a ChangedPaths) -> Self {
        Self { analysis, evidence }
    }
}

impl PlannerBackend for Churn<'_> {
    type Error = ChurnError;

    fn propose(&self, context: &PlanContext<'_>) -> Result<DraftPlan, Self::Error> {
        ensure_matching_snapshot(context, self.analysis, self.evidence)?;
        Ok(DraftPlan {
            units: churn_units(self.analysis, self.evidence)?.units,
        })
    }
}

/// Build a deterministic whole-path churn plan for a commit or range.
///
/// The operation reads endpoint analysis and bounded gix evidence only. It
/// never runs a gate and never writes repository state.
///
/// # Errors
///
/// Returns repository, evidence, or bounded planning errors.
pub fn churn(repository: &Path, target: &str) -> Result<ChurnPlan, ChurnError> {
    let analysis = Analysis::read(repository, target, "auto")?;
    let evidence = gitmonger_vcs::churn::changed_paths(repository, target, "auto")?;
    ensure_matching_snapshot_parts(&analysis, &evidence)?;
    let plan = churn_units(&analysis, &evidence)?;
    let mut report = check_with_catalog(&plan, &analysis.snapshot, &analysis.catalog);
    append_analysis_findings(&mut report.findings, &analysis.findings)?;
    append_evidence_warnings(&mut report.findings, &evidence);
    Ok(ChurnPlan {
        plan,
        report,
        evidence,
    })
}

fn ensure_matching_snapshot(
    context: &PlanContext<'_>,
    analysis: &Analysis,
    evidence: &ChangedPaths,
) -> Result<(), ChurnError> {
    if context.snapshot != &analysis.snapshot {
        return Err(resource(
            "churn.snapshot",
            "churn analysis does not match the planner context snapshot",
        ));
    }
    ensure_matching_snapshot_parts(analysis, evidence)
}

fn ensure_matching_snapshot_parts(
    analysis: &Analysis,
    evidence: &ChangedPaths,
) -> Result<(), ChurnError> {
    if evidence.base != analysis.snapshot.base || evidence.target != analysis.snapshot.target {
        return Err(resource(
            "churn.snapshot",
            "churn evidence does not match the endpoint analysis",
        ));
    }
    Ok(())
}

fn churn_units(analysis: &Analysis, evidence: &ChangedPaths) -> Result<Plan, ChurnError> {
    let seed = crate::directory(&analysis.snapshot);
    let mut paths = BTreeSet::new();
    for entry in &analysis.snapshot.changes {
        paths.insert(entry.path.clone());
    }
    let evidence_paths = evidence
        .paths
        .iter()
        .map(|path| path.path.clone())
        .collect::<BTreeSet<_>>();
    if paths != evidence_paths {
        return Err(resource(
            "churn.coverage",
            "churn evidence path inventory does not match the endpoint snapshot",
        ));
    }
    for path in &evidence.paths {
        if !paths.contains(&path.path) {
            return Err(resource(
                "churn.coverage",
                format!("churn evidence contains unknown path `{}`", path.path),
            ));
        }
    }
    for pair in &evidence.cochanges {
        if !paths.contains(&pair.left) || !paths.contains(&pair.right) {
            return Err(resource(
                "churn.coverage",
                format!(
                    "churn co-change pair `{}::{}` is outside the endpoint path inventory",
                    pair.left, pair.right
                ),
            ));
        }
    }

    let ordered_paths = paths.into_iter().collect::<Vec<_>>();
    let mut index = BTreeMap::new();
    for (position, path) in ordered_paths.iter().enumerate() {
        index.insert(path.clone(), position);
    }
    let mut unions = UnionFind::new(ordered_paths.len())?;

    for (old, new) in &analysis.snapshot.renames {
        union_paths(&mut unions, &index, [old.as_str(), new.as_str()])?;
    }
    for pair in &evidence.cochanges {
        union_paths(
            &mut unions,
            &index,
            [pair.left.as_str(), pair.right.as_str()],
        )?;
    }
    join_shared_origins(&mut unions, &index, &evidence.paths)?;
    join_builtin_couples(&mut unions, &index, &ordered_paths)?;
    join_explicit_couples(&mut unions, &index, &seed.policy.couples)?;

    let mut groups = BTreeMap::<usize, Vec<String>>::new();
    for path in ordered_paths {
        let position = index
            .get(&path)
            .copied()
            .ok_or_else(|| resource("churn.coverage", "churn path index lost an endpoint path"))?;
        let root = unions.find(position)?;
        groups
            .entry(root)
            .or_default()
            .try_reserve(1)
            .map_err(|_| resource("churn.resources", "cannot reserve churn unit paths"))?;
        groups.entry(root).or_default().push(path);
    }

    let messages = seed_messages(&seed);
    let mut units = Vec::new();
    units
        .try_reserve(groups.len())
        .map_err(|_| resource("churn.resources", "cannot reserve churn units"))?;
    for paths in groups.values_mut() {
        paths.sort_unstable();
        let message = paths
            .first()
            .and_then(|path| messages.get(path))
            .cloned()
            .unwrap_or_else(|| {
                default_message(seed.policy.style, paths.first().map_or("", String::as_str))
            });
        units.push(Unit {
            message,
            body: None,
            paths: std::mem::take(paths),
            hunks: Vec::new(),
        });
    }
    let mut plan = seed;
    plan.units = units;
    Ok(plan)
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

fn default_message(style: MessageStyle, path: &str) -> String {
    match style {
        MessageStyle::Conventional => format!("chore: update {path}"),
        MessageStyle::None | MessageStyle::Imperative => format!("Update {path}"),
    }
}

fn join_shared_origins(
    unions: &mut UnionFind,
    index: &BTreeMap<String, usize>,
    evidence: &[gitmonger_vcs::churn::PathEvidence],
) -> Result<(), ChurnError> {
    let mut origins = BTreeMap::<String, usize>::new();
    for path in evidence {
        let Some(&path_index) = index.get(&path.path) else {
            continue;
        };
        for origin in &path.base_origins {
            if let Some(previous) = origins.insert(origin.clone(), path_index) {
                unions.union(previous, path_index)?;
            }
        }
    }
    Ok(())
}

fn join_builtin_couples(
    unions: &mut UnionFind,
    index: &BTreeMap<String, usize>,
    paths: &[String],
) -> Result<(), ChurnError> {
    let mut by_directory = BTreeMap::<String, Vec<&str>>::new();
    for path in paths {
        let directory = directory_of(path);
        if BUILT_IN_COUPLES
            .iter()
            .any(|group| group.iter().any(|member| path_is_member(path, member)))
        {
            by_directory
                .entry(directory.to_owned())
                .or_default()
                .push(path);
        }
    }
    for candidates in by_directory.values() {
        for group in BUILT_IN_COUPLES {
            let members = candidates
                .iter()
                .filter(|path| group.iter().any(|member| path_is_member(path, member)))
                .copied()
                .collect::<Vec<_>>();
            union_paths(unions, index, members)?;
        }
    }
    Ok(())
}

fn join_explicit_couples(
    unions: &mut UnionFind,
    index: &BTreeMap<String, usize>,
    couples: &[Vec<String>],
) -> Result<(), ChurnError> {
    for couple in couples {
        union_paths(unions, index, couple.iter().map(String::as_str))?;
    }
    Ok(())
}

fn union_paths<I>(
    unions: &mut UnionFind,
    index: &BTreeMap<String, usize>,
    paths: I,
) -> Result<(), ChurnError>
where
    I: IntoIterator,
    I::Item: AsRef<str>,
{
    let mut indices = paths
        .into_iter()
        .filter_map(|path| index.get(path.as_ref()).copied());
    let Some(first) = indices.next() else {
        return Ok(());
    };
    for next in indices {
        unions.union(first, next)?;
    }
    Ok(())
}

fn path_is_member(path: &str, member: &str) -> bool {
    path == member
        || path
            .strip_suffix(member)
            .is_some_and(|prefix| prefix.ends_with('/'))
}

fn directory_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(directory, _)| directory)
}

fn append_analysis_findings(
    findings: &mut Vec<Finding>,
    analysis: &[Finding],
) -> Result<(), ChurnError> {
    findings
        .try_reserve(analysis.len())
        .map_err(|_| resource("churn.resources", "cannot reserve analysis findings"))?;
    findings.extend(analysis.iter().cloned());
    Ok(())
}

fn append_evidence_warnings(findings: &mut Vec<Finding>, evidence: &ChangedPaths) {
    for warning in &evidence.warnings {
        findings.push(Finding {
            code: warning.code.clone(),
            severity: Severity::Warn,
            path: None,
            unit: None,
            message: warning.message.clone(),
        });
    }
}

struct UnionFind {
    parent: Vec<usize>,
    size: Vec<usize>,
}

impl UnionFind {
    fn new(length: usize) -> Result<Self, ChurnError> {
        let mut parent = Vec::new();
        parent
            .try_reserve(length)
            .map_err(|_| resource("churn.resources", "cannot reserve union-find parents"))?;
        let mut size = Vec::new();
        size.try_reserve(length)
            .map_err(|_| resource("churn.resources", "cannot reserve union-find sizes"))?;
        for index in 0..length {
            parent.push(index);
            size.push(1);
        }
        Ok(Self { parent, size })
    }

    fn find(&mut self, value: usize) -> Result<usize, ChurnError> {
        let Some(&parent) = self.parent.get(value) else {
            return Err(resource(
                "churn.coverage",
                "union-find index is out of bounds",
            ));
        };
        if parent == value {
            return Ok(value);
        }
        let root = self.find(parent)?;
        let slot = self
            .parent
            .get_mut(value)
            .ok_or_else(|| resource("churn.coverage", "union-find index is out of bounds"))?;
        *slot = root;
        Ok(root)
    }

    fn union(&mut self, left: usize, right: usize) -> Result<(), ChurnError> {
        let mut left = self.find(left)?;
        let mut right = self.find(right)?;
        if left == right {
            return Ok(());
        }
        let left_size = *self
            .size
            .get(left)
            .ok_or_else(|| resource("churn.coverage", "union-find size is out of bounds"))?;
        let right_size = *self
            .size
            .get(right)
            .ok_or_else(|| resource("churn.coverage", "union-find size is out of bounds"))?;
        if left_size < right_size || (left_size == right_size && right < left) {
            std::mem::swap(&mut left, &mut right);
        }
        let right_size = *self
            .size
            .get(right)
            .ok_or_else(|| resource("churn.coverage", "union-find size is out of bounds"))?;
        let slot = self
            .parent
            .get_mut(right)
            .ok_or_else(|| resource("churn.coverage", "union-find index is out of bounds"))?;
        *slot = left;
        let left_slot = self
            .size
            .get_mut(left)
            .ok_or_else(|| resource("churn.coverage", "union-find size is out of bounds"))?;
        *left_slot = left_slot
            .checked_add(right_size)
            .ok_or_else(|| resource("churn.resources", "union-find size overflow"))?;
        Ok(())
    }
}

fn resource(code: &'static str, message: impl Into<String>) -> ChurnError {
    ChurnError::Resource {
        code,
        message: message.into(),
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error as StdError;

    use gitmonger_fixtures::GitRepository;

    use super::churn;

    fn ensure(condition: bool, message: &str) -> Result<(), Box<dyn StdError>> {
        if condition {
            Ok(())
        } else {
            Err(message.into())
        }
    }

    fn repository() -> Result<(GitRepository, String), Box<dyn StdError>> {
        let repository = GitRepository::new()?;
        repository.write_file("a.txt", b"a0\n")?;
        repository.write_file("sub/b.txt", b"b0\n")?;
        repository.add_all()?;
        repository.commit_at("root", 1_700_000_000)?;
        repository.write_file("a.txt", b"a0\na1\n")?;
        repository.write_file("sub/b.txt", b"b0\nb1\n")?;
        repository.add_all()?;
        repository.commit_at("first", 1_700_000_001)?;
        repository.write_file("a.txt", b"a0\na1\na2\n")?;
        repository.write_file("sub/b.txt", b"b0\nb1\nb2\n")?;
        repository.add_all()?;
        let _base = repository.commit_at("base", 1_700_000_002)?;
        repository.write_file("a.txt", b"a0\na1\na2\na3\n")?;
        repository.write_file("sub/b.txt", b"b0\nb1\nb2\nb3\n")?;
        repository.write_file("new.txt", b"new\n")?;
        repository.add_all()?;
        let target = repository.commit_at("target", 1_700_000_003)?;
        Ok((repository, target))
    }

    #[test]
    fn churn_merges_repeated_cross_directory_cochange_and_keeps_new_file_independent()
    -> Result<(), Box<dyn StdError>> {
        let (repository, target) = repository()?;
        let first = churn(repository.path(), &target)?;
        let second = churn(repository.path(), &target)?;
        ensure(first == second, "churn result is not deterministic")?;
        ensure(
            first.report.summary.paths == 3,
            "coverage path count differs",
        )?;
        ensure(
            first.report.summary.assigned == 3,
            "coverage assigned count differs",
        )?;
        ensure(
            first
                .plan
                .units
                .iter()
                .any(|unit| unit.paths == ["a.txt", "sub/b.txt"]),
            "repeated co-change unit is missing",
        )?;
        ensure(
            first
                .plan
                .units
                .iter()
                .any(|unit| unit.paths == ["new.txt"]),
            "new file was not independently assigned",
        )?;
        Ok(())
    }

    #[test]
    fn churn_evidence_and_units_are_stably_path_sorted() -> Result<(), Box<dyn StdError>> {
        let (repository, target) = repository()?;
        let result = churn(repository.path(), &target)?;
        let paths = result
            .evidence
            .paths
            .iter()
            .map(|path| path.path.as_str())
            .collect::<Vec<_>>();
        ensure(
            paths == ["a.txt", "new.txt", "sub/b.txt"],
            "evidence paths are not stable and sorted",
        )?;
        for unit in &result.plan.units {
            ensure(
                unit.paths.windows(2).all(|paths| paths[0] < paths[1]),
                "unit paths are not sorted",
            )?;
        }
        Ok(())
    }
}
