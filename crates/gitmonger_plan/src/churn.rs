//! Groups whole files linked by repeated co-changes in history, shared base-line
//! origins, renames, or configured couples. Unlinked new files stay separate.
//!
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use gitmonger_core::order::Analysis;
use gitmonger_core::{
    CheckReport, Finding, MessageStyle, Plan, Severity, Unit, check_with_catalog,
};
use gitmonger_vcs::BackendError;
use gitmonger_vcs::churn::{
    ChangedPaths, ChurnError as EvidenceError, MAX_CHANGED_PATHS, MAX_COCHANGE_OBSERVATIONS,
    MAX_COCHANGE_OID_TEXT_BYTES, MAX_COCHANGE_PAIRS, MAX_HISTORY_COMMITS, MAX_PATH_TEXT_BYTES,
};
use thiserror::Error;

use crate::{BUILT_IN_COUPLES, DraftPlan, PlanContext, PlannerBackend};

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
#[derive(Debug)]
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
/// It reads endpoint analysis and bounded gix evidence; it never invokes a
/// model, runs configured commands, or writes to the repository.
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

fn seed_plan(analysis: &Analysis) -> Result<Plan, ChurnError> {
    crate::directory(&analysis.snapshot).map_err(|error| ChurnError::Resource {
        code: error.code(),
        message: error.to_string(),
    })
}

fn churn_units(analysis: &Analysis, evidence: &ChangedPaths) -> Result<Plan, ChurnError> {
    validate_evidence_bounds(evidence)?;
    let seed = seed_plan(analysis)?;
    let ordered_paths = evidence_inventory(analysis, evidence)?;
    let mut index = BTreeMap::new();
    for (position, path) in ordered_paths.iter().enumerate() {
        index.insert(path.clone(), position);
    }
    let mut unions = joined_paths(analysis, evidence, &seed, &index, &ordered_paths)?;
    let mut groups = path_groups(ordered_paths, &index, &mut unions)?;
    let units = group_units(&seed, &mut groups)?;
    let mut plan = seed;
    plan.units = units;
    Ok(plan)
}

/// Require the evidence to cover the endpoint paths exactly, in sorted order.
fn evidence_inventory(
    analysis: &Analysis,
    evidence: &ChangedPaths,
) -> Result<Vec<String>, ChurnError> {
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
    Ok(paths.into_iter().collect())
}

/// Join paths that renames, co-changes, origins and couples tie together.
fn joined_paths(
    analysis: &Analysis,
    evidence: &ChangedPaths,
    seed: &Plan,
    index: &BTreeMap<String, usize>,
    ordered_paths: &[String],
) -> Result<UnionFind, ChurnError> {
    let mut unions = UnionFind::new(ordered_paths.len())?;
    join_renames_and_cochanges(&mut unions, index, analysis, evidence)?;
    join_shared_origins(&mut unions, index, &evidence.paths)?;
    join_builtin_couples(&mut unions, index, ordered_paths)?;
    join_explicit_couples(&mut unions, index, &seed.policy.couples)?;
    for group in crate::structural::replacement_groups(&analysis.snapshot) {
        union_paths(&mut unions, index, group)?;
    }
    Ok(unions)
}

fn join_renames_and_cochanges(
    unions: &mut UnionFind,
    index: &BTreeMap<String, usize>,
    analysis: &Analysis,
    evidence: &ChangedPaths,
) -> Result<(), ChurnError> {
    for (old, new) in &analysis.snapshot.renames {
        union_paths(unions, index, [old.as_str(), new.as_str()])?;
    }
    for pair in &evidence.cochanges {
        union_paths(unions, index, [pair.left.as_str(), pair.right.as_str()])?;
    }
    Ok(())
}

/// Collect each joined set of paths under its union root.
fn path_groups(
    ordered_paths: Vec<String>,
    index: &BTreeMap<String, usize>,
    unions: &mut UnionFind,
) -> Result<BTreeMap<usize, Vec<String>>, ChurnError> {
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
    Ok(groups)
}

/// Turn path groups into units ordered by their first path.
fn group_units(
    seed: &Plan,
    groups: &mut BTreeMap<usize, Vec<String>>,
) -> Result<Vec<Unit>, ChurnError> {
    let messages = seed_messages(seed);
    let mut units = Vec::new();
    units
        .try_reserve(groups.len())
        .map_err(|_| resource("churn.resources", "cannot reserve churn units"))?;
    for paths in groups.values_mut() {
        paths.sort_unstable();
        let message = paths
            .first()
            .and_then(|path| messages.get(path.as_str()))
            .map_or_else(
                || default_message(seed.policy.style, paths.first().map_or("", String::as_str)),
                |message| (*message).to_owned(),
            );
        units.push(Unit {
            message,
            body: None,
            paths: std::mem::take(paths),
            hunks: Vec::new(),
        });
    }
    units.sort_by(|left, right| left.paths.first().cmp(&right.paths.first()));
    Ok(units)
}

fn validate_evidence_bounds(evidence: &ChangedPaths) -> Result<(), ChurnError> {
    validate_evidence_counts(evidence)?;
    let mut path_text_bytes = 0_usize;
    validate_path_evidence(evidence, &mut path_text_bytes)?;
    let known_paths = evidence
        .paths
        .iter()
        .map(|path| path.path.as_str())
        .collect::<BTreeSet<_>>();
    let history_positions =
        validate_history_evidence(evidence, &known_paths, &mut path_text_bytes)?;
    validate_cochange_evidence(evidence, &history_positions, &mut path_text_bytes)
}

fn validate_evidence_counts(evidence: &ChangedPaths) -> Result<(), ChurnError> {
    if evidence.paths.len() > MAX_CHANGED_PATHS {
        return Err(resource(
            "churn.resources",
            format!("changed paths exceed bounded limit of {MAX_CHANGED_PATHS}"),
        ));
    }
    if evidence.history.len() > MAX_HISTORY_COMMITS {
        return Err(resource(
            "churn.resources",
            format!("history commits exceed bounded limit of {MAX_HISTORY_COMMITS}"),
        ));
    }
    if evidence.cochanges.len() > MAX_COCHANGE_PAIRS {
        return Err(resource(
            "churn.resources",
            format!("co-change pairs exceed bounded limit of {MAX_COCHANGE_PAIRS}"),
        ));
    }
    Ok(())
}

fn validate_path_evidence(
    evidence: &ChangedPaths,
    path_text_bytes: &mut usize,
) -> Result<(), ChurnError> {
    for path in &evidence.paths {
        add_path_text(path_text_bytes, &path.path)?;
        if path.base_origins.len() > MAX_HISTORY_COMMITS {
            return Err(resource(
                "churn.resources",
                format!(
                    "base origins for `{}` exceed bounded limit of {MAX_HISTORY_COMMITS}",
                    path.path
                ),
            ));
        }
        if path
            .base_origins
            .iter()
            .any(|origin| !valid_oid_text(origin, evidence.base.len()))
        {
            return Err(resource(
                "churn.coverage",
                format!(
                    "base origins for `{}` contain an invalid object id",
                    path.path
                ),
            ));
        }
    }
    Ok(())
}

fn validate_history_evidence<'a>(
    evidence: &'a ChangedPaths,
    known_paths: &BTreeSet<&str>,
    path_text_bytes: &mut usize,
) -> Result<BTreeMap<OidText<'a>, usize>, ChurnError> {
    let mut history_positions = BTreeMap::new();
    for (position, commit) in evidence.history.iter().enumerate() {
        if !valid_oid_text(&commit.oid, evidence.base.len()) {
            return Err(resource(
                "churn.coverage",
                "historical commit id has an invalid object-id shape",
            ));
        }
        if commit.paths.len() > MAX_CHANGED_PATHS {
            return Err(resource(
                "churn.resources",
                format!("historical paths exceed bounded limit of {MAX_CHANGED_PATHS}"),
            ));
        }
        if history_positions
            .insert(OidText(&commit.oid), position)
            .is_some()
        {
            return Err(resource(
                "churn.coverage",
                "historical commit inventory contains duplicates",
            ));
        }
        for path in &commit.paths {
            add_path_text(path_text_bytes, path)?;
            if !known_paths.contains(path.as_str()) {
                return Err(resource(
                    "churn.coverage",
                    format!("historical commit contains unknown path `{path}`"),
                ));
            }
        }
        if !commit.paths.windows(2).all(|paths| paths[0] < paths[1]) {
            return Err(resource(
                "churn.coverage",
                "historical path inventory is not unique and sorted",
            ));
        }
    }
    Ok(history_positions)
}

fn validate_cochange_evidence(
    evidence: &ChangedPaths,
    history_positions: &BTreeMap<OidText<'_>, usize>,
    path_text_bytes: &mut usize,
) -> Result<(), ChurnError> {
    let mut observations = 0_usize;
    let mut oid_text_bytes = 0_usize;
    for pair in &evidence.cochanges {
        if pair.commits.len() > MAX_HISTORY_COMMITS {
            return Err(resource(
                "churn.resources",
                format!(
                    "co-change commits for `{}` and `{}` exceed bounded limit of {MAX_HISTORY_COMMITS}",
                    pair.left, pair.right
                ),
            ));
        }
        observations = observations
            .checked_add(pair.commits.len())
            .ok_or_else(|| resource("churn.resources", "co-change observation count overflow"))?;
        if observations > MAX_COCHANGE_OBSERVATIONS {
            return Err(resource(
                "churn.resources",
                format!(
                    "co-change observations exceed bounded limit of {MAX_COCHANGE_OBSERVATIONS}"
                ),
            ));
        }
        if pair.left >= pair.right {
            return Err(resource(
                "churn.coverage",
                "co-change pair paths are not in unique lexical order",
            ));
        }
        add_path_text(path_text_bytes, &pair.left)?;
        add_path_text(path_text_bytes, &pair.right)?;
        if pair.commits.len() < 2 {
            return Err(resource(
                "churn.coverage",
                "co-change commits do not match repeated historical evidence",
            ));
        }
        let mut observed_commits = BTreeSet::new();
        for oid in &pair.commits {
            if !valid_oid_text(oid, evidence.base.len()) {
                return Err(resource(
                    "churn.coverage",
                    "co-change commits do not match repeated historical evidence",
                ));
            }
            if !observed_commits.insert(OidText(oid)) {
                return Err(resource(
                    "churn.coverage",
                    "co-change commits contain duplicate historical observations",
                ));
            }
            let Some(&position) = history_positions.get(&OidText(oid)) else {
                return Err(resource(
                    "churn.coverage",
                    "co-change commits do not match repeated historical evidence",
                ));
            };
            let commit = &evidence.history[position];
            if commit
                .paths
                .binary_search_by(|path| path.as_str().cmp(&pair.left))
                .is_err()
                || commit
                    .paths
                    .binary_search_by(|path| path.as_str().cmp(&pair.right))
                    .is_err()
            {
                return Err(resource(
                    "churn.coverage",
                    "co-change pair is absent from a referenced historical commit",
                ));
            }
        }
        oid_text_bytes = pair.commits.iter().try_fold(oid_text_bytes, |total, oid| {
            total
                .checked_add(oid.len())
                .ok_or_else(|| resource("churn.resources", "co-change commit-id text overflow"))
        })?;
        if oid_text_bytes > MAX_COCHANGE_OID_TEXT_BYTES {
            return Err(resource(
                "churn.resources",
                format!(
                    "co-change commit-id text exceeds bounded limit of {MAX_COCHANGE_OID_TEXT_BYTES} bytes"
                ),
            ));
        }
    }
    Ok(())
}

fn add_path_text(path_text_bytes: &mut usize, text: &str) -> Result<(), ChurnError> {
    *path_text_bytes = path_text_bytes
        .checked_add(text.len())
        .ok_or_else(|| resource("churn.resources", "path text count overflow"))?;
    if *path_text_bytes > MAX_PATH_TEXT_BYTES {
        return Err(resource(
            "churn.resources",
            format!("path text exceeds bounded limit of {MAX_PATH_TEXT_BYTES} bytes"),
        ));
    }
    Ok(())
}

fn seed_messages(seed: &Plan) -> BTreeMap<&str, &str> {
    let mut messages = BTreeMap::new();
    for unit in &seed.units {
        for path in &unit.paths {
            messages
                .entry(path.as_str())
                .or_insert(unit.message.as_str());
        }
    }
    messages
}

fn valid_oid_text(oid: &str, expected_len: usize) -> bool {
    matches!(expected_len, 40 | 64)
        && oid.len() == expected_len
        && oid.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[derive(Clone, Copy, Debug)]
struct OidText<'a>(&'a str);

impl PartialEq for OidText<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.0.eq_ignore_ascii_case(other.0)
    }
}

impl Eq for OidText<'_> {}

impl PartialOrd for OidText<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for OidText<'_> {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0
            .bytes()
            .map(|byte| byte.to_ascii_lowercase())
            .cmp(other.0.bytes().map(|byte| byte.to_ascii_lowercase()))
    }
}

fn default_message(style: MessageStyle, path: &str) -> String {
    crate::directory::update_subject(style, path, "file")
}

fn join_shared_origins(
    unions: &mut UnionFind,
    index: &BTreeMap<String, usize>,
    evidence: &[gitmonger_vcs::churn::PathEvidence],
) -> Result<(), ChurnError> {
    let mut origins = BTreeMap::<OidText<'_>, usize>::new();
    for path in evidence {
        let Some(&path_index) = index.get(&path.path) else {
            continue;
        };
        for origin in &path.base_origins {
            if let Some(previous) = origins.insert(OidText(origin), path_index) {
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
    let mut by_directory = BTreeMap::<&str, Vec<&str>>::new();
    for path in paths {
        let directory = directory_of(path);
        if BUILT_IN_COUPLES
            .iter()
            .any(|group| group.iter().any(|member| path_is_member(path, member)))
        {
            by_directory.entry(directory).or_default().push(path);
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

    use gitmonger_core::{MessageStyle, Meta, Plan, Policy, Timestamps, Unit};
    use gitmonger_fixtures::GitRepository;

    use super::{churn, default_message, seed_messages};

    #[test]
    fn oversized_cochange_pair_names_the_limit_it_exceeds() {
        use gitmonger_vcs::churn::{
            ChangedPaths, ChurnBounds, ChurnStats, CoChange, MAX_HISTORY_COMMITS,
        };

        let evidence = ChangedPaths {
            base: String::new(),
            target: String::new(),
            paths: Vec::new(),
            history: Vec::new(),
            cochanges: vec![CoChange {
                left: "a".to_owned(),
                right: "b".to_owned(),
                commits: vec!["commit".to_owned(); MAX_HISTORY_COMMITS + 1],
            }],
            warnings: Vec::new(),
            bounds: ChurnBounds::default(),
            stats: ChurnStats {
                changed_path_count: 0,
                historical_commit_count: 0,
                historical_commit_examined_count: 0,
                cochange_pair_count: 0,
                repeated_cochange_pair_count: 0,
                cochange_observation_count: 0,
                cochange_oid_text_byte_count: 0,
                blame_history_byte_count: 0,
                blamed_path_count: 0,
                base_origin_count: 0,
                source_byte_count: 0,
                history_tree_byte_count: 0,
                history_tree_visit_count: 0,
                path_text_byte_count: 0,
            },
        };
        let mut path_text_bytes = 0;
        let error = super::validate_cochange_evidence(
            &evidence,
            &std::collections::BTreeMap::new(),
            &mut path_text_bytes,
        )
        .expect_err("a pair with more commits than the history bound is refused");
        let message = error.to_string();
        assert!(
            message.contains(&format!("limit of {MAX_HISTORY_COMMITS}")),
            "{message}"
        );
    }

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
    fn seed_messages_preserve_the_first_message_for_a_path() -> Result<(), Box<dyn StdError>> {
        let seed = Plan {
            meta: Meta {
                target: "target".to_owned(),
                base: "base".to_owned(),
                timestamps: Timestamps::default(),
                schedule: None,
            },
            policy: Policy::default(),
            units: vec![
                Unit {
                    message: "first message".to_owned(),
                    body: None,
                    paths: vec!["shared.txt".to_owned()],
                    hunks: Vec::new(),
                },
                Unit {
                    message: "later message".to_owned(),
                    body: None,
                    paths: vec!["shared.txt".to_owned()],
                    hunks: Vec::new(),
                },
            ],
        };

        ensure(
            seed_messages(&seed).get("shared.txt").copied() == Some("first message"),
            "later seed message replaced the first message for a path",
        )?;
        Ok(())
    }

    #[test]
    fn churn_default_subject_handles_long_unicode_and_controls() {
        let long = "深".repeat(100);
        let subject = default_message(MessageStyle::None, &long);
        assert_eq!(subject, "Update file");

        let subject = default_message(MessageStyle::Conventional, "dir/line\nbreak.txt");
        assert!(subject.chars().count() <= 50, "{subject:?}");
        assert!(!subject.chars().any(char::is_control), "{subject:?}");
        assert_eq!(subject, "chore: update file");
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
