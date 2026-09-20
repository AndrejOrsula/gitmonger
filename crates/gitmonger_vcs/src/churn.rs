//! Bounded, read-only evidence for churn planning.
//!
//! The evidence is deliberately kept in the VCS crate.  It is obtained from
//! endpoint trees, base-side blame, and a bounded first-parent walk; planner
//! code only groups the resulting paths and never reads Git objects itself.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;

use gix::bstr::ByteSlice;
use serde::Serialize;
use thiserror::Error as ThisError;

use crate::{BackendError, ChangedEntry, Storage, VcsBackend, Writer};

/// Maximum number of historical first-parent commits inspected.
pub const MAX_HISTORY_COMMITS: usize = 128;
/// Maximum number of net endpoint changed paths retained in evidence.
pub const MAX_CHANGED_PATHS: usize = 1_000;
/// Maximum number of distinct historical co-change pairs retained.
pub const MAX_COCHANGE_PAIRS: usize = 1_000_000;
/// Maximum number of historical path-pair observations retained.
pub const MAX_COCHANGE_OBSERVATIONS: usize = 1_000_000;
/// Maximum bytes of historical commit-id text retained for co-change evidence.
pub const MAX_COCHANGE_OID_TEXT_BYTES: usize = 64 * 1024 * 1024;
/// Maximum bytes of source blobs read for base-side blame.
pub const MAX_SOURCE_BYTES: usize = 16 * 1024 * 1024;
/// Maximum aggregate bytes of historical blobs preflight for base-side blame.
pub const MAX_BLAME_HISTORY_BYTES: usize = 256 * 1024 * 1024;
/// Maximum bytes of one historical tree object examined for churn.
pub const MAX_HISTORY_TREE_BYTES: usize = 16 * 1024 * 1024;
/// Maximum aggregate bytes of distinct historical tree objects examined for churn.
pub const MAX_HISTORY_TREE_TOTAL_BYTES: usize = 256 * 1024 * 1024;
/// Maximum historical tree entries decoded while probing selected paths.
pub const MAX_HISTORY_TREE_VISITS: usize = 1_000_000;
/// Maximum bytes of retained repository-relative path text.
pub const MAX_PATH_TEXT_BYTES: usize = 16 * 1024 * 1024;

const MAX_ORIGINS_PER_PATH: usize = MAX_HISTORY_COMMITS;
const MAX_COMMIT_BYTES: u64 = 16 * 1024 * 1024;

/// One bounded base-side origin set for a net changed path.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct PathEvidence {
    /// Net changed repository-relative path.
    pub path: String,
    /// First-parent commit ids that introduced lines still present on the
    /// base side of this path.  New files have no base origins.
    pub base_origins: Vec<String>,
}

/// One first-parent historical commit with relevant changed paths.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct HistoricalCommit {
    /// Historical commit id.
    pub oid: String,
    /// Net changed paths also touched by this historical commit.
    pub paths: Vec<String>,
}

/// One repeated historical co-change relationship.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct CoChange {
    /// Lexicographically first path in the pair.
    pub left: String,
    /// Lexicographically second path in the pair.
    pub right: String,
    /// Historical commits that changed both paths, in stable history order.
    pub commits: Vec<String>,
}

/// A warning recorded while collecting otherwise usable churn evidence.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ChurnWarning {
    /// Stable machine-readable warning code.
    pub code: String,
    /// Human-readable explanation.
    pub message: String,
}

/// Limits used to produce one [`ChangedPaths`] value.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct ChurnBounds {
    /// Maximum first-parent historical commits.
    pub history_commits: usize,
    /// Maximum endpoint changed paths.
    pub changed_paths: usize,
    /// Maximum co-change pair count.
    pub cochange_pairs: usize,
    /// Maximum historical path-pair observations.
    pub cochange_observations: usize,
    /// Maximum co-change commit-id text bytes.
    pub cochange_oid_text_bytes: usize,
    /// Maximum source bytes read for blame.
    pub source_bytes: usize,
    /// Maximum historical blob bytes preflight for blame.
    pub blame_history_bytes: usize,
    /// Maximum bytes of one historical tree object examined for churn.
    pub history_tree_bytes: usize,
    /// Maximum aggregate bytes of distinct historical tree objects examined.
    pub history_tree_total_bytes: usize,
    /// Maximum historical tree entries decoded while probing selected paths.
    pub history_tree_visits: usize,
    /// Maximum retained path text bytes.
    pub path_text_bytes: usize,
}

impl Default for ChurnBounds {
    fn default() -> Self {
        Self {
            history_commits: MAX_HISTORY_COMMITS,
            changed_paths: MAX_CHANGED_PATHS,
            cochange_pairs: MAX_COCHANGE_PAIRS,
            cochange_observations: MAX_COCHANGE_OBSERVATIONS,
            cochange_oid_text_bytes: MAX_COCHANGE_OID_TEXT_BYTES,
            source_bytes: MAX_SOURCE_BYTES,
            blame_history_bytes: MAX_BLAME_HISTORY_BYTES,
            history_tree_bytes: MAX_HISTORY_TREE_BYTES,
            history_tree_total_bytes: MAX_HISTORY_TREE_TOTAL_BYTES,
            history_tree_visits: MAX_HISTORY_TREE_VISITS,
            path_text_bytes: MAX_PATH_TEXT_BYTES,
        }
    }
}

/// Unit-named counts describing bounded evidence collection.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct ChurnStats {
    /// Number of net endpoint changed paths.
    pub changed_path_count: usize,
    /// Number of historical commits retained with at least one relevant path.
    pub historical_commit_count: usize,
    /// Number of historical first-parent commits examined, including commits
    /// with no relevant net path.
    pub historical_commit_examined_count: usize,
    /// Number of distinct co-change candidate pairs.
    pub cochange_pair_count: usize,
    /// Number of candidate pairs repeated by at least two commits.
    pub repeated_cochange_pair_count: usize,
    /// Number of historical path-pair observations retained.
    pub cochange_observation_count: usize,
    /// Number of co-change commit-id text bytes retained.
    pub cochange_oid_text_byte_count: usize,
    /// Number of historical blob bytes preflight for base-side blame.
    pub blame_history_byte_count: usize,
    /// Number of paths for which base-side blame returned usable origins.
    pub blamed_path_count: usize,
    /// Number of distinct retained base-line origin commit ids across paths.
    pub base_origin_count: usize,
    /// Number of source bytes read for base-side blame.
    pub source_byte_count: usize,
    /// Number of distinct historical tree bytes preflight for churn.
    pub history_tree_byte_count: usize,
    /// Number of historical tree entries decoded while probing selected paths.
    pub history_tree_visit_count: usize,
    /// Number of path-text bytes accounted during bounded collection.
    pub path_text_byte_count: usize,
}

/// Typed, bounded evidence consumed by the churn planner.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ChangedPaths {
    /// Resolved base commit id.
    pub base: String,
    /// Resolved target commit id.
    pub target: String,
    /// Stable net endpoint path inventory.
    pub paths: Vec<PathEvidence>,
    /// Bounded first-parent historical commits before the base.
    pub history: Vec<HistoricalCommit>,
    /// Repeated historical co-change pairs.
    pub cochanges: Vec<CoChange>,
    /// Non-fatal gaps and explicit history-stop reasons.
    pub warnings: Vec<ChurnWarning>,
    /// Applied resource bounds.
    pub bounds: ChurnBounds,
    /// Unit-named evidence counts.
    pub stats: ChurnStats,
}

/// Errors that prevent bounded churn evidence from being represented.
#[derive(Debug, ThisError)]
pub enum ChurnError {
    /// A repository operation failed.
    #[error(transparent)]
    Backend(#[from] BackendError),
    /// A bounded resource was exceeded.
    #[error("{code}: {message}")]
    Resource {
        /// Stable resource error code.
        code: &'static str,
        /// Human-readable detail.
        message: String,
    },
}

impl ChurnError {
    /// Return the stable machine-readable error code.
    #[must_use]
    pub fn code(&self) -> &str {
        match self {
            Self::Backend(error) => error.code(),
            Self::Resource { code, .. } => code,
        }
    }
}

/// Read bounded changed-path, blame, and co-change evidence from a repository.
///
/// `target` is a commit or the strict `base..head` range accepted by the
/// existing inspector. `base` is normally `"auto"`; an explicit base must
/// resolve to the same range base when `target` is a range. The operation is
/// read-only and uses the gix backend's in-memory object layer.
///
/// # Errors
///
/// Returns a typed repository or bounded-resource error. A blame failure for
/// one path is retained as a warning so co-change evidence remains usable.
pub fn changed_paths(
    repository: &Path,
    target: &str,
    base: &str,
) -> Result<ChangedPaths, ChurnError> {
    let backend = Writer::open(repository, Storage::Memory)?;
    backend.changed_paths(target, base)
}

/// Read bounded churn evidence through an already-open gix writer.
impl Writer {
    /// Collect endpoint, blame, and first-parent co-change evidence without
    /// writing objects, refs, index state, or working-copy files.
    ///
    /// # Errors
    ///
    /// Returns a typed repository or bounded-resource error. A blame failure
    /// for one path is represented as a warning and does not discard
    /// co-change evidence.
    pub fn changed_paths(&self, target: &str, base: &str) -> Result<ChangedPaths, ChurnError> {
        let snapshot = VcsBackend::inspect(self, target, base)?;
        collect(self, snapshot)
    }
}

fn collect(backend: &Writer, snapshot: crate::Snapshot) -> Result<ChangedPaths, ChurnError> {
    collect_with_bounds(backend, snapshot, ChurnBounds::default())
}

fn collect_with_bounds(
    backend: &Writer,
    snapshot: crate::Snapshot,
    bounds: ChurnBounds,
) -> Result<ChangedPaths, ChurnError> {
    let base = snapshot.base.clone();
    let target = snapshot.target.clone();
    let source_exclusions = source_exclusions(&snapshot);
    let mut tree_budget = HistoricalTreeBudget::new(&bounds);
    let mut path_text_bytes = 0_usize;
    let mut changed = BTreeMap::<String, ChangedEntry>::new();
    for entry in snapshot.changes {
        checked_add(
            &mut path_text_bytes,
            entry.path.len(),
            bounds.path_text_bytes,
            "path text",
        )?;
        if changed.len() >= bounds.changed_paths && !changed.contains_key(&entry.path) {
            return Err(resource(
                "churn.paths_limit",
                format!(
                    "endpoint contains more than {} changed paths",
                    bounds.changed_paths
                ),
            ));
        }
        changed.insert(entry.path.clone(), entry);
    }
    let path_set: BTreeSet<String> = changed.keys().cloned().collect();

    let history = first_parent_history(
        backend,
        &base,
        &path_set,
        &source_exclusions,
        &bounds,
        &mut tree_budget,
        &mut path_text_bytes,
    )?;

    let cochanges = repeated_cochanges(&history.commits, &bounds, &mut path_text_bytes)?;

    let mut origins = base_origins(
        backend,
        &base,
        &changed,
        &history,
        &bounds,
        &mut tree_budget,
        &mut path_text_bytes,
    )?;
    origins.warnings.extend(history.warnings);
    origins.warnings.extend(cochanges.warnings.iter().cloned());
    origins.warnings.sort_by(|left, right| {
        left.code
            .cmp(&right.code)
            .then_with(|| left.message.cmp(&right.message))
    });

    let historical_commit_examined_count = history.examined_count;
    let stats = ChurnStats {
        changed_path_count: origins.paths.len(),
        historical_commit_count: history.commits.len(),
        historical_commit_examined_count,
        cochange_pair_count: cochanges.pair_count,
        repeated_cochange_pair_count: cochanges.repeated_pair_count,
        cochange_observation_count: cochanges.observation_count,
        cochange_oid_text_byte_count: cochanges.oid_text_byte_count,
        blame_history_byte_count: origins.blame_history_byte_count,
        blamed_path_count: origins.blamed_path_count,
        base_origin_count: origins.base_origin_count,
        source_byte_count: origins.source_byte_count,
        history_tree_byte_count: tree_budget.byte_count,
        history_tree_visit_count: tree_budget.visit_count,
        path_text_byte_count: path_text_bytes,
    };

    Ok(ChangedPaths {
        base,
        target,
        paths: origins.paths,
        history: history.commits,
        cochanges: cochanges.pairs,
        warnings: origins.warnings,
        bounds,
        stats,
    })
}

fn source_exclusions(snapshot: &crate::Snapshot) -> BTreeSet<String> {
    let mut excluded = BTreeSet::new();
    excluded.insert(snapshot.target.clone());
    if let Some(range) = &snapshot.range {
        excluded.extend(range.commits.iter().map(|commit| commit.oid.clone()));
    }
    excluded
}

struct HistoryCollection {
    commits: Vec<HistoricalCommit>,
    blame_ids: BTreeSet<String>,
    blame_complete: bool,
    examined_count: usize,
    warnings: Vec<ChurnWarning>,
}

struct HistoricalTreeBudget {
    examined: HashSet<gix::ObjectId>,
    rejected: HashSet<gix::ObjectId>,
    byte_count: usize,
    visit_count: usize,
    per_tree_limit: usize,
    total_limit: usize,
    visit_limit: usize,
    exhausted: bool,
    visits_exhausted: bool,
}

impl HistoricalTreeBudget {
    fn new(bounds: &ChurnBounds) -> Self {
        Self {
            examined: HashSet::new(),
            rejected: HashSet::new(),
            byte_count: 0,
            visit_count: 0,
            per_tree_limit: bounds.history_tree_bytes,
            total_limit: bounds.history_tree_total_bytes,
            visit_limit: bounds.history_tree_visits,
            exhausted: false,
            visits_exhausted: false,
        }
    }

    fn preflight(&mut self, backend: &Writer, tree_id: gix::ObjectId) -> Result<bool, ChurnError> {
        if self.rejected.contains(&tree_id) || self.exhausted || self.visits_exhausted {
            return Ok(false);
        }
        if self.examined.contains(&tree_id) {
            return Ok(true);
        }
        let header = backend.repo.find_header(tree_id).map_err(|source| {
            BackendError::new(
                "churn.history_diff",
                format!("could not read historical tree header `{tree_id}`: {source}"),
            )
        })?;
        let size = usize::try_from(header.size()).map_err(|_| {
            resource(
                "churn.resources",
                format!("historical tree `{tree_id}` is too large to account for"),
            )
        })?;
        if size > self.per_tree_limit {
            self.rejected.try_reserve(1).map_err(|_| {
                resource(
                    "churn.resources",
                    "cannot reserve rejected historical tree ids".to_owned(),
                )
            })?;
            self.rejected.insert(tree_id);
            return Ok(false);
        }
        let next = self.byte_count.checked_add(size).ok_or_else(|| {
            resource(
                "churn.resources",
                "historical tree byte count overflow".to_owned(),
            )
        })?;
        if next > self.total_limit {
            self.exhausted = true;
            return Ok(false);
        }
        self.examined.try_reserve(1).map_err(|_| {
            resource(
                "churn.resources",
                "cannot reserve historical tree sizes".to_owned(),
            )
        })?;
        self.examined.insert(tree_id);
        self.byte_count = next;
        Ok(true)
    }

    fn visit_entry(&mut self) -> Result<bool, ChurnError> {
        if self.visits_exhausted {
            return Ok(false);
        }
        let next = self.visit_count.checked_add(1).ok_or_else(|| {
            resource(
                "churn.resources",
                "historical tree visit count overflow".to_owned(),
            )
        })?;
        if next > self.visit_limit {
            self.visits_exhausted = true;
            return Ok(false);
        }
        self.visit_count = next;
        Ok(true)
    }
}

fn history_tree_limit_warning(bounds: &ChurnBounds) -> ChurnWarning {
    ChurnWarning {
        code: "churn.history_diff".to_owned(),
        message: format!(
            "historical tree traversal omitted one or more diffs after the {}-byte per-tree, {}-byte aggregate tree, or {}-entry visit limit; co-change evidence is incomplete",
            bounds.history_tree_bytes, bounds.history_tree_total_bytes, bounds.history_tree_visits
        ),
    }
}

fn blame_tree_limit_warning(bounds: &ChurnBounds) -> ChurnWarning {
    ChurnWarning {
        code: "churn.blame_source_limit".to_owned(),
        message: format!(
            "base-side blame omitted because historical tree objects exceed the {}-byte per-tree, {}-byte aggregate tree, or {}-entry visit limit; co-change evidence remains",
            bounds.history_tree_bytes, bounds.history_tree_total_bytes, bounds.history_tree_visits
        ),
    }
}

fn check_commit_header(
    backend: &Writer,
    id: gix::ObjectId,
    error_code: &'static str,
    label: &str,
) -> Result<(), ChurnError> {
    let header = backend.repo.find_header(id).map_err(|source| {
        BackendError::new(
            error_code,
            format!("could not read {label} commit header `{id}`: {source}"),
        )
    })?;
    if header.size() > MAX_COMMIT_BYTES {
        return Err(resource(
            "churn.resources",
            format!(
                "{label} commit `{id}` has {} bytes; limit is {MAX_COMMIT_BYTES} bytes",
                header.size()
            ),
        ));
    }
    Ok(())
}

fn first_parent_history(
    backend: &Writer,
    base: &str,
    relevant_paths: &BTreeSet<String>,
    excluded: &BTreeSet<String>,
    bounds: &ChurnBounds,
    tree_budget: &mut HistoricalTreeBudget,
    path_text_bytes: &mut usize,
) -> Result<HistoryCollection, ChurnError> {
    let base_id = object_id(base)?;
    let mut current = base_id;
    let mut history = Vec::new();
    let mut seen = BTreeSet::new();
    let mut blame_ids = BTreeSet::new();
    let mut examined = 0_usize;
    let mut warnings = Vec::new();
    let mut blame_complete = false;

    while examined < bounds.history_commits {
        if !seen.insert(current.to_string()) {
            return Err(resource(
                "churn.history_cycle",
                "first-parent history repeated a commit".to_owned(),
            ));
        }
        check_commit_header(backend, current, "churn.history", "historical")?;
        let commit = backend.repo.find_commit(current).map_err(|source| {
            BackendError::new(
                "churn.history",
                format!("could not read historical commit `{current}`: {source}"),
            )
        })?;
        let mut parents = commit.parent_ids();
        let Some(parent) = parents.next().map(gix::Id::detach) else {
            blame_ids.insert(current.to_string());
            blame_complete = true;
            warnings.push(ChurnWarning {
                code: "churn.history_root_stop".to_owned(),
                message: format!("first-parent history stopped at root commit `{current}`"),
            });
            break;
        };
        if parents.next().is_some() {
            warnings.push(ChurnWarning {
                code: "churn.history_merge_stop".to_owned(),
                message: format!(
                    "first-parent history stopped at merge commit `{current}`; merge ancestry was not guessed"
                ),
            });
            break;
        }
        examined = examined.saturating_add(1);
        let oid = current.to_string();
        blame_ids.insert(oid.clone());
        if !excluded.contains(&oid) {
            let paths = match commit_changed_paths(
                backend,
                parent,
                current,
                relevant_paths,
                tree_budget,
            )? {
                HistoricalDiff::Paths(paths) => paths,
                HistoricalDiff::Limited => {
                    let warning = history_tree_limit_warning(bounds);
                    if !warnings.contains(&warning) {
                        warnings.push(warning);
                    }
                    Vec::new()
                }
            };
            append_historical_commit(
                &mut history,
                oid,
                paths,
                relevant_paths,
                bounds,
                path_text_bytes,
            )?;
        }
        current = parent;
    }

    if examined == bounds.history_commits {
        warnings.push(ChurnWarning {
            code: "churn.history_limit".to_owned(),
            message: format!(
                "first-parent history stopped after {} examined commits",
                bounds.history_commits
            ),
        });
    }
    if !blame_complete {
        warnings.push(ChurnWarning {
            code: "churn.blame_history_limit".to_owned(),
            message: format!(
                "base-side blame omitted because the bounded first-parent history did not reach a root within {} commits; co-change evidence remains",
                bounds.history_commits
            ),
        });
    }
    Ok(HistoryCollection {
        commits: history,
        blame_ids,
        blame_complete,
        examined_count: examined,
        warnings,
    })
}

fn append_historical_commit(
    history: &mut Vec<HistoricalCommit>,
    oid: String,
    paths: Vec<String>,
    relevant_paths: &BTreeSet<String>,
    bounds: &ChurnBounds,
    path_text_bytes: &mut usize,
) -> Result<(), ChurnError> {
    let mut relevant = paths
        .into_iter()
        .filter(|path| relevant_paths.contains(path))
        .collect::<Vec<_>>();
    relevant.sort_unstable();
    relevant.dedup();
    if relevant.is_empty() {
        return Ok(());
    }
    for path in &relevant {
        checked_add(
            path_text_bytes,
            path.len(),
            bounds.path_text_bytes,
            "history path text",
        )?;
    }
    history.try_reserve(1).map_err(|_| {
        resource(
            "churn.resources",
            "cannot reserve history commits".to_owned(),
        )
    })?;
    history.push(HistoricalCommit {
        oid,
        paths: relevant,
    });
    Ok(())
}

struct CoChangeCollection {
    pairs: Vec<CoChange>,
    pair_count: usize,
    repeated_pair_count: usize,
    observation_count: usize,
    oid_text_byte_count: usize,
    warnings: Vec<ChurnWarning>,
}

struct BlamePreflight {
    byte_count: usize,
    warning: Option<ChurnWarning>,
}

struct PathBlame {
    origins: Vec<String>,
    warning: Option<ChurnWarning>,
}

fn preflight_blame(
    backend: &Writer,
    changed: &BTreeMap<String, ChangedEntry>,
    blame_ids: &BTreeSet<String>,
    bounds: &ChurnBounds,
    tree_budget: &mut HistoricalTreeBudget,
) -> Result<BlamePreflight, ChurnError> {
    let mut blob_ids = BTreeSet::new();
    let mut byte_count = 0_usize;
    for commit_id in blame_ids {
        let id = object_id(commit_id)?;
        check_commit_header(backend, id, "churn.blame_source", "blame history")?;
        let commit = backend.repo.find_commit(id).map_err(|source| {
            BackendError::new(
                "churn.blame_source",
                format!("could not read blame history commit `{commit_id}`: {source}"),
            )
        })?;
        let tree_id = commit
            .tree_id()
            .map_err(|source| {
                BackendError::new(
                    "churn.blame_source",
                    format!("could not read blame history tree `{commit_id}`: {source}"),
                )
            })?
            .detach();
        if !tree_budget.preflight(backend, tree_id)? {
            return Ok(BlamePreflight {
                byte_count,
                warning: Some(blame_tree_limit_warning(bounds)),
            });
        }
        let tree = backend.repo.find_tree(tree_id).map_err(|source| {
            BackendError::new(
                "churn.blame_source",
                format!("could not read blame history tree `{commit_id}`: {source}"),
            )
        })?;
        for (path, entry) in changed {
            let Some(before) = &entry.before else {
                continue;
            };
            if !regular_file(before.mode) {
                continue;
            }
            let entry = historical_entry(backend, &tree, path, tree_budget, "churn.blame_source")?;
            let (entry_id, entry_mode) = match entry {
                HistoricalLookup::Found(entry) => entry,
                HistoricalLookup::Missing => continue,
                HistoricalLookup::Limited => {
                    return Ok(BlamePreflight {
                        byte_count,
                        warning: Some(blame_tree_limit_warning(bounds)),
                    });
                }
            };
            if entry_mode.is_tree() || !blob_ids.insert(entry_id) {
                continue;
            }
            let header = backend.repo.find_header(entry_id).map_err(|source| {
                BackendError::new(
                    "churn.blame_source",
                    format!("could not read blame history blob for `{path}`: {source}"),
                )
            })?;
            let size = usize::try_from(header.size()).map_err(|_| {
                resource(
                    "churn.resources",
                    format!("blame history blob for `{path}` is too large to account for"),
                )
            })?;
            let next = byte_count.checked_add(size).ok_or_else(|| {
                resource(
                    "churn.resources",
                    "blame history byte count overflow".to_owned(),
                )
            })?;
            if size > bounds.source_bytes || next > bounds.blame_history_bytes {
                return Ok(BlamePreflight {
                    byte_count,
                    warning: Some(ChurnWarning {
                        code: "churn.blame_source_limit".to_owned(),
                        message: format!(
                            "base-side blame omitted because bounded historical blobs exceed {} aggregate bytes or {} bytes per blob; co-change evidence remains",
                            bounds.blame_history_bytes, bounds.source_bytes
                        ),
                    }),
                });
            }
            byte_count = next;
        }
    }
    Ok(BlamePreflight {
        byte_count,
        warning: None,
    })
}

fn base_blob_size(backend: &Writer, path: &str, oid: &str) -> Result<usize, ChurnError> {
    let blob_id = object_id(oid)?;
    let header = backend.repo.find_header(blob_id).map_err(|source| {
        BackendError::new(
            "churn.source",
            format!("could not read base blob header for `{path}`: {source}"),
        )
    })?;
    usize::try_from(header.size()).map_err(|_| {
        resource(
            "churn.resources",
            format!("source blob for `{path}` is too large to account for"),
        )
    })
}

fn blame_path(
    backend: &Writer,
    path: &str,
    base_id: gix::ObjectId,
    blame_ids: &BTreeSet<String>,
) -> Result<PathBlame, ChurnError> {
    let blame = backend.repo.blame_file(
        path.as_bytes().as_bstr(),
        base_id,
        gix::repository::blame_file::Options {
            rewrites: None,
            ..Default::default()
        },
    );
    let outcome = match blame {
        Ok(outcome) => outcome,
        Err(error) => {
            return Ok(PathBlame {
                origins: Vec::new(),
                warning: Some(ChurnWarning {
                    code: "churn.blame_unavailable".to_owned(),
                    message: format!(
                        "base-side gix blame unavailable for `{path}`; co-change evidence remains, but no blame grouping is claimed: {error}"
                    ),
                }),
            });
        }
    };
    let mut origins = Vec::new();
    let mut outside_warning = None;
    for entry in outcome.entries {
        let oid = entry.commit_id.to_string();
        if !blame_ids.contains(&oid) {
            if outside_warning.is_none() {
                outside_warning = Some(ChurnWarning {
                    code: "churn.blame_origin_outside_history".to_owned(),
                    message: format!(
                        "base-side blame for `{path}` produced origin `{oid}` outside the bounded first-parent history; origin omitted"
                    ),
                });
            }
            continue;
        }
        if !origins.contains(&oid) {
            if origins.len() >= MAX_ORIGINS_PER_PATH {
                break;
            }
            origins.try_reserve(1).map_err(|_| {
                resource(
                    "churn.resources",
                    "cannot reserve base blame origins".to_owned(),
                )
            })?;
            origins.push(oid);
        }
    }
    origins.sort_unstable();
    Ok(PathBlame {
        origins,
        warning: outside_warning,
    })
}

fn repeated_cochanges(
    history: &[HistoricalCommit],
    bounds: &ChurnBounds,
    path_text_bytes: &mut usize,
) -> Result<CoChangeCollection, ChurnError> {
    let mut candidates = BTreeMap::<(String, String), Vec<String>>::new();
    let mut observation_count = 0_usize;
    let mut oid_text_byte_count = 0_usize;
    let mut warnings = Vec::new();
    'commits: for commit in history {
        for (left_index, left) in commit.paths.iter().enumerate() {
            for right in commit.paths.iter().skip(left_index.saturating_add(1)) {
                let next_observation_count = observation_count.checked_add(1).ok_or_else(|| {
                    resource(
                        "churn.resources",
                        "co-change observation count overflow".to_owned(),
                    )
                })?;
                let next_oid_text_byte_count = oid_text_byte_count
                    .checked_add(commit.oid.len())
                    .ok_or_else(|| {
                        resource(
                            "churn.resources",
                            "co-change commit-id text count overflow".to_owned(),
                        )
                    })?;
                if next_observation_count > bounds.cochange_observations
                    || next_oid_text_byte_count > bounds.cochange_oid_text_bytes
                {
                    warnings.push(ChurnWarning {
                        code: "churn.cochange_limit".to_owned(),
                        message: format!(
                            "historical co-change evidence stopped at {} observations and {} commit-id text bytes",
                            bounds.cochange_observations, bounds.cochange_oid_text_bytes
                        ),
                    });
                    break 'commits;
                }
                observation_count = next_observation_count;
                oid_text_byte_count = next_oid_text_byte_count;
                let left = left.clone();
                let right = right.clone();
                let key = (left, right);
                if !candidates.contains_key(&key) {
                    if candidates.len() >= bounds.cochange_pairs {
                        warnings.push(ChurnWarning {
                            code: "churn.cochange_limit".to_owned(),
                            message: format!(
                                "historical co-change evidence stopped at {} distinct pairs",
                                bounds.cochange_pairs
                            ),
                        });
                        break 'commits;
                    }
                    checked_add(
                        path_text_bytes,
                        key.0.len(),
                        bounds.path_text_bytes,
                        "co-change path text",
                    )?;
                    checked_add(
                        path_text_bytes,
                        key.1.len(),
                        bounds.path_text_bytes,
                        "co-change path text",
                    )?;
                }
                let commits = candidates.entry(key).or_default();
                commits.try_reserve(1).map_err(|_| {
                    resource(
                        "churn.resources",
                        "cannot reserve co-change commits".to_owned(),
                    )
                })?;
                commits.push(commit.oid.clone());
            }
        }
    }
    let pair_count = candidates.len();
    let mut repeated = Vec::new();
    for ((left, right), commits) in candidates {
        if commits.len() < 2 {
            continue;
        }
        repeated.try_reserve(1).map_err(|_| {
            resource(
                "churn.resources",
                "cannot reserve repeated co-change pairs".to_owned(),
            )
        })?;
        repeated.push(CoChange {
            left,
            right,
            commits,
        });
    }
    let repeated_count = repeated.len();
    Ok(CoChangeCollection {
        pairs: repeated,
        pair_count,
        repeated_pair_count: repeated_count,
        observation_count,
        oid_text_byte_count,
        warnings,
    })
}

fn base_origins(
    backend: &Writer,
    base: &str,
    changed: &BTreeMap<String, ChangedEntry>,
    history: &HistoryCollection,
    bounds: &ChurnBounds,
    tree_budget: &mut HistoricalTreeBudget,
    path_text_bytes: &mut usize,
) -> Result<BaseOriginCollection, ChurnError> {
    let base_id = object_id(base)?;
    let preflight = if history.blame_complete {
        preflight_blame(backend, changed, &history.blame_ids, bounds, tree_budget)?
    } else {
        BlamePreflight {
            byte_count: 0,
            warning: None,
        }
    };
    let blame_allowed = history.blame_complete && preflight.warning.is_none();
    let mut source_bytes = 0_usize;
    let mut blamed_paths = 0_usize;
    let mut origin_ids = BTreeSet::new();
    let mut warnings = Vec::new();
    if let Some(warning) = &preflight.warning {
        warnings.push(warning.clone());
    }
    let mut output = Vec::new();

    for (path, entry) in changed {
        checked_add(
            path_text_bytes,
            path.len(),
            bounds.path_text_bytes,
            "path text",
        )?;
        let mut origins = Vec::new();
        if blame_allowed
            && let Some(before) = &entry.before
            && regular_file(before.mode)
        {
            let source_len = base_blob_size(backend, path, &before.oid)?;
            checked_add(
                &mut source_bytes,
                source_len,
                bounds.source_bytes,
                "source bytes",
            )?;
            let path_blame = blame_path(backend, path, base_id, &history.blame_ids)?;
            if !path_blame.origins.is_empty() {
                blamed_paths = blamed_paths.saturating_add(1);
                for origin in &path_blame.origins {
                    origin_ids.insert(origin.clone());
                }
            }
            origins = path_blame.origins;
            if let Some(warning) = path_blame.warning {
                warnings.push(warning);
            }
        }
        output
            .try_reserve(1)
            .map_err(|_| resource("churn.resources", "cannot reserve path evidence".to_owned()))?;
        output.push(PathEvidence {
            path: path.clone(),
            base_origins: origins,
        });
    }
    Ok(BaseOriginCollection {
        paths: output,
        source_byte_count: source_bytes,
        blame_history_byte_count: preflight.byte_count,
        blamed_path_count: blamed_paths,
        base_origin_count: origin_ids.len(),
        warnings,
    })
}

struct BaseOriginCollection {
    paths: Vec<PathEvidence>,
    source_byte_count: usize,
    blame_history_byte_count: usize,
    blamed_path_count: usize,
    base_origin_count: usize,
    warnings: Vec<ChurnWarning>,
}

enum HistoricalDiff {
    Paths(Vec<String>),
    Limited,
}

enum HistoricalLookup {
    Missing,
    Found((gix::ObjectId, gix::objs::tree::EntryMode)),
    Limited,
}

enum TreeEntrySearch {
    Missing,
    Found((gix::ObjectId, gix::objs::tree::EntryMode)),
    Limited,
}

struct TreeEntryRecord<'data> {
    filename: &'data [u8],
    oid: gix::ObjectId,
    mode: gix::objs::tree::EntryMode,
}

struct TreeEntrySource<'data, 'path, 'code> {
    entries: gix::objs::TreeRefIter<'data>,
    data: &'data [u8],
    tree_id: gix::ObjectId,
    path: &'path str,
    error_code: &'code str,
    #[cfg(test)]
    advance_count: usize,
}

impl<'data, 'path, 'code> TreeEntrySource<'data, 'path, 'code> {
    fn new(tree: &'data gix::Tree<'_>, path: &'path str, error_code: &'code str) -> Self {
        Self {
            entries: gix::objs::TreeRefIter::from_bytes(&tree.data, tree.id.kind()),
            data: &tree.data,
            tree_id: tree.id,
            path,
            error_code,
            #[cfg(test)]
            advance_count: 0,
        }
    }

    fn has_entry(&self) -> bool {
        self.entries.offset_to_next_entry(self.data) < self.data.len()
    }

    fn next_entry(&mut self) -> Result<Option<TreeEntryRecord<'data>>, ChurnError> {
        #[cfg(test)]
        {
            self.advance_count = self.advance_count.saturating_add(1);
        }
        let Some(entry) = self.entries.next() else {
            return Ok(None);
        };
        let entry = entry.map_err(|source| {
            BackendError::new(
                self.error_code,
                format!(
                    "could not decode historical tree `{}` for `{}`: {source}",
                    self.tree_id, self.path
                ),
            )
        })?;
        Ok(Some(TreeEntryRecord {
            filename: entry.filename.as_bytes(),
            oid: entry.oid.to_owned(),
            mode: entry.mode,
        }))
    }
}

fn commit_changed_paths(
    backend: &Writer,
    parent: gix::ObjectId,
    current: gix::ObjectId,
    relevant_paths: &BTreeSet<String>,
    tree_budget: &mut HistoricalTreeBudget,
) -> Result<HistoricalDiff, ChurnError> {
    if relevant_paths.is_empty() {
        return Ok(HistoricalDiff::Paths(Vec::new()));
    }
    check_commit_header(backend, parent, "churn.history", "historical parent")?;
    let parent_commit = backend.repo.find_commit(parent).map_err(|source| {
        BackendError::new(
            "churn.history",
            format!("could not read parent commit `{parent}`: {source}"),
        )
    })?;
    check_commit_header(backend, current, "churn.history", "historical")?;
    let current_commit = backend.repo.find_commit(current).map_err(|source| {
        BackendError::new(
            "churn.history",
            format!("could not read commit `{current}`: {source}"),
        )
    })?;
    let parent_tree_id = parent_commit
        .tree_id()
        .map_err(|source| {
            BackendError::new(
                "churn.history",
                format!("could not read parent tree `{parent}`: {source}"),
            )
        })?
        .detach();
    let current_tree_id = current_commit
        .tree_id()
        .map_err(|source| {
            BackendError::new(
                "churn.history",
                format!("could not read commit tree `{current}`: {source}"),
            )
        })?
        .detach();
    let parent_tree_allowed = tree_budget.preflight(backend, parent_tree_id)?;
    let current_tree_allowed = tree_budget.preflight(backend, current_tree_id)?;
    if !parent_tree_allowed || !current_tree_allowed {
        return Ok(HistoricalDiff::Limited);
    }
    let parent_tree = backend.repo.find_tree(parent_tree_id).map_err(|source| {
        BackendError::new(
            "churn.history",
            format!("could not read parent tree `{parent}`: {source}"),
        )
    })?;
    let current_tree = backend.repo.find_tree(current_tree_id).map_err(|source| {
        BackendError::new(
            "churn.history",
            format!("could not read commit tree `{current}`: {source}"),
        )
    })?;
    // The endpoint inventory is already capped at `changed_paths`. Looking up
    // only those paths avoids materializing a historical diff (and its rename
    // tracker) for unrelated tree entries. Comparing both sides directly
    // retains the filtered diff semantics: a rename selects both changed
    // endpoints, while an unchanged copy source remains omitted.
    let mut paths = Vec::new();
    for path in relevant_paths {
        let before = historical_entry(
            backend,
            &parent_tree,
            path,
            tree_budget,
            "churn.history_diff",
        )?;
        let after = historical_entry(
            backend,
            &current_tree,
            path,
            tree_budget,
            "churn.history_diff",
        )?;
        if matches!(&before, HistoricalLookup::Limited)
            || matches!(&after, HistoricalLookup::Limited)
        {
            return Ok(HistoricalDiff::Limited);
        }
        let before = match before {
            HistoricalLookup::Found(entry) => Some(entry),
            HistoricalLookup::Missing => None,
            HistoricalLookup::Limited => return Ok(HistoricalDiff::Limited),
        };
        let after = match after {
            HistoricalLookup::Found(entry) => Some(entry),
            HistoricalLookup::Missing => None,
            HistoricalLookup::Limited => return Ok(HistoricalDiff::Limited),
        };
        if historical_entry_changed(before, after) {
            paths.try_reserve(1).map_err(|_| {
                resource(
                    "churn.resources",
                    "cannot reserve historical changed paths".to_owned(),
                )
            })?;
            paths.push(path.clone());
        }
    }
    Ok(HistoricalDiff::Paths(paths))
}

fn historical_entry(
    backend: &Writer,
    root_tree: &gix::Tree<'_>,
    path: &str,
    tree_budget: &mut HistoricalTreeBudget,
    error_code: &str,
) -> Result<HistoricalLookup, ChurnError> {
    let mut components = Path::new(path).components().peekable();
    let mut child_tree = None;
    while let Some(component) = components.next() {
        let component = component.as_os_str().as_encoded_bytes();
        let entry = match child_tree.as_ref() {
            Some(tree) => find_tree_entry(tree, component, path, tree_budget, error_code)?,
            None => find_tree_entry(root_tree, component, path, tree_budget, error_code)?,
        };
        let entry = match entry {
            TreeEntrySearch::Missing => return Ok(HistoricalLookup::Missing),
            TreeEntrySearch::Found(entry) => entry,
            TreeEntrySearch::Limited => return Ok(HistoricalLookup::Limited),
        };
        let (entry_id, entry_mode) = entry;
        if components.peek().is_none() {
            return Ok(HistoricalLookup::Found((entry_id, entry_mode)));
        }
        if !entry_mode.is_tree() {
            return Ok(HistoricalLookup::Missing);
        }
        if !tree_budget.preflight(backend, entry_id)? {
            return Ok(HistoricalLookup::Limited);
        }
        child_tree = Some(backend.repo.find_tree(entry_id).map_err(|source| {
            BackendError::new(
                error_code,
                format!("could not read historical tree `{entry_id}` for `{path}`: {source}"),
            )
        })?);
    }
    Ok(HistoricalLookup::Missing)
}

fn find_tree_entry(
    tree: &gix::Tree<'_>,
    component: &[u8],
    path: &str,
    tree_budget: &mut HistoricalTreeBudget,
    error_code: &str,
) -> Result<TreeEntrySearch, ChurnError> {
    let mut source = TreeEntrySource::new(tree, path, error_code);
    find_tree_entry_from_source(&mut source, component, tree_budget)
}

fn find_tree_entry_from_source(
    source: &mut TreeEntrySource<'_, '_, '_>,
    component: &[u8],
    tree_budget: &mut HistoricalTreeBudget,
) -> Result<TreeEntrySearch, ChurnError> {
    while source.has_entry() {
        if !tree_budget.visit_entry()? {
            return Ok(TreeEntrySearch::Limited);
        }
        let Some(entry) = source.next_entry()? else {
            return Ok(TreeEntrySearch::Missing);
        };
        if entry.filename == component {
            return Ok(TreeEntrySearch::Found((entry.oid, entry.mode)));
        }
    }
    Ok(TreeEntrySearch::Missing)
}

fn historical_entry_changed(
    before: Option<(gix::ObjectId, gix::objs::tree::EntryMode)>,
    after: Option<(gix::ObjectId, gix::objs::tree::EntryMode)>,
) -> bool {
    match (before, after) {
        (None, None) => false,
        (Some((_, mode)), None) | (None, Some((_, mode))) => !mode.is_tree(),
        (Some((before_id, before_mode)), Some((after_id, after_mode))) => {
            (before_id != after_id || before_mode != after_mode)
                && (!before_mode.is_tree() || !after_mode.is_tree())
        }
    }
}

fn object_id(value: &str) -> Result<gix::ObjectId, ChurnError> {
    gix::ObjectId::from_hex(value.as_bytes()).map_err(|source| {
        BackendError::new(
            "churn.object",
            format!("invalid resolved object id `{value}`: {source}"),
        )
        .into()
    })
}

fn regular_file(mode: u32) -> bool {
    mode & 0o170_000 == 0o100_000
}

fn checked_add(
    value: &mut usize,
    amount: usize,
    limit: usize,
    label: &'static str,
) -> Result<(), ChurnError> {
    *value = value
        .checked_add(amount)
        .ok_or_else(|| resource("churn.resources", format!("{label} count overflow")))?;
    if *value > limit {
        return Err(resource(
            "churn.resources",
            format!("{label} exceeds bounded limit of {limit} bytes"),
        ));
    }
    Ok(())
}

fn resource(code: &'static str, message: String) -> ChurnError {
    ChurnError::Resource { code, message }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::error::Error as StdError;

    use gitmonger_fixtures::GitRepository;

    use super::{
        ChangedPaths, ChurnBounds, HistoricalTreeBudget, TreeEntrySearch, changed_paths,
        collect_with_bounds, repeated_cochanges,
    };
    use crate::{Storage, VcsBackend, Writer};

    fn ensure(condition: bool, message: &str) -> Result<(), Box<dyn StdError>> {
        if condition {
            Ok(())
        } else {
            Err(message.into())
        }
    }

    fn history_repository() -> Result<(GitRepository, String, String), Box<dyn StdError>> {
        let repository = GitRepository::new()?;
        repository.write_file("a.txt", b"a0\n")?;
        repository.write_file("b.txt", b"b0\n")?;
        repository.add_all()?;
        let _root = repository.commit_at("root", 1_700_000_000)?;

        repository.write_file("a.txt", b"a0\na1\n")?;
        repository.write_file("b.txt", b"b0\nb1\n")?;
        repository.add_all()?;
        let _first = repository.commit_at("first", 1_700_000_001)?;

        repository.write_file("a.txt", b"a0\na1\na2\n")?;
        repository.write_file("b.txt", b"b0\nb1\nb2\n")?;
        repository.add_all()?;
        let base = repository.commit_at("base", 1_700_000_002)?;

        repository.write_file("a.txt", b"a0\na1\na2\na3\n")?;
        repository.write_file("b.txt", b"b0\nb1\nb2\nb3\n")?;
        repository.add_all()?;
        let target = repository.commit_at("target", 1_700_000_003)?;
        Ok((repository, base, target))
    }

    fn bounded_history_evidence(bounds: ChurnBounds) -> Result<ChangedPaths, Box<dyn StdError>> {
        let (repository, _base, target) = history_repository()?;
        let backend = Writer::open(repository.path(), Storage::Memory)?;
        let snapshot = VcsBackend::inspect(&backend, &target, "auto")?;
        Ok(collect_with_bounds(&backend, snapshot, bounds)?)
    }

    fn ensure_incomplete_tree_evidence(
        evidence: &ChangedPaths,
        warning: &str,
    ) -> Result<(), Box<dyn StdError>> {
        ensure(
            evidence
                .warnings
                .iter()
                .any(|candidate| candidate.code == warning),
            "tree resource warning is missing",
        )?;
        ensure(
            evidence.cochanges.is_empty(),
            "partial co-change evidence survived tree exhaustion",
        )?;
        ensure(
            evidence
                .paths
                .iter()
                .all(|path| path.base_origins.is_empty()),
            "base blame was claimed after tree exhaustion",
        )?;
        Ok(())
    }

    fn ensure_complete_tree_evidence(evidence: &ChangedPaths) -> Result<(), Box<dyn StdError>> {
        ensure(
            evidence
                .warnings
                .iter()
                .all(|warning| warning.code != "churn.history_diff"),
            "exact tree bound emitted an incomplete-history warning",
        )?;
        ensure(
            evidence
                .warnings
                .iter()
                .all(|warning| warning.code != "churn.blame_source_limit"),
            "exact tree bound omitted blame",
        )?;
        ensure(
            !evidence.cochanges.is_empty(),
            "exact tree bound lost co-change evidence",
        )?;
        ensure(
            evidence
                .paths
                .iter()
                .all(|path| !path.base_origins.is_empty()),
            "exact tree bound lost base blame",
        )?;
        Ok(())
    }

    fn history_tree_limits(
        backend: &Writer,
        snapshot: &crate::Snapshot,
    ) -> Result<(usize, usize), Box<dyn StdError>> {
        let mut current = super::object_id(&snapshot.base)?;
        let mut seen = BTreeSet::new();
        let mut maximum = 0_usize;
        let mut total = 0_usize;
        loop {
            let commit = backend.repo.find_commit(current)?;
            let tree_id = commit.tree_id()?.detach();
            if seen.insert(tree_id) {
                let size = usize::try_from(backend.repo.find_header(tree_id)?.size())?;
                maximum = maximum.max(size);
                total = total.saturating_add(size);
            }
            let mut parents = commit.parent_ids();
            let Some(parent) = parents.next().map(gix::Id::detach) else {
                break;
            };
            if parents.next().is_some() {
                break;
            }
            current = parent;
        }
        Ok((maximum, total))
    }

    fn history_tree_evidence_pair(
        per_tree_exact: bool,
    ) -> Result<(ChangedPaths, ChangedPaths), Box<dyn StdError>> {
        let (repository, _base, target) = history_repository()?;
        let backend = Writer::open(repository.path(), Storage::Memory)?;
        let snapshot = VcsBackend::inspect(&backend, &target, "auto")?;
        let (maximum, total) = history_tree_limits(&backend, &snapshot)?;
        ensure(maximum > 0, "history tree size is empty")?;
        ensure(total > 1, "history tree total is too small")?;
        let exact_bounds = if per_tree_exact {
            ChurnBounds {
                history_tree_bytes: maximum,
                ..ChurnBounds::default()
            }
        } else {
            ChurnBounds {
                history_tree_bytes: maximum,
                history_tree_total_bytes: total,
                ..ChurnBounds::default()
            }
        };
        let crossing_bounds = if per_tree_exact {
            ChurnBounds {
                history_tree_bytes: maximum - 1,
                ..ChurnBounds::default()
            }
        } else {
            ChurnBounds {
                history_tree_bytes: maximum,
                history_tree_total_bytes: total - 1,
                ..ChurnBounds::default()
            }
        };
        let exact = collect_with_bounds(&backend, snapshot.clone(), exact_bounds)?;
        let crossing = collect_with_bounds(&backend, snapshot, crossing_bounds)?;
        Ok((exact, crossing))
    }

    #[test]
    fn cochange_and_base_blame_are_bounded_and_deterministic() -> Result<(), Box<dyn StdError>> {
        let (repository, _base, target) = history_repository()?;
        let first = changed_paths(repository.path(), &target, "auto")?;
        let second = changed_paths(repository.path(), &target, "auto")?;
        ensure(first == second, "churn evidence is not deterministic")?;
        ensure(
            first.stats.changed_path_count == 2,
            "changed path count differs",
        )?;
        ensure(
            first.stats.historical_commit_examined_count == 2,
            "historical commit count differs",
        )?;
        ensure(
            first.cochanges.iter().any(|pair| {
                pair.left == "a.txt" && pair.right == "b.txt" && pair.commits.len() >= 2
            }),
            "repeated co-change pair is missing",
        )?;
        ensure(
            first.paths.iter().all(|path| !path.base_origins.is_empty()),
            "base blame origins are missing",
        )?;
        Ok(())
    }

    #[test]
    fn range_source_commits_are_not_historical_evidence() -> Result<(), Box<dyn StdError>> {
        let repository = GitRepository::new()?;
        repository.write_file("a.txt", b"a0\n")?;
        repository.write_file("b.txt", b"b0\n")?;
        repository.add_all()?;
        let base = repository.commit_at("base", 1_700_000_000)?;
        repository.write_file("a.txt", b"a0\na1\n")?;
        repository.write_file("b.txt", b"b0\nb1\n")?;
        repository.add_all()?;
        let source = repository.commit_at("source", 1_700_000_001)?;
        repository.write_file("a.txt", b"a0\na1\na2\n")?;
        repository.write_file("b.txt", b"b0\nb1\nb2\n")?;
        repository.add_all()?;
        let target = repository.commit_at("target", 1_700_000_002)?;

        let range = format!("{base}..{target}");
        let evidence = changed_paths(repository.path(), &range, "auto")?;
        ensure(
            evidence.history.iter().all(|commit| commit.oid != source),
            "range source commit leaked into history",
        )?;
        ensure(
            evidence.history.iter().all(|commit| commit.oid != target),
            "range target leaked into history",
        )?;
        Ok(())
    }

    #[test]
    fn repeated_cochange_discards_single_commit_pairs() -> Result<(), Box<dyn StdError>> {
        let history = [
            super::HistoricalCommit {
                oid: "one".to_owned(),
                paths: vec!["a".to_owned(), "b".to_owned()],
            },
            super::HistoricalCommit {
                oid: "two".to_owned(),
                paths: vec!["a".to_owned(), "c".to_owned()],
            },
        ];
        let mut path_text_bytes = 0;
        let result = repeated_cochanges(
            &history,
            &super::ChurnBounds::default(),
            &mut path_text_bytes,
        )?;
        ensure(result.pair_count == 2, "candidate pair count differs")?;
        ensure(
            result.repeated_pair_count == 0,
            "single-commit pair was retained",
        )?;
        ensure(result.pairs.is_empty(), "single-commit pairs were returned")?;
        Ok(())
    }

    #[test]
    fn repeated_cochange_pair_limit_stops_with_a_warning() -> Result<(), Box<dyn StdError>> {
        let history = [super::HistoricalCommit {
            oid: "one".to_owned(),
            paths: vec!["a".to_owned(), "b".to_owned(), "c".to_owned()],
        }];
        let bounds = super::ChurnBounds {
            cochange_pairs: 1,
            ..super::ChurnBounds::default()
        };
        let mut path_text_bytes = 0;
        let result = repeated_cochanges(&history, &bounds, &mut path_text_bytes)?;
        ensure(
            result.pair_count == 1,
            "co-change pair limit was not enforced",
        )?;
        ensure(
            result
                .warnings
                .iter()
                .any(|warning| warning.code == "churn.cochange_limit"),
            "co-change pair warning is missing",
        )?;
        Ok(())
    }

    #[test]
    fn cochange_observation_limit_stops_with_a_stable_warning() -> Result<(), Box<dyn StdError>> {
        let history = [
            super::HistoricalCommit {
                oid: "one".to_owned(),
                paths: vec!["a".to_owned(), "b".to_owned()],
            },
            super::HistoricalCommit {
                oid: "two".to_owned(),
                paths: vec!["a".to_owned(), "b".to_owned()],
            },
        ];
        let bounds = super::ChurnBounds {
            cochange_observations: 1,
            ..super::ChurnBounds::default()
        };
        let mut path_text_bytes = 0;
        let result = repeated_cochanges(&history, &bounds, &mut path_text_bytes)?;
        ensure(
            result.observation_count == 1,
            "co-change observation limit was not enforced",
        )?;
        ensure(
            result.warnings.iter().any(|warning| {
                warning.code == "churn.cochange_limit" && warning.message.contains("observations")
            }),
            "co-change observation warning is missing",
        )?;
        Ok(())
    }

    #[test]
    fn per_tree_limit_exact_bound_succeeds_and_crossing_omits_evidence()
    -> Result<(), Box<dyn StdError>> {
        let (exact, crossing) = history_tree_evidence_pair(true)?;
        ensure_complete_tree_evidence(&exact)?;
        ensure_incomplete_tree_evidence(&crossing, "churn.history_diff")?;
        ensure(
            crossing
                .warnings
                .iter()
                .any(|warning| warning.code == "churn.blame_source_limit"),
            "crossing per-tree blame warning is missing",
        )?;
        Ok(())
    }

    #[test]
    fn aggregate_tree_limit_exact_sum_succeeds_and_crossing_omits_evidence()
    -> Result<(), Box<dyn StdError>> {
        let (exact, crossing) = history_tree_evidence_pair(false)?;
        ensure_complete_tree_evidence(&exact)?;
        ensure_incomplete_tree_evidence(&crossing, "churn.history_diff")?;
        ensure(
            crossing
                .warnings
                .iter()
                .any(|warning| warning.code == "churn.blame_source_limit"),
            "crossing aggregate-tree blame warning is missing",
        )?;
        Ok(())
    }

    #[test]
    fn tree_entry_visit_limit_omits_partial_cochange_and_blame() -> Result<(), Box<dyn StdError>> {
        let bounds = ChurnBounds {
            history_tree_bytes: usize::MAX,
            history_tree_total_bytes: usize::MAX,
            history_tree_visits: 1,
            ..ChurnBounds::default()
        };
        let evidence = bounded_history_evidence(bounds)?;
        ensure_incomplete_tree_evidence(&evidence, "churn.history_diff")?;
        ensure(
            evidence
                .warnings
                .iter()
                .any(|warning| warning.code == "churn.blame_source_limit"),
            "entry-visit blame warning is missing",
        )?;
        Ok(())
    }

    #[test]
    fn exhausted_tree_budget_does_not_decode_the_next_entry() -> Result<(), Box<dyn StdError>> {
        let repository = GitRepository::new()?;
        let backend = Writer::open(repository.path(), Storage::Memory)?;
        let tree_id = gix::ObjectId::empty_tree(backend.repo.object_hash());
        let mut data = b"100644 good\0".to_vec();
        data.extend(vec![0_u8; backend.repo.object_hash().len_in_bytes()]);
        data.extend_from_slice(b"malformed");
        let tree = gix::Tree::from_data(tree_id, data, &backend.repo);
        let bounds = ChurnBounds {
            history_tree_visits: 1,
            ..ChurnBounds::default()
        };
        let mut tree_budget = HistoricalTreeBudget::new(&bounds);
        let mut source = super::TreeEntrySource::new(&tree, "missing", "churn.test");
        let result = super::find_tree_entry_from_source(&mut source, b"missing", &mut tree_budget)?;
        ensure(
            matches!(result, TreeEntrySearch::Limited),
            "malformed entry was decoded after visit budget exhaustion",
        )?;
        ensure(
            tree_budget.visit_count == 1,
            "tree visit budget count changed after exhaustion",
        )?;
        ensure(
            source.advance_count == 1,
            "malformed next entry was advanced after budget exhaustion",
        )?;
        Ok(())
    }

    #[test]
    fn incomplete_history_omits_blame_but_keeps_cochange() -> Result<(), Box<dyn StdError>> {
        let repository = GitRepository::new()?;
        repository.write_file("a.txt", b"a0\n")?;
        repository.write_file("b.txt", b"b0\n")?;
        repository.add_all()?;
        let _root = repository.commit_at("root", 1_700_000_000)?;
        let mut base = String::new();
        for index in 0..129_usize {
            repository.write_file("a.txt", format!("a{index}\n").as_bytes())?;
            repository.write_file("b.txt", format!("b{index}\n").as_bytes())?;
            repository.add_all()?;
            let timestamp = 1_700_000_001_i64 + i64::try_from(index)?;
            base = repository.commit_at("history", timestamp)?;
        }
        repository.write_file("a.txt", b"target-a\n")?;
        repository.write_file("b.txt", b"target-b\n")?;
        repository.add_all()?;
        let target = repository.commit_at("target", 1_700_000_200)?;

        let evidence = changed_paths(repository.path(), &target, "auto")?;
        ensure(base == evidence.base, "bounded history base differs")?;
        ensure(
            evidence.stats.historical_commit_examined_count == 128,
            "bounded history did not stop at 128 commits",
        )?;
        ensure(
            evidence
                .warnings
                .iter()
                .any(|warning| warning.code == "churn.blame_history_limit"),
            "blame omission warning is missing",
        )?;
        ensure(
            evidence
                .paths
                .iter()
                .all(|path| path.base_origins.is_empty()),
            "blame origins were emitted from incomplete history",
        )?;
        ensure(
            evidence.cochanges.iter().any(|pair| {
                pair.left == "a.txt" && pair.right == "b.txt" && pair.commits.len() >= 2
            }),
            "co-change evidence was lost with omitted blame",
        )?;
        Ok(())
    }
}
